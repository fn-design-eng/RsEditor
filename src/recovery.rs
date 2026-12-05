//! 保存していない編集の自動退避と、異常終了の後の復元。
//!
//! 落ちたときの保険だけで、普通に閉じるときの保存の確認はこれまでどおり。
//!
//! 置き場所は `%LOCALAPPDATA%\RsEditor\recovery\` の下に、プロセスごとのフォルダを作る:
//!
//! ```text
//! recovery\<pid>-<起動時刻ms>\
//!   lock            持ち主のプロセスが開いたままにする (ほかのプロセスは開けない)
//!   layout          ウィンドウとタブの並び (退避した文書の id)
//!   doc-<id>.rsr    文書 1 つ分 (見出しの行 + 空行 + 本文の UTF-8)
//! ```
//!
//! - 書くのは専用のスレッド (UI を止めない)。一時ファイルに書いてから置き換えるので、
//!   書きかけで落ちても前の版が残る。書く・消すは同じスレッドが順に処理する (前後が入れ替わらない)。
//! - `lock` を独占して開けたフォルダは、持ち主のプロセスが終わっている (落ちた) もの。開けたプロセスが
//!   そのまま握るので、2 つのプロセスが同じ退避分を同時に復元することはない。プロセス番号の使い回しにも
//!   左右されない。開けない (共有違反) のは、動いているプロセスの分なので触らない。
//! - 普通に終了したときは、自分のフォルダを消す。

use crate::encoding::{Enc, Eol};
use crate::fileio::{self, Fingerprint};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;

/// これより大きい文書 (本文の UTF-8 のバイト数) は退避しない
pub const MAX_BYTES: usize = 50 * 1024 * 1024;
/// 最後の変更からこの秒数たったら書く (打っている間は書かない)
pub const IDLE_SECS: f64 = 2.0;
/// 打ち続けていても、退避していない変更がこの秒数を超えたら書く (止まらずに打ち続けた場合の保険)
pub const MAX_DELAY_SECS: f64 = 60.0;

/// ファイルの先頭の行
const MAGIC: &str = "RsEditorRecovery 1";
const DOC_EXT: &str = "rsr";
const LOCK_NAME: &str = "lock";
const LAYOUT_NAME: &str = "layout";

/// 退避の置き場所 (`%LOCALAPPDATA%\RsEditor\recovery`)。環境変数が無ければ `None` (退避しない)
pub fn default_root() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    Some(PathBuf::from(base).join("RsEditor").join("recovery"))
}

/// 文書 1 つ分の退避の内容
#[derive(Clone, Debug, PartialEq)]
pub struct Record {
    /// 退避したプロセスでの文書の id (並びの記録 `layout` との対応に使う)
    pub doc_id: u64,
    pub title: String,
    pub path: Option<PathBuf>,
    pub untitled_no: usize,
    pub enc: Enc,
    pub eol: Eol,
    pub lossy_load: bool,
    pub mixed_eol: bool,
    /// 元のファイルの、読み込み・保存した時点の指紋 (退避の後に書き換えられたかの判定に使う)
    pub fingerprint: Option<Fingerprint>,
    pub plain_digest: Option<u64>,
    pub cursor: usize,
    /// 退避した時刻 (UNIX 時刻の秒)
    pub saved_at: u64,
    pub text: String,
}

fn enc_key(e: Enc) -> String {
    match e {
        Enc::Utf8 => "utf8".into(),
        Enc::Utf8Bom => "utf8bom".into(),
        Enc::Utf16Le => "utf16le".into(),
        Enc::Utf16Be => "utf16be".into(),
        Enc::Utf16LeNoBom => "utf16le-nobom".into(),
        Enc::Utf16BeNoBom => "utf16be-nobom".into(),
        Enc::Legacy(enc) => format!("legacy:{}", enc.name()),
    }
}

fn enc_from_key(s: &str) -> Option<Enc> {
    Some(match s {
        "utf8" => Enc::Utf8,
        "utf8bom" => Enc::Utf8Bom,
        "utf16le" => Enc::Utf16Le,
        "utf16be" => Enc::Utf16Be,
        "utf16le-nobom" => Enc::Utf16LeNoBom,
        "utf16be-nobom" => Enc::Utf16BeNoBom,
        _ => Enc::Legacy(encoding_rs::Encoding::for_label(s.strip_prefix("legacy:")?.as_bytes())?),
    })
}

fn eol_key(e: Eol) -> &'static str {
    match e {
        Eol::Lf => "lf",
        Eol::CrLf => "crlf",
        Eol::Cr => "cr",
    }
}

fn eol_from_key(s: &str) -> Option<Eol> {
    Some(match s {
        "lf" => Eol::Lf,
        "crlf" => Eol::CrLf,
        "cr" => Eol::Cr,
        _ => return None,
    })
}

fn hex(bytes: impl IntoIterator<Item = u8>) -> String {
    bytes.into_iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// パスを、表せない文字 (ペアになっていないサロゲート) も失わない形 (16 進) にする
#[cfg(windows)]
fn path_key(p: &Path) -> String {
    use std::os::windows::ffi::OsStrExt;
    hex(p.as_os_str().encode_wide().flat_map(|u| u.to_le_bytes()))
}

#[cfg(windows)]
fn path_from_key(s: &str) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    let b = unhex(s)?;
    if b.len() % 2 != 0 {
        return None;
    }
    let units: Vec<u16> = b.chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    Some(PathBuf::from(std::ffi::OsString::from_wide(&units)))
}

#[cfg(not(windows))]
fn path_key(p: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    hex(p.as_os_str().as_bytes().iter().copied())
}

#[cfg(not(windows))]
fn path_from_key(s: &str) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    Some(PathBuf::from(std::ffi::OsString::from_vec(unhex(s)?)))
}

/// 1 行に収める (見出しの値に改行を入れない)
fn one_line(s: &str) -> String {
    s.replace(['\r', '\n'], " ")
}

/// 退避のファイルの中身にする
pub fn encode(r: &Record) -> Vec<u8> {
    let b = |v: bool| if v { "1" } else { "0" };
    let mut h = String::new();
    h.push_str(MAGIC);
    h.push('\n');
    let mut kv = |k: &str, v: &str| {
        h.push_str(k);
        h.push('=');
        h.push_str(v);
        h.push('\n');
    };
    kv("id", &r.doc_id.to_string());
    kv("title", &one_line(&r.title));
    kv("path", &r.path.as_deref().map(path_key).unwrap_or_default());
    kv("untitled", &r.untitled_no.to_string());
    kv("enc", &enc_key(r.enc));
    kv("eol", eol_key(r.eol));
    kv("lossy", b(r.lossy_load));
    kv("mixed", b(r.mixed_eol));
    kv(
        "fingerprint",
        &r.fingerprint.as_ref().map(|f| f.to_record()).unwrap_or_default(),
    );
    kv("digest", &r.plain_digest.map(|d| d.to_string()).unwrap_or_default());
    kv("cursor", &r.cursor.to_string());
    kv("saved", &r.saved_at.to_string());
    kv("len", &r.text.len().to_string());
    h.push('\n');
    let mut out = h.into_bytes();
    out.extend_from_slice(r.text.as_bytes());
    out
}

/// 退避のファイルの中身を読む。形が違う・本文の長さが合わない (書きかけ・壊れている) ときはエラー
pub fn decode(bytes: &[u8]) -> Result<Record, String> {
    let sep = bytes
        .windows(2)
        .position(|w| w == b"\n\n")
        .ok_or("見出しの終わりが無い")?;
    let head = std::str::from_utf8(&bytes[..sep]).map_err(|_| "見出しが UTF-8 でない")?;
    let body = &bytes[sep + 2..];
    let mut lines = head.split('\n');
    if lines.next() != Some(MAGIC) {
        return Err("退避のファイルではない".into());
    }
    let mut map = std::collections::HashMap::new();
    for l in lines {
        let (k, v) = l.split_once('=').ok_or("見出しの形が違う")?;
        map.insert(k, v);
    }
    let get = |k: &str| map.get(k).copied().ok_or_else(|| format!("{k} が無い"));
    let num = |k: &str| -> Result<u64, String> { get(k)?.parse().map_err(|_| format!("{k} が数でない")) };
    let flag = |k: &str| -> Result<bool, String> {
        match get(k)? {
            "1" => Ok(true),
            "0" => Ok(false),
            _ => Err(format!("{k} の値が違う")),
        }
    };
    let len = num("len")? as usize;
    if body.len() != len {
        return Err("本文の長さが合わない".into());
    }
    let text = String::from_utf8(body.to_vec()).map_err(|_| "本文が UTF-8 でない")?;
    let path = match get("path")? {
        "" => None,
        v => Some(path_from_key(v).ok_or("パスの形が違う")?),
    };
    let fingerprint = match get("fingerprint")? {
        "" => None,
        v => Some(Fingerprint::from_record(v).ok_or("指紋の形が違う")?),
    };
    let plain_digest = match get("digest")? {
        "" => None,
        v => Some(v.parse().map_err(|_| "digest が数でない")?),
    };
    Ok(Record {
        doc_id: num("id")?,
        title: get("title")?.to_owned(),
        path,
        untitled_no: num("untitled")? as usize,
        enc: enc_from_key(get("enc")?).ok_or("文字コードが分からない")?,
        eol: eol_from_key(get("eol")?).ok_or("改行コードが分からない")?,
        lossy_load: flag("lossy")?,
        mixed_eol: flag("mixed")?,
        fingerprint,
        plain_digest,
        cursor: num("cursor")? as usize,
        saved_at: num("saved")?,
        text,
    })
}

/// 並び (ウィンドウごとの文書の id の列) を `layout` の中身にする
fn encode_layout(groups: &[Vec<u64>]) -> String {
    let mut s = String::new();
    for g in groups {
        let ids: Vec<String> = g.iter().map(|i| i.to_string()).collect();
        s.push_str(&ids.join(" "));
        s.push('\n');
    }
    s
}

fn decode_layout(s: &str) -> Vec<Vec<u64>> {
    s.lines()
        .map(|l| l.split(' ').filter_map(|v| v.parse().ok()).collect::<Vec<u64>>())
        .filter(|g| !g.is_empty())
        .collect()
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn doc_file(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("doc-{id}.{DOC_EXT}"))
}

/// 一時ファイルに書いてから置き換える (書きかけで落ちても、前の版が残る)
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let r = (|| {
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)
    })();
    if r.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    r
}

/// `lock` を独占して開く。開けたら、そのフォルダはこのプロセスのもの。
/// 共有違反 (ほかのプロセスが開いている) なら `Err`。
///
/// 削除だけは共有する (自分で握ったまま、消して片付けられるように)。ほかのプロセスが
/// 同じように開こうとすると、書き込みを共有していないので失敗する
fn open_lock(path: &Path) -> io::Result<File> {
    let mut o = fs::OpenOptions::new();
    o.read(true).write(true).create(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_DELETE: u32 = 0x4;
        o.share_mode(FILE_SHARE_DELETE);
    }
    o.open(path)
}

/// 書き込みのスレッドへの仕事
enum Job {
    Write(Box<Record>),
    /// 書けたら、`old` (復元した元の退避のファイル) を消す
    WriteThenRemove(Box<Record>, PathBuf),
    Remove(u64),
    Layout(Vec<Vec<u64>>),
    /// ここまでの仕事が済んだら知らせる
    Flush(mpsc::Sender<()>),
}

fn run_job(dir: &Path, job: Job) {
    match job {
        Job::Write(r) => {
            let _ = write_atomic(&doc_file(dir, r.doc_id), &encode(&r));
        }
        Job::WriteThenRemove(r, old) => {
            if write_atomic(&doc_file(dir, r.doc_id), &encode(&r)).is_ok() {
                let _ = fs::remove_file(old);
            }
        }
        Job::Remove(id) => {
            let _ = fs::remove_file(doc_file(dir, id));
        }
        Job::Layout(g) => {
            let _ = write_atomic(&dir.join(LAYOUT_NAME), encode_layout(&g).as_bytes());
        }
        Job::Flush(tx) => {
            let _ = tx.send(());
        }
    }
}

enum Writer {
    Thread {
        tx: mpsc::Sender<Job>,
        handle: std::thread::JoinHandle<()>,
    },
    /// その場で書く (テスト用・スレッドを作れなかったとき)
    Sync,
}

/// このプロセスの退避のフォルダ
pub struct Session {
    dir: PathBuf,
    lock: Option<File>,
    writer: Writer,
}

impl Session {
    /// 自分のフォルダを作って握る。書き込みはスレッドで行う
    pub fn create(root: &Path) -> io::Result<Session> {
        Self::create_with(root, true)
    }

    /// 書き込みをその場で行う (テスト用)
    #[cfg(test)]
    pub fn create_sync(root: &Path) -> io::Result<Session> {
        Self::create_with(root, false)
    }

    fn create_with(root: &Path, thread: bool) -> io::Result<Session> {
        fs::create_dir_all(root)?;
        let pid = std::process::id();
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let mut last = io::Error::new(io::ErrorKind::Other, "退避のフォルダを作れない");
        // 作った直後 (握る前) のフォルダを、ほかのプロセスが空の退避分として片付けることがある。
        // そのときは別の名前で作り直す
        for n in 0..8 {
            let dir = root.join(format!("{pid}-{ms}-{n}"));
            if let Err(e) = fs::create_dir(&dir) {
                last = e;
                continue;
            }
            match open_lock(&dir.join(LOCK_NAME)) {
                Ok(lock) => {
                    let writer = if thread {
                        let (tx, rx) = mpsc::channel::<Job>();
                        let d = dir.clone();
                        match std::thread::Builder::new()
                            .name("recovery-writer".into())
                            .spawn(move || {
                                for job in rx {
                                    run_job(&d, job);
                                }
                            }) {
                            Ok(handle) => Writer::Thread { tx, handle },
                            Err(_) => Writer::Sync,
                        }
                    } else {
                        Writer::Sync
                    };
                    return Ok(Session {
                        dir,
                        lock: Some(lock),
                        writer,
                    });
                }
                Err(e) => {
                    last = e;
                    let _ = fs::remove_dir(&dir);
                }
            }
        }
        Err(last)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn send(&self, job: Job) {
        match &self.writer {
            Writer::Thread { tx, .. } => {
                if let Err(mpsc::SendError(job)) = tx.send(job) {
                    run_job(&self.dir, job);
                }
            }
            Writer::Sync => run_job(&self.dir, job),
        }
    }

    pub fn write_doc(&self, r: Record) {
        self.send(Job::Write(Box::new(r)));
    }

    /// 復元した文書を自分のフォルダへ書き、書けたら元の退避のファイルを消す
    /// (間で落ちても、どちらかが必ず残る)
    pub fn write_restored(&self, r: Record, old: PathBuf) {
        self.send(Job::WriteThenRemove(Box::new(r), old));
    }

    pub fn remove_doc(&self, id: u64) {
        self.send(Job::Remove(id));
    }

    pub fn write_layout(&self, groups: Vec<Vec<u64>>) {
        self.send(Job::Layout(groups));
    }

    /// ここまでに頼んだ書き込みが済むまで待つ
    pub fn flush(&self) {
        if let Writer::Thread { tx, .. } = &self.writer {
            let (ftx, frx) = mpsc::channel();
            if tx.send(Job::Flush(ftx)).is_ok() {
                let _ = frx.recv();
            }
        }
    }

    /// 終わる。頼んだ書き込みを済ませてから、`remove` なら自分のフォルダを消す
    /// (消さないときは、握りを放すだけ: 次の起動で復元の一覧に出る)
    pub fn finish(mut self, remove: bool) {
        if let Writer::Thread { tx, handle } = std::mem::replace(&mut self.writer, Writer::Sync) {
            drop(tx);
            let _ = handle.join();
        }
        drop(self.lock.take());
        if remove {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

/// 元のファイルの今の状態 (退避した時点と比べて)
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DiskState {
    /// 変わっていない (または、元のファイルが無い文書)
    Same,
    /// ほかで書き換えられた (または、退避の時点では無かったファイルができた)
    Changed,
    /// 元のファイルが見つからない
    Missing,
}

fn disk_state(r: &Record) -> DiskState {
    let Some(p) = &r.path else {
        return DiskState::Same;
    };
    match (&r.fingerprint, fileio::fingerprint(p)) {
        (_, None) if r.fingerprint.is_some() => DiskState::Missing,
        (None, None) => DiskState::Same,
        (Some(a), Some(b)) if *a == b => DiskState::Same,
        _ => DiskState::Changed,
    }
}

/// 終わったプロセスの退避分の文書 1 つ
pub struct Found {
    pub file: PathBuf,
    pub rec: Record,
    pub disk: DiskState,
}

/// 握った (持ち主が終わっている) 退避のフォルダ
pub struct Claimed {
    dir: PathBuf,
    lock: Option<File>,
    pub docs: Vec<Found>,
    /// ウィンドウごとの文書の id の並び
    pub layout: Vec<Vec<u64>>,
}

impl Claimed {
    #[cfg(test)]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 文書 `file` を一覧から外して返す (ファイルはまだ消さない)
    pub fn take(&mut self, file: &Path) -> Option<Found> {
        let i = self.docs.iter().position(|f| f.file == file)?;
        Some(self.docs.remove(i))
    }

    /// 文書 `file` を破棄する (ファイルを消す)
    pub fn discard(&mut self, file: &Path) -> bool {
        match self.take(file) {
            Some(f) => {
                let _ = fs::remove_file(&f.file);
                true
            }
            None => false,
        }
    }

    /// 片付ける。文書が残っていなければフォルダごと消す (残っていれば握りを放すだけ)。
    /// 復元した文書の元のファイルは、書き込みのスレッドが消すので、それを済ませてから呼ぶこと
    pub fn close(mut self) {
        let empty = self.docs.is_empty();
        drop(self.lock.take());
        if empty {
            remove_session_dir(&self.dir);
        }
    }
}

/// 文書の無くなったフォルダを消す。退避のファイルが残っていたら (復元した文書の書き込みに
/// 失敗して元が残ったなど) 消さない
fn remove_session_dir(dir: &Path) {
    let has_doc = fs::read_dir(dir).is_ok_and(|rd| {
        rd.flatten()
            .any(|e| e.path().extension().is_some_and(|x| x == DOC_EXT))
    });
    if !has_doc {
        let _ = fs::remove_dir_all(dir);
    }
}

/// 退避のフォルダの中の文書を読む。壊れたファイルは数だけ返す
fn read_docs(dir: &Path) -> (Vec<Found>, usize) {
    let mut docs = Vec::new();
    let mut broken = 0;
    let Ok(rd) = fs::read_dir(dir) else {
        return (docs, 0);
    };
    for e in rd.flatten() {
        let p = e.path();
        if !p.extension().is_some_and(|x| x == DOC_EXT) {
            continue;
        }
        match fs::read(&p).map_err(|e| e.to_string()).and_then(|b| decode(&b)) {
            Ok(rec) => {
                let disk = disk_state(&rec);
                docs.push(Found { file: p, rec, disk });
            }
            Err(_) => {
                // 壊れたファイルは一覧に出さない (フォルダを片付けるときに一緒に消える)
                let _ = fs::remove_file(&p);
                broken += 1;
            }
        }
    }
    (docs, broken)
}

/// `root` の下の、持ち主の終わった退避のフォルダを握って読む (自分の `own` は除く)。
/// 動いているプロセスの分には触らない。文書の無いフォルダは片付ける
pub fn claim_orphans(root: &Path, own: &Path) -> Vec<Claimed> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(root) else {
        return out;
    };
    for e in rd.flatten() {
        let dir = e.path();
        if dir == own || !dir.is_dir() {
            continue;
        }
        // 開けない (共有違反など) のは、動いているプロセスの分
        let Ok(lock) = open_lock(&dir.join(LOCK_NAME)) else {
            continue;
        };
        let (mut docs, _broken) = read_docs(&dir);
        if docs.is_empty() {
            drop(lock);
            remove_session_dir(&dir);
            continue;
        }
        let layout = fs::read_to_string(dir.join(LAYOUT_NAME))
            .map(|s| decode_layout(&s))
            .unwrap_or_default();
        // 並びの順 (並びに無いものは後ろ、その中は退避した順)
        let pos = |id: u64| {
            layout
                .iter()
                .flatten()
                .position(|&x| x == id)
                .unwrap_or(usize::MAX)
        };
        docs.sort_by_key(|f| (pos(f.rec.doc_id), f.rec.saved_at, f.rec.doc_id));
        out.push(Claimed {
            dir,
            lock: Some(lock),
            docs,
            layout,
        });
    }
    // 古い退避分から
    out.sort_by_key(|c| c.docs.iter().map(|f| f.rec.saved_at).min().unwrap_or(0));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tmp(PathBuf);
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    impl Tmp {
        fn new() -> Self {
            let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let d = std::env::temp_dir().join(format!("rs_editor_rec_{}_{}", std::process::id(), n));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            Tmp(d)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn rec(id: u64, text: &str) -> Record {
        Record {
            doc_id: id,
            title: format!("無題 {id}"),
            path: None,
            untitled_no: id as usize,
            enc: Enc::Utf8,
            eol: Eol::CrLf,
            lossy_load: false,
            mixed_eol: false,
            fingerprint: None,
            plain_digest: None,
            cursor: 0,
            saved_at: 1000 + id,
            text: text.into(),
        }
    }

    fn docs_in(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".rsr"))
            .collect();
        v.sort();
        v
    }

    #[test]
    fn encode_decode_roundtrip() {
        let t = Tmp::new();
        let p = t.0.join("a b\u{3042}.txt");
        fs::write(&p, b"x").unwrap();
        let fp = fileio::fingerprint_digested(&p).unwrap();
        let encs = [
            Enc::Utf8,
            Enc::Utf8Bom,
            Enc::Utf16Le,
            Enc::Utf16Be,
            Enc::Utf16LeNoBom,
            Enc::Utf16BeNoBom,
            Enc::Legacy(encoding_rs::SHIFT_JIS),
            Enc::Legacy(encoding_rs::EUC_KR),
        ];
        for (i, enc) in encs.into_iter().enumerate() {
            for eol in [Eol::Lf, Eol::CrLf, Eol::Cr] {
                let r = Record {
                    doc_id: 7,
                    title: "a\nb".into(),
                    path: Some(p.clone()),
                    untitled_no: 0,
                    enc,
                    eol,
                    lossy_load: i % 2 == 0,
                    mixed_eol: i % 3 == 0,
                    fingerprint: Some(fp.clone()),
                    plain_digest: Some(u64::MAX - 1),
                    cursor: 3,
                    saved_at: 42,
                    text: "本文\n\n二行目\r\n=x".into(),
                };
                let back = decode(&encode(&r)).unwrap();
                assert_eq!(back.title, "a b");
                assert_eq!(back, Record { title: "a b".into(), ..r });
                assert_eq!(back.fingerprint.unwrap().to_record(), fp.to_record());
            }
        }
        // 元のファイルの無い文書
        let r = rec(1, "");
        assert_eq!(decode(&encode(&r)).unwrap(), r);
    }

    #[cfg(windows)]
    #[test]
    fn path_with_unpaired_surrogate_survives() {
        use std::os::windows::ffi::OsStringExt;
        let p = PathBuf::from(std::ffi::OsString::from_wide(&[0x44, 0x3A, 0x5C, 0xD800, 0x61]));
        let r = Record {
            path: Some(p.clone()),
            ..rec(1, "x")
        };
        assert_eq!(decode(&encode(&r)).unwrap().path, Some(p));
    }

    #[test]
    fn broken_data_is_rejected() {
        let good = encode(&rec(1, "hello"));
        // 途中で切れている (書きかけ)
        assert!(decode(&good[..good.len() - 1]).is_err());
        // 本文が長すぎる
        let mut long = good.clone();
        long.push(b'x');
        assert!(decode(&long).is_err());
        // 見出しが違う
        assert!(decode(b"hello\n\nworld").is_err());
        assert!(decode(b"").is_err());
        // 値が壊れている
        let s = String::from_utf8(good.clone()).unwrap();
        assert!(decode(s.replace("enc=utf8", "enc=nope").as_bytes()).is_err());
        assert!(decode(s.replace("eol=crlf", "eol=?").as_bytes()).is_err());
        assert!(decode(s.replace("lossy=0", "lossy=2").as_bytes()).is_err());
        // 本文が UTF-8 でない
        let mut bad = encode(&rec(1, "ab"));
        let n = bad.len();
        bad[n - 1] = 0xFF;
        assert!(decode(&bad).is_err());
    }

    #[test]
    fn session_writes_and_removes() {
        for thread in [false, true] {
            let t = Tmp::new();
            let s = Session::create_with(&t.0, thread).unwrap();
            s.write_doc(rec(1, "one"));
            s.write_doc(rec(2, "two"));
            s.write_doc(rec(1, "one v2"));
            s.write_layout(vec![vec![2, 1]]);
            s.flush();
            assert_eq!(docs_in(s.dir()), vec!["doc-1.rsr", "doc-2.rsr"]);
            let back = decode(&fs::read(s.dir().join("doc-1.rsr")).unwrap()).unwrap();
            assert_eq!(back.text, "one v2");
            assert_eq!(
                decode_layout(&fs::read_to_string(s.dir().join("layout")).unwrap()),
                vec![vec![2, 1]]
            );
            // 一時ファイルは残らない
            assert!(!fs::read_dir(s.dir())
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().ends_with(".tmp")));
            s.remove_doc(1);
            s.flush();
            assert_eq!(docs_in(s.dir()), vec!["doc-2.rsr"]);
            let dir = s.dir().to_path_buf();
            s.finish(true);
            assert!(!dir.exists());
        }
    }

    #[test]
    fn finish_without_remove_leaves_files_for_next_start() {
        let t = Tmp::new();
        let s = Session::create(&t.0).unwrap();
        s.write_doc(rec(1, "keep"));
        let dir = s.dir().to_path_buf();
        s.finish(false);
        assert_eq!(docs_in(&dir), vec!["doc-1.rsr"]);
        // 次の起動では、終わったプロセスの分として見える
        let me = Session::create_sync(&t.0).unwrap();
        let found = claim_orphans(&t.0, me.dir());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].docs[0].rec.text, "keep");
    }

    #[cfg(windows)]
    #[test]
    fn running_process_is_not_claimed() {
        let t = Tmp::new();
        // 動いているプロセスの分 (握りを放していない)
        let other = Session::create_sync(&t.0).unwrap();
        other.write_doc(rec(1, "alive"));
        let me = Session::create_sync(&t.0).unwrap();
        assert!(claim_orphans(&t.0, me.dir()).is_empty());
        // 自分のフォルダも出さない
        me.write_doc(rec(5, "mine"));
        assert!(claim_orphans(&t.0, me.dir()).is_empty());
        assert!(other.dir().join("doc-1.rsr").exists());
        // 終わったら出る
        let odir = other.dir().to_path_buf();
        other.finish(false);
        let found = claim_orphans(&t.0, me.dir());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].dir(), odir);
    }

    #[cfg(windows)]
    #[test]
    fn claimed_session_cannot_be_claimed_twice() {
        let t = Tmp::new();
        let dead = Session::create_sync(&t.0).unwrap();
        dead.write_doc(rec(1, "x"));
        dead.finish(false);
        let a = Session::create_sync(&t.0).unwrap();
        let b = Session::create_sync(&t.0).unwrap();
        let first = claim_orphans(&t.0, a.dir());
        assert_eq!(first.len(), 1);
        // 握っている間は、ほかのプロセスには出ない
        assert!(claim_orphans(&t.0, b.dir()).is_empty());
        // 「あとで」(握りを放すだけ) なら、また出る
        for c in first {
            c.close();
        }
        assert_eq!(claim_orphans(&t.0, b.dir()).len(), 1);
    }

    #[test]
    fn broken_and_temp_files_are_not_listed() {
        let t = Tmp::new();
        let dead = Session::create_sync(&t.0).unwrap();
        dead.write_doc(rec(1, "good"));
        let dir = dead.dir().to_path_buf();
        dead.finish(false);
        fs::write(dir.join("doc-2.rsr"), b"garbage").unwrap();
        let mut half = encode(&rec(3, "half written"));
        half.truncate(half.len() - 3);
        fs::write(dir.join("doc-3.rsr"), &half).unwrap();
        fs::write(dir.join("doc-4.rsr.tmp"), encode(&rec(4, "tmp"))).unwrap();
        let me = Session::create_sync(&t.0).unwrap();
        let found = claim_orphans(&t.0, me.dir());
        assert_eq!(found.len(), 1);
        let texts: Vec<&str> = found[0].docs.iter().map(|f| f.rec.text.as_str()).collect();
        assert_eq!(texts, vec!["good"]);
    }

    #[test]
    fn only_broken_files_cleans_the_folder() {
        let t = Tmp::new();
        let dead = Session::create_sync(&t.0).unwrap();
        let dir = dead.dir().to_path_buf();
        dead.finish(false);
        fs::write(dir.join("doc-2.rsr"), b"garbage").unwrap();
        let me = Session::create_sync(&t.0).unwrap();
        assert!(claim_orphans(&t.0, me.dir()).is_empty());
        assert!(!dir.exists());
        // 文書の無いフォルダ (lock が無いものも) も片付く
        let empty = t.0.join("123-0-0");
        fs::create_dir(&empty).unwrap();
        assert!(claim_orphans(&t.0, me.dir()).is_empty());
        assert!(!empty.exists());
    }

    #[test]
    fn discard_and_close() {
        let t = Tmp::new();
        let dead = Session::create_sync(&t.0).unwrap();
        dead.write_doc(rec(1, "a"));
        dead.write_doc(rec(2, "b"));
        dead.write_layout(vec![vec![2], vec![1]]);
        let dir = dead.dir().to_path_buf();
        dead.finish(false);
        let me = Session::create_sync(&t.0).unwrap();
        let mut found = claim_orphans(&t.0, me.dir());
        let mut c = found.remove(0);
        // 並びの順
        assert_eq!(c.docs.iter().map(|f| f.rec.doc_id).collect::<Vec<_>>(), vec![2, 1]);
        assert_eq!(c.layout, vec![vec![2], vec![1]]);
        let f2 = c.docs[0].file.clone();
        assert!(c.discard(&f2));
        assert!(!f2.exists());
        assert!(!c.discard(&f2));
        // 1 つ残したまま閉じる: フォルダは残る
        c.close();
        assert!(dir.exists());
        let mut found = claim_orphans(&t.0, me.dir());
        let mut c = found.remove(0);
        let f1 = c.docs[0].file.clone();
        // 復元: 自分のフォルダへ書いてから元を消す
        let got = c.take(&f1).unwrap();
        me.write_restored(Record { doc_id: 9, ..got.rec }, got.file);
        me.flush();
        assert!(!f1.exists());
        assert_eq!(docs_in(me.dir()), vec!["doc-9.rsr"]);
        c.close();
        assert!(!dir.exists());
    }

    #[test]
    fn restore_keeps_old_file_if_write_fails() {
        let t = Tmp::new();
        let me = Session::create_sync(&t.0).unwrap();
        let old = t.0.join("old.rsr");
        fs::write(&old, b"x").unwrap();
        // 書く先にフォルダがあって書けない
        fs::create_dir(me.dir().join("doc-3.rsr")).unwrap();
        me.write_restored(rec(3, "y"), old.clone());
        assert!(old.exists());
    }

    #[test]
    fn disk_state_detects_changes() {
        let t = Tmp::new();
        let p = t.0.join("f.txt");
        fs::write(&p, b"one").unwrap();
        let r = Record {
            path: Some(p.clone()),
            fingerprint: fileio::fingerprint(&p),
            ..rec(1, "x")
        };
        assert_eq!(disk_state(&r), DiskState::Same);
        fs::write(&p, b"changed!").unwrap();
        assert_eq!(disk_state(&r), DiskState::Changed);
        fs::remove_file(&p).unwrap();
        assert_eq!(disk_state(&r), DiskState::Missing);
        // 退避の時点で無かったファイルができた
        let r2 = Record {
            path: Some(p.clone()),
            fingerprint: None,
            ..rec(2, "x")
        };
        assert_eq!(disk_state(&r2), DiskState::Same);
        fs::write(&p, b"new").unwrap();
        assert_eq!(disk_state(&r2), DiskState::Changed);
        assert_eq!(disk_state(&rec(3, "x")), DiskState::Same);
    }

    #[test]
    fn layout_roundtrip() {
        let g = vec![vec![3, 1, 2], vec![9]];
        assert_eq!(decode_layout(&encode_layout(&g)), g);
        assert_eq!(decode_layout("x\n\n4 y 5\n"), vec![vec![4, 5]]);
    }
}
