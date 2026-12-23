//! Markdown のプレビュー (v2.0.0〜)。
//!
//! - `parse`: pulldown-cmark で解析し、原文のバイト範囲つきのブロックの一覧 (`MdDoc`) を作る
//! - `view`: `MdDoc` を egui で描く (dev1 は読み取り専用)
//! - `rich`: プレビューでの Word 風の編集のための、書式つきテキストと Markdown との変換
//!
//! ブロックに原文の範囲を持たせるのは、スクロール位置の同期 (dev2) とプレビューでの編集 (dev3) で、
//! 表示したブロックと原文を対応づけるため。

use std::ops::Range;
use std::path::Path;

pub mod blockops;
pub mod clip;
pub(crate) mod events;
pub mod highlight;
pub mod link;
pub mod parse;
pub(crate) mod paste;
pub mod rich;
pub mod source_hl;
pub mod sync;
pub mod tableops;
pub mod view;

pub use parse::parse;

/// Markdown のタブの表示モード
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewMode {
    Source,
    Split,
    Preview,
}

impl ViewMode {
    /// Ctrl+E の順番: ソース → 分割 → プレビュー → ソース
    pub fn next(self) -> Self {
        match self {
            ViewMode::Source => ViewMode::Split,
            ViewMode::Split => ViewMode::Preview,
            ViewMode::Preview => ViewMode::Source,
        }
    }

    /// settings.ini に書く値
    pub fn as_str(self) -> &'static str {
        match self {
            ViewMode::Source => "source",
            ViewMode::Split => "split",
            ViewMode::Preview => "preview",
        }
    }

    /// settings.ini の値から。不明な値は `None`
    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim() {
            "source" => Some(ViewMode::Source),
            "split" => Some(ViewMode::Split),
            "preview" => Some(ViewMode::Preview),
            _ => None,
        }
    }

    /// 切り替えボタン・メニューの表示名
    pub fn label(self) -> &'static str {
        match self {
            ViewMode::Source => "ソース",
            ViewMode::Split => "分割",
            ViewMode::Preview => "プレビュー",
        }
    }

    pub const ALL: [ViewMode; 3] = [ViewMode::Source, ViewMode::Split, ViewMode::Preview];
}

impl Default for ViewMode {
    /// まだモードを選んだことがないときの既定
    fn default() -> Self {
        ViewMode::Split
    }
}

/// Markdown として扱うファイルか (拡張子 `.md`・`.markdown`、大文字小文字を区別しない)
pub fn is_markdown(path: Option<&Path>) -> bool {
    path.and_then(|p| p.extension())
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("md") || e.eq_ignore_ascii_case("markdown"))
}

/// 解析した文書
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MdDoc {
    pub blocks: Vec<Block>,
}

/// ブロック。`src` は原文 (`Doc::text`) のバイト範囲
#[derive(Clone, Debug, PartialEq)]
pub struct Block {
    pub src: Range<usize>,
    pub kind: BlockKind,
}

#[derive(Clone, Debug, PartialEq)]
pub enum BlockKind {
    /// 見出し (level は 1〜6)
    Heading { level: u8, inlines: Vec<Inline> },
    Paragraph { inlines: Vec<Inline> },
    /// コードブロック。`lang` は情報文字列の最初の語 (無ければ空)。`text` は中身 (末尾の改行を含む)
    Code { lang: String, text: String },
    Quote { blocks: Vec<Block> },
    /// リスト。`start` は番号付きのときの最初の番号
    List { ordered: bool, start: u64, items: Vec<Item> },
    /// 表。`cells` は見出しの行 (0) と本文の行のセルを、プレビューで編集するための段落にしたもの
    /// (`src` はセルの中身の範囲 (前後の空白を除く。空のセルは長さ 0)、中身は `head`・`rows` と同じ)。
    /// 行の中に書いていないセル (GFM では空として扱う) は入らない
    Table { aligns: Vec<Align>, head: Vec<Vec<Inline>>, rows: Vec<Vec<Vec<Inline>>>, cells: Vec<Vec<Block>> },
    Rule,
    /// ブロックの数式 (`$$...$$` だけの段落)。`tex` は `$$` の中の LaTeX
    Math { tex: String },
    /// 埋め込み HTML のブロック (描画せず、原文を薄く出す)
    Html { raw: String },
    /// 脚注の本文 (`[^label]: ...`)。プレビューでは文書の最後にまとめて描く
    Footnote { label: String, blocks: Vec<Block> },
}

/// リストの項目。`task` はタスクリストのとき `Some(チェック済みか)`
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub src: Range<usize>,
    pub task: Option<bool>,
    /// 項目の中身。tight なリストの文字も `Paragraph` に包んで入れる
    pub blocks: Vec<Block>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    None,
    Left,
    Center,
    Right,
}

/// 行内の要素
#[derive(Clone, Debug, PartialEq)]
pub enum Inline {
    Text { text: String, style: Style },
    /// 原文の改行 (段落の中)。描画では、前後が日本語なら詰め、英数字なら空白にする
    SoftBreak,
    /// 強制改行 (行末の 2 つの空白・バックスラッシュ)
    HardBreak,
    /// `title` は `![alt](url "title")` の題 (なければ空)
    Image { url: String, alt: String, title: String, style: Style },
    /// 数式 (`$...$` / `$$...$$`)。`tex` は区切りの中の LaTeX。`display` は `$$` の書き方
    /// (段落が `$$...$$` だけならブロックの数式になり、ここには来ない)
    /// `style` は数式を囲む書式 (リンク・強調など。数式だけのリンク `[$x$](url)` の行き先を保つ)
    Math { tex: String, display: bool, style: Style },
    /// 行内の HTML (描画せず、原文を薄く出す)
    Html(String),
    /// 脚注の参照 (`[^label]`)。`label` は書いたままの名前
    FootnoteRef(String),
}

/// 行内の書式
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Style {
    pub strong: bool,
    pub emph: bool,
    pub strike: bool,
    pub code: bool,
    /// リンクの中なら、その行き先
    pub link: Option<std::sync::Arc<str>>,
    /// リンクの題 (`[a](url "title")`。なければ None)
    pub link_title: Option<std::sync::Arc<str>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn markdown_extensions() {
        let md = |s: &str| is_markdown(Some(&PathBuf::from(s)));
        assert!(md(r"D:\x\a.md"));
        assert!(md(r"D:\x\a.MD"));
        assert!(md(r"D:\x\a.markdown"));
        assert!(md(r"D:\x\a.Markdown"));
        assert!(!md(r"D:\x\a.txt"));
        assert!(!md(r"D:\x\md"));
        assert!(!md(r"D:\x\a.md.txt"));
        assert!(!is_markdown(None));
    }

    #[test]
    fn view_mode_cycle_and_names() {
        assert_eq!(ViewMode::Source.next(), ViewMode::Split);
        assert_eq!(ViewMode::Split.next(), ViewMode::Preview);
        assert_eq!(ViewMode::Preview.next(), ViewMode::Source);
        for m in ViewMode::ALL {
            assert_eq!(ViewMode::from_str(m.as_str()), Some(m));
        }
        assert_eq!(ViewMode::from_str("bogus"), None);
        assert_eq!(ViewMode::default(), ViewMode::Split);
    }
}
