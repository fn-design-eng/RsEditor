//! 「表示」メニューの設定の保存と復元。
//!
//! `%APPDATA%\RsEditor\settings.ini` に UTF-8 の `key=value` 行で書く。読み込みは寛容で、
//! 不明なキー・空行・`#` の注釈・不正な値は無視する (そのキーは既定値のまま)。
//! 保存の失敗は黙って無視する (画面を出さず、編集を妨げない)。

use std::path::{Path, PathBuf};

pub const FONT_MIN: f32 = 8.0;
pub const FONT_MAX: f32 = 40.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub wrap: bool,
    pub show_line_numbers: bool,
    pub auto_indent: bool,
    pub indent_fullwidth: bool,
    pub font_size: f32,
    pub dark: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            wrap: true,
            show_line_numbers: true,
            auto_indent: true,
            indent_fullwidth: false,
            font_size: 15.0,
            dark: true,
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
                "dark" => {
                    if let Some(x) = b() {
                        s.dark = x;
                    }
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
            "wrap={}\nshow_line_numbers={}\nauto_indent={}\nindent_fullwidth={}\nfont_size={}\ndark={}\n",
            self.wrap,
            self.show_line_numbers,
            self.auto_indent,
            self.indent_fullwidth,
            self.font_size,
            self.dark
        )
    }

    /// ファイルから読む。ファイルが無い・読めないときは `None`
    pub fn load_from(path: &Path) -> Option<Settings> {
        let bytes = std::fs::read(path).ok()?;
        Some(Settings::parse(&String::from_utf8_lossy(&bytes)))
    }

    /// 一時ファイルへ書いてから置き換える。成功したかを返す (呼び出し側は無視してよい)
    pub fn save_to(&self, path: &Path) -> bool {
        let Some(dir) = path.parent() else {
            return false;
        };
        if std::fs::create_dir_all(dir).is_err() {
            return false;
        }
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        if std::fs::write(&tmp, self.to_text()).is_err() {
            return false;
        }
        if std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return false;
        }
        true
    }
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
            font_size: 22.5,
            dark: false,
        };
        assert!(s.save_to(&p));
        assert_eq!(Settings::load_from(&p), Some(s.clone()));
        // 上書きしても一時ファイルが残らない
        let s2 = Settings { wrap: true, ..s };
        assert!(s2.save_to(&p));
        assert_eq!(Settings::load_from(&p), Some(s2));
        assert!(!p.with_extension("ini.tmp").exists());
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
