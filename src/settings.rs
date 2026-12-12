//! 「表示」メニューの設定の保存と復元。
//!
//! `%APPDATA%\RsEditor\settings.ini` に UTF-8 の `key=value` 行で書く。読み込みは寛容で、
//! 不明なキー・空行・`#` の注釈・不正な値は無視する (そのキーは既定値のまま)。
//! 保存の失敗は黙って無視する (画面を出さず、編集を妨げない)。

use crate::markdown::ViewMode;
use std::path::{Path, PathBuf};

pub const FONT_MIN: f32 = 8.0;
pub const FONT_MAX: f32 = 40.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub wrap: bool,
    pub show_line_numbers: bool,
    pub auto_indent: bool,
    pub indent_fullwidth: bool,
    /// 他から開いたファイル (2 回目以降の起動・エクスプローラーなど) を、今のウィンドウのタブで開く
    pub open_in_tab: bool,
    pub font_size: f32,
    pub dark: bool,
    /// Markdown のタブで最後に選んだ表示モード (新しく開いた .md の初期モード)
    pub markdown_view: ViewMode,
    /// JSON のタブで最後に選んだ表示モード (新しく開いた JSON のファイルの初期モード)
    pub json_view: ViewMode,
    /// Markdown のソース (編集画面) を色分けする
    pub markdown_source_color: bool,
    /// プレビューで、行頭に打った Markdown の記法 (`# `・`- ` など) をすぐブロックに変える
    pub markdown_autoformat: bool,
    /// 新しいタブ (新規タブ・最後のタブを閉じた後の空のタブ) を Markdown の文書として開く
    pub new_tab_markdown: bool,
    /// DataClasys のクライアント (`CLSUClient.exe`) のパス。メニューには出さず、settings.ini だけで
    /// 指定する。空なら自動 (インストール先から探す)
    pub dataclasys_client: String,
}

/// 設定ファイルの 1 行に収まる値にする。改行・NUL などの制御文字を取り除き、前後の空白と
/// 全体を囲む二重引用符 (パスを引用符つきで貼り付けたとき) を外す。`=` はそのまま残せる
/// (読み込みは最初の `=` だけで分ける)
pub fn sanitize_path_value(v: &str) -> String {
    let cleaned: String = v.chars().filter(|c| !c.is_control()).collect();
    let t = cleaned.trim();
    let t = t
        .strip_prefix('"')
        .and_then(|x| x.strip_suffix('"'))
        .unwrap_or(t);
    t.trim().to_string()
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            wrap: true,
            show_line_numbers: true,
            auto_indent: true,
            indent_fullwidth: false,
            open_in_tab: true,
            font_size: 15.0,
            dark: true,
            markdown_view: ViewMode::default(),
            json_view: ViewMode::default(),
            markdown_source_color: true,
            markdown_autoformat: true,
            new_tab_markdown: false,
            dataclasys_client: String::new(),
        }
    }
}

impl Settings {
    /// 設定ファイルの既定の場所。`APPDATA` が無ければ `None` (保存しない)
    pub fn default_path() -> Option<PathBuf> {
        let base = std::env::var_os("APPDATA")?;
        if base.is_empty() {
            return None;
        }
        Some(PathBuf::from(base).join("RsEditor").join("settings.ini"))
    }

    /// 文字列から読む。読めない行・値は無視して既定値を使う
    pub fn parse(text: &str) -> Settings {
        let mut s = Settings::default();
        for line in text.lines() {
            let line = line.trim_start_matches('\u{feff}').trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let (k, v) = (k.trim(), v.trim());
            let b = || match v.to_ascii_lowercase().as_str() {
                "true" | "1" => Some(true),
                "false" | "0" => Some(false),
                _ => None,
            };
            match k {
                "wrap" => {
                    if let Some(x) = b() {
                        s.wrap = x;
                    }
                }
                "show_line_numbers" => {
                    if let Some(x) = b() {
                        s.show_line_numbers = x;
                    }
                }
                "auto_indent" => {
                    if let Some(x) = b() {
                        s.auto_indent = x;
                    }
                }
                "indent_fullwidth" => {
                    if let Some(x) = b() {
                        s.indent_fullwidth = x;
                    }
                }
                "open_in_tab" => {
                    if let Some(x) = b() {
                        s.open_in_tab = x;
                    }
                }
                "dark" => {
                    if let Some(x) = b() {
                        s.dark = x;
                    }
                }
                "markdown_view" => {
                    if let Some(x) = ViewMode::from_str(v) {
                        s.markdown_view = x;
                    }
                }
                "json_view" => {
                    if let Some(x) = ViewMode::from_str(v) {
                        s.json_view = x;
                    }
                }
                "markdown_source_color" => {
                    if let Some(x) = b() {
                        s.markdown_source_color = x;
                    }
                }
                "markdown_autoformat" => {
                    if let Some(x) = b() {
                        s.markdown_autoformat = x;
                    }
                }
                "new_tab_markdown" => {
                    if let Some(x) = b() {
                        s.new_tab_markdown = x;
                    }
                }
                // 試験中だった「新しい編集欄を使う」 (v2.0.0-dev で既定になった)。前の設定ファイルにあっても読み捨てる
                "new_editor" => {}
                "dataclasys_client" => {
                    s.dataclasys_client = sanitize_path_value(v);
                }
                "font_size" => {
                    if let Ok(x) = v.parse::<f32>() {
                        if !x.is_nan() {
                            s.font_size = x.clamp(FONT_MIN, FONT_MAX);
                        }
                    }
                }
                _ => {}
            }
        }
        s
    }

    pub fn to_text(&self) -> String {
        format!(
            "wrap={}\nshow_line_numbers={}\nauto_indent={}\nindent_fullwidth={}\nopen_in_tab={}\nfont_size={}\ndark={}\nmarkdown_view={}\njson_view={}\nmarkdown_source_color={}\nmarkdown_autoformat={}\nnew_tab_markdown={}\ndataclasys_client={}\n",
            self.wrap,
            self.show_line_numbers,
            self.auto_indent,
            self.indent_fullwidth,
            self.open_in_tab,
            self.font_size,
            self.dark,
            self.markdown_view.as_str(),
            self.json_view.as_str(),
            self.markdown_source_color,
            self.markdown_autoformat,
            self.new_tab_markdown,
            sanitize_path_value(&self.dataclasys_client)
        )
    }

    /// ファイルから読む。ファイルが無い・読めないときは `None`
    pub fn load_from(path: &Path) -> Option<Settings> {
        let bytes = std::fs::read(path).ok()?;
        Some(Settings::parse(&String::from_utf8_lossy(&bytes)))
    }

    /// `base` (前回の読み込み/保存時点の値) から `self` で変わった項目だけを `target` に反映する
    pub fn apply_changes_onto(&self, base: &Settings, target: &mut Settings) {
        if self.wrap != base.wrap {
            target.wrap = self.wrap;
        }
        if self.show_line_numbers != base.show_line_numbers {
            target.show_line_numbers = self.show_line_numbers;
        }
        if self.auto_indent != base.auto_indent {
            target.auto_indent = self.auto_indent;
        }
        if self.indent_fullwidth != base.indent_fullwidth {
            target.indent_fullwidth = self.indent_fullwidth;
        }
        if self.open_in_tab != base.open_in_tab {
            target.open_in_tab = self.open_in_tab;
        }
        if self.font_size != base.font_size {
            target.font_size = self.font_size;
        }
        if self.dark != base.dark {
            target.dark = self.dark;
        }
        if self.markdown_view != base.markdown_view {
            target.markdown_view = self.markdown_view;
        }
        if self.json_view != base.json_view {
            target.json_view = self.json_view;
        }
        if self.markdown_source_color != base.markdown_source_color {
            target.markdown_source_color = self.markdown_source_color;
        }
        if self.markdown_autoformat != base.markdown_autoformat {
            target.markdown_autoformat = self.markdown_autoformat;
        }
        if self.new_tab_markdown != base.new_tab_markdown {
            target.new_tab_markdown = self.new_tab_markdown;
        }
        if self.dataclasys_client != base.dataclasys_client {
            target.dataclasys_client = self.dataclasys_client.clone();
        }
    }

    /// 一時ファイルへ書いてから置き換える。成功したかを返す。
    /// 他のプロセスの変更は考えず全項目をそのまま書く (複数プロセスでは `save_merged` を使う)
    #[cfg(test)]
    pub fn save_to(&self, path: &Path) -> bool {
        let Some(dir) = path.parent() else {
            return false;
        };
        if std::fs::create_dir_all(dir).is_err() {
            return false;
        }
        write_atomic(path, &self.to_text())
    }

    /// 複数の RsEditor プロセスが同時に保存しても壊れないように保存する。
    /// ロックファイルで他プロセスの保存と直列にし、ロック中に現在のファイルを読み直して、
    /// `base` から変わった項目だけを重ねて書く (他プロセスが変えた項目を巻き戻さない)。
    /// 成功したかを返す。ロックが取れない・書けないときは `false` (呼び出し側が後で再試行する)
    pub fn save_merged(&self, base: &Settings, path: &Path) -> bool {
        let Some(dir) = path.parent() else {
            return false;
        };
        if std::fs::create_dir_all(dir).is_err() {
            return false;
        }
        let Some(_lock) = SaveLock::acquire(path) else {
            return false;
        };
        // 読めなかった (ファイルが無い以外の失敗) ときは、古い `base` から全項目を書いて他の
        // プロセスの変更を巻き戻さないよう、保存をやめる (呼び出し側が後で再試行する)
        let mut merged = match std::fs::read(path) {
            Ok(bytes) => Settings::parse(&String::from_utf8_lossy(&bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => base.clone(),
            Err(_) => return false,
        };
        self.apply_changes_onto(base, &mut merged);
        write_atomic(path, &merged.to_text())
    }
}

/// 保存の直列化に使うロックファイル (`settings.ini.lock`)。Windows では、共有なし
/// (`share_mode(0)`) で開いたハンドルを保存の間ずっと持つことがロックで、閉じる (プロセスが
/// 落ちても OS が閉じる) と `FILE_FLAG_DELETE_ON_CLOSE` で消える。他のプロセスのロックは消さない。
/// 開けない間は、期限 (`WAIT`) まで短い待ちを挟んで再試行する。どの経路でも必ず期限に達する
pub(crate) struct SaveLock {
    _file: std::fs::File,
    #[cfg(not(windows))]
    path: PathBuf,
}

impl SaveLock {
    /// UI のスレッドから呼ばれるので短くする。取れなければ呼び出し側が後で再試行する
    const WAIT: std::time::Duration = std::time::Duration::from_millis(300);

    pub(crate) fn acquire(target: &Path) -> Option<SaveLock> {
        let mut lp = target.as_os_str().to_owned();
        lp.push(".lock");
        let path = PathBuf::from(lp);
        let start = std::time::Instant::now();
        loop {
            if let Some(l) = Self::try_open(&path) {
                return Some(l);
            }
            if start.elapsed() >= Self::WAIT {
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[cfg(windows)]
    fn try_open(path: &Path) -> Option<SaveLock> {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .open(path)
            .ok()
            .map(|f| SaveLock { _file: f })
    }

    #[cfg(not(windows))]
    fn try_open(path: &Path) -> Option<SaveLock> {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .ok()
            .map(|f| SaveLock {
                _file: f,
                path: path.to_path_buf(),
            })
    }
}

#[cfg(not(windows))]
impl Drop for SaveLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// 保存ごとに固有の一時ファイル (プロセス ID と連番つき、`create_new`) へ書いて置き換える。
/// 失敗したときは一時ファイルを消す
fn write_atomic(path: &Path, text: &str) -> bool {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let Some(name) = path.file_name() else {
        return false;
    };
    for _ in 0..16 {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut tmp_name = name.to_owned();
        tmp_name.push(format!(".{}.{}.tmp", std::process::id(), n));
        let tmp = path.with_file_name(tmp_name);
        let mut f = match std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return false,
        };
        let ok = f.write_all(text.as_bytes()).is_ok() && f.flush().is_ok();
        drop(f);
        if !ok || std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return false;
        }
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rs_editor_settings_{}_{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn round_trip() {
        let d = temp_dir("rt");
        let p = d.join("sub").join("settings.ini");
        let s = Settings {
            wrap: false,
            show_line_numbers: false,
            auto_indent: false,
            indent_fullwidth: true,
            open_in_tab: false,
            font_size: 22.5,
            dark: false,
            markdown_view: ViewMode::Preview,
            json_view: ViewMode::Source,
            markdown_source_color: false,
            markdown_autoformat: false,
            new_tab_markdown: true,
            dataclasys_client: r"C:\Program Files\日本語 dir\a=b\CLSUClient.exe".into(),
        };
        assert!(s.save_to(&p));
        assert_eq!(Settings::load_from(&p), Some(s.clone()));
        // 上書きしても一時ファイルが残らない
        let s2 = Settings { wrap: true, ..s };
        assert!(s2.save_to(&p));
        assert_eq!(Settings::load_from(&p), Some(s2));
        // 一時ファイルが残らない (settings.ini だけ)
        assert_eq!(std::fs::read_dir(p.parent().unwrap()).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn merged_save_keeps_other_process_changes() {
        let d = temp_dir("merge");
        let p = d.join("settings.ini");
        let base = Settings::default();
        // 別プロセスが dark と font_size を変えて保存済み
        let other = Settings { dark: false, font_size: 20.0, ..base.clone() };
        assert!(other.save_to(&p));
        // このプロセスは wrap だけ変えた (dark は古い値のまま)
        let mine = Settings { wrap: false, ..base.clone() };
        assert!(mine.save_merged(&base, &p));
        let got = Settings::load_from(&p).unwrap();
        assert!(!got.wrap);
        assert!(!got.dark);
        assert_eq!(got.font_size, 20.0);
        // ロックと一時ファイルは残らない
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn merged_save_fails_while_locked_and_recovers() {
        let d = temp_dir("lock");
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("settings.ini");
        let base = Settings::default();
        let mine = Settings { wrap: false, ..base.clone() };
        // 他のプロセスが保存中 (ロックを持っている) のつもり
        let held = SaveLock::acquire(&p).unwrap();
        let t0 = std::time::Instant::now();
        assert!(!mine.save_merged(&base, &p));
        assert!(t0.elapsed() < std::time::Duration::from_secs(3));
        assert!(!p.exists());
        drop(held);
        assert!(mine.save_merged(&base, &p));
        assert!(!Settings::load_from(&p).unwrap().wrap);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 開けない (読み取り専用の) ロックファイルが残っていても、期限内に失敗を返して固まらない
    #[cfg(windows)]
    #[test]
    fn unopenable_lock_file_fails_within_deadline() {
        let d = temp_dir("rolock");
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("settings.ini");
        let lock = d.join("settings.ini.lock");
        std::fs::write(&lock, "").unwrap();
        let mut perm = std::fs::metadata(&lock).unwrap().permissions();
        perm.set_readonly(true);
        std::fs::set_permissions(&lock, perm.clone()).unwrap();
        let base = Settings::default();
        let mine = Settings { wrap: false, ..base.clone() };
        let t0 = std::time::Instant::now();
        assert!(!mine.save_merged(&base, &p));
        assert!(t0.elapsed() < std::time::Duration::from_secs(3), "期限内に戻る");
        perm.set_readonly(false);
        std::fs::set_permissions(&lock, perm).unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 現在のファイルを読めない (ファイル以外の失敗) ときは、古い値で書かずに失敗する
    #[test]
    fn unreadable_settings_aborts_instead_of_overwriting() {
        let d = temp_dir("unread");
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("settings.ini");
        // 読めない = 同じ名前のフォルダがある (NotFound ではない失敗)
        std::fs::create_dir_all(&p).unwrap();
        let base = Settings::default();
        let mine = Settings { wrap: false, ..base.clone() };
        assert!(!mine.save_merged(&base, &p));
        assert!(p.is_dir());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn concurrent_merged_saves_do_not_lose_keys() {
        let d = temp_dir("conc");
        let p = d.join("settings.ini");
        let base = Settings::default();
        assert!(base.save_to(&p));
        let mut hs = Vec::new();
        for i in 0..6 {
            let (p, base) = (p.clone(), base.clone());
            hs.push(std::thread::spawn(move || {
                let mut mine = base.clone();
                match i % 3 {
                    0 => mine.wrap = false,
                    1 => mine.dark = false,
                    _ => mine.font_size = 30.0,
                }
                assert!(mine.save_merged(&base, &p));
            }));
        }
        for h in hs {
            h.join().unwrap();
        }
        let got = Settings::load_from(&p).unwrap();
        assert!(!got.wrap && !got.dark && got.font_size == 30.0);
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn missing_file_is_none_and_default() {
        let p = temp_dir("missing").join("nope.ini");
        assert_eq!(Settings::load_from(&p), None);
        assert_eq!(Settings::load_from(&p).unwrap_or_default(), Settings::default());
    }

    #[test]
    fn tolerant_parsing() {
        let t = "\u{feff}# 注釈\n\nwrap=false\nunknown=1\nこれは行ではない\nauto_indent=maybe\n  show_line_numbers = 0 \nfont_size=abc\n=\n";
        let s = Settings::parse(t);
        let d = Settings::default();
        assert!(!s.wrap);
        assert!(!s.show_line_numbers);
        assert_eq!(s.auto_indent, d.auto_indent);
        assert_eq!(s.font_size, d.font_size);
        assert_eq!(s.dark, d.dark);
        assert_eq!(Settings::parse("\u{0}\u{1}garbage\n==\n"), d);
    }

    #[test]
    fn open_in_tab_defaults_on_and_parses() {
        assert!(Settings::default().open_in_tab);
        assert!(Settings::parse("wrap=false\n").open_in_tab, "キーが無ければ既定 (オン)");
        assert!(!Settings::parse("open_in_tab=false\n").open_in_tab);
        assert!(Settings::parse("open_in_tab=maybe\n").open_in_tab, "不正な値は既定のまま");
        let off = Settings {
            open_in_tab: false,
            ..Settings::default()
        };
        assert_eq!(Settings::parse(&off.to_text()), off);
        // 変えた項目だけが重なる
        let mut target = Settings::default();
        off.apply_changes_onto(&Settings::default(), &mut target);
        assert!(!target.open_in_tab);
    }

    #[test]
    fn markdown_view_round_trips_and_merges() {
        assert_eq!(Settings::default().markdown_view, ViewMode::Split);
        assert_eq!(Settings::parse("wrap=false
").markdown_view, ViewMode::Split, "キーが無ければ既定 (分割)");
        for m in ViewMode::ALL {
            let s = Settings { markdown_view: m, ..Settings::default() };
            assert_eq!(Settings::parse(&s.to_text()).markdown_view, m);
        }
        assert_eq!(Settings::parse("markdown_view=preview
").markdown_view, ViewMode::Preview);
        assert_eq!(Settings::parse("markdown_view=bogus
").markdown_view, ViewMode::Split, "不正な値は既定");
        // 変えた項目だけが重なる
        let base = Settings::default();
        let mine = Settings { markdown_view: ViewMode::Source, ..base.clone() };
        let mut target = Settings { wrap: false, ..base.clone() };
        mine.apply_changes_onto(&base, &mut target);
        assert_eq!(target.markdown_view, ViewMode::Source);
        assert!(!target.wrap);
        let mut target2 = Settings { markdown_view: ViewMode::Preview, ..base.clone() };
        base.apply_changes_onto(&base, &mut target2);
        assert_eq!(target2.markdown_view, ViewMode::Preview, "変えていなければ他の値を消さない");
    }

    #[test]
    fn json_view_round_trips_and_merges() {
        assert_eq!(Settings::default().json_view, ViewMode::Split, "既定は分割");
        for m in ViewMode::ALL {
            let s = Settings { json_view: m, ..Settings::default() };
            assert_eq!(Settings::parse(&s.to_text()).json_view, m);
        }
        assert_eq!(Settings::parse("json_view=bogus\n").json_view, ViewMode::Split, "不正な値は既定");
        // Markdown のモードとは別に覚える
        let s = Settings::parse("markdown_view=source\njson_view=preview\n");
        assert_eq!((s.markdown_view, s.json_view), (ViewMode::Source, ViewMode::Preview));
        let base = Settings::default();
        let mine = Settings { json_view: ViewMode::Source, ..base.clone() };
        let mut target = Settings { markdown_view: ViewMode::Preview, ..base.clone() };
        mine.apply_changes_onto(&base, &mut target);
        assert_eq!((target.json_view, target.markdown_view), (ViewMode::Source, ViewMode::Preview));
    }

    #[test]
    fn markdown_source_color_round_trips_and_merges() {
        assert!(Settings::default().markdown_source_color, "既定は色分けあり");
        assert!(Settings::parse("wrap=false
").markdown_source_color, "キーが無ければ既定");
        for v in [true, false] {
            let s = Settings { markdown_source_color: v, ..Settings::default() };
            assert_eq!(Settings::parse(&s.to_text()).markdown_source_color, v);
        }
        assert!(!Settings::parse("markdown_source_color=false
").markdown_source_color);
        assert!(Settings::parse("markdown_source_color=bogus
").markdown_source_color, "不正な値は既定");
        let base = Settings::default();
        let mine = Settings { markdown_source_color: false, ..base.clone() };
        let mut target = Settings { wrap: false, ..base.clone() };
        mine.apply_changes_onto(&base, &mut target);
        assert!(!target.markdown_source_color);
        assert!(!target.wrap);
        let mut target2 = Settings { markdown_source_color: false, ..base.clone() };
        base.apply_changes_onto(&base, &mut target2);
        assert!(!target2.markdown_source_color, "変えていなければ他の値を消さない");
    }

    #[test]
    fn dataclasys_client_round_trips_safely() {
        assert_eq!(Settings::default().dataclasys_client, "");
        assert_eq!(Settings::parse("wrap=false\n").dataclasys_client, "");
        // 空白・日本語・'=' を含むパスはそのまま往復する
        let path = r"D:\ツール フォルダ\a=b c\CLSUClient.exe";
        let s = Settings {
            dataclasys_client: path.into(),
            ..Settings::default()
        };
        assert_eq!(Settings::parse(&s.to_text()).dataclasys_client, path);
        // 引用符つきで貼り付けても、前後の空白があっても外す
        assert_eq!(
            Settings::parse(&format!("dataclasys_client = \"{path}\" \n")).dataclasys_client,
            path
        );
        // 改行を含む値で、ほかの行 (キー) を壊さない・増やさない
        let evil = Settings {
            dataclasys_client: "C:/x.exe\nwrap=false\r\ndark=false".into(),
            ..Settings::default()
        };
        let text = evil.to_text();
        assert_eq!(text.lines().count(), 13, "{text:?}");
        let back = Settings::parse(&text);
        assert!(back.wrap && back.dark, "ほかの項目は壊れない");
        assert!(!back.dataclasys_client.contains('\n') && !back.dataclasys_client.contains('\r'));
        assert_eq!(back.dataclasys_client, "C:/x.exewrap=falsedark=false");
        // 変えた項目だけが重なる (変えていなければ、他のプロセスの値を消さない)
        let base = Settings::default();
        let mut target = Settings {
            dataclasys_client: "from-other".into(),
            ..Settings::default()
        };
        Settings { wrap: false, ..base.clone() }.apply_changes_onto(&base, &mut target);
        assert_eq!(target.dataclasys_client, "from-other");
        s.apply_changes_onto(&base, &mut target);
        assert_eq!(target.dataclasys_client, path);
        // 保存 (マージ) でも、ファイルに手で書いた値が消えない
        let d = temp_dir("dcclient");
        let p = d.join("settings.ini");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(&p, format!("dataclasys_client={path}\nwrap=true\n")).unwrap();
        let mine = Settings { wrap: false, ..base.clone() };
        assert!(mine.save_merged(&base, &p));
        let got = Settings::load_from(&p).unwrap();
        assert!(!got.wrap);
        assert_eq!(got.dataclasys_client, path);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn font_size_clamped_and_nan_rejected() {
        assert_eq!(Settings::parse("font_size=1000").font_size, FONT_MAX);
        assert_eq!(Settings::parse("font_size=-5").font_size, FONT_MIN);
        assert_eq!(Settings::parse("font_size=NaN").font_size, Settings::default().font_size);
        assert_eq!(Settings::parse("font_size=inf").font_size, FONT_MAX);
        assert_eq!(Settings::parse("font_size=18").font_size, 18.0);
    }

    #[test]
    fn invalid_utf8_does_not_panic() {
        let d = temp_dir("utf8");
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("settings.ini");
        std::fs::write(&p, [b'w', b'r', b'a', b'p', b'=', b'f', b'a', b'l', b's', b'e', b'\n', 0xff, 0xfe, b'\n']).unwrap();
        assert!(!Settings::load_from(&p).unwrap().wrap);
        let _ = std::fs::remove_dir_all(&d);
    }
}
