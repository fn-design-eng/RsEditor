//! 単一インスタンス (Windows のみ)。
//!
//! 2 回目以降の起動 (エクスプローラーでファイルをダブルクリックしたときなど) は、新しいプロセスで
//! ウィンドウを作らず、すでに動いている RsEditor へ開くファイルを渡して終わる。
//! プロセスをまたいではタブをドラッグで結合できないので、ウィンドウは 1 つのプロセスにまとめる。
//!
//! - 最初に起動したプロセス (primary) が、名前付きミューテックスを持ち、名前付きパイプで待つ。
//! - 後から起動したプロセス (secondary) は、ミューテックスが既にあれば、パイプへ接続して
//!   開くファイルのパスを送り、1 バイトの応答を待って終わる。
//!   応答は、primary の UI が依頼を引き受けた (処理すると決めた) ときだけ 1。断られた (終了の途中など)・
//!   時間内に返事が無いときは 0 で、secondary は自分でファイルを開く。
//! - どこかで失敗したときは、普通に単独で起動する (ハングしない。待ちはすべて期限付き)。
//! - パイプの相手の確認: secondary は、送る前に、相手のプロセスが同じユーザーで、
//!   実行ファイルの名前が自分と同じ (RsEditor) であることを確かめる。違えば送らず、単独で起動する。
//!   primary も、接続してきたプロセスが同じユーザーであることを確かめ、違えば捨てる。
//!   primary は、次のパイプを作ってから今のものを閉じる (名前を空けて、他のプロセスに取られない)。
//!
//! 名前は、プロトコルの版 (`ipc1`) を含め、ログオンのセッションとユーザーごとに分ける。
//! さらに実行ファイル (ボリュームとファイル ID) ごとに分ける (`exe_tag`): 動いている間に exe を
//! 差し替える (古い方を改名して新しい方を置く) と、古い版のプロセスがまとめ先の名前を持ったままに
//! なり、新しい exe の起動は相手を別の実行ファイルとして断って、1 つずつ単独で起動していた
//! (互いにタブを結合できない)。名前を分ければ、新しい exe の起動どうしは新しい版にまとまる。
//! 古い版 (この仕組みが無い v1.0.3 以前) とは、互いに見えないので、別のプロセスとして共存する。
//!
//! メッセージ (リトルエンディアン): マジック `RSE1`、パスの数 (u32)、パスごとに
//! UTF-16 の長さ (u32、単位は u16) と UTF-16 の列 (ペアになっていないサロゲートもそのまま運ぶ)。

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::ExtOpen;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_BROKEN_PIPE,
    ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::{GetLengthSid, GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FlushFileBuffers, GetFileInformationByHandle, ReadFile, WriteFile, BY_HANDLE_FILE_INFORMATION,
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING, PIPE_ACCESS_DUPLEX, SECURITY_ANONYMOUS, SECURITY_SQOS_PRESENT,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
    GetNamedPipeServerProcessId, WaitNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, GetCurrentProcessId, OpenProcess, OpenProcessToken,
    QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::System::IO::CancelIoEx;
use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

/// メッセージの先頭の印
const MAGIC: &[u8; 4] = b"RSE1";
/// 1 つのメッセージに入れるパスの数の上限
pub const MAX_PATHS: usize = 4096;
/// 1 つのパスの長さの上限 (UTF-16 の単位数)
pub const MAX_PATH_UNITS: usize = 32768;
/// メッセージ全体の大きさの上限 (バイト)
pub const MAX_TOTAL: usize = 4 * 1024 * 1024;

/// 名前付きミューテックスの名前 (同じログオンのセッションの中だけで共有する `Local\`)
const MUTEX_NAME: &str = "Local\\RsEditor.ipc1";

/// このプロセスの実行ファイルを表す、名前に足す印 (`.` + ボリュームのシリアル番号とファイル ID)。
/// 改名してもファイル ID は変わらないので、差し替えで改名された古い exe とは別、同じ exe の
/// 起動どうしは同じになる。調べられなければ空 (印を付けない、これまでの名前)
fn exe_tag() -> String {
    // SAFETY: GetCurrentProcess は閉じなくてよい疑似ハンドル
    let me = unsafe { GetCurrentProcess() };
    image_path_of(me)
        .and_then(|p| file_identity(&p))
        .map_or_else(String::new, |(vol, id)| tag_of(vol, id))
}

fn tag_of(vol: u32, id: u64) -> String {
    format!(".{vol:08x}{id:016x}")
}
/// secondary がパイプへ接続できるまで待つ最長 (primary がまだ起動の途中かもしれない)
const CONNECT_WAIT: Duration = Duration::from_secs(5);
/// primary の UI が、依頼を引き受けるか断るかの返事をするまで、待ち受けのスレッドが待つ最長。
/// 過ぎたら断った (応答 0) ことにして、UI が後から引き受けても処理しない (secondary が自分で開く)
const ACCEPT_WAIT: Duration = Duration::from_secs(5);
/// 送信から応答までの最長 (primary が返事を待つ `ACCEPT_WAIT` より長くする)
const EXCHANGE_WAIT: Duration = Duration::from_secs(10);
/// primary が 1 つの接続から受け取る最長 (返事を待つ時間を含む)
const SERVE_WAIT: Duration = Duration::from_secs(15);

/// 起動時の立場
pub enum Role {
    /// 最初のプロセス。パイプの待ち受け (`Server`) を持つ
    Primary(Server),
    /// すでに primary がいる。ファイルを渡してから終了してよい (`forward`)
    Secondary,
    /// 単一インスタンスにしない (失敗・権限の違いなど)。普通に起動する
    Standalone,
}

/// パイプの名前の一部にするため、ユーザー名から英数字・`_`・`-`・`.` 以外を `_` にする
fn sanitize(user: &str) -> String {
    user.chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') { c } else { '_' })
        .collect()
}

/// パイプの名前 (セッションとユーザーごとに別)
fn pipe_name(session: u32, user: &str) -> String {
    format!("\\\\.\\pipe\\RsEditor.ipc1.{}.{}", session, sanitize(user))
}

/// このプロセスの、実際に使うパイプの名前
fn default_pipe_name() -> String {
    let mut session = 0u32;
    // SAFETY: 出力先は有効な u32。失敗したら 0 のまま
    unsafe {
        if ProcessIdToSessionId(GetCurrentProcessId(), &mut session) == 0 {
            session = 0;
        }
    }
    let user = std::env::var("USERNAME").unwrap_or_default();
    pipe_name(session, &user) + &exe_tag()
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 引数のパスを絶対パスにする (`OsString` のまま。UTF-8 を要求しない)。
/// Windows の `std::path::absolute` は `GetFullPathNameW` を使うので、`D:notes.txt` (D ドライブの
/// カレントフォルダからの相対) や `\dir\a.txt` (今のドライブの直下) も、この (後から起動した)
/// プロセスの文脈で解決される。解決できなければ `cwd` からの相対として扱う
pub fn absolutize(arg: OsString, cwd: &Path) -> PathBuf {
    let p = PathBuf::from(arg);
    match std::path::absolute(&p) {
        Ok(a) => a,
        Err(_) if p.is_absolute() => p,
        Err(_) => cwd.join(p),
    }
}

/// 実行時の引数 (プログラム名を除く) を、絶対パスにして返す
pub fn args_absolute() -> Vec<PathBuf> {
    let cwd = std::env::current_dir().unwrap_or_default();
    std::env::args_os().skip(1).map(|a| absolutize(a, &cwd)).collect()
}

// ---- メッセージの符号化 (純粋な関数) ----

/// パスの一覧をメッセージにする。上限 (個数・1 つの長さ・全体) を超えるときは `None`
pub fn encode(paths: &[OsString]) -> Option<Vec<u8>> {
    if paths.len() > MAX_PATHS {
        return None;
    }
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(paths.len() as u32).to_le_bytes());
    for p in paths {
        let units: Vec<u16> = p.encode_wide().collect();
        if units.len() > MAX_PATH_UNITS {
            return None;
        }
        out.extend_from_slice(&(units.len() as u32).to_le_bytes());
        for u in units {
            out.extend_from_slice(&u.to_le_bytes());
        }
        if out.len() > MAX_TOTAL {
            return None;
        }
    }
    Some(out)
}

/// 読み込み元からメッセージを 1 つ読む。印・個数・長さ・全体の大きさが上限を超える、
/// または途中で終わっているときはエラー (巨大な確保をしない: 長さは読む前に確かめる)
pub fn decode_from<R: Read>(r: &mut R) -> io::Result<Vec<OsString>> {
    fn bad(msg: &str) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
    }
    fn u32_from(r: &mut impl Read) -> io::Result<u32> {
        let mut b = [0u8; 4];
        r.read_exact(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(bad("bad magic"));
    }
    let count = u32_from(r)? as usize;
    if count > MAX_PATHS {
        return Err(bad("too many paths"));
    }
    let mut total = 8usize;
    let mut paths = Vec::with_capacity(count.min(64));
    for _ in 0..count {
        let len = u32_from(r)? as usize;
        if len > MAX_PATH_UNITS {
            return Err(bad("path too long"));
        }
        total += 4 + len * 2;
        if total > MAX_TOTAL {
            return Err(bad("message too large"));
        }
        let mut bytes = vec![0u8; len * 2];
        r.read_exact(&mut bytes)?;
        let units: Vec<u16> = bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        paths.push(OsString::from_wide(&units));
    }
    Ok(paths)
}

/// 完全なメッセージの全体から読む。後ろに余りがあってもエラー (テスト用)
#[cfg(test)]
pub fn decode(bytes: &[u8]) -> Option<Vec<OsString>> {
    let mut cur = bytes;
    let paths = decode_from(&mut cur).ok()?;
    cur.is_empty().then_some(paths)
}

// ---- パイプの入出力 ----

/// パイプのハンドルを `Read`/`Write` として使う薄い包み (ハンドルは閉じない)
struct PipeFile(isize);

impl Read for PipeFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut n = 0u32;
        let want = buf.len().min(u32::MAX as usize) as u32;
        // SAFETY: buf は有効な書き込み先。同期 I/O なので OVERLAPPED は渡さない
        let ok = unsafe { ReadFile(self.0, buf.as_mut_ptr().cast(), want, &mut n, std::ptr::null_mut()) };
        if ok != 0 {
            return Ok(n as usize);
        }
        // SAFETY: 直前の失敗の理由を読むだけ
        let e = unsafe { GetLastError() };
        if e == ERROR_BROKEN_PIPE {
            return Ok(0); // 相手が閉じた (終端)
        }
        Err(io::Error::from_raw_os_error(e as i32))
    }
}

impl Write for PipeFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut n = 0u32;
        let want = buf.len().min(u32::MAX as usize) as u32;
        // SAFETY: buf は有効な読み出し元。同期 I/O なので OVERLAPPED は渡さない
        let ok = unsafe { WriteFile(self.0, buf.as_ptr().cast(), want, &mut n, std::ptr::null_mut()) };
        if ok != 0 {
            return Ok(n as usize);
        }
        // SAFETY: 直前の失敗の理由を読むだけ
        Err(io::Error::from_raw_os_error(unsafe { GetLastError() } as i32))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// パイプのハンドル `h` への同期 I/O (`f`) に期限を付ける。期限が過ぎたら、別のスレッドが
/// `CancelIoEx` で待ちを打ち切る (I/O の合間に当たって効かないことがあるので、終わるまで繰り返す)。
/// `f` が終わるまでハンドルは閉じないこと
fn with_timeout<R>(h: isize, limit: Duration, f: impl FnOnce() -> R) -> R {
    let state = Arc::new((Mutex::new(false), Condvar::new()));
    let st = state.clone();
    let watcher = std::thread::spawn(move || {
        let (m, cv) = &*st;
        let g = m.lock().unwrap_or_else(|e| e.into_inner());
        let (mut g, to) = cv
            .wait_timeout_while(g, limit, |fin| !*fin)
            .unwrap_or_else(|e| e.into_inner());
        if !to.timed_out() {
            return;
        }
        while !*g {
            // SAFETY: `f` が終わるまでハンドルは有効 (終わりの通知はこのロックを取る)。
            // 実行中の I/O が無ければ失敗するだけ
            unsafe {
                CancelIoEx(h, std::ptr::null());
            }
            let (ng, _) = cv
                .wait_timeout_while(g, Duration::from_millis(50), |fin| !*fin)
                .unwrap_or_else(|e| e.into_inner());
            g = ng;
        }
    });
    let r = f();
    {
        let (m, cv) = &*state;
        *m.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cv.notify_all();
    }
    let _ = watcher.join();
    r
}

/// 計測用の記録 (`RSE_TRACE` に書いたファイルへ追記。無ければ何もしない)
fn trace(what: &str) {
    let Some(path) = std::env::var_os("RSE_TRACE") else {
        return;
    };
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "[instance] {what}");
    }
}

// ---- パイプの相手の確認 ----

/// プロセス (ハンドルは `PROCESS_QUERY_LIMITED_INFORMATION` 以上) のトークンのユーザー SID (バイト列)
fn user_sid_of(process: HANDLE) -> Option<Vec<u8>> {
    let mut token: HANDLE = 0;
    // SAFETY: 出力先は有効。開いたトークンは必ず閉じる。SID は確保した領域の中を指す (領域は使い終えるまで生きている)
    unsafe {
        if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let mut need = 0u32;
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut need);
        let mut out = None;
        if need > 0 {
            // 8 バイトにそろえた領域 (TOKEN_USER のポインターを読むため)
            let mut buf = vec![0u64; (need as usize).div_ceil(8)];
            if GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), need, &mut need) != 0 {
                let sid = (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid;
                if !sid.is_null() {
                    let len = GetLengthSid(sid) as usize;
                    out = Some(std::slice::from_raw_parts(sid.cast::<u8>(), len).to_vec());
                }
            }
        }
        CloseHandle(token);
        out
    }
}

/// プロセスの実行ファイルの完全なパス
fn image_path_of(process: HANDLE) -> Option<PathBuf> {
    let mut buf = vec![0u16; 32768];
    let mut len = buf.len() as u32;
    // SAFETY: buf は len 個分の有効な書き込み先
    let ok = unsafe { QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut len) };
    if ok == 0 {
        return None;
    }
    Some(PathBuf::from(OsString::from_wide(&buf[..len as usize])))
}

/// ファイルの識別子 (ボリュームのシリアル番号とファイル ID)。ファイルの内容は読まない
/// (属性の読み取りだけで開く)。開けない・調べられないときは `None`
fn file_identity(p: &Path) -> Option<(u32, u64)> {
    let w: Vec<u16> = p.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: w は NUL 終端の有効な文字列。開いたハンドルは必ず閉じる。info は有効な書き込み先
    unsafe {
        let h = CreateFileW(
            w.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            0,
        );
        if h == INVALID_HANDLE_VALUE || h == 0 {
            return None;
        }
        let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
        let ok = GetFileInformationByHandle(h, &mut info) != 0;
        CloseHandle(h);
        ok.then(|| {
            (
                info.dwVolumeSerialNumber,
                (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
            )
        })
    }
}

/// 2 つの実行ファイルが同じファイルか。パスの文字列ではなく、ファイルの識別子
/// (ボリューム + ファイル ID) で比べる (大文字小文字を区別するフォルダの別ファイルを、
/// 同じものと取り違えない)。どちらかを開けない・調べられないときは「違う」とする
fn same_image_path(a: &Path, b: &Path) -> bool {
    match (file_identity(a), file_identity(b)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// パイプの相手のプロセス `pid` が、このプロセスと同じユーザーのものか。
/// `same_exe` なら、実行ファイルが同じファイル (ボリュームとファイル ID が同じ) であることも確かめる
/// (同じユーザーの、別の場所にある同名の実行ファイルは、信頼しない)
fn peer_matches(pid: u32, same_exe: bool) -> bool {
    // SAFETY: 開いたハンドルは必ず閉じる。GetCurrentProcess は閉じなくてよい疑似ハンドル
    unsafe {
        let theirs = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if theirs == 0 {
            return false;
        }
        let me = GetCurrentProcess();
        let ok = (|| {
            if user_sid_of(theirs)? != user_sid_of(me)? {
                return None;
            }
            if same_exe {
                if !same_image_path(&image_path_of(theirs)?, &image_path_of(me)?) {
                    return None;
                }
            }
            Some(())
        })()
        .is_some();
        CloseHandle(theirs);
        ok
    }
}

// ---- 待ち受け側 (primary) ----

/// パイプを待ち受けるサーバー。`bind` で最初のパイプを作ってあり、`run` でスレッドを始める
pub struct Server {
    name: Vec<u16>,
    /// 最初のパイプのハンドル (`run` のスレッドが引き継ぐ)
    first: isize,
}

impl Server {
    /// `name` のパイプの 1 つ分を作る。`first` なら、同じ名前のパイプが既にあると失敗する
    /// (他のプロセスに名前を取られていないことの確認)。
    /// 同時に複数の実体を持てる (次の実体を、今の実体を閉じる前に作るため)
    fn create(name: &[u16], first: bool) -> Option<isize> {
        let open = PIPE_ACCESS_DUPLEX | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 };
        // SAFETY: name は NUL 終端の有効な文字列。セキュリティ指定なし (既定: 作ったユーザーだけが書ける)
        let h = unsafe {
            CreateNamedPipeW(
                name.as_ptr(),
                open,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                64 * 1024,
                64 * 1024,
                0,
                std::ptr::null(),
            )
        };
        (h != INVALID_HANDLE_VALUE && h != 0).then_some(h)
    }

    /// 最初のパイプを作る。作れなければ `None`
    fn bind_named(name: &str) -> Option<Server> {
        let name = wide(name);
        let first = Self::create(&name, true)?;
        Some(Server { name, first })
    }

    /// 次の待ち受けのパイプを作る (一時的な失敗は数回やり直す)
    fn create_next(name: &[u16]) -> Option<isize> {
        for attempt in 0..10 {
            if let Some(h) = Self::create(name, false) {
                return Some(h);
            }
            trace(&format!("CreateNamedPipeW failed (attempt {attempt})"));
            std::thread::sleep(Duration::from_millis(100));
        }
        None
    }

    /// つながった 1 つの接続 (`cur`) から依頼を受け取り、UI の返事を待って応答を返す。
    /// 受け取り側 (アプリ) が無くなっていたら `Err`
    fn serve_one(cur: isize, tx: &Sender<ExtOpen>, wake: &impl Fn()) -> Result<(), ()> {
        // 同じユーザーのプロセスだけを相手にする (違えば、何も読まずに捨てる)
        let mut pid = 0u32;
        // SAFETY: cur は自分が作ったパイプ。pid は有効な出力先
        let known = unsafe { GetNamedPipeClientProcessId(cur, &mut pid) } != 0;
        if !known || !peer_matches(pid, false) {
            trace("dropped a client that is not the same user");
            return Ok(());
        }
        let mut p = PipeFile(cur);
        match decode_from(&mut p) {
            Ok(list) => {
                let paths: Vec<PathBuf> = list
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .map(PathBuf::from)
                    .collect();
                let (reply, answer) = mpsc::channel();
                if tx.send(ExtOpen { paths, reply }).is_err() {
                    return Err(());
                }
                wake();
                // UI が引き受けたときだけ 1。断られた・返事が無いときは 0 (`answer` を捨てるので、
                // UI が後から引き受けようとしても失敗し、処理されない)
                let accepted = matches!(answer.recv_timeout(ACCEPT_WAIT), Ok(true));
                drop(answer);
                let _ = p.write_all(&[accepted as u8]);
                // SAFETY: cur は有効なハンドル。クライアントが読み終えるまで閉じない
                unsafe { FlushFileBuffers(cur) };
                Ok(())
            }
            Err(e) => {
                trace(&format!("rejected a message: {e}"));
                Ok(())
            }
        }
    }

    /// 待ち受けのスレッドを始める。受け取った依頼は `tx` へ送り、そのたびに `wake` を呼ぶ
    /// (UI を起こす)。依頼ごとの返事 (引き受けた・断った) を待って、応答にする。UI のスレッドを止めない。
    /// パイプを作れなくなったら、記録して止まる (空回りしない)
    pub fn run(self, tx: Sender<ExtOpen>, wake: impl Fn() + Send + 'static) {
        let Server { name, first } = self;
        let spawned = std::thread::Builder::new().name("rs-editor-ipc".into()).spawn(move || {
            let mut cur = first;
            loop {
                // 接続を待つ (既に接続済みなら ERROR_PIPE_CONNECTED。これも成功)
                // SAFETY: cur は自分が作ったパイプ
                let connected = unsafe { ConnectNamedPipe(cur, std::ptr::null_mut()) } != 0
                    || unsafe { GetLastError() } == ERROR_PIPE_CONNECTED;
                // 名前を空けない: 次のパイプを、今のものを切り離す・閉じる前に作る
                // (空いた隙に、他のプロセスに同じ名前を取られないように)
                let next = Self::create_next(&name);
                if connected {
                    let ok = with_timeout(cur, SERVE_WAIT, || Self::serve_one(cur, &tx, &wake));
                    // SAFETY: cur は自分が作ったパイプ。次のクライアントのため切り離して閉じる
                    unsafe {
                        DisconnectNamedPipe(cur);
                        CloseHandle(cur);
                    }
                    if ok.is_err() {
                        if let Some(h) = next {
                            // SAFETY: 自分が作ったパイプ
                            unsafe { CloseHandle(h) };
                        }
                        return; // 受け取り側 (アプリ) が無くなった
                    }
                } else {
                    // SAFETY: cur は自分が作ったパイプ
                    unsafe { CloseHandle(cur) };
                }
                match next {
                    Some(h) => cur = h,
                    None => {
                        trace("server stopped: cannot create the pipe");
                        return;
                    }
                }
            }
        });
        if spawned.is_err() {
            trace("server thread could not start");
        }
    }
}

/// ミューテックスを取り、立場を決める。primary ならパイプも作る (作れなければミューテックスを
/// 手放して単独で起動する: 他の起動が、待てない相手へ送らないように)
pub fn claim() -> Role {
    let name = wide(&(MUTEX_NAME.to_string() + &exe_tag()));
    // SAFETY: name は NUL 終端の有効な文字列。ハンドルは閉じずにプロセスの終わりまで持つ
    let (h, err) = unsafe {
        let h = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        (h, GetLastError())
    };
    if h == 0 {
        // 作れない・開けない (権限の違うプロセスが作った、など): 単独で起動する
        return Role::Standalone;
    }
    if err == ERROR_ALREADY_EXISTS {
        // SAFETY: 自分で開いたハンドル。持っている必要は無い
        unsafe { CloseHandle(h) };
        return Role::Secondary;
    }
    match Server::bind_named(&default_pipe_name()) {
        Some(s) => Role::Primary(s),
        None => {
            trace("primary: cannot create the first pipe instance, running standalone");
            // SAFETY: 自分で作ったハンドル。手放して、後の起動が別の primary になれるようにする
            unsafe { CloseHandle(h) };
            Role::Standalone
        }
    }
}

// ---- 送る側 (secondary) ----

/// すでに動いている RsEditor へ、開くファイル (空なら「新しいタブ・ウィンドウ」の依頼) を渡す。
/// 相手が引き受けた (応答 1) ときだけ true (呼び出し側は、ウィンドウを作らずに終了してよい)。
/// 相手が RsEditor でない・断られた・応答が無いときは false (呼び出し側が、自分でファイルを開く)。
/// 接続は最長 5 秒まで待ち、送信と応答は最長 10 秒まで
pub fn forward(paths: &[PathBuf]) -> bool {
    forward_to(&default_pipe_name(), paths)
}

fn forward_to(pipe: &str, paths: &[PathBuf]) -> bool {
    let list: Vec<OsString> = paths.iter().map(|p| p.as_os_str().to_owned()).collect();
    let Some(msg) = encode(&list) else {
        return false;
    };
    let name = wide(pipe);
    let deadline = Instant::now() + CONNECT_WAIT;
    let h = loop {
        // SAFETY: name は NUL 終端の有効な文字列
        let h = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS,
                0,
            )
        };
        if h != INVALID_HANDLE_VALUE && h != 0 {
            break h;
        }
        // SAFETY: 直前の失敗の理由を読むだけ
        let e = unsafe { GetLastError() };
        let left = deadline.saturating_duration_since(Instant::now());
        if e == ERROR_ACCESS_DENIED || left.is_zero() {
            return false; // 権限が違う (昇格の有無が違う、など)・期限
        }
        if e == ERROR_PIPE_BUSY {
            // 他のクライアントが使っている: 空くまで待つ
            // SAFETY: name は NUL 終端の有効な文字列
            unsafe { WaitNamedPipeW(name.as_ptr(), left.as_millis().min(200) as u32) };
        } else {
            // まだ作られていない (primary が起動の途中)・一時的な失敗: 少し待って再試行
            std::thread::sleep(Duration::from_millis(50).min(left));
        }
    };
    // 送る前に、相手 (パイプを作ったプロセス) が、同じユーザーの RsEditor であることを確かめる
    // (違うプロセスに開こうとしたパスを渡さない)
    let mut pid = 0u32;
    // SAFETY: h は開いたパイプ。pid は有効な出力先
    let known = unsafe { GetNamedPipeServerProcessId(h, &mut pid) } != 0;
    if !known || !peer_matches(pid, true) {
        trace("the pipe server is not RsEditor of the same user");
        // SAFETY: 自分で開いたハンドル
        unsafe { CloseHandle(h) };
        return false;
    }
    // 相手 (primary) が、前面に出る許可を使えるようにする (ダブルクリックされた側の起動が持つ権利を渡す)
    // SAFETY: 数値を渡すだけ
    unsafe {
        AllowSetForegroundWindow(pid);
    }
    let ok = with_timeout(h, EXCHANGE_WAIT, || {
        let mut p = PipeFile(h);
        if p.write_all(&msg).is_err() {
            return false;
        }
        let mut ack = [0u8; 1];
        p.read_exact(&mut ack).is_ok() && ack[0] == 1
    });
    // SAFETY: 自分で開いたハンドル
    unsafe { CloseHandle(h) };
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(s: &str) -> OsString {
        OsString::from(s)
    }

    #[test]
    fn round_trip_including_unpaired_surrogate() {
        let odd = OsString::from_wide(&[0x43, 0x3A, 0x5C, 0xD800, 0x61]); // C:\<孤立サロゲート>a
        let list = vec![os("C:\\a.txt"), os("日本語 パス\\ファイル.txt"), odd.clone(), os("")];
        let bytes = encode(&list).unwrap();
        let got = decode(&bytes).unwrap();
        assert_eq!(got, list);
        assert_eq!(got[2], odd, "ペアになっていないサロゲートもそのまま");
        assert!(got[2].to_str().is_none());
    }

    #[test]
    fn empty_list_round_trips() {
        let bytes = encode(&[]).unwrap();
        assert_eq!(bytes, [b'R', b'S', b'E', b'1', 0, 0, 0, 0]);
        assert_eq!(decode(&bytes).unwrap(), Vec::<OsString>::new());
    }

    #[test]
    fn truncated_or_wrong_input_is_rejected() {
        let bytes = encode(&[os("C:\\abc.txt")]).unwrap();
        for n in 0..bytes.len() {
            assert!(decode(&bytes[..n]).is_none(), "{n} バイトで切れている");
        }
        let mut extra = bytes.clone();
        extra.push(0);
        assert!(decode(&extra).is_none(), "後ろに余りがある");
        let mut bad = bytes.clone();
        bad[0] = b'X';
        assert!(decode(&bad).is_none(), "印が違う");
    }

    #[test]
    fn oversized_input_is_rejected_without_allocating() {
        // 個数が上限を超える (中身が無くても、読む前に断る)
        let mut m = MAGIC.to_vec();
        m.extend_from_slice(&((MAX_PATHS as u32) + 1).to_le_bytes());
        assert!(decode(&m).is_none());
        // 1 つの長さが上限を超える
        let mut m = MAGIC.to_vec();
        m.extend_from_slice(&1u32.to_le_bytes());
        m.extend_from_slice(&((MAX_PATH_UNITS as u32) + 1).to_le_bytes());
        assert!(decode(&m).is_none());
        // 巨大な長さ (u32 の最大) でも確保しない
        let mut m = MAGIC.to_vec();
        m.extend_from_slice(&1u32.to_le_bytes());
        m.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode(&m).is_none());
        // 全体が上限を超える: 1 つ 64 KiB のパスを 65 個
        let long = OsString::from_wide(&vec![0x61u16; MAX_PATH_UNITS]);
        assert!(encode(&vec![long.clone(); 63]).is_some());
        assert!(encode(&vec![long.clone(); 65]).is_none());
        let mut m = MAGIC.to_vec();
        m.extend_from_slice(&65u32.to_le_bytes());
        for _ in 0..65 {
            m.extend_from_slice(&(MAX_PATH_UNITS as u32).to_le_bytes());
            m.extend_from_slice(&vec![0x61u8; MAX_PATH_UNITS * 2]);
        }
        assert!(decode(&m).is_none(), "全体の上限");
        // 送る側の上限
        assert!(encode(&vec![os("a"); MAX_PATHS + 1]).is_none());
        assert!(encode(&[OsString::from_wide(&vec![0x61u16; MAX_PATH_UNITS + 1])]).is_none());
    }

    #[test]
    fn pipe_name_is_per_session_and_user_and_sanitized() {
        assert_eq!(pipe_name(1, "user1"), "\\\\.\\pipe\\RsEditor.ipc1.1.user1");
        assert_ne!(pipe_name(1, "a"), pipe_name(2, "a"));
        assert_ne!(pipe_name(1, "a"), pipe_name(1, "b"));
        assert_eq!(pipe_name(0, "a\\b/c d:日本"), "\\\\.\\pipe\\RsEditor.ipc1.0.a_b_c_d___");
    }

    #[test]
    fn exe_tag_tells_executables_apart() {
        assert_eq!(tag_of(0x1234, 0xab), ".0000123400000000000000ab");
        assert_ne!(tag_of(1, 2), tag_of(1, 3));
        assert_ne!(tag_of(1, 2), tag_of(2, 2));
        // このプロセス (テストの exe) は調べられる: 毎回同じ印になる
        let t = exe_tag();
        assert!(!t.is_empty());
        assert_eq!(t, exe_tag());
    }

    #[test]
    fn absolutize_keeps_absolute_and_resolves_relative() {
        let cwd = Path::new("C:\\work");
        let real = std::env::current_dir().unwrap();
        assert_eq!(absolutize(os("D:\\x\\a.txt"), cwd), PathBuf::from("D:\\x\\a.txt"));
        assert_eq!(absolutize(os("a.txt"), cwd), real.join("a.txt"), "このプロセスのカレントフォルダから");
        assert_eq!(absolutize(os("sub\\a.txt"), cwd), real.join("sub").join("a.txt"));
        // ドライブ指定だけの相対 (D:notes.txt) も絶対パスになる
        let r = absolutize(os("D:notes.txt"), cwd);
        assert!(r.is_absolute(), "{r:?}");
        assert!(r.to_string_lossy().to_lowercase().starts_with("d:\\"), "{r:?}");
        let odd = OsString::from_wide(&[0x61, 0xD800]);
        assert!(absolutize(odd.clone(), cwd).as_os_str().to_str().is_none(), "UTF-8 でなくてもそのまま運ぶ");
    }

    /// 受け取った依頼に `answer` の返事 (`None` は返事をしない) をして、パスを `got` へ流す相手役
    fn responder(
        rx: mpsc::Receiver<ExtOpen>,
        got: Sender<Vec<PathBuf>>,
        answer: impl Fn(usize) -> Option<bool> + Send + 'static,
    ) {
        std::thread::spawn(move || {
            let mut n = 0;
            let mut held = Vec::new();
            while let Ok(m) = rx.recv() {
                let _ = got.send(m.paths);
                match answer(n) {
                    Some(v) => {
                        let _ = m.reply.send(v);
                    }
                    None => held.push(m.reply), // 返事をしないまま持つ
                }
                n += 1;
            }
        });
    }

    /// 本物のパイプで、送った一覧がそのまま届き、UI が引き受けたときだけ送信側が成功を知る
    #[test]
    fn real_pipe_round_trip() {
        let name = pipe_name(9999, &format!("test{}", std::process::id()));
        let server = Server::bind_named(&name).expect("パイプを作れる");
        assert!(Server::bind_named(&name).is_none(), "同じ名前の最初のパイプは作れない");
        let (tx, rx) = mpsc::channel();
        let woke = Arc::new(Mutex::new(0));
        let w = woke.clone();
        server.run(tx, move || *w.lock().unwrap() += 1);
        let (gtx, grx) = mpsc::channel();
        // 1・2 回目は引き受け、3 回目は断る
        responder(rx, gtx, |n| Some(n < 2));
        let list = vec![PathBuf::from("C:\\x\\a.txt"), PathBuf::from("C:\\x\\日本語.txt")];
        assert!(forward_to(&name, &list));
        assert_eq!(grx.recv_timeout(Duration::from_secs(5)).unwrap(), list);
        // 続けて 2 回目 (パイプが作り直されている)・空の一覧
        assert!(forward_to(&name, &[]));
        assert_eq!(grx.recv_timeout(Duration::from_secs(5)).unwrap(), Vec::<PathBuf>::new());
        // 断られたら false (送った側が自分で開く)
        assert!(!forward_to(&name, &[PathBuf::from("C:\\x\\b.txt")]));
        assert_eq!(grx.recv_timeout(Duration::from_secs(5)).unwrap(), vec![PathBuf::from("C:\\x\\b.txt")]);
        assert_eq!(*woke.lock().unwrap(), 3);
    }

    /// UI が返事をしないままなら、待ち受けは期限で断り (応答 0)、送信側は false になる
    #[test]
    fn unanswered_request_is_declined_after_the_wait() {
        let name = pipe_name(9996, &format!("slow{}", std::process::id()));
        let server = Server::bind_named(&name).expect("パイプを作れる");
        let (tx, rx) = mpsc::channel();
        server.run(tx, || {});
        let (gtx, grx) = mpsc::channel();
        responder(rx, gtx, |_| None);
        let t = Instant::now();
        assert!(!forward_to(&name, &[PathBuf::from("C:\\x\\a.txt")]));
        let took = t.elapsed();
        assert!(took >= ACCEPT_WAIT - Duration::from_millis(200), "{took:?}");
        assert!(took < EXCHANGE_WAIT, "{took:?}");
        assert!(grx.recv_timeout(Duration::from_secs(1)).is_ok(), "依頼は UI へ届いている");
    }

    /// アプリ (受け取り側) が無くなっていたら、応答なしで終わり、送信側は false
    #[test]
    fn closed_receiver_makes_forward_fail() {
        let name = pipe_name(9995, &format!("gone{}", std::process::id()));
        let server = Server::bind_named(&name).expect("パイプを作れる");
        let (tx, rx) = mpsc::channel::<ExtOpen>();
        drop(rx);
        server.run(tx, || {});
        assert!(!forward_to(&name, &[PathBuf::from("C:\\x\\a.txt")]));
    }

    /// 相手の確認: 自分 (同じユーザー・同じ実行ファイル) は通り、別の実行ファイルのプロセスは
    /// 実行ファイルを確かめるときだけ断られる
    #[test]
    fn peer_check_requires_same_user_and_same_exe() {
        let me = std::process::id();
        assert!(peer_matches(me, false));
        assert!(peer_matches(me, true));
        assert!(!peer_matches(0xFFFF_FFF0, false), "存在しないプロセス");
        let mut child = std::process::Command::new("cmd")
            .args(["/c", "ping -n 6 127.0.0.1 >nul"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let same_user = peer_matches(pid, false);
        let same_exe = peer_matches(pid, true);
        let _ = child.kill();
        let _ = child.wait();
        assert!(same_user, "同じユーザーの子");
        assert!(!same_exe, "cmd.exe は RsEditor ではない");
    }

    /// 実行ファイルの比較は完全なパスで行う: 同じ名前でも別のフォルダなら別物、
    /// 大文字小文字や正規化の違いだけなら同じ
    #[test]
    fn image_path_comparison_uses_full_path() {
        let exe = std::env::current_exe().unwrap();
        assert!(same_image_path(&exe, &exe));
        let upper = PathBuf::from(exe.to_string_lossy().to_uppercase());
        assert!(same_image_path(&exe, &upper), "大文字小文字だけの違い");
        // 同じファイル名で別のフォルダ
        let dir = std::env::temp_dir().join(format!("rs_editor_peer_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let other = dir.join(exe.file_name().unwrap());
        std::fs::write(&other, b"x").unwrap();
        assert!(!same_image_path(&exe, &other), "同名でも別の場所");
        // 開けないパスは、同じ文字列でも「違う」(転送しない)
        let missing = Path::new("C:\\no\\a.exe");
        assert!(!same_image_path(missing, missing));
        assert!(!same_image_path(&exe, missing));
        assert!(!same_image_path(missing, &exe));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 同じ名前の別のプログラム (PowerShell) が作ったパイプへは、何も送らず、false になる
    #[test]
    fn forward_does_not_send_to_a_pipe_of_another_program() {
        let name = pipe_name(9994, &format!("fake{}", std::process::id()));
        let short = name.strip_prefix(r"\\.\pipe\").unwrap().to_string();
        let script = format!(
            "$s = New-Object System.IO.Pipes.NamedPipeServerStream('{short}', [System.IO.Pipes.PipeDirection]::InOut, 4); \
             $s.WaitForConnection(); $b = New-Object byte[] 16; try {{ $n = $s.Read($b, 0, 16) }} catch {{ $n = -1 }}; Write-Output \"read=$n\""
        );
        let child = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        // 相手のパイプができるまで待って接続し、確認で断られる (その間、5 秒まで待つ)
        assert!(!forward_to(&name, &[PathBuf::from("C:.txt")]));
        let out = child.wait_with_output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        // 0 (閉じられた) か -1 (切れた): どちらも、何も送られていない
        assert!(text.contains("read=0") || text.contains("read=-1"), "何も送られていない: {text:?}");
    }

    /// 待ち受けが無ければ、期限内に諦める (ハングしない)
    #[test]
    fn forward_gives_up_when_nobody_listens() {
        let name = pipe_name(9998, &format!("none{}", std::process::id()));
        let t = Instant::now();
        assert!(!forward_to(&name, &[PathBuf::from("C:\\a.txt")]));
        assert!(t.elapsed() < Duration::from_secs(8), "{:?}", t.elapsed());
    }
}
