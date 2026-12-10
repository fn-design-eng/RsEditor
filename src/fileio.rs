//! ファイルの読み書き。UI に依存しない部分 (安全な保存・外部変更の検出・読み込み)

use crate::dataclasys;
use crate::encoding::{self, Enc, Eol};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// これより大きいファイルは、開く前に確認する (バイト)
pub const LARGE_FILE_BYTES: u64 = 100 * 1024 * 1024;

/// ファイルの識別子 (ボリュームのシリアル番号, ファイルのインデックス)。
/// 同じ大きさ・同じ更新日時で別のファイルに差し替えられた場合も見分けるために使う
type FileId = (u32, u64);

/// ファイルの「指紋」。読み込み・保存の時点で控えておき、上書きの直前にもう一度取って比べて、
/// 他のプログラムによる変更を検出する (大きさ + 更新日時 + ファイルの識別子)
///
/// `digest` (内容の要約) は、等しいかの比較には使わない (比較は属性だけ。毎回ファイルを読まない
/// ため)。置き換えで退避した控えを消してよいかの、最後の確認にだけ使う: 他のプログラムが
/// 同じ長さの内容で上書きして更新日時まで戻した場合は、属性が一致してしまうため
#[derive(Clone, Debug)]
pub struct Fingerprint {
    len: u64,
    modified: Option<SystemTime>,
    /// 最後に知っていた内容 (ファイルのバイト列) の要約。分からないときは `None`
    digest: Option<u64>,
    /// 取得できなかった (Windows 以外・開けなかった) ときは `None`
    id: Option<FileId>,
}

impl PartialEq for Fingerprint {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.modified == other.modified && self.id == other.id
    }
}
impl Eq for Fingerprint {}

/// 内容の要約を、少しずつ (ファイルを読みながら) 計算する。固定の鍵の SipHash なので、
/// 区切り方によらず同じバイト列からは同じ値になる
#[derive(Default)]
struct Digest(std::collections::hash_map::DefaultHasher);

impl Digest {
    fn update(&mut self, bytes: &[u8]) {
        use std::hash::Hasher;
        self.0.write(bytes);
    }
    fn finish(&self) -> u64 {
        use std::hash::Hasher;
        self.0.finish()
    }
}

/// バイト列の要約
pub fn content_digest(bytes: &[u8]) -> u64 {
    let mut d = Digest::default();
    d.update(bytes);
    d.finish()
}

/// 開いているファイルの残りを読んで、要約を求める
fn digest_of_reader(f: &mut impl Read) -> io::Result<u64> {
    digest_rest(Digest::default(), f)
}

/// 途中まで求めた要約 `d` に、開いているファイルの残りを足して仕上げる
fn digest_rest(mut d: Digest, f: &mut impl Read) -> io::Result<u64> {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            return Ok(d.finish());
        }
        d.update(&buf[..n]);
    }
}

#[cfg(windows)]
fn file_id(f: &std::fs::File) -> Option<FileId> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    // SAFETY: 開いているファイルのハンドルと、書き込み先の構造体 (ゼロ初期化) を渡すだけ。
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(f.as_raw_handle() as isize, &mut info) };
    (ok != 0).then(|| {
        (
            info.dwVolumeSerialNumber,
            (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        )
    })
}

#[cfg(not(windows))]
fn file_id(_f: &std::fs::File) -> Option<FileId> {
    None
}

impl Fingerprint {
    /// 内容の要約 (知っていれば)
    pub fn digest(&self) -> Option<u64> {
        self.digest
    }

    /// 自動退避のファイルに書く形 (空白区切りの 1 行)。分からない値は `-`
    pub fn to_record(&self) -> String {
        let opt = |v: Option<String>| v.unwrap_or_else(|| "-".into());
        let modified = self
            .modified
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| format!("{}.{}", d.as_secs(), d.subsec_nanos()));
        format!(
            "{} {} {} {}",
            self.len,
            opt(modified),
            opt(self.digest.map(|d| d.to_string())),
            opt(self.id.map(|(v, i)| format!("{v}:{i}")))
        )
    }

    /// `to_record` の形から読み戻す。形が違えば `None`
    pub fn from_record(s: &str) -> Option<Self> {
        let mut it = s.split(' ');
        let len = it.next()?.parse().ok()?;
        let field = |v: &str| (v != "-").then(|| v.to_owned());
        let modified = match field(it.next()?) {
            None => None,
            Some(v) => {
                let (secs, nanos) = v.split_once('.')?;
                let nanos: u32 = nanos.parse().ok()?;
                // 10 億以上のナノ秒は、`Duration::new` の桁上がりであふれる (パニック) ので受け付けない
                if nanos >= 1_000_000_000 {
                    return None;
                }
                let d = std::time::Duration::new(secs.parse().ok()?, nanos);
                Some(SystemTime::UNIX_EPOCH.checked_add(d)?)
            }
        };
        let digest = match field(it.next()?) {
            None => None,
            Some(v) => Some(v.parse().ok()?),
        };
        let id = match field(it.next()?) {
            None => None,
            Some(v) => {
                let (vol, idx) = v.split_once(':')?;
                Some((vol.parse().ok()?, idx.parse().ok()?))
            }
        };
        if it.next().is_some() {
            return None;
        }
        Some(Fingerprint {
            len,
            modified,
            digest,
            id,
        })
    }

    /// 開いているファイルから取る (読み込み中のファイルと指紋が確実に同じ実体になる)
    fn from_file(f: &std::fs::File) -> Option<Self> {
        let m = f.metadata().ok()?;
        Some(Fingerprint {
            len: m.len(),
            modified: m.modified().ok(),
            id: file_id(f),
            digest: None,
        })
    }
}

/// 現在のファイルの指紋。存在しない・読めないときは `None`
pub fn fingerprint(path: &Path) -> Option<Fingerprint> {
    let mut o = std::fs::OpenOptions::new();
    o.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // 内容は読まないので、アクセス権なし (属性の取得だけ) で開く。共有モードは
        // std の既定 (読み書き・削除を妨げない) のまま
        o.access_mode(0);
    }
    Fingerprint::from_file(&o.open(path).ok()?)
}

/// 現在のファイルの指紋に、内容の要約を付けたもの。ファイルを最後まで読む。
/// 利用者が外部の変更を承知するとき (その版を、承知した状態として覚える) に使う。
/// 読めなかったときは、要約の無い指紋 (退避した控えを消さない側に倒れる)
pub fn fingerprint_digested(path: &Path) -> Option<Fingerprint> {
    #[cfg(test)]
    test_hooks::DIGESTED_READS.with(|c| c.set(c.get() + 1));
    #[cfg(test)]
    if test_hooks::take_failed_read() {
        return None;
    }
    let mut f = std::fs::File::open(path).ok()?;
    let mut fp = Fingerprint::from_file(&f)?;
    fp.digest = digest_of_reader(&mut f).ok();
    Some(fp)
}

/// ファイルの内容を 1 回で読み、その内容に基づく指紋 (内容の要約つき) と一緒に返す。
/// 読んだ内容を調べてから、同じ内容の指紋を使いたいとき (別の版を混ぜない) に使う
pub fn read_with_digest(path: &Path) -> Option<(Vec<u8>, Fingerprint)> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut fp = Fingerprint::from_file(&f)?;
    let mut bytes = Vec::new();
    f.read_to_end(&mut bytes).ok()?;
    fp.digest = Some(content_digest(&bytes));
    Some((bytes, fp))
}

/// `read_unless_text` の結果
pub enum Peeked {
    /// 先頭が文字に見えた: 内容は持たず、指紋 (内容の要約つき) だけ
    Text(Fingerprint),
    /// 文字に見えなかった: 内容と、その内容に基づく指紋
    Bytes(Vec<u8>, Fingerprint),
}

/// ファイルを 1 回開いて、先頭 `head_len` バイトが `is_text` を満たせば、残りを少しずつ読んで
/// 要約だけを求める (大きな文字のファイルをメモリに読まない)。満たさなければ全体を読んで返す
pub fn read_unless_text(path: &Path, head_len: usize, is_text: impl Fn(&[u8]) -> bool) -> Option<Peeked> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut fp = Fingerprint::from_file(&f)?;
    let mut bytes = Vec::new();
    (&mut f).take(head_len as u64).read_to_end(&mut bytes).ok()?;
    if is_text(&bytes) {
        let mut d = Digest::default();
        d.update(&bytes);
        fp.digest = Some(digest_rest(d, &mut f).ok()?);
        return Some(Peeked::Text(fp));
    }
    f.read_to_end(&mut bytes).ok()?;
    fp.digest = Some(content_digest(&bytes));
    Some(Peeked::Bytes(bytes, fp))
}

/// 控えておいた指紋と今のファイルが違うか (削除された・作り直された場合も含む)
#[cfg(test)]
pub fn changed_since(known: &Fingerprint, path: &Path) -> bool {
    fingerprint(path).as_ref() != Some(known)
}

/// 書き込む直前に、保存先がどうなっていることを期待するか
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Expect {
    /// 確かめない (テスト用)
    #[cfg(test)]
    Any,
    /// 保存先の指紋がこのとおりであること (`None` は「存在しないこと」)
    Is(Option<Fingerprint>),
}

/// 書き込みの失敗
#[derive(Debug, PartialEq, Eq)]
pub enum WriteError {
    /// 保存先が、期待した状態ではなくなっていた (他のプログラムが変更・作成・削除した)。
    /// 何も書き換えていない
    Conflict,
    /// その他の失敗 (表示用のメッセージ)
    Failed(String),
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WriteError::Conflict => {
                f.write_str("保存先のファイルが、他のプログラムによって変更されました")
            }
            WriteError::Failed(m) => f.write_str(m),
        }
    }
}

fn failed(e: impl std::fmt::Display) -> WriteError {
    WriteError::Failed(e.to_string())
}

/// 同じファイルかどうかを比べるためのキー (パスの正規化形)。
///
/// 正規化 (シンボリックリンクや `..` の解決) した絶対パスにする。Windows ではファイル名の
/// 大文字小文字を区別しないので小文字にそろえる。存在しないパスは、そのままのパスを使う。
/// 存在するファイルの同一判定には、これではなく `FileKey` を使う (大文字小文字を区別する
/// フォルダでは、名前が大文字小文字だけ違う別のファイルが並べて存在できるため)
pub fn path_key(path: &Path) -> String {
    let p = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let s = p.to_string_lossy().into_owned();
    if cfg!(windows) {
        s.to_lowercase()
    } else {
        s
    }
}

/// 「同じファイルか」を判定するための目印。
///
/// 存在するファイルは、ファイルの識別子 (ボリュームのシリアル番号 + ファイルのインデックス) で
/// 比べる。パスの書き方 (大文字小文字・`.`・シンボリックリンク) が違っても同じファイルなら
/// 一致し、大文字小文字を区別するフォルダにある別のファイル (`Readme.txt` と `README.txt`) は
/// 一致しない。識別子を取れないとき (Windows 以外・開けない) だけ、パスの正規化形で比べる
#[derive(Clone, Debug)]
pub struct FileKey {
    path: String,
    /// 存在するか (存在しないファイルと存在するファイルは、同じファイルではない)
    exists: bool,
    id: Option<FileId>,
}

impl FileKey {
    pub fn of(path: &Path) -> Self {
        let fp = fingerprint(path);
        FileKey {
            path: path_key(path),
            exists: fp.is_some(),
            id: fp.and_then(|f| f.id),
        }
    }

    pub fn same_as(&self, other: &FileKey) -> bool {
        if self.exists != other.exists {
            return false;
        }
        match (self.id, other.id) {
            (Some(a), Some(b)) => a == b,
            _ => self.path == other.path,
        }
    }
}

/// 一時ファイル・控えの名前に付ける連番 (同じ保存先に同時に書いても衝突しないように)
static TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 一時ファイル・控えの名前。元のファイル名には依存させない (短い固定長にする)。
///
/// 元の名前に付け足すと、ファイル名の長さの上限 (255 文字) に近い名前のファイルを
/// 開けても保存できなくなる。同じフォルダに置く (同じボリュームでないと置き換えが
/// 原子的にならない) ので、衝突しないよう、プロセス番号と連番を入れる
fn sibling_path(path: &Path, ext: &str) -> PathBuf {
    let n = TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    path.with_file_name(format!(".rse-{}-{}.{}", std::process::id(), n, ext))
}

fn exists_at(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

/// まだ存在しない名前を選ぶ (プロセス番号の再利用などで、他のファイルとぶつからないように)
fn unused_sibling(path: &Path, ext: &str) -> PathBuf {
    loop {
        let p = sibling_path(path, ext);
        if !exists_at(&p) {
            return p;
        }
    }
}

/// 一時ファイルを削除する。呼んでよいのは、そのファイルを自分で作った (`create_new` が
/// 成功した) 場合だけ
fn remove_own_temp(temp: &Path) {
    let _ = std::fs::remove_file(temp);
}

/// 置き換えに失敗した後の後始末。ファイルの有無を実際に確かめて判断する
/// (エラー番号だけに頼らない)。
///
/// - 元のファイルが控え (backup) の名前に移ったまま戻っていなければ、元の名前へ戻す
///   (`ERROR_UNABLE_TO_MOVE_REPLACEMENT_2` = 1177 のとき)。
/// - 元のファイルが元の名前のままなら (1175 / 1176 など)、一時ファイルを消すだけ。
/// - 戻せない・状態が想定外のときは、何も消さずに、残っているファイルの場所を知らせる
///   (新旧どちらの内容も残っているので、利用者が手で戻せる)。
#[cfg_attr(not(windows), allow(dead_code))]
fn recover_failed_replace(target: &Path, temp: &Path, backup: &Path, err: &io::Error) -> WriteError {
    let (target_there, backup_there) = (exists_at(target), exists_at(backup));
    let left_over = |why: &str| {
        WriteError::Failed(format!(
            "{why}\n元のファイルの控え: {}\n新しい内容の一時ファイル: {}\n\
             (控えのファイル名を {} に戻すと、元の状態に戻せます)",
            backup.display(),
            temp.display(),
            target.display()
        ))
    };
    if backup_there {
        if target_there {
            return left_over(&format!(
                "保存先の置き換えに失敗し、状態を確認できませんでした: {err}"
            ));
        }
        if let Err(e2) = std::fs::rename(backup, target) {
            return left_over(&format!(
                "保存先の置き換えに失敗し、元のファイルも戻せませんでした: {err} / {e2}"
            ));
        }
    }
    remove_own_temp(temp);
    if err.raw_os_error() == Some(2) && !exists_at(target) {
        return WriteError::Conflict; // 置き換える相手のファイルが、その間に消えた
    }
    WriteError::Failed(format!(
        "保存先のファイルを置き換えられませんでした: {err}\n\
         (元のファイルの属性やアクセス権を引き継げないときは、「名前を付けて保存」で別の場所に保存してください)"
    ))
}

/// Win32 の API に渡すパス (NUL 終端の UTF-16)。
///
/// `\\?\` の付かないパスは、全体で 260 文字 (MAX_PATH) までしか扱えない。Rust の標準ライブラリは
/// 長いパスに自動で `\\?\` を付けるので、そのパスで開いたファイルを、ここでの保存だけが
/// 失敗しないよう、長いパスには同じ接頭辞を付ける (短いパスはそのまま渡す)
#[cfg(windows)]
fn wide_path(p: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let bs = u16::from(b'\\');
    let mut w: Vec<u16> = p.as_os_str().encode_wide().collect();
    if w.len() >= 240 && !w.starts_with(&[bs, bs, u16::from(b'?'), bs]) {
        if let Ok(abs) = std::path::absolute(p) {
            let v: Vec<u16> = abs.as_os_str().encode_wide().collect();
            let mut out: Vec<u16> = Vec::with_capacity(v.len() + 8);
            if v.starts_with(&[bs, bs]) {
                // UNC (\\server\share\...) は \\?\UNC\server\share\...
                out.extend(r"\\?\UNC\".encode_utf16());
                out.extend_from_slice(&v[2..]);
            } else {
                out.extend(r"\\?\".encode_utf16());
                out.extend_from_slice(&v);
            }
            w = out;
        }
    }
    w.push(0);
    w
}

/// 一時ファイル専用のセキュリティ記述子: 現在のユーザーだけにアクセスを許し、
/// 親フォルダからの継承も受けない (保護された DACL)。
///
/// 既存のファイルを上書きするとき、一時ファイルを既定のセキュリティ (フォルダから継承した、
/// 他のユーザーも読める設定) で作ると、元のファイルが個別の ACL で保護されていても、保存中は
/// 新しい内容 (全文) が他のユーザーに読めてしまう (異常終了で残った場合も同じ)。
/// そこで、元のファイル以上に厳しい (自分だけの) 設定で作る。置き換え (`ReplaceFileW`) の
/// ときに、元のファイルの ACL が最終的なファイルへ引き継がれる
#[cfg(windows)]
struct PrivateSecurity {
    // sd の DACL は acl の中を指すので、acl が生きている間だけ sd を使える
    _acl: Vec<u32>,
    sd: windows_sys::Win32::Security::SECURITY_DESCRIPTOR,
}

#[cfg(windows)]
impl PrivateSecurity {
    fn new() -> io::Result<Self> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::Security::{
            AddAccessAllowedAce, GetLengthSid, GetTokenInformation, InitializeAcl,
            InitializeSecurityDescriptor, SetSecurityDescriptorControl, SetSecurityDescriptorDacl,
            TokenUser, ACCESS_ALLOWED_ACE, ACL, ACL_REVISION, SECURITY_DESCRIPTOR,
            SE_DACL_PROTECTED, TOKEN_QUERY, TOKEN_USER,
        };
        use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        const SECURITY_DESCRIPTOR_REVISION: u32 = 1;
        let fail = io::Error::last_os_error;
        // SAFETY: 以下はすべて Win32 の呼び出し。渡すポインタは、呼び出しの間
        // (SD が指す ACL は、返す値が生きている間) 有効なバッファを指す。
        unsafe {
            let mut token = 0isize;
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return Err(fail());
            }
            // 現在のユーザーの SID を得る (必要な大きさを先に問い合わせる)
            let mut need = 0u32;
            GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut need);
            let mut buf = vec![0u64; (need as usize).div_ceil(8).max(1)];
            let got = GetTokenInformation(
                token,
                TokenUser,
                buf.as_mut_ptr().cast(),
                (buf.len() * 8) as u32,
                &mut need,
            );
            let err = fail();
            CloseHandle(token);
            if got == 0 {
                return Err(err);
            }
            let sid = (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid;
            // ACL: ヘッダ + 許可の ACE 1 つ (ACE の末尾の SID の分は GetLengthSid で足す)
            let ace_len = std::mem::size_of::<ACCESS_ALLOWED_ACE>() - std::mem::size_of::<u32>()
                + GetLengthSid(sid) as usize;
            let acl_len = (std::mem::size_of::<ACL>() + ace_len).next_multiple_of(4);
            let mut acl = vec![0u32; acl_len / 4];
            let pacl = acl.as_mut_ptr().cast::<ACL>();
            if InitializeAcl(pacl, acl_len as u32, ACL_REVISION) == 0 {
                return Err(fail());
            }
            if AddAccessAllowedAce(pacl, ACL_REVISION, FILE_ALL_ACCESS, sid) == 0 {
                return Err(fail());
            }
            let mut sd: SECURITY_DESCRIPTOR = std::mem::zeroed();
            let psd = (&mut sd as *mut SECURITY_DESCRIPTOR).cast();
            if InitializeSecurityDescriptor(psd, SECURITY_DESCRIPTOR_REVISION) == 0 {
                return Err(fail());
            }
            if SetSecurityDescriptorDacl(psd, 1, pacl, 0) == 0 {
                return Err(fail());
            }
            // 保護: 親フォルダの ACL を継承しない
            if SetSecurityDescriptorControl(psd, SE_DACL_PROTECTED, SE_DACL_PROTECTED) == 0 {
                return Err(fail());
            }
            Ok(PrivateSecurity { _acl: acl, sd })
        }
    }
}

/// 一時ファイルを新しく作って開く (すでにあれば失敗する)。
/// `private` のとき (既存のファイルの上書き) は、自分だけが開ける設定で作る。
/// 設定を作れなければ、既定の設定で書くことはせず失敗させる
#[cfg(windows)]
fn create_temp(temp: &Path, private: bool) -> io::Result<std::fs::File> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    };
    let name = wide_path(temp);
    let mut sec = if private {
        Some(PrivateSecurity::new().map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("一時ファイルのアクセス権を設定できませんでした: {e}"),
            )
        })?)
    } else {
        None
    };
    let mut attrs = sec.as_mut().map(|s| SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: (&mut s.sd as *mut windows_sys::Win32::Security::SECURITY_DESCRIPTOR).cast(),
        bInheritHandle: 0,
    });
    let pattrs = attrs
        .as_mut()
        .map_or(std::ptr::null(), |a| a as *const SECURITY_ATTRIBUTES);
    // SAFETY: name は NUL 終端の UTF-16。pattrs は NULL か、呼び出しの間生きている
    // SECURITY_ATTRIBUTES (その記述子は `sec` が持つバッファを指す)。
    let h = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            pattrs,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            0,
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateFileW が返した、自分だけが持つ有効なハンドル
    Ok(unsafe { std::fs::File::from_raw_handle(h as _) })
}

#[cfg(not(windows))]
fn create_temp(temp: &Path, private: bool) -> io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // 既存のファイルの上書きでは、置き換えまでの間は自分だけが読めるようにする
        if private {
            o.mode(0o600);
        }
    }
    let _ = private;
    o.open(temp)
}

/// 保存先が、承知した状態のままか (置き換えの直前と、再試行の前の確認)
fn expectation_holds(path: &Path, expect: &Expect) -> bool {
    match expect {
        Expect::Is(Some(fp)) => {
            if fingerprint(path).as_ref() == Some(fp) {
                return true;
            }
            // 属性 (更新日時・識別子) が違っても、内容が承知した内容と同じなら変わっていない。
            // ネットワークドライブでは、保存の直後に属性が書いたときと違う値 (サーバーの値・
            // 覚えておいた古い値) で返ることがあり、属性だけで比べると誤って衝突になる
            let same = same_content(path, fp);
            if same {
                trace(&format!("保存の前: 属性は違うが内容は同じ ({})", path.display()));
            }
            same
        }
        Expect::Is(None) => fingerprint(path).is_none(),
        #[cfg(test)]
        Expect::Any => true,
    }
}

/// ファイルの内容が、指紋の内容の要約 (知っていれば) と同じか。読めなければ `false`
pub fn same_content(path: &Path, fp: &Fingerprint) -> bool {
    let Some(want) = fp.digest else {
        return false;
    };
    std::fs::File::open(path)
        .and_then(|mut f| digest_of_reader(&mut f))
        .is_ok_and(|d| d == want)
}

/// 調べるための記録 (環境変数 `RSE_TRACE` に書いたファイルへ追記。無ければ何もしない)
pub fn trace(what: &str) {
    let Some(path) = std::env::var_os("RSE_TRACE") else {
        return;
    };
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "[save] {what}");
    }
}

/// 保存の後の確認を、確かめられなかったときにやり直すまでの待ち時間 (ミリ秒)。合計で約 0.75 秒。
/// 書いたばかりのファイルを、ウイルス対策ソフトなどが一瞬だけ (読み込みを許さずに) 開くことがある
#[cfg(not(test))]
const VERIFY_RETRY_MS: [u64; 4] = [50, 100, 200, 400];
#[cfg(test)]
const VERIFY_RETRY_MS: [u64; 4] = [0, 0, 0, 0];

/// 置き換えの再試行までの待ち時間 (ミリ秒)。合計で約 1 秒
#[cfg(windows)]
const REPLACE_RETRY_MS: [u64; 5] = [30, 60, 120, 250, 500];

/// 置き換えの結果。`Some` は、置き換えで退避した「元の保存先」を消さずに、利用者が
/// 見つけられる名前で残したこと
type Preserved = Option<Kept>;

/// 置き換えで退避した控えを残した場所と、残した理由
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kept {
    pub backup: PathBuf,
    /// 控えの内容が承知した状態と違った (他のプログラムが置き換えの直前に書き換えていた)。
    /// `false` は、内容は確かめられなかった・同じだったが、安全に消せなかったので残したこと
    pub changed: bool,
}

/// 置き換えで退避した控えを調べた結果
#[derive(Debug, PartialEq, Eq)]
enum BackupCheck {
    /// 承知した内容と同じだったので消した
    Removed,
    /// 承知した内容と違った (残す)
    Differs,
    /// 確かめられない・安全に消せない (残す)
    Kept,
}

#[cfg(windows)]
fn replace_file(
    target: &Path,
    temp: &Path,
    backup: &Path,
    target_exists: bool,
    expect: &Expect,
) -> Result<Preserved, WriteError> {
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, ReplaceFileW, MOVEFILE_WRITE_THROUGH,
    };
    let (t, s, b) = (wide_path(target), wide_path(temp), wide_path(backup));
    if target_exists {
        // SAFETY: t / s / b は NUL 終端の UTF-16 文字列で、呼び出しの間は生きている。
        // 除外・予約の引数は仕様どおり NULL。
        //
        // - 控え (b) を必ず指定する: 指定しないと、1176 (置き換え後の名前変更に失敗) のときに
        //   元のファイルが消えたまま、新しい内容が一時ファイルの名前で残る。指定しておけば
        //   どの失敗でも、新旧どちらも元の名前か控えの名前で残る。
        // - フラグは 0: REPLACEFILE_IGNORE_MERGE_ERRORS を付けると、元のファイルの ACL や属性を
        //   引き継げなくても保存が成功してしまう。引き継げないときは失敗させる。
        //
        // ウイルス対策・検索インデックス・同期ツールなどが、書いたばかりの一時ファイルや
        // 保存先を一瞬だけ (削除を許さない共有モードで) 開くことがあり、その間は
        // 5 / 32 / 33 / 1175 で失敗する。何も移動していないと確認できたときだけ、
        // 短い待ちを挟んで数回やり直す。
        let mut retries = REPLACE_RETRY_MS.iter();
        let ok = loop {
            let ok = unsafe {
                ReplaceFileW(
                    t.as_ptr(),
                    s.as_ptr(),
                    b.as_ptr(),
                    0,
                    std::ptr::null(),
                    std::ptr::null(),
                ) != 0
            };
            if ok {
                break true;
            }
            let err = io::Error::last_os_error();
            let transient = matches!(err.raw_os_error(), Some(5 | 32 | 33 | 1175));
            // 元のファイルが元の名前に残り、控えは無く、一時ファイルも残っている = 何も動いていない
            let untouched = transient
                && exists_at(target)
                && !exists_at(backup)
                && exists_at(temp);
            match (untouched, retries.next()) {
                (true, Some(&ms)) => {
                    std::thread::sleep(std::time::Duration::from_millis(ms));
                    if !expectation_holds(target, expect) {
                        remove_own_temp(temp);
                        return Err(WriteError::Conflict);
                    }
                }
                _ => {
                    return Err(recover_failed_replace(target, temp, backup, &err));
                }
            }
        };
        if ok {
            #[cfg(test)]
            test_hooks::run_after_replace(target);
            // 控え (b) は、置き換えられた (元の) ファイルそのもの。最後の確認から置き換えまでの
            // 間に他のプログラムが新しい版を書いていたら、それがここへ移っている。
            // 承知した内容と同じときだけ捨てる。違う・確かめられないときは消さずに残す
            match remove_backup_if_matches(backup, expect) {
                BackupCheck::Removed => Ok(None),
                c => Ok(Some(Kept {
                    backup: preserve_backup(target, backup),
                    changed: c == BackupCheck::Differs,
                })),
            }
        } else {
            unreachable!("失敗は上のループで返している")
        }
    } else {
        // 新規ファイル: MOVEFILE_REPLACE_EXISTING は付けない。確認してから作るまでの間に
        // 他のプログラムが同じ名前のファイルを作っていたら、上書きせずに衝突として扱う。
        // SAFETY: s / t は NUL 終端の UTF-16 文字列で、呼び出しの間は生きている。
        // 5 / 32 / 33 は一時的な共有違反のことがあるので、何も移動していない間だけ、
        // 置き換えの場合と同じように待ってやり直す。
        let mut retries = REPLACE_RETRY_MS.iter();
        let err = loop {
            let ok = unsafe { MoveFileExW(s.as_ptr(), t.as_ptr(), MOVEFILE_WRITE_THROUGH) != 0 };
            if ok {
                #[cfg(test)]
                test_hooks::run_after_replace(target);
                return Ok(None);
            }
            let err = io::Error::last_os_error();
            let transient = matches!(err.raw_os_error(), Some(5 | 32 | 33));
            let untouched = transient && exists_at(temp) && !exists_at(target);
            match (untouched, retries.next()) {
                (true, Some(&ms)) => {
                    std::thread::sleep(std::time::Duration::from_millis(ms));
                    if !expectation_holds(target, expect) {
                        remove_own_temp(temp);
                        return Err(WriteError::Conflict);
                    }
                }
                _ => break err,
            }
        };
        remove_own_temp(temp);
        match err.raw_os_error() {
            Some(183) | Some(80) => Err(WriteError::Conflict), // ALREADY_EXISTS / FILE_EXISTS
            _ => Err(failed(err)),
        }
    }
}

#[cfg(not(windows))]
fn replace_file(
    target: &Path,
    temp: &Path,
    backup: &Path,
    target_exists: bool,
    _expect: &Expect,
) -> Result<Preserved, WriteError> {
    if target_exists {
        match std::fs::rename(temp, target) {
            Ok(()) => {
                #[cfg(test)]
                test_hooks::run_after_replace(target);
                Ok(None)
            }
            Err(e) => Err(recover_failed_replace(target, temp, backup, &e)),
        }
    } else {
        // hard_link は、すでにある名前を上書きしない
        let r = std::fs::hard_link(temp, target);
        remove_own_temp(temp);
        match r {
            Ok(()) => {
                #[cfg(test)]
                test_hooks::run_after_replace(target);
                Ok(None)
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(WriteError::Conflict),
            Err(e) => Err(failed(e)),
        }
    }
}


#[cfg_attr(not(windows), allow(dead_code))]
/// 控えが承知した内容と同じなら消して `Removed`。違うときは `Differs`、確かめられない・
/// 消せないときは `Kept` (どちらも残す)。
///
/// 控えは、ほかのプログラムが書き込みを許さずに開いて調べ、開いたまま消す。調べてから消すまでの
/// 間に、ほかのプログラムが (前から開いていたハンドルで) 書き足すことはできない。書き込み用に
/// 開いているプログラムがあれば開けないので、消さずに残す
#[cfg(windows)]
fn remove_backup_if_matches(backup: &Path, expect: &Expect) -> BackupCheck {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileDispositionInfo, SetFileInformationByHandle, FILE_DISPOSITION_INFO, FILE_SHARE_READ,
    };
    let want = match expect {
        #[cfg(test)]
        Expect::Any => None,
        Expect::Is(Some(fp)) => match fp.digest {
            Some(d) => Some(d),
            None => return BackupCheck::Kept,
        },
        Expect::Is(None) => return BackupCheck::Kept,
    };
    const GENERIC_READ: u32 = 0x8000_0000;
    const DELETE: u32 = 0x0001_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    // リンクをたどらずに、控えの名前そのものを開く (リンクなら、リンク先を消さないよう残す)
    let Ok(mut f) = std::fs::OpenOptions::new()
        .access_mode(GENERIC_READ | DELETE)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(backup)
    else {
        return BackupCheck::Kept;
    };
    {
        use std::os::windows::fs::MetadataExt;
        match f.metadata() {
            Ok(m) if m.is_file() && m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 => {}
            _ => return BackupCheck::Kept,
        }
    }
    if let Some(want) = want {
        match digest_of_reader(&mut f) {
            Ok(d) if d == want => {}
            Ok(_) => return BackupCheck::Differs,
            Err(_) => return BackupCheck::Kept,
        }
    }
    let info = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    // SAFETY: ハンドルは開いている間だけ使う。情報は正しい大きさの構造体を渡す
    let ok = unsafe {
        SetFileInformationByHandle(
            f.as_raw_handle() as isize,
            FileDispositionInfo,
            &info as *const FILE_DISPOSITION_INFO as *const core::ffi::c_void,
            std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
        ) != 0
    };
    drop(f); // 閉じたときに消える
    if ok {
        BackupCheck::Removed
    } else {
        BackupCheck::Kept
    }
}

#[cfg(not(windows))]
fn remove_backup_if_matches(backup: &Path, expect: &Expect) -> BackupCheck {
    if !backup_matches(backup, expect) {
        return BackupCheck::Differs;
    }
    match std::fs::remove_file(backup) {
        Ok(()) => BackupCheck::Removed,
        Err(_) => BackupCheck::Kept,
    }
}

#[cfg_attr(windows, allow(dead_code))]
fn backup_matches(backup: &Path, expect: &Expect) -> bool {
    match expect {
        #[cfg(test)]
        Expect::Any => true,
        // 内容の要約が (知っていて) 一致するときだけ。同じ長さで上書きして更新日時を戻した
        // 他のプログラムの版も、内容で見分ける。属性 (更新日時・識別子) は比べない
        // (ネットワークドライブでは、置き換えで退避した控えの属性が、承知したときと違う値で
        // 返ることがある。内容が同じなら、消しても失うものは無い)
        Expect::Is(Some(fp)) => same_content(backup, fp),
        Expect::Is(None) => false,
    }
}

/// 退避名に入れる現在時刻 (`yyyyMMdd-HHmmss`、ローカル時刻)
#[cfg(windows)]
fn local_timestamp() -> String {
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    // SAFETY: 書き込み先の構造体 (ゼロ初期化) を渡すだけ。
    let t = unsafe {
        let mut t = std::mem::zeroed();
        GetLocalTime(&mut t);
        t
    };
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

#[cfg(not(windows))]
fn local_timestamp() -> String {
    let s = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format!("{s}")
}

/// ファイル名の長さの上限 (255) に収まるか (Windows は UTF-16 の単位数、それ以外はバイト数)
fn name_fits(name: &str) -> bool {
    if cfg!(windows) {
        name.encode_utf16().count() <= 255
    } else {
        name.len() <= 255
    }
}

/// 退避したファイルの、見つけやすい名前: `<元の名前> (RsEditor 退避 yyyyMMdd-HHmmss).<拡張子>`。
/// 255 文字の上限を超えるときは、元の名前の部分を切り詰める
fn preserved_name(target: &Path, stamp: &str, serial: u32) -> String {
    let mut stem = target
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = target
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let more = if serial > 0 { format!(" {serial}") } else { String::new() };
    let tail = format!(" (RsEditor 退避 {stamp}{more}){ext}");
    loop {
        let name = format!("{stem}{tail}");
        if name_fits(&name) || stem.is_empty() {
            return name;
        }
        stem.pop();
    }
}

/// 置き換えで退避した控えを、利用者が見つけられる名前 (隠しでない、保存先の隣) に改めて残す。
/// 名前を変えられなければ、控えの名前のまま残す。残した場所を返す
fn preserve_backup(target: &Path, backup: &Path) -> PathBuf {
    let stamp = local_timestamp();
    for serial in 0..100 {
        let to = target.with_file_name(preserved_name(target, &stamp, serial));
        if exists_at(&to) {
            continue;
        }
        return match std::fs::rename(backup, &to) {
            Ok(()) => to,
            Err(_) => backup.to_path_buf(),
        };
    }
    backup.to_path_buf()
}

/// テスト用の差し込み口: 置き換えの直前・直後に、他のプログラムの書き込みを再現する
#[cfg(test)]
pub mod test_hooks {
    use std::cell::RefCell;
    use std::path::Path;
    type Hook = Box<dyn FnOnce(&Path)>;
    thread_local! {
        /// `fingerprint_digested` (ファイルを最後まで読む) を呼んだ回数
        pub static DIGESTED_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        static BEFORE: RefCell<Option<Hook>> = const { RefCell::new(None) };
        static AFTER: RefCell<Option<Hook>> = const { RefCell::new(None) };
        static UNREADABLE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        static FAIL_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }
    /// この後の `fingerprint_digested` を `n` 回、「開けない」ことにする
    pub fn fail_digested_reads(n: usize) {
        FAIL_READS.with(|c| c.set(n));
    }
    pub(super) fn take_failed_read() -> bool {
        FAIL_READS.with(|c| {
            let n = c.get();
            c.set(n.saturating_sub(1));
            n > 0
        })
    }
    /// 次の保存で、置き換えの後の確認 (保存先の読み直し) を、すべて「開けない」ことにする
    pub fn unreadable_after_replace() {
        UNREADABLE.with(|u| u.set(true));
    }
    /// 置き換えの後の確認を「開けない」ことにするか (確認が終わったら `end` で戻す)
    pub(super) fn post_save_unreadable(end: bool) -> bool {
        UNREADABLE.with(|u| if end { u.replace(false) } else { u.get() })
    }
    /// 最後の確認の後、置き換えの直前に 1 回だけ呼ぶ
    pub fn before_replace(f: impl FnOnce(&Path) + 'static) {
        BEFORE.with(|h| *h.borrow_mut() = Some(Box::new(f)));
    }
    /// 置き換えの直後 (保存先の指紋を取る前) に 1 回だけ呼ぶ
    pub fn after_replace(f: impl FnOnce(&Path) + 'static) {
        AFTER.with(|h| *h.borrow_mut() = Some(Box::new(f)));
    }
    pub(super) fn run_before_replace(target: &Path) {
        if let Some(f) = BEFORE.with(|h| h.borrow_mut().take()) {
            f(target);
        }
    }
    pub(super) fn run_after_replace(target: &Path) {
        if let Some(f) = AFTER.with(|h| h.borrow_mut().take()) {
            f(target);
        }
    }
}

/// ファイルを安全に書き込む。
///
/// 同じフォルダの一時ファイルへ書ききって (`sync_all` でディスクへ反映)、それから保存先と
/// 入れ替える。書き込みの途中で失敗しても (ディスクの空き不足・ネットワーク切断など)
/// 元のファイルには手を付けない。失敗したときは (自分で作った) 一時ファイルを削除する。
///
/// `expect` は置き換えの直前 (一時ファイルを書いて同期した後) に確かめる。違っていれば
/// `WriteError::Conflict` を返して何も置き換えない。
/// なお、この最後の確認から置き換えの瞬間までの間に他のプログラムが書き込む競合は、
/// 原理的には残る (Windows のファイル置き換えに「指紋が同じときだけ」という条件を付ける
/// 方法が無いため)。その間隔は一瞬に絞ってある。
pub fn atomic_write(path: &Path, bytes: &[u8], expect: &Expect) -> Result<Written, WriteError> {
    atomic_write_digested(path, bytes, content_digest(bytes), expect)
}

/// `atomic_write` と同じ。`digest` は `bytes` の内容の要約 (`content_digest`)。
/// 呼び出し側でも要約を使うときに、同じ内容を 2 回なめないためのもの
pub fn atomic_write_digested(
    path: &Path,
    bytes: &[u8],
    digest: u64,
    expect: &Expect,
) -> Result<Written, WriteError> {
    debug_assert_eq!(digest, content_digest(bytes));
    let temp = unused_sibling(path, "tmp");
    let backup = unused_sibling(path, "bak");
    atomic_write_at(path, bytes, digest, expect, &temp, &backup)
}

/// 書き込みが成功した後の、保存先の状態
#[derive(Debug, PartialEq, Eq)]
pub enum Written {
    /// 保存先が、いま書いた内容そのものであることを確かめられた。その指紋
    Verified(Fingerprint),
    /// 置き換えの後で保存先を確かめたら、書いたものと一致しなかった (同期ツールなどが
    /// 置き換えの直後に別の版へ差し替えた可能性がある) か、確かめられなかった。
    /// 保存先の指紋は「不明」として扱い、次の保存の前に確認する
    Unverified,
    /// 置き換えで退避した元のファイルを、消さずに `backup` へ残した。`changed` なら、置き換えの
    /// 直前に他のプログラムが新しい版を書いていた (承知した状態と内容が違った)。そうでなければ、
    /// 確かめられなかった・安全に消せなかったので念のため残した。保存先は、書いた内容。
    /// `fp` は、書いた内容と保存先が一致したことを確かめられたときの保存先の指紋
    Preserved {
        backup: PathBuf,
        changed: bool,
        fp: Option<Fingerprint>,
    },
}

/// `atomic_write` の本体。一時ファイル・控えの名前を指定する。
///
/// 書いた後の確認: 置き換えの後で保存先の内容を読み直し、書いた内容の要約と比べる。
/// 同じときだけ、そのとき取った指紋を「自分が書いたもの」として返す。属性 (更新日時・
/// ファイルの識別子) は比べない (ネットワークドライブでは、書いたときと違う値で返ることがある)。
/// 同期ツールなどが別の内容へ差し替えていれば要約が違うので、他者の版を覚えることは無い。
/// 置き換えの前に一時ファイルのハンドルから取った指紋は、食い違いを記録する (`RSE_TRACE`) ためだけに使う
fn atomic_write_at(
    path: &Path,
    bytes: &[u8],
    want: u64,
    expect: &Expect,
    temp: &Path,
    backup: &Path,
) -> Result<Written, WriteError> {
    let existing = std::fs::metadata(path).ok();
    if let Some(m) = &existing {
        if m.permissions().readonly() {
            return Err(WriteError::Failed("ファイルが読み取り専用です".into()));
        }
    }
    // 一時ファイルは、自分で作れたとき (create_new が成功したとき) だけ削除の対象にする。
    // すでに同じ名前のファイルがあった場合は、他のファイルなので触らずに失敗する。
    // 既存のファイルの上書きでは、置き換えまでの間 (と、異常終了で残った場合) に、
    // 新しい内容を他のユーザーが読めないよう、自分だけが開ける設定で作る
    let mut f = create_temp(temp, existing.is_some()).map_err(failed)?;
    let written = f.write_all(bytes).and_then(|_| f.sync_all());
    let wrote = written
        .is_ok()
        .then(|| Fingerprint::from_file(&f))
        .flatten()
        .map(|mut w| {
            w.digest = Some(want);
            w
        });
    drop(f);
    if let Err(e) = written {
        remove_own_temp(temp);
        return Err(failed(e));
    }
    // 置き換えの直前の確認 (承知した状態から変わっていないか)
    if !expectation_holds(path, expect) {
        remove_own_temp(temp);
        return Err(WriteError::Conflict);
    }
    #[cfg(test)]
    test_hooks::run_before_replace(path);
    let preserved = replace_file(path, temp, backup, existing.is_some(), expect)?;
    // 保存先の内容を実際に読んで、書いた内容の要約と比べる。内容が同じなら、保存できている。
    // 属性 (更新日時・識別子) は比べない: ネットワークドライブでは、置き換えの直後に、
    // 書いたときと違う値 (サーバーの値・覚えておいた古い値) で返ることがある。
    // 同期ツールなどが同じ内容で差し替えても、失うものは無い。
    // 読めない・食い違うときは、少し待って確かめ直す (ウイルス対策ソフトなどが一瞬だけ
    // 開いていることがある)。最後まで確かめられなければ、確かめられなかったものとして扱う
    let mut state = None;
    let mut waits = VERIFY_RETRY_MS.iter();
    loop {
        #[cfg(test)]
        let now = if test_hooks::post_save_unreadable(false) { None } else { fingerprint_digested(path) };
        #[cfg(not(test))]
        let now = fingerprint_digested(path);
        match &now {
            Some(n) if n.digest == Some(want) => {
                if wrote.as_ref() != Some(n) {
                    trace(&format!(
                        "保存の後: 属性は書いたときと違うが内容は同じ ({}) 書いたとき={:?} いま={:?}",
                        path.display(),
                        wrote.as_ref().map(|w| w.to_record()),
                        n.to_record()
                    ));
                }
                state = now;
                break;
            }
            // 読み切って内容が違う: 確かめ直しても変わらない (ファイル全体を何度も読まない)
            Some(n) if n.digest.is_some() => {
                trace(&format!("保存の後: 内容が書いたものと違う ({}) いま={}", path.display(), n.to_record()));
                break;
            }
            // 開けた・途中で読めなかった、または開けなかった: 少し待って確かめ直す
            Some(_) => trace(&format!("保存の後: 保存先を途中までしか読めない ({})", path.display())),
            None => trace(&format!("保存の後: 保存先を開けない ({})", path.display())),
        }
        match waits.next() {
            Some(&ms) => std::thread::sleep(std::time::Duration::from_millis(ms)),
            None => break,
        }
    }
    #[cfg(test)]
    test_hooks::post_save_unreadable(true);
    Ok(match (preserved, state) {
        (Some(Kept { backup, changed }), fp) => Written::Preserved { backup, changed, fp },
        (None, Some(now)) => Written::Verified(now),
        (None, None) => Written::Unverified,
    })
}

/// 読み込みの失敗
#[derive(Debug)]
pub enum LoadError {
    Message(String),
    /// UTF-32 の BOM。`as_utf16` は、UTF-16 LE (BOM 付き) としても読めるときの文字コード
    Utf32 {
        name: &'static str,
        as_utf16: Option<Enc>,
    },
}

impl LoadError {
    pub fn message(&self) -> String {
        match self {
            LoadError::Message(m) => m.clone(),
            LoadError::Utf32 { name, .. } => format!(
                "{name} のファイルには対応していません。\nUTF-16 / UTF-8 / Shift_JIS などに変換してから開いてください。"
            ),
        }
    }
}

impl From<String> for LoadError {
    fn from(s: String) -> Self {
        LoadError::Message(s)
    }
}

/// 読み込んだ結果
pub struct Loaded {
    /// 改行を LF に統一した本文
    pub text: String,
    pub enc: Enc,
    /// 先頭の改行で判定した改行コード
    pub eol: Eol,
    /// 改行コードが混在していたか
    pub mixed_eol: bool,
    /// デコードできないバイトがあった (U+FFFD に置き換わっている) か
    pub lossy: bool,
    /// 読み込んだ時点のファイルの指紋
    pub fingerprint: Option<Fingerprint>,
    /// 本文のもとになったバイト列 (DataClasys で復号したものは、復号後) の要約。
    /// 保存のときに、ディスクの変更が「暗号化し直されただけ」かの判定に使う
    pub plain_digest: u64,
    /// DataClasys で復号して読み込んだか
    pub decrypted: bool,
    /// 利用者に知らせること (DataClasys で復号した一時ファイルを削除できなかった、など)。
    /// 文書は開いたうえで、知らせる
    pub notice: Option<String>,
}

/// ファイルを読み込んでデコードする (`load_with`。テストでは、実機の DataClasys を使う `load`)
#[cfg(test)]
pub fn load(path: &Path, forced: Option<Enc>) -> Result<Loaded, LoadError> {
    load_with(path, forced, false, &dataclasys::Env::system(dataclasys::LOAD_TIMEOUT))
}

/// ファイルを読み込んでデコードする (バックグラウンドのスレッドから呼ぶ)。
/// `forced` を指定すると、その文字コードで読む。失敗は表示用のメッセージで返す。
/// `env` は DataClasys の復号の環境。クライアントがあり、内容が文字に見えないときは、
/// 複写を復号した内容を読み込む (元のファイルは書き換えない)。
/// `known_encrypted` は、復号して開いた文書の開き直し。文字コードを UTF-16 と指定していても、
/// 先に復号してから、指定の文字コードを適用する
pub fn load_with(
    path: &Path,
    forced: Option<Enc>,
    known_encrypted: bool,
    env: &dataclasys::Env,
) -> Result<Loaded, LoadError> {
    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    // 読み込み前の指紋 (読み込み中に変更されたら、次の保存で検出できる)
    let meta = file.metadata().map_err(|e| e.to_string())?;
    let mut fp = Fingerprint::from_file(&file);
    let mut bytes: Vec<u8> = Vec::new();
    bytes
        .try_reserve_exact(usize::try_from(meta.len()).unwrap_or(usize::MAX))
        .map_err(|_| "メモリが足りないため、ファイルを読み込めません".to_string())?;
    file.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    // 読んだ内容の要約 (退避した控えを消してよいかの最後の確認に使う)
    let disk_digest = content_digest(&bytes);
    if let Some(fp) = fp.as_mut() {
        fp.digest = Some(disk_digest);
    }
    // DataClasys で暗号化されたファイルは、復号した内容を開く (元のファイルは書き換えない)。
    // 復号するのは、いま読んだ内容 (指紋・要約と同じ版)。文字コードを UTF-16 と指定して開くときは、
    // 文字のファイルとして扱う (BOM なしの UTF-16 は NUL を含み、暗号文に見えてしまう)。
    // ただし、復号して開いた文書の開き直し (`known_encrypted`) では、先に復号する
    let mut plain_digest = disk_digest;
    let mut decrypted = false;
    let mut notice = None;
    let forced_utf16 = matches!(
        forced,
        Some(Enc::Utf16Le | Enc::Utf16Be | Enc::Utf16LeNoBom | Enc::Utf16BeNoBom)
    );
    // 復号して開いた履歴があるのに、いまの内容が文字に見えず復号もできないときは、
    // 暗号文を本文として取り込まずに中止する
    if known_encrypted && !env.available() && !dataclasys::looks_like_text(&bytes) {
        return Err(LoadError::Message(
            "DataClasys のクライアントが見つからないため、暗号化されたファイルを開き直せません（暗号文を本文として読み込まないよう中止しました）"
                .to_string(),
        ));
    }
    if env.available() && (known_encrypted || !forced_utf16) && !dataclasys::looks_like_text(&bytes) {
        let name = path.file_name().unwrap_or_else(|| std::ffi::OsStr::new("file"));
        let (result, removal_notice) = dataclasys::decrypt_bytes_notice(&bytes, name, env);
        let plain = result.map_err(|detail| {
            // 復号に失敗しても、平文の作業コピーを消せなかったことは知らせる
            let extra = removal_notice
                .as_deref()
                .map(|n| format!("
{n}"))
                .unwrap_or_default();
            LoadError::Message(format!(
                "DataClasys の復号に失敗しました（暗号化されていないバイナリファイルの可能性もあります）:
{detail}{extra}"
            ))
        })?;
        bytes = plain;
        notice = removal_notice;
        plain_digest = content_digest(&bytes);
        decrypted = true;
    }
    if forced.is_none() {
        if let Some(name) = encoding::unsupported_bom(&bytes) {
            return Err(LoadError::Utf32 {
                name,
                as_utf16: encoding::utf16_alternative(&bytes),
            });
        }
    }
    let enc = forced.unwrap_or_else(|| encoding::detect(&bytes));
    let (text, lossy) = encoding::decode(&bytes, enc);
    drop(bytes);
    let eol = encoding::detect_eol(&text);
    let mixed_eol = encoding::eol_mixed(&text);
    Ok(Loaded {
        text: encoding::normalize_eol(text),
        enc,
        eol,
        mixed_eol,
        lossy,
        fingerprint: fp,
        plain_digest,
        decrypted,
        notice,
    })
}

#[cfg(test)]
mod tests {

    /// 自動退避に書く指紋の形: 読み戻すと同じ。壊れた値は `None` (パニックしない)
    #[test]
    fn fingerprint_record_roundtrip_and_rejects_garbage() {
        let d = std::env::temp_dir().join(format!("rs_editor_fp_{}", std::process::id()));
        std::fs::write(&d, b"abc").unwrap();
        let fp = fingerprint_digested(&d).unwrap();
        let back = Fingerprint::from_record(&fp.to_record()).unwrap();
        assert_eq!(back, fp);
        assert_eq!(back.digest, fp.digest);
        let _ = std::fs::remove_file(&d);
        assert!(Fingerprint::from_record("3 - - -").is_some());
        for bad in [
            "",
            "x - - -",
            "3 - - - extra",
            "3 18446744073709551615.1000000000 - -",
            "3 1.99999999999 - -",
            "3 1 - -",
            "3 - x -",
            "3 - - 1",
            "3 - - a:b",
        ] {
            assert!(Fingerprint::from_record(bad).is_none(), "{bad}");
        }
    }
    use super::*;

    /// テストごとの作業フォルダ (終わると削除)
    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let n = TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "rs_editor_test_{}_{}",
                std::process::id(),
                n
            ));
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
        fn file(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
        /// 取り残された一時ファイル・控え
        fn leftovers(&self) -> Vec<String> {
            std::fs::read_dir(&self.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with(".rse-"))
                .collect()
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            if let Ok(rd) = std::fs::read_dir(&self.0) {
                for e in rd.flatten() {
                    let p = e.path();
                    if let Ok(m) = std::fs::metadata(&p) {
                        let mut perm = m.permissions();
                        perm.set_readonly(false);
                        let _ = std::fs::set_permissions(&p, perm);
                    }
                }
            }
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write(p: &Path, bytes: &[u8]) -> Result<(), WriteError> {
        atomic_write(p, bytes, &Expect::Any).map(|_| ())
    }

    #[test]
    fn atomic_write_replaces_and_creates() {
        let d = TempDir::new();
        let p = d.file("a.txt");
        write(&p, b"first").unwrap(); // 新規
        assert_eq!(std::fs::read(&p).unwrap(), b"first");
        write(&p, b"second, longer").unwrap(); // 置き換え
        assert_eq!(std::fs::read(&p).unwrap(), b"second, longer");
        write(&p, b"x").unwrap(); // 短くなっても残らない
        assert_eq!(std::fs::read(&p).unwrap(), b"x");
        // 一時ファイルも、置き換えのときの控えも残らない
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
        let names: Vec<_> = std::fs::read_dir(&d.0).unwrap().collect();
        assert_eq!(names.len(), 1);
    }

    #[test]
    fn atomic_write_failure_keeps_original_and_cleans_up() {
        let d = TempDir::new();
        // 保存先のフォルダが無い
        assert!(write(&d.file("nodir/a.txt"), b"x").is_err());
        // 読み取り専用のファイルには書けず、中身はそのまま
        let p = d.file("ro.txt");
        std::fs::write(&p, b"original").unwrap();
        let mut perm = std::fs::metadata(&p).unwrap().permissions();
        perm.set_readonly(true);
        std::fs::set_permissions(&p, perm).unwrap();
        assert!(write(&p, b"new").is_err());
        assert_eq!(std::fs::read(&p).unwrap(), b"original");
        assert!(d.leftovers().is_empty());
    }

    /// すでにある同じ名前のファイル (他のプログラムのもの) は、一時ファイルとして
    /// 使わず、削除もしない
    #[test]
    fn existing_temp_name_is_never_deleted() {
        let d = TempDir::new();
        let p = d.file("a.txt");
        std::fs::write(&p, b"original").unwrap();
        let temp = d.file(".a.txt.1.1.rstmp");
        let backup = d.file(".a.txt.1.1.rsbak");
        std::fs::write(&temp, b"someone else's file").unwrap();
        let r = atomic_write_at(&p, b"new", content_digest(b"new"), &Expect::Any, &temp, &backup);
        assert!(matches!(r, Err(WriteError::Failed(_))), "{r:?}");
        assert_eq!(std::fs::read(&temp).unwrap(), b"someone else's file");
        assert_eq!(std::fs::read(&p).unwrap(), b"original");
        // 新規ファイルへの保存でも同じ
        let q = d.file("new.txt");
        let r = atomic_write_at(&q, b"new", content_digest(b"new"), &Expect::Any, &temp, &backup);
        assert!(r.is_err());
        assert!(!q.exists());
        assert_eq!(std::fs::read(&temp).unwrap(), b"someone else's file");
    }

    /// 置き換えの直前に保存先が変わっていたら、何も置き換えず、一時ファイルも残さない
    #[test]
    fn expectation_is_checked_before_replace() {
        let d = TempDir::new();
        let p = d.file("a.txt");
        std::fs::write(&p, b"one").unwrap();
        let seen = fingerprint(&p);
        // 承知した状態のままなら書ける
        atomic_write(&p, b"two", &Expect::Is(seen.clone())).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"two");
        // 承知した後に変わった (大きさが違う)
        let r = atomic_write(&p, b"three", &Expect::Is(seen));
        assert_eq!(r, Err(WriteError::Conflict));
        assert_eq!(std::fs::read(&p).unwrap(), b"two");
        // 存在しないはずなのに、ある
        let r = atomic_write(&p, b"x", &Expect::Is(None));
        assert_eq!(r, Err(WriteError::Conflict));
        assert_eq!(std::fs::read(&p).unwrap(), b"two");
        // 存在するはずなのに、消えた
        let gone = fingerprint(&p);
        std::fs::remove_file(&p).unwrap();
        assert_eq!(
            atomic_write(&p, b"x", &Expect::Is(gone)),
            Err(WriteError::Conflict)
        );
        assert!(!p.exists());
        assert!(d.leftovers().is_empty());
        // 存在しないことを承知して新規に作れる。作った後は Is(None) では書けない
        atomic_write(&p, b"fresh", &Expect::Is(None)).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"fresh");
    }

    /// 保存先を (削除を許さない共有モードで) 開いたまま `hold_ms` 待ってから閉じるスレッド
    #[cfg(windows)]
    fn hold_open(p: &Path, hold_ms: u64) -> std::thread::JoinHandle<()> {
        use std::os::windows::fs::OpenOptionsExt;
        let f = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1) // FILE_SHARE_READ のみ (FILE_SHARE_DELETE なし)
            .open(p)
            .unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(hold_ms));
            drop(f);
        })
    }

    /// 他のプログラムが保存先を一瞬だけ開いていても、待ってやり直して保存できる
    #[cfg(windows)]
    #[test]
    fn replace_retries_while_target_is_briefly_locked() {
        let d = TempDir::new();
        let p = d.file("a.txt");
        std::fs::write(&p, b"original").unwrap();
        let seen = fingerprint_digested(&p);
        let h = hold_open(&p, 200);
        let r = atomic_write(&p, b"new content", &Expect::Is(seen)).unwrap();
        h.join().unwrap();
        assert!(matches!(r, Written::Verified(_)), "{r:?}");
        assert_eq!(std::fs::read(&p).unwrap(), b"new content");
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
    }

    /// 待ちの上限を超えて開かれたままなら、失敗し、元のファイルも残る
    #[cfg(windows)]
    #[test]
    fn replace_gives_up_when_target_stays_locked() {
        let d = TempDir::new();
        let p = d.file("a.txt");
        std::fs::write(&p, b"original").unwrap();
        let h = hold_open(&p, 3000);
        let r = atomic_write(&p, b"new content", &Expect::Any);
        assert!(matches!(r, Err(WriteError::Failed(_))), "{r:?}");
        h.join().unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"original");
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
    }

    /// 新規ファイルの作成は、同じ名前のファイルを上書きしない (Windows: REPLACE_EXISTING なし)
    #[test]
    fn new_file_never_overwrites_a_late_arrival() {
        let d = TempDir::new();
        let p = d.file("late.txt");
        // 保存先が無い状態で書き始め、置き換えの直前に他のプログラムが作ったと見なす
        let temp = d.file(".late.1.rstmp");
        let backup = d.file(".late.1.rsbak");
        let existing_before = std::fs::metadata(&p).ok();
        assert!(existing_before.is_none());
        // replace_file を直接呼んで「確認の後に作られた」状況を再現する
        std::fs::write(&temp, b"mine").unwrap();
        std::fs::write(&p, b"theirs").unwrap();
        let r = replace_file(&p, &temp, &backup, false, &Expect::Any);
        assert_eq!(r, Err(WriteError::Conflict));
        assert_eq!(std::fs::read(&p).unwrap(), b"theirs");
        assert!(!temp.exists(), "自分の一時ファイルは片付ける");
    }

    /// 置き換えに失敗した後の後始末 (ERROR_UNABLE_TO_MOVE_REPLACEMENT_2 = 1177 の状態):
    /// 元のファイルが控えの名前に移ったままなら元の名前へ戻し、自分の一時ファイルを消す
    #[test]
    fn recovery_restores_original_from_backup() {
        let d = TempDir::new();
        let (target, temp, backup) = (d.file("a.txt"), d.file("a.rstmp"), d.file("a.rsbak"));
        std::fs::write(&temp, b"new").unwrap();
        std::fs::write(&backup, b"original").unwrap();
        let e = io::Error::from_raw_os_error(1177);
        let r = recover_failed_replace(&target, &temp, &backup, &e);
        assert!(matches!(r, WriteError::Failed(_)));
        assert_eq!(std::fs::read(&target).unwrap(), b"original");
        assert!(!backup.exists() && !temp.exists());
    }

    /// 1176 (控えを指定したので、新旧とも元の名前のまま): 一時ファイルだけを消す
    #[test]
    fn recovery_keeps_original_when_nothing_moved() {
        let d = TempDir::new();
        let (target, temp, backup) = (d.file("a.txt"), d.file("a.rstmp"), d.file("a.rsbak"));
        std::fs::write(&target, b"original").unwrap();
        std::fs::write(&temp, b"new").unwrap();
        let e = io::Error::from_raw_os_error(1176);
        let r = recover_failed_replace(&target, &temp, &backup, &e);
        assert!(matches!(r, WriteError::Failed(m) if m.contains("名前を付けて保存")));
        assert_eq!(std::fs::read(&target).unwrap(), b"original");
        assert!(!temp.exists());
    }

    /// 戻せない・状態が想定外のときは、何も消さず、残っているファイルの場所を知らせる
    #[test]
    fn recovery_never_deletes_when_it_cannot_restore() {
        let d = TempDir::new();
        let (temp, backup) = (d.file("a.rstmp"), d.file("a.rsbak"));
        std::fs::write(&temp, b"new").unwrap();
        std::fs::write(&backup, b"original").unwrap();
        // 元の名前を戻せない (保存先の場所が存在しない)
        let target = d.file("nodir/a.txt");
        let e = io::Error::from_raw_os_error(1177);
        match recover_failed_replace(&target, &temp, &backup, &e) {
            WriteError::Failed(m) => {
                assert!(m.contains(&backup.display().to_string()), "{m}");
                assert!(m.contains(&temp.display().to_string()), "{m}");
            }
            r => panic!("{r:?}"),
        }
        assert_eq!(std::fs::read(&temp).unwrap(), b"new");
        assert_eq!(std::fs::read(&backup).unwrap(), b"original");
        // 保存先も控えもある (想定外): どちらも消さない
        let target = d.file("b.txt");
        std::fs::write(&target, b"something").unwrap();
        assert!(matches!(
            recover_failed_replace(&target, &temp, &backup, &e),
            WriteError::Failed(_)
        ));
        assert!(temp.exists() && backup.exists() && target.exists());
    }

    #[test]
    fn fingerprint_detects_change_and_deletion() {
        let d = TempDir::new();
        let p = d.file("f.txt");
        std::fs::write(&p, b"abc").unwrap();
        let fp = fingerprint(&p).unwrap();
        assert!(!changed_since(&fp, &p));
        std::fs::write(&p, b"abcdef").unwrap();
        assert!(changed_since(&fp, &p), "大きさが変わった");
        let fp2 = fingerprint(&p).unwrap();
        std::fs::remove_file(&p).unwrap();
        assert!(changed_since(&fp2, &p), "削除された");
        assert!(fingerprint(&p).is_none());
    }

    /// 大きさも更新日時も同じで、別のファイルに差し替えられた場合も検出する (Windows)
    #[cfg(windows)]
    #[test]
    fn fingerprint_detects_same_size_same_mtime_replacement() {
        let d = TempDir::new();
        let a = d.file("a.txt");
        let b = d.file("b.txt");
        std::fs::write(&a, b"abc").unwrap();
        std::fs::write(&b, b"xyz").unwrap();
        let fp = fingerprint(&a).unwrap();
        let mtime = std::fs::metadata(&a).unwrap().modified().unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&b)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        std::fs::rename(&b, &a).unwrap(); // a を同じ大きさ・同じ日時の別ファイルに差し替え
        let after = fingerprint(&a).unwrap();
        assert_eq!(after.len, fp.len);
        assert_eq!(after.modified, fp.modified);
        assert!(changed_since(&fp, &a), "ファイルの識別子の違いで検出する");
    }

    /// 数えるだけの代役で復号する環境 (呼ばれた回数も返す)
    fn counting_env(root: &Path) -> (dataclasys::Env, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c2 = calls.clone();
        let runner: std::sync::Arc<dataclasys::Runner> = std::sync::Arc::new(move |_c, f, _t| {
            c2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let b = std::fs::read(f).map_err(|e| e.to_string())?;
            let p = dataclasys::test_support::decrypt(&b).ok_or("暗号文ではない")?;
            std::fs::write(f, p).map_err(|e| e.to_string())
        });
        let env = dataclasys::Env {
            client: Some(PathBuf::from("fake.exe")),
            runner,
            timeout: std::time::Duration::from_secs(10),
            poll: std::time::Duration::from_millis(20),
            root: root.join("work"),
        };
        (env, calls)
    }

    fn utf16le(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
    }

    /// 復号して開いた文書を UTF-16 を指定して開き直すとき: 先に復号してから、指定の文字コードを適用する
    #[test]
    fn forced_utf16_reopen_of_decrypted_document_decrypts_first() {
        let d = TempDir::new();
        let text = "UTF-16 body text for the test\r\nsecond line of the file.\r\n";
        let p = d.file("enc.txt");
        std::fs::write(&p, dataclasys::test_support::encrypt(&utf16le(text))).unwrap();
        let (env, calls) = counting_env(&d.0);
        let l = load_with(&p, Some(Enc::Utf16LeNoBom), true, &env).unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1, "復号のクライアントが呼ばれる");
        assert!(l.decrypted);
        assert_eq!(l.text, text.replace("\r\n", "\n"));
        assert_eq!(l.enc, Enc::Utf16LeNoBom);
        // 復号済みと知らない (ふつうの) 指定では、従来どおり復号しない
        let (env2, calls2) = counting_env(&d.0);
        let l2 = load_with(&p, Some(Enc::Utf16LeNoBom), false, &env2).unwrap();
        assert_eq!(calls2.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(!l2.decrypted);
    }

    /// 復号済みの履歴があるのに、いまの内容が暗号文でクライアントも無いときは、
    /// 暗号文を本文として取り込まずに中止する
    #[test]
    fn known_encrypted_reload_without_client_aborts() {
        let d = TempDir::new();
        let p = d.file("enc.txt");
        std::fs::write(&p, dataclasys::test_support::encrypt(&utf16le("secret body text for test\r\n"))).unwrap();
        let (mut env, calls) = counting_env(&d.0);
        env.client = None;
        let e = load_with(&p, Some(Enc::Utf16LeNoBom), true, &env).err().expect("中止する");
        assert!(matches!(&e, LoadError::Message(m) if m.contains("見つからない")));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        // 復号済みの履歴がなければ、従来どおり読む (文字のファイルとして扱う)
        assert!(load_with(&p, Some(Enc::Utf16LeNoBom), false, &env).is_ok());
        // 復号済みの履歴があっても、平文なら読める
        let q = d.file("plain.txt");
        std::fs::write(&q, "plain\n").unwrap();
        assert!(load_with(&q, None, true, &env).is_ok());
    }

    /// 復号に失敗し、さらに作業コピーも消せないとき: エラーに削除失敗の知らせ (作業パス) を含める
    #[cfg(windows)]
    #[test]
    fn decrypt_failure_with_removal_failure_reports_both() {
        use std::os::windows::fs::OpenOptionsExt;
        let d = TempDir::new();
        let p = d.file("enc.txt");
        std::fs::write(&p, dataclasys::test_support::encrypt(b"x")).unwrap();
        let held: std::sync::Arc<std::sync::Mutex<Option<std::fs::File>>> = Default::default();
        let h2 = held.clone();
        let runner: std::sync::Arc<dataclasys::Runner> = std::sync::Arc::new(move |_c, f, _t| {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .share_mode(0)
                .open(f.parent().unwrap().join("held.lock"))
                .map_err(|e| e.to_string())?;
            *h2.lock().unwrap() = Some(file);
            Err("終了コード 9".into())
        });
        let env = dataclasys::Env {
            client: Some(PathBuf::from("fake.exe")),
            runner,
            timeout: std::time::Duration::from_secs(5),
            poll: std::time::Duration::from_millis(20),
            root: d.0.join("work"),
        };
        let e = load_with(&p, None, false, &env).err().expect("失敗する");
        let LoadError::Message(m) = e else { panic!("メッセージのエラーのはず") };
        assert!(m.contains("終了コード 9"), "{m}");
        assert!(m.contains("復号した一時ファイルを削除できませんでした"), "{m}");
        assert!(m.contains("work"), "作業パスを含む: {m}");
        held.lock().unwrap().take();
        dataclasys::retry_pending_removals();
    }

    /// 暗号化されていない BOM なしの UTF-16 を UTF-16 と指定して開くとき: クライアントは呼ばない
    #[test]
    fn forced_utf16_of_plain_bomless_file_does_not_call_client() {
        let d = TempDir::new();
        let text = "日本語だけの文章です。\r\n";
        let p = d.file("plain16.txt");
        std::fs::write(&p, utf16le(text)).unwrap();
        let (env, calls) = counting_env(&d.0);
        let l = load_with(&p, Some(Enc::Utf16LeNoBom), false, &env).unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0, "クライアントは呼ばれない");
        assert!(!l.decrypted);
        assert_eq!(l.text, text.replace("\r\n", "\n"));
    }

    #[test]
    fn load_reports_flags() {
        let d = TempDir::new();
        // BOM 付き UTF-8 + 不正なバイト 0xFF
        let p = d.file("bad.txt");
        std::fs::write(&p, [0xEF, 0xBB, 0xBF, b'a', 0xFF, b'b']).unwrap();
        let l = load(&p, None).unwrap();
        assert_eq!(l.enc, Enc::Utf8Bom);
        assert!(l.lossy);
        assert_eq!(l.text, "a\u{fffd}b");
        assert!(l.fingerprint.is_some());
        // 混在した改行
        let p = d.file("mixed.txt");
        std::fs::write(&p, b"a\r\nb\nc\r").unwrap();
        let l = load(&p, None).unwrap();
        assert!(l.mixed_eol && !l.lossy);
        assert_eq!(l.eol, Eol::CrLf);
        assert_eq!(l.text, "a\nb\nc\n");
        // UTF-32 は未対応 (UTF-16 としても読める形なので、その選択肢を添える)
        let p = d.file("u32.txt");
        std::fs::write(&p, [0xFF, 0xFE, 0, 0, b'a', 0, 0, 0]).unwrap();
        match load(&p, None) {
            Err(LoadError::Utf32 { name, as_utf16 }) => {
                assert_eq!(name, "UTF-32 LE");
                assert_eq!(as_utf16, Some(Enc::Utf16Le));
            }
            _ => panic!("UTF-32 として断るはず"),
        }
        // 先頭が U+0000 の UTF-16 LE (BOM + NUL + 'A') は UTF-32 ではない
        let p = d.file("u16nul.txt");
        std::fs::write(&p, [0xFF, 0xFE, 0x00, 0x00, 0x41, 0x00]).unwrap();
        let l = load(&p, None).unwrap();
        assert_eq!(l.enc, Enc::Utf16Le);
        assert_eq!(l.text, "\u{0}A");
        // UTF-16 として開く (文字コードを指定)
        let p = d.file("u32b.txt");
        std::fs::write(&p, [0xFF, 0xFE, 0, 0, b'a', 0, 0, 0]).unwrap();
        let l = load(&p, Some(Enc::Utf16Le)).unwrap();
        assert_eq!(l.text, "\u{0}a\u{0}");
        // 存在しない
        assert!(load(&d.file("none.txt"), None).is_err());
        // 文字コードを指定
        let p = d.file("sjis.txt");
        std::fs::write(&p, encoding::encode("日本語", Enc::Legacy(encoding_rs::SHIFT_JIS)).0)
            .unwrap();
        let l = load(&p, Some(Enc::Legacy(encoding_rs::SHIFT_JIS))).unwrap();
        assert_eq!(l.text, "日本語");
    }

    #[test]
    fn path_key_identifies_same_file() {
        let d = TempDir::new();
        let p = d.file("Case.txt");
        std::fs::write(&p, b"x").unwrap();
        let dotted = d.0.join(".").join("Case.txt");
        assert_eq!(path_key(&p), path_key(&dotted));
        if cfg!(windows) {
            assert_eq!(path_key(&p), path_key(&d.file("CASE.TXT")));
        }
        std::fs::write(d.file("other.txt"), b"y").unwrap();
        assert_ne!(path_key(&p), path_key(&d.file("other.txt")));
    }

    /// 書いた直後の保存先は、一時ファイルのハンドルから取った指紋と全項目が一致する
    /// (置き換えの後も、大きさ・更新日時・ファイルの識別子が変わらない)
    #[test]
    fn written_state_is_verified_for_new_and_replaced_files() {
        let d = TempDir::new();
        let p = d.file("a.txt");
        // 新規
        let w = atomic_write(&p, b"first", &Expect::Is(None)).unwrap();
        assert_eq!(w, Written::Verified(fingerprint(&p).unwrap()));
        // 置き換え (ReplaceFileW を通る)
        let seen = fingerprint_digested(&p);
        let w = atomic_write(&p, b"second, longer", &Expect::Is(seen)).unwrap();
        assert_eq!(w, Written::Verified(fingerprint(&p).unwrap()));
        assert_eq!(std::fs::read(&p).unwrap(), b"second, longer");
        // 書いた後に他者が差し替えれば、書いたときの指紋とは一致しない
        let mine = fingerprint(&p).unwrap();
        std::fs::write(&p, b"someone else's version").unwrap();
        assert_ne!(fingerprint(&p).unwrap(), mine);
    }

    /// 置き換えの直後に保存先が別の版へ差し替わったら、`Unverified` になる (保存済みとは扱わない)
    #[test]
    fn same_length_overwrite_right_after_replace_is_unverified() {
        let d = TempDir::new();
        let p = d.file("a.txt");
        std::fs::write(&p, b"original").unwrap();
        let seen = fingerprint_digested(&p);
        test_hooks::after_replace(|t| {
            // 置き換えた一時ファイルの、大きさ・更新日時はそのままで、内容だけ差し替える
            let mtime = std::fs::metadata(t).unwrap().modified().unwrap();
            let f = std::fs::OpenOptions::new().write(true).open(t).unwrap();
            (&f).write_all(b"EXT!").unwrap();
            f.set_modified(mtime).unwrap();
        });
        let w = atomic_write(&p, b"mine", &Expect::Is(seen)).unwrap();
        assert_eq!(w, Written::Unverified);
        assert_eq!(std::fs::read(&p).unwrap(), b"EXT!");
    }

    /// 置き換えの直後に保存先が別の版へ差し替わったら、`Unverified` になる (保存済みとは扱わない)
    #[test]
    fn replaced_target_swapped_right_after_is_unverified() {
        let d = TempDir::new();
        let p = d.file("a.txt");
        std::fs::write(&p, b"original").unwrap();
        let seen = fingerprint_digested(&p);
        test_hooks::after_replace(|t| std::fs::write(t, b"synced by someone else").unwrap());
        let w = atomic_write(&p, b"mine", &Expect::Is(seen)).unwrap();
        assert_eq!(w, Written::Unverified);
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
    }

    /// 保存先の更新日時だけをずらす (内容はそのまま)
    fn shift_mtime(p: &Path) {
        let m = std::fs::metadata(p).unwrap().modified().unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(p).unwrap();
        f.set_modified(m - std::time::Duration::from_secs(7)).unwrap();
    }

    /// ネットワークドライブのように、置き換えの直後に保存先の属性 (更新日時) が書いたときと
    /// 違って返っても、内容が書いたものと同じなら保存済み
    #[test]
    fn attributes_differ_after_replace_but_content_same_is_verified() {
        let d = TempDir::new();
        let p = d.file("a.txt");
        std::fs::write(&p, b"original").unwrap();
        let seen = fingerprint_digested(&p);
        test_hooks::after_replace(shift_mtime);
        let w = atomic_write(&p, b"mine", &Expect::Is(seen)).unwrap();
        assert_eq!(w, Written::Verified(fingerprint(&p).unwrap()));
        assert_eq!(std::fs::read(&p).unwrap(), b"mine");
    }

    /// 承知した後に属性 (更新日時) だけが変わり、内容は同じ: 衝突にしない。
    /// 置き換えで退避した控えも、内容が同じなので残さない
    #[test]
    fn attributes_differ_before_replace_but_content_same_is_not_a_conflict() {
        let d = TempDir::new();
        let p = d.file("a.txt");
        std::fs::write(&p, b"original").unwrap();
        let seen = fingerprint_digested(&p);
        shift_mtime(&p);
        let w = atomic_write(&p, b"mine", &Expect::Is(seen.clone())).unwrap();
        assert!(matches!(w, Written::Verified(_)), "{w:?}");
        // 置き換えの直前に属性だけ変わっても、控えは残さない
        let seen = fingerprint_digested(&p);
        test_hooks::before_replace(shift_mtime);
        let w = atomic_write(&p, b"mine 2", &Expect::Is(seen)).unwrap();
        assert!(matches!(w, Written::Verified(_)), "{w:?}");
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
        // 要約を知らない指紋では、これまでどおり衝突
        let bare = fingerprint(&p);
        shift_mtime(&p);
        assert_eq!(atomic_write(&p, b"x", &Expect::Is(bare)), Err(WriteError::Conflict));
    }

    /// 控えの名前がリンクなら、リンク先の内容が同じでも消さない (リンク先を消さない)
    #[cfg(windows)]
    #[test]
    fn backup_that_is_a_link_is_not_removed() {
        let d = TempDir::new();
        let real = d.file("real.txt");
        std::fs::write(&real, b"same").unwrap();
        let link = d.file("link.txt");
        match std::os::windows::fs::symlink_file(&real, &link) {
            Ok(()) => {}
            // リンクを作る権限が無い環境 (開発者モードでない) だけ飛ばす
            Err(e) if e.raw_os_error() == Some(1314) => return,
            Err(e) => panic!("リンクを作れない: {e}"),
        }
        let fp = fingerprint_digested(&real);
        assert_eq!(remove_backup_if_matches(&link, &Expect::Is(fp)), BackupCheck::Kept);
        assert_eq!(std::fs::read(&real).unwrap(), b"same");
        assert!(std::fs::symlink_metadata(&link).is_ok());
    }

    /// 先頭が文字なら要約だけ、そうでなければ内容も返す。要約は全体を読んだときと同じ
    #[test]
    fn read_unless_text_digests_text_without_keeping_it() {
        let d = TempDir::new();
        let p = d.file("t.txt");
        let text = "あいう\r\n".repeat(50_000).into_bytes();
        std::fs::write(&p, &text).unwrap();
        let Some(Peeked::Text(fp)) = read_unless_text(&p, 16, |_| true) else {
            panic!("文字のはず");
        };
        assert_eq!(fp.digest, Some(content_digest(&text)));
        let Some(Peeked::Bytes(b, fp)) = read_unless_text(&p, 16, |_| false) else {
            panic!("内容を返すはず");
        };
        assert_eq!(b, text);
        assert_eq!(fp.digest, Some(content_digest(&text)));
    }

    /// 控えがふつうのファイルなら、内容が同じときは消し、違うときは残す
    #[test]
    fn plain_backup_is_removed_only_when_content_matches() {
        let d = TempDir::new();
        let b = d.file("b.txt");
        std::fs::write(&b, b"same").unwrap();
        let fp = fingerprint_digested(&b);
        std::fs::write(&b, b"diff").unwrap();
        assert_eq!(remove_backup_if_matches(&b, &Expect::Is(fp)), BackupCheck::Differs);
        assert!(b.exists());
        let fp = fingerprint_digested(&b);
        assert_eq!(remove_backup_if_matches(&b, &Expect::Is(fp)), BackupCheck::Removed);
        assert!(!b.exists());
    }

    /// 置き換えで退避した控えを、ほかのプログラムが書き込み用に開いたままなら、内容が同じでも
    /// 消さずに残す (調べた後に書き足されるかもしれない)
    #[cfg(windows)]
    #[test]
    fn backup_held_open_for_writing_is_preserved() {
        let d = TempDir::new();
        let p = d.file("a.txt");
        std::fs::write(&p, b"original").unwrap();
        let seen = fingerprint_digested(&p);
        let held = std::rc::Rc::new(std::cell::RefCell::new(None));
        let h2 = held.clone();
        test_hooks::before_replace(move |t| {
            *h2.borrow_mut() = Some(std::fs::OpenOptions::new().write(true).open(t).unwrap());
        });
        let w = atomic_write(&p, b"mine", &Expect::Is(seen)).unwrap();
        let Written::Preserved { backup, changed, .. } = w else {
            panic!("残すはず: {w:?}");
        };
        assert!(!changed, "内容は同じ。安全に消せなかっただけ");
        drop(held.borrow_mut().take());
        assert_eq!(std::fs::read(&backup).unwrap(), b"original");
        assert_eq!(std::fs::read(&p).unwrap(), b"mine");
    }

    /// 最後の確認と置き換えの間に他のプログラムが書いた版は、控えと一緒に消さず、
    /// 見つけやすい名前で残す
    #[test]
    fn version_written_between_check_and_replace_is_preserved() {
        let d = TempDir::new();
        let p = d.file("a.txt");
        std::fs::write(&p, b"original").unwrap();
        let seen = fingerprint_digested(&p);
        test_hooks::before_replace(|t| std::fs::write(t, b"external version").unwrap());
        let w = atomic_write(&p, b"mine", &Expect::Is(seen)).unwrap();
        let Written::Preserved { backup, fp, changed } = w else {
            panic!("退避されるはず: {w:?}");
        };
        assert!(changed, "内容が違ったので残した");
        assert_eq!(std::fs::read(&p).unwrap(), b"mine");
        assert_eq!(std::fs::read(&backup).unwrap(), b"external version");
        assert_eq!(backup.parent(), p.parent());
        let name = backup.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("a (RsEditor 退避 ") && name.ends_with(").txt"), "{name}");
        assert!(!name.starts_with('.'), "隠しファイルにしない: {name}");
        assert_eq!(fp, fingerprint(&p), "保存先は書いた内容");
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
        // 2 回目 (同じ秒でも別の名前になる)
        let seen = fingerprint_digested(&p);
        test_hooks::before_replace(|t| std::fs::write(t, b"external 2").unwrap());
        let Written::Preserved { backup: b2, .. } =
            atomic_write(&p, b"mine 2", &Expect::Is(seen)).unwrap()
        else {
            panic!()
        };
        assert_ne!(b2, backup);
        assert_eq!(std::fs::read(&backup).unwrap(), b"external version");
        assert_eq!(std::fs::read(&b2).unwrap(), b"external 2");
    }

    /// 他のプログラムが、同じ長さの内容で保存先を上書きして更新日時を元に戻しても
    /// (大きさ・更新日時・ファイルの識別子は一致する)、その版を控えごと消さずに残す
    #[test]
    fn same_length_overwrite_with_restored_mtime_is_preserved() {
        let d = TempDir::new();
        let p = d.file("a.txt");
        std::fs::write(&p, b"original").unwrap();
        let seen = fingerprint_digested(&p);
        let mtime = std::fs::metadata(&p).unwrap().modified().unwrap();
        test_hooks::before_replace(move |t| {
            // 同じ場所へ、同じ長さの別の内容を書き、更新日時を戻す
            let f = std::fs::OpenOptions::new().write(true).open(t).unwrap();
            f.set_len(0).unwrap();
            (&f).write_all(b"EXTERNAL").unwrap();
            f.set_modified(mtime).unwrap();
        });
        let w = atomic_write(&p, b"mine", &Expect::Is(seen.clone())).unwrap();
        let Written::Preserved { backup, .. } = w else {
            panic!("退避されるはず: {w:?}");
        };
        assert_eq!(std::fs::read(&backup).unwrap(), b"EXTERNAL");
        assert_eq!(std::fs::read(&p).unwrap(), b"mine");
        // 前提の確認: 指紋 (属性) だけでは区別できない版だった
        assert_eq!(fingerprint(&backup), seen);
    }

    /// 内容の要約が分からない (承知した状態が属性だけの) ときは、控えを消さずに残す。
    /// 要約が分かっていて一致するふつうの保存では、控えは残らない
    #[test]
    fn backup_is_removed_only_when_digest_is_known_and_matches() {
        let d = TempDir::new();
        let p = d.file("a.txt");
        std::fs::write(&p, b"original").unwrap();
        // 要約あり: ふつうの保存。控えを残さない
        let w = atomic_write(&p, b"two", &Expect::Is(fingerprint_digested(&p))).unwrap();
        let Written::Verified(fp) = w else {
            panic!("{w:?}");
        };
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
        // 書いた内容の指紋にも要約が付くので、続けて保存しても控えを残さない
        let w = atomic_write(&p, b"three", &Expect::Is(Some(fp))).unwrap();
        assert!(matches!(w, Written::Verified(_)), "{w:?}");
        assert_eq!(std::fs::read(&p).unwrap(), b"three");
        let n = std::fs::read_dir(&d.0).unwrap().count();
        assert_eq!(n, 1, "控えは残らない");
        // 読み込んだ内容の指紋にも要約が付く
        let loaded = load(&p, None).unwrap();
        let w = atomic_write(&p, b"four", &Expect::Is(loaded.fingerprint)).unwrap();
        assert!(matches!(w, Written::Verified(_)), "{w:?}");
        assert_eq!(std::fs::read_dir(&d.0).unwrap().count(), 1);
        // 要約なし (不明): 消さずに残す
        let w = atomic_write(&p, b"five", &Expect::Is(fingerprint(&p))).unwrap();
        let Written::Preserved { backup, .. } = w else {
            panic!("{w:?}");
        };
        assert_eq!(std::fs::read(&backup).unwrap(), b"four");
    }

    /// 要約は、読み方 (区切り) によらず、バイト列だけで決まる
    #[test]
    fn digest_does_not_depend_on_chunking() {
        let d = TempDir::new();
        let p = d.file("big.bin");
        let bytes: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&p, &bytes).unwrap();
        assert_eq!(fingerprint_digested(&p).unwrap().digest, Some(content_digest(&bytes)));
        assert_ne!(content_digest(b"abc"), content_digest(b"abd"));
    }

    /// 退避の名前は 255 文字に収まる (元の名前を切り詰める)
    #[test]
    fn preserved_name_stays_within_limit() {
        let long = format!("{}.txt", "あ".repeat(240));
        let n = preserved_name(Path::new(&long), "20260101-000000", 0);
        assert!(name_fits(&n), "{}", n.encode_utf16().count());
        assert!(n.ends_with(" (RsEditor 退避 20260101-000000).txt"));
        let short = preserved_name(Path::new("memo.md"), "20260101-000000", 2);
        assert_eq!(short, "memo (RsEditor 退避 20260101-000000 2).md");
    }

    /// 255 文字に近い長いファイル名でも保存できる (一時ファイル・控えの名前は元の名前に依存しない)
    #[test]
    fn long_file_name_can_be_saved() {
        let d = TempDir::new();
        let name = format!("{}.txt", "a".repeat(246));
        assert_eq!(name.len(), 250);
        let p = d.file(&name);
        write(&p, b"first").unwrap(); // 新規
        write(&p, b"second").unwrap(); // 置き換え
        assert_eq!(std::fs::read(&p).unwrap(), b"second");
        assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
        // 一時ファイル・控えの名前は短く固定長
        let t = sibling_path(&p, "tmp");
        assert!(t.file_name().unwrap().len() < 40, "{t:?}");
    }

    /// 存在するファイルは識別子で比べる。同じファイルなら書き方が違っても一致し、
    /// 別のファイルは一致しない。存在しないものは、存在するものとは別 (パスだけで比べる)
    #[test]
    fn file_key_compares_identity() {
        let d = TempDir::new();
        let a = d.file("Case.txt");
        let b = d.file("other.txt");
        std::fs::write(&a, b"x").unwrap();
        std::fs::write(&b, b"x").unwrap(); // 内容・大きさが同じでも別のファイル
        let ka = FileKey::of(&a);
        assert!(!ka.same_as(&FileKey::of(&b)));
        assert!(ka.same_as(&FileKey::of(&d.0.join(".").join("Case.txt"))));
        #[cfg(windows)]
        {
            assert!(ka.id.is_some(), "Windows では識別子を取れる");
            assert!(ka.same_as(&FileKey::of(&d.file("CASE.TXT"))));
            // 識別子が違えば、パスが (大文字小文字を除いて) 同じでも別のファイルとして扱う
            // (大文字小文字を区別するフォルダの Readme.txt と README.txt を想定)
            let mut other = FileKey::of(&b);
            other.path = ka.path.clone();
            assert!(!ka.same_as(&other));
        }
        // 存在しないパス同士は、パスで比べる。存在するものとは別
        let (m1, m2) = (FileKey::of(&d.file("nope.txt")), FileKey::of(&d.file("NOPE.txt")));
        assert_eq!(m1.same_as(&m2), cfg!(windows));
        assert!(!m1.same_as(&ka));
        assert!(m1.same_as(&FileKey::of(&d.file("nope.txt"))));
    }

    /// Windows: 既存のファイルを上書きするときの一時ファイルは、自分だけが開ける保護された
    /// DACL で作られる。置き換えの後は、元のファイルの ACL が引き継がれる
    #[cfg(windows)]
    mod acl {
        use super::*;
        use windows_sys::Win32::Security::{
            AclSizeInformation, GetAce, GetAclInformation, GetFileSecurityW, GetLengthSid,
            GetSecurityDescriptorControl, GetSecurityDescriptorDacl, ACCESS_ALLOWED_ACE,
            ACE_HEADER, ACL, ACL_SIZE_INFORMATION, DACL_SECURITY_INFORMATION, SE_DACL_PROTECTED,
        };

        /// (DACL が保護されているか, 各 ACE の (種類, マスク, SID のバイト列))
        pub(super) fn dacl(path: &Path) -> (bool, Vec<(u8, u32, Vec<u8>)>) {
            let w = wide_path(path);
            // SAFETY: バッファの大きさは API に伝えたとおり。得たポインタはバッファの中を指す。
            unsafe {
                let mut need = 0u32;
                GetFileSecurityW(
                    w.as_ptr(),
                    DACL_SECURITY_INFORMATION,
                    std::ptr::null_mut(),
                    0,
                    &mut need,
                );
                let mut buf = vec![0u64; (need as usize).div_ceil(8).max(1)];
                let ok = GetFileSecurityW(
                    w.as_ptr(),
                    DACL_SECURITY_INFORMATION,
                    buf.as_mut_ptr().cast(),
                    (buf.len() * 8) as u32,
                    &mut need,
                );
                assert_ne!(ok, 0, "{}", io::Error::last_os_error());
                let sd = buf.as_mut_ptr().cast();
                let (mut control, mut rev) = (0u16, 0u32);
                assert_ne!(GetSecurityDescriptorControl(sd, &mut control, &mut rev), 0);
                let (mut present, mut defaulted) = (0i32, 0i32);
                let mut acl: *mut ACL = std::ptr::null_mut();
                assert_ne!(
                    GetSecurityDescriptorDacl(sd, &mut present, &mut acl, &mut defaulted),
                    0
                );
                let mut aces = Vec::new();
                if present != 0 && !acl.is_null() {
                    let mut info: ACL_SIZE_INFORMATION = std::mem::zeroed();
                    assert_ne!(
                        GetAclInformation(
                            acl,
                            (&mut info as *mut ACL_SIZE_INFORMATION).cast(),
                            std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                            AclSizeInformation,
                        ),
                        0
                    );
                    for i in 0..info.AceCount {
                        let mut ace: *mut std::ffi::c_void = std::ptr::null_mut();
                        assert_ne!(GetAce(acl, i, &mut ace), 0);
                        let hdr = *(ace as *const ACE_HEADER);
                        // 許可 (0) / 拒否 (1) の ACE は、ヘッダ・マスク・SID の順に並ぶ
                        let a = ace as *const ACCESS_ALLOWED_ACE;
                        let sid = std::ptr::addr_of!((*a).SidStart) as *mut std::ffi::c_void;
                        let len = GetLengthSid(sid) as usize;
                        let bytes = std::slice::from_raw_parts(sid as *const u8, len).to_vec();
                        aces.push((hdr.AceType, (*a).Mask, bytes));
                    }
                }
                (control & SE_DACL_PROTECTED != 0, aces)
            }
        }

        #[test]
        fn temp_file_for_existing_target_is_private() {
            let d = TempDir::new();
            let t = d.file(".rse-1-1.tmp");
            drop(create_temp(&t, true).unwrap());
            let (protected, aces) = dacl(&t);
            assert!(protected, "親フォルダの ACL を継承しない");
            assert_eq!(aces.len(), 1, "許可は 1 件だけ: {aces:?}");
            assert_eq!(aces[0].0, 0, "許可の ACE");
            // 新規ファイル用 (private でない) は既定のまま (フォルダから継承する)
            let u = d.file(".rse-1-2.tmp");
            drop(create_temp(&u, false).unwrap());
            assert!(!dacl(&u).0);
            // すでにあれば失敗する (他のファイルを開かない)
            assert!(create_temp(&t, true).is_err());
        }

        #[test]
        fn replace_keeps_original_acl_and_cleans_up() {
            let d = TempDir::new();
            let p = d.file("a.txt");
            std::fs::write(&p, b"original").unwrap();
            // 元のファイルに、個別の ACE (Everyone の読み取り) を足す
            let out = std::process::Command::new("icacls")
                .arg(&p)
                .args(["/grant", "*S-1-1-0:(R)"])
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
            let before = dacl(&p);
            assert!(before.1.len() >= 2, "{before:?}");
            write(&p, b"new content").unwrap();
            assert_eq!(std::fs::read(&p).unwrap(), b"new content");
            assert_eq!(dacl(&p), before, "元のファイルの ACL が引き継がれる");
            assert!(d.leftovers().is_empty(), "{:?}", d.leftovers());
        }
    }
}
