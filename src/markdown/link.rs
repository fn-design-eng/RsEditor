//! リンク・画像の行き先の扱い (純関数と、Windows の「開く」の呼び出し)。
//!
//! - `classify`: リンクの行き先を、開き方の種類に分ける (ファイルの有無は調べない。呼び出し側が調べる)
//! - `resolve_image`: 画像の行き先を、読み込めるローカルのパスにする (外部 URL は `None`)
//! - `AnchorSlugger`: 見出しから `#名前` の名前を作る (GitHub と同じ規則)
//! - `shell_open`: Windows の関連付けで開く (`ShellExecuteW`。コマンドの文字列は組み立てない)

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// リンクの行き先の種類
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Link {
    /// `http:`・`https:`・`mailto:` (確認なしで既定のアプリで開く)
    Web(String),
    /// `#見出し` (名前は戻して小文字にした形)
    Anchor(String),
    /// ローカルの Markdown (RsEditor のタブで開く)
    Markdown(PathBuf),
    /// ローカルのその他のファイル・フォルダー (関連付けで開く)
    Local(PathBuf),
    /// 実行する可能性のあるファイル (確認してから開く)
    Executable(PathBuf),
    /// 上記以外のスキーム (確認してから開く)。値は行き先そのまま
    Other(String),
    /// 相対パスだが、基準の場所がない (無題の文書)
    NeedsBase,
    /// 空の行き先
    Empty,
}

/// 実行する可能性のある拡張子 (小文字)
const EXEC_EXTS: &[&str] = &[
    "exe", "com", "bat", "cmd", "ps1", "psm1", "psd1", "vbs", "vbe", "js", "jse", "wsf", "wsh", "ws", "wsc", "msi",
    "msp", "mst", "lnk", "scr", "pif", "hta", "cpl", "reg", "jar", "appref-ms", "url", "inf", "sct", "scf", "msc",
    "gadget", "application", "dll", "sys", "vb", "docm", "xlsm", "pptm",
];

/// 実行する可能性のあるファイルか (拡張子で判断)
pub fn is_executable_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXEC_EXTS.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

/// `scheme:` で始まっていれば、そのスキーム。1 文字 (`C:` のドライブ) はスキームとみなさない
fn scheme_of(s: &str) -> Option<&str> {
    let i = s.find(':')?;
    let sch = &s[..i];
    let mut cs = sch.chars();
    let first = cs.next()?;
    if sch.len() < 2 || !first.is_ascii_alphabetic() {
        return None;
    }
    cs.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')).then_some(sch)
}

/// `%XX` を元に戻す (UTF-8 として読めない並びは、読める範囲で置き換える)
pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let h = |c: u8| (c as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (b.get(i + 1).and_then(|&c| h(c)), b.get(i + 2).and_then(|&c| h(c))) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `#…`・`?…` を取り除く
fn strip_fragment_query(s: &str) -> &str {
    let end = s.find(['#', '?']).unwrap_or(s.len());
    &s[..end]
}

/// `file:` の URL をローカルのパスにする (`file:///C:/x/a.md`・`file://host/share/a`・`file:/C:/x`)
fn file_url_to_path(url: &str) -> Option<PathBuf> {
    let rest = &url[url.find(':')? + 1..];
    let rest = strip_fragment_query(rest);
    let (host, path) = if let Some(r) = rest.strip_prefix("//") {
        match r.find('/') {
            Some(i) => (&r[..i], &r[i..]),
            None => (r, ""),
        }
    } else {
        ("", rest)
    };
    let path = percent_decode(path);
    let host = percent_decode(host);
    // `/C:/x` は先頭の `/` を取る
    let b = path.as_bytes();
    let path = if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        path[1..].to_string()
    } else {
        path
    };
    if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
        // `file://host/share/a` はネットワークの場所
        return Some(PathBuf::from(format!("\\\\{}{}", host, path.replace('/', "\\"))));
    }
    if path.is_empty() {
        return None;
    }
    Some(PathBuf::from(path))
}

/// ローカルの行き先 (スキームなし、または `file:`) をパスにする。相対パスで基準がなければ `Err(())`
fn local_path(dest: &str, base_dir: Option<&Path>) -> Result<PathBuf, ()> {
    if scheme_of(dest).is_some_and(|s| s.eq_ignore_ascii_case("file")) {
        return file_url_to_path(dest).ok_or(());
    }
    let p = PathBuf::from(percent_decode(strip_fragment_query(dest)));
    if p.as_os_str().is_empty() {
        return Err(());
    }
    if p.is_absolute() || p.has_root() {
        return Ok(p);
    }
    match base_dir {
        Some(b) => Ok(b.join(p)),
        None => Err(()),
    }
}

/// リンクの行き先を分類する。`base_dir` は Markdown ファイルのあるフォルダー (無題なら `None`)
pub fn classify(dest: &str, base_dir: Option<&Path>) -> Link {
    let dest = dest.trim();
    if dest.is_empty() {
        return Link::Empty;
    }
    if let Some(name) = dest.strip_prefix('#') {
        let name = percent_decode(name).to_lowercase();
        return if name.is_empty() { Link::Empty } else { Link::Anchor(name) };
    }
    match scheme_of(dest) {
        Some(s) if ["http", "https", "mailto"].iter().any(|w| s.eq_ignore_ascii_case(w)) => {
            return Link::Web(dest.to_string())
        }
        Some(s) if !s.eq_ignore_ascii_case("file") => return Link::Other(dest.to_string()),
        _ => {}
    }
    match local_path(dest, base_dir) {
        Err(()) => {
            if scheme_of(dest).is_some() {
                Link::Empty
            } else {
                Link::NeedsBase
            }
        }
        Ok(p) => {
            if super::is_markdown(Some(&p)) {
                Link::Markdown(p)
            } else if is_executable_ext(&p) {
                Link::Executable(p)
            } else {
                Link::Local(p)
            }
        }
    }
}

/// 画像の行き先を、読み込むローカルのパスにする。外部 URL・基準のない相対パスは `None`
pub fn resolve_image(url: &str, base_dir: Option<&Path>) -> Option<PathBuf> {
    let url = url.trim();
    if url.is_empty() || url.starts_with('#') {
        return None;
    }
    match scheme_of(url) {
        Some(s) if !s.eq_ignore_ascii_case("file") => None,
        _ => local_path(url, base_dir).ok(),
    }
}

/// egui の画像の読み込みに渡す URI (`file:///C:/x/a.png`)
pub fn image_uri(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    format!("file:///{}", s.trim_start_matches('/'))
}

/// 見出しの文字から、`#名前` の名前を作る。小文字にし、空白は `-`、`-`・`_` と
/// 文字・数字 (日本語など含む) 以外は取る
pub fn slugify(text: &str) -> String {
    text.trim()
        .chars()
        .flat_map(|c| c.to_lowercase())
        .filter_map(|c| {
            if c.is_whitespace() {
                Some('-')
            } else if c.is_alphanumeric() || c == '-' || c == '_' {
                Some(c)
            } else {
                None
            }
        })
        .collect()
}

/// 文書の見出しを上から順に渡して、重複に `-1`・`-2`… を付けた名前を作る
#[derive(Default)]
pub struct AnchorSlugger {
    seen: HashMap<String, usize>,
}

impl AnchorSlugger {
    pub fn next(&mut self, heading_text: &str) -> String {
        let base = slugify(heading_text);
        let n = self.seen.entry(base.clone()).or_insert(0);
        let out = if *n == 0 { base } else { format!("{}-{}", base, n) };
        *n += 1;
        out
    }
}

/// Windows の関連付けで開く (`ShellExecuteW(NULL, "open", target, NULL, NULL, SW_SHOWNORMAL)`)。
/// 行き先はそのまま渡し、コマンドの文字列は組み立てない
#[cfg(windows)]
pub fn shell_open(target: &OsStr) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let file: Vec<u16> = target.encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: verb・file は NUL 終端の UTF-16 で、呼び出しの間は有効。他の引数は NULL
    let r = unsafe {
        ShellExecuteW(0, verb.as_ptr(), file.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL)
    };
    // 32 より大きければ成功
    if r > 32 {
        Ok(())
    } else {
        Err(format!("開けませんでした (コード {})", r))
    }
}

#[cfg(not(windows))]
pub fn shell_open(_target: &OsStr) -> Result<(), String> {
    Err("この環境では開けません".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> PathBuf {
        PathBuf::from(r"D:\x\docs")
    }

    #[test]
    fn web_links() {
        for u in ["http://example.com/a?b=1#c", "https://example.com", "mailto:user1@example.com", "HTTPS://EXAMPLE.COM"] {
            assert_eq!(classify(u, Some(&base())), Link::Web(u.to_string()), "{u}");
        }
        // 無題でも Web は開ける
        assert!(matches!(classify("https://example.com", None), Link::Web(_)));
    }

    #[test]
    fn anchor_links() {
        assert_eq!(classify("#Foo-Bar", None), Link::Anchor("foo-bar".into()));
        assert_eq!(classify("#%E8%A1%A8", None), Link::Anchor("表".into()));
        assert_eq!(classify("#", None), Link::Empty);
        assert_eq!(classify("  ", None), Link::Empty);
    }

    #[test]
    fn local_relative_and_absolute() {
        let b = base();
        assert_eq!(classify("a.md", Some(&b)), Link::Markdown(b.join("a.md")));
        assert_eq!(classify("sub/b.MARKDOWN#sec", Some(&b)), Link::Markdown(b.join("sub/b.MARKDOWN")));
        assert_eq!(classify("../c.txt", Some(&b)), Link::Local(b.join("../c.txt")));
        assert_eq!(classify("a%20b.txt?x=1", Some(&b)), Link::Local(b.join("a b.txt")));
        assert_eq!(classify("日本語.txt", Some(&b)), Link::Local(b.join("日本語.txt")));
        assert_eq!(classify(r"E:\y\z.txt", Some(&b)), Link::Local(PathBuf::from(r"E:\y\z.txt")));
        assert_eq!(classify("E:/y/z.md", None), Link::Markdown(PathBuf::from(r"E:\y\z.md")));
        assert_eq!(classify("folder/", Some(&b)), Link::Local(b.join("folder/")));
    }

    #[test]
    fn file_urls() {
        assert_eq!(classify("file:///D:/x/a%20b.md#h", None), Link::Markdown(PathBuf::from(r"D:\x\a b.md")));
        assert_eq!(classify("file:/D:/x/a.txt", None), Link::Local(PathBuf::from(r"D:\x\a.txt")));
        assert_eq!(classify("FILE:///D:/x/run.bat", None), Link::Executable(PathBuf::from(r"D:\x\run.bat")));
        assert_eq!(classify("file://srv/share/a.txt", None), Link::Local(PathBuf::from(r"\\srv\share\a.txt")));
        assert_eq!(classify("file:///D:/x/%E6%97%A5.txt", None), Link::Local(PathBuf::from(r"D:\x\日.txt")));
    }

    #[test]
    fn untitled_relative_needs_base() {
        assert_eq!(classify("a.md", None), Link::NeedsBase);
        assert_eq!(classify("sub/a.txt", None), Link::NeedsBase);
        // 絶対パスなら無題でも開ける
        assert!(matches!(classify(r"D:\x\a.txt", None), Link::Local(_)));
    }

    #[test]
    fn executable_detection() {
        let b = base();
        for f in ["a.exe", "a.BAT", "a.cmd", "a.ps1", "a.vbs", "a.js", "a.lnk", "a.msi", "a.hta", "a.reg", "a.jar", "a.appref-ms", "a.url"] {
            assert!(matches!(classify(f, Some(&b)), Link::Executable(_)), "{f}");
        }
        for f in ["a.txt", "a.pdf", "a.png", "a", "a.exe.txt", "a.json"] {
            assert!(matches!(classify(f, Some(&b)), Link::Local(_)), "{f}");
        }
    }

    #[test]
    fn other_schemes_confirm() {
        for u in ["ftp://example.com/a", "javascript:alert(1)", "ms-settings:network", "vscode://file/x", "tel:123"] {
            assert_eq!(classify(u, Some(&base())), Link::Other(u.to_string()), "{u}");
        }
        // ドライブ文字はスキームではない
        assert!(!matches!(classify(r"C:\a.txt", None), Link::Other(_)));
    }

    #[test]
    fn percent_decoding() {
        assert_eq!(percent_decode("a%20b"), "a b");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz%4"), "%zz%4");
        assert_eq!(percent_decode("%E3%81%82"), "あ");
    }

    #[test]
    fn image_paths() {
        let b = base();
        assert_eq!(resolve_image("img/a.png", Some(&b)), Some(b.join("img/a.png")));
        assert_eq!(resolve_image("a%20b.png", Some(&b)), Some(b.join("a b.png")));
        assert_eq!(resolve_image(r"D:\y\a.png", None), Some(PathBuf::from(r"D:\y\a.png")));
        assert_eq!(resolve_image("file:///D:/y/a.png", None), Some(PathBuf::from(r"D:\y\a.png")));
        assert_eq!(resolve_image("https://example.com/a.png", Some(&b)), None);
        assert_eq!(resolve_image("http://example.com/a.png", None), None);
        assert_eq!(resolve_image("data:image/png;base64,AAAA", Some(&b)), None);
        assert_eq!(resolve_image("a.png", None), None);
        assert_eq!(resolve_image("", Some(&b)), None);
    }

    #[test]
    fn image_uri_form() {
        assert_eq!(image_uri(Path::new(r"D:\x\a b.png")), "file:///D:/x/a b.png");
    }

    #[test]
    fn slug_rules() {
        assert_eq!(slugify("Hello World"), "hello-world");
        assert_eq!(slugify("  Foo, Bar! (baz) "), "foo-bar-baz");
        assert_eq!(slugify("snake_case と kebab-case"), "snake_case-と-kebab-case");
        assert_eq!(slugify("見出し：日本語、です。"), "見出し日本語です");
        assert_eq!(slugify("A.B/C"), "abc");
        assert_eq!(slugify("全角　空白"), "全角-空白");
        assert_eq!(slugify("1. 手順"), "1-手順");
    }

    #[test]
    fn slug_duplicates() {
        let mut s = AnchorSlugger::default();
        assert_eq!(s.next("表"), "表");
        assert_eq!(s.next("表"), "表-1");
        assert_eq!(s.next("表"), "表-2");
        assert_eq!(s.next("Other"), "other");
        assert_eq!(s.next("OTHER"), "other-1");
    }
}
