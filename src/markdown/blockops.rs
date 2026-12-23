//! プレビューでのリスト・引用・コードブロックの編集 (dev11) のための、原文の書き換え。
//!
//! 画面 (egui) に依らない、文字列から文字列への変換だけを置く。
//! - 編集できる「葉」(段落・見出し・コードブロック・空の項目) を、文書の順に並べる (`collect_leaves`)
//! - リストの項目の分割・インデント・取り出し、引用の分割・取り出し、ブロックの種類の変換
//! - コードブロックの中身・情報文字列の書き換え
//!
//! 入れ物 (引用・リスト) の中のブロックの 2 行目以降には、入れ物の印の接頭辞が要る。
//! 接頭辞は、元の原文の「行頭からブロックの開始まで」の文字のうち `>` と空白以外を空白にして作る (`prefix_for`)。

use std::ops::Range;

use super::rich::{block_is_crlf, insert_block_source};
use super::{Block, BlockKind};

/// 編集後のカーソルの置き場所
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Caret {
    /// 書式つきテキストの文字の位置
    Index(usize),
    Start,
    End,
}

/// 書き換えの後に編集を続ける場所
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Landing {
    /// 段落・見出し・コードブロック (原文の開始位置)
    Block { start: usize, caret: Caret },
    /// 本文のない項目 (項目の開始位置)
    EmptyItem { start: usize },
    /// 最上位の、まだ原文にない空の段落 (挿入位置)
    Phantom { pos: usize },
    /// 入れ物 (引用・項目) の中の、まだ原文にない空の段落。`after` は、直前のブロックの開始位置
    PhantomIn { pos: usize, after: usize },
}

// ---------------------------------------------------------------------------
// 文字列の道具
// ---------------------------------------------------------------------------

/// `pos` のある行の先頭
pub fn line_start(text: &str, pos: usize) -> usize {
    let mut pos = pos.min(text.len());
    while !text.is_char_boundary(pos) {
        pos -= 1;
    }
    text[..pos].rfind('\n').map_or(0, |i| i + 1)
}

/// `pos` のある行の終わり ('\n' の位置。なければ末尾)
pub fn line_end(text: &str, pos: usize) -> usize {
    let mut pos = pos.min(text.len());
    while !text.is_char_boundary(pos) {
        pos -= 1;
    }
    text[pos..].find('\n').map_or(text.len(), |i| pos + i)
}

/// 行の終わりから CR を除いた位置
fn content_end(text: &str, line_end: usize) -> usize {
    if line_end > 0 && text.as_bytes()[line_end - 1] == b'\r' {
        line_end - 1
    } else {
        line_end
    }
}

/// 行頭から `pos` までの文字のうち、`>` と空白以外を空白にした文字列 (入れ物の 2 行目以降の接頭辞)
pub fn prefix_for(text: &str, pos: usize) -> String {
    let ls = line_start(text, pos);
    text[ls..pos.min(text.len())].chars().map(|c| if c == '>' || c.is_whitespace() { c } else { ' ' }).collect()
}


/// 文字列の `\n` を、必要なら CRLF にする
fn conv(s: &str, crlf: bool) -> String {
    if crlf {
        s.replace('\n', "\r\n")
    } else {
        s.to_string()
    }
}

/// 本文 `md` の 2 行目以降の行頭に `cont` を付ける
pub fn with_prefix(md: &str, cont: &str) -> String {
    md.replace('\n', &format!("\n{cont}"))
}

/// 末尾の空白・改行を除いた終わりの位置
pub fn trimmed_end(text: &str, r: &Range<usize>) -> usize {
    let end = r.end.min(text.len());
    let start = r.start.min(end);
    let cut = start + text[start..end].trim_end().len();
    // 最後の行が空の項目 (印だけ) なら、印の後ろの空白は残す。無くすと、上の項目を見出しにする下線などに変わる
    let line = &text[line_start(text, cut).max(start)..cut];
    let mark = line.trim_start_matches([' ', '\t', '>']);
    let num = mark.trim_start_matches(|c: char| c.is_ascii_digit());
    if matches!(mark, "-" | "*" | "+") || (num.len() < mark.len() && matches!(num, "." | ")")) {
        return cut + text[cut..end].bytes().take_while(|c| matches!(c, b' ' | b'\t')).count();
    }
    cut
}

fn trailing_lf(s: &str) -> usize {
    s.chars().rev().take_while(|&c| c == '\n' || c == '\r').filter(|&c| c == '\n').count()
}

fn blank_line(s: &str) -> bool {
    s.chars().all(|c| c.is_whitespace() || c == '>')
}

/// 書き換えの一覧 (位置, 消す長さ, 入れる文字列)。重ならないこと
#[derive(Default)]
pub struct Edits {
    v: Vec<(usize, usize, String)>,
}

impl Edits {
    pub fn replace(&mut self, pos: usize, len: usize, s: impl Into<String>) {
        self.v.push((pos, len, s.into()));
    }

    pub fn apply(&self, text: &str) -> String {
        let mut v: Vec<&(usize, usize, String)> = self.v.iter().collect();
        v.sort_by_key(|e| e.0);
        let mut out = String::with_capacity(text.len() + 16);
        let mut at = 0;
        for (pos, len, s) in v {
            out.push_str(&text[at..*pos]);
            out.push_str(s);
            at = pos + len;
        }
        out.push_str(&text[at..]);
        out
    }

    /// 書き換え前の位置 `p` の、書き換え後の位置 (`p` より前の書き換えだけを数える)
    pub fn map(&self, p: usize) -> usize {
        let mut q = p as i64;
        for (pos, len, s) in &self.v {
            if *pos + *len <= p {
                q += s.len() as i64 - *len as i64;
            }
        }
        q.max(0) as usize
    }
}

/// `region` (行頭から始まること) の各行 (空行を除く) の、行頭の `>`・空白の `at_col` バイト目に、
/// `delta` が正なら空白を足し、負なら空白を取り除く
fn shift_edits(text: &str, region: Range<usize>, at_col: usize, delta: i32, ed: &mut Edits) {
    let mut p = region.start;
    let end = region.end.min(text.len());
    while p < end {
        let le = line_end(text, p);
        let line = &text[p..le.min(end).max(p)];
        if !blank_line(line) {
            let lead = line.bytes().take_while(|b| matches!(b, b' ' | b'\t' | b'>')).count();
            let at = at_col.min(lead);
            if delta > 0 {
                ed.replace(p + at, 0, " ".repeat(delta as usize));
            } else if delta < 0 {
                let n = line[at..].bytes().take_while(|&b| b == b' ').count().min((-delta) as usize);
                if n > 0 {
                    ed.replace(p + at, n, "");
                }
            }
        }
        p = le + 1;
    }
}

// ---------------------------------------------------------------------------
// 葉 (編集できるブロック)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeafKind {
    Para,
    Heading(u8),
    Code,
    /// 本文のない項目 (`- ` だけの行)
    EmptyItem,
    /// 表のセル (`table` は表の開始位置。`row` は見出しが 0)
    Cell { table: usize, row: usize, col: usize },
}

/// リストの項目の情報
#[derive(Clone, Debug, PartialEq)]
pub struct ItemCtx {
    pub item: Range<usize>,
    /// リストの中での番号
    pub idx: usize,
    /// 同じリストの全項目
    pub items: std::sync::Arc<[Range<usize>]>,
    pub ordered: bool,
    pub task: Option<bool>,
    /// 項目の中のブロックの数 (本文のない項目は 0)
    pub n_blocks: usize,
    pub list: Range<usize>,
    /// リストが別の項目の中に入れ子になっているとき、その項目
    pub parent: Option<Range<usize>>,
}

/// 引用の情報
#[derive(Clone, Debug, PartialEq)]
pub struct QuoteCtx {
    pub quote: Range<usize>,
    /// 引用の中のブロックの数
    pub n: usize,
}

/// 編集できる葉
#[derive(Clone, Debug, PartialEq)]
pub struct Leaf {
    pub src: Range<usize>,
    pub kind: LeafKind,
    /// 最上位のブロックの番号
    pub top: usize,
    /// 入れ物の識別 (最上位は 0)。同じ入れ物のブロックは同じ値
    pub container: usize,
    /// 入れ物の中でのブロックの番号
    pub blk_idx: usize,
    /// 編集できるか (読み込める画像のある段落など、できないものも順序のために残す)
    pub editable: bool,
    /// 直接の入れ物が項目のとき
    pub item: Option<ItemCtx>,
    /// 直接の入れ物が引用のとき
    pub quote: Option<QuoteCtx>,
    /// 脚注の本文の中なら、その脚注の名前
    pub footnote: Option<String>,
}

impl Leaf {
    /// 最上位のブロックか
    pub fn is_top(&self) -> bool {
        self.item.is_none() && self.quote.is_none()
    }

    /// 項目の最初のブロック (本文のない項目を含む) か
    pub fn first_in_item(&self) -> bool {
        self.item.is_some() && self.blk_idx == 0
    }
}

#[derive(Clone)]
enum Parent {
    Top,
    Quote(QuoteCtx),
    Item(ItemCtx),
}

/// 脚注の中を歩いているとき、その名前 (入れ物の種類とは別に持つ)
#[derive(Clone, Default)]
struct InFootnote(Option<String>);

struct Walk<'a> {
    out: Vec<Leaf>,
    eligible: &'a dyn Fn(&Block) -> bool,
    next_container: usize,
    footnote: InFootnote,
}

const MAX_DEPTH: usize = 48;

impl Walk<'_> {
    fn blocks(&mut self, blocks: &[Block], parent: &Parent, container: usize, top: Option<usize>, outer_item: Option<&Range<usize>>, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        for (i, b) in blocks.iter().enumerate() {
            let top_idx = top.unwrap_or(i);
            let (item, quote) = match parent {
                Parent::Item(c) => (Some(c.clone()), None),
                Parent::Quote(q) => (None, Some(q.clone())),
                Parent::Top => (None, None),
            };
            let leaf = |kind: LeafKind, editable: bool| Leaf {
                src: b.src.clone(),
                kind,
                top: top_idx,
                container,
                blk_idx: i,
                editable,
                item: item.clone(),
                quote: quote.clone(),
                footnote: self.footnote.0.clone(),
            };
            match &b.kind {
                BlockKind::Paragraph { .. } => {
                    let e = (self.eligible)(b);
                    self.out.push(leaf(LeafKind::Para, e));
                }
                BlockKind::Heading { level, .. } => {
                    let e = (self.eligible)(b);
                    self.out.push(leaf(LeafKind::Heading(*level), e));
                }
                BlockKind::Code { .. } => self.out.push(leaf(LeafKind::Code, true)),
                BlockKind::Table { cells, .. } => {
                    // セルは 1 つの入れ物に、行の順・列の順に並べる
                    self.next_container += 1;
                    let id = self.next_container;
                    let mut k = 0;
                    for (row, line) in cells.iter().enumerate() {
                        for (col, c) in line.iter().enumerate() {
                            self.out.push(Leaf {
                                src: c.src.clone(),
                                kind: LeafKind::Cell { table: b.src.start, row, col },
                                top: top_idx,
                                container: id,
                                blk_idx: k,
                                editable: (self.eligible)(c),
                                item: None,
                                quote: None,
                                footnote: self.footnote.0.clone(),
                            });
                            k += 1;
                        }
                    }
                }
                BlockKind::Quote { blocks } => {
                    self.next_container += 1;
                    let id = self.next_container;
                    let q = QuoteCtx { quote: b.src.clone(), n: blocks.len() };
                    self.blocks(blocks, &Parent::Quote(q), id, Some(top_idx), None, depth + 1);
                }
                BlockKind::Footnote { label, blocks } => {
                    // 脚注の本文: 入れ物の中の段落として扱う (空の脚注は、本文のない項目と同じく 1 行の場所)
                    self.next_container += 1;
                    let id = self.next_container;
                    let outer = std::mem::replace(&mut self.footnote, InFootnote(Some(label.clone())));
                    if blocks.is_empty() {
                        self.out.push(Leaf {
                            src: b.src.clone(),
                            kind: LeafKind::EmptyItem,
                            top: top_idx,
                            container: id,
                            blk_idx: 0,
                            editable: true,
                            item: None,
                            quote: None,
                            footnote: Some(label.clone()),
                        });
                    } else {
                        self.blocks(blocks, parent, id, Some(top_idx), outer_item, depth + 1);
                    }
                    self.footnote = outer;
                }
                BlockKind::List { ordered, items, .. } => {
                    let ranges: std::sync::Arc<[Range<usize>]> = items.iter().map(|it| it.src.clone()).collect();
                    for (k, it) in items.iter().enumerate() {
                        let ctx = ItemCtx {
                            item: it.src.clone(),
                            idx: k,
                            items: ranges.clone(),
                            ordered: *ordered,
                            task: it.task,
                            n_blocks: it.blocks.len(),
                            list: b.src.clone(),
                            parent: outer_item.cloned(),
                        };
                        self.next_container += 1;
                        let id = self.next_container;
                        if it.blocks.is_empty() {
                            self.out.push(Leaf {
                                src: it.src.clone(),
                                kind: LeafKind::EmptyItem,
                                top: top_idx,
                                container: id,
                                blk_idx: 0,
                                editable: true,
                                item: Some(ctx),
                                quote: None,
                                footnote: self.footnote.0.clone(),
                            });
                        } else {
                            self.blocks(&it.blocks, &Parent::Item(ctx), id, Some(top_idx), Some(&it.src), depth + 1);
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

/// 文書の編集できる葉を、文書の順に並べる。`eligible` は、段落・見出しを編集の対象にできるか
pub fn collect_leaves(blocks: &[Block], eligible: &dyn Fn(&Block) -> bool) -> Vec<Leaf> {
    let mut w = Walk { out: Vec::new(), eligible, next_container: 0, footnote: InFootnote::default() };
    w.blocks(blocks, &Parent::Top, 0, None, None, 0);
    w.out
}

/// 開始位置が `start` の葉のブロックを探す
pub fn find_block(blocks: &[Block], start: usize) -> Option<&Block> {
    fn go(blocks: &[Block], start: usize, depth: usize) -> Option<&Block> {
        if depth > MAX_DEPTH {
            return None;
        }
        for b in blocks {
            match &b.kind {
                BlockKind::Paragraph { .. } | BlockKind::Heading { .. } | BlockKind::Code { .. } if b.src.start == start => {
                    return Some(b)
                }
                BlockKind::Table { cells, .. } => {
                    if let Some(c) = cells.iter().flatten().find(|c| c.src.start == start) {
                        return Some(c);
                    }
                }
                BlockKind::Quote { blocks } | BlockKind::Footnote { blocks, .. } => {
                    if let Some(f) = go(blocks, start, depth + 1) {
                        return Some(f);
                    }
                }
                BlockKind::List { items, .. } => {
                    for it in items {
                        if let Some(f) = go(&it.blocks, start, depth + 1) {
                            return Some(f);
                        }
                    }
                }
                _ => {}
            }
        }
        None
    }
    go(blocks, start, 0)
}

/// 開始位置が `start` のブロックを、種類を問わず (引用・リスト・水平線なども) 入れ子の中まで探す
pub fn find_nested(blocks: &[Block], start: usize) -> Option<&Block> {
    fn go(blocks: &[Block], start: usize, depth: usize) -> Option<&Block> {
        if depth > MAX_DEPTH {
            return None;
        }
        for b in blocks {
            if b.src.start == start {
                return Some(b);
            }
            if !(b.src.start <= start && start < b.src.end) {
                continue;
            }
            match &b.kind {
                BlockKind::Quote { blocks } | BlockKind::Footnote { blocks, .. } => return go(blocks, start, depth + 1),
                BlockKind::List { items, .. } => {
                    return items.iter().find_map(|it| go(&it.blocks, start, depth + 1));
                }
                _ => {}
            }
        }
        None
    }
    go(blocks, start, 0)
}

// ---------------------------------------------------------------------------
// リストの印
// ---------------------------------------------------------------------------

/// 項目の最初の行の印
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Marker {
    pub ordered: bool,
    pub bullet: char,
    pub number: u64,
    pub delim: char,
    /// 印の長さ (`-` は 1、`10.` は 3)
    pub marker_len: usize,
    /// 印のあとの空白の数 (本文のない行では 1)
    pub gap: usize,
    /// チェックボックスの `[` の位置 (項目の先頭から)
    pub box_at: Option<usize>,
    pub checked: bool,
    /// 本文の開始 (項目の先頭から。本文がなければ行末)
    pub text_at: usize,
    /// 行末 (項目の先頭から。CR は除く)
    pub eol_at: usize,
}

impl Marker {
    /// 項目の中身を字下げする幅 (2 行目以降)
    pub fn width(&self) -> usize {
        self.marker_len + self.gap
    }
}

/// 項目の開始位置にある印を読む
pub fn parse_marker(text: &str, start: usize) -> Option<Marker> {
    if start > text.len() || !text.is_char_boundary(start) {
        return None;
    }
    let le = content_end(text, line_end(text, start));
    let line = text.get(start..le)?;
    let b = line.as_bytes();
    let first = *b.first()?;
    let (ordered, bullet, number, delim, mlen) = if matches!(first, b'-' | b'+' | b'*') {
        (false, first as char, 0, '.', 1)
    } else {
        let n = b.iter().take_while(|c| c.is_ascii_digit()).count();
        if n == 0 || n > 9 || !matches!(b.get(n), Some(b'.') | Some(b')')) {
            return None;
        }
        (true, '-', line[..n].parse().ok()?, b[n] as char, n + 1)
    };
    let sp = b[mlen..].iter().take_while(|c| matches!(c, b' ' | b'\t')).count();
    let rest_empty = mlen + sp >= b.len();
    let gap = if sp == 0 {
        if !rest_empty {
            return None;
        }
        1
    } else if sp > 4 && !rest_empty {
        1
    } else {
        sp
    };
    let text_at0 = if rest_empty { b.len() } else { mlen + gap };
    let tail = &line[text_at0.min(line.len())..];
    let (mut box_at, mut checked, mut text_at) = (None, false, text_at0);
    let tb = tail.as_bytes();
    if matches!(tb.get(..3), Some(b"[ ]" | b"[x]" | b"[X]")) && (tb.len() == 3 || matches!(tb[3], b' ' | b'\t')) {
        box_at = Some(text_at0);
        checked = tb[1] != b' ';
        let after = text_at0 + 3;
        let sp2 = line.as_bytes()[after..].iter().take_while(|c| matches!(c, b' ' | b'\t')).count();
        text_at = if after + sp2 >= line.len() { line.len() } else { after + sp2 };
    }
    Some(Marker { ordered, bullet, number, delim, marker_len: mlen, gap, box_at, checked, text_at, eol_at: line.len() })
}

/// 項目の最後 (末尾の空白・改行を除く)
pub fn item_text_end(text: &str, item: &Range<usize>) -> usize {
    trimmed_end(text, item)
}

/// 本文のない項目に本文を入れる位置 (行末) と、先に空白が 1 つ要るか
pub fn empty_item_slot(text: &str, item_start: usize) -> (usize, bool) {
    let le = content_end(text, line_end(text, item_start));
    let line = &text[item_start.min(le)..le];
    (le, !line.ends_with([' ', '\t']))
}

/// チェックボックスを切り替える (`[ ]` ⇔ `[x]`)
pub fn toggle_checkbox(text: &str, item_start: usize) -> Option<String> {
    let m = parse_marker(text, item_start)?;
    let at = item_start + m.box_at? + 1;
    let c = if m.checked { " " } else { "x" };
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..at]);
    out.push_str(c);
    out.push_str(&text[at + 1..]);
    Some(out)
}

// ---------------------------------------------------------------------------
// リストの操作
// ---------------------------------------------------------------------------

/// リストのどれかの項目の後ろに空行があるか (空行で区切った loose なリスト)
fn is_loose(text: &str, c: &ItemCtx) -> bool {
    c.items.iter().take(c.items.len().saturating_sub(1)).any(|r| trailing_lf(&text[r.clone()]) >= 2)
}

/// Enter で項目を分ける。`para` は項目の最初の段落の範囲、`left_md`・`right_md` は分けた本文。
/// 新しい項目は、現在の項目 (子を含む) の直後に置く
pub fn split_item(text: &str, c: &ItemCtx, para: &Range<usize>, left_md: &str, right_md: &str) -> Option<(String, Landing)> {
    let m = parse_marker(text, c.item.start)?;
    let crlf = block_is_crlf(text, &c.item);
    let item_prefix = prefix_for(text, c.item.start);
    let cont_cur = prefix_for(text, para.start);
    let para_end = trimmed_end(text, para);
    let iend = item_text_end(text, &c.item).max(para_end);
    let marker = if m.ordered { format!("{}{}", m.number + 1, m.delim) } else { m.bullet.to_string() };
    let gap = " ".repeat(m.gap.max(1));
    let task = if c.task.is_some() { "[ ] " } else { "" };
    let head = format!("{item_prefix}{marker}{gap}{task}");
    let cont_new = format!("{item_prefix}{}", " ".repeat(marker.chars().count() + gap.len() + task.len()));
    let right_empty = right_md.trim().is_empty();
    let loose = is_loose(text, c);
    let sep = if loose { format!("\n{}\n", item_prefix.trim_end()) } else { "\n".to_string() };
    let left_pref = conv(&with_prefix(left_md, &cont_cur), crlf);
    let sep_c = conv(&sep, crlf);
    let new_item = format!("{sep_c}{}{}", conv(&head, crlf), conv(&with_prefix(right_md.trim(), &cont_new), crlf));
    let out = format!("{}{}{}{}{}", &text[..para.start], left_pref, &text[para_end..iend], new_item, &text[iend..]);
    let line_pos = para.start + left_pref.len() + (iend - para_end) + sep_c.len();
    let land = if right_empty {
        Landing::EmptyItem { start: line_pos + item_prefix.len() }
    } else {
        Landing::Block { start: line_pos + head.len(), caret: Caret::Start }
    };
    Some((out, land))
}

/// 項目 (子を含む) を字下げする: 直前の兄弟の項目の最後の子になる
pub fn indent_item(text: &str, c: &ItemCtx, para_start: Option<usize>, caret: Caret) -> Option<(String, Landing)> {
    let prev = c.items.get(c.idx.checked_sub(1)?)?;
    let w = parse_marker(text, prev.start)?.width();
    let at_col = prefix_for(text, c.item.start).len();
    let region = line_start(text, c.item.start)..item_text_end(text, &c.item);
    let mut ed = Edits::default();
    shift_edits(text, region, at_col, w as i32, &mut ed);
    // 番号付きの項目が、新しい入れ子のリストの先頭になるとき、1 以外の番号では段落の続きになってしまう
    // (CommonMark では 1 以外から始まる番号付きリストは段落に割り込めない)。番号を 1 にそろえる
    if let Some(m) = parse_marker(text, c.item.start).filter(|m| m.ordered && m.number != 1) {
        let pe = item_text_end(text, prev);
        let last = line_start(text, pe.saturating_sub(1).max(prev.start));
        let joins = last > prev.start && {
            let lead = text[last..].bytes().take_while(|&b| matches!(b, b' ' | b'>')).count();
            lead > at_col && parse_marker(text, last + lead).is_some()
        };
        if !joins {
            ed.replace(c.item.start, m.marker_len - 1, "1");
        }
    }
    Some((ed.apply(text), land_after(&ed, c, para_start, caret)))
}

/// 項目 (子を含む) を字上げする: 親の項目の直後の兄弟になる
pub fn outdent_item(text: &str, c: &ItemCtx, para_start: Option<usize>, caret: Caret) -> Option<(String, Landing)> {
    let parent = c.parent.as_ref()?;
    let at_col = prefix_for(text, parent.start).len();
    let delta = prefix_for(text, c.item.start).len().checked_sub(at_col)?;
    if delta == 0 {
        return None;
    }
    let region = line_start(text, c.item.start)..item_text_end(text, &c.item);
    let mut ed = Edits::default();
    shift_edits(text, region, at_col, -(delta as i32), &mut ed);
    Some((ed.apply(text), land_after(&ed, c, para_start, caret)))
}

/// 書き換えのあとの着地点 (項目の段落の位置・本文のない項目の位置を、書き換えに合わせて動かす)
fn land_after(ed: &Edits, c: &ItemCtx, para_start: Option<usize>, caret: Caret) -> Landing {
    match para_start {
        Some(p) => Landing::Block { start: ed.map(p), caret },
        None => Landing::EmptyItem { start: ed.map(c.item.start) },
    }
}

/// 項目をリストから取り出して、普通の段落にする。`md` は段落の本文 (本文のない項目なら `None`: 空の段落になる)。
/// 最上位のリスト (引用の中でない) の、子のない項目だけ。リストの途中なら、リストを 2 つに分ける
pub fn leave_list(text: &str, c: &ItemCtx, md: Option<(&str, Caret)>) -> Option<(String, Landing)> {
    if c.parent.is_some() || !prefix_for(text, c.item.start).is_empty() {
        return None;
    }
    if md.is_some() && c.n_blocks > 1 {
        return None;
    }
    let crlf = block_is_crlf(text, &c.item);
    let eol = if crlf { "\r\n" } else { "\n" };
    let ls = line_start(text, c.item.start);
    let le = (line_end(text, item_text_end(text, &c.item)) + 1).min(text.len());
    let a = text[..ls].trim_end_matches(['\r', '\n']);
    let b = text[le..].trim_start_matches(['\r', '\n']);
    let (idx, len) = (c.idx, c.items.len());
    match md {
        Some((md, caret)) => {
            let sep1 = if a.is_empty() { "" } else if crlf { "\r\n\r\n" } else { "\n\n" };
            let sep2 = if b.is_empty() { eol } else if crlf { "\r\n\r\n" } else { "\n\n" };
            let body = conv(md.trim(), crlf);
            let out = format!("{a}{sep1}{body}{sep2}{b}");
            Some((out, Landing::Block { start: a.len() + sep1.len(), caret }))
        }
        None => {
            let last = idx + 1 == len;
            if len == 1 || last {
                // リストの末尾 (またはリスト全体): 後ろに空の段落を置く
                let a2 = if len == 1 { a } else { a };
                let out = if a2.is_empty() {
                    b.to_string()
                } else if b.is_empty() {
                    format!("{a2}{eol}")
                } else {
                    format!("{a2}{eol}{eol}{b}")
                };
                let pos = if a2.is_empty() { 0 } else { a2.len() + eol.len() };
                Some((out, Landing::Phantom { pos }))
            } else {
                // 先頭・途中: 項目の行だけを取り除く。空の段落はその位置 (リストの途中) に置く
                let out = format!("{}{}", &text[..ls], &text[le..]);
                Some((out, Landing::Phantom { pos: ls }))
            }
        }
    }
}

/// Backspace で、項目の本文を直前の兄弟の項目の最後の段落 (`target`) につなぐ。
/// `merged_md` はつないだあとの本文、`cur_para` はこの項目の最初の段落、`join` はつないだ点 (文字)。
/// この項目の子は、直前の項目の最後に移す
pub fn merge_item(text: &str, c: &ItemCtx, target: &Range<usize>, merged_md: &str, cur_para: &Range<usize>, join: usize) -> Option<(String, Landing)> {
    let prev = c.items.get(c.idx.checked_sub(1)?)?;
    if target.start < prev.start || target.start >= c.item.start {
        return None;
    }
    let crlf = block_is_crlf(text, &c.item);
    let cont_t = prefix_for(text, target.start);
    let ls_cur = line_start(text, c.item.start);
    let iend = item_text_end(text, &c.item);
    let t_end = trimmed_end(text, target);
    let cp_end = trimmed_end(text, cur_para).min(iend);
    let rest = &text[cp_end..iend];
    let wp = parse_marker(text, prev.start)?.width() as i32;
    let wc = parse_marker(text, c.item.start)?.width() as i32;
    let at_col = prefix_for(text, c.item.start).len();
    let mut ed = Edits::default();
    shift_edits(rest, 0..rest.len(), at_col, wp - wc, &mut ed);
    let shifted = ed.apply(rest);
    let mid = text[t_end..ls_cur.max(t_end)].trim_end_matches(['\r', '\n']);
    let merged = conv(&with_prefix(merged_md, &cont_t), crlf);
    let out = format!("{}{}{}{}{}", &text[..target.start], merged, mid, shifted, &text[iend..]);
    Some((out, Landing::Block { start: target.start, caret: Caret::Index(join) }))
}

/// 項目の印を作り替える (`-` ⇔ `1.`)。同じリストの全項目の印を変え、字下げされた子の行も合わせてずらす。
/// `para_start` は編集中の段落の位置 (本文のない項目なら `None`)
pub fn convert_list(text: &str, c: &ItemCtx, ordered: bool, para_start: Option<usize>, caret: Caret) -> Option<(String, Landing)> {
    let mut ed = Edits::default();
    let mut num = 1u64;
    for r in c.items.iter() {
        let m = parse_marker(text, r.start)?;
        let at_col = prefix_for(text, r.start).len();
        let new = if ordered { format!("{num}.") } else { "-".to_string() };
        num += 1;
        ed.replace(r.start, m.marker_len, new.clone());
        let delta = new.len() as i32 - m.marker_len as i32;
        if delta != 0 {
            let first_end = line_end(text, r.start) + 1;
            let end = item_text_end(text, r);
            if first_end < end {
                shift_edits(text, first_end..end, at_col, delta, &mut ed);
            }
        }
    }
    Some((ed.apply(text), land_after(&ed, c, para_start, caret)))
}

/// 項目のチェックボックスを付ける・外す
pub fn set_task(text: &str, c: &ItemCtx, on: bool, para_start: Option<usize>, caret: Caret) -> Option<(String, Landing)> {
    let m = parse_marker(text, c.item.start)?;
    let mut ed = Edits::default();
    if on {
        if m.box_at.is_some() {
            return None;
        }
        let (at, space) = if m.text_at >= m.eol_at && para_start.is_none() {
            let (p, sp) = empty_item_slot(text, c.item.start);
            (p, sp)
        } else {
            (c.item.start + m.marker_len + m.gap, false)
        };
        let ins = if para_start.is_none() { format!("{}[ ] ", if space { " " } else { "" }) } else { "[ ] ".to_string() };
        ed.replace(at, 0, ins);
    } else {
        let b = m.box_at?;
        let len = m.text_at.saturating_sub(b).max(3);
        ed.replace(c.item.start + b, len.min(m.eol_at - b), "");
    }
    Some((ed.apply(text), land_after(&ed, c, para_start, caret)))
}

// ---------------------------------------------------------------------------
// 引用・入れ物の中の段落
// ---------------------------------------------------------------------------

/// 入れ物 (引用・項目) の中の段落を、Enter で 2 つに分ける。`right_md` が空なら、後ろには空の段落 (まだ原文にない) を置く
pub fn split_in_container(text: &str, para: &Range<usize>, left_md: &str, right_md: &str) -> (String, Landing) {
    let crlf = block_is_crlf(text, para);
    let prefix = prefix_for(text, para.start);
    let blank = prefix.trim_end().to_string();
    let end = trimmed_end(text, para);
    let left = conv(&with_prefix(left_md, &prefix), crlf);
    if right_md.trim().is_empty() {
        let out = format!("{}{}{}", &text[..para.start], left, &text[end..]);
        let pos = para.start + left.len();
        return (out, Landing::PhantomIn { pos, after: para.start });
    }
    let right = conv(&with_prefix(right_md.trim(), &prefix), crlf);
    let sep = conv(&format!("\n{blank}\n{prefix}"), crlf);
    let out = format!("{}{}{}{}{}", &text[..para.start], left, sep, right, &text[end..]);
    (out, Landing::Block { start: para.start + left.len() + sep.len(), caret: Caret::Start })
}

/// 入れ物の中の、まだ原文にない段落を原文に挿入する (`pos` は直前のブロックの本文の終わり)。
/// `prefix` は入れ物の接頭辞。返すのは、新しい全文と、挿入した段落の範囲
pub fn insert_in_container(text: &str, pos: usize, prefix: &str, body: &str) -> (String, Range<usize>) {
    let crlf = text.contains("\r\n");
    let blank = prefix.trim_end();
    let sep = conv(&format!("\n{blank}\n{prefix}"), crlf);
    let body = conv(&with_prefix(body, prefix), crlf);
    let mut out = String::with_capacity(text.len() + body.len() + sep.len());
    out.push_str(&text[..pos]);
    out.push_str(&sep);
    let start = out.len();
    out.push_str(&body);
    let end = out.len();
    out.push_str(&text[pos..]);
    (out, start..end)
}

/// 入れ物の中の段落 (`para`) の行を取り除く (空になったとき)。前後の `>` だけの区切りの行も 1 つ取り除く。
/// 返すのは、新しい全文と、取り除いた位置 (行の先頭)
pub fn remove_container_para(text: &str, para: &Range<usize>) -> (String, usize) {
    let ls = line_start(text, para.start);
    let le = (line_end(text, trimmed_end(text, para)) + 1).min(text.len());
    let mut start = ls;
    let mut end = le;
    // 直前の区切りの行 (`>` だけ・空白だけ) を取り除く。なければ直後の区切りを取り除く
    let prev_start = if start > 0 { line_start(text, start - 1) } else { 0 };
    if start > 0 && blank_line(&text[prev_start..start]) && !text[prev_start..start].trim().is_empty() {
        start = prev_start;
    } else if end < text.len() {
        let next_end = (line_end(text, end) + 1).min(text.len());
        if blank_line(&text[end..next_end]) && !text[end..next_end].trim().is_empty() {
            end = next_end;
        }
    }
    (format!("{}{}", &text[..start], &text[end..]), start)
}

/// 引用の中の段落を、引用から取り出して普通の段落にする (引用の前・間・後ろに置く)。
/// `md` は段落の本文。引用の 1 段だけを外す
pub fn leave_quote(text: &str, q: &QuoteCtx, para: &Range<usize>, md: &str, caret: Caret) -> (String, Landing) {
    let crlf = block_is_crlf(text, &q.quote);
    let eol = if crlf { "\r\n" } else { "\n" };
    let outer = prefix_for(text, q.quote.start);
    let blank_outer = outer.trim_end().to_string();
    let qls = line_start(text, q.quote.start);
    let qend = item_text_end(text, &q.quote);
    let pls = line_start(text, para.start);
    let pend = trimmed_end(text, para);
    // 引用の前の部分・後ろの部分 (区切りの空行は除く)
    let before = trim_blank_tail(&text[qls..pls]);
    let after = trim_blank_head(&text[pend..qend.max(pend)]);
    let mut out = String::from(&text[..qls]);
    if !before.is_empty() {
        out.push_str(before);
        out.push_str(eol);
        out.push_str(&blank_outer);
        out.push_str(eol);
    }
    let para_md = conv(&with_prefix(md.trim(), &outer), crlf);
    let start_line = out.len();
    out.push_str(&outer);
    let start = out.len();
    out.push_str(&para_md);
    let _ = start_line;
    if !after.is_empty() {
        out.push_str(eol);
        out.push_str(&blank_outer);
        out.push_str(eol);
        out.push_str(after);
    }
    out.push_str(&text[qend..]);
    (out, Landing::Block { start, caret })
}

/// 末尾の空行・`>` だけの行を取り除く (最後の行の改行も取り除く)
fn trim_blank_tail(s: &str) -> &str {
    let mut end = s.len();
    loop {
        let t = &s[..end];
        let t2 = t.trim_end_matches(['\r', '\n']);
        let ls = t2.rfind('\n').map_or(0, |i| i + 1);
        if ls < t2.len() && blank_line(&t2[ls..]) && !t2[ls..].trim().is_empty() {
            end = ls;
            continue;
        }
        if ls == t2.len() || t2[ls..].trim().is_empty() {
            if t2.is_empty() {
                return "";
            }
            if t2.rfind('\n').is_some() && t2[ls..].trim().is_empty() {
                end = ls;
                continue;
            }
        }
        return &s[..t2.len()];
    }
}

/// 先頭の空行・`>` だけの行を取り除く (最初の行の前の改行も)
fn trim_blank_head(s: &str) -> &str {
    let mut at = 0;
    while at < s.len() {
        let le = line_end(s, at);
        let line = &s[at..le];
        if blank_line(line) {
            at = (le + 1).min(s.len());
        } else {
            break;
        }
    }
    &s[at..]
}

// ---------------------------------------------------------------------------
// ブロックの種類の変換 (段落・見出し → 項目・引用・コード)。入れ物の中の段落は、入れ物の接頭辞を保つ
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NewMarker {
    Bullet,
    Numbered,
    Task,
}

/// 段落を、リストの項目にする
pub fn para_to_item(text: &str, para: &Range<usize>, md: &str, kind: NewMarker, caret: Caret) -> (String, Landing) {
    let crlf = block_is_crlf(text, para);
    let head = match kind {
        NewMarker::Bullet => "- ",
        NewMarker::Numbered => "1. ",
        NewMarker::Task => "- [ ] ",
    };
    let pre = prefix_for(text, para.start);
    let body = conv(&with_prefix(md.trim(), &format!("{pre}{}", " ".repeat(head.len()))), crlf);
    let end = trimmed_end(text, para);
    let out = format!("{}{}{}{}", &text[..para.start], head, body, &text[end..]);
    (out, Landing::Block { start: para.start + head.len(), caret })
}

/// 段落を、引用にする
pub fn para_to_quote(text: &str, para: &Range<usize>, md: &str, caret: Caret) -> (String, Landing) {
    let crlf = block_is_crlf(text, para);
    let pre = prefix_for(text, para.start);
    let body = conv(&with_prefix(md.trim(), &format!("{pre}> ")), crlf);
    let end = trimmed_end(text, para);
    let out = format!("{}> {}{}", &text[..para.start], body, &text[end..]);
    (out, Landing::Block { start: para.start + 2, caret })
}

/// コードブロックのフェンス (中身に入っている連続する ` より長くする)
fn fence_for(content: &str) -> String {
    let mut longest = 0;
    for line in content.lines() {
        let run = line.trim_start().chars().take_while(|&c| c == '`').count();
        longest = longest.max(run);
    }
    "`".repeat(longest.max(2) + 1)
}

/// 段落を、コードブロックにする。`plain` は段落の文字 (記号なし)
pub fn para_to_code(text: &str, para: &Range<usize>, plain: &str) -> (String, Landing) {
    let crlf = block_is_crlf(text, para);
    let fence = fence_for(plain);
    let pre = prefix_for(text, para.start);
    let body = conv(&with_prefix(&format!("{fence}\n{plain}\n{fence}"), &pre), crlf);
    let end = trimmed_end(text, para);
    let out = format!("{}{}{}", &text[..para.start], body, &text[end..]);
    (out, Landing::Block { start: para.start, caret: Caret::Start })
}

/// 最上位のコードブロック (`src`) を、普通の段落にする。`md` は段落の本文。
/// インデントのコードブロックは、行頭の空白ごと置き換える
pub fn code_to_para(text: &str, src: &Range<usize>, md: &str, caret: Caret) -> (String, Landing) {
    let crlf = block_is_crlf(text, src);
    let shape = code_shape(text, src);
    let start = if shape.fenced { src.start } else { line_start(text, src.start) };
    let end = trimmed_end(text, src);
    let pre = prefix_for(text, start);
    let body = conv(&with_prefix(md.trim(), &pre), crlf);
    let out = format!("{}{}{}", &text[..start], body, &text[end..]);
    (out, Landing::Block { start, caret })
}

/// ブロックの後ろに水平線 (`---`) を入れる。`at` はブロックの終わり。返すのは新しい全文と、後ろに置く空の段落の位置
pub fn insert_rule(text: &str, at: usize) -> (String, Landing) {
    let (out, r) = insert_block_source(text, at, "---");
    (out, Landing::Phantom { pos: r.end })
}

// ---------------------------------------------------------------------------
// コードブロック
// ---------------------------------------------------------------------------

/// コードブロックの原文の構造
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeShape {
    pub fenced: bool,
    /// 中身の範囲 (原文)
    pub region: Range<usize>,
    /// 中身の最初の行が行頭から始まるか (インデントのコードブロックは、最初の行の接頭辞が範囲の外にある)
    pub first_at_line_start: bool,
    /// 開きのフェンスの情報文字列の範囲 (フェンスの直後から行末まで。囲みコードのみ)
    pub info: Range<usize>,
    /// 閉じのフェンスがあるか
    pub closed: bool,
    /// フェンスの文字 (バッククォートか `~`。インデントのコードブロックは空白)
    pub fence_char: char,
    /// 開きのフェンスの文字数 (インデントのコードブロックは 0)
    pub open_run: usize,
    /// 閉じのフェンスの文字の範囲 (閉じが無いときは空)
    pub close: Range<usize>,
}

/// コードブロック (`src`) の構造を調べる
pub fn code_shape(text: &str, src: &Range<usize>) -> CodeShape {
    code_shape_with(text, src, |at| super::parse::closes_code(text, src, at))
}

pub(super) fn code_shape_with(text: &str, src: &Range<usize>, closes: impl FnOnce(usize) -> bool) -> CodeShape {
    let end = src.end.min(text.len());
    let start = src.start.min(end);
    let s = &text[start..end];
    let fence_char = s.chars().next().filter(|&c| c == '`' || c == '~');
    let run = fence_char.map_or(0, |f| s.chars().take_while(|&c| c == f).count());
    if run < 3 {
        // インデントのコードブロック
        let e = trimmed_end(text, &(start..end));
        return CodeShape { fenced: false, region: start..e, first_at_line_start: false, info: e..e, closed: false, fence_char: ' ', open_run: 0, close: e..e };
    }
    let fc = fence_char.unwrap();
    let first_le = line_end(text, start).min(end);
    let first_ce = content_end(text, first_le);
    let info = (start + run)..first_ce.max(start + run);
    let content_start = (first_le + 1).min(end).max(first_le.min(end));
    let content_start = if first_le >= end { end } else { content_start };
    // 閉じのフェンス: 最後の行が、開きと同じ文字を開き以上の数だけ並べたもの
    let last_ls = start + s.rfind('\n').map_or(0, |i| i + 1);
    let mut closed = false;
    let mut region_end = end;
    let mut close = end..end;
    if last_ls > start && last_ls >= content_start {
        // 引用符と半角の字下げだけを除き、判定した部分をそのまま置換範囲にする。
        let line = text[last_ls..end].trim_start_matches(['>', ' ', '\t']);
        let last = line.trim_end_matches([' ', '\t', '\r']);
        let at = end - line.len();
        // 字下げ・引用・リスト・末尾の空白を独自に判定せず、本文に含まれる候補をすべて除く。
        if last.len() >= run && last.bytes().all(|b| b == fc as u8) && closes(at) {
            closed = true;
            region_end = last_ls;
            close = at..at + last.len();
        }
    }
    CodeShape { fenced: true, region: content_start.min(region_end)..region_end, first_at_line_start: true, info, closed, fence_char: fc, open_run: run, close }
}

/// 中身の編集欄の文字列 (中身の最後の改行は除く) を、原文の中身の範囲に書く文字列にする。
/// `prefix` は入れ物の接頭辞 (インデントのコードブロックではインデントを含む)
pub fn code_region_text(shape: &CodeShape, prefix: &str, buf: &str, crlf: bool) -> String {
    if buf.is_empty() {
        return String::new();
    }
    let eol = if crlf { "\r\n" } else { "\n" };
    let blank = prefix.trim_end();
    let lines: Vec<&str> = buf.split('\n').collect();
    let mut out = String::new();
    for (i, l) in lines.iter().enumerate() {
        let l = l.strip_suffix('\r').unwrap_or(l);
        if i > 0 || shape.first_at_line_start {
            out.push_str(if l.is_empty() { blank } else { prefix });
        }
        out.push_str(l);
        if i + 1 < lines.len() || shape.fenced {
            out.push_str(eol);
        }
    }
    out
}

/// コードブロックの中身 (と、囲みなら情報文字列) を書き換える。返すのは、新しい全文と、書き換えたあとのブロックの範囲。
/// 囲みコードでは、フェンスの行はそのまま (情報文字列を除く)
pub fn write_code(text: &str, src: &Range<usize>, prefix: &str, buf: &str, info: Option<&str>) -> (String, Range<usize>) {
    write_code_window(text, src, 0..text.len(), prefix, buf, info, code_shape(text, src))
}

/// 囲みは親のリスト・引用を含む全文で判定し、書き換えは指定された行の範囲だけで行う。
pub(super) fn write_code_window(
    full: &str, source: &Range<usize>, window: Range<usize>, prefix: &str, buf: &str, info: Option<&str>, mut shape: CodeShape,
) -> (String, Range<usize>) {
    let local = |r: &Range<usize>| r.start - window.start..r.end - window.start;
    let src = &local(source);
    shape.region = local(&shape.region);
    shape.close = local(&shape.close);
    shape.info = local(&shape.info);
    let text = &full[window];
    let crlf = block_is_crlf(text, src);
    let mut region = code_region_text(&shape, prefix, buf, crlf);
    // 開きのフェンスの行が改行で終わっていないときは、中身の前に改行を足す
    if shape.fenced && !region.is_empty() && !text[..shape.region.start].ends_with('\n') {
        region.insert_str(0, if crlf { "\r\n" } else { "\n" });
    }
    let mut ed = Edits::default();
    ed.replace(shape.region.start, shape.region.len(), region);
    // 中身にフェンスと同じ文字の並びがあるときは、衝突しない長さまでフェンスを延ばす (開きも閉じも)
    if shape.fenced {
        let longest = buf.lines().map(|l| l.trim_start_matches([' ', '\t']).chars().take_while(|&c| c == shape.fence_char).count()).max().unwrap_or(0);
        if longest >= shape.open_run {
            let fence = shape.fence_char.to_string().repeat(longest + 1);
            ed.replace(src.start.min(text.len()), shape.open_run, fence.clone());
            if shape.closed {
                ed.replace(shape.close.start, shape.close.len(), fence);
            }
        }
    }
    if let (true, Some(info)) = (shape.fenced, info) {
        ed.replace(shape.info.start, shape.info.len(), info.trim());
    }
    let out = ed.apply(text);
    let new_end = ed.map(src.end);
    (out, src.start..new_end.max(src.start))
}

/// コードブロックの情報文字列 (フェンスの直後。前後の空白は除く)
pub fn code_info(text: &str, src: &Range<usize>) -> String {
    let s = code_shape(text, src);
    if s.fenced {
        text[s.info].trim().to_string()
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown::parse;

    fn leaves(t: &str) -> Vec<Leaf> {
        collect_leaves(&parse(t).blocks, &|_| true)
    }

    fn leaf_at(t: &str, needle: &str) -> Leaf {
        let p = t.find(needle).unwrap_or_else(|| panic!("{needle:?} がない"));
        leaves(t).into_iter().find(|l| l.src.start == p).unwrap_or_else(|| panic!("{needle:?} の葉がない: {:?}", leaves(t)))
    }

    fn item_of(t: &str, needle: &str) -> ItemCtx {
        leaf_at(t, needle).item.expect("項目")
    }

    #[test]
    fn prefix_maps_non_quote_chars_to_spaces() {
        let t = "> - [ ] one\\\n>   two\n";
        let p = t.find("one").unwrap();
        assert_eq!(prefix_for(t, p), ">       ");
        assert_eq!(prefix_for("10. ten\n", 4), "    ");
        assert_eq!(prefix_for("  - a\n", 4), "    ");
        assert_eq!(prefix_for("abc", 0), "");
    }

    #[test]
    fn leaves_are_flattened_in_document_order() {
        let t = "# H\n\n> q1\n>\n> - a\n>   - b\n> - \n\n```\nc\n```\n\nEnd\n";
        let l = leaves(t);
        let kinds: Vec<LeafKind> = l.iter().map(|x| x.kind).collect();
        assert_eq!(
            kinds,
            vec![
                LeafKind::Heading(1),
                LeafKind::Para,
                LeafKind::Para,
                LeafKind::Para,
                LeafKind::EmptyItem,
                LeafKind::Code,
                LeafKind::Para
            ]
        );
        assert!(l.windows(2).all(|w| w[0].src.start < w[1].src.start));
        let b = &l[3];
        assert_eq!(&t[b.src.clone()], "b");
        let ic = b.item.as_ref().unwrap();
        assert_eq!(ic.idx, 0);
        assert!(ic.parent.is_some(), "入れ子");
        assert!(l[2].item.as_ref().unwrap().parent.is_none());
        // 同じ入れ物
        assert_eq!(l[1].container, l[1].container);
        assert_ne!(l[1].container, l[2].container);
        assert!(l[0].is_top() && !l[1].is_top());
    }

    #[test]
    fn marker_parsing() {
        let m = parse_marker("- a", 0).unwrap();
        assert_eq!((m.ordered, m.marker_len, m.gap, m.text_at, m.width()), (false, 1, 1, 2, 2));
        let m = parse_marker("10. ten\n", 0).unwrap();
        assert_eq!((m.ordered, m.number, m.delim, m.marker_len, m.width()), (true, 10, '.', 3, 4));
        let m = parse_marker("1) x", 0).unwrap();
        assert_eq!((m.delim, m.text_at), (')', 3));
        let m = parse_marker("- [x] done", 0).unwrap();
        assert_eq!((m.box_at, m.checked, m.text_at), (Some(2), true, 6));
        let m = parse_marker("- [ ] \n", 0).unwrap();
        assert_eq!((m.box_at, m.text_at, m.eol_at), (Some(2), 6, 6));
        let m = parse_marker("-\n", 0).unwrap();
        assert_eq!((m.gap, m.text_at, m.eol_at), (1, 1, 1));
        let m = parse_marker("-   a\n", 0).unwrap();
        assert_eq!((m.gap, m.width()), (3, 4));
        assert!(parse_marker("-a", 0).is_none());
        assert!(parse_marker("a. b", 0).is_none());
    }

    #[test]
    fn toggle_checkbox_flips() {
        assert_eq!(toggle_checkbox("- [ ] a\n", 0).unwrap(), "- [x] a\n");
        assert_eq!(toggle_checkbox("- [x] a\n", 0).unwrap(), "- [ ] a\n");
        assert_eq!(toggle_checkbox("- [X] a\n", 0).unwrap(), "- [ ] a\n");
        assert!(toggle_checkbox("- a\n", 0).is_none());
        let t = "> - x\n> - [ ] y\n";
        let p = t.find("- [").unwrap();
        assert_eq!(toggle_checkbox(t, p).unwrap(), "> - x\n> - [x] y\n");
    }

    fn para_range(t: &str, needle: &str) -> Range<usize> {
        leaf_at(t, needle).src
    }

    #[test]
    fn split_bullet_item_at_end_makes_empty_item() {
        let t = "- a\n- b\n";
        let c = item_of(t, "a");
        let (out, land) = split_item(t, &c, &para_range(t, "a"), "a", "").unwrap();
        assert_eq!(out, "- a\n- \n- b\n");
        assert_eq!(land, Landing::EmptyItem { start: 4 });
        assert_eq!(parse(&out).blocks.len(), 1);
    }

    #[test]
    fn split_item_keeps_children_with_current_item() {
        let t = "- ab\n  - child\n- z\n";
        let c = item_of(t, "ab");
        let (out, land) = split_item(t, &c, &para_range(t, "ab"), "a", "b").unwrap();
        assert_eq!(out, "- a\n  - child\n- b\n- z\n");
        let Landing::Block { start, caret } = land else { panic!() };
        assert_eq!(&out[start..start + 1], "b");
        assert_eq!(caret, Caret::Start);
    }

    #[test]
    fn split_ordered_and_task_and_quote_items() {
        let t = "9. nine\n10. ten\n";
        let c = item_of(t, "nine");
        let (out, _) = split_item(t, &c, &para_range(t, "nine"), "ni", "ne").unwrap();
        assert_eq!(out, "9. ni\n10. ne\n10. ten\n", "番号は 1 つ増やすだけ (他は振り直さない)");
        let t = "1) a\n";
        let (out, _) = split_item(t, &item_of(t, "a"), &para_range(t, "a"), "a", "x").unwrap();
        assert_eq!(out, "1) a\n2) x\n");
        let t = "- [x] a\n";
        let (out, land) = split_item(t, &item_of(t, "a"), &para_range(t, "a"), "a", "").unwrap();
        assert_eq!(out, "- [x] a\n- [ ] \n");
        assert_eq!(land, Landing::EmptyItem { start: 8 });
        let t = "> - a\n> - b\n";
        let (out, _) = split_item(t, &item_of(t, "a"), &para_range(t, "a"), "a", "n").unwrap();
        assert_eq!(out, "> - a\n> - n\n> - b\n");
    }

    #[test]
    fn split_item_in_loose_list_and_crlf() {
        let t = "- a\n\n- b\n";
        let (out, _) = split_item(t, &item_of(t, "a"), &para_range(t, "a"), "a", "n").unwrap();
        assert_eq!(out, "- a\n\n- n\n\n- b\n");
        let t = "- a\r\n- b\r\n";
        let (out, land) = split_item(t, &item_of(t, "a"), &para_range(t, "a"), "a", "").unwrap();
        assert_eq!(out, "- a\r\n- \r\n- b\r\n");
        assert_eq!(land, Landing::EmptyItem { start: 5 });
    }

    #[test]
    fn split_multiline_paragraph_uses_continuation_prefix() {
        let t = "> - [ ] one\\\n>   two\n> - x\n";
        let c = item_of(t, "one");
        let p = para_range(t, "one");
        let (out, _) = split_item(t, &c, &p, "one\\\ntwo", "n\\\nm").unwrap();
        assert_eq!(out, "> - [ ] one\\\n>       two\n> - [ ] n\\\n>       m\n> - x\n");
        // 本文が書き換わっても、2 行目以降には接頭辞が付く
        let (out, _) = split_item(t, &c, &p, "a\\\nb", "").unwrap();
        assert!(out.starts_with("> - [ ] a\\\n>       b\n> - [ ] \n"), "{out:?}");
    }

    #[test]
    fn indent_item_becomes_last_child_of_previous() {
        let t = "- a\n- b\n  - c\n- d\n";
        let c = item_of(t, "b");
        let (out, land) = indent_item(t, &c, Some(para_range(t, "b").start), Caret::Index(0)).unwrap();
        assert_eq!(out, "- a\n  - b\n    - c\n- d\n");
        let Landing::Block { start, .. } = land else { panic!() };
        assert_eq!(&out[start..start + 1], "b");
        // 先頭の項目はできない
        assert!(indent_item(t, &item_of(t, "a"), Some(2), Caret::Start).is_none());
        // 番号付きは 3 文字ぶん (新しい入れ子のリストの先頭になるので、番号は 1 にそろう)
        let t = "1. a\n2. b\n";
        let (out, _) = indent_item(t, &item_of(t, "b"), Some(8), Caret::Start).unwrap();
        assert_eq!(out, "1. a\n   1. b\n");
        // 引用の中
        let t = "> - a\n> - b\n";
        let (out, _) = indent_item(t, &item_of(t, "b"), Some(para_range(t, "b").start), Caret::Start).unwrap();
        assert_eq!(out, "> - a\n>   - b\n");
        // 次の兄弟は取り込まない
        let t = "- a\n- b\n- c\n";
        let (out, _) = indent_item(t, &item_of(t, "b"), Some(para_range(t, "b").start), Caret::Start).unwrap();
        assert_eq!(out, "- a\n  - b\n- c\n");
    }

    #[test]
    fn outdent_item_becomes_sibling_after_parent() {
        let t = "- p\n  - a\n  - b\n- q\n";
        let c = item_of(t, "b");
        let (out, land) = outdent_item(t, &c, Some(para_range(t, "b").start), Caret::Index(1)).unwrap();
        assert_eq!(out, "- p\n  - a\n- b\n- q\n");
        let Landing::Block { start, caret } = land else { panic!() };
        assert_eq!(&out[start..start + 1], "b");
        assert_eq!(caret, Caret::Index(1));
        // 最上位は何もしない
        assert!(outdent_item(t, &item_of(t, "p"), Some(2), Caret::Start).is_none());
        // 途中の項目: 後ろの兄弟は子になる
        let (out, _) = outdent_item(t, &item_of(t, "a"), Some(para_range(t, "a").start), Caret::Start).unwrap();
        assert_eq!(out, "- p\n- a\n  - b\n- q\n");
        // 子も一緒に動く
        let t = "- p\n  - a\n    - k\n- q\n";
        let (out, _) = outdent_item(t, &item_of(t, "a"), Some(para_range(t, "a").start), Caret::Start).unwrap();
        assert_eq!(out, "- p\n- a\n  - k\n- q\n");
        // 本文のない項目
        let t = "- p
  - a
  - 
";
        let c = leaves(t).into_iter().find(|l| l.kind == LeafKind::EmptyItem).unwrap();
        let (out, land) = outdent_item(t, c.item.as_ref().unwrap(), None, Caret::Start).unwrap();
        assert_eq!(out, "- p
  - a
- 
");
        assert_eq!(land, Landing::EmptyItem { start: 10 });
    }

    #[test]
    fn leave_list_on_empty_item() {
        // 末尾
        let t = "- a\n- \n";
        let c = leaves(t).pop().unwrap().item.unwrap();
        let (out, land) = leave_list(t, &c, None).unwrap();
        assert_eq!(out, "- a\n");
        assert_eq!(land, Landing::Phantom { pos: 4 });
        // 後ろにブロックがある
        let t = "- a\n- \n\nNext\n";
        let c = leaves(t).into_iter().find(|l| l.kind == LeafKind::EmptyItem).unwrap().item.unwrap();
        let (out, land) = leave_list(t, &c, None).unwrap();
        assert_eq!(out, "- a\n\nNext\n");
        assert_eq!(land, Landing::Phantom { pos: 4 });
        // 途中
        let t = "- a\n- \n- c\n";
        let c = leaves(t).into_iter().find(|l| l.kind == LeafKind::EmptyItem).unwrap().item.unwrap();
        let (out, land) = leave_list(t, &c, None).unwrap();
        assert_eq!(out, "- a\n- c\n");
        assert_eq!(land, Landing::Phantom { pos: 4 });
        // 唯一の項目
        let t = "Intro\n\n- \n";
        let c = leaves(t).into_iter().find(|l| l.kind == LeafKind::EmptyItem).unwrap().item.unwrap();
        let (out, land) = leave_list(t, &c, None).unwrap();
        assert_eq!(out, "Intro\n");
        assert_eq!(land, Landing::Phantom { pos: 6 });
        // 引用の中は何もしない
        let t = "> - a\n> - \n";
        let c = leaves(t).into_iter().find(|l| l.kind == LeafKind::EmptyItem).unwrap().item.unwrap();
        assert!(leave_list(t, &c, None).is_none());
    }

    #[test]
    fn leave_list_with_paragraph() {
        // 先頭の項目: リストの前の段落になる
        let t = "- a\n- b\n";
        let c = item_of(t, "a");
        let (out, land) = leave_list(t, &c, Some(("a", Caret::Start))).unwrap();
        assert_eq!(out, "a\n\n- b\n");
        assert_eq!(land, Landing::Block { start: 0, caret: Caret::Start });
        // 途中: リストを 2 つに分ける
        let (out, land) = leave_list(t, &item_of(t, "b"), Some(("b", Caret::Index(1)))).unwrap();
        assert_eq!(out, "- a\n\nb\n");
        assert_eq!(land, Landing::Block { start: 5, caret: Caret::Index(1) });
        let t = "- a\n- b\n- c\n";
        let (out, _) = leave_list(t, &item_of(t, "b"), Some(("b", Caret::Start))).unwrap();
        assert_eq!(out, "- a\n\nb\n\n- c\n");
        let doc = parse(&out);
        assert_eq!(doc.blocks.len(), 3);
        // 子のある項目は何もしない
        let t = "- a\n  - k\n- b\n";
        assert!(leave_list(t, &item_of(t, "a"), Some(("a", Caret::Start))).is_none());
        // タスク
        let t = "- [x] a\n";
        let (out, _) = leave_list(t, &item_of(t, "a"), Some(("a", Caret::Start))).unwrap();
        assert_eq!(out, "a\n");
    }

    #[test]
    fn merge_item_into_previous_item() {
        let t = "- a\n- b\n";
        let c = item_of(t, "b");
        let (out, land) = merge_item(t, &c, &para_range(t, "a"), "ab", &para_range(t, "b"), 1).unwrap();
        assert_eq!(out, "- ab\n");
        assert_eq!(land, Landing::Block { start: 2, caret: Caret::Index(1) });
        // 子は直前の項目の最後に移る
        let t = "- a\n  - x\n- b\n  - k\n";
        let c = item_of(t, "b");
        let (out, _) = merge_item(t, &c, &para_range(t, "a"), "ab", &para_range(t, "b"), 1).unwrap();
        assert_eq!(out, "- ab\n  - x\n  - k\n");
        // 番号付き (幅が違う)
        let t = "9. a\n10. b\n    - k\n";
        let c = item_of(t, "b");
        let (out, _) = merge_item(t, &c, &para_range(t, "a"), "ab", &para_range(t, "b"), 1).unwrap();
        assert_eq!(out, "9. ab\n   - k\n");
        // 次の項目はそのまま
        let t = "- a\n- b\n- c\n";
        let (out, _) = merge_item(t, &item_of(t, "b"), &para_range(t, "a"), "ab", &para_range(t, "b"), 1).unwrap();
        assert_eq!(out, "- ab\n- c\n");
        // 先頭の項目はできない
        assert!(merge_item(t, &item_of(t, "a"), &(0..1), "x", &(2..3), 0).is_none());
    }

    #[test]
    fn convert_list_markers_and_reindent_children() {
        let t = "- a\n  - k\n- b\n";
        let c = item_of(t, "b");
        let (out, land) = convert_list(t, &c, true, Some(para_range(t, "b").start), Caret::Start).unwrap();
        assert_eq!(out, "1. a\n   - k\n2. b\n");
        let Landing::Block { start, .. } = land else { panic!() };
        assert_eq!(&out[start..start + 1], "b");
        // 戻す
        let (back, _) = convert_list(&out, &item_of(&out, "b"), false, Some(start), Caret::Start).unwrap();
        assert_eq!(back, t);
    }

    #[test]
    fn set_task_on_and_off() {
        let t = "- a\n- b\n";
        let c = item_of(t, "a");
        let (out, land) = set_task(t, &c, true, Some(2), Caret::Index(0)).unwrap();
        assert_eq!(out, "- [ ] a\n- b\n");
        assert_eq!(land, Landing::Block { start: 6, caret: Caret::Index(0) });
        let (back, land) = set_task(&out, &item_of(&out, "a"), false, Some(6), Caret::Index(0)).unwrap();
        assert_eq!(back, t);
        assert_eq!(land, Landing::Block { start: 2, caret: Caret::Index(0) });
        // 番号付きにも付く
        let t = "1. a\n";
        let (out, _) = set_task(t, &item_of(t, "a"), true, Some(3), Caret::Start).unwrap();
        assert_eq!(out, "1. [ ] a\n");
        // 本文のない項目
        let t = "- a\n- \n";
        let c = leaves(t).into_iter().find(|l| l.kind == LeafKind::EmptyItem).unwrap().item.unwrap();
        let (out, land) = set_task(t, &c, true, None, Caret::Start).unwrap();
        assert_eq!(out, "- a\n- [ ] \n");
        assert_eq!(land, Landing::EmptyItem { start: 4 });
    }

    #[test]
    fn split_in_quote_with_separator_and_phantom() {
        let t = "> ab\n> cd\n";
        let p = 2..t.len();
        let (out, land) = split_in_container(t, &p, "a", "b");
        assert_eq!(out, "> a\n>\n> b\n");
        let Landing::Block { start, .. } = land else { panic!() };
        assert_eq!(&out[start..], "b\n");
        // 末尾の Enter: 空の段落
        let (out, land) = split_in_container("> a\n", &(2..4), "a", "");
        assert_eq!(out, "> a\n");
        assert_eq!(land, Landing::PhantomIn { pos: 3, after: 2 });
        // 項目の 2 つめの段落
        let t = "- a\n\n  bc\n";
        let p = para_range(t, "bc");
        let (out, _) = split_in_container(t, &p, "b", "c");
        assert_eq!(out, "- a\n\n  b\n\n  c\n");
    }

    #[test]
    fn insert_in_container_adds_separator() {
        let t = "> q1\n";
        let (out, r) = insert_in_container(t, 4, "> ", "new");
        assert_eq!(out, "> q1\n>\n> new\n");
        assert_eq!(&out[r], "new");
        let t = "> q1\n>\n> q2\n";
        let (out, _) = insert_in_container(t, 4, "> ", "x");
        assert_eq!(out, "> q1\n>\n> x\n>\n> q2\n");
    }

    #[test]
    fn leave_quote_cases() {
        let t = "> a\n>\n> b\n";
        let q = leaf_at(t, "a").quote.unwrap();
        let (out, land) = leave_quote(t, &q, &para_range(t, "a"), "a", Caret::Start);
        assert_eq!(out, "a\n\n> b\n");
        assert_eq!(land, Landing::Block { start: 0, caret: Caret::Start });
        let q = leaf_at(t, "b").quote.unwrap();
        let (out, land) = leave_quote(t, &q, &para_range(t, "b"), "b", Caret::Start);
        assert_eq!(out, "> a\n\nb\n");
        let Landing::Block { start, .. } = land else { panic!() };
        assert_eq!(&out[start..], "b\n");
        // 途中
        let t = "> a\n>\n> b\n>\n> c\n";
        let q = leaf_at(t, "b").quote.unwrap();
        let (out, _) = leave_quote(t, &q, &para_range(t, "b"), "b", Caret::Start);
        assert_eq!(out, "> a\n\nb\n\n> c\n");
        assert_eq!(parse(&out).blocks.len(), 3);
        // 唯一の段落
        let t = "Pre\n\n> only\n\nPost\n";
        let q = leaf_at(t, "only").quote.unwrap();
        let (out, _) = leave_quote(t, &q, &para_range(t, "only"), "only", Caret::Start);
        assert_eq!(out, "Pre\n\nonly\n\nPost\n");
        // 入れ子の引用は 1 段だけ外す
        let t = "> > in\n";
        let q = leaf_at(t, "in").quote.unwrap();
        let (out, _) = leave_quote(t, &q, &para_range(t, "in"), "in", Caret::Start);
        assert_eq!(out, "> in\n");
    }

    #[test]
    fn remove_container_para_removes_separator() {
        let t = "> a\n>\n> b\n";
        let (out, pos) = remove_container_para(t, &para_range(t, "b"));
        assert_eq!(out, "> a\n");
        assert_eq!(pos, 4);
        let (out, _) = remove_container_para(t, &para_range(t, "a"));
        assert_eq!(out, "> b\n");
    }

    #[test]
    fn block_type_conversions() {
        let t = "Alpha\n\nBeta\n";
        let p = para_range(t, "Alpha");
        let (out, land) = para_to_item(t, &p, "Alpha", NewMarker::Bullet, Caret::Index(2));
        assert_eq!(out, "- Alpha\n\nBeta\n");
        assert_eq!(land, Landing::Block { start: 2, caret: Caret::Index(2) });
        let (out, _) = para_to_item(t, &p, "Alpha", NewMarker::Numbered, Caret::Start);
        assert_eq!(out, "1. Alpha\n\nBeta\n");
        let (out, land) = para_to_item(t, &p, "Alpha\\\nx", NewMarker::Task, Caret::Start);
        assert_eq!(out, "- [ ] Alpha\\\n      x\n\nBeta\n");
        assert_eq!(land, Landing::Block { start: 6, caret: Caret::Start });
        let (out, _) = para_to_quote(t, &p, "Alpha\\\nx", Caret::Start);
        assert_eq!(out, "> Alpha\\\n> x\n\nBeta\n");
        let (out, land) = para_to_code(t, &p, "Alpha");
        assert_eq!(out, "```\nAlpha\n```\n\nBeta\n");
        assert_eq!(land, Landing::Block { start: 0, caret: Caret::Start });
        // 中身に ``` があるときはフェンスを長くする
        let (out, _) = para_to_code(t, &p, "a\n```\nb");
        assert!(out.starts_with("````\na\n```\nb\n````\n"), "{out:?}");
        // CRLF
        let t = "A\r\n\r\nB\r\n";
        let (out, _) = para_to_code(t, &para_range(t, "A"), "x\ny");
        assert_eq!(out, "```\r\nx\r\ny\r\n```\r\n\r\nB\r\n");
        // 水平線
        let t = "A\n\nB\n";
        let (out, land) = insert_rule(t, 1);
        assert_eq!(out, "A\n\n---\n\nB\n");
        let Landing::Phantom { pos } = land else { panic!() };
        assert_eq!(&out[..pos], "A\n\n---\n");
    }

    #[test]
    fn code_to_paragraph() {
        let t = "```\nx\ny\n```\n\nZ\n";
        let src = parse(t).blocks[0].src.clone();
        let (out, land) = code_to_para(t, &src, "x\\\ny", Caret::Start);
        assert_eq!(out, "x\\\ny\n\nZ\n");
        assert_eq!(land, Landing::Block { start: 0, caret: Caret::Start });
        // インデントのコードブロック
        let t = "P\n\n    ind\n";
        let src = parse(t).blocks[1].src.clone();
        let (out, _) = code_to_para(t, &src, "ind", Caret::Start);
        assert_eq!(out, "P\n\nind\n");
    }

    fn code_src(t: &str) -> Range<usize> {
        let d = parse(t);
        fn find(bs: &[Block]) -> Option<Range<usize>> {
            for b in bs {
                match &b.kind {
                    BlockKind::Code { .. } => return Some(b.src.clone()),
                    BlockKind::Quote { blocks } => {
                        if let Some(r) = find(blocks) {
                            return Some(r);
                        }
                    }
                    BlockKind::List { items, .. } => {
                        for it in items {
                            if let Some(r) = find(&it.blocks) {
                                return Some(r);
                            }
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        find(&d.blocks).expect("コードブロック")
    }

    #[test]
    fn code_shape_fenced_and_indented() {
        let t = "```rust ignore\nfn x() {}\n```\n\nAfter\n";
        let src = code_src(t);
        let s = code_shape(t, &src);
        assert!(s.fenced && s.closed);
        assert_eq!(&t[s.region.clone()], "fn x() {}\n");
        assert_eq!(&t[s.info.clone()], "rust ignore");
        assert_eq!(code_info(t, &src), "rust ignore");
        // 閉じていない (文書の終わり)
        let t = "```\nopen\n";
        let src = code_src(t);
        let s = code_shape(t, &src);
        assert!(!s.closed);
        assert_eq!(&t[s.region.clone()], "open\n");
        // 空
        let t = "```\n```\n";
        let s = code_shape(t, &code_src(t));
        assert!(s.region.is_empty());
        // インデント
        let t = "P\n\n    ind\n      deep\n";
        let src = code_src(t);
        let s = code_shape(t, &src);
        assert!(!s.fenced);
        assert_eq!(&t[s.region.clone()], "ind\n      deep");
    }

    #[test]
    fn write_code_keeps_fences_and_prefix() {
        let t = "A\n\n```rust\nold\n```\n\nB\n";
        let src = code_src(t);
        let (out, r) = write_code(t, &src, "", "new\nlines", None);
        assert_eq!(out, "A\n\n```rust\nnew\nlines\n```\n\nB\n");
        assert_eq!(&out[r], "```rust\nnew\nlines\n```");
        // 空にする
        let (out, _) = write_code(t, &src, "", "", None);
        assert_eq!(out, "A\n\n```rust\n```\n\nB\n");
        // 情報文字列
        let (out, r) = write_code(t, &src, "", "old", Some("py"));
        assert_eq!(out, "A\n\n```py\nold\n```\n\nB\n");
        assert_eq!(&out[r], "```py\nold\n```");
        let (out, _) = write_code(t, &src, "", "old", Some(""));
        assert_eq!(out, "A\n\n```\nold\n```\n\nB\n");
        // 項目の中: 2 行目以降に接頭辞
        let t = "- ```\n  a\n  ```\n";
        let src = code_src(t);
        let p = prefix_for(t, src.start);
        assert_eq!(p, "  ");
        let (out, _) = write_code(t, &src, &p, "x\n\ny", None);
        assert_eq!(out, "- ```\n  x\n\n  y\n  ```\n");
        // 引用の中
        let t = "> ```\n> a\n> ```\n";
        let src = code_src(t);
        let p = prefix_for(t, src.start);
        let (out, _) = write_code(t, &src, &p, "b\n\nc", None);
        assert_eq!(out, "> ```\n> b\n>\n> c\n> ```\n");
        // インデントのコードブロック: 字下げを保つ
        let t = "P\n\n    ind\n    code\n\nQ\n";
        let src = code_src(t);
        let p = prefix_for(t, src.start);
        assert_eq!(p, "    ");
        let (out, r) = write_code(t, &src, &p, "ind2\n  deep", None);
        assert_eq!(out, "P\n\n    ind2\n      deep\n\nQ\n");
        assert_eq!(&out[r], "ind2\n      deep\n");
        // CRLF
        let t = "```\r\nx\r\n```\r\n";
        let src = code_src(t);
        let (out, _) = write_code(t, &src, "", "a\nb", None);
        assert_eq!(out, "```\r\na\r\nb\r\n```\r\n");
        // フェンスだけで改行のない文書の末尾
        let t = "```";
        let src = code_src(t);
        let (out, _) = write_code(t, &src, "", "a", None);
        assert_eq!(out, "```\na\n");
    }

    #[test]
    fn review4_source_fence_matches_preview() {
        for (open, pre) in [("", ""), ("> ", "> "), ("- ", "  "), ("> - ", ">   ")] {
            for mark in ["~~~", "```"] {
                for indent in ["", "   ", "    ", "\t", "　"] {
                    for tail in ["\t", "", " ", "　", " \t"] {
                        let src = format!("{open}{mark}text\n{pre}sample\n{pre}{indent}{mark}{tail}\n{pre}- item\n{pre}{mark}");
                        let doc = parse(&src);
                        let rg = code_src(&src);
                        let BlockKind::Code { text, .. } = &find_block(&doc.blocks, rg.start).unwrap().kind else { panic!() };
                        let at = src.find("- item").unwrap() - pre.len();
                        assert_eq!(crate::markdown::parse::code_context(&src, at).is_some(), text.contains("- item"), "{src:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn review3_fence_matches_parsed_body() {
        for (first, prefix) in [("", ""), ("> ", "> "), ("- ", "  "), ("> - ", ">   ")] {
            for fence in ["~~~", "```"] {
                for indent in ["", " ", "   ", "    ", "\t", "　"] {
                    for tail in ["\t", "", " ", "  ", " \t", "　"] {
                        for eol in ["", "\n", "\r\n"] {
                            let src = format!("{first}{fence}md\n{prefix}old\n{prefix}{indent}{fence}{tail}{eol}");
                            let rg = code_src(&src);
                            let doc = parse(&src);
                            let BlockKind::Code { text, .. } = &find_block(&doc.blocks, rg.start).unwrap().kind else { panic!() };
                            let body = text.strip_suffix('\n').unwrap_or(text).replace("old", "new");
                            assert_eq!(code_shape(&src, &rg).closed, !body.contains(fence), "{src:?}");
                            let (new, _) = write_code(&src, &rg, prefix, &body, None);
                            let result = parse(&new);
                            let BlockKind::Code { text, .. } = &find_block(&result.blocks, rg.start).unwrap().kind else { panic!() };
                            assert_eq!(text.strip_suffix('\n').unwrap_or(text), body, "{src:?} => {new:?}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn review2_indented_last_line_is_code() {
        for indent in ["    ", "\t"] {
            let src = format!("~~~markdown\nサンプル\n{indent}~~~");
            let range = code_src(&src);
            let body = format!("変更\n{indent}~~~");
            let (new, _) = write_code(&src, &range, "", &body, None);
            assert_eq!(new.lines().skip(1).collect::<Vec<_>>(), body.lines().collect::<Vec<_>>());
            assert!(!code_shape(&src, &range).closed);
        }
        for src in ["~~~\na\n   ~~~", "> ~~~\n> a\n>    ~~~", "- ~~~\n  a\n     ~~~"] {
            assert!(code_shape(src, &code_src(src)).closed, "{src}");
        }
    }

    #[test]
    fn regression_unclosed_fence_with_wide_spaces() {
        let src = "~~~markdown\nサンプル\n　　~~~~";
        let (new, _) = write_code(src, &(0..src.len()), "", "変更\n　　~~~~", None);
        assert!(new.ends_with("変更\n　　~~~~\n"));
        assert!(!code_shape(src, &(0..src.len())).closed);
        let src = "~~~\n本文";
        assert_eq!(write_code(src, &(0..src.len()), "", "~~~", None).0, "~~~~\n~~~\n");
    }

    #[test]
    fn write_code_extends_fence_when_body_collides() {
        let t = "```markdown\nx\n```\n\n## next\n\ntext\n";
        let src = code_src(t);
        let (out, r) = write_code(t, &src, "", "a\n```\nb\n```", None);
        assert_eq!(out, "````markdown\na\n```\nb\n```\n````\n\n## next\n\ntext\n");
        assert_eq!(&out[r], "````markdown\na\n```\nb\n```\n````");
        let doc = parse(&out);
        assert_eq!(doc.blocks.len(), 3, "後ろのブロックが保たれる");
        // 既に十分長いフェンスはそのまま
        let t = "````\nx\n````\n";
        let (out, _) = write_code(t, &code_src(t), "", "```\ny", None);
        assert_eq!(out, "````\n```\ny\n````\n");
        // 引用の中・チルダ
        let t = "> ```\n> a\n> ```\n";
        let src = code_src(t);
        let p = prefix_for(t, src.start);
        let (out, _) = write_code(t, &src, &p, "```\nb", None);
        assert_eq!(out, "> ````\n> ```\n> b\n> ````\n");
        let t = "~~~\na\n~~~\n";
        let (out, _) = write_code(t, &code_src(t), "", "~~~\nb", None);
        assert_eq!(out, "~~~~\n~~~\nb\n~~~~\n");
    }

    #[test]
    fn list_ops_with_ascii_then_multibyte_text_do_not_panic() {
        for body in ["A項目", "1件目", "AI関連", "📝 メモ", "[あ] x", "[x項"] {
            let t = format!("- {body}\n- B項目\n");
            let m = parse_marker(&t, 0).unwrap();
            assert_eq!(m.box_at, None, "{body}");
            let c = item_of(&t, body);
            let p = para_range(&t, body);
            assert!(split_item(&t, &c, &p, "a", "b").is_some());
            let _ = indent_item(&t, &item_of(&t, "B項目"), Some(para_range(&t, "B項目").start), Caret::Start);
            let _ = convert_list(&t, &c, true, Some(p.start), Caret::Start);
            let _ = set_task(&t, &c, true, Some(p.start), Caret::Start);
            let _ = merge_item(&t, &item_of(&t, "B項目"), &p, "x", &para_range(&t, "B項目"), 0);
            let n = format!("1. {body}\n2. B項目\n");
            let _ = parse_marker(&n, 0).unwrap();
        }
        let m = parse_marker("- [x]あ\n", 0).unwrap();
        assert_eq!(m.box_at, None);
        let m = parse_marker("- [X] あ\n", 0).unwrap();
        assert_eq!((m.box_at, m.checked), (Some(2), true));
    }
}
