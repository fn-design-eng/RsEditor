//! DataClasys (ファイル暗号化製品) で暗号化されたファイルの復号。
//!
//! 暗号化されたファイルは拡張子も名前もそのままで、中身だけが暗号文になっている。
//! 復号は、クライアント (`CLSUClient.exe /d <ファイル>`) にファイルを渡して「その場で」
//! 行う (戻ってから内容が変わるまでに時間がかかることがある)。
//!
//! 元のファイルは書き換えない。作業フォルダ (`%LOCALAPPDATA%\RsEditor\dataclasys\<固有>`) に
//! 複写して、その複写を復号し、中身を読んだら必ず作業フォルダごと消す (平文を残さない)。
//! クライアントが見つからない環境では何もしない (従来どおり開く)。
//! 保存は平文を元のパスへ上書きする (再暗号化はサーバー側が行う)。

use crate::fileio::content_digest;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// 読み込み (バックグラウンド) での復号の待ち時間の上限
pub const LOAD_TIMEOUT: Duration = Duration::from_secs(120);
/// 保存の途中 (UI のスレッドで同期的に行う) での復号の待ち時間の上限。
/// 復号できなければ、通常の「外部で変更された」確認へ進む (長く UI を止めない)
pub const SAVE_TIMEOUT: Duration = Duration::from_secs(10);
/// 復号の完了を確かめる間隔
const POLL: Duration = Duration::from_millis(500);
/// 取り残された作業フォルダを消すまでの時間 (持ち主のプロセスが動いていなければ、時間を待たずに消す)
const STALE_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// 複写の大きさ・内容が、この回数だけ続けて同じなら「復号が終わった」とみなす
/// (間隔 500 ms なら 1 秒以上変わらない)。クライアントが別のプロセスへ処理を渡して先に終わり、
/// 途中の内容 (空・先頭だけ) のまま少し止まることがあるため
const STABLE_POLLS: u32 = 2;
/// 「文字のファイルか」の判定に使う先頭のバイト数
const SAMPLE: usize = 4096;

/// クライアントをファイルに対して実行する処理 (クライアントのパス, 対象ファイル, 待ち時間)。
/// 実際のクライアントは終了まで待つ。テストでは、ファイルを書き換えるだけの代役を渡す
pub type Runner = dyn Fn(&Path, &Path, Duration) -> Result<(), String> + Send + Sync;

/// 復号の環境 (クライアント・実行の仕方・待ち時間・作業フォルダ)
#[derive(Clone)]
pub struct Env {
    /// クライアント。`None` なら復号は行わない
    pub client: Option<PathBuf>,
    pub runner: Arc<Runner>,
    pub timeout: Duration,
    /// 復号の完了を確かめる間隔
    pub poll: Duration,
    /// 作業フォルダの親
    pub root: PathBuf,
}

/// settings.ini の `dataclasys_client` (空なら自動)
static CLIENT_SETTING: Mutex<String> = Mutex::new(String::new());

/// 設定で指定されたクライアントのパスを覚える (起動時と設定の読み込み時に呼ぶ)
pub fn set_client_setting(path: &str) {
    if let Ok(mut g) = CLIENT_SETTING.lock() {
        *g = path.to_string();
    }
}

fn client_setting() -> String {
    CLIENT_SETTING.lock().map(|g| g.clone()).unwrap_or_default()
}

/// 自動で探すクライアントの場所
fn client_candidates() -> Vec<PathBuf> {
    const REL: &str = r"DataClasys\UserClient\CLSUClient.exe";
    let mut v = vec![PathBuf::from(r"C:\Program Files").join(REL)];
    for var in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(base) = std::env::var_os(var) {
            if !base.is_empty() {
                v.push(PathBuf::from(base).join(REL));
            }
        }
    }
    v
}

/// 設定のパス (空でも、存在しなくてもよい) と候補から、使うクライアントを選ぶ。
/// 設定のパスが実在しなければ、候補 (自動) から探す
pub fn find_client_among(configured: &str, candidates: &[PathBuf]) -> Option<PathBuf> {
    let configured = configured.trim();
    if !configured.is_empty() {
        let p = PathBuf::from(configured);
        if p.is_file() {
            return Some(p);
        }
    }
    candidates.iter().find(|p| p.is_file()).cloned()
}

/// 使うクライアント。Windows 以外では常に `None`
pub fn find_client() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    find_client_among(&client_setting(), &client_candidates())
}

/// 作業フォルダの親 (`%LOCALAPPDATA%\RsEditor\dataclasys`)。環境変数が無ければ一時フォルダ
fn workspace_root() -> PathBuf {
    #[cfg(test)]
    {
        std::env::temp_dir().join(format!("rs_editor_dataclasys_test_{}", std::process::id()))
    }
    #[cfg(not(test))]
    {
        let base = std::env::var_os("LOCALAPPDATA")
            .filter(|b| !b.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        base.join("RsEditor").join("dataclasys")
    }
}

impl Env {
    /// 実際の環境 (設定とインストール先から探したクライアント)。
    /// テストでは、`test_support::install` で代役を入れない限りクライアント無し
    pub fn system(timeout: Duration) -> Env {
        #[cfg(test)]
        if let Some(o) = test_support::current() {
            return Env {
                client: Some(o.client),
                runner: o.runner,
                timeout,
                poll: o.poll,
                root: o.root,
            };
        }
        // テストでは、実機のクライアントを使わない (代役を入れたときだけ復号する)
        let client = if cfg!(test) { None } else { find_client() };
        Env {
            client,
            runner: Arc::new(run_client),
            timeout,
            poll: POLL,
            root: workspace_root(),
        }
    }

    pub fn available(&self) -> bool {
        self.client.is_some()
    }
}

/// 先頭のバイト列が「文字のファイル」に見えるか (暗号文・バイナリと区別する)。
/// - 空・BOM (UTF-8 / UTF-16) 付きは文字
/// - BOM が無くて NUL を含むものは、既存の BOM なし UTF-16 の推定 (`encoding`) に当てはまるときだけ文字
///   (ASCII 中心の UTF-16 を暗号文と取り違えて、クライアントへ送らないため)
/// - それ以外は UTF-8 と Shift_JIS で読んでみて、どちらかで、改行・タブを除いた文字のうち
///   表示できる文字が 85% 以上なら文字
pub fn looks_like_text(bytes: &[u8]) -> bool {
    let b = &bytes[..bytes.len().min(SAMPLE)];
    if b.is_empty() {
        return true;
    }
    if b.starts_with(&[0xEF, 0xBB, 0xBF]) || b.starts_with(&[0xFF, 0xFE]) || b.starts_with(&[0xFE, 0xFF]) {
        return true;
    }
    if b.contains(&0) {
        return crate::encoding::guess_utf16_without_bom(b).is_some();
    }
    [encoding_rs::UTF_8, encoding_rs::SHIFT_JIS]
        .iter()
        .any(|enc| printable_ratio(b, enc) >= 0.85)
}

/// `enc` で読んだときの、改行・タブを除いた文字のうち表示できる文字の割合。
/// 先頭のバイト数の区切りで切れた最後の文字 (途中までの多バイト文字) は数えない
fn printable_ratio(b: &[u8], enc: &'static encoding_rs::Encoding) -> f64 {
    let mut dec = enc.new_decoder_without_bom_handling();
    let mut s = String::with_capacity(dec.max_utf8_buffer_length(b.len()).unwrap_or(b.len() * 3 + 16));
    // `last = false`: 末尾の不完全な並びは、誤りとせず保留される
    let _ = dec.decode_to_string(b, &mut s, false);
    let (mut total, mut ok) = (0usize, 0usize);
    for c in s.chars() {
        if matches!(c, '\r' | '\n' | '\t') {
            continue;
        }
        total += 1;
        if !c.is_control() && c != '\u{FFFD}' {
            ok += 1;
        }
    }
    if total == 0 {
        1.0
    } else {
        ok as f64 / total as f64
    }
}

/// 実際のクライアントを実行して、終了まで待つ (時間切れなら止める)。
/// 終了コードが 0 以外なら失敗
fn run_client(client: &Path, file: &Path, timeout: Duration) -> Result<(), String> {
    let mut cmd = std::process::Command::new(client);
    cmd.arg("/d")
        .arg(file)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("復号のプログラムを起動できませんでした: {e}"))?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                return if st.success() {
                    Ok(())
                } else {
                    Err(format!("復号のプログラムが失敗しました (終了コード {})", st.code().map_or("不明".to_string(), |c| c.to_string())))
                };
            }
            Ok(None) => {}
            Err(e) => return Err(format!("復号のプログラムの状態を確認できませんでした: {e}")),
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err("復号のプログラムが時間内に終わりませんでした".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

static WORK_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 削除できなかった作業フォルダ (平文が残っている)。以後の復号・保存・終了のたびに削除を再試行する
static PENDING_REMOVALS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// `remove_dir_all` の結果から、作業フォルダが回収済みか。削除できた、または元から無い
/// (`NotFound`) ときだけ回収済みとする。それ以外のエラー (アクセス拒否・使用中など) は、
/// 存在を確かめられないだけで、平文が残っているかもしれないので未回収として扱う
/// (`Path::exists()` はアクセス拒否でも `false` を返すので、成否の判定には使わない)
fn removal_done(r: &std::io::Result<()>) -> bool {
    match r {
        Ok(()) => true,
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

/// 削除できなかった作業フォルダを、もう一度消してみる。回収できたものは一覧から外す
pub fn retry_pending_removals() {
    let Ok(mut g) = PENDING_REMOVALS.lock() else {
        return;
    };
    g.retain(|p| !removal_done(&std::fs::remove_dir_all(p)));
}

/// 削除の再試行の間隔 (バックグラウンド)
const RETRY_INTERVAL: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(5)
};
/// 再試行のスレッドが動いているか
static RETRY_RUNNING: AtomicBool = AtomicBool::new(false);

/// 削除できなかった作業フォルダがある間、バックグラウンドで一定間隔ごとに削除を再試行する。
/// スレッドは 1 つだけ (遅延して起動し、一覧が空になったら終わる)。UI は止めない
fn ensure_retry_thread() {
    if RETRY_RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    let spawned = std::thread::Builder::new().name("dc-retry".into()).spawn(|| loop {
        std::thread::sleep(RETRY_INTERVAL);
        retry_pending_removals();
        let pending = || PENDING_REMOVALS.lock().is_ok_and(|g| !g.is_empty());
        if !pending() {
            RETRY_RUNNING.store(false, Ordering::SeqCst);
            // 終わると決めた直後に追加されていたら、続ける (追加した側は、動いているとみなして起動しない)
            if pending() && !RETRY_RUNNING.swap(true, Ordering::SeqCst) {
                continue;
            }
            return;
        }
    });
    if spawned.is_err() {
        RETRY_RUNNING.store(false, Ordering::SeqCst);
    }
}

/// 作業フォルダ。捨てるとき (エラーのときも) 必ず中身ごと消す。
/// 作業フォルダは `%LOCALAPPDATA%` の下にあり、そのフォルダは利用者本人 (と管理者) だけが読める
/// アクセス権を継承するので、明示的なアクセス権は付けない
struct WorkDir {
    path: PathBuf,
    done: bool,
    /// 回収済みか (`remove` の結果)
    removed: bool,
}

impl WorkDir {
    fn create(root: &Path) -> Result<WorkDir, String> {
        std::fs::create_dir_all(root).map_err(|e| format!("作業フォルダを作れませんでした: {e}"))?;
        for _ in 0..32 {
            let n = WORK_COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            // 名前の先頭は持ち主のプロセス番号 (異常終了で残ったものを、起動時に見分けて消すため)
            let dir = root.join(format!("{}-{}-{}", std::process::id(), nanos, n));
            match std::fs::create_dir(&dir) {
                Ok(()) => {
                    return Ok(WorkDir {
                        path: dir,
                        done: false,
                        removed: false,
                    })
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("作業フォルダを作れませんでした: {e}")),
            }
        }
        Err("作業フォルダを作れませんでした".into())
    }

    /// 中身ごと消す。消せたら `true`。消せなければ、後で再試行する一覧に入れて `false`
    fn remove(&mut self) -> bool {
        if self.done {
            return self.removed;
        }
        self.done = true;
        // クライアントやウイルス対策ソフトがまだ開いていることがあるので、少し待って再試行する
        for i in 0..10 {
            if removal_done(&std::fs::remove_dir_all(&self.path)) {
                self.removed = true;
                return true;
            }
            if i < 9 {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        if let Ok(mut g) = PENDING_REMOVALS.lock() {
            g.push(self.path.clone());
        }
        ensure_retry_thread();
        false
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        self.remove();
    }
}

/// 復号した結果 (テストで使う。本体は `decrypt_bytes_notice` を直接使う)
#[cfg(test)]
pub struct Decrypted {
    pub bytes: Vec<u8>,
    /// 利用者に知らせること (作業用の複写を消せなかった、など)
    pub notice: Option<String>,
}

/// 複写の内容が「復号の終わった文字のファイル」に見えるか。空・元の暗号文のまま・文字に見えない
/// 内容は、まだ途中 (またはクライアントが途中で止まった) として認めない。
/// `allow_empty` は、平文が空だと分かっているとき (空の文書を保存した直後の確認) だけ、空を認める
fn is_complete(bytes: &[u8], cipher: &[u8], allow_empty: bool) -> bool {
    (!bytes.is_empty() || cipher.is_empty() || allow_empty) && bytes != cipher && looks_like_text(bytes)
}

/// 暗号文 `cipher` (ファイル名は `name`) を作業フォルダへ書き出して復号し、復号された内容を返す。
/// 元のファイルには触れない (読んだ内容だけを使うので、読んだ版と復号する版は同じ)。
/// 完了の条件は、クライアントが終わったあとに、複写が `is_complete` を満たし、
/// かつ大きさと内容が `STABLE_POLLS` 回続けて同じであること。
/// 作業フォルダは、成功・失敗にかかわらず消す (消せなかったときは `notice` で知らせ、再試行する)
#[cfg(test)]
pub fn decrypt_bytes(cipher: &[u8], name: &OsStr, env: &Env) -> Result<Decrypted, String> {
    let (result, notice) = decrypt_bytes_notice(cipher, name, env);
    result.map(|bytes| Decrypted { bytes, notice })
}

/// `decrypt_bytes` と同じだが、削除できなかった知らせを、復号の成否とは独立に返す
/// (復号に失敗したときも、平文の複写が残っていれば知らせる)
pub fn decrypt_bytes_notice(cipher: &[u8], name: &OsStr, env: &Env) -> (Result<Vec<u8>, String>, Option<String>) {
    decrypt_bytes_notice_with(cipher, name, env, false)
}

/// `decrypt_bytes_notice` と同じ。`allow_empty` は `is_complete` を参照
fn decrypt_bytes_notice_with(
    cipher: &[u8],
    name: &OsStr,
    env: &Env,
    allow_empty: bool,
) -> (Result<Vec<u8>, String>, Option<String>) {
    let Some(client) = env.client.as_deref() else {
        return (Err("DataClasys のクライアントが見つかりません".to_string()), None);
    };
    retry_pending_removals();
    let started = Instant::now();
    let mut work = match WorkDir::create(&env.root) {
        Ok(w) => w,
        Err(e) => return (Err(e), None),
    };
    let file_name = Path::new(name)
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| "file".into());
    let copy = work.path.join(file_name);
    let result = match std::fs::write(&copy, cipher) {
        Ok(()) => wait_decrypted(client, &copy, cipher, env, started, allow_empty),
        Err(e) => Err(format!("作業用の複写を作れませんでした: {e}")),
    };
    let removed = work.remove();
    let notice = (!removed).then(|| {
        format!(
            "復号した一時ファイルを削除できませんでした: {}",
            work.path.display()
        )
    });
    (result, notice)
}

/// クライアントを実行して、複写が復号されて安定するまで待つ
fn wait_decrypted(
    client: &Path,
    copy: &Path,
    cipher: &[u8],
    env: &Env,
    started: Instant,
    allow_empty: bool,
) -> Result<Vec<u8>, String> {
    (env.runner)(client, copy, env.timeout)?;
    let mut last: Option<(usize, u64)> = None;
    let mut stable = 0u32;
    loop {
        // 開けない・読めない間 (クライアントが使用中) は、まだ途中として待つ
        match std::fs::read(copy) {
            Ok(bytes) => {
                let sig = (bytes.len(), content_digest(&bytes));
                if last == Some(sig) {
                    stable += 1;
                } else {
                    last = Some(sig);
                    stable = 0;
                }
                if stable >= STABLE_POLLS && is_complete(&bytes, cipher, allow_empty) {
                    return Ok(bytes);
                }
            }
            Err(_) => {
                last = None;
                stable = 0;
            }
        }
        if started.elapsed() >= env.timeout {
            return Err(format!(
                "{} 秒たっても復号されたファイルになりませんでした",
                env.timeout.as_secs()
            ));
        }
        std::thread::sleep(env.poll);
    }
}

/// ディスクのファイルの内容 `disk` (ファイル名は `name`) が、`known_plain` (最後に知っていた平文の要約) を
/// 暗号化し直しただけのものか。呼び出し側が一度だけ読んだ内容を使う (指紋と同じ版を調べる)。
/// 内容が文字に見えるとき (平文のまま変更されている) や、クライアントが無いとき、
/// 復号できないときは `false`
pub fn is_reencryption_of(disk: &[u8], name: &OsStr, known_plain: u64, env: &Env) -> Reencryption {
    if !env.available() || looks_like_text(disk) {
        return Reencryption {
            matched: false,
            notice: None,
        };
    }
    // 最後に知っていた平文が空なら、空の復号結果も完了と認める (空の文書を保存した後)
    let allow_empty = known_plain == content_digest(b"");
    let (result, notice) = decrypt_bytes_notice_with(disk, name, env, allow_empty);
    Reencryption {
        matched: matches!(result, Ok(b) if content_digest(&b) == known_plain),
        notice,
    }
}

/// `is_reencryption_of` の結果。作業用の複写を消せなかった知らせは、
/// 復号や一致の成否とは独立に `notice` で返す
pub struct Reencryption {
    /// 最後に知っていた平文を暗号化し直しただけか
    pub matched: bool,
    /// 利用者に知らせること (作業用の複写を消せなかった、など)
    pub notice: Option<String>,
}

/// プロセス番号 `pid` のプロセスが動いているか。調べられないときは、動いているとみなす (消さない側)
#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_INVALID_PARAMETER};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    /// 終了コードが「まだ動いている」を表す値
    const STILL_ACTIVE: u32 = 259;
    // SAFETY: 取得したハンドルは必ず閉じる。出力先は有効な u32
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h == 0 {
            // その番号のプロセスが無い (終了している) ときだけ「動いていない」
            return GetLastError() != ERROR_INVALID_PARAMETER;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(h, &mut code) != 0;
        CloseHandle(h);
        !ok || code == STILL_ACTIVE
    }
}

#[cfg(not(windows))]
fn process_alive(_pid: u32) -> bool {
    true
}

/// 取り残された作業フォルダ (異常終了で残ったもの) を消す。
/// 持ち主のプロセス (フォルダ名の先頭の番号) が動いていないもの、または `max_age` より古いもの
fn cleanup_in(root: &Path, max_age: Duration, alive: &dyn Fn(u32) -> bool) {
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    let now = SystemTime::now();
    let me = std::process::id();
    for e in rd.flatten() {
        let p = e.path();
        let Ok(m) = e.metadata() else { continue };
        if !m.is_dir() {
            continue;
        }
        let old = m
            .modified()
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age >= max_age);
        let orphan = e
            .file_name()
            .to_string_lossy()
            .split('-')
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .is_some_and(|pid| pid != me && !alive(pid));
        if old || orphan {
            let _ = std::fs::remove_dir_all(&p);
        }
    }
}

pub fn cleanup_stale_in(root: &Path, max_age: Duration) {
    cleanup_in(root, max_age, &process_alive);
}

/// 起動時の後始末 (持ち主が動いていない、または 24 時間より古い作業フォルダを消す)
pub fn cleanup_stale() {
    cleanup_stale_in(&workspace_root(), STALE_AGE);
}

#[cfg(test)]
pub mod test_support {
    //! 他のモジュールのテストから、クライアントの代役を入れるための仕組み
    use super::*;

    #[derive(Clone)]
    pub struct Override {
        pub client: PathBuf,
        pub runner: Arc<Runner>,
        pub poll: Duration,
        /// このテスト専用の作業フォルダの親 (並行して走る他のテストと混ざらない)
        pub root: PathBuf,
    }

    thread_local! {
        static CURRENT: std::cell::RefCell<Option<Override>> = const { std::cell::RefCell::new(None) };
    }

    /// 入れている間だけ有効 (捨てると外す)。スレッドごとの設定なので、並行して走る他のテストには
    /// 影響しない。読み込みのスレッドへは、`Env::system` を呼んだスレッドの設定が渡る
    pub struct Guard;

    impl Drop for Guard {
        fn drop(&mut self) {
            if let Some(o) = CURRENT.with(|c| c.borrow_mut().take()) {
                let _ = std::fs::remove_dir_all(&o.root);
            }
        }
    }

    pub fn install(runner: Arc<Runner>) -> Guard {
        static N: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "rs_editor_dc_root_{}_{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        CURRENT.with(|c| {
            *c.borrow_mut() = Some(Override {
                client: PathBuf::from("fake-CLSUClient.exe"),
                runner,
                poll: Duration::from_millis(20),
                root,
            })
        });
        Guard
    }

    pub fn current() -> Option<Override> {
        CURRENT.with(|c| c.borrow().clone())
    }

    /// 暗号化したつもりの内容 (NUL を含み、文字に見えない)
    pub const CIPHER_PREFIX: &[u8] = b"\0DCLASYS\0\x01\x02\x03";

    pub fn encrypt(plain: &[u8]) -> Vec<u8> {
        let mut v = CIPHER_PREFIX.to_vec();
        v.extend(plain.iter().map(|b| b ^ 0x5a));
        v
    }

    /// 暗号化し直した印 (暗号文の末尾。復号では読み飛ばす)
    const REENCRYPTED: &[u8] = &[0xff, 0x00, 0xff];

    /// 同じ平文を暗号化し直したもの (本物と同じく、暗号文のバイト列は前と変わる)
    pub fn reencrypt(plain: &[u8]) -> Vec<u8> {
        let mut v = encrypt(plain);
        v.extend_from_slice(REENCRYPTED);
        v
    }

    pub fn decrypt(cipher: &[u8]) -> Option<Vec<u8>> {
        let rest = cipher.strip_prefix(CIPHER_PREFIX)?;
        let rest = rest.strip_suffix(REENCRYPTED).unwrap_or(rest);
        Some(rest.iter().map(|b| b ^ 0x5a).collect())
    }

    /// その場で復号する代役 (暗号化されていないファイルは、そのまま)
    pub fn sync_runner() -> Arc<Runner> {
        Arc::new(|_c, f, _t| {
            let b = std::fs::read(f).map_err(|e| e.to_string())?;
            if let Some(p) = decrypt(&b) {
                std::fs::write(f, p).map_err(|e| e.to_string())?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    fn env_with(runner: Arc<Runner>, timeout: Duration) -> (Env, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "rs_editor_dc_unit_{}_{}",
            std::process::id(),
            WORK_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        (
            Env {
                client: Some(PathBuf::from("fake.exe")),
                runner,
                timeout,
                poll: Duration::from_millis(20),
                root: root.clone(),
            },
            root,
        )
    }

    fn src_file(tag: &str, bytes: &[u8]) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "rs_editor_dc_src_{}_{}_{}",
            tag,
            std::process::id(),
            WORK_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("文書 1.txt");
        std::fs::write(&p, bytes).unwrap();
        p
    }

    /// ファイルを読んで復号する (本番の `load_with` と同じく、読んだ内容を渡す)
    fn decrypt_path(src: &Path, env: &Env) -> Result<Vec<u8>, String> {
        let b = std::fs::read(src).map_err(|e| e.to_string())?;
        decrypt_bytes(&b, src.file_name().unwrap(), env).map(|d| d.bytes)
    }

    fn reenc(src: &Path, known: u64, env: &Env) -> bool {
        match std::fs::read(src) {
            Ok(b) => is_reencryption_of(&b, src.file_name().unwrap(), known, env).matched,
            Err(_) => false,
        }
    }

    fn lcg_bytes(n: usize, nul: bool) -> Vec<u8> {
        let mut x: u64 = 0x1234_5678_9abc_def1;
        (0..n)
            .map(|_| {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let b = (x >> 33) as u8;
                if !nul && b == 0 {
                    1
                } else {
                    b
                }
            })
            .collect()
    }

    // ---- looks_like_text ----

    #[test]
    fn text_detection_basic() {
        assert!(looks_like_text(b""));
        assert!(looks_like_text(b"Hello, world\r\nline 2\tTab\n"));
        assert!(looks_like_text(b"\r\n\r\n"));
        assert!(looks_like_text("日本語の文章です。\r\n二行目。".as_bytes()));
        assert!(looks_like_text(&[0xEF, 0xBB, 0xBF, b'a']));
    }

    #[test]
    fn text_detection_shift_jis() {
        let (b, _, bad) = encoding_rs::SHIFT_JIS.encode("これはシフトJISの文章です。漢字も含みます。\r\n");
        assert!(!bad);
        assert!(looks_like_text(&b));
    }

    #[test]
    fn text_detection_utf16_with_bom() {
        let mut le = vec![0xFF, 0xFE];
        for u in "UTF-16 のテキスト".encode_utf16() {
            le.extend(u.to_le_bytes());
        }
        assert!(le.contains(&0));
        assert!(looks_like_text(&le));
        let mut be = vec![0xFE, 0xFF];
        for u in "UTF-16 BE".encode_utf16() {
            be.extend(u.to_be_bytes());
        }
        assert!(looks_like_text(&be));
        // BOM が無くても、既存の BOM なし UTF-16 の推定に当てはまれば文字
        assert!(looks_like_text(&le[2..]));
    }

    #[test]
    fn text_detection_utf16_without_bom() {
        // ASCII 中心の BOM なし UTF-16 (NUL を多く含む) は文字。クライアントへ送らない
        let mut le = Vec::new();
        let mut be = Vec::new();
        for u in "Hello, plain ASCII text in UTF-16.
Second line.
".encode_utf16() {
            le.extend(u.to_le_bytes());
            be.extend(u.to_be_bytes());
        }
        assert!(le.contains(&0) && be.contains(&0));
        assert!(looks_like_text(&le));
        assert!(looks_like_text(&be));
        // NUL を含んでも、UTF-16 の推定に当てはまらないバイナリ・暗号文は文字ではない
        assert!(!looks_like_text(b"abc\0def\0\0\0"));
        assert!(!looks_like_text(&encrypt(&le)));
    }

    #[test]
    fn text_detection_binary() {
        assert!(!looks_like_text(&lcg_bytes(4096, true)));
        assert!(!looks_like_text(&lcg_bytes(10_000, true)));
        // NUL の無い短い乱数列も文字とは見ない
        assert!(!looks_like_text(&lcg_bytes(200, false)));
        assert!(!looks_like_text(b"abc\0def"));
        assert!(!looks_like_text(&encrypt(b"secret text")));
        assert!(!looks_like_text(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR"));
    }

    #[test]
    fn text_detection_cuts_multibyte_at_boundary() {
        // 4096 バイトの境界で、3 バイト文字の途中が切れる (4096 = 1 + 3 * 1365)
        let mut s = String::from("a");
        s.push_str(&"あ".repeat(2000));
        let b = s.as_bytes();
        assert!(looks_like_text(b));
        assert_eq!(b.len().min(SAMPLE), 4096);
        // 切れ目の位置を 1 バイトずつずらしても文字と判定される
        for pad in 0..3 {
            let mut t = "x".repeat(pad);
            t.push_str(&"漢".repeat(2000));
            assert!(looks_like_text(t.as_bytes()), "pad={pad}");
        }
        // Shift_JIS の 2 バイト文字の途中で切れる
        let a = format!("x{}", "漢字".repeat(2000));
        let (sj, _, _) = encoding_rs::SHIFT_JIS.encode(&a);
        assert!(looks_like_text(&sj));
        let a = "漢字".repeat(2000);
        let (sj, _, _) = encoding_rs::SHIFT_JIS.encode(&a);
        assert!(looks_like_text(&sj));
    }

    #[test]
    fn text_detection_only_looks_at_head() {
        // 先頭 4096 バイトが文字なら、その後ろが何であっても文字
        let mut b = vec![b'a'; SAMPLE];
        b.extend(lcg_bytes(1000, true));
        assert!(looks_like_text(&b));
    }

    // ---- クライアントの選択 ----

    #[test]
    fn client_selection() {
        let d = std::env::temp_dir().join(format!("rs_editor_dc_client_{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let a = d.join("a 日本語 = x.exe");
        let b = d.join("b.exe");
        std::fs::write(&a, b"").unwrap();
        std::fs::write(&b, b"").unwrap();
        let missing = d.join("none.exe");
        // 自動 (候補の先頭の実在するもの)
        assert_eq!(find_client_among("", &[missing.clone(), b.clone()]), Some(b.clone()));
        // 設定が実在すればそれを使う (空白・日本語・'=' を含んでいてもよい。前後の空白は無視)
        let conf = format!("  {}  ", a.display());
        assert_eq!(find_client_among(&conf, &[b.clone()]), Some(a.clone()));
        // 設定が実在しなければ自動へ
        assert_eq!(find_client_among(missing.to_str().unwrap(), &[b.clone()]), Some(b.clone()));
        // 何も無ければ無し
        assert_eq!(find_client_among("", &[missing.clone()]), None);
        // フォルダはクライアントではない
        assert_eq!(find_client_among(d.to_str().unwrap(), &[]), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    // ---- 復号の流れ ----

    #[test]
    fn decrypt_sync_and_cleanup() {
        let (env, root) = env_with(sync_runner(), Duration::from_secs(5));
        let src = src_file("sync", &encrypt("平文のテキスト\r\n".as_bytes()));
        let before = std::fs::read(&src).unwrap();
        let got = decrypt_path(&src, &env).unwrap();
        assert_eq!(got, "平文のテキスト\r\n".as_bytes());
        // 元のファイルは変わらず、作業フォルダは残らない
        assert_eq!(std::fs::read(&src).unwrap(), before);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn decrypt_async_runner_waits_for_change() {
        // 実行はすぐ戻り、少し後でファイルの中身が変わる
        let runner: Arc<Runner> = Arc::new(|_c, f, _t| {
            let f = f.to_path_buf();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                let b = std::fs::read(&f).unwrap();
                // 途中経過 (まだ文字に見えない内容) を書いてから、完成した内容を書く
                std::fs::write(&f, [0u8, 1, 2]).unwrap();
                std::thread::sleep(Duration::from_millis(100));
                std::fs::write(&f, decrypt(&b).unwrap()).unwrap();
            });
            Ok(())
        });
        let (env, root) = env_with(runner, Duration::from_secs(10));
        let src = src_file("async", &encrypt(b"async plain\n"));
        assert_eq!(decrypt_path(&src, &env).unwrap(), b"async plain\n");
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// クライアントが先に終わり、先頭だけ書いてしばらく止まってから残りを書く:
    /// 途中の内容は完成として受け取らず、完成した内容を返す
    #[test]
    fn decrypt_partial_prefix_then_pause_waits_for_complete() {
        let plain: Vec<u8> = "完成した本文\r\n二行目\r\n三行目\r\n".as_bytes().to_vec();
        let p2 = plain.clone();
        let runner: Arc<Runner> = Arc::new(move |_c, f, _t| {
            let f = f.to_path_buf();
            let plain = p2.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                // 先頭だけ (文字に見える途中の内容)
                std::fs::write(&f, &plain[..9]).unwrap();
                // 間隔 (300 ms) の 2 回分 (600 ms) より短く止まる
                std::thread::sleep(Duration::from_millis(400));
                std::fs::write(&f, &plain).unwrap();
            });
            Ok(())
        });
        let (mut env, root) = env_with(runner, Duration::from_secs(10));
        env.poll = Duration::from_millis(300);
        let src = src_file("partial", &encrypt(&plain));
        assert_eq!(decrypt_path(&src, &env).unwrap(), plain);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 空のまま・暗号文のままでは完了としない
    #[test]
    fn decrypt_empty_or_unchanged_output_is_rejected() {
        let runner: Arc<Runner> = Arc::new(|_c, f, _t| {
            std::fs::write(f, b"").map_err(|e| e.to_string())
        });
        let (env, root) = env_with(runner, Duration::from_millis(500));
        let src = src_file("empty", &encrypt(b"secret\n"));
        let e = decrypt_path(&src, &env).unwrap_err();
        assert!(e.contains("復号"), "{e}");
        // 暗号文のまま (何もしないクライアント) も受け取らない
        let (env2, root2) = env_with(Arc::new(|_c, _f, _t| Ok(())), Duration::from_millis(300));
        assert!(decrypt_path(&src_file("same", &encrypt(b"x\n")), &env2).is_err());
        // 完了の判定そのもの
        assert!(!is_complete(b"", b"\0cipher", false));
        assert!(is_complete(b"", b"\0cipher", true), "平文が空と分かっているときだけ");
        assert!(!is_complete(b"\0cipher", b"\0cipher", false));
        assert!(!is_complete(b"\x01\x02\x03\0\x04\x05\x06\x07\x08", b"\0cipher", false));
        assert!(is_complete(b"text\n", b"\0cipher", false));
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&root2);
    }

    /// 復号が終わっても作業フォルダを消せないとき: 結果は返しつつ知らせ、後で再試行する
    #[cfg(windows)]
    #[test]
    fn work_dir_removal_failure_is_reported_and_retried() {
        use std::os::windows::fs::OpenOptionsExt;
        let held: Arc<Mutex<Option<std::fs::File>>> = Arc::new(Mutex::new(None));
        let h2 = held.clone();
        let runner: Arc<Runner> = Arc::new(move |_c, f, _t| {
            let b = std::fs::read(f).map_err(|e| e.to_string())?;
            std::fs::write(f, decrypt(&b).unwrap()).map_err(|e| e.to_string())?;
            // 作業フォルダの中のファイルを、共有なしで開いたままにする (消せなくなる)
            let lock = f.parent().unwrap().join("held.lock");
            let file = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .share_mode(0)
                .open(lock)
                .map_err(|e| e.to_string())?;
            *h2.lock().unwrap() = Some(file);
            Ok(())
        });
        let (env, root) = env_with(runner, Duration::from_secs(10));
        let src = src_file("held", &encrypt(b"kept open\n"));
        let b = std::fs::read(&src).unwrap();
        let d = decrypt_bytes(&b, src.file_name().unwrap(), &env).unwrap();
        assert_eq!(d.bytes, b"kept open\n");
        let notice = d.notice.expect("削除できなかったことを知らせる");
        assert!(notice.contains("復号した一時ファイルを削除できませんでした"), "{notice}");
        let dir = std::fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
        assert!(notice.contains(&dir.display().to_string()), "{notice}");
        assert!(PENDING_REMOVALS.lock().unwrap().contains(&dir), "再試行の一覧に入っている");
        // 開いたままのファイルを手放せば、次の再試行で消える
        held.lock().unwrap().take();
        retry_pending_removals();
        assert!(!dir.exists());
        assert!(!PENDING_REMOVALS.lock().unwrap().contains(&dir));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 復号の途中で失敗し、さらに削除もできないとき: 失敗でも、削除できなかった知らせは返る。
    /// 削除は、一覧が空になるまでバックグラウンドで再試行され、手放せば自然に消える
    #[cfg(windows)]
    #[test]
    fn removal_failure_notice_survives_decrypt_failure_and_background_retry() {
        use std::os::windows::fs::OpenOptionsExt;
        let held: Arc<Mutex<Option<std::fs::File>>> = Arc::new(Mutex::new(None));
        let h2 = held.clone();
        let runner: Arc<Runner> = Arc::new(move |_c, f, _t| {
            let lock = f.parent().unwrap().join("held.lock");
            let file = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .share_mode(0)
                .open(lock)
                .map_err(|e| e.to_string())?;
            *h2.lock().unwrap() = Some(file);
            Err("終了コード 9".into())
        });
        let (env, root) = env_with(runner, Duration::from_secs(5));
        let src = src_file("failheld", &encrypt(b"x"));
        let b = std::fs::read(&src).unwrap();
        // 復号の失敗 + 削除の失敗: 両方が伝わる
        let r = is_reencryption_of(&b, src.file_name().unwrap(), 0, &env);
        assert!(!r.matched);
        let notice = r.notice.expect("復号に失敗しても、削除できなかったことを知らせる");
        assert!(notice.contains("復号した一時ファイルを削除できませんでした"), "{notice}");
        let dir = std::fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
        assert!(PENDING_REMOVALS.lock().unwrap().contains(&dir));
        // 手放すと、再試行を呼ばなくても、バックグラウンドで消える
        held.lock().unwrap().take();
        let t = Instant::now();
        while dir.exists() && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!dir.exists(), "バックグラウンドの再試行で消える");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 復号に成功して一致し、削除だけ失敗したときも、知らせが返る
    #[cfg(windows)]
    #[test]
    fn reencryption_check_reports_removal_failure() {
        use std::os::windows::fs::OpenOptionsExt;
        let held: Arc<Mutex<Option<std::fs::File>>> = Arc::new(Mutex::new(None));
        let h2 = held.clone();
        let runner: Arc<Runner> = Arc::new(move |_c, f, _t| {
            let b = std::fs::read(f).map_err(|e| e.to_string())?;
            std::fs::write(f, decrypt(&b).unwrap()).map_err(|e| e.to_string())?;
            let lock = f.parent().unwrap().join("held.lock");
            let file = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .share_mode(0)
                .open(lock)
                .map_err(|e| e.to_string())?;
            *h2.lock().unwrap() = Some(file);
            Ok(())
        });
        let (env, root) = env_with(runner, Duration::from_secs(10));
        let src = src_file("reheld", &encrypt(b"same\n"));
        let b = std::fs::read(&src).unwrap();
        let r = is_reencryption_of(&b, src.file_name().unwrap(), content_digest(b"same\n"), &env);
        assert!(r.matched);
        assert!(r.notice.is_some());
        held.lock().unwrap().take();
        let t = Instant::now();
        while std::fs::read_dir(&root).is_ok_and(|mut d| d.next().is_some()) && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 回収済みと認めるのは、削除できた・元から無いときだけ。アクセス拒否などは未回収のまま
    #[test]
    fn removal_done_only_for_success_or_not_found() {
        use std::io::{Error, ErrorKind};
        assert!(removal_done(&Ok(())));
        assert!(removal_done(&Err(Error::from(ErrorKind::NotFound))));
        assert!(!removal_done(&Err(Error::from(ErrorKind::PermissionDenied))));
        assert!(!removal_done(&Err(Error::other("使用中"))));
        // 実際に存在しないフォルダは NotFound になり、回収済みとみなす
        let gone = std::env::temp_dir().join("rs_editor_dc_never_existed_dir");
        assert!(removal_done(&std::fs::remove_dir_all(&gone)));
    }

    #[test]
    fn decrypt_failure_cleans_up() {
        let runner: Arc<Runner> = Arc::new(|_c, _f, _t| Err("終了コード 3".into()));
        let (env, root) = env_with(runner, Duration::from_secs(5));
        let src = src_file("fail", &encrypt(b"x"));
        let e = decrypt_path(&src, &env).unwrap_err();
        assert!(e.contains("終了コード 3"), "{e}");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn decrypt_never_decrypting_times_out() {
        let runner: Arc<Runner> = Arc::new(|_c, _f, _t| Ok(()));
        let (env, root) = env_with(runner, Duration::from_millis(300));
        let src = src_file("never", &encrypt(b"x"));
        let t0 = Instant::now();
        let e = decrypt_path(&src, &env).unwrap_err();
        assert!(t0.elapsed() < Duration::from_secs(5));
        assert!(e.contains("復号"), "{e}");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn decrypt_without_client_is_error() {
        let (mut env, root) = env_with(sync_runner(), Duration::from_secs(1));
        env.client = None;
        assert!(decrypt_path(&src_file("nc", b"x"), &env).is_err());
        assert!(!reenc(&src_file("nc2", &encrypt(b"x")), 0, &env));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reencryption_detection() {
        let (env, root) = env_with(sync_runner(), Duration::from_secs(5));
        let plain = b"known plain text\n";
        let known = content_digest(plain);
        // 同じ平文を暗号化し直したもの
        assert!(reenc(&src_file("re1", &encrypt(plain)), known, &env));
        // 平文が違う
        assert!(!reenc(&src_file("re2", &encrypt(b"other\n")), known, &env));
        // ディスクが文字のまま (復号するまでもなく、別の変更)
        assert!(!reenc(&src_file("re3", b"other plain\n"), known, &env));
        assert!(!reenc(&src_file("re3b", plain), known, &env));
        // 無い
        assert!(!reenc(&root.join("none"), known, &env));
        // 復号できない (時間切れ)
        let (env2, root2) = env_with(Arc::new(|_c, _f, _t| Ok(())), Duration::from_millis(200));
        assert!(!reenc(&src_file("re4", &encrypt(plain)), known, &env2));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&root2);
    }

    /// 持ち主のプロセスが動いていない作業フォルダは、新しくても消す
    #[test]
    fn stale_cleanup_removes_orphans_by_owner_pid() {
        let root = std::env::temp_dir().join(format!("rs_editor_dc_orphan_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let me = std::process::id();
        for name in [format!("{me}-1-1"), "4000000001-1-1".into(), "4000000002-1-1".into(), "no-pid".into()] {
            std::fs::create_dir_all(root.join(&name)).unwrap();
            std::fs::write(root.join(&name).join("f.txt"), b"x").unwrap();
        }
        // 4000000002 だけ動いている。自分のものは (動いているので) 消さない
        cleanup_in(&root, Duration::from_secs(3600), &|pid| pid == 4_000_000_002);
        assert!(root.join(format!("{me}-1-1")).exists());
        assert!(!root.join("4000000001-1-1").exists());
        assert!(root.join("4000000002-1-1").exists());
        assert!(root.join("no-pid").exists(), "番号が読めないものは、古くなるまで消さない");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn process_alive_distinguishes_running_and_exited() {
        assert!(process_alive(std::process::id()));
        let mut child = std::process::Command::new("cmd").args(["/c", "exit", "0"]).spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        // 子のハンドルを持っている間は、終了コードで「動いていない」と分かる
        assert!(!process_alive(pid));
    }

    #[test]
    fn stale_cleanup_removes_only_old_dirs() {
        let root = std::env::temp_dir().join(format!("rs_editor_dc_stale_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("old")).unwrap();
        std::fs::write(root.join("old").join("f.txt"), b"x").unwrap();
        std::fs::create_dir_all(root.join("new")).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        // 「24 時間」の代わりに短い期限で確かめる: 50 ms より古いもの
        std::fs::create_dir_all(root.join("fresh")).unwrap();
        cleanup_stale_in(&root, Duration::from_millis(40));
        assert!(!root.join("old").exists());
        assert!(!root.join("new").exists());
        assert!(root.join("fresh").exists());
        // 十分長い期限なら何も消さない
        cleanup_stale_in(&root, Duration::from_secs(3600));
        assert!(root.join("fresh").exists());
        // 存在しないフォルダでも落ちない
        cleanup_stale_in(&root.join("nope"), Duration::from_secs(1));
        let _ = std::fs::remove_dir_all(&root);
    }
}
