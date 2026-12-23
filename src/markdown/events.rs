//! 原文から pulldown-cmark のイベントを取り出す入口。
//!
//! CommonMark では、中身の無い項目は段落を中断できない。項目のすぐ下に 1 段深い空の項目を作ると
//! (`- aaa` の次の行が `  - `)、文字を打つまで、`-` は上の行を見出しにする下線、`*`・`+`・`1.` は
//! 上の項目の続きの文字と読まれてしまう。ここでは、印の後ろに空白がある行に限り、空の子の項目として読む。
//! そのために、解析の間だけ印の後ろに見えない目印を置き、位置は原文のものに戻して渡す。

use std::borrow::Cow;
use std::ops::Range;

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

/// 目印。中身の無い見出しで、段落を中断でき、次の行を取り込まない
const MARK: char = '#';

/// 印の位置を行の頭から数える長さの上限 (深い入れ子が 1 行に並ぶ本文で、行を何度も読み直さないため)
const MAX_LEAD: usize = 1024;

/// 目印を外してやり直す回数の上限。超えたら原文のまま読む
const MAX_RETRY: usize = 8;

/// 事前の走査で見つけたもの
#[derive(Default)]
struct Found {
    /// 空の子の項目として読む行 (昇順)
    children: Vec<Child>,
    /// 原文のままで見出し・コード・HTML・表になっている所 (昇順)
    blocks: Vec<Landmark>,
    /// リンクの定義の範囲 (昇順)
    defs: Vec<Range<usize>>,
}

struct Child {
    /// 目印を置く位置
    after: usize,
}

/// 目印を置いても変わってはいけないブロック
struct Landmark {
    start: usize,
    /// 終わり (見出しは 0。末尾の空白の数え方が変わるので比べない)
    end: usize,
    kind: Kept,
    /// 空の子の項目の印が下線になっているとき、その目印の位置
    under: Option<usize>,
}

/// 解析する原文 (要る所にだけ目印を置いたもの)
pub(crate) struct MdSource<'a> {
    text: Cow<'a, str>,
    /// 目印の位置 (目印を置いた後の本文でのバイト位置。昇順)
    marks: Vec<usize>,
    opts: Options,
}

impl<'a> MdSource<'a> {
    pub(crate) fn new(text: &'a str, opts: Options) -> Self {
        let mut found = empty_children(text, opts);
        // 目印で後ろの読まれ方まで変わる (HTML のブロックが始まるなど) ときは、その原因の目印を外す
        for _ in 0..MAX_RETRY {
            if found.children.is_empty() {
                break;
            }
            let src = Self::with_marks(text, opts, &found.children);
            let Some(i) = src.side_effect(&found) else { return src };
            found.children.remove(i);
        }
        MdSource { text: Cow::Borrowed(text), marks: Vec::new(), opts }
    }

    fn with_marks(text: &str, opts: Options, children: &[Child]) -> Self {
        let mut out = String::with_capacity(text.len() + children.len());
        let mut marks = Vec::with_capacity(children.len());
        let mut from = 0;
        for c in children {
            out.push_str(&text[from..c.after]);
            marks.push(out.len());
            out.push(MARK);
            from = c.after;
        }
        out.push_str(&text[from..]);
        MdSource { text: Cow::Owned(out), marks, opts }
    }

    /// 目印がすべて空の見出しとして読まれ、ほかの見出し・コード・HTML・表・リンクの定義が元のままなら `None`。
    /// 違っていれば、最初に違う所の前の (無ければ、そこの) 目印の番号
    fn side_effect(&self, found: &Found) -> Option<usize> {
        let mut kept = found.blocks.iter().filter(|h| {
            let i = found.children.binary_search_by_key(&h.under, |c| Some(c.after));
            h.under.is_none() || i.is_err()
        });
        let cause = |at: usize| Some(self.marks.partition_point(|&m| m < at).saturating_sub(1));
        let mut next = 0;
        let parser = self.parser();
        let defs = def_ranges(&parser, |at| self.original(at));
        if defs != found.defs {
            // 最初に違う定義 (増えたか、無くなったか) の前の目印
            let i = defs.iter().zip(&found.defs).take_while(|(a, b)| a == b).count();
            let at = [defs.get(i), found.defs.get(i)].into_iter().flatten().map(|r| r.start).min()?;
            return Some(found.children.partition_point(|c| c.after <= at).saturating_sub(1));
        }
        for (ev, r) in parser.into_offset_iter() {
            let Some(kind) = kept_kind(&ev) else { continue };
            if self.marks.get(next).is_some_and(|&m| m <= r.start) {
                if self.marks[next] != r.start || !matches!(kind, Kept::Heading(_)) {
                    return cause(self.marks[next]);
                }
                next += 1;
                continue;
            }
            let start = self.original(r.start);
            match kept.next() {
                Some(h) if h.start == start && h.kind == kind && h.end == kept_end(kind, self.original(r.end)) => {}
                Some(h) => {
                    let first = h.start.min(start);
                    return Some(found.children.partition_point(|c| c.after <= first).saturating_sub(1));
                }
                None => return cause(r.start),
            }
        }
        if let Some(&m) = self.marks.get(next) {
            return cause(m);
        }
        kept.next().map(|h| found.children.partition_point(|c| c.after <= h.start).saturating_sub(1))
    }

    /// `start` に印がある項目が、CommonMark では項目にならない空の子の項目か
    pub(crate) fn only_here(&self, start: usize) -> bool {
        self.marks.iter().any(|&m| {
            let at = self.original(m);
            let b = &self.text.as_bytes()[..m];
            // 印の後ろの空白 1 つの後ろに目印がある
            let len = if matches!(b.get(m.wrapping_sub(2)), Some(b'.' | b')')) { 3 } else { 2 };
            at == start + len
        })
    }

    pub(crate) fn parser(&self) -> Parser<'_> {
        Parser::new_ext(&self.text, self.opts)
    }

    /// 解析した本文での位置を、原文の位置に直す
    pub(crate) fn original(&self, at: usize) -> usize {
        at - self.marks.partition_point(|&m| m < at)
    }

    /// イベントと原文の範囲 (目印の分は除く)
    pub(crate) fn events(&self) -> impl Iterator<Item = (Event<'_>, Range<usize>)> {
        self.parser().into_offset_iter().filter_map(|(ev, r)| {
            if self.marks.is_empty() {
                return Some((ev, r));
            }
            let heading = matches!(ev, Event::Start(Tag::Heading { .. }) | Event::End(TagEnd::Heading(_)));
            if heading && self.marks.binary_search(&r.start).is_ok() {
                return None;
            }
            Some((ev, self.original(r.start)..self.original(r.end)))
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kept {
    Heading(u8),
    Code,
    Html,
    Table,
}

fn kept_kind(ev: &Event) -> Option<Kept> {
    match ev {
        Event::Start(Tag::Heading { level, .. }) => Some(Kept::Heading(*level as u8)),
        Event::Start(Tag::CodeBlock(_)) => Some(Kept::Code),
        Event::Start(Tag::HtmlBlock) => Some(Kept::Html),
        Event::Start(Tag::Table(_)) => Some(Kept::Table),
        _ => None,
    }
}

/// リンクの定義の範囲 (昇順)
fn def_ranges(parser: &Parser<'_>, at: impl Fn(usize) -> usize) -> Vec<Range<usize>> {
    let mut v: Vec<_> = parser.reference_definitions().iter().map(|(_, d)| at(d.span.start)..at(d.span.end)).collect();
    v.sort_unstable_by_key(|r| (r.start, r.end));
    v
}

fn kept_end(kind: Kept, end: usize) -> usize {
    if matches!(kind, Kept::Heading(_)) { 0 } else { end }
}

/// 印だけの行の候補
struct Candidate {
    /// 印の位置
    marker: usize,
    /// 目印を置く位置 (印の後ろの空白 1 つの後ろ)
    after: usize,
    /// 行の頭の `>` の数
    quotes: usize,
    /// 印の桁
    column: usize,
}

/// 行の頭からの桁 (タブは 4 桁ごと)
fn column_after(col: usize, b: u8) -> usize {
    if b == b'\t' { col / 4 * 4 + 4 } else { col + 1 }
}

/// リストの印の長さ。番号は、段落を中断できる 1 だけ
fn marker_len(b: &[u8]) -> Option<usize> {
    match b {
        [b'-' | b'*' | b'+', ..] => Some(1),
        [b'1', b'.' | b')', ..] => Some(2),
        _ => None,
    }
}

/// 字下げか引用の後ろに、印と空白だけがある行 (上の行が空の行なら、今の読み方で空の項目になるので除く)
fn candidates(text: &str) -> impl Iterator<Item = Candidate> + '_ {
    let mut next = 0;
    let mut above = false;
    text.split_inclusive('\n').filter_map(move |line| {
        let start = next;
        next += line.len();
        let b = line.trim_end_matches(['\r', '\n']).as_bytes();
        let (mut i, mut quotes, mut column) = (0, 0, 0);
        while i < b.len() && i < MAX_LEAD && matches!(b[i], b' ' | b'\t' | b'>') {
            quotes += usize::from(b[i] == b'>');
            column = column_after(column, b[i]);
            i += 1;
        }
        let below_text = std::mem::replace(&mut above, i < b.len());
        if !below_text || i == 0 {
            return None;
        }
        let n = marker_len(&b[i..])?;
        let rest = &b[i + n..];
        let empty = !rest.is_empty() && rest.iter().all(|c| matches!(c, b' ' | b'\t'));
        empty.then_some(Candidate { marker: start + i, after: start + i + n + 1, quotes, column })
    })
}

/// 目印を置くための走査に要るメモリの、多めの見積もり (候補が無ければ 0)
pub(crate) fn extra_cost(text: &str) -> usize {
    match candidates(text).count() {
        0 => 0,
        n => {
            // ほかの見出しなどの控えは、多くても 1 行に 1 つほど
            let lines = text.bytes().filter(|&b| b == b'\n').count();
            text.len().saturating_mul(3).saturating_add(n.saturating_mul(384)).saturating_add(lines.saturating_mul(128))
        }
    }
}

/// `at` にある項目の、本文の始まりの桁
fn content_column(text: &str, at: usize) -> Option<usize> {
    let b = text.as_bytes();
    let from = at.saturating_sub(MAX_LEAD);
    let line = match b[from..at].iter().rposition(|&c| c == b'\n') {
        Some(p) => from + p + 1,
        None if from == 0 => 0,
        None => return None,
    };
    // 印の前には全角の文字は来ない (引用・字下げ・外側の項目の印だけ)
    let mut col = b[line..at].iter().fold(0, |c, &x| column_after(c, x));
    let mut i = at;
    while matches!(b.get(i), Some(b' ' | b'\t')) {
        col = column_after(col, b[i]);
        i += 1;
    }
    while b.get(i).is_some_and(|c| c.is_ascii_digit()) {
        col += 1;
        i += 1;
    }
    let end = col + 1;
    let mut text_col = end;
    i += 1;
    while text_col <= end + 4 && matches!(b.get(i), Some(b' ' | b'\t')) {
        text_col = column_after(text_col, b[i]);
        i += 1;
    }
    let blank = matches!(b.get(i), None | Some(b'\r' | b'\n'));
    // 空の項目と、5 桁以上空けた (字下げのコードで始まる) 項目は、印の 1 つ後ろから
    Some(if blank || text_col > end + 4 { end + 1 } else { text_col })
}

/// 空の子の項目として読む行と、原文のままのブロックを探す
fn empty_children(text: &str, opts: Options) -> Found {
    let cands: Vec<Candidate> = candidates(text).collect();
    let mut found = Found::default();
    if cands.is_empty() {
        return found;
    }
    /// いま中にいるブロック
    enum In {
        Item(usize),
        Quote,
        Other,
    }
    let mut stack: Vec<In> = Vec::new();
    let mut quotes = 0;
    let parser = Parser::new_ext(text, opts);
    found.defs = def_ranges(&parser, |at| at);
    for (ev, r) in parser.into_offset_iter() {
        let kind = kept_kind(&ev);
        if let Some(kind) = kind.filter(|k| !matches!(k, Kept::Heading(_))) {
            found.blocks.push(Landmark { start: r.start, end: kept_end(kind, r.end), kind, under: None });
        }
        match ev {
            Event::Start(Tag::Item) => stack.push(In::Item(r.start)),
            Event::Start(Tag::BlockQuote(_)) => {
                quotes += 1;
                stack.push(In::Quote);
            }
            Event::Start(Tag::Heading { level, .. }) => {
                let mut mark = None;
                // 項目の本文が、`-` 1 つの下線で見出しになったもの
                if matches!(stack.last(), Some(In::Item(_))) {
                    let i = cands.partition_point(|c| c.marker < r.end);
                    if let Some(c) = i.checked_sub(1).map(|i| &cands[i]) {
                        let under = c.marker > r.start && text.as_bytes()[c.marker] == b'-';
                        if under && text[c.after..r.end.max(c.after)].trim().is_empty() {
                            mark = Some(c.after);
                            found.children.push(Child { after: c.after });
                        }
                    }
                }
                found.blocks.push(Landmark { start: r.start, end: 0, kind: Kept::Heading(level as u8), under: mark });
                stack.push(In::Other);
            }
            Event::Start(Tag::Table(_) | Tag::CodeBlock(_) | Tag::HtmlBlock | Tag::FootnoteDefinition(_)) => stack.push(In::Other),
            Event::End(TagEnd::BlockQuote(_)) => {
                quotes -= 1;
                stack.pop();
            }
            Event::End(
                TagEnd::Item | TagEnd::Heading(_) | TagEnd::Table | TagEnd::CodeBlock | TagEnd::HtmlBlock | TagEnd::FootnoteDefinition,
            ) => {
                stack.pop();
            }
            Event::Text(_) => {
                // 項目の本文の続きの文字になったもの。項目の本文の位置 (3 桁までの字下げ) にあるときだけ
                let Some(In::Item(item)) = stack.last() else { continue };
                let Ok(i) = cands.binary_search_by_key(&r.start, |c| c.marker) else { continue };
                let c = &cands[i];
                if c.quotes == quotes && content_column(text, *item).is_some_and(|col| (col..col + 4).contains(&c.column)) {
                    found.children.push(Child { after: c.after });
                }
            }
            _ => {}
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::super::{parse::parse, Block, BlockKind};
    use super::*;

    /// 構造だけを短い文字にする (見出し H・段落 P・リスト L・引用 Q)
    fn shape(blocks: &[Block]) -> String {
        blocks
            .iter()
            .map(|b| match &b.kind {
                BlockKind::Heading { level, .. } => format!("H{level}"),
                BlockKind::Paragraph { .. } => "P".into(),
                BlockKind::Quote { blocks } => format!("Q({})", shape(blocks)),
                BlockKind::List { items, .. } => {
                    format!("L({})", items.iter().map(|i| shape(&i.blocks)).collect::<Vec<_>>().join(","))
                }
                _ => "?".into(),
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn sh(t: &str) -> String {
        shape(&parse(t).blocks)
    }

    #[test]
    fn empty_child_keeps_the_parent_item() {
        for (t, want) in [
            ("- aaa\n  - ", "L(P L())"),
            ("- aaa\n  - \n", "L(P L())"),
            ("- aaa\n  - \n- b\n", "L(P L(),P)"),
            ("* aaa\n  * ", "L(P L())"),
            ("+ aaa\n  + ", "L(P L())"),
            ("1. aaa\n   1. ", "L(P L())"),
            ("10) aaa\n    1) ", "L(P L())"),
            ("- a\n  - b\n    - ", "L(P L(P L()))"),
            ("- a\n  - b\n    - \n  - c\n- d", "L(P L(P L(),P),P)"),
            ("> - aaa\n>   - ", "Q(L(P L()))"),
            (">- aaa\n>   - ", "Q(L(P L()))"),
            ("> > 1. aaa\n> >    1. ", "Q(Q(L(P L())))"),
            ("- aaa\n  bbb\n  - ", "L(P L())"),
            ("- あいう\n  - \n  続き", "L(P L() P)"),
            ("- [ ] aaa\n  - [ ] ", "L(P L())"),
            ("-   aaa\n    - ", "L(P L())"),
            ("-\taaa\n\t- ", "L(P L())"),
            ("- x\n\n  aaa\n  - ", "L(P P L())"),
        ] {
            assert_eq!(sh(t), want, "{t:?}");
            let crlf = t.replace('\n', "\r\n");
            assert_eq!(sh(&crlf), want, "{crlf:?}");
        }
    }

    /// 利用者が書いた見出しと、ふつうの文字は変えない
    #[test]
    fn written_setext_headings_stay() {
        for (t, want) in [
            ("aaa\n- ", "H2"),
            ("aaa\n-", "H2"),
            ("aaa\n  - ", "H2"),
            ("aaa\n---", "H2"),
            ("aaa\n===", "H1"),
            ("> aaa\n> - ", "Q(H2)"),
            ("- aaa\n  ---", "L(H2)"),
            ("- aaa\n  --- ", "L(H2)"),
            ("- aaa\n  ===", "L(H1)"),
            ("- aaa\n  -- ", "L(H2)"),
            ("- aaa\n  -", "L(H2)"),
            ("- > aaa\n  > - ", "L(Q(H2))"),
            ("aaa\n  * ", "P"),
            ("- aaa\n  2. ", "L(P)"),
            ("- aaa\n      * ", "L(P)"),
            ("> - aaa\n    * ", "Q(L(P))"),
            ("- # aaa\n  - ", "L(H1 L())"),
        ] {
            assert_eq!(MdSource::new(t, Options::empty()).marks, Vec::<usize>::new(), "{t:?}");
            assert_eq!(sh(t), want, "{t:?}");
        }
    }

    #[test]
    fn code_is_untouched() {
        for t in ["```\n- a\n  - \n```", "- ```\n  - a\n    - \n  ```", "- `x\n  * \n  y`", "    - a\n      - "] {
            assert!(MdSource::new(t, Options::empty()).marks.is_empty(), "{t:?}");
        }
    }

    /// 範囲は原文のもの (後ろのブロックもずれない)
    #[test]
    fn ranges_are_of_the_original() {
        let t = "- aaa\n  - \n- b\n  - \n\n本文 [r]\n\n[r]: /u\n";
        let doc = parse(t);
        assert_eq!(&t[doc.blocks[1].src.clone()], "本文 [r]\n");
        let BlockKind::List { items, .. } = &doc.blocks[0].kind else { panic!() };
        assert_eq!(&t[items[0].src.clone()], "- aaa\n  - \n");
        assert_eq!(&t[items[0].blocks[0].src.clone()], "aaa");
        let BlockKind::List { items: sub, .. } = &items[0].blocks[1].kind else { panic!() };
        assert_eq!(&t[sub[0].src.clone()], "- \n");
        assert!(sub[0].blocks.is_empty());
        assert_eq!(super::super::parse::definition_spans(t).into_iter().map(|(a, b)| &t[a..b]).collect::<Vec<_>>(), ["[r]: /u"]);
    }

    /// 目印で後ろの読まれ方が変わるときは、その目印だけを外す
    #[test]
    fn marks_with_side_effects_are_dropped() {
        let marks = |t: &str| MdSource::new(t, Options::empty()).marks.len();
        // `<span>` が HTML のブロックになって、後ろを取り込んでしまう
        let html = "- a\n  + \n  <span>\n  - b\n    - \n  - c\n    ===\n";
        assert_eq!(marks(html), 1);
        assert!(format!("{:?}", parse(html)).contains("level: 1"));
        // コードの囲みが HTML に取り込まれてしまう
        let code = "- aaa\n  + \n  <span>\n  ```\n  - sample\n  ```\n";
        assert_eq!((marks(code), super::super::parse::code_ranges(code).len()), (0, 1));
        // 続きの文字だった所がリンクの定義になって、行き先が変わってしまう
        let def = "- aaa\n  + \n  [r]: /new\n\n[リンク][r]\n\n[r]: /old\n";
        assert_eq!((marks(def), super::super::parse::ref_defs(def)[0].1.as_str()), (0, "/old"));
        // 表の行・HTML の続きが、子の項目に入りきらずに外れてしまう
        let table = "- aaa\n  - \n    | A |\n    | --- |\n  | bbb |\n";
        assert!(MdSource::new(table, Options::ENABLE_TABLES).marks.is_empty());
        assert_eq!(marks("- aaa\n  - \n    <div>\n  本文\n  </div>\n"), 0);
        // 利用者が `===` で書いた見出しが消えてしまう
        let head = "- aaa\n  - \n    bbb\n  ===\n";
        assert_eq!((marks(head), sh(head)), (0, sh("- aaa\n  -\n    bbb\n  ===\n")));
        assert_eq!(marks(&format!("{head}\n\n文\n\n- x\n  - \n")), 1, "ほかの所の項目はそのまま");
    }

    /// CommonMark でも空の項目になるものと見分ける
    #[test]
    fn only_here_tells_soft_items() {
        for (t, at, want) in [
            ("- a\n  - ", 6, true),
            ("1. a\n   1. ", 8, true),
            ("- a\n\n  - ", 7, false),
            ("- a\n- ", 4, false),
            ("- a\n  - \n- b\n  - ", 6, true),
            ("- a\n  - \n- b\n  - ", 15, true),
            ("- a\n  - \n- b\n  - ", 9, false),
        ] {
            assert_eq!(MdSource::new(t, Options::empty()).only_here(at), want, "{t:?} {at}");
        }
    }

    /// いろいろな行の組み合わせで、目印が本文に漏れず、範囲が原文の中に収まる
    #[test]
    fn marks_never_leak() {
        let heads = ["", "  ", "   ", "    ", "      ", "\t", "> ", ">   ", ">", "- ", "1. "];
        let bodies = ["a", "- ", "* ", "+  ", "1. ", "1)\t", "- a", "1. a", "| a |", "|---|", "---", "", "```", "[x]: /u", "<span>", "===", "-"];
        let lines: Vec<String> = heads.iter().flat_map(|h| bodies.iter().map(move |b| format!("{h}{b}"))).collect();
        let mut seed = 7u64;
        let mut marked = 0;
        for _ in 0..40_000 {
            let mut t = String::new();
            for _ in 0..2 + seed as usize % 5 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                t.push_str(&lines[(seed >> 20) as usize % lines.len()]);
                t.push('\n');
            }
            let opts = Options::ENABLE_TABLES | Options::ENABLE_FOOTNOTES | Options::ENABLE_MATH;
            let src = MdSource::new(&t, opts);
            marked += usize::from(!src.marks.is_empty());
            if src.marks.is_empty() {
                continue;
            }
            let mut found = 0;
            for (ev, r) in src.parser().into_offset_iter() {
                found += usize::from(matches!(ev, Event::Start(Tag::Heading { .. })) && src.marks.contains(&r.start));
            }
            assert_eq!(found, src.marks.len(), "{t:?}");
            let soft: Vec<usize> = src.marks.iter().map(|&m| src.original(m)).collect();
            let old: Vec<_> = empty_children(&t, opts).blocks.into_iter()
                .filter(|h| h.under.is_none_or(|u| !soft.contains(&u))).map(|h| (h.start, h.kind)).collect();
            let new: Vec<_> = src.events()
                .filter_map(|(ev, r)| kept_kind(&ev).map(|k| (r.start, k))).collect();
            assert_eq!(new, old, "書かれた見出し・コードなどは変わらない: {t:?}");
            for (ev, r) in src.events() {
                assert!(t.get(r).is_some(), "{t:?}");
                if let Event::Text(s) | Event::Code(s) | Event::Html(s) | Event::InlineHtml(s) = ev {
                    assert!(!s.contains(MARK), "{t:?}");
                }
            }
        }
        assert!(marked > 1000, "{marked}");
    }
}
