//! コードブロックの色分け (syntect)
//!
//! 設計:
//! - 文法・配色の読み込みは重い (リリースビルドで数十 ms) ので、`Highlighter::global(ctx)` が
//!   初回に別スレッドで読み込みを始め、終わるまで `None` を返す。終わったら `ctx.request_repaint()`
//!   を呼ぶので、呼び出し側は `None` の間は色なしで描けばよい。
//! - `highlight` は (内容のハッシュ, 文法名, ダーク/ライト, フォント, 既定色) ごとに結果をキャッシュし、
//!   同じ入力なら同じ `Arc<LayoutJob>` を返す (上限 256 件、古い順に捨てる)。
//! - 色は文字色だけ使う (背景なし)。斜体・下線は反映し、太字は無視する。
//!   配色の既定の文字色のトークンは呼び出し側の `fallback_color` に置き換え、パネルとの対比を保つ。
//! - 見つからない言語・大きすぎる入力 (200 KB 超)・syntect のエラーは `None` (色なしで描く)。

use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use eframe::egui;
use egui::text::{LayoutJob, TextFormat};
use egui::{Color32, FontId, Stroke};
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, Theme, ThemeSet};
use syntect::parsing::{SyntaxReference, SyntaxSet};
use syntect::util::LinesWithEndings;

/// これより大きいコードは色分けしない (固まり防止)。
const MAX_CODE_BYTES: usize = 200 * 1024;
/// キャッシュの上限件数。
const CACHE_CAP: usize = 256;

type CacheKey = (u64, String, bool, u32, u64);

#[derive(Default)]
struct Cache {
    map: HashMap<CacheKey, Arc<LayoutJob>>,
    order: VecDeque<CacheKey>,
}

/// 色分けの本体。プロセスに 1 つ (`global`) 持つ。
pub struct Highlighter {
    syntaxes: SyntaxSet,
    dark: Theme,
    light: Theme,
    cache: Mutex<Cache>,
}

static GLOBAL: OnceLock<Highlighter> = OnceLock::new();
static STARTED: AtomicBool = AtomicBool::new(false);

/// 別名 → 既定の文法の名前。拡張子・名前での検索で見つかるものは表に要らない。
fn alias_syntax_name(word: &str) -> Option<&'static str> {
    Some(match word {
        "ts" | "typescript" | "tsx" | "jsx" | "mjs" | "cjs" | "node" | "javascript" => "JavaScript",
        "json" | "jsonc" | "json5" | "jsonl" => "JSON",
        "sh" | "bash" | "zsh" | "shell" | "shellscript" | "console" | "fish" => {
            "Bourne Again Shell (bash)"
        }
        "yml" | "yaml" => "YAML",
        "py" | "python3" | "python" => "Python",
        "rs" | "rust" => "Rust",
        "c++" | "cpp" | "cxx" | "cc" | "hpp" | "hxx" => "C++",
        "cs" | "csharp" | "c#" => "C#",
        "golang" | "go" => "Go",
        "md" | "markdown" => "Markdown",
        "make" | "makefile" | "mk" => "Makefile",
        "xml" | "svg" | "xsd" | "xslt" | "rss" => "XML",
        "html" | "htm" | "xhtml" => "HTML",
        "objc" | "objective-c" => "Objective-C",
        "rb" | "ruby" => "Ruby",
        "pl" | "perl" => "Perl",
        "bat" | "batch" | "cmd" => "Batch File",
        "tex" | "latex" => "LaTeX",
        "patch" | "diff" => "Diff",
        "hs" | "haskell" => "Haskell",
        "ml" | "ocaml" => "OCaml",
        "sql" => "SQL",
        "java" => "Java",
        "css" => "CSS",
        "php" => "PHP",
        "lua" => "Lua",
        "scala" => "Scala",
        "groovy" | "gradle" => "Groovy",
        "r" => "R",
        "c" => "C",
        "d" => "D",
        "dot" | "graphviz" | "gv" => "Graphviz (DOT)",
        "tcl" => "Tcl",
        "erlang" => "Erlang",
        "clojure" | "clj" => "Clojure",
        "lisp" => "Lisp",
        "pascal" => "Pascal",
        "matlab" => "MATLAB",
        "rst" => "reStructuredText",
        _ => return None,
    })
}

impl Highlighter {
    /// 同期で読み込む (数十 ms かかる)。UI スレッドからは `global` を使うこと。
    pub fn load_sync() -> Self {
        let themes = ThemeSet::load_defaults();
        let pick = |name: &str| {
            themes
                .themes
                .get(name)
                .or_else(|| themes.themes.values().next())
                .cloned()
                .unwrap_or_default()
        };
        Highlighter {
            syntaxes: SyntaxSet::load_defaults_newlines(),
            dark: pick("base16-ocean.dark"),
            light: pick("InspiredGitHub"),
            cache: Mutex::new(Cache::default()),
        }
    }

    /// 読み込み済みなら返す。初回は背景スレッドで読み込みを始めて `None` を返し、
    /// 終わったら `ctx.request_repaint()` を呼ぶ。
    pub fn global(ctx: &egui::Context) -> Option<&'static Highlighter> {
        if let Some(h) = GLOBAL.get() {
            return Some(h);
        }
        if !STARTED.swap(true, Ordering::SeqCst) {
            let ctx = ctx.clone();
            let spawned = std::thread::Builder::new()
                .name("rs-highlight-load".into())
                .spawn(move || {
                    let _ = GLOBAL.set(Highlighter::load_sync());
                    ctx.request_repaint();
                });
            if spawned.is_err() {
                // 起動できなければ次の呼び出しで再試行する
                STARTED.store(false, Ordering::SeqCst);
            }
        }
        None
    }

    /// 情報文字列 (```` ```rust title="x" ```` の `rust title="x"`) から文法を探す。
    /// 最初の語を小文字にして、別名表 → 名前・拡張子の検索の順に試す。
    /// 見つからない・空・プレーンテキストは `None`。
    pub fn find_syntax(&self, lang: &str) -> Option<&SyntaxReference> {
        let word = lang
            .split(|c: char| c.is_whitespace() || c == '{' || c == ',')
            .next()?
            .trim_start_matches('.')
            .to_lowercase();
        if word.is_empty() {
            return None;
        }
        let syn = match alias_syntax_name(&word).and_then(|n| self.syntaxes.find_syntax_by_name(n))
        {
            Some(s) => s,
            None => self.syntaxes.find_syntax_by_token(&word)?,
        };
        if syn.name == "Plain Text" {
            return None;
        }
        Some(syn)
    }

    /// コードを色分けした `LayoutJob` を返す。`None` のときは呼び出し側で色なしで描く。
    /// 結合した文字列は `code` と完全に一致する。
    pub fn highlight(
        &self,
        code: &str,
        lang: &str,
        dark: bool,
        font: FontId,
        fallback_color: Color32,
    ) -> Option<Arc<LayoutJob>> {
        if code.is_empty() || code.len() > MAX_CODE_BYTES {
            return None;
        }
        let syn = self.find_syntax(lang)?;

        let mut h = std::collections::hash_map::DefaultHasher::new();
        code.hash(&mut h);
        font.family.hash(&mut h);
        fallback_color.hash(&mut h);
        let key: CacheKey = (
            h.finish(),
            syn.name.clone(),
            dark,
            font.size.to_bits(),
            // 長さも混ぜてハッシュの衝突をさらに起きにくくする
            code.len() as u64,
        );
        if let Ok(c) = self.cache.lock() {
            if let Some(job) = c.map.get(&key) {
                return Some(job.clone());
            }
        }

        let theme = if dark { &self.dark } else { &self.light };
        let default_fg = theme.settings.foreground;
        let mut hl = HighlightLines::new(syn, theme);
        let mut job = LayoutJob::default();
        for line in LinesWithEndings::from(code) {
            let ranges = hl.highlight_line(line, &self.syntaxes).ok()?;
            for (style, text) in ranges {
                if text.is_empty() {
                    continue;
                }
                let fg = style.foreground;
                let color = if Some(fg) == default_fg {
                    fallback_color
                } else {
                    Color32::from_rgb(fg.r, fg.g, fg.b)
                };
                let underline = if style.font_style.contains(FontStyle::UNDERLINE) {
                    Stroke::new(1.0, color)
                } else {
                    Stroke::NONE
                };
                job.append(
                    text,
                    0.0,
                    TextFormat {
                        font_id: font.clone(),
                        color,
                        italics: style.font_style.contains(FontStyle::ITALIC),
                        underline,
                        ..Default::default()
                    },
                );
            }
        }
        let job = Arc::new(job);
        if let Ok(mut c) = self.cache.lock() {
            if c.map.insert(key.clone(), job.clone()).is_none() {
                c.order.push_back(key);
                while c.order.len() > CACHE_CAP {
                    if let Some(old) = c.order.pop_front() {
                        c.map.remove(&old);
                    }
                }
            }
        }
        Some(job)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hl() -> &'static Highlighter {
        static H: OnceLock<Highlighter> = OnceLock::new();
        H.get_or_init(Highlighter::load_sync)
    }

    fn font() -> FontId {
        FontId::monospace(14.0)
    }

    fn name(lang: &str) -> Option<String> {
        hl().find_syntax(lang).map(|s| s.name.clone())
    }

    #[test]
    fn 言語名と別名から文法を探す() {
        assert_eq!(name("rust").as_deref(), Some("Rust"));
        assert_eq!(name("rs").as_deref(), Some("Rust"));
        assert_eq!(name("RS").as_deref(), Some("Rust"));
        assert_eq!(name("py").as_deref(), Some("Python"));
        assert_eq!(name("python3").as_deref(), Some("Python"));
        assert_eq!(name("js").as_deref(), Some("JavaScript"));
        assert_eq!(name("ts").as_deref(), Some("JavaScript"));
        assert_eq!(name("tsx").as_deref(), Some("JavaScript"));
        assert_eq!(name("json").as_deref(), Some("JSON"));
        assert_eq!(name("jsonc").as_deref(), Some("JSON"));
        assert_eq!(name("yaml").as_deref(), Some("YAML"));
        assert_eq!(name("yml").as_deref(), Some("YAML"));
        assert_eq!(name("sh").as_deref(), Some("Bourne Again Shell (bash)"));
        assert_eq!(name("bash").as_deref(), Some("Bourne Again Shell (bash)"));
        assert_eq!(name("c++").as_deref(), Some("C++"));
        assert_eq!(name("csharp").as_deref(), Some("C#"));
        assert_eq!(name("golang").as_deref(), Some("Go"));
        assert_eq!(name("md").as_deref(), Some("Markdown"));
        assert_eq!(name("makefile").as_deref(), Some("Makefile"));
        assert_eq!(name("svg").as_deref(), Some("XML"));
        assert_eq!(name("rust title=\"a.rs\"").as_deref(), Some("Rust"));
        assert_eq!(name("rust,ignore").as_deref(), Some("Rust"));
    }

    #[test]
    fn 未知_空_プレーンは対象外() {
        assert!(name("nosuchlang").is_none());
        assert!(name("").is_none());
        assert!(name("   ").is_none());
        assert!(name("text").is_none());
        assert!(name("txt").is_none());
        assert!(hl()
            .highlight("x", "nosuchlang", true, font(), Color32::WHITE)
            .is_none());
        assert!(hl().highlight("x", "", true, font(), Color32::WHITE).is_none());
        assert!(hl().highlight("", "rust", true, font(), Color32::WHITE).is_none());
    }

    #[test]
    fn 結合した文字列が原文と一致する() {
        for code in [
            "fn main() {\r\n    println!(\"こんにちは\");\r\n}\r\n",
            "let s = \"日本語\"; // コメント",
            "\n\n  \n",
            "fn a() {}\n末尾に改行なし",
        ] {
            let job = hl()
                .highlight(code, "rust", true, font(), Color32::WHITE)
                .unwrap();
            assert_eq!(job.text, code);
        }
    }

    #[test]
    fn キーワードと文字列で色が違う() {
        let code = "fn main() { let s = \"abc\"; }\n";
        let job = hl()
            .highlight(code, "rust", true, font(), Color32::WHITE)
            .unwrap();
        let color_of = |needle: &str| {
            let at = code.find(needle).unwrap();
            job.sections
                .iter()
                .find(|s| s.byte_range.start <= at && at < s.byte_range.end)
                .unwrap()
                .format
                .color
        };
        assert_ne!(color_of("fn"), color_of("\"abc\""));
        assert!(job.sections.len() > 3);
    }

    #[test]
    fn キャッシュは同じ_arc_を返す() {
        let code = "let cache_test = 1;\n";
        let a = hl().highlight(code, "rs", true, font(), Color32::WHITE).unwrap();
        let b = hl().highlight(code, "rust", true, font(), Color32::WHITE).unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        let c = hl()
            .highlight(code, "rs", true, FontId::monospace(20.0), Color32::WHITE)
            .unwrap();
        assert!(!Arc::ptr_eq(&a, &c));
    }

    #[test]
    fn ダークとライトで色が違う() {
        let code = "fn main() { let s = \"abc\"; }\n";
        let d = hl().highlight(code, "rust", true, font(), Color32::WHITE).unwrap();
        let l = hl().highlight(code, "rust", false, font(), Color32::WHITE).unwrap();
        let colors = |j: &LayoutJob| j.sections.iter().map(|s| s.format.color).collect::<Vec<_>>();
        assert_ne!(colors(&d), colors(&l));
    }

    #[test]
    fn 大きすぎる入力は対象外() {
        let big = "a\n".repeat(MAX_CODE_BYTES / 2 + 1);
        assert!(hl().highlight(&big, "rust", true, font(), Color32::WHITE).is_none());
    }

    #[test]
    fn キャッシュは上限を超えない() {
        let h = Highlighter::load_sync();
        for i in 0..(CACHE_CAP + 20) {
            let _ = h.highlight(&format!("let x = {i};\n"), "rust", true, font(), Color32::WHITE);
        }
        let c = h.cache.lock().unwrap();
        assert_eq!(c.map.len(), CACHE_CAP);
        assert_eq!(c.order.len(), CACHE_CAP);
    }

    #[test]
    fn 読み込み時間を測る() {
        let t = std::time::Instant::now();
        let _ = Highlighter::load_sync();
        eprintln!("load_sync: {:?}", t.elapsed());
    }
}
