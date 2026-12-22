//! 自動更新 (インストーラ版だけ)。
//!
//! GitHub の Releases から、新しい版の情報とインストーラをダウンロードするだけで、何も送らない
//! (Cookie・認証は使わない。User-Agent は `RsEditor` だけ)。
//!
//! 流れ:
//! 1. `RsEditor-update.txt` (版・大きさ・SHA-256) と、その署名 (`.minisig`) を取り、組み込みの公開鍵で確かめる。
//! 2. 今より新しければ知らせる。利用者が「更新する」を押すまで、インストーラは取らない。
//! 3. インストーラを取り、署名された大きさ・SHA-256 と一致するか確かめる。確かめてから起動するまで、
//!    ファイルを開いたままにして、ほかのプログラムが差し替えられないようにする。
//! 4. 「すべて終了」の確認 (未保存の文書の保存) が全部済んだ所で、インストーラを起動してから閉じる。
//!    起動できなかった (許可されなかった) ときは閉じない。インストーラは RsEditor の終了を待つ。
//!
//! - ポータブル版 (インストーラの登録と場所が違う exe) では、何もしない・通信しない・画面にも出さない。
//! - 設定は `settings.ini` ではなく `update.ini` に置く。前の版の RsEditor は、`settings.ini` を保存する
//!   ときに知らない項目を消すので、切った自動確認が黙って入に戻ってしまうため。

use eframe::egui;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};

/// 更新用の公開鍵 (minisign)。秘密鍵はリポジトリに置かない
const PUBLIC_KEY: &str = include_str!("../assets/update_key.pub");
const REPO: &str = "https://github.com/fn-design-eng/RsEditor";
const INFO_NAME: &str = "RsEditor-update.txt";
const MAGIC: &str = "RsEditorUpdate 1";
/// 情報・署名の大きさの上限
const MAX_INFO: u64 = 64 * 1024;
/// インストーラの大きさの上限
const MAX_SETUP: u64 = 200 * 1024 * 1024;
/// 自動の確認の間隔 (秒)
const CHECK_EVERY: u64 = 24 * 60 * 60;

/// 版。`a.b.c` か `a.b.c-devN` (開発版は、同じ番号の正式版より古い)
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(u32, u32, u32, u32);

impl Version {
    pub fn parse(s: &str) -> Option<Version> {
        let num = |x: &str| -> Option<u32> {
            (!x.is_empty() && x.len() <= 6 && x.bytes().all(|b| b.is_ascii_digit())).then(|| x.parse().ok())?
        };
        let (main, dev) = match s.split_once("-dev") {
            Some((m, d)) => (m, num(d)?),
            None => (s, u32::MAX),
        };
        let mut it = main.split('.');
        let v = Version(num(it.next()?)?, num(it.next()?)?, num(it.next()?)?, dev);
        it.next().is_none().then_some(v)
    }
}

/// 署名を確かめた、新しい版の情報
#[derive(Clone, Debug, PartialEq)]
pub struct Info {
    /// 版 (`Version::parse` を通った文字列だけ)
    pub version: String,
    pub size: u64,
    pub sha256: [u8; 32],
}

/// 署名を確かめてから、中身を読む (署名の合わないものは、中身を見ない)
fn parse_info(key: &str, text: &[u8], sig: &[u8]) -> Result<Info, String> {
    const BAD: &str = "更新の情報の署名を確認できませんでした。更新は行いません。";
    let key = minisign_verify::PublicKey::decode(key).map_err(|_| BAD)?;
    let sig = std::str::from_utf8(sig).map_err(|_| BAD)?;
    let sig = minisign_verify::Signature::decode(sig).map_err(|_| BAD)?;
    key.verify(text, &sig, false).map_err(|_| BAD)?;
    read_info(text).ok_or_else(|| "更新の情報を読み取れませんでした。".to_string())
}

fn read_info(text: &[u8]) -> Option<Info> {
    let mut lines = std::str::from_utf8(text).ok()?.lines();
    if lines.next()? != MAGIC {
        return None;
    }
    let (mut version, mut size, mut sha) = (None, None, None);
    for l in lines {
        match l.split_once('=') {
            Some(("version", v)) => version = Version::parse(v).map(|_| v.to_string()),
            Some(("size", v)) => size = v.parse::<u64>().ok().filter(|n| (1..=MAX_SETUP).contains(n)),
            Some(("sha256", v)) => sha = parse_hex(v),
            _ => {}
        }
    }
    Some(Info { version: version?, size: size?, sha256: sha? })
}

fn parse_hex(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// ダウンロードの場所。既定は GitHub。手元で試すときだけ、`RSE_UPDATE_BASE` でこの PC の中
/// (`http://127.0.0.1:<番号>/`) に変えられる。署名の確認は、変えても省かない
struct Source {
    local: Option<String>,
}

impl Source {
    fn from_env() -> Source {
        Source { local: std::env::var("RSE_UPDATE_BASE").ok().filter(|b| is_local_base(b)) }
    }

    fn info_url(&self) -> String {
        match &self.local {
            Some(b) => format!("{b}{INFO_NAME}"),
            None => format!("{REPO}/releases/latest/download/{INFO_NAME}"),
        }
    }

    fn setup_url(&self, version: &str) -> String {
        let name = setup_name(version);
        match &self.local {
            Some(b) => format!("{b}{name}"),
            None => format!("{REPO}/releases/download/v{version}/{name}"),
        }
    }
}

fn is_local_base(b: &str) -> bool {
    b.strip_prefix("http://127.0.0.1:")
        .and_then(|r| r.strip_suffix('/'))
        .is_some_and(|p| p.parse::<u16>().is_ok())
}

/// ダウンロードしたインストーラを置くフォルダ
fn download_root() -> Option<PathBuf> {
    let b = std::env::var_os("LOCALAPPDATA").filter(|b| !b.is_empty())?;
    Some(PathBuf::from(b).join("RsEditor").join("update"))
}

fn setup_name(version: &str) -> String {
    format!("RsEditor-v{version}-windows-x64-setup.exe")
}

/// 新しい版があるか調べる。無ければ `None`
fn check(src: &Source, key: &str, current: &str) -> Result<Option<Info>, String> {
    let (got, stop) = (AtomicU64::new(0), AtomicBool::new(false));
    let url = src.info_url();
    let text = net::get(&url, MAX_INFO, &got, &stop)?;
    let sig = net::get(&format!("{url}.minisig"), MAX_INFO, &got, &stop)?;
    let info = parse_info(key, &text, &sig)?;
    let newer = Version::parse(&info.version) > Version::parse(current);
    Ok(newer.then_some(info))
}

/// 確かめ終わったインストーラ。`_hold` を開いている間は、ほかのプログラムが書き換え・削除できない
pub struct Setup {
    path: PathBuf,
    _hold: File,
}

fn download(src: &Source, info: &Info, root: &Path, got: &AtomicU64, stop: &AtomicBool) -> Result<Setup, String> {
    clean_old(root);
    let data = net::get(&src.setup_url(&info.version), info.size, got, stop)?;
    let dir = root.join(format!("{}-{}", std::process::id(), unix_now()));
    let path = dir.join(setup_name(&info.version));
    let failed = |e: std::io::Error| format!("ダウンロードしたファイルを保存できませんでした: {e}");
    // ここで失敗したら、同じ名前の先にあるもの (ほかで使っている) には触れない
    fs::create_dir_all(root).and_then(|_| fs::create_dir(&dir)).map_err(failed)?;
    let r = fs::write(&path, &data).map_err(failed).and_then(|_| hold_verified(&path, info));
    if r.is_err() {
        remove_ours(&dir);
    }
    r
}

/// 書き換えられない形で開いてから、開いたファイルの中身を確かめる (確かめた後の差し替えを防ぐ)
fn hold_verified(path: &Path, info: &Info) -> Result<Setup, String> {
    let mut o = fs::OpenOptions::new();
    o.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        o.share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ);
    }
    let mut f = o.open(path).map_err(|e| format!("ダウンロードしたファイルを開けませんでした: {e}"))?;
    let mut data = Vec::new();
    (&mut f)
        .take(info.size + 1)
        .read_to_end(&mut data)
        .map_err(|e| format!("ダウンロードしたファイルを読めませんでした: {e}"))?;
    if data.len() as u64 != info.size || net::sha256(&data) != Some(info.sha256) {
        return Err("ダウンロードしたファイルが正しくありません。更新は行いません。".into());
    }
    Ok(Setup { path: path.to_path_buf(), _hold: f })
}

/// 前の更新で残ったフォルダを消す。今の版以前のインストーラ (もう使わない) はすぐに、ほかは 1 時間より
/// 前のものだけ (ほかの RsEditor がダウンロードしたばかりのものを消さない)。使用中で消せなければ次の機会
fn clean_old(root: &Path) {
    let Ok(rd) = fs::read_dir(root) else {
        return;
    };
    for e in rd.flatten() {
        let ours = e.file_name().to_str().and_then(|n| n.split_once('-')).is_some_and(|(a, b)| {
            [a, b].iter().all(|x| !x.is_empty() && x.bytes().all(|c| c.is_ascii_digit()))
        });
        // リンク (接合点も) はたどらない: `DirEntry::metadata` はリンク自身を見るので、`is_dir` が偽になる
        let Some(m) = e.metadata().ok().filter(|m| m.is_dir()) else {
            continue;
        };
        let old = m.modified().is_ok_and(|t| t.elapsed().is_ok_and(|d| d.as_secs() > 3600));
        if ours && (old || is_done(&e.path())) {
            remove_ours(&e.path());
        }
    }
}

/// 中のインストーラが、今の版以前のものだけか
fn is_done(dir: &Path) -> bool {
    let own = Version::parse(env!("CARGO_PKG_VERSION"));
    let mut names = fs::read_dir(dir).into_iter().flatten().flatten().map(|f| setup_version(&f.file_name())).peekable();
    names.peek().is_some() && names.all(|v| v.is_some() && v <= own)
}

/// `setup_name` の形のファイル名なら、その版
fn setup_version(name: &std::ffi::OsStr) -> Option<Version> {
    Version::parse(name.to_str()?.strip_prefix("RsEditor-v")?.strip_suffix("-windows-x64-setup.exe")?)
}

/// 自分で作ったフォルダ (中はインストーラ 1 つ) を消す。ほかのファイルがあれば、それとフォルダは残す
fn remove_ours(dir: &Path) {
    for f in fs::read_dir(dir).into_iter().flatten().flatten() {
        if setup_version(&f.file_name()).is_some() {
            let _ = fs::remove_file(f.path());
        }
    }
    let _ = fs::remove_dir(dir);
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// `update.ini` の中身
#[derive(Clone, Debug, PartialEq)]
struct Prefs {
    /// 自動で確認する
    auto: bool,
    /// 最後に自動で確認した時刻 (UNIX 時刻の秒)
    last: u64,
}

impl Prefs {
    fn parse(t: &str) -> Prefs {
        let mut p = Prefs { auto: true, last: 0 };
        for l in t.lines() {
            match l.trim().split_once('=') {
                Some(("auto_check", "false")) => p.auto = false,
                Some(("last_check", v)) => p.last = v.parse().unwrap_or(0),
                _ => {}
            }
        }
        p
    }

    fn to_text(&self) -> String {
        format!("auto_check={}\nlast_check={}\n", self.auto, self.last)
    }

    /// 時計が戻っていたら (最後の確認が未来) 確認する
    fn due(&self, now: u64) -> bool {
        self.auto && (self.last > now || now - self.last >= CHECK_EVERY)
    }
}

/// 更新の状態
pub enum State {
    Idle,
    Checking,
    /// 今の版が最新
    Latest,
    /// 新しい版がある (まだ取っていない)
    Found(Info),
    Downloading(Info),
    /// 確かめ終わり、いつでも始められる
    Ready(Info, Setup),
    /// インストーラを起動した (この後、すべてのウィンドウを閉じる)
    Launched,
    Failed(String),
}

pub enum Msg {
    Checked(Result<Option<Info>, String>),
    Downloaded(Info, Result<Setup, String>),
}

type Launcher = Box<dyn Fn(&Path) -> Result<(), String> + Send>;

pub struct Updater {
    /// インストーラ版で、公開鍵が組み込まれているか。`false` なら何もしない
    enabled: bool,
    pub state: State,
    /// 直前の操作の失敗 (状態は続けられるまま残す。許可されなかった・通信が切れたなど)
    pub note: Option<String>,
    /// 手動の確認か (自動の確認の失敗は、黙って次の機会を待つ)
    manual: bool,
    /// 「更新する」を押したウィンドウの番号。ダウンロードが済みしだい、そのウィンドウから終了の確認へ
    /// 進む (そのウィンドウ・更新の画面が無くなったら、ホストが取り消す)
    pub proceed: Option<u64>,
    /// 更新のための「すべて終了」の途中
    exiting: bool,
    prefs: Prefs,
    prefs_path: Option<PathBuf>,
    rx: Option<mpsc::Receiver<Msg>>,
    got: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    launcher: Launcher,
}

impl Updater {
    /// 何もしない (ポータブル版・テスト)
    pub fn disabled() -> Updater {
        Updater {
            enabled: false,
            state: State::Idle,
            note: None,
            manual: false,
            proceed: None,
            exiting: false,
            prefs: Prefs { auto: false, last: 0 },
            prefs_path: None,
            rx: None,
            got: Arc::default(),
            stop: Arc::default(),
            launcher: Box::new(|_| Err("使えません".into())),
        }
    }

    /// 起動時に作る。インストーラ版でなければ `disabled` と同じ
    pub fn new() -> Updater {
        let mut u = Updater::disabled();
        if minisign_verify::PublicKey::decode(PUBLIC_KEY).is_err() || !net::is_installed() {
            return u;
        }
        u.enabled = true;
        u.prefs_path = std::env::var_os("APPDATA")
            .filter(|b| !b.is_empty())
            .map(|b| PathBuf::from(b).join("RsEditor").join("update.ini"));
        let text = u.prefs_path.as_deref().and_then(|p| fs::read_to_string(p).ok());
        u.prefs = Prefs::parse(&text.unwrap_or_default());
        u.launcher = Box::new(net::launch_setup);
        // 更新が終わった後の片付け。起動した直後は、まだインストーラが動いていることがあるので、少し待つ
        if let Some(root) = download_root().filter(|r| r.exists()) {
            let _ = std::thread::Builder::new().name("update-clean".into()).spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(10));
                clean_old(&root);
            });
        }
        u
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn auto(&self) -> bool {
        self.prefs.auto
    }

    pub fn set_auto(&mut self, on: bool) {
        let before = std::mem::replace(&mut self.prefs.auto, on);
        // 保存できなければ切り替えない (切ったつもりで、次の起動で入に戻らないように)
        if !self.save_prefs() {
            self.prefs.auto = before;
        }
    }

    fn save_prefs(&self) -> bool {
        let Some(p) = &self.prefs_path else {
            return false;
        };
        // 別の名前に書き終えてから置き換える (途中で失敗しても、前の設定が残る)
        let tmp = p.with_extension(format!("{}~tmp.ini", std::process::id()));
        let ok = p.parent().is_some_and(|d| fs::create_dir_all(d).is_ok())
            && fs::write(&tmp, self.prefs.to_text()).is_ok()
            && fs::rename(&tmp, p).is_ok();
        if !ok {
            let _ = fs::remove_file(&tmp);
        }
        ok
    }

    /// 状態表示に出す、押せるお知らせ
    pub fn notice(&self) -> Option<String> {
        match &self.state {
            State::Found(i) | State::Ready(i, _) => Some(format!("新しい版 v{} があります", i.version)),
            State::Downloading(_) => Some("更新をダウンロード中…".into()),
            _ => None,
        }
    }

    /// ダウンロードの進み (0〜1)
    pub fn progress(&self) -> f32 {
        match &self.state {
            State::Downloading(i) => (self.got.load(Ordering::Relaxed) as f64 / i.size as f64).min(1.0) as f32,
            _ => 0.0,
        }
    }

    /// ホストの更新ごとに呼ぶ。状態が変わったら true (ウィンドウを描き直す)
    pub fn tick(&mut self, ctx: &egui::Context) -> bool {
        if !self.enabled {
            return false;
        }
        let msg = match self.rx.as_ref().map(|r| r.try_recv()) {
            Some(Ok(m)) => Some(m),
            // スレッドが返事をせずに終わった
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                self.rx = None;
                self.state = State::Failed("更新の処理が途中で終わりました。".into());
                return true;
            }
            _ => None,
        };
        if let Some(m) = msg {
            self.rx = None;
            self.receive(m);
            return true;
        }
        if self.rx.is_none() && matches!(self.state, State::Idle | State::Latest) && self.prefs.due(unix_now()) {
            self.start_check(ctx, false);
        }
        false
    }

    fn receive(&mut self, m: Msg) {
        match m {
            Msg::Checked(Ok(Some(i))) => self.state = State::Found(i),
            Msg::Checked(Ok(None)) => self.state = State::Latest,
            Msg::Checked(Err(e)) => self.state = if self.manual { State::Failed(e) } else { State::Idle },
            Msg::Downloaded(i, Ok(s)) => self.state = State::Ready(i, s),
            Msg::Downloaded(i, Err(e)) => {
                self.state = State::Found(i);
                self.proceed = None;
                self.note = (!self.stop.load(Ordering::Relaxed)).then_some(e);
            }
        }
    }

    /// 確認を始める (すでに見つかっている・途中のときは、何もしない)
    pub fn start_check(&mut self, ctx: &egui::Context, manual: bool) {
        self.manual |= manual;
        if !self.enabled || self.rx.is_some() {
            return;
        }
        if !matches!(self.state, State::Idle | State::Latest | State::Failed(_)) {
            return;
        }
        self.manual = manual;
        self.note = None;
        self.prefs.last = unix_now();
        self.save_prefs();
        self.state = State::Checking;
        self.spawn(ctx, || Msg::Checked(check(&Source::from_env(), PUBLIC_KEY, env!("CARGO_PKG_VERSION"))));
    }

    /// 「更新する」: 取っていなければ取る。済みしだい、終了の確認へ進む
    pub fn start_update(&mut self, ctx: &egui::Context, window: u64) {
        self.note = None;
        self.proceed = Some(window);
        if self.rx.is_some() {
            return;
        }
        let State::Found(i) = &self.state else {
            return;
        };
        let i = i.clone();
        self.got = Arc::default();
        self.stop = Arc::default();
        let (got, stop) = (self.got.clone(), self.stop.clone());
        self.state = State::Downloading(i.clone());
        self.spawn(ctx, move || {
            let r = match download_root() {
                Some(root) => download(&Source::from_env(), &i, &root, &got, &stop),
                None => Err("ダウンロードの保存先が分かりません。".into()),
            };
            Msg::Downloaded(i, r)
        });
    }

    pub fn cancel_download(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.proceed = None;
    }

    /// ダウンロードの取り消しを待っている (通信が戻るまで少しかかる)
    pub fn cancelling(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn spawn(&mut self, ctx: &egui::Context, f: impl FnOnce() -> Msg + Send + 'static) {
        let (tx, rx) = mpsc::channel();
        let c = ctx.clone();
        // 始められなければ送り手が消え、次の `tick` が失敗にする
        let _ = std::thread::Builder::new().name("update".into()).spawn(move || {
            let _ = tx.send(f());
            c.request_repaint_of(egui::ViewportId::ROOT);
        });
        self.rx = Some(rx);
        ctx.request_repaint_of(egui::ViewportId::ROOT);
    }

    /// 更新のための終了の確認を始める。始めてよい (確かめ終わっている) なら true
    pub fn begin_exit(&mut self) -> bool {
        self.proceed = None;
        self.exiting = matches!(self.state, State::Ready(..));
        self.exiting
    }

    /// 「すべて終了」が取り消された
    pub fn exit_cancelled(&mut self) {
        self.exiting = false;
    }

    /// 保存の確認が全部済み、閉じる直前。更新のための終了なら、ここでインストーラを起動する。
    /// 閉じてよければ true、起動できず更新をやめる (閉じない) なら false
    pub fn before_close(&mut self) -> bool {
        if !std::mem::take(&mut self.exiting) {
            return true;
        }
        let State::Ready(_, s) = &self.state else {
            return true;
        };
        match (self.launcher)(&s.path) {
            Ok(()) => {
                // `Setup` を捨てるとファイルが放されるが、インストーラはもう動いている
                self.state = State::Launched;
                true
            }
            Err(e) => {
                self.note = Some(e);
                false
            }
        }
    }
}

#[cfg(windows)]
pub use net::is_installed;

#[cfg(not(windows))]
mod net {
    use super::*;
    pub fn get(_: &str, _: u64, _: &AtomicU64, _: &AtomicBool) -> Result<Vec<u8>, String> {
        Err("この環境では使えません".into())
    }
    pub fn sha256(_: &[u8]) -> Option<[u8; 32]> {
        None
    }
    pub fn is_installed() -> bool {
        false
    }
    pub fn launch_setup(_: &Path) -> Result<(), String> {
        Err("この環境では使えません".into())
    }
}

/// Windows の機能の呼び出し (通信・ハッシュ・登録の確認・インストーラの起動)
#[cfg(windows)]
mod net {
    use super::*;
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::Networking::WinHttp::*;
    use windows_sys::Win32::Security::Cryptography::{BCryptHash, BCRYPT_SHA256_ALG_HANDLE};
    use windows_sys::Win32::System::Registry::{
        RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY,
    };
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
        s.as_ref().encode_wide().chain([0]).collect()
    }

    /// WinHTTP のハンドル (閉じ忘れない)
    struct H(*mut c_void);
    impl Drop for H {
        fn drop(&mut self) {
            // SAFETY: 自分で開いた、NULL でないハンドルを一度だけ閉じる
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }
    fn h(p: *mut c_void) -> Result<H, String> {
        if p.is_null() {
            Err(net_err())
        } else {
            Ok(H(p))
        }
    }
    fn net_err() -> String {
        // SAFETY: 引数なし
        let c = unsafe { GetLastError() };
        format!("更新のサーバーに接続できませんでした (コード {c})。")
    }

    /// `url` を GET で取る。`max` バイトを超えたら失敗。転送先が https から http へ落ちることは、
    /// WinHTTP の既定が許さない。証明書の確認も既定のまま (外さない)
    pub fn get(url: &str, max: u64, got: &AtomicU64, stop: &AtomicBool) -> Result<Vec<u8>, String> {
        const BAD: &str = "更新の場所が正しくありません。";
        let (secure, rest) = match url.strip_prefix("https://") {
            Some(r) => (true, r),
            None => (false, url.strip_prefix("http://127.0.0.1").map(|_| &url[7..]).ok_or(BAD)?),
        };
        let (host, path) = rest.split_once('/').ok_or(BAD)?;
        let (host, port) = match host.split_once(':') {
            Some((h, p)) => (h, p.parse::<u16>().map_err(|_| BAD)?),
            None => (host, if secure { 443 } else { 80 }),
        };
        let (agent, host, verb, path) = (wide("RsEditor"), wide(host), wide("GET"), wide(format!("/{path}")));
        // SAFETY: 文字列は NUL 終端で、呼び出しの間は有効。ハンドルは `H` が、開いた順の逆に閉じる。
        // 出力先の大きさは、それぞれ渡した長さのとおり
        unsafe {
            let s = h(WinHttpOpen(agent.as_ptr(), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, null(), null(), 0))?;
            if WinHttpSetTimeouts(s.0, 15_000, 15_000, 15_000, 30_000) == 0 {
                return Err(net_err());
            }
            let c = h(WinHttpConnect(s.0, host.as_ptr(), port, 0))?;
            let flags = if secure { WINHTTP_FLAG_SECURE } else { 0 };
            let r = h(WinHttpOpenRequest(c.0, verb.as_ptr(), path.as_ptr(), null(), null(), null(), flags))?;
            let off = WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_AUTHENTICATION;
            if WinHttpSetOption(r.0, WINHTTP_OPTION_DISABLE_FEATURE, &off as *const u32 as *const c_void, 4) == 0
                || WinHttpSendRequest(r.0, null(), 0, null(), 0, 0, 0) == 0
                || WinHttpReceiveResponse(r.0, null_mut()) == 0
            {
                return Err(net_err());
            }
            let (mut status, mut len) = (0u32, 4u32);
            if WinHttpQueryHeaders(
                r.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                null(),
                &mut status as *mut u32 as *mut c_void,
                &mut len,
                null_mut(),
            ) == 0
            {
                return Err(net_err());
            }
            if status != 200 {
                return Err(format!("更新の情報を取得できませんでした (HTTP {status})。"));
            }
            let mut out = Vec::new();
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                if stop.load(Ordering::Relaxed) {
                    return Err("中止しました。".into());
                }
                let mut n = 0u32;
                if WinHttpReadData(r.0, buf.as_mut_ptr() as *mut c_void, buf.len() as u32, &mut n) == 0 {
                    return Err(net_err());
                }
                if n == 0 {
                    return Ok(out);
                }
                if out.len() as u64 + n as u64 > max {
                    return Err("ダウンロードしたものが大きすぎます。更新は行いません。".into());
                }
                out.extend_from_slice(&buf[..n as usize]);
                got.store(out.len() as u64, Ordering::Relaxed);
            }
        }
    }

    pub fn sha256(data: &[u8]) -> Option<[u8; 32]> {
        let mut out = [0u8; 32];
        let len = u32::try_from(data.len()).ok()?;
        // SAFETY: 入力・出力とも、渡した長さの有効な領域。鍵は無し
        let r = unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, null(), 0, data.as_ptr(), len, out.as_mut_ptr(), 32) };
        (r == 0).then_some(out)
    }

    /// この exe が、インストーラの登録した場所にあるか
    pub fn is_installed() -> bool {
        let (Some(reg), Ok(exe)) = (install_location(), std::env::current_exe()) else {
            return false;
        };
        same_dir(&reg, exe.parent())
    }

    pub fn same_dir(reg: &Path, exe_dir: Option<&Path>) -> bool {
        match (fs::canonicalize(reg), exe_dir.map(fs::canonicalize)) {
            (Ok(a), Some(Ok(b))) => a == b,
            _ => false,
        }
    }

    fn install_location() -> Option<PathBuf> {
        use std::os::windows::ffi::OsStringExt;
        let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Uninstall\RsEditor");
        let name = wide("InstallLocation");
        let mut buf = vec![0u16; 32768];
        let mut bytes = (buf.len() * 2) as u32;
        // SAFETY: 文字列は NUL 終端。出力先は `bytes` バイトの有効な領域
        let r = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key.as_ptr(),
                name.as_ptr(),
                RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
                null_mut(),
                buf.as_mut_ptr() as *mut c_void,
                &mut bytes,
            )
        };
        if r != 0 {
            return None;
        }
        let n = buf.iter().position(|&c| c == 0)?;
        (n > 0).then(|| std::ffi::OsString::from_wide(&buf[..n]).into())
    }

    /// 管理者の許可を求めてインストーラを起動する。許可の画面が閉じるまで戻らない。
    /// 画面のスレッドで呼ぶと、待つ間に別の描画が割り込むことがあるので、別のスレッドで呼んで待つ
    pub fn launch_setup(path: &Path) -> Result<(), String> {
        let (verb, file, args) = (wide("runas"), wide(path), wide("/UPDATE"));
        let r = std::thread::Builder::new()
            .name("update-launch".into())
            .spawn(move || {
                // SAFETY: 文字列は NUL 終端で、呼び出しの間は有効。他の引数は NULL
                unsafe { ShellExecuteW(0, verb.as_ptr(), file.as_ptr(), args.as_ptr(), null(), SW_SHOWNORMAL) }
            })
            .map_err(|e| format!("インストーラを起動できませんでした: {e}"))?
            .join()
            .unwrap_or(0);
        match r {
            r if r > 32 => Ok(()),
            // 許可の画面で「いいえ」
            5 => Err("変更が許可されなかったため、更新を中止しました。".into()),
            r => Err(format!("インストーラを起動できませんでした (コード {r})。")),
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    // 試験用の鍵 (本番の鍵とは無関係) で署名した情報
    const KEY: &str = "untrusted comment: minisign public key 543AE79EF9FA4759\nRWRZR/r5nuc6VBMp8qJ0ls9c0i/JLvDNSO4hrgBFTRqY567mvvhgtWuJ\n";
    const TEXT: &str = "RsEditorUpdate 1\nversion=9.8.7\nsize=11\nsha256=b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9\n";
    const SIG: &str = "untrusted comment: signature from minisign secret key\nRURZR/r5nuc6VJ5A8tEfW30jtMkB89/uv2qKU0dBmcDM/e/JUwrcF+RrvWY1n/qYsuqrX4GkZZ/HSCFGxQd7rVJ0w6BVjsxHLQQ=\ntrusted comment: test\nU8km38r9O3ccL50+P1z/OlV5ATbvyoaletEts2R/dWmJKnRmCBxiVya59XJNdC16Paswm9zDsDJCz1HunPdoDQ==\n";
    const BODY: &[u8] = b"hello world";

    fn info() -> Info {
        parse_info(KEY, TEXT.as_bytes(), SIG.as_bytes()).unwrap()
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rs_editor_update_{}_{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// 確かめ終わった状態の `Updater` (画面側のテスト用)。`launch` の結果を返す起動役を付ける
    pub fn ready(launch: Result<(), String>) -> Updater {
        let p = tmp(&format!("ready{:?}", std::thread::current().id()).replace(['(', ')'], "")).join("s.exe");
        fs::write(&p, BODY).unwrap();
        let mut u = Updater::disabled();
        u.enabled = true;
        u.state = State::Ready(info(), hold_verified(&p, &info()).unwrap());
        u.launcher = Box::new(move |_| launch.clone());
        u
    }

    /// 手動の確認の途中の `Updater` と、結果を送る口 (画面側のテスト用)
    pub fn checking() -> (Updater, mpsc::Sender<Msg>) {
        let (tx, rx) = mpsc::channel();
        let mut u = Updater::disabled();
        u.enabled = true;
        u.manual = true;
        u.state = State::Checking;
        u.rx = Some(rx);
        (u, tx)
    }

    pub fn fail(tx: &mpsc::Sender<Msg>, e: &str) {
        tx.send(Msg::Checked(Err(e.into()))).unwrap();
    }

    #[test]
    fn versions_are_ordered() {
        let v = |s| Version::parse(s).unwrap_or_else(|| panic!("{s}"));
        assert!(v("2.0.3-dev2") < v("2.0.3-dev10") && v("2.0.3-dev10") < v("2.0.3"));
        assert!(v("2.0.3") < v("2.0.10") && v("2.9.9") < v("10.0.0") && v("1.0.13") < v("2.0.3-dev1"));
        for bad in ["", "2.0", "2.0.3.1", "2.0.x", "2.0.3-beta", "2.0.3-dev", "+2.0.3", "2.0.3/../x", "v2.0.3"] {
            assert_eq!(Version::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn signature_is_required() {
        assert_eq!((info().version.as_str(), info().size), ("9.8.7", 11));
        let changed = TEXT.replace("9.8.7", "9.8.8");
        assert!(parse_info(KEY, changed.as_bytes(), SIG.as_bytes()).is_err(), "中身の書き換え");
        assert!(parse_info(KEY, TEXT.as_bytes(), b"").is_err(), "署名なし");
        let other = "x\nRWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3\n";
        assert!(parse_info(other, TEXT.as_bytes(), SIG.as_bytes()).is_err(), "別の鍵");
    }

    #[test]
    fn info_needs_all_fields() {
        assert!(read_info(TEXT.as_bytes()).is_some());
        for (a, b) in [("RsEditorUpdate 1", "RsEditorUpdate 2"), ("size=11", "size=0"), ("size=11", "size=999999999999"), ("sha256=b9", "sha256=zz"), ("version=9.8.7", "version=../9")] {
            assert!(read_info(TEXT.replace(a, b).as_bytes()).is_none(), "{b}");
        }
    }

    #[test]
    fn only_this_pc_can_replace_the_source() {
        assert!(is_local_base("http://127.0.0.1:8123/"));
        for bad in ["http://127.0.0.1:8123", "http://127.0.0.1:80@example.com/", "http://127.0.0.1.example.com:80/", "https://example.com/", "http://127.0.0.1:/"] {
            assert!(!is_local_base(bad), "{bad}");
        }
        let s = Source { local: None };
        assert!(s.info_url().starts_with("https://github.com/fn-design-eng/RsEditor/releases/latest/"));
        assert!(s.setup_url("2.1.0").ends_with("/download/v2.1.0/RsEditor-v2.1.0-windows-x64-setup.exe"));
    }

    #[test]
    fn prefs_round_trip_and_interval() {
        assert_eq!(Prefs::parse(""), Prefs { auto: true, last: 0 });
        let p = Prefs { auto: false, last: 1000 };
        assert_eq!(Prefs::parse(&p.to_text()), p);
        assert!(!p.due(u64::MAX), "切ってあれば確認しない");
        let p = Prefs { auto: true, last: 1000 };
        assert!(!p.due(1000 + CHECK_EVERY - 1) && p.due(1000 + CHECK_EVERY) && p.due(999));
    }

    /// 自動の失敗は黙り、手動の失敗は出す。取り消したダウンロードは、失敗として出さない
    #[test]
    fn failures_are_shown_only_when_asked() {
        let mut u = Updater::disabled();
        u.receive(Msg::Checked(Err("x".into())));
        assert!(matches!(u.state, State::Idle));
        u.manual = true;
        u.receive(Msg::Checked(Err("x".into())));
        assert!(matches!(&u.state, State::Failed(e) if e == "x"));
        u.proceed = Some(1);
        u.receive(Msg::Downloaded(info(), Err("y".into())));
        assert!(matches!(u.state, State::Found(_)) && u.proceed.is_none() && u.note.as_deref() == Some("y"));
        u.cancel_download();
        u.receive(Msg::Downloaded(info(), Err("y".into())));
        assert_eq!(u.note, None);
    }

    /// 保存できないときは切り替えず、前の設定も壊さない
    #[test]
    fn auto_switch_is_saved_or_kept() {
        let d = tmp("prefs");
        let mut u = Updater::disabled();
        u.prefs = Prefs { auto: true, last: 5 };
        u.prefs_path = Some(d.join("update.ini"));
        u.set_auto(false);
        assert_eq!(Prefs::parse(&fs::read_to_string(d.join("update.ini")).unwrap()), Prefs { auto: false, last: 5 });
        assert_eq!(fs::read_dir(&d).unwrap().count(), 1, "一時ファイルを残さない");
        fs::create_dir(d.join("dir.ini")).unwrap();
        u.prefs_path = Some(d.join("dir.ini"));
        u.set_auto(true);
        assert!(!u.auto(), "保存できなければ切のまま");
        let _ = fs::remove_dir_all(d);
    }

    /// ポータブル版 (無効) は、確認を始めない
    #[test]
    fn disabled_never_starts() {
        let mut u = Updater::disabled();
        u.prefs = Prefs { auto: true, last: 0 };
        let ctx = egui::Context::default();
        assert!(!u.tick(&ctx));
        u.start_check(&ctx, true);
        assert!(u.rx.is_none() && matches!(u.state, State::Idle));
    }

    #[cfg(windows)]
    mod win {
        use super::*;
        use std::io::Write;
        use std::net::TcpListener;

        /// 決めた応答を返す、手元だけのサーバー。名前 → (状態, 本文, 送る Content-Length)
        fn serve(files: Vec<(String, u16, Vec<u8>, usize)>) -> (Source, Arc<std::sync::Mutex<Vec<String>>>) {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://127.0.0.1:{}/", l.local_addr().unwrap().port());
            let log = Arc::new(std::sync::Mutex::new(Vec::new()));
            let log2 = log.clone();
            std::thread::spawn(move || {
                for s in l.incoming() {
                    let mut s = s.unwrap();
                    let mut req = Vec::new();
                    let mut b = [0u8; 1024];
                    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                        match s.read(&mut b) {
                            Ok(n) if n > 0 => req.extend_from_slice(&b[..n]),
                            _ => break,
                        }
                    }
                    let req = String::from_utf8_lossy(&req).into_owned();
                    let hit = files.iter().find(|f| req.starts_with(&format!("GET /{} ", f.0)));
                    let (st, body, len) = hit.map_or((404, Vec::new(), 0), |f| (f.1, f.2.clone(), f.3));
                    log2.lock().unwrap().push(req);
                    let _ = write!(s, "HTTP/1.1 {st} X\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n");
                    let _ = s.write_all(&body);
                }
            });
            (Source { local: Some(base) }, log)
        }

        fn file(name: &str, body: &[u8]) -> (String, u16, Vec<u8>, usize) {
            (name.into(), 200, body.to_vec(), body.len())
        }

        fn site(setup: (String, u16, Vec<u8>, usize)) -> (Source, Arc<std::sync::Mutex<Vec<String>>>) {
            serve(vec![file(INFO_NAME, TEXT.as_bytes()), file(&format!("{INFO_NAME}.minisig"), SIG.as_bytes()), setup])
        }

        fn fetch(src: &Source, root: &Path) -> Result<Setup, String> {
            download(src, &info(), root, &AtomicU64::new(0), &AtomicBool::new(false))
        }

        #[test]
        fn checks_downloads_and_holds() {
            let name = setup_name("9.8.7");
            let (src, log) = site(file(&name, BODY));
            assert_eq!(check(&src, KEY, "2.0.3").unwrap(), Some(info()));
            assert_eq!(check(&src, KEY, "9.8.7").unwrap(), None, "同じ版");
            assert_eq!(check(&src, KEY, "9.9.0").unwrap(), None, "古い版へは戻さない");
            let root = tmp("ok");
            let s = fetch(&src, &root).unwrap();
            assert!(fs::write(&s.path, b"evil").is_err() && fs::remove_file(&s.path).is_err(), "差し替えられない");
            // 途中のフォルダも、開いている間は動かせない (別のフォルダ・接合点へのすり替えができない)
            let up = root.parent().unwrap().join(format!("{}_moved", root.file_name().unwrap().to_str().unwrap()));
            assert!(fs::rename(&root, &up).is_err() && fs::rename(s.path.parent().unwrap(), root.join("x")).is_err());
            assert_eq!(fs::read(&s.path).unwrap(), BODY);
            // 送るもの: User-Agent は名前だけ、Cookie・認証なし
            for r in log.lock().unwrap().iter() {
                let r = r.to_ascii_lowercase();
                assert!(r.contains("user-agent: rseditor\r\n") && !r.contains("cookie") && !r.contains("authorization"), "{r}");
            }
            drop(s);
            let _ = fs::remove_dir_all(root);
        }

        #[test]
        fn bad_downloads_are_thrown_away() {
            let name = setup_name("9.8.7");
            let cases = [
                ("中身が違う", file(&name, b"hello WORLD")),
                ("大きすぎる", file(&name, b"hello world!")),
                ("途中で切れた", (name.clone(), 200, b"hello".to_vec(), 11)),
                ("短い", file(&name, b"hello")),
                ("無い", (name.clone(), 404, Vec::new(), 0)),
            ];
            for (i, (why, f)) in cases.into_iter().enumerate() {
                let (src, _) = site(f);
                let root = tmp(&format!("bad{i}"));
                assert!(fetch(&src, &root).is_err(), "{why}");
                assert_eq!(fs::read_dir(&root).unwrap().count(), 0, "{why}: 残さない");
                let _ = fs::remove_dir_all(root);
            }
        }

        #[test]
        fn cancel_and_no_server() {
            let (src, _) = site(file(&setup_name("9.8.7"), BODY));
            let r = net::get(&src.setup_url("9.8.7"), 100, &AtomicU64::new(0), &AtomicBool::new(true));
            assert!(r.is_err());
            assert!(net::get("http://example.com/x", 1, &AtomicU64::new(0), &AtomicBool::new(false)).is_err(), "暗号化なしは断る");
            let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
            let off = Source { local: Some(format!("http://127.0.0.1:{port}/")) };
            assert!(check(&off, KEY, "2.0.3").is_err());
        }

        /// 片付けは、自分で作ったものだけ
        #[test]
        fn cleanup_removes_only_our_files() {
            let root = tmp("clean");
            let (a, b) = (root.join("12-34"), root.join("56-78"));
            for d in [&a, &b] {
                fs::create_dir_all(d).unwrap();
                fs::write(d.join(setup_name("1.2.3")), b"x").unwrap();
            }
            fs::write(b.join("memo.txt"), b"mine").unwrap();
            remove_ours(&a);
            remove_ours(&b);
            assert!(!a.exists() && b.join("memo.txt").exists() && !b.join(setup_name("1.2.3")).exists());
            // 今の版以前のものはすぐ消し、新しい版のもの・自分の形でないものは残す
            let (new, other) = (root.join("7-8"), root.join("other"));
            for (d, v) in [(&a, env!("CARGO_PKG_VERSION")), (&new, "999.0.0"), (&other, "1.2.3")] {
                fs::create_dir_all(d).unwrap();
                fs::write(d.join(setup_name(v)), b"x").unwrap();
            }
            clean_old(&root);
            assert!(!a.exists() && b.join("memo.txt").exists());
            assert!(new.join(setup_name("999.0.0")).exists() && other.join(setup_name("1.2.3")).exists());
            // 接合点の先には触れない
            let link = root.join("9-10");
            let ok = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(&link).arg(&other).output();
            assert!(ok.unwrap().status.success() && link.join(setup_name("1.2.3")).exists());
            clean_old(&root);
            assert!(other.join(setup_name("1.2.3")).exists());
            fs::remove_dir(&link).unwrap();
            let _ = fs::remove_dir_all(root);
        }

        #[test]
        fn install_place_is_compared() {
            let d = tmp("place");
            let p = d.join("other");
            fs::create_dir_all(&p).unwrap();
            assert!(net::same_dir(&d.join("other").join(".."), Some(&d)));
            assert!(!net::same_dir(&d, Some(&p)) && !net::same_dir(&d.join("none"), Some(&d)));
            let _ = fs::remove_dir_all(d);
        }
    }
}
