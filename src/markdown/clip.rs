//! プレビューで複数の段落をコピーするときの、クリップボードの 2 つの形。
//! 書式なしの文字 (メモ帳など) と、HTML の断片 (Word など)。

use super::tableops::html_escape;
use super::{Align, Block, BlockKind, Inline, Item};

/// Markdown の原文を、書式なしの文字にする (メモ帳などへの貼り付け)
pub fn plain_of(md: &str) -> String {
    let doc = super::parse(md);
    blocks_plain(&doc.blocks).join("\n")
}

/// Markdown の原文を、HTML の断片にする (Word などへの貼り付け)
pub fn html_of(md: &str) -> String {
    let doc = super::parse(md);
    blocks_html(&doc.blocks)
}

// ---------- 書式なし ----------

fn blocks_plain(blocks: &[Block]) -> Vec<String> {
    let mut lines = Vec::new();
    for b in blocks {
        lines.extend(block_plain(b));
    }
    lines
}

fn block_plain(b: &Block) -> Vec<String> {
    match &b.kind {
        BlockKind::Heading { inlines, .. } | BlockKind::Paragraph { inlines } => {
            inlines_plain(inlines).split('\n').map(str::to_string).collect()
        }
        BlockKind::Code { text, .. } => text.trim_end_matches('\n').split('\n').map(str::to_string).collect(),
        BlockKind::Quote { blocks } => blocks_plain(blocks),
        BlockKind::List { ordered, start, items } => {
            let mut lines = Vec::new();
            for (n, item) in items.iter().enumerate() {
                lines.extend(item_plain(item, *ordered, *start + n as u64));
            }
            lines
        }
        BlockKind::Table { head, rows, .. } => {
            let row = |r: &Vec<Vec<Inline>>| r.iter().map(|c| inlines_plain(c)).collect::<Vec<_>>().join("\t");
            let mut lines = vec![row(head)];
            lines.extend(rows.iter().map(row));
            lines
        }
        BlockKind::Rule => Vec::new(),
        BlockKind::Math { tex } => vec![tex.clone()],
        BlockKind::Html { raw } => raw.trim_end_matches('\n').split('\n').map(str::to_string).collect(),
        BlockKind::Footnote { label, blocks } => {
            let mut lines = blocks_plain(blocks);
            match lines.first_mut() {
                Some(f) => *f = format!("[^{label}]: {f}"),
                None => lines.push(format!("[^{label}]:")),
            }
            lines
        }
    }
}

fn item_plain(item: &Item, ordered: bool, number: u64) -> Vec<String> {
    let mut marker = if ordered { format!("{number}. ") } else { "- ".to_string() };
    match item.task {
        Some(true) => marker.push_str("[x] "),
        Some(false) => marker.push_str("[ ] "),
        None => {}
    }
    let mut lines = Vec::new();
    for (i, b) in item.blocks.iter().enumerate() {
        for (j, l) in block_plain(b).into_iter().enumerate() {
            if i == 0 && j == 0 {
                lines.push(format!("{marker}{l}"));
            } else {
                lines.push(format!("  {l}"));
            }
        }
    }
    if lines.is_empty() {
        lines.push(marker.trim_end().to_string());
    }
    lines
}

/// 行内の要素の最初の文字 (SoftBreak の判定用)
fn first_char(i: &Inline) -> Option<char> {
    match i {
        Inline::Text { text, .. } => text.chars().next(),
        Inline::Image { alt, .. } => alt.chars().next(),
        Inline::Math { tex, .. } => tex.chars().next(),
        Inline::Html(raw) => raw.chars().next(),
        _ => None,
    }
}

/// 行内の要素の最後の文字
fn last_char(i: &Inline) -> Option<char> {
    match i {
        Inline::Text { text, .. } => text.chars().last(),
        Inline::Image { alt, .. } => alt.chars().last(),
        Inline::Math { tex, .. } => tex.chars().last(),
        Inline::Html(raw) => raw.chars().last(),
        _ => None,
    }
}

fn inlines_plain(inlines: &[Inline]) -> String {
    let mut s = String::new();
    for (k, i) in inlines.iter().enumerate() {
        match i {
            Inline::Text { text, .. } => s.push_str(text),
            Inline::SoftBreak => {
                let prev = k.checked_sub(1).and_then(|p| last_char(&inlines[p]));
                let next = inlines.get(k + 1).and_then(first_char);
                // 前後がどちらも日本語 (ASCII でない) なら詰める
                let join = matches!((prev, next), (Some(a), Some(b)) if !a.is_ascii() && !b.is_ascii());
                if !join {
                    s.push(' ');
                }
            }
            Inline::HardBreak => s.push('\n'),
            Inline::Image { alt, .. } => s.push_str(alt),
            Inline::Math { tex, .. } => s.push_str(tex),
            Inline::Html(raw) => s.push_str(raw),
            Inline::FootnoteRef(label) => s.push_str(&format!("[^{label}]")),
        }
    }
    s
}

// ---------- HTML ----------

fn blocks_html(blocks: &[Block]) -> String {
    blocks.iter().map(block_html).collect::<Vec<_>>().join("\n")
}

fn block_html(b: &Block) -> String {
    match &b.kind {
        BlockKind::Heading { level, inlines } => {
            let l = (*level).clamp(1, 6);
            format!("<h{l}>{}</h{l}>", inlines_html(inlines))
        }
        BlockKind::Paragraph { inlines } => format!("<p>{}</p>", inlines_html(inlines)),
        BlockKind::Code { text, .. } => {
            format!("<pre><code>{}</code></pre>", html_escape(text.trim_end_matches('\n')))
        }
        BlockKind::Quote { blocks } => format!("<blockquote>\n{}\n</blockquote>", blocks_html(blocks)),
        BlockKind::List { ordered, start, items } => {
            let tag = if *ordered { "ol" } else { "ul" };
            let open = if *ordered && *start != 1 { format!("<ol start=\"{start}\">") } else { format!("<{tag}>") };
            let mut s = open;
            for item in items {
                s.push_str("\n<li>");
                match item.task {
                    Some(true) => s.push_str("<input type=\"checkbox\" disabled checked>"),
                    Some(false) => s.push_str("<input type=\"checkbox\" disabled>"),
                    None => {}
                }
                s.push_str(&item_html(item));
                s.push_str("</li>");
            }
            s.push_str(&format!("\n</{tag}>"));
            s
        }
        BlockKind::Table { aligns, head, rows, .. } => {
            let style = |c: usize| match aligns.get(c) {
                Some(Align::Left) => " style=\"text-align:left\"",
                Some(Align::Center) => " style=\"text-align:center\"",
                Some(Align::Right) => " style=\"text-align:right\"",
                _ => "",
            };
            let mut s = String::from("<table>\n<thead><tr>");
            for (c, cell) in head.iter().enumerate() {
                s.push_str(&format!("<th{}>{}</th>", style(c), inlines_html(cell)));
            }
            s.push_str("</tr></thead>\n<tbody>");
            for r in rows {
                s.push_str("\n<tr>");
                for (c, cell) in r.iter().enumerate() {
                    s.push_str(&format!("<td{}>{}</td>", style(c), inlines_html(cell)));
                }
                s.push_str("</tr>");
            }
            s.push_str("\n</tbody>\n</table>");
            s
        }
        BlockKind::Rule => "<hr>".to_string(),
        BlockKind::Math { tex } => format!("<p><code>{}</code></p>", html_escape(&format!("$${tex}$$"))),
        BlockKind::Html { raw } => format!("<pre>{}</pre>", html_escape(raw.trim_end_matches('\n'))),
        BlockKind::Footnote { label, blocks } => format!("<div>[{}] {}</div>", html_escape(label), blocks_html(blocks)),
    }
}

/// 項目の中身。最初が段落ならタグを付けずに続ける
fn item_html(item: &Item) -> String {
    let mut s = String::new();
    for (i, b) in item.blocks.iter().enumerate() {
        match (&b.kind, i) {
            (BlockKind::Paragraph { inlines }, 0) => s.push_str(&inlines_html(inlines)),
            _ => {
                s.push('\n');
                s.push_str(&block_html(b));
            }
        }
    }
    if item.blocks.len() > 1 {
        s.push('\n');
    }
    s
}

fn inlines_html(inlines: &[Inline]) -> String {
    let mut s = String::new();
    for i in inlines {
        match i {
            Inline::Text { text, style } => {
                let mut t = html_escape(text);
                if style.code {
                    t = format!("<code>{t}</code>");
                }
                if style.strike {
                    t = format!("<s>{t}</s>");
                }
                if style.emph {
                    t = format!("<i>{t}</i>");
                }
                if style.strong {
                    t = format!("<b>{t}</b>");
                }
                if let Some(url) = &style.link {
                    t = format!("<a href=\"{}\">{t}</a>", html_escape(url));
                }
                s.push_str(&t);
            }
            Inline::SoftBreak => s.push('\n'),
            Inline::HardBreak => s.push_str("<br>"),
            Inline::Image { url, alt, .. } => {
                s.push_str(&format!("<img src=\"{}\" alt=\"{}\">", html_escape(url), html_escape(alt)));
            }
            Inline::Math { tex, display, style } => {
                let d = if *display { "$$" } else { "$" };
                let t = html_escape(&format!("{d}{tex}{d}"));
                match &style.link {
                    Some(url) => s.push_str(&format!("<a href=\"{}\">{t}</a>", html_escape(url))),
                    None => s.push_str(&t),
                }
            }
            Inline::Html(raw) => s.push_str(&html_escape(raw)),
            Inline::FootnoteRef(label) => s.push_str(&format!("<sup>[{}]</sup>", html_escape(label))),
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 見出しと段落() {
        let md = "# 題名\n\n本文です。\n\n## 小見出し\n\nもう一つ。\n";
        assert_eq!(plain_of(md), "題名\n本文です。\n小見出し\nもう一つ。");
        let h = html_of(md);
        assert!(h.contains("<h1>題名</h1>"));
        assert!(h.contains("<p>本文です。</p>"));
        assert!(h.contains("<h2>小見出し</h2>"));
    }

    #[test]
    fn 行内の書式() {
        let md = "**太** と *斜* と [リンク](http://x.test/a) と `code` と ~~消~~\n";
        assert_eq!(plain_of(md), "太 と 斜 と リンク と code と 消");
        let h = html_of(md);
        assert!(h.contains("<b>太</b>"));
        assert!(h.contains("<i>斜</i>"));
        assert!(h.contains("<a href=\"http://x.test/a\">リンク</a>"));
        assert!(h.contains("<code>code</code>"));
        assert!(h.contains("<s>消</s>"));
    }

    #[test]
    fn 日本語の改行は詰める() {
        assert_eq!(plain_of("あいう\nえお\n"), "あいうえお");
        assert_eq!(plain_of("abc\ndef\n"), "abc def");
        assert_eq!(plain_of("あいう\ndef\n"), "あいう def");
    }

    #[test]
    fn 強制改行() {
        assert_eq!(plain_of("a  \nb\n"), "a\nb");
        assert!(html_of("a  \nb\n").contains("a<br>b"));
    }

    #[test]
    fn 箇条書きと番号とタスクと入れ子() {
        assert_eq!(plain_of("- あ\n- い\n"), "- あ\n- い");
        assert_eq!(plain_of("3. x\n4. y\n"), "3. x\n4. y");
        assert_eq!(plain_of("- [ ] 未\n- [x] 済\n"), "- [ ] 未\n- [x] 済");
        assert_eq!(plain_of("- a\n  - b\n    - c\n- d\n"), "- a\n  - b\n    - c\n- d");
        let h = html_of("3. x\n4. y\n");
        assert!(h.contains("<ol start=\"3\">"));
        assert!(h.contains("<li>x</li>"));
        let h = html_of("- [ ] 未\n- [x] 済\n");
        assert!(h.contains("<ul>"));
        assert!(h.contains("<li><input type=\"checkbox\" disabled>未</li>"));
        assert!(h.contains("<input type=\"checkbox\" disabled checked>済"));
        let h = html_of("1. a\n");
        assert!(h.contains("<ol>"));
    }

    #[test]
    fn 引用() {
        assert_eq!(plain_of("> 一\n>\n> 二\n"), "一\n二");
        let h = html_of("> 一\n");
        assert!(h.contains("<blockquote>"));
        assert!(h.contains("<p>一</p>"));
    }

    #[test]
    fn コードブロック() {
        let md = "```rust\nlet a = 1 < 2;\nlet b = 3;\n```\n";
        assert_eq!(plain_of(md), "let a = 1 < 2;\nlet b = 3;");
        assert!(html_of(md).contains("<pre><code>let a = 1 &lt; 2;\nlet b = 3;</code></pre>"));
    }

    #[test]
    fn 表と配置() {
        let md = "| a | b | c |\n|:--|:-:|--:|\n| 1 | 2 | 3 |\n";
        assert_eq!(plain_of(md), "a\tb\tc\n1\t2\t3");
        let h = html_of(md);
        assert!(h.contains("<th style=\"text-align:left\">a</th>"));
        assert!(h.contains("<th style=\"text-align:center\">b</th>"));
        assert!(h.contains("<td style=\"text-align:right\">3</td>"));
        assert!(h.contains("<thead>") && h.contains("<tbody>"));
    }

    #[test]
    fn 水平線は飛ばす() {
        assert_eq!(plain_of("あ\n\n---\n\nい\n"), "あ\nい");
        assert!(html_of("あ\n\n---\n\nい\n").contains("<hr>"));
    }

    #[test]
    fn htmlの退避() {
        assert!(html_of("a < b & c\n").contains("a &lt; b &amp; c"));
    }
}
