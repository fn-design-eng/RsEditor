//! Markdown のソース (編集画面) の色分け。
//!
//! 文字の色だけを変える (字体・大きさは変えない) ので、カーソル位置や行の高さは変わらない。
//!
//! 設計:
//! - `analyze` は、pulldown-cmark の解析結果から、原文のバイト範囲ごとの種類 (`Kind`) を求める
//!   純粋な関数。結果は昇順で重ならず、必ず文字の境界で区切る。色は付けない。
//! - 範囲は 1 バイトずつの種類の表に「外側の要素から順に」塗って求める。内側の要素が後から
//!   外側を上書きするので、見出しの中の強調・引用の中のコードなどが自然に重なる。
//! - コードブロックの中身は `analyze` では 1 種類 (`Kind::CodeBlock`) にして、範囲 (`CodeBlock`)
//!   を別に返す。`colorize` が syntect の色を原文の範囲へ写す (読み込み前・未知の言語は単色)。

use std::ops::Range;

use eframe::egui::{Color32, FontId, Visuals};
use pulldown_cmark::{CodeBlockKind, Event, Options, Tag, TagEnd};

use super::highlight::Highlighter;

/// これより大きい本文は色分けしない (毎フレームのレイアウトが重くなるのを避ける)
pub const MAX_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// 色なし (`analyze` の結果には出てこない)
    Plain,
    /// 見出しの `#` (と閉じの `#`・setext の下線)
    HeadingMarker,
    HeadingText,
    Strong,
    Emph,
    Strike,
    /// 記号 (`*` `_` `~~` `` ` `` `>`、リストの印、表の `|` と区切り行、水平線、`[` `]` `(` `)`)
    Marker,
    LinkText,
    LinkUrl,
    InlineCode,
    /// 数式 (`$...$`・`$$...$$`。区切りの `$` も含む。中身は LaTeX のまま)
    Math,
    /// ``` の行
    CodeFence,
    /// コードブロックの中身
    CodeBlock,
    /// 引用の文字
    Quote,
    Html,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub range: Range<usize>,
    pub kind: Kind,
}

/// 囲いのあるコードブロックの中身。`chunks` は原文のバイト範囲 (行ごと。引用・リストの
/// 記号やインデントは含まない)
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeBlock {
    /// 情報文字列 (```` ```rust ```` の `rust`)
    pub lang: String,
    pub chunks: Vec<Range<usize>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Analysis {
    pub spans: Vec<Span>,
    pub code_blocks: Vec<CodeBlock>,
}

fn paint(kinds: &mut [Kind], r: Range<usize>, kind: Kind) {
    let end = r.end.min(kinds.len());
    if r.start < end {
        for k in &mut kinds[r.start..end] {
            *k = kind;
        }
    }
}

/// 範囲の末尾の改行・空白を除く
fn trim_end_ws(text: &str, r: Range<usize>) -> Range<usize> {
    let b = text.as_bytes();
    let mut e = r.end.min(b.len());
    while e > r.start && matches!(b[e - 1], b'\n' | b'\r' | b' ' | b'\t') {
        e -= 1;
    }
    r.start..e
}

/// 範囲の先頭の空白を除く
fn trim_start_ws(text: &str, r: Range<usize>) -> Range<usize> {
    let b = text.as_bytes();
    let mut s = r.start;
    while s < r.end && matches!(b[s], b' ' | b'\t') {
        s += 1;
    }
    s..r.end
}

/// 範囲を行ごとに分ける (行の範囲に改行は含まない)
fn lines_of(text: &str, r: Range<usize>) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut pos = r.start;
    while pos < r.end {
        let end = text[pos..r.end].find('\n').map_or(r.end, |p| pos + p);
        let mut e = end;
        if e > pos && text.as_bytes()[e - 1] == b'\r' {
            e -= 1;
        }
        out.push(pos..e);
        pos = end + 1;
    }
    out
}

/// 先頭から同じ文字が続く長さ (最大 `max`)
fn run_len(text: &str, at: usize, ch: u8, max: usize) -> usize {
    text.as_bytes()[at..].iter().take(max).take_while(|&&c| c == ch).count()
}

/// 本文を解析して、色を付ける範囲の一覧を返す。大きすぎる本文は空にする
pub fn analyze(text: &str) -> Analysis {
    if text.is_empty() || text.len() > MAX_BYTES {
        return Analysis::default();
    }
    let opts = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_MATH;
    let src = super::events::MdSource::new(text, opts);
    let events: Vec<(Event, Range<usize>)> = src.events().collect();
    let mut kinds = vec![Kind::Plain; text.len()];
    let mut code_blocks = Vec::new();
    let mut in_heading = false;
    let mut link_depth = 0usize;

    for (i, (ev, range)) in events.iter().enumerate() {
        let range = range.clone();
        match ev {
            Event::Start(tag) => match tag {
                Tag::Heading { .. } => {
                    in_heading = true;
                    paint_heading(text, &mut kinds, range);
                }
                Tag::BlockQuote(_) => {
                    paint(&mut kinds, trim_end_ws(text, range.clone()), Kind::Quote);
                    for line in lines_of(text, range) {
                        let mut p = line.start;
                        loop {
                            while p < line.end && matches!(text.as_bytes()[p], b' ' | b'\t') {
                                p += 1;
                            }
                            if p < line.end && text.as_bytes()[p] == b'>' {
                                paint(&mut kinds, p..p + 1, Kind::Marker);
                                p += 1;
                            } else {
                                break;
                            }
                        }
                    }
                }
                Tag::Item => {
                    let r = trim_start_ws(text, range);
                    let b = text.as_bytes();
                    let mut e = r.start;
                    while e < r.end && e - r.start < 12 && !matches!(b[e], b' ' | b'\t' | b'\r' | b'\n') {
                        e += 1;
                    }
                    let first = b.get(r.start).copied().unwrap_or(b' ');
                    if matches!(first, b'-' | b'*' | b'+') || first.is_ascii_digit() {
                        paint(&mut kinds, r.start..e, Kind::Marker);
                    }
                }
                Tag::Table(_) => {
                    for (n, line) in lines_of(text, range).into_iter().enumerate() {
                        if n == 1 {
                            paint(&mut kinds, trim_end_ws(text, line), Kind::Marker);
                            continue;
                        }
                        for p in line.clone() {
                            if text.as_bytes()[p] == b'|' && (p == line.start || text.as_bytes()[p - 1] != b'\\') {
                                paint(&mut kinds, p..p + 1, Kind::Marker);
                            }
                        }
                    }
                }
                Tag::Emphasis => paint_pair(text, &mut kinds, range, Kind::Emph, 1, !in_heading && link_depth == 0),
                Tag::Strong => paint_pair(text, &mut kinds, range, Kind::Strong, 2, !in_heading && link_depth == 0),
                Tag::Strikethrough => {
                    let n = run_len(text, range.start, b'~', 2).max(1);
                    paint_pair(text, &mut kinds, range, Kind::Strike, n, !in_heading && link_depth == 0)
                }
                Tag::Link { .. } | Tag::Image { .. } => {
                    link_depth += 1;
                    paint_link(text, &mut kinds, &events, i, range);
                }
                Tag::CodeBlock(kind) => {
                    if let Some(cb) = paint_code_block(text, &mut kinds, &events, i, range, kind) {
                        code_blocks.push(cb);
                    }
                }
                _ => {}
            },
            Event::End(end) => match end {
                TagEnd::Heading(_) => in_heading = false,
                TagEnd::Link | TagEnd::Image => link_depth = link_depth.saturating_sub(1),
                _ => {}
            },
            Event::Code(_) => {
                let n = run_len(text, range.start, b'`', usize::MAX);
                paint(&mut kinds, range.clone(), Kind::InlineCode);
                if range.len() >= 2 * n {
                    paint(&mut kinds, range.start..range.start + n, Kind::Marker);
                    paint(&mut kinds, range.end - n..range.end, Kind::Marker);
                }
            }
            // 数式は、区切りの `$` も含めて 1 色 (コードブロック・コードスパンの中では、パーサーが数式にしない)
            Event::InlineMath(_) | Event::DisplayMath(_) => paint(&mut kinds, range, Kind::Math),
            Event::Html(_) | Event::InlineHtml(_) => {
                paint(&mut kinds, trim_end_ws(text, range), Kind::Html);
            }
            Event::Rule => paint(&mut kinds, trim_end_ws(text, range), Kind::Marker),
            Event::TaskListMarker(_) => paint(&mut kinds, range, Kind::Marker),
            _ => {}
        }
    }

    // 1 バイトずつの種類の表を、同じ種類が続く範囲にまとめる
    let mut spans: Vec<Span> = Vec::new();
    let mut i = 0;
    while i < kinds.len() {
        let k = kinds[i];
        let mut j = i + 1;
        while j < kinds.len() && kinds[j] == k {
            j += 1;
        }
        if k != Kind::Plain {
            spans.push(Span { range: i..j, kind: k });
        }
        i = j;
    }
    Analysis { spans, code_blocks }
}

/// 強調・取り消し線: 範囲全体を `kind`、両端の記号 (`n` バイト) を `Marker` にする。
/// `body` が偽なら、文字は塗らない (見出し・リンクの色を保つ)
fn paint_pair(text: &str, kinds: &mut [Kind], r: Range<usize>, kind: Kind, n: usize, body: bool) {
    if body {
        paint(kinds, r.clone(), kind);
    }
    if r.len() >= 2 * n {
        paint(kinds, r.start..r.start + n, Kind::Marker);
        paint(kinds, r.end - n..r.end, Kind::Marker);
    }
    let _ = text;
}

fn paint_heading(text: &str, kinds: &mut [Kind], range: Range<usize>) {
    let r = trim_end_ws(text, trim_start_ws(text, range));
    if r.is_empty() {
        return;
    }
    let b = text.as_bytes();
    if b[r.start] == b'#' {
        // ATX: 先頭の # と、閉じの # (前に空白があるときだけ)
        paint(kinds, r.clone(), Kind::HeadingText);
        let n = run_len(text, r.start, b'#', 6);
        paint(kinds, r.start..r.start + n, Kind::HeadingMarker);
        let mut e = r.end;
        while e > r.start + n && b[e - 1] == b'#' {
            e -= 1;
        }
        if e < r.end && e > r.start + n && matches!(b[e - 1], b' ' | b'\t') {
            paint(kinds, e..r.end, Kind::HeadingMarker);
        }
    } else {
        // setext: 最後の行 (=== / ---) が下線
        match text[r.clone()].rfind('\n') {
            Some(p) => {
                let split = r.start + p;
                paint(kinds, r.start..split, Kind::HeadingText);
                paint(kinds, split + 1..r.end, Kind::HeadingMarker);
            }
            None => paint(kinds, r, Kind::HeadingText),
        }
    }
}

/// リンク・画像: 全体を `LinkUrl`、文字の部分を `LinkText`、`[` `]` `(` `)` を `Marker` にする
fn paint_link(text: &str, kinds: &mut [Kind], events: &[(Event, Range<usize>)], at: usize, r: Range<usize>) {
    let mut depth = 0usize;
    let (mut lo, mut hi) = (usize::MAX, 0usize);
    for (ev, er) in &events[at + 1..] {
        match ev {
            Event::Start(_) => depth += 1,
            Event::End(_) if depth == 0 => break,
            Event::End(_) => depth -= 1,
            _ => {}
        }
        if !matches!(ev, Event::End(_)) {
            lo = lo.min(er.start);
            hi = hi.max(er.end);
        }
    }
    let b = text.as_bytes();
    paint(kinds, r.clone(), Kind::LinkUrl);
    if lo < hi && lo >= r.start && hi <= r.end {
        paint(kinds, lo..hi, Kind::LinkText);
        // 文字の前の `[` `![` `<`
        for p in r.start..lo {
            if matches!(b[p], b'[' | b'!' | b'<') {
                paint(kinds, p..p + 1, Kind::Marker);
            }
        }
        // 文字の後の `]`、`(` と終わりの `)` (参照リンクの `[ref]` は URL の色のまま)
        if hi < r.end && matches!(b[hi], b']' | b'>') {
            paint(kinds, hi..hi + 1, Kind::Marker);
            if hi + 1 < r.end && b[hi + 1] == b'(' {
                paint(kinds, hi + 1..hi + 2, Kind::Marker);
                if b[r.end - 1] == b')' {
                    paint(kinds, r.end - 1..r.end, Kind::Marker);
                }
            }
        }
    }
}

/// コードブロック。囲い付きなら ``` の行を `CodeFence`、中身を `CodeBlock` にする
fn paint_code_block(
    text: &str,
    kinds: &mut [Kind],
    events: &[(Event, Range<usize>)],
    at: usize,
    r: Range<usize>,
    kind: &CodeBlockKind,
) -> Option<CodeBlock> {
    let mut chunks = Vec::new();
    for (ev, er) in &events[at + 1..] {
        match ev {
            Event::End(TagEnd::CodeBlock) => break,
            Event::Text(_) => chunks.push(er.clone()),
            _ => {}
        }
    }
    for c in &chunks {
        paint(kinds, c.clone(), Kind::CodeBlock);
    }
    let CodeBlockKind::Fenced(info) = kind else {
        return None;
    };
    let b = text.as_bytes();
    let first_line_end = text[r.clone()].find('\n').map_or(r.end, |p| r.start + p);
    paint(kinds, trim_end_ws(text, r.start..first_line_end), Kind::CodeFence);
    let after = chunks.last().map_or((first_line_end + 1).min(r.end), |c| c.end);
    if let Some(p) = (after..r.end).find(|&p| matches!(b[p], b'`' | b'~')) {
        paint(kinds, trim_end_ws(text, p..r.end), Kind::CodeFence);
    }
    let lang = info.split_whitespace().next().unwrap_or("").to_string();
    Some(CodeBlock { lang, chunks })
}

/// 色の一式 (ダーク/ライトで変える)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub dark: bool,
    pub hyperlink: Color32,
    pub weak: Color32,
    pub strong: Color32,
    /// 本文の文字色 (コードブロックの中で、色分けが色を付けない字に使う。プレビューと同じ)
    pub text: Color32,
}

impl Palette {
    pub fn from_visuals(v: &Visuals) -> Self {
        Palette {
            dark: v.dark_mode,
            hyperlink: v.hyperlink_color,
            weak: v.weak_text_color(),
            strong: v.strong_text_color(),
            text: v.text_color(),
        }
    }

    fn pick(&self, dark: (u8, u8, u8), light: (u8, u8, u8)) -> Color32 {
        let (r, g, b) = if self.dark { dark } else { light };
        Color32::from_rgb(r, g, b)
    }

    /// コードブロックの既定色 (色分けできないとき・色分けの既定の文字色)
    pub fn code_block(&self) -> Color32 {
        self.pick((214, 160, 120), (150, 70, 30))
    }

    pub fn color(&self, kind: Kind) -> Option<Color32> {
        Some(match kind {
            Kind::Plain => return None,
            Kind::HeadingText => self.pick((130, 180, 255), (0, 70, 160)),
            Kind::HeadingMarker => self.pick((85, 125, 185), (110, 140, 190)),
            Kind::Strong => self.strong,
            Kind::Emph => self.pick((205, 170, 240), (110, 50, 160)),
            Kind::Strike => self.pick((150, 150, 150), (130, 130, 130)),
            Kind::Marker => self.weak,
            Kind::LinkText => self.hyperlink,
            Kind::LinkUrl => self.hyperlink.gamma_multiply(0.65),
            Kind::InlineCode => self.pick((230, 150, 110), (170, 60, 20)),
            // コードと同じ系統の色 (少し黄色寄り)
            Kind::Math => self.pick((235, 175, 105), (160, 85, 10)),
            Kind::CodeFence => self.pick((110, 150, 120), (90, 130, 100)),
            Kind::CodeBlock => self.code_block(),
            Kind::Quote => self.pick((160, 175, 190), (90, 100, 115)),
            Kind::Html => self.pick((140, 140, 175), (110, 110, 140)),
        })
    }
}

/// 解析の結果に色を付ける。コードブロックは、色分けが読み込み済みで言語が分かれば
/// syntect の色 (文字色だけ)、そうでなければ単色。戻り値は昇順で重ならず、文字の境界で区切る
pub fn colorize(text: &str, a: &Analysis, pal: &Palette, hl: Option<&Highlighter>) -> Vec<(Range<usize>, Color32)> {
    // コードブロックの色分けの結果を、原文の範囲へ写す
    let mut overlay: Vec<(Range<usize>, Color32)> = Vec::new();
    if let Some(hl) = hl {
        for cb in &a.code_blocks {
            let mut code = String::new();
            let mut starts = Vec::with_capacity(cb.chunks.len());
            for c in &cb.chunks {
                starts.push(code.len());
                code.push_str(&text[c.clone()]);
            }
            let Some(job) = hl.highlight(&code, &cb.lang, pal.dark, FontId::monospace(14.0), pal.text)
            else {
                continue;
            };
            let mut ci = 0;
            for s in &job.sections {
                let (mut x, y) = (s.byte_range.start, s.byte_range.end);
                while x < y {
                    // x を含む塊を探す
                    while ci + 1 < cb.chunks.len() && starts[ci + 1] <= x {
                        ci += 1;
                    }
                    let chunk = &cb.chunks[ci];
                    let off = x - starts[ci];
                    let room = chunk.len().saturating_sub(off);
                    if room == 0 {
                        break;
                    }
                    let take = (y - x).min(room);
                    let src = chunk.start + off;
                    overlay.push((src..src + take, s.format.color));
                    x += take;
                }
                // 次の区間は、同じか後ろの塊から始まる
            }
        }
    }

    let code = pal.code_block();
    let mut out: Vec<(Range<usize>, Color32)> = Vec::new();
    let mut oi = 0;
    for sp in &a.spans {
        if sp.kind != Kind::CodeBlock {
            if let Some(c) = pal.color(sp.kind) {
                out.push((sp.range.clone(), c));
            }
            continue;
        }
        let mut pos = sp.range.start;
        while oi < overlay.len() && overlay[oi].0.start < sp.range.end {
            let (r, c) = (&overlay[oi].0, overlay[oi].1);
            if r.end <= pos {
                oi += 1;
                continue;
            }
            let (x, y) = (r.start.max(pos), r.end.min(sp.range.end));
            if x > pos {
                out.push((pos..x, code));
            }
            out.push((x..y, c));
            pos = y;
            if r.end <= sp.range.end {
                oi += 1;
            } else {
                break;
            }
        }
        if pos < sp.range.end {
            out.push((pos..sp.range.end, code));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::OnceLock;

    /// (原文の断片, 種類) の一覧
    fn parts(text: &str) -> Vec<(String, Kind)> {
        analyze(text)
            .spans
            .iter()
            .map(|s| (text[s.range.clone()].to_string(), s.kind))
            .collect()
    }

    fn has(text: &str, frag: &str, kind: Kind) -> bool {
        parts(text).iter().any(|(t, k)| t == frag && *k == kind)
    }

    fn kind_at(text: &str, at: usize) -> Kind {
        analyze(text)
            .spans
            .iter()
            .find(|s| s.range.contains(&at))
            .map_or(Kind::Plain, |s| s.kind)
    }

    /// 昇順・重なりなし・文字の境界・範囲内
    fn assert_valid(text: &str) {
        let a = analyze(text);
        let mut prev = 0;
        for s in &a.spans {
            assert!(s.range.start >= prev, "重なり {:?}", s);
            assert!(s.range.start < s.range.end);
            assert!(s.range.end <= text.len());
            assert!(text.is_char_boundary(s.range.start), "{:?} in {text:?}", s);
            assert!(text.is_char_boundary(s.range.end), "{:?} in {text:?}", s);
            prev = s.range.end;
        }
        for cb in &a.code_blocks {
            for c in &cb.chunks {
                assert!(c.end <= text.len() && text.is_char_boundary(c.start) && text.is_char_boundary(c.end));
            }
        }
    }

    #[test]
    fn 空の本文() {
        let a = analyze("");
        assert!(a.spans.is_empty() && a.code_blocks.is_empty());
        let pal = Palette { dark: true, hyperlink: Color32::BLUE, weak: Color32::GRAY, strong: Color32::WHITE, text: Color32::LIGHT_GRAY };
        assert!(colorize("", &a, &pal, None).is_empty());
    }

    #[test]
    fn 見出し() {
        let t = "# 見出し1\n\n## Title ##\n\nSetext\n======\n";
        assert!(has(t, "#", Kind::HeadingMarker));
        assert!(has(t, "# 見出し1", Kind::HeadingText) || has(t, " 見出し1", Kind::HeadingText));
        assert!(has(t, "Title", Kind::HeadingText) || has(t, " Title ", Kind::HeadingText));
        assert!(has(t, "Setext", Kind::HeadingText));
        assert!(has(t, "======", Kind::HeadingMarker));
        assert_valid(t);
        // C# の # は閉じの記号ではない
        assert_eq!(kind_at("# C#\n", 3), Kind::HeadingText);
    }

    #[test]
    fn 強調の記号は薄く文字は強調() {
        let t = "a **bold** and *em* and ~~del~~ z";
        assert!(has(t, "**", Kind::Marker));
        assert!(has(t, "bold", Kind::Strong));
        assert!(has(t, "em", Kind::Emph));
        assert!(has(t, "del", Kind::Strike));
        assert_eq!(kind_at(t, 0), Kind::Plain);
        // 記号は 2 つずつ
        assert_eq!(parts(t).iter().filter(|(s, k)| s == "**" && *k == Kind::Marker).count(), 2);
        assert_valid(t);
    }

    #[test]
    fn 見出しの中の強調は見出しの色を保つ() {
        let t = "# a **b** c\n";
        assert!(has(t, "**", Kind::Marker));
        assert_eq!(kind_at(t, t.find('b').unwrap()), Kind::HeadingText);
    }

    #[test]
    fn リンクの文字とurl() {
        let t = "see [日本語 *x*](http://example.com/a \"t\") end";
        assert!(has(t, "[", Kind::Marker));
        assert_eq!(kind_at(t, t.find("日").unwrap()), Kind::LinkText);
        assert_eq!(kind_at(t, t.find("http").unwrap()), Kind::LinkUrl);
        assert_eq!(kind_at(t, t.find('(').unwrap()), Kind::Marker);
        assert_eq!(kind_at(t, t.rfind(')').unwrap()), Kind::Marker);
        assert_eq!(kind_at(t, 0), Kind::Plain);
        assert_valid(t);
        // 画像
        let i = "![alt](a.png)";
        assert_eq!(kind_at(i, 0), Kind::Marker);
        assert_eq!(kind_at(i, 3), Kind::LinkText);
        assert_eq!(kind_at(i, 8), Kind::LinkUrl);
    }

    #[test]
    fn 行内コード() {
        let t = "x `code` y ``a`b``";
        assert!(has(t, "code", Kind::InlineCode));
        assert_eq!(kind_at(t, 2), Kind::Marker);
        assert!(has(t, "a`b", Kind::InlineCode));
        assert_valid(t);
    }

    #[test]
    fn 数式() {
        let t = "a $x^2$ b と $$\\frac{a}{b}$$ c\n";
        assert!(has(t, "$x^2$", Kind::Math));
        assert!(has(t, "$$\\frac{a}{b}$$", Kind::Math));
        assert_eq!(kind_at(t, 0), Kind::Plain);
        assert_eq!(kind_at(t, t.find(" b ").unwrap() + 1), Kind::Plain);
        assert_valid(t);
        // 複数行のブロックの数式
        let b = "前\n\n$$\n\\sum_{i=1}^n i\n$$\n\n後\n";
        assert!(has(b, "$$\n\\sum_{i=1}^n i\n$$", Kind::Math));
        assert_valid(b);
        // 見出し・リストの中でも数式
        let h = "# 式 $a+b$\n- 項 $c$\n";
        assert!(has(h, "$a+b$", Kind::Math));
        assert!(has(h, "$c$", Kind::Math));
        assert_valid(h);
    }

    #[test]
    fn コードの中と数式にならない書き方は数式の色にしない() {
        // コードスパン・コードブロックの中の $ は数式ではない
        let t = "`$x$` と ``a $y$ b``\n\n```\n$$z$$\n```\n";
        assert!(!analyze(t).spans.iter().any(|s| s.kind == Kind::Math));
        assert!(has(t, "$x$", Kind::InlineCode));
        // `\$` は $ そのもの、金額は数式にしない
        let u = "\\$a\\$ と $5 と $10 です\n";
        assert!(!analyze(u).spans.iter().any(|s| s.kind == Kind::Math), "{:?}", analyze(u).spans);
        assert_valid(t);
        assert_valid(u);
    }

    #[test]
    fn 囲い付きコードブロック() {
        let t = "```rust\nlet x = 1;\n```\n\n後";
        assert!(has(t, "```rust", Kind::CodeFence));
        assert!(has(t, "let x = 1;\n", Kind::CodeBlock));
        assert!(has(t, "```", Kind::CodeFence));
        let a = analyze(t);
        assert_eq!(a.code_blocks.len(), 1);
        assert_eq!(a.code_blocks[0].lang, "rust");
        assert_valid(t);
        // 閉じていない囲い
        assert_valid("```\nabc");
        assert!(has("```\nabc", "abc", Kind::CodeBlock));
    }

    #[test]
    fn インデントのコードブロックは囲いなし() {
        let t = "text\n\n    indented\n";
        let a = analyze(t);
        assert!(a.code_blocks.is_empty());
        assert!(a.spans.iter().any(|s| s.kind == Kind::CodeBlock));
        assert!(!a.spans.iter().any(|s| s.kind == Kind::CodeFence));
    }

    #[test]
    fn 表の縦線と区切り行() {
        let t = "| a | b |\n|---|:-:|\n| 1 | 2 |\n";
        let p = parts(t);
        assert_eq!(p.iter().filter(|(s, k)| s == "|" && *k == Kind::Marker).count(), 6, "{p:?}");
        assert!(has(t, "|---|:-:|", Kind::Marker));
        assert_valid(t);
    }

    #[test]
    fn 入れ子のリストと引用() {
        let t = "- a\n  - b\n1. c\n> q1\n> > q2 **s**\n- [ ] task\n";
        assert_eq!(kind_at(t, 0), Kind::Marker);
        assert_eq!(kind_at(t, t.find("- b").unwrap()), Kind::Marker);
        assert_eq!(kind_at(t, t.find("1.").unwrap()), Kind::Marker);
        assert_eq!(kind_at(t, t.find("q1").unwrap()), Kind::Quote);
        assert_eq!(kind_at(t, t.find("> q1").unwrap()), Kind::Marker);
        let q2 = t.find("q2").unwrap();
        assert_eq!(kind_at(t, q2), Kind::Quote);
        assert_eq!(kind_at(t, q2 - 2), Kind::Marker);
        assert_eq!(kind_at(t, q2 - 4), Kind::Marker);
        assert!(has(t, "s", Kind::Strong));
        assert!(has(t, "[ ]", Kind::Marker));
        assert_valid(t);
    }

    #[test]
    fn 水平線とhtml() {
        let t = "a\n\n---\n\n<div>x</div>\n\ntext <b>b</b>\n";
        assert!(has(t, "---", Kind::Marker));
        assert!(parts(t).iter().any(|(s, k)| s.contains("<div>") && *k == Kind::Html));
        assert!(has(t, "<b>", Kind::Html));
        assert_valid(t);
    }

    #[test]
    fn crlf() {
        let t = "# 見出し\r\n\r\n**太** と `c`\r\n\r\n```py\r\nx = 1\r\n```\r\n\r\n> 引用\r\n\r\n| a |\r\n|---|\r\n| 1 |\r\n";
        assert_valid(t);
        for s in analyze(t).spans {
            let frag = &t[s.range];
            assert!(!frag.ends_with('\r') || s.kind == Kind::CodeBlock, "{frag:?} {:?}", s.kind);
        }
        assert!(has(t, "太", Kind::Strong));
        assert!(has(t, "```py", Kind::CodeFence));
        assert!(has(t, "|---|", Kind::Marker));
    }

    #[test]
    fn 日本語と絵文字でも文字の境界() {
        for t in [
            "# あ\n\n**い**う*え*お `か` [き](く) ~~け~~\n\n> こ\n\n- さ\n\n```\nし😀\n```\n\n| 😀 | す |\n|---|---|\n| せ | そ |\n",
            "😀 **😀** [😀](😀)",
            "ａｂｃ\n===\n",
        ] {
            assert_valid(t);
        }
    }

    #[test]
    fn 大きすぎる本文は色分けしない() {
        let big = "a\n".repeat(MAX_BYTES / 2 + 1);
        assert!(analyze(&big).spans.is_empty());
    }

    fn hl() -> &'static Highlighter {
        static H: OnceLock<Highlighter> = OnceLock::new();
        H.get_or_init(Highlighter::load_sync)
    }

    #[test]
    fn コードブロックはsyntectの色を原文の範囲へ写す() {
        let pal = Palette { dark: true, hyperlink: Color32::BLUE, weak: Color32::GRAY, strong: Color32::WHITE, text: Color32::LIGHT_GRAY };
        let t = "> ```rust\n> fn main() { let s = \"日本\"; }\n> ```\n\n```rust\nlet y = 2;\n```\n";
        let a = analyze(t);
        assert_eq!(a.code_blocks.len(), 2);
        let with = colorize(t, &a, &pal, Some(hl()));
        let without = colorize(t, &a, &pal, None);
        // 昇順・重なりなし・文字の境界
        let mut prev = 0;
        for (r, _) in &with {
            assert!(r.start >= prev && r.start < r.end && r.end <= t.len());
            assert!(t.is_char_boundary(r.start) && t.is_char_boundary(r.end));
            prev = r.end;
        }
        let color = |v: &[(Range<usize>, Color32)], needle: &str| {
            let at = t.find(needle).unwrap();
            v.iter().find(|(r, _)| r.contains(&at)).map(|(_, c)| *c)
        };
        assert_ne!(color(&with, "fn"), color(&with, "\"日本\""), "キーワードと文字列で色が違う");
        assert_eq!(color(&without, "fn"), Some(pal.code_block()), "読み込み前は単色");
        assert_eq!(color(&without, "fn"), color(&without, "\"日本\""));
        // コードの外 (記号) は変わらない
        assert_eq!(color(&with, "```rust"), color(&without, "```rust"));
    }

    #[test]
    fn 未知の言語は単色() {
        let pal = Palette { dark: false, hyperlink: Color32::BLUE, weak: Color32::GRAY, strong: Color32::BLACK, text: Color32::DARK_GRAY };
        let t = "```nosuch\nabc def\n```\n";
        let v = colorize(t, &analyze(t), &pal, Some(hl()));
        let at = t.find("abc").unwrap();
        let c = v.iter().find(|(r, _)| r.contains(&at)).map(|(_, c)| *c);
        assert_eq!(c, Some(pal.code_block()));
    }

    #[test]
    fn 色はダークとライトで違う() {
        let d = Palette { dark: true, hyperlink: Color32::BLUE, weak: Color32::GRAY, strong: Color32::WHITE, text: Color32::LIGHT_GRAY };
        let l = Palette { dark: false, ..d };
        for k in [Kind::HeadingText, Kind::Emph, Kind::InlineCode, Kind::Math, Kind::Quote] {
            assert_ne!(d.color(k), l.color(k));
        }
        assert_eq!(d.color(Kind::Plain), None);
    }
}
