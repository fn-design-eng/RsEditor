//! pulldown-cmark で解析し、原文のバイト範囲つきのブロックの一覧を作る
//!
//! イベントの列をスタック (`Frame`) で組み立てる。ブロックの範囲は pulldown-cmark の
//! オフセットをそのまま使う。入れ子の深さに関わらず再帰を使わず、文字数に対して線形で動く。

use std::ops::Range;

use pulldown_cmark::{Alignment, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

use super::{Align, Block, BlockKind, Inline, Item, MdDoc, Style};

/// 原文の中の脚注の参照 (`[^label]`) の名前と範囲 (Markdown として読んだときの参照だけ)
pub fn footnote_refs(text: &str) -> Vec<(String, Range<usize>)> {
    Parser::new_ext(text, options())
        .into_offset_iter()
        .filter_map(|(ev, r)| match ev {
            Event::FootnoteReference(l) => Some((l.into_string(), r)),
            _ => None,
        })
        .collect()
}

/// リンクの定義 (`[key]: /url "title"`) の一覧: (名前を小文字にしたもの, 行き先, 題)。名前の順
pub fn ref_defs(text: &str) -> Vec<(String, String, String)> {
    let p = Parser::new_ext(text, options());
    let mut v: Vec<(String, String, String)> = p
        .reference_definitions()
        .iter()
        .map(|(k, d)| (k.to_lowercase(), d.dest.to_string(), d.title.as_deref().unwrap_or("").to_string()))
        .collect();
    v.sort();
    v
}

/// 参照リンク・参照画像 (`[text][key]`・`[text][]`・`[key]`。定義で行き先が決まるもの)
pub struct RefLink {
    /// リンク全体の原文の範囲 (画像なら `!` から)
    pub whole: Range<usize>,
    /// 表示する文字 (`[` と `]` の中) の原文の範囲
    pub inner: Range<usize>,
    pub image: bool,
    pub dest: String,
    pub title: String,
}

/// 原文の中の参照リンク・参照画像 (入れ子のものも。開始位置の順)
pub fn ref_links(text: &str) -> Vec<RefLink> {
    use pulldown_cmark::LinkType;
    let mut out = Vec::new();
    for (ev, r) in Parser::new_ext(text, options()).into_offset_iter() {
        let (link_type, dest_url, title) = match ev {
            Event::Start(Tag::Link { link_type, dest_url, title, .. }) | Event::Start(Tag::Image { link_type, dest_url, title, .. }) => {
                (link_type, dest_url, title)
            }
            _ => continue,
        };
        let mut r = r;
        // pulldown-cmark が `[text][]` の `[]` を範囲に含めないことがあるので、含める
        if link_type == LinkType::Collapsed && !text[..r.end].ends_with("][]") && text[r.end..].starts_with("[]") {
            r.end += 2;
        }
        let image = text[r.start..].starts_with('!');
        let open = r.start + if image { 2 } else { 1 };
        // 表示する文字の終わり (`]`) は、書き方から求める (中のエスケープなども原文のまま残すため)
        let close = match link_type {
            // pulldown-cmark が `[]` を範囲に含めないことがあるので、原文で確かめる
            LinkType::Collapsed if text[..r.end].ends_with("][]") => r.end.checked_sub(3),
            LinkType::Shortcut | LinkType::Collapsed => r.end.checked_sub(1),
            LinkType::Reference => {
                // 最後の `[名前]` の `[` (名前の中にエスケープしていない `[` は書けない)
                let b = text.as_bytes();
                let mut i = r.end.saturating_sub(2);
                let mut found = None;
                while i > open {
                    if b[i] == b'[' && b[i - 1] != b'\\' {
                        found = Some(i);
                        break;
                    }
                    i -= 1;
                }
                found.and_then(|i| i.checked_sub(1))
            }
            _ => continue,
        };
        let Some(close) = close.filter(|&c| c >= open && text.as_bytes().get(c) == Some(&b']')) else { continue };
        if !text.is_char_boundary(open) || !text.is_char_boundary(close) {
            continue;
        }
        out.push(RefLink { whole: r, inner: open..close, image, dest: dest_url.into_string(), title: title.into_string() });
    }
    out.sort_by_key(|l| l.whole.start);
    out
}

fn options() -> Options {
    Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS | Options::ENABLE_MATH | Options::ENABLE_FOOTNOTES
}

pub(crate) struct CodeContext {
    /// パーサーが認識したコードの開始位置と、親の引用の深さ。
    pub start: usize,
    pub quotes: usize,
}

/// ソースの改行、BackSpace、表の貼り付けで同じ範囲をコードとして扱う。
pub(crate) fn code_context(text: &str, line_start: usize) -> Option<CodeContext> {
    let rest = text.get(line_start..)?;
    let end = rest.find('\n').map_or(text.len(), |i| line_start + i + 1);
    let line = &text[line_start..end];
    let before = &text[..end];
    let blank = line.trim_matches([' ', '\t', '>', '\r', '\n']).is_empty();
    let indented = line.contains("    ") || line.contains('\t');
    if !blank && !indented
        && !before.contains("~~~") && !before.contains("```")
    {
        return None;
    }
    // 字下げを省略した途中の空行は、後続行も含めた原文で判定する。
    let input = if blank { text } else { before };
    let context = parsed_code_context(input, line_start, end);
    if context.is_some() || !blank || !indented {
        return context;
    }
    // 末尾の空行はパーサーがコードの範囲から外す。仮の本文を置き、
    // リスト・引用の分を除いてもコードとして成立するかを同じパーサーで確かめる。
    let probe = format!("{}x", before.trim_end_matches(['\r', '\n']));
    parsed_code_context(&probe, line_start, probe.len())
}

pub(crate) enum CodePaste {
    Text,
    Whole { prefix_end: usize, old_start: usize, end: usize },
    Outside,
}

fn code_parent_end(text: &str, mut start: usize, kind: CodeBlockKind<'_>) -> usize {
    if matches!(kind, CodeBlockKind::Indented) {
        for _ in 0..4 {
            match text[..start].as_bytes().last() {
                Some(b' ') => start -= 1,
                Some(b'\t') => { start -= 1; break; }
                _ => break,
            }
        }
    }
    start
}

pub(crate) fn code_prefix_end(text: &str, start: usize) -> usize {
    Parser::new_ext(text, options()).into_offset_iter().find_map(|(event, range)| match event {
        Event::Start(Tag::CodeBlock(kind)) if range.start == start => Some(code_parent_end(text, start, kind)),
        _ => None,
    }).unwrap_or(start)
}

/// 行末の改行は選択しなくてもよい。字下げコードではコード自身の 4 桁を除く。
pub(crate) fn code_paste(text: &str, a: usize, b: usize) -> CodePaste {
    let ls = text[..a].rfind('\n').map_or(0, |p| p + 1);
    if a == b {
        return if code_context(text, ls).is_some() { CodePaste::Text } else { CodePaste::Outside };
    }
    // 半開区間の末尾が次の行頭なら、その行の本文は選択外。
    let limit = if text[..b].ends_with('\n') { b } else { text[b..].find('\n').map_or(text.len(), |n| b + n) };
    for (ev, range) in Parser::new_ext(text, options()).into_offset_iter() {
        if range.start > limit {
            break;
        }
        if let Event::Start(Tag::CodeBlock(kind)) = ev {
            let line = text[..range.start].rfind('\n').map_or(0, |p| p + 1);
            let start = code_parent_end(text, range.start, kind);
            let end = text[..range.end].trim_end_matches(['\r', '\n']).len();
            if start < b && a < end {
                if a > start || b < end {
                    return CodePaste::Text;
                }
                // 引用中の空行には引用記号も残る。選択の余白は判定からだけ除く。
                let blank = |s: &str| s.trim_matches([' ', '\t', '\r', '\n', '>']).is_empty();
                if (ls == line || (ls < line && blank(&text[a..line])))
                    && blank(&text[end..b]) {
                    return CodePaste::Whole { prefix_end: start, old_start: range.start, end };
                }
            }
        }
    }
    // パーサーが除いた末尾の空行も、Enter と同じ補助判定でコード内か調べる。
    if text[ls..limit].trim_matches([' ', '\t', '>', '\r', '\n']).is_empty() {
        if code_context(text, ls).is_some() {
            return CodePaste::Text;
        }
    }
    CodePaste::Outside
}

/// 親と選択外の項目・引用の並びを照合する。再試行でも元の文書の解析結果は共用する。
pub(crate) fn table_replacement_check(old: &str, old_start: usize) -> impl Fn(&str, Range<usize>) -> bool {
    fn structure(text: &str, at: usize, table_end: Option<usize>) -> Option<Vec<(TagEnd, bool)>> {
        let mut tags = Vec::new();
        let mut found = false;
        for (event, r) in Parser::new_ext(text, options()).into_offset_iter() {
            match event {
                Event::Start(Tag::Table(_)) if r.start == at => {
                    // 空行のない後続の段落などが表に取り込まれていないことも確かめる。
                    if table_end.is_some_and(|end| text[..r.end].trim_end_matches(['\r', '\n']).len() != end) {
                        return None;
                    }
                    found = true;
                    tags.push((TagEnd::Table, true));
                }
                // tight な項目には Paragraph の開始がない。書式の開始やエスケープを含む
                // 原文位置で照合し、親の開始・終了は以下で必ず別に数える。
                Event::Start(Tag::CodeBlock(_) | Tag::Paragraph | Tag::Heading { .. } |
                    Tag::Strong | Tag::Emphasis | Tag::Strikethrough | Tag::Link { .. } | Tag::Image { .. })
                | Event::Code(_) | Event::InlineHtml(_) | Event::InlineMath(_) | Event::DisplayMath(_)
                | Event::FootnoteReference(_) | Event::Text(_)
                    if !found && table_end.is_none() && (r.start == at ||
                        (r.start == at + 1 && text.as_bytes().get(at) == Some(&b'\\'))) => {
                    found = true;
                    tags.push((TagEnd::Table, true));
                }
                Event::Start(t @ (Tag::BlockQuote(_) | Tag::List(_) | Tag::Item)) =>
                    tags.push((t.to_end(), true)),
                Event::End(t @ (TagEnd::BlockQuote(_) | TagEnd::List(_) | TagEnd::Item)) =>
                    tags.push((t, false)),
                _ => {}
            }
        }
        found.then_some(tags)
    }
    let before = structure(old, old_start, None);
    move |new, range| before.is_some() && structure(new, range.start, Some(range.end)) == before
}

fn parsed_code_context(input: &str, line_start: usize, end: usize) -> Option<CodeContext> {
    let mut quotes = 0;
    for (event, range) in Parser::new_ext(input, options()).into_offset_iter() {
        if range.start >= end {
            break;
        }
        match event {
            Event::Start(Tag::BlockQuote(_)) => quotes += 1,
            Event::End(TagEnd::BlockQuote(_)) => quotes -= 1,
            Event::Start(Tag::CodeBlock(kind)) => {
                let fenced = matches!(kind, CodeBlockKind::Fenced(_));
                let overlaps = range.end > line_start || (fenced && input.len() == line_start && range.end == line_start);
                if overlaps {
                    return Some(CodeContext { start: range.start, quotes });
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
thread_local! {
    pub(super) static FENCE_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// 引用やリストの字下げを含む行で、囲みの候補がコード本文に含まれていないことを確かめる。
pub(super) fn closes_code(text: &str, src: &Range<usize>, at: usize) -> bool {
    #[cfg(test)]
    FENCE_SCANS.with(|n| n.set(n.get() + 1));
    let mut inside = false;
    for (event, range) in Parser::new_ext(text, options()).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(_))) if &range == src => inside = true,
            Event::Text(_) if inside && range.contains(&at) => return false,
            Event::End(TagEnd::CodeBlock) if inside => return true,
            _ => {}
        }
    }
    false
}

/// Markdown を解析する
pub fn parse(text: &str) -> MdDoc {
    parse_inner(text, None).expect("上限を設けない解析")
}

/// 置換候補は、検証するまで元の段落や表と同じ構造とは限らない。
/// パーサの最初の走査で作る木と、その後に増える行内要素をそれぞれ作る前に見積もる。
pub(crate) fn parse_for_replace(text: &str) -> Option<MdDoc> {
    parse_with_budget(text, crate::search::MAX_REPLACE_RESULT)
}

fn parse_with_budget(text: &str, limit: usize) -> Option<MdDoc> {
    let mut left = limit.checked_sub(text.len().checked_mul(3)?)?;
    // pulldown-cmark は最初のイベントを返す前に本文全体の木を作る。
    // 記号の多い候補（例: 短いコード範囲やセルが交互に数百万個並ぶ）もここで止める。
    for b in text.bytes() {
        if matches!(b, b'\n' | b'|' | b'`' | b'[' | b'<' | b'>' | b'*' | b'_' | b'~' | b'$' | b'\\' | b'&') {
            left = left.checked_sub(64)?;
        }
    }
    parse_inner(text, Some(left))
}

fn parse_inner(text: &str, mut remaining: Option<usize>) -> Option<MdDoc> {
    let mut b = Builder::new();
    for (ev, range) in Parser::new_ext(text, options()).into_offset_iter() {
        if let Some(left) = &mut remaining {
            // この後のブロックの整形・照合・破棄は入れ子の深さに応じてスタックを使う。
            if b.stack.len() > 256 {
                return None;
            }
            let cost = match &ev {
                Event::Start(Tag::TableCell) => 2 * (std::mem::size_of::<Block>() + std::mem::size_of::<Inline>()),
                Event::Start(Tag::Link { dest_url, title, .. } | Tag::Image { dest_url, title, .. }) => {
                    std::mem::size_of::<Block>().checked_add(dest_url.len())?.checked_add(title.len())?
                }
                Event::Start(_) => std::mem::size_of::<Block>(),
                Event::End(_) => 0,
                Event::Text(_) if matches!(b.stack.last(), Some(Frame::Code { .. })) => 0,
                Event::Text(s) => {
                    // linkify は 1 イベントからも URL とその間の文字を多数作る。
                    let mut cost = std::mem::size_of::<Inline>();
                    for (i, _) in s.match_indices(['h', 'H', 'w', 'W']) {
                        let t = &s[i..];
                        if (starts_with_ci(t, "www.") || starts_with_ci(t, "http://") || starts_with_ci(t, "https://"))
                            && prev_allows_url(s, i)
                        {
                            cost = cost.checked_add(2 * std::mem::size_of::<Inline>() + 64)?;
                        }
                    }
                    cost
                }
                _ => std::mem::size_of::<Inline>(),
            };
            *left = left.checked_sub(cost)?;
        }
        b.handle(ev, range);
    }
    let mut doc = b.finish();
    trim_cells(&mut doc.blocks, text);
    fix_escape_starts(&mut doc.blocks, text);
    Some(doc)
}

/// 囲みごとの原文範囲とコード本文の末尾。置換で各ブロックの閉じを調べるときに共有する。
#[derive(Default)]
pub(super) struct Fences(Vec<(Range<usize>, usize)>);

impl Fences {
    pub(super) fn closes(&self, src: &Range<usize>, at: usize) -> bool {
        let i = self.0.partition_point(|(r, _)| r.start < src.start);
        self.0.get(i).is_some_and(|(r, end)| r == src && at >= *end)
    }
}

/// 本文に見える文字のうち、原文にそのまま書いてある所 (原文のバイト範囲。昇順で、隣り合う所はつなぐ)。
/// プレビューの置換で、原文の一致が見える文字かどうかを見分けるのに使う
/// (リンクの行き先・記法の記号・エスケープ・文字参照・画像の代わりの文字・数式は入らない)
pub(super) fn literal_spans(text: &str) -> (Vec<Range<usize>>, Fences) {
    #[cfg(test)]
    FENCE_SCANS.with(|n| n.set(n.get() + 1));
    let mut fences = Fences::default();
    let mut current = None;
    let mut out: Vec<Range<usize>> = Vec::new();
    let mut img = 0usize;
    for (ev, range) in Parser::new_ext(text, options()).into_offset_iter() {
        match &ev {
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(_))) => {
                current = Some((range.clone(), range.start));
            }
            Event::Text(_) => {
                if let Some((_, end)) = &mut current {
                    *end = range.end;
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some(fence) = current.take() {
                    fences.0.push(fence);
                }
            }
            _ => {}
        }
        match ev {
            Event::Start(Tag::Image { .. }) => img += 1,
            Event::End(TagEnd::Image) => img = img.saturating_sub(1),
            Event::Text(s) | Event::Code(s) | Event::InlineHtml(s) | Event::Html(s) if img == 0 && !s.is_empty() => {
                let Some(raw) = text.get(range.clone()) else { continue };
                let Some(i) = raw.find(&*s) else { continue };
                let r = range.start + i..range.start + i + s.len();
                match out.last_mut() {
                    Some(l) if l.end == r.start => l.end = r.end,
                    Some(l) if l.end > r.start => {}
                    _ => out.push(r),
                }
            }
            _ => {}
        }
    }
    (out, fences)
}

/// tight なリストの項目の文字は、最初の行内要素の範囲から段落の範囲を作るので、
/// 先頭が `\[` のようなエスケープだと `\` の後ろから始まってしまう。段落の始まりを `\` に戻す
fn fix_escape_starts(blocks: &mut [Block], text: &str) {
    let b = text.as_bytes();
    for blk in blocks {
        match &mut blk.kind {
            BlockKind::Paragraph { .. } => {
                let s = blk.src.start;
                if s > 0
                    && b[s - 1] == b'\\'
                    && b.get(s).is_some_and(|c| c.is_ascii_punctuation())
                    && (s < 2 || b[s - 2] != b'\\')
                {
                    blk.src.start = s - 1;
                }
            }
            BlockKind::Quote { blocks } | BlockKind::Footnote { blocks, .. } => fix_escape_starts(blocks, text),
            BlockKind::List { items, .. } => {
                for it in items {
                    fix_escape_starts(&mut it.blocks, text);
                }
            }
            _ => {}
        }
    }
}

/// 表のセルの範囲 (pulldown-cmark では区切りの `|` の間) を、前後の空白を除いた中身の範囲にする。
/// 空のセルは、最初の空白の後ろ (空白がなければ区切りの直後) の長さ 0 の範囲にする
fn trim_cells(blocks: &mut [Block], text: &str) {
    for b in blocks {
        match &mut b.kind {
            BlockKind::Table { cells, .. } => {
                for c in cells.iter_mut().flatten() {
                    let s = &text[c.src.clone()];
                    // 列が足りない行の補完のセル: pulldown-cmark は、行の改行を読み終えた位置 (次の行の頭) に
                    // 長さ 0 のセルを作る。次の行のセルと位置が重なるので、その行の末尾 (改行の前) に置き直す
                    if s.is_empty() && c.src.start > 0 && c.src.start <= text.len() {
                        let b = text.as_bytes();
                        if c.src.start == text.len() || b[c.src.start - 1] == b'\n' {
                            let mut p = if c.src.start == text.len() && b[c.src.start - 1] != b'\n' { c.src.start } else { c.src.start - 1 };
                            if p > 0 && p < text.len() && b[p - 1] == b'\r' && b[p] == b'\n' {
                                p -= 1;
                            }
                            c.src = p..p;
                            continue;
                        }
                    }
                    let lead = s.len() - s.trim_start_matches([' ', '\t']).len();
                    let body = s.trim_matches([' ', '\t']);
                    c.src = if body.is_empty() {
                        let p = c.src.start + usize::from(!s.is_empty());
                        p..p
                    } else {
                        c.src.start + lead..c.src.start + lead + body.len()
                    };
                }
            }
            BlockKind::Quote { blocks } | BlockKind::Footnote { blocks, .. } => trim_cells(blocks, text),
            BlockKind::List { items, .. } => {
                for it in items {
                    trim_cells(&mut it.blocks, text);
                }
            }
            _ => {}
        }
    }
}

/// 表のセルの中の `<br>` (`<br/>`・`<br />`) を強制改行にする (セルの中の改行の書き方)
fn cell_breaks(inlines: Vec<Inline>) -> Vec<Inline> {
    inlines
        .into_iter()
        .map(|i| match &i {
            Inline::Html(h) if is_br(h) => Inline::HardBreak,
            _ => i,
        })
        .collect()
}

/// `<br>` の書き方か
pub fn is_br(h: &str) -> bool {
    let t: String = h.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_ascii_lowercase();
    t == "<br>" || t == "<br/>"
}

/// 段落の行内要素から、ブロックの種類を決める。
/// `$$...$$` の数式だけの段落 (前後の空白・改行は無視) は、ブロックの数式にする
fn paragraph_kind(inlines: Vec<Inline>) -> BlockKind {
    let ignorable = |i: &Inline| match i {
        Inline::SoftBreak => true,
        Inline::Text { text, style } => !style.code && text.trim().is_empty(),
        _ => false,
    };
    let math: Vec<&Inline> = inlines.iter().filter(|i| !ignorable(i)).collect();
    // リンクや強調の中の数式は、ブロックの数式にしない (ブロックの数式は書式を持てず、リンクの行き先などが消える)
    if let [Inline::Math { tex, display: true, style }] = math.as_slice() {
        if *style == Style::default() {
            return BlockKind::Math { tex: tex.clone() };
        }
    }
    BlockKind::Paragraph { inlines }
}

/// ブロックを入れる入れ物 (文書全体・引用・リストの項目)
#[derive(Default)]
struct Container {
    blocks: Vec<Block>,
    /// tight なリストの項目に直接並ぶ行内要素 (まだ段落になっていない分)
    pending: Option<(Range<usize>, Vec<Inline>)>,
}

#[derive(Clone, Copy)]
enum InlKind {
    Paragraph,
    Heading(u8),
    Cell,
}

enum Frame {
    Root(Container),
    Quote { src: Range<usize>, c: Container },
    Footnote { src: Range<usize>, label: String, c: Container },
    List { src: Range<usize>, ordered: bool, start: u64, items: Vec<Item> },
    Item { src: Range<usize>, task: Option<bool>, c: Container },
    Inl { src: Range<usize>, kind: InlKind, inlines: Vec<Inline> },
    Table {
        src: Range<usize>,
        aligns: Vec<Align>,
        head: Vec<Vec<Inline>>,
        rows: Vec<Vec<Vec<Inline>>>,
        cur_row: Vec<Vec<Inline>>,
        in_head: bool,
        cells: Vec<Vec<Block>>,
        cur_cells: Vec<Block>,
    },
    Code { src: Range<usize>, lang: String, text: String },
    Html { src: Range<usize>, raw: String },
}

struct Builder {
    stack: Vec<Frame>,
    strong: usize,
    emph: usize,
    strike: usize,
    /// 行内の HTML のタグ (`<b>`・`<i>`・`<s>` など) で付けた書式の深さ (太字, 斜体, 取り消し線)。
    /// 閉じ忘れが次の段落へ漏れないように、段落・見出し・セルの終わりで 0 に戻す
    html_style: [usize; 3],
    /// 開いているリンクの (行き先, 題)
    /// 開いているリンクの行き先と題 (行内の要素ごとに複製しないよう、共有する)
    links: Vec<(std::sync::Arc<str>, std::sync::Arc<str>)>,
    /// 画像の中 (url, alt)。中の文字は alt に集める
    images: Vec<(String, String)>,
    /// `images` と同じ順の、画像の題
    image_titles: Vec<String>,
}

impl Builder {
    fn new() -> Self {
        Builder {
            stack: vec![Frame::Root(Container::default())],
            strong: 0,
            emph: 0,
            strike: 0,
            html_style: [0; 3],
            links: Vec::new(),
            images: Vec::new(),
            image_titles: Vec::new(),
        }
    }

    fn finish(mut self) -> MdDoc {
        self.flush();
        // 閉じ忘れ (通常は起きない) があっても根まで畳む
        while self.stack.len() > 1 {
            self.stack.pop();
        }
        match self.stack.pop() {
            Some(Frame::Root(c)) => MdDoc { blocks: c.blocks },
            _ => MdDoc::default(),
        }
    }

    fn style(&self) -> Style {
        Style {
            strong: self.strong + self.html_style[0] > 0,
            emph: self.emph + self.html_style[1] > 0,
            strike: self.strike + self.html_style[2] > 0,
            code: false,
            link: self.links.last().map(|l| l.0.clone()),
            link_title: self.links.last().map(|l| l.1.clone()).filter(|t| !t.is_empty()),
        }
    }

    fn container_mut(&mut self) -> Option<&mut Container> {
        match self.stack.last_mut() {
            Some(Frame::Root(c)) | Some(Frame::Quote { c, .. }) | Some(Frame::Item { c, .. }) | Some(Frame::Footnote { c, .. }) => Some(c),
            _ => None,
        }
    }

    /// 入れ物に溜まった行内要素を段落にする
    fn flush(&mut self) {
        let Some(c) = self.container_mut() else { return };
        if let Some((src, inl)) = c.pending.take() {
            if !inl.is_empty() {
                c.blocks.push(Block { src, kind: paragraph_kind(linkify(inl)) });
            }
        }
    }

    fn push_block(&mut self, block: Block) {
        self.flush();
        if let Some(c) = self.container_mut() {
            c.blocks.push(block);
        }
    }

    /// 入れ物の直下の行内要素の範囲を広げる (tight なリスト用)
    fn touch(&mut self, r: &Range<usize>) {
        if let Some(c) = self.container_mut() {
            match &mut c.pending {
                Some((src, _)) => {
                    src.start = src.start.min(r.start);
                    src.end = src.end.max(r.end);
                }
                None => c.pending = Some((r.clone(), Vec::new())),
            }
        }
    }

    fn add_inline(&mut self, inl: Inline, range: &Range<usize>) {
        self.touch(range);
        let target = match self.stack.last_mut() {
            Some(Frame::Inl { inlines, .. }) => inlines,
            Some(Frame::Root(c)) | Some(Frame::Quote { c, .. }) | Some(Frame::Item { c, .. }) | Some(Frame::Footnote { c, .. }) => {
                match &mut c.pending {
                    Some((_, v)) => v,
                    None => return,
                }
            }
            _ => return,
        };
        // 同じ書式の文字が続くなら 1 つにまとめる
        if let Inline::Text { text, style } = &inl {
            if !style.code {
                if let Some(Inline::Text { text: t, style: s }) = target.last_mut() {
                    if s == style {
                        t.push_str(text);
                        return;
                    }
                }
            }
        }
        target.push(inl);
    }

    fn handle(&mut self, ev: Event<'_>, range: Range<usize>) {
        match ev {
            Event::Start(tag) => self.start(tag, range),
            Event::End(end) => self.end(end),
            Event::Text(s) => {
                if let Some(Frame::Code { text, .. }) = self.stack.last_mut() {
                    text.push_str(&s);
                } else if let Some((_, alt)) = self.images.last_mut() {
                    alt.push_str(&s);
                } else if !s.is_empty() {
                    let style = self.style();
                    self.add_inline(Inline::Text { text: s.into_string(), style }, &range);
                }
            }
            Event::Code(s) => {
                if let Some((_, alt)) = self.images.last_mut() {
                    alt.push_str(&s);
                } else {
                    let mut style = self.style();
                    style.code = true;
                    self.add_inline(Inline::Text { text: s.into_string(), style }, &range);
                }
            }
            Event::InlineMath(s) => self.math(s.into_string(), false, &range),
            Event::DisplayMath(s) => self.math(s.into_string(), true, &range),
            Event::SoftBreak => {
                if let Some((_, alt)) = self.images.last_mut() {
                    alt.push(' ');
                } else {
                    self.add_inline(Inline::SoftBreak, &range);
                }
            }
            Event::HardBreak => {
                if let Some((_, alt)) = self.images.last_mut() {
                    alt.push(' ');
                } else {
                    self.add_inline(Inline::HardBreak, &range);
                }
            }
            Event::Html(s) => {
                if let Some(Frame::Html { raw, .. }) = self.stack.last_mut() {
                    raw.push_str(&s);
                } else if self.images.is_empty() {
                    self.add_inline(Inline::Html(s.into_string()), &range);
                }
            }
            Event::InlineHtml(s) => {
                if let Some((k, open)) = html_style_tag(&s) {
                    // tight な項目の範囲は、文字を描かない開始・終了タグも含める。
                    self.touch(&range);
                    let d = &mut self.html_style[k];
                    *d = if open { *d + 1 } else { d.saturating_sub(1) };
                } else if self.images.is_empty() {
                    self.add_inline(Inline::Html(s.into_string()), &range);
                }
            }
            Event::Rule => self.push_block(Block { src: range, kind: BlockKind::Rule }),
            Event::FootnoteReference(label) => self.add_inline(Inline::FootnoteRef(label.into_string()), &range),
            Event::TaskListMarker(checked) => {
                // tight なリストでは項目の直下に、空行で区切った（loose な）リストでは
                // 項目の最初の段落の先頭に来る
                let n = self.stack.len();
                let at = match self.stack.last() {
                    Some(Frame::Item { .. }) => Some(n - 1),
                    Some(Frame::Inl { kind: InlKind::Paragraph, inlines, .. }) if inlines.is_empty() && n >= 2 => {
                        Some(n - 2)
                    }
                    _ => None,
                };
                if let Some(Frame::Item { task, c, .. }) = at.and_then(|i| self.stack.get_mut(i)) {
                    if c.blocks.is_empty() {
                        *task = Some(checked);
                    }
                }
            }
        }
    }

    /// 数式。画像の説明の中なら、文字として alt に集める
    fn math(&mut self, tex: String, display: bool, range: &Range<usize>) {
        if let Some((_, alt)) = self.images.last_mut() {
            alt.push_str(&tex);
        } else {
            let tex = if display { tex.trim().to_string() } else { tex };
            let style = self.style();
            self.add_inline(Inline::Math { tex, display, style }, range);
        }
    }

    fn start(&mut self, tag: Tag<'_>, range: Range<usize>) {
        match tag {
            Tag::Paragraph => {
                self.flush();
                self.stack.push(Frame::Inl { src: range, kind: InlKind::Paragraph, inlines: Vec::new() });
            }
            Tag::Heading { level, .. } => {
                self.flush();
                self.stack.push(Frame::Inl { src: range, kind: InlKind::Heading(level as u8), inlines: Vec::new() });
            }
            Tag::BlockQuote(_) => {
                self.flush();
                self.stack.push(Frame::Quote { src: range, c: Container::default() });
            }
            Tag::FootnoteDefinition(label) => {
                self.flush();
                self.stack.push(Frame::Footnote { src: range, label: label.into_string(), c: Container::default() });
            }
            Tag::CodeBlock(kind) => {
                self.flush();
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => info.split_whitespace().next().unwrap_or("").to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                self.stack.push(Frame::Code { src: range, lang, text: String::new() });
            }
            Tag::HtmlBlock => {
                self.flush();
                self.stack.push(Frame::Html { src: range, raw: String::new() });
            }
            Tag::List(start) => {
                self.flush();
                self.stack.push(Frame::List {
                    src: range,
                    ordered: start.is_some(),
                    start: start.unwrap_or(1),
                    items: Vec::new(),
                });
            }
            Tag::Item => {
                self.flush();
                self.stack.push(Frame::Item { src: range, task: None, c: Container::default() });
            }
            Tag::Table(aligns) => {
                self.flush();
                let aligns = aligns
                    .into_iter()
                    .map(|a| match a {
                        Alignment::None => Align::None,
                        Alignment::Left => Align::Left,
                        Alignment::Center => Align::Center,
                        Alignment::Right => Align::Right,
                    })
                    .collect();
                self.stack.push(Frame::Table {
                    src: range,
                    aligns,
                    head: Vec::new(),
                    rows: Vec::new(),
                    cur_row: Vec::new(),
                    in_head: false,
                    cells: Vec::new(),
                    cur_cells: Vec::new(),
                });
            }
            Tag::TableHead => {
                if let Some(Frame::Table { in_head, .. }) = self.stack.last_mut() {
                    *in_head = true;
                }
            }
            Tag::TableRow => {
                if let Some(Frame::Table { cur_row, .. }) = self.stack.last_mut() {
                    cur_row.clear();
                }
            }
            Tag::TableCell => {
                self.stack.push(Frame::Inl { src: range, kind: InlKind::Cell, inlines: Vec::new() });
            }
            Tag::Emphasis => {
                self.touch(&range);
                self.emph += 1;
            }
            Tag::Strong => {
                self.touch(&range);
                self.strong += 1;
            }
            Tag::Strikethrough => {
                self.touch(&range);
                self.strike += 1;
            }
            Tag::Link { dest_url, title, .. } => {
                self.touch(&range);
                self.links.push((dest_url.into_string().into(), title.into_string().into()));
            }
            Tag::Image { dest_url, title, .. } => {
                self.touch(&range);
                self.images.push((dest_url.into_string(), String::new()));
                self.image_titles.push(title.into_string());
            }
            _ => {}
        }
    }

    fn end(&mut self, end: TagEnd) {
        match end {
            TagEnd::Paragraph | TagEnd::Heading(_) => {
                self.html_style = [0; 3];
                if let Some(Frame::Inl { src, kind, inlines }) = self.pop_if(|f| matches!(f, Frame::Inl { .. })) {
                    let inlines = linkify(inlines);
                    let kind = match kind {
                        InlKind::Heading(level) => BlockKind::Heading { level, inlines },
                        _ => paragraph_kind(inlines),
                    };
                    self.push_block(Block { src, kind });
                }
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                if let Some(Frame::Quote { src, c }) = self.pop_if(|f| matches!(f, Frame::Quote { .. })) {
                    self.push_block(Block { src, kind: BlockKind::Quote { blocks: c.blocks } });
                }
            }
            TagEnd::FootnoteDefinition => {
                self.flush();
                if let Some(Frame::Footnote { src, label, c }) = self.pop_if(|f| matches!(f, Frame::Footnote { .. })) {
                    self.push_block(Block { src, kind: BlockKind::Footnote { label, blocks: c.blocks } });
                }
            }
            TagEnd::CodeBlock => {
                if let Some(Frame::Code { src, lang, text }) = self.pop_if(|f| matches!(f, Frame::Code { .. })) {
                    self.push_block(Block { src, kind: BlockKind::Code { lang, text } });
                }
            }
            TagEnd::HtmlBlock => {
                if let Some(Frame::Html { src, raw }) = self.pop_if(|f| matches!(f, Frame::Html { .. })) {
                    self.push_block(Block { src, kind: BlockKind::Html { raw } });
                }
            }
            TagEnd::List(_) => {
                if let Some(Frame::List { src, ordered, start, items }) =
                    self.pop_if(|f| matches!(f, Frame::List { .. }))
                {
                    self.push_block(Block { src, kind: BlockKind::List { ordered, start, items } });
                }
            }
            TagEnd::Item => {
                self.flush();
                if let Some(Frame::Item { src, task, c }) = self.pop_if(|f| matches!(f, Frame::Item { .. })) {
                    let item = Item { src, task, blocks: c.blocks };
                    if let Some(Frame::List { items, .. }) = self.stack.last_mut() {
                        items.push(item);
                    }
                }
            }
            TagEnd::TableCell => {
                self.html_style = [0; 3];
                if let Some(Frame::Inl { src, inlines, .. }) = self.pop_if(|f| matches!(f, Frame::Inl { .. })) {
                    let cell = cell_breaks(linkify(inlines));
                    if let Some(Frame::Table { head, cur_row, in_head, cur_cells, .. }) = self.stack.last_mut() {
                        cur_cells.push(Block { src, kind: BlockKind::Paragraph { inlines: cell.clone() } });
                        if *in_head {
                            head.push(cell);
                        } else {
                            cur_row.push(cell);
                        }
                    }
                }
            }
            TagEnd::TableRow => {
                if let Some(Frame::Table { rows, cur_row, cells, cur_cells, .. }) = self.stack.last_mut() {
                    rows.push(std::mem::take(cur_row));
                    cells.push(std::mem::take(cur_cells));
                }
            }
            TagEnd::TableHead => {
                if let Some(Frame::Table { in_head, cells, cur_cells, .. }) = self.stack.last_mut() {
                    *in_head = false;
                    cells.push(std::mem::take(cur_cells));
                }
            }
            TagEnd::Table => {
                if let Some(Frame::Table { src, aligns, head, rows, cells, .. }) =
                    self.pop_if(|f| matches!(f, Frame::Table { .. }))
                {
                    self.push_block(Block { src, kind: BlockKind::Table { aligns, head, rows, cells } });
                }
            }
            TagEnd::Emphasis => self.emph = self.emph.saturating_sub(1),
            TagEnd::Strong => self.strong = self.strong.saturating_sub(1),
            TagEnd::Strikethrough => self.strike = self.strike.saturating_sub(1),
            TagEnd::Link => {
                self.links.pop();
            }
            TagEnd::Image => {
                if let Some((url, alt)) = self.images.pop() {
                    let title = self.image_titles.pop().unwrap_or_default();
                    let style = self.style();
                    // 範囲は開始時に広げてあるので、ここでは広げない
                    self.add_inline_no_touch(Inline::Image { url, alt, title, style });
                }
            }
            _ => {}
        }
    }

    /// 範囲を広げずに行内要素を足す (画像の終わり用。開始時に範囲は広げてある)
    fn add_inline_no_touch(&mut self, inl: Inline) {
        let target = match self.stack.last_mut() {
            Some(Frame::Inl { inlines, .. }) => inlines,
            Some(Frame::Root(c)) | Some(Frame::Quote { c, .. }) | Some(Frame::Item { c, .. }) | Some(Frame::Footnote { c, .. }) => {
                match &mut c.pending {
                    Some((_, v)) => v,
                    None => return,
                }
            }
            _ => return,
        };
        target.push(inl);
    }

    fn pop_if(&mut self, f: impl Fn(&Frame) -> bool) -> Option<Frame> {
        if self.stack.len() > 1 && self.stack.last().is_some_and(f) {
            self.stack.pop()
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------------------
// 裸の URL のリンク化 (GFM の拡張 autolink)
// ---------------------------------------------------------------------------

/// リンクでもコードでもない文字の中の `http://`・`https://`・`www.` をリンクにする
fn linkify(inlines: Vec<Inline>) -> Vec<Inline> {
    let mut out = Vec::with_capacity(inlines.len());
    for inl in inlines {
        match inl {
            Inline::Text { text, style } if !style.code && style.link.is_none() => {
                split_urls(text, style, &mut out)
            }
            other => out.push(other),
        }
    }
    out
}

/// 書式として読む行内の HTML のタグなら (書式の番号 (0 太字・1 斜体・2 取り消し線), 開くタグか)。
/// 属性のない `<b>`・`<strong>`・`<i>`・`<em>`・`<s>`・`<del>`・`<strike>` だけ (大文字小文字は区別しない)
fn html_style_tag(s: &str) -> Option<(usize, bool)> {
    let t = s.trim();
    let inner = t.strip_prefix('<')?.strip_suffix('>')?;
    let (open, name) = match inner.strip_prefix('/') {
        Some(n) => (false, n),
        None => (true, inner),
    };
    let k = match name.trim().to_ascii_lowercase().as_str() {
        "b" | "strong" => 0,
        "i" | "em" => 1,
        "s" | "del" | "strike" => 2,
        _ => return None,
    };
    Some((k, open))
}

fn split_urls(text: String, style: Style, out: &mut Vec<Inline>) {
    let mut found: Vec<(usize, usize, String)> = Vec::new();
    {
        let bytes = text.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if matches!(bytes[i], b'h' | b'H' | b'w' | b'W') && prev_allows_url(&text, i) {
                if let Some((end, url)) = match_url(&text, i) {
                    found.push((i, end, url));
                    i = end;
                    continue;
                }
            }
            i += 1;
        }
    }
    if found.is_empty() {
        out.push(Inline::Text { text, style });
        return;
    }
    let mut last = 0;
    for (start, end, url) in found {
        if start > last {
            out.push(Inline::Text { text: text[last..start].to_string(), style: style.clone() });
        }
        let mut s = style.clone();
        s.link = Some(url.into());
        s.link_title = None;
        out.push(Inline::Text { text: text[start..end].to_string(), style: s });
        last = end;
    }
    if last < text.len() {
        out.push(Inline::Text { text: text[last..].to_string(), style });
    }
}

/// URL の直前の文字が、URL の始まりとして自然か (文頭・空白・括弧や強調の記号・全角文字)
fn prev_allows_url(text: &str, i: usize) -> bool {
    match text[..i].chars().next_back() {
        None => true,
        Some(c) => c.is_whitespace() || !c.is_ascii() || "*_~(['\"".contains(c),
    }
}

fn starts_with_ci(s: &str, prefix: &str) -> bool {
    let (b, p) = (s.as_bytes(), prefix.as_bytes());
    b.len() >= p.len() && b[..p.len()].eq_ignore_ascii_case(p)
}

/// `text[i..]` から始まる URL を探す。見つかれば (終わりの位置, リンク先) を返す
fn match_url(text: &str, i: usize) -> Option<(usize, String)> {
    let rest = &text[i..];
    let (scheme_len, is_www) = if starts_with_ci(rest, "https://") {
        (8, false)
    } else if starts_with_ci(rest, "http://") {
        (7, false)
    } else if starts_with_ci(rest, "www.") {
        (4, true)
    } else {
        return None;
    };
    // 空白・`<`・制御文字・全角 (日本語など) の手前まで
    // 不成立の候補が連続するとき、残り全体を毎回読み直さない。
    if !rest.as_bytes().get(scheme_len).is_some_and(u8::is_ascii_alphanumeric) {
        return None;
    }
    let mut end = rest.len();
    for (j, c) in rest.char_indices() {
        if c.is_whitespace() || c == '<' || c.is_control() || (c as u32) >= 0x2000 {
            end = j;
            break;
        }
    }
    let mut url = &rest[..end];
    // 末尾の句読点を落とす。`)` は括弧が釣り合っていなければ落とす
    let open = url.matches('(').count();
    let mut close = url.matches(')').count();
    while let Some(c) = url.chars().next_back() {
        if matches!(c, '.' | ',' | ':' | ';' | '!' | '?' | '\'' | '"') {
            url = &url[..url.len() - 1];
        } else if c == ')' && close > open {
            close -= 1;
            url = &url[..url.len() - 1];
        } else {
            break;
        }
    }
    let link = if is_www { format!("http://{url}") } else { url.to_string() };
    Some((i + url.len(), link))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st() -> Style {
        Style::default()
    }

    fn t(s: &str) -> Inline {
        Inline::Text { text: s.to_string(), style: st() }
    }

    fn ts(s: &str, style: Style) -> Inline {
        Inline::Text { text: s.to_string(), style }
    }

    fn link_style(url: &str) -> Style {
        Style { link: Some(url.into()), ..Style::default() }
    }

    fn para_inlines(b: &Block) -> &Vec<Inline> {
        match &b.kind {
            BlockKind::Paragraph { inlines } => inlines,
            other => panic!("段落ではない: {other:?}"),
        }
    }

    // ---- 代表的な文書 ----

    #[test]
    fn empty_and_whitespace_documents() {
        assert!(parse("").blocks.is_empty());
        assert!(parse("   \n\n  \r\n").blocks.is_empty());
    }

    #[test]
    fn headings_and_paragraph() {
        let text = "# 見出し1\n\n## Second\n\n本文です。\n";
        let doc = parse(text);
        assert_eq!(doc.blocks.len(), 3);
        assert_eq!(doc.blocks[0].kind, BlockKind::Heading { level: 1, inlines: vec![t("見出し1")] });
        assert_eq!(doc.blocks[1].kind, BlockKind::Heading { level: 2, inlines: vec![t("Second")] });
        assert_eq!(&text[doc.blocks[0].src.clone()].trim_end(), &"# 見出し1");
        assert_eq!(para_inlines(&doc.blocks[2]), &vec![t("本文です。")]);
        assert_eq!(text[doc.blocks[2].src.clone()].trim_end(), "本文です。");
        let h6 = parse("###### x");
        assert_eq!(h6.blocks[0].kind, BlockKind::Heading { level: 6, inlines: vec![t("x")] });
    }

    #[test]
    fn inline_styles() {
        let doc = parse("a *b* **c** ~~d~~ `e` ***f***");
        let inl = para_inlines(&doc.blocks[0]);
        let emph = Style { emph: true, ..st() };
        let strong = Style { strong: true, ..st() };
        let strike = Style { strike: true, ..st() };
        let code = Style { code: true, ..st() };
        let both = Style { emph: true, strong: true, ..st() };
        assert_eq!(
            inl,
            &vec![
                t("a "),
                ts("b", emph),
                t(" "),
                ts("c", strong),
                t(" "),
                ts("d", strike),
                t(" "),
                ts("e", code),
                t(" "),
                ts("f", both),
            ]
        );
    }

    #[test]
    fn nested_style_in_link() {
        let doc = parse("[**bold** text](https://example.com/a)");
        let inl = para_inlines(&doc.blocks[0]);
        let l = link_style("https://example.com/a");
        assert_eq!(
            inl,
            &vec![ts("bold", Style { strong: true, ..l.clone() }), ts(" text", l)]
        );
    }

    #[test]
    fn links_images_and_autolink_brackets() {
        let doc = parse("[ラベル](http://example.com/x) ![alt *te*xt](img/a.png) <https://example.org/p>");
        let inl = para_inlines(&doc.blocks[0]);
        assert_eq!(
            inl,
            &vec![
                ts("ラベル", link_style("http://example.com/x")),
                t(" "),
                Inline::Image { url: "img/a.png".into(), alt: "alt text".into(), title: String::new(), style: st() },
                t(" "),
                ts("https://example.org/p", link_style("https://example.org/p")),
            ]
        );
    }

    #[test]
    fn breaks() {
        let doc = parse("one\ntwo  \nthree\\\nfour");
        let inl = para_inlines(&doc.blocks[0]);
        assert_eq!(
            inl,
            &vec![
                t("one"),
                Inline::SoftBreak,
                t("two"),
                Inline::HardBreak,
                t("three"),
                Inline::HardBreak,
                t("four")
            ]
        );
    }

    #[test]
    fn inline_html() {
        // 書式のタグ (`<b>` など) は書式として読み、それ以外は HTML のまま
        let doc = parse("a <span>x</span> c");
        let inl = para_inlines(&doc.blocks[0]);
        assert_eq!(
            inl,
            &vec![t("a "), Inline::Html("<span>".into()), t("x"), Inline::Html("</span>".into()), t(" c")]
        );
    }

    #[test]
    fn html_block() {
        let doc = parse("<div>\nhello\n</div>\n\nafter\n");
        assert_eq!(doc.blocks.len(), 2);
        match &doc.blocks[0].kind {
            BlockKind::Html { raw } => assert_eq!(raw, "<div>\nhello\n</div>\n"),
            other => panic!("{other:?}"),
        }
        assert_eq!(para_inlines(&doc.blocks[1]), &vec![t("after")]);
    }

    #[test]
    fn fenced_and_indented_code() {
        let text = "```rust ignore\nfn main() {}\n```\n\n```\nplain\n```\n\n    indented\n    code\n";
        let doc = parse(text);
        assert_eq!(doc.blocks.len(), 3);
        assert_eq!(
            doc.blocks[0].kind,
            BlockKind::Code { lang: "rust".into(), text: "fn main() {}\n".into() }
        );
        assert_eq!(doc.blocks[1].kind, BlockKind::Code { lang: "".into(), text: "plain\n".into() });
        assert_eq!(
            doc.blocks[2].kind,
            BlockKind::Code { lang: "".into(), text: "indented\ncode\n".into() }
        );
        assert!(text[doc.blocks[0].src.clone()].starts_with("```rust"));
    }

    #[test]
    fn rule_and_quote_with_list() {
        let text = "> 引用\n>\n> - a\n> - b\n\n---\n";
        let doc = parse(text);
        assert_eq!(doc.blocks.len(), 2);
        let BlockKind::Quote { blocks } = &doc.blocks[0].kind else { panic!() };
        assert_eq!(blocks.len(), 2);
        assert_eq!(para_inlines(&blocks[0]), &vec![t("引用")]);
        let BlockKind::List { ordered, items, .. } = &blocks[1].kind else { panic!() };
        assert!(!ordered);
        assert_eq!(items.len(), 2);
        assert_eq!(doc.blocks[1].kind, BlockKind::Rule);
    }

    #[test]
    fn nested_lists_ordered_bullet_task() {
        let text = "3. one\n4. two\n   - [ ] todo\n   - [x] done\n5. three\n";
        let doc = parse(text);
        assert_eq!(doc.blocks.len(), 1);
        let BlockKind::List { ordered, start, items } = &doc.blocks[0].kind else { panic!() };
        assert!(*ordered);
        assert_eq!(*start, 3);
        assert_eq!(items.len(), 3);
        // tight なので段落に包まれている
        assert_eq!(para_inlines(&items[0].blocks[0]), &vec![t("one")]);
        assert_eq!(text[items[0].blocks[0].src.clone()].trim_end(), "one");
        assert_eq!(items[1].blocks.len(), 2);
        let BlockKind::List { ordered, items: sub, .. } = &items[1].blocks[1].kind else { panic!() };
        assert!(!ordered);
        assert_eq!(sub[0].task, Some(false));
        assert_eq!(sub[1].task, Some(true));
        assert_eq!(para_inlines(&sub[0].blocks[0]), &vec![t("todo")]);
        assert_eq!(items[0].task, None);
        assert_eq!(para_inlines(&items[2].blocks[0]), &vec![t("three")]);
    }

    #[test]
    fn tight_item_range_covers_styled_text() {
        let text = "- **bold** and `code`\n- x\n";
        let doc = parse(text);
        let BlockKind::List { items, .. } = &doc.blocks[0].kind else { panic!() };
        assert_eq!(&text[items[0].blocks[0].src.clone()], "**bold** and `code`");
    }

    #[test]
    fn loose_list_keeps_paragraphs() {
        let doc = parse("- a\n\n- b\n");
        let BlockKind::List { items, .. } = &doc.blocks[0].kind else { panic!() };
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].blocks.len(), 1);
        assert_eq!(para_inlines(&items[1].blocks[0]), &vec![t("b")]);
    }

    #[test]
    fn table_with_alignments() {
        let text = "| 左 | 中 | 右 | 既定 |\n|:---|:---:|---:|---|\n| a | **b** | c | d |\n| e | f | g | h |\n";
        let doc = parse(text);
        assert_eq!(doc.blocks.len(), 1);
        let BlockKind::Table { aligns, head, rows, .. } = &doc.blocks[0].kind else { panic!() };
        assert_eq!(aligns, &vec![Align::Left, Align::Center, Align::Right, Align::None]);
        assert_eq!(head.len(), 4);
        assert_eq!(head[0], vec![t("左")]);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][1], vec![ts("b", Style { strong: true, ..st() })]);
        assert_eq!(rows[1][3], vec![t("h")]);
    }

    // ---- 範囲の検査 ----

    fn check_blocks(blocks: &[Block], parent: &Range<usize>, text: &str) {
        let mut prev_end = parent.start;
        for b in blocks {
            check_range(&b.src, parent, prev_end, text);
            prev_end = b.src.end;
            match &b.kind {
                BlockKind::Quote { blocks } => check_blocks(blocks, &b.src, text),
                BlockKind::List { items, .. } => {
                    let mut p = b.src.start;
                    for it in items {
                        check_range(&it.src, &b.src, p, text);
                        p = it.src.end;
                        check_blocks(&it.blocks, &it.src, text);
                    }
                }
                _ => {}
            }
        }
    }

    fn check_range(r: &Range<usize>, parent: &Range<usize>, prev_end: usize, text: &str) {
        assert!(r.start <= r.end, "範囲が逆: {r:?}");
        assert!(r.start >= prev_end, "重なり・順序の乱れ: {r:?} (前の終わり {prev_end})");
        assert!(r.end <= parent.end, "親の外: {r:?} / {parent:?}");
        assert!(r.end <= text.len());
        assert!(text.is_char_boundary(r.start), "境界でない開始: {r:?}");
        assert!(text.is_char_boundary(r.end), "境界でない終了: {r:?}");
    }

    #[test]
    fn range_invariants() {
        let deep_quote = format!("{}深い\n", "> ".repeat(60));
        let mut deep_list = String::new();
        for i in 0..40 {
            deep_list.push_str(&"  ".repeat(i));
            deep_list.push_str("- 項目あ\n");
        }
        let inputs: Vec<String> = vec![
            "".into(),
            "   \n \n".into(),
            "日本語の段落です。\n続きの行。\n\n# 見出し　全角\n\n- 項目あ\n- 項目い\n\n> 引用文\n".into(),
            "# h\r\n\r\ntext\r\nmore\r\n\r\n- a\r\n- b\r\n\r\n```rs\r\ncode\r\n```\r\n\r\n> q\r\n> r\r\n".into(),
            "```rust\nfn x() {\n".into(),
            "~~~\nunterminated 日本語".into(),
            "> a\n>> b\n>>> c\n>>>> d\n".into(),
            deep_quote,
            deep_list,
            "1. a\n   > q\n   > - n\n2. b\n\n   para in item\n\n3. c\n".into(),
            "| a | b |\n|---|---|\n| 1 | 2 |\n\ntext\n\n---\n\n<div>x</div>\n\n    indented\n".into(),
            "- [ ] あ\n- [x] い\n  - う\n\n\n- え\n".into(),
            "*a **b ~~c `d".into(),
            "[x](<a b>) ![i](u) <b>raw</b>\n\n<!-- c -->\n".into(),
            "\r\n\r\n\r\n".into(),
            "https://example.com/日本語 と www.example.com。\n".into(),
        ];
        for text in &inputs {
            let doc = parse(text);
            check_blocks(&doc.blocks, &(0..text.len()), text);
        }
    }

    #[test]
    fn deep_nesting_does_not_panic() {
        let quotes = format!("{}x\n", "> ".repeat(500));
        let doc = parse(&quotes);
        assert!(!doc.blocks.is_empty());
        let mut lists = String::new();
        for i in 0..300 {
            lists.push_str(&" ".repeat(i * 2));
            lists.push_str("- a\n");
        }
        let doc = parse(&lists);
        assert!(!doc.blocks.is_empty());
    }

    #[test]
    fn crlf_line_endings() {
        let text = "# 題\r\n\r\n- a\r\n- b\r\n\r\n段落\r\n続き\r\n";
        let doc = parse(text);
        assert_eq!(doc.blocks.len(), 3);
        let inl = para_inlines(&doc.blocks[2]);
        assert_eq!(inl, &vec![t("段落"), Inline::SoftBreak, t("続き")]);
    }

    // ---- 裸の URL ----

    #[test]
    fn replacement_parse_limits_generated_links() {
        let src = "www.x ".repeat(64);
        assert!(parse_with_budget(&src, 4096).is_none());
        assert_eq!(parse_with_budget(&src, 65536), Some(parse(&src)));
        assert!(match_url(&"(http://".repeat(256), 1).is_none());
    }

    #[test]
    fn replacement_parse_limits_markup_and_nesting() {
        let s = "a|b\n---|---\nx|y\n";
        assert_eq!(parse_with_budget(s, 16_384), Some(parse(s)));
        assert!(parse_with_budget(s, 800).is_none());
        assert!(parse_with_budget(&"`a` ".repeat(64), 4096).is_none());
        assert!(parse_for_replace(&("> ".repeat(300) + "a")).is_none());
    }

    #[test]
    fn bare_url_inside_text() {
        let doc = parse("see https://example.com/a?b=1 for more");
        let inl = para_inlines(&doc.blocks[0]);
        assert_eq!(
            inl,
            &vec![
                t("see "),
                ts("https://example.com/a?b=1", link_style("https://example.com/a?b=1")),
                t(" for more")
            ]
        );
    }

    #[test]
    fn bare_url_trailing_punctuation() {
        for (src, url, rest) in [
            ("go http://example.com/a.", "http://example.com/a", "."),
            ("go http://example.com/a, ok", "http://example.com/a", ", ok"),
            ("go http://example.com/a?!", "http://example.com/a", "?!"),
            ("go http://example.com/a\"", "http://example.com/a", "\""),
        ] {
            let doc = parse(src);
            let inl = para_inlines(&doc.blocks[0]);
            assert_eq!(inl[0], t("go "), "{src}");
            assert_eq!(inl[1], ts(url, link_style(url)), "{src}");
            assert_eq!(inl[2], t(rest), "{src}");
        }
    }

    #[test]
    fn bare_url_parentheses() {
        // 閉じ括弧だけが余るなら外す
        let doc = parse("(see https://example.com/a)");
        let inl = para_inlines(&doc.blocks[0]);
        assert_eq!(
            inl,
            &vec![
                t("(see "),
                ts("https://example.com/a", link_style("https://example.com/a")),
                t(")")
            ]
        );
        // 釣り合っていれば残す
        let doc = parse("https://example.com/a_(b)");
        let inl = para_inlines(&doc.blocks[0]);
        assert_eq!(inl, &vec![ts("https://example.com/a_(b)", link_style("https://example.com/a_(b)"))]);
    }

    #[test]
    fn bare_www_url() {
        let doc = parse("visit www.example.com/x now");
        let inl = para_inlines(&doc.blocks[0]);
        assert_eq!(
            inl,
            &vec![
                t("visit "),
                ts("www.example.com/x", link_style("http://www.example.com/x")),
                t(" now")
            ]
        );
    }

    #[test]
    fn bare_url_followed_by_japanese() {
        let doc = parse("詳細はhttps://example.com/pageを見てください。");
        let inl = para_inlines(&doc.blocks[0]);
        assert_eq!(
            inl,
            &vec![
                t("詳細は"),
                ts("https://example.com/page", link_style("https://example.com/page")),
                t("を見てください。")
            ]
        );
        let doc = parse("https://example.com/。");
        let inl = para_inlines(&doc.blocks[0]);
        assert_eq!(inl[0], ts("https://example.com/", link_style("https://example.com/")));
        assert_eq!(inl[1], t("。"));
    }

    #[test]
    fn bare_url_not_in_code_or_existing_link() {
        let doc = parse("`https://example.com/a` [https://example.com/b](https://example.com/c) <https://example.com/d>");
        let inl = para_inlines(&doc.blocks[0]);
        assert_eq!(
            inl,
            &vec![
                ts("https://example.com/a", Style { code: true, ..st() }),
                t(" "),
                ts("https://example.com/b", link_style("https://example.com/c")),
                t(" "),
                ts("https://example.com/d", link_style("https://example.com/d")),
            ]
        );
        // コードブロックの中は対象外
        let doc = parse("```\nhttps://example.com/e\n```\n");
        assert_eq!(
            doc.blocks[0].kind,
            BlockKind::Code { lang: "".into(), text: "https://example.com/e\n".into() }
        );
    }

    #[test]
    fn bare_url_keeps_style_and_rejects_bad_hosts() {
        let doc = parse("**https://example.com/s**");
        let inl = para_inlines(&doc.blocks[0]);
        assert_eq!(
            inl,
            &vec![ts("https://example.com/s", Style { strong: true, link: Some("https://example.com/s".into()), ..st() })]
        );
        // ホストが無い・語の途中は対象外
        let doc = parse("http:// xhttps://a.com www. wwww.a.com");
        let inl = para_inlines(&doc.blocks[0]);
        assert_eq!(inl, &vec![t("http:// xhttps://a.com www. wwww.a.com")]);
    }

    #[test]
    fn bare_url_in_table_and_heading() {
        let doc = parse("# https://example.com/h\n\n| a |\n|---|\n| www.example.com |\n");
        let BlockKind::Heading { inlines, .. } = &doc.blocks[0].kind else { panic!() };
        assert_eq!(inlines, &vec![ts("https://example.com/h", link_style("https://example.com/h"))]);
        let BlockKind::Table { rows, .. } = &doc.blocks[1].kind else { panic!() };
        assert_eq!(rows[0][0], vec![ts("www.example.com", link_style("http://www.example.com"))]);
    }

    #[test]
    fn bare_url_in_tight_list_item() {
        let doc = parse("- https://example.com/i\n- b\n");
        let BlockKind::List { items, .. } = &doc.blocks[0].kind else { panic!() };
        assert_eq!(
            para_inlines(&items[0].blocks[0]),
            &vec![ts("https://example.com/i", link_style("https://example.com/i"))]
        );
    }

    #[test]
    fn many_trailing_parens_is_linear() {
        let text = format!("https://example.com/{}", ")".repeat(50_000));
        let doc = parse(&text);
        assert_eq!(doc.blocks.len(), 1);
    }

    // ---- 数式 ----

    fn math(tex: &str, display: bool) -> Inline {
        Inline::Math { tex: tex.to_string(), display, style: Style::default() }
    }

    #[test]
    fn inline_math_in_paragraph() {
        let doc = parse("式 $x^2 + y$ です\n");
        assert_eq!(doc.blocks.len(), 1);
        assert_eq!(para_inlines(&doc.blocks[0]), &vec![t("式 "), math("x^2 + y", false), t(" です")]);
    }

    #[test]
    fn display_math_alone_becomes_math_block() {
        let text = "前\n\n$$\\frac{a}{b}$$\n\n後\n";
        let doc = parse(text);
        assert_eq!(doc.blocks.len(), 3);
        assert_eq!(doc.blocks[1].kind, BlockKind::Math { tex: "\\frac{a}{b}".into() });
        // 原文の範囲 (スクロールの同期・ダブルクリックでソースへ移動に使う)
        assert_eq!(&text[doc.blocks[1].src.clone()].trim_end(), &"$$\\frac{a}{b}$$");
        // 複数行・前後の空白と改行は無視する
        let text = "$$\n  \\sum_{i=1}^n i\n$$\n";
        let doc = parse(text);
        assert_eq!(doc.blocks.len(), 1);
        assert_eq!(doc.blocks[0].kind, BlockKind::Math { tex: "\\sum_{i=1}^n i".into() });
        assert_eq!(doc.blocks[0].src.start, 0);
        assert!(doc.blocks[0].src.end >= text.trim_end().len());
    }

    #[test]
    fn display_math_with_other_text_stays_in_paragraph() {
        let doc = parse("文 $$x$$ 文\n");
        assert_eq!(para_inlines(&doc.blocks[0]), &vec![t("文 "), math("x", true), t(" 文")]);
        // 数式が 2 つ並ぶ段落はブロックにしない
        let doc = parse("$$a$$ $$b$$\n");
        assert_eq!(para_inlines(&doc.blocks[0]), &vec![math("a", true), t(" "), math("b", true)]);
        // 行内の数式だけの段落もブロックにしない
        let doc = parse("$a$\n");
        assert_eq!(para_inlines(&doc.blocks[0]), &vec![math("a", false)]);
    }

    #[test]
    fn math_in_heading_list_and_table() {
        let doc = parse("# 式 $a$\n");
        assert_eq!(doc.blocks[0].kind, BlockKind::Heading { level: 1, inlines: vec![t("式 "), math("a", false)] });
        let doc = parse("- 項 $b$\n- $$c$$\n");
        let BlockKind::List { items, .. } = &doc.blocks[0].kind else { panic!() };
        assert_eq!(para_inlines(&items[0].blocks[0]), &vec![t("項 "), math("b", false)]);
        // tight なリストの項目の中の `$$...$$` だけの段落もブロックの数式
        assert_eq!(items[1].blocks[0].kind, BlockKind::Math { tex: "c".into() });
        let doc = parse("| a | b |\n|---|---|\n| $x$ | y |\n");
        let BlockKind::Table { rows, .. } = &doc.blocks[0].kind else { panic!() };
        assert_eq!(rows[0][0], vec![math("x", false)]);
    }

    #[test]
    fn math_not_in_code_or_escaped() {
        // コードスパン・コードブロックの中は数式にしない
        let doc = parse("`$x$` と ``$y$``\n\n```\n$$z$$\n```\n");
        let inl = para_inlines(&doc.blocks[0]);
        assert!(!inl.iter().any(|i| matches!(i, Inline::Math { .. })));
        assert_eq!(doc.blocks[1].kind, BlockKind::Code { lang: String::new(), text: "$$z$$\n".into() });
        // `\$` は $ そのもの。金額の `$5 と $10` も数式にしない
        let doc = parse("\\$a\\$ と $5 と $10 です\n");
        let inl = para_inlines(&doc.blocks[0]);
        assert!(!inl.iter().any(|i| matches!(i, Inline::Math { .. })), "{inl:?}");
        let joined: String = inl.iter().filter_map(|i| if let Inline::Text { text, .. } = i { Some(text.as_str()) } else { None }).collect();
        assert_eq!(joined, "$a$ と $5 と $10 です");
    }

    #[test]
    fn math_in_image_alt_is_text() {
        let doc = parse("![式 $x$](a.png)\n");
        assert_eq!(
            para_inlines(&doc.blocks[0]),
            &vec![Inline::Image { url: "a.png".into(), alt: "式 x".into(), title: String::new(), style: st() }]
        );
    }

    #[test]
    fn task_marker_in_loose_list() {
        // 空行で区切ったリストでは、チェックボックスの印が段落の中に来る
        let text = "- a

- b

- [ ] c
- [x] d
";
        let doc = parse(text);
        assert_eq!(doc.blocks.len(), 1);
        let BlockKind::List { items, .. } = &doc.blocks[0].kind else { panic!() };
        let tasks: Vec<_> = items.iter().map(|i| i.task).collect();
        assert_eq!(tasks, vec![None, None, Some(false), Some(true)]);
        assert_eq!(para_inlines(&items[2].blocks[0]), &vec![t("c")]);
        // loose なタスクリストだけでも同じ
        let doc = parse("- [x] a

- [ ] b
");
        let BlockKind::List { items, .. } = &doc.blocks[0].kind else { panic!() };
        assert_eq!(items.iter().map(|i| i.task).collect::<Vec<_>>(), vec![Some(true), Some(false)]);
    }

    #[test]
    fn html_style_tags_become_styles() {
        let doc = parse("の<b>「文字」</b>と<I>斜</I><del>消</del><span>x</span>

<b>閉じ忘れ

次
");
        let BlockKind::Paragraph { inlines } = &doc.blocks[0].kind else { panic!() };
        let bold = Style { strong: true, ..st() };
        let emph = Style { emph: true, ..st() };
        let strike = Style { strike: true, ..st() };
        assert_eq!(inlines[0], t("の"));
        assert_eq!(inlines[1], ts("「文字」", bold));
        assert_eq!(inlines[2], t("と"));
        assert_eq!(inlines[3], ts("斜", emph));
        assert_eq!(inlines[4], ts("消", strike));
        assert_eq!(inlines[5], Inline::Html("<span>".into()));
        // 閉じ忘れは次の段落へ漏れない
        let BlockKind::Paragraph { inlines } = &doc.blocks[2].kind else { panic!() };
        assert_eq!(inlines, &vec![t("次")]);
    }
}
