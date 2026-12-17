//! プレビューの中での置換 (検索の段 2)。
//!
//! プレビューで見えている文字の一致 (`HitKey` と、ブロックの中の本文の位置) を、原文へ書き戻す。
//! - まず原文の文字をそのまま差し替える (ブロックの原文の中の一致の数が、プレビューの一致の数と同じとき、
//!   k 番目どうしを対応させる)。書式の書き方や段落の中の改行は変わらない
//! - そのままでは替えられないブロック (記法をまたぐ一致・エスケープを含む一致など) は、プレビューの編集と
//!   同じ仕組みでブロックを書き直す (段落の中の改行は 1 行にまとまる)
//! - 書き戻した後に解析し直し、見た目の文字が「元の文字の、一致の所だけを替えたもの」になっているかを
//!   確かめる。ならないブロックは、書き直しに切り替える。それでもならなければ置き換えずに残す
//!
//! 本文の位置は `PreviewHit::pos` と同じ数え方 (数式・画像・脚注の場所取りを 0 文字として数える)。
//! 一致は場所取りをまたがない (描画の検索と同じ)

use std::collections::HashMap;
use std::ops::Range;

use super::edit::{body_of, code_buf};
use super::HitKey;
use crate::markdown::blockops as ops;
use crate::markdown::rich::{self, Conventions, RichText, ATOM_CHAR};
use crate::markdown::tableops;
use crate::markdown::{Block, BlockKind, Inline, MdDoc};
use crate::search::Matcher;

/// 置換の結果
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Replaced {
    /// 新しい全文 (何も置き換えなければ元のまま)
    pub text: String,
    /// 置き換えた一致の数
    pub done: usize,
    /// 置き換えられなかった一致の数
    pub failed: usize,
    /// 書き換えた原文の範囲 (元の全文のバイト範囲) と、書き換えた後の長さ。後ろの一致の位置をずらすのに使う
    pub edit: Option<(Range<usize>, usize)>,
    /// 置き換えた結果が大きさの上限を超えるので、何も置き換えなかった
    pub too_large: bool,
}

/// 文字を持つ葉の種類
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// 段落 (`None`)・見出し (段階)
    Rich(Option<u8>),
    /// 表のセル
    Cell { first: bool, last_header: bool },
    /// コードブロック
    Code,
}

struct Leaf<'a> {
    b: &'a Block,
    kind: Kind,
}

/// 文字を持つ葉 (入れ物の中も)。描画で `find_scope` するブロックと同じ
fn visit_leaves<'a>(blocks: &'a [Block], f: &mut impl FnMut(Leaf<'a>) -> bool) -> bool {
    for b in blocks {
        match &b.kind {
            BlockKind::Heading { level, .. } => {
                if !f(Leaf { b, kind: Kind::Rich(Some(*level)) }) {
                    return false;
                }
            }
            BlockKind::Paragraph { .. } => {
                if !f(Leaf { b, kind: Kind::Rich(None) }) {
                    return false;
                }
            }
            BlockKind::Code { .. } => {
                if !f(Leaf { b, kind: Kind::Code }) {
                    return false;
                }
            }
            BlockKind::Quote { blocks } | BlockKind::Footnote { blocks, .. } => {
                if !visit_leaves(blocks, f) {
                    return false;
                }
            }
            BlockKind::List { items, .. } => {
                for it in items {
                    if !visit_leaves(&it.blocks, f) {
                        return false;
                    }
                }
            }
            BlockKind::Table { cells, .. } => {
                for (r, row) in cells.iter().enumerate() {
                    for (col, c) in row.iter().enumerate() {
                        let kind = Kind::Cell { first: col == 0, last_header: r == 0 && col + 1 == row.len() };
                        if matches!(c.kind, BlockKind::Paragraph { .. }) && !f(Leaf { b: c, kind }) {
                            return false;
                        }
                    }
                }
            }
            BlockKind::Rule | BlockKind::Math { .. } | BlockKind::Html { .. } => {}
        }
    }
    true
}

fn leaves<'a>(blocks: &'a [Block], out: &mut Vec<Leaf<'a>>) {
    let _ = visit_leaves(blocks, &mut |l| {
        out.push(l);
        true
    });
}

/// 葉の数を数える (配列を作らない。上限に達したらそこで止める)
fn count_leaves_until(blocks: &[Block], limit: usize) -> usize {
    let mut count = 0usize;
    let _ = visit_leaves(blocks, &mut |_| {
        count = count.saturating_add(1);
        count <= limit
    });
    count
}

/// 葉の文字 (場所取りは `ATOM_CHAR` 1 文字。コードは改行を LF にして最後の改行を除く)
fn leaf_text(b: &Block) -> Option<String> {
    match &b.kind {
        BlockKind::Heading { inlines, .. } | BlockKind::Paragraph { inlines } => Some(RichText::from_inlines(inlines).text),
        BlockKind::Code { text, .. } => Some(code_buf(text)),
        _ => None,
    }
}

/// 葉の一致を本文の文字位置に直して順に渡す。全一致の一覧を作らず、Matcher も呼び出し側で使い回す
fn visit_match_ranges(t: &str, matcher: &Matcher, mut f: impl FnMut(Range<usize>) -> bool) -> usize {
    let (mut base, mut total) = (0usize, 0usize);
    for part in t.split(ATOM_CHAR) {
        let (mut byte, mut chars) = (0usize, 0usize);
        let mut keep_going = true;
        matcher.for_each(part, |s, e| {
            chars += part[byte..s].chars().count();
            let start = base + chars;
            chars += part[s..e].chars().count();
            byte = e;
            total += 1;
            keep_going = f(start..base + chars);
            keep_going
        });
        if !keep_going {
            break;
        }
        base += part.chars().count();
    }
    total
}

/// 一致数を数える。`limit` 件を超えた時点で打ち切り、超過を知らせる
fn count_in(t: &str, matcher: &Matcher, limit: usize) -> (usize, bool) {
    let mut count = 0usize;
    visit_match_ranges(t, matcher, |_| {
        count += 1;
        count <= limit
    });
    (count, count > limit)
}

/// 現在の検索結果にある `targets` だけを残し、各一致の全体中の順番を返す
fn current_targets(t: &str, matcher: &Matcher, targets: &[Range<usize>]) -> (Vec<Range<usize>>, Vec<usize>, usize) {
    let mut valid = Vec::new();
    let mut ordinals = Vec::new();
    let mut ti = 0usize;
    let mut count = 0usize;
    visit_match_ranges(t, matcher, |r| {
        while ti < targets.len() && targets[ti].start < r.start {
            ti += 1;
        }
        if targets.get(ti) == Some(&r) {
            valid.push(r);
            ordinals.push(count);
            ti += 1;
        }
        count += 1;
        true
    });
    (valid, ordinals, count)
}

/// 本文の位置 (場所取りを数えない) → 文字の位置。`p` 番目の本文の文字の位置 (本文の長さなら文字数)
fn idx_map(t: &str) -> Vec<usize> {
    let mut v: Vec<usize> = t.chars().enumerate().filter(|&(_, c)| c != ATOM_CHAR).map(|(i, _)| i).collect();
    v.push(t.chars().count());
    v
}

/// `t` の一致 `targets` (本文の位置。昇順) を `repl` にした文字
/// 表示文字の一致を原文のバイト範囲にする。長いコードブロックにも文字ごとの表を作らない。
/// targets は visit_match_ranges で確認済みなので場所取りの文字をまたがない。
fn target_bytes<'a>(text: &'a str, targets: &'a [Range<usize>]) -> impl Iterator<Item = Range<usize>> + 'a {
    let mut chars = text.char_indices().filter(|&(_, c)| c != ATOM_CHAR);
    let mut pos = 0;
    targets.iter().map(move |r| {
        let (start, first) = chars.nth(r.start - pos).unwrap();
        let (last, c) = if r.len() == 1 { (start, first) } else { chars.nth(r.len() - 2).unwrap() };
        pos = r.end;
        start..last + c.len_utf8()
    })
}

fn replaced(t: &str, targets: &[Range<usize>], repl: &str) -> String {
    let mut out = String::with_capacity(t.len() + repl.len() * targets.len());
    let mut last = 0;
    for r in target_bytes(t, targets) {
        out.push_str(&t[last..r.start]);
        out.push_str(repl);
        last = r.end;
    }
    out.push_str(&t[last..]);
    out
}

/// 見た目の文字のほかに変えてはいけないもの: リンクの範囲 (文字の位置。続く同じリンクは 1 つ) と行き先・題、
/// 数式・画像・脚注 (置換で、参照リンクの行き先が別のものに替わる・自動リンクの行き先が替わるのを見つける。
/// 範囲も比べるので、隣り合うリンクの境目がずれたのも分かる)
/// リンク 1 つ: 文字の範囲・行き先・題
type LinkSpan = (Range<usize>, std::sync::Arc<str>, Option<std::sync::Arc<str>>);
type Attrs = (Vec<LinkSpan>, Vec<rich::Atom>);

fn attrs_of(rt: &RichText) -> Attrs {
    let mut links: Vec<LinkSpan> = Vec::new();
    for r in &rt.runs {
        if r.range.is_empty() {
            continue;
        }
        let Some(u) = &r.style.link else { continue };
        match links.last_mut() {
            Some((rg, lu, lt)) if rg.end == r.range.start && lu == u && *lt == r.style.link_title => rg.end = r.range.end,
            _ => links.push((r.range.clone(), u.clone(), r.style.link_title.clone())),
        }
    }
    (links, rt.atoms.clone())
}

/// 葉 `b` の、見た目のほかに変えてはいけないもの (段落・見出し・セル。ほかは空)
fn attrs(b: &Block) -> Attrs {
    match &b.kind {
        BlockKind::Heading { inlines, .. } | BlockKind::Paragraph { inlines } => attrs_of(&RichText::from_inlines(inlines)),
        _ => (Vec::new(), Vec::new()),
    }
}

/// 段落・見出し・セルの、一致を置き換えた後の文字と書式。入れた文字の書式は、消した最初の文字のもの
/// (HTML の印は外す)。一致ごとに段落全体を作り直さず、一度に組み立てる
fn expected_rt(job: &Job, repl: &str) -> RichText {
    let old = RichText::from_inlines(&job.inlines);
    let map = idx_map(&job.t);
    let cs: Vec<char> = old.text.chars().collect();
    let mut text = String::with_capacity(old.text.len() + repl.len() * job.targets.len());
    // 書式は塊のまま組み立てる (置き換える文字ごとに書式を複製しない)
    let (mut runs, mut n) = (Vec::new(), 0usize);
    let copy = |runs: &mut Vec<rich::Run>, n: &mut usize, a: usize, b: usize| {
        let k = old.runs.partition_point(|r| r.range.end <= a);
        for r in old.runs[k..].iter().take_while(|r| r.range.start < b) {
            let (s, e) = (r.range.start.max(a), r.range.end.min(b));
            if s < e {
                rich::push_style(runs, n, &r.style, e - s);
            }
        }
    };
    let rlen = repl.chars().count();
    let mut last = 0usize;
    for r in &job.targets {
        let si = map[r.start];
        let ei = si + r.len();
        text.extend(&cs[last..si]);
        copy(&mut runs, &mut n, last, si);
        let k = old.runs.partition_point(|x| x.range.end <= si);
        let mut style = old.runs.get(k).filter(|x| x.range.start <= si).map(|x| x.style.clone()).unwrap_or_default();
        style.raw_html = false;
        text.push_str(repl);
        rich::push_style(&mut runs, &mut n, &style, rlen);
        last = ei;
    }
    text.extend(&cs[last..]);
    copy(&mut runs, &mut n, last, cs.len());
    RichText { text, runs, atoms: old.atoms.clone() }
}

/// 葉の書き換え方
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum How {
    /// 原文の文字をそのまま差し替える
    Literal,
    /// ブロックを書き直す
    Rewrite,
    /// 置き換えない
    Skip,
}

struct Job {
    leaf_index: usize,
    /// 葉の原文の範囲 (元の全文)
    src: Range<usize>,
    kind: Kind,
    /// 葉の文字
    t: String,
    /// 段落・見出し・セルの行内の要素 (書き直し用。コードは空)
    inlines: Vec<Inline>,
    /// 置き換える一致 (本文の位置。昇順・重ならない)
    targets: Vec<Range<usize>>,
    /// その葉の全一致における順番 (元の Markdown と見える文字を対応させる)
    ordinals: Vec<usize>,
    match_count: usize,
    how: How,
}

/// 原文の差し替え (元の全文のバイト範囲 → 新しい文字)
type Splice = (Range<usize>, String);

/// 原文の文字をそのまま差し替える。ブロックの原文の中の、見える文字の所 (`spans`) にある一致を数え、
/// プレビューの一致の数と違えば `None`
fn literal(text: &str, spans: &[Range<usize>], job: &Job, matcher: &Matcher, repl: &str) -> Option<Vec<Splice>> {
    let src = job.src.start.min(text.len())..job.src.end.min(text.len());
    let mut occ = Vec::with_capacity(job.targets.len());
    let mut ordinal = 0usize;
    let mut selected = 0usize;
    matcher.for_each(&text[src.clone()], |s, e| {
        let (a, b) = (src.start + s, src.start + e);
        // 見える文字の所に収まる一致だけ (リンクの行き先などの一致は数えない)
        let i = spans.partition_point(|r| r.end < b);
        if spans.get(i).is_some_and(|r| r.start <= a && b <= r.end) {
            if job.ordinals.get(selected) == Some(&ordinal) {
                let mut value = repl.to_string();
                if matches!(job.kind, Kind::Cell { .. }) && b == src.end {
                    tableops::protect_separator(text, b, &mut value);
                }
                occ.push((a..b, value));
                selected += 1;
            }
            ordinal += 1;
        }
        true
    });
    if ordinal != job.match_count || selected != job.targets.len() {
        return None;
    }
    Some(occ)
}

/// ブロックを書き直す (プレビューの編集と同じ書き戻し)。差し替えは、ブロックのある行だけを書き直して、
/// 変わった所だけにする
fn rewrite(text: &str, job: &Job, repl: &str, limit: usize, fences: &crate::markdown::parse::Fences) -> Result<Option<Vec<Splice>>, ()> {
    let len = text.len();
    let (s0, e0) = (job.src.start.min(len), job.src.end.min(len));
    // 表セルは非空なら本文範囲だけ差し替え、同じ行の別セルを複製しない
    let (w0, w1) = if matches!(job.kind, Kind::Cell { .. }) {
        (s0, e0)
    } else {
        let w0 = ops::line_start(text, s0);
        let w1 = if e0 > s0 && text[..e0].ends_with('\n') {
            e0
        } else {
            text[e0..].find('\n').map_or(len, |i| e0 + i + 1)
        };
        (w0, w1)
    };
    let win = &text[w0..w1];
    let s = s0 - w0..e0 - w0;
    let new = match job.kind {
        Kind::Code => {
            let prefix = ops::prefix_for(win, s.start);
            let line_count = job
                .t
                .matches('\n')
                .count()
                .saturating_add(repl.matches('\n').count().saturating_mul(job.targets.len()))
                .saturating_add(1);
            let body_bytes = job.t.len().saturating_add(repl.len().saturating_mul(job.targets.len()));
            if body_bytes.saturating_add(prefix.len().saturating_mul(line_count)).saturating_add(text.len()) > limit {
                return Err(());
            }
            let buf = replaced(&job.t, &job.targets, repl);
            let shape = ops::code_shape_with(text, &job.src, |at| fences.closes(&job.src, at));
            ops::write_code_window(text, &job.src, w0..w1, &prefix, &buf, None, shape).0
        }
        Kind::Rich(_) | Kind::Cell { .. } => {
            let rt = expected_rt(job, repl);
            if !rt.link_output_fits(limit) {
                return Err(());
            }
            let prefix = if matches!(job.kind, Kind::Rich(_)) { ops::prefix_for(win, s.start) } else { String::new() };
            let markdown_bytes = rt
                .text
                .len()
                .saturating_mul(8)
                .saturating_add(rt.runs.len().saturating_mul(128))
                .saturating_add(rt.atoms.len().saturating_mul(64));
            let markdown_lines = rt.text.matches('\n').count().saturating_add(rt.runs.len()).saturating_add(1);
            let prefix_bytes = prefix.len().saturating_mul(markdown_lines);
            if text.len().saturating_add(markdown_bytes).saturating_add(prefix_bytes) > limit {
                return Err(());
            }
            if rt.text.trim().is_empty() && rt.atoms.is_empty() && !matches!(job.kind, Kind::Cell { .. }) {
                // ブロックが空になる置き換えはしない (ブロックを消すことになる)
                return Ok(None);
            }
            let mut conv = Conventions::detect(&win[s.clone()]);
            if let Kind::Rich(level) = job.kind {
                let body = body_of(level, &rt, &conv);
                let body = ops::with_prefix(&body, &prefix);
                rich::replace_block_source(win, s, &body).0
            } else {
                conv.hard_break = rich::HardBreak::Backslash;
                let body = if rt.text.trim().is_empty() && rt.atoms.is_empty() {
                    String::new()
                } else {
                    tableops::cell_markdown(&rt.to_markdown(&conv))
                };
                // 本文の外の区切りを見て空白を補う。同じ行の他セルは複製しない。
                let Kind::Cell { first, last_header } = job.kind else { unreachable!() };
                let (range, value, _) = tableops::cell_value(text, s0..e0, &body, first, last_header);
                if range != (s0..e0) {
                    return Ok(None);
                }
                value
            }
        }
    };
    // 変わった所だけにする (同じ行の別のセルの書き換えと重ならないように)
    let (a, b) = (win.as_bytes(), new.as_bytes());
    let mut p = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    while !win.is_char_boundary(p) || !new.is_char_boundary(p) {
        p -= 1;
    }
    let max_suf = a.len().min(b.len()) - p;
    let mut q = a.iter().rev().zip(b.iter().rev()).take(max_suf).take_while(|(x, y)| x == y).count();
    while !win.is_char_boundary(a.len() - q) || !new.is_char_boundary(b.len() - q) {
        q -= 1;
    }
    if p == a.len() && p == b.len() {
        return Ok(Some(Vec::new()));
    }
    Ok(Some(vec![(w0 + p..w0 + a.len() - q, new[p..b.len() - q].to_string())]))
}

/// ブロックの構造 (入れ物と葉の種類の並び)。書き換えで、ほかのブロックの構造が変わっていないかを見る
fn shape<'a>(text: &'a str, blocks: &[Block], out: &mut Vec<u8>, tails: &mut Vec<&'a str>) {
    for b in blocks {
        match &b.kind {
            BlockKind::Heading { level, .. } => out.push(b'0' + level),
            BlockKind::Paragraph { .. } => out.push(b'p'),
            BlockKind::Code { .. } => out.push(b'c'),
            BlockKind::Quote { blocks } => {
                out.push(b'q');
                shape(text, blocks, out, tails);
                out.push(b')');
            }
            BlockKind::List { ordered, items, .. } => {
                out.push(if *ordered { b'o' } else { b'l' });
                for it in items {
                    out.push(b'i');
                    shape(text, &it.blocks, out, tails);
                    out.push(b')');
                }
                out.push(b')');
            }
            BlockKind::Table { cells, .. } => {
                tails.extend(tableops::row_tails(text, b));
                out.push(b't');
                for row in cells {
                    out.push(b'r');
                    out.extend(std::iter::repeat_n(b'.', row.len()));
                }
                out.push(b')');
            }
            BlockKind::Rule => out.push(b'-'),
            BlockKind::Math { .. } => out.push(b'm'),
            BlockKind::Html { .. } => out.push(b'h'),
            BlockKind::Footnote { blocks, .. } => {
                out.push(b'f');
                shape(text, blocks, out, tails);
                out.push(b')');
            }
        }
    }
}

/// 置換で、一致 1 件ごとに持つものの大きさの見積もり (一致の一覧・葉ごとの一覧・差し替えの一覧と
/// ずれの累計。置換語の文字は別に数える)
pub const HIT_BYTES: usize = 160;

/// 置換で、一致を含む葉 1 つごとに持つものの大きさの見積もり (葉の一覧・書き換えの仕事・解析し直した
/// 文書の葉など。葉の文字の写しは別に数える)
pub const LEAF_BYTES: usize = 1024;

/// 文書のすべての一致の数と、一致を含む葉の数 (一覧は作らない。上限超過時は上限 + 1)
fn count_all_with_limit(doc: &MdDoc, q: &str, cs: bool, limit: usize) -> (usize, usize) {
    if q.is_empty() {
        return (0, 0);
    }
    let matcher = Matcher::new(q, cs);
    let max_hits = limit / HIT_BYTES;
    let max_leaves = limit / LEAF_BYTES;
    let (mut hits, mut matched_leaves, mut seen_leaves, mut limit_exceeded) = (0usize, 0usize, 0usize, false);
    let _ = visit_leaves(&doc.blocks, &mut |l| {
        seen_leaves += 1;
        if seen_leaves > max_leaves {
            limit_exceeded = true;
            return false;
        }
        if let Some(t) = leaf_text(l.b) {
            let (n, exceeded) = count_in(&t, &matcher, max_hits.saturating_sub(hits));
            hits = hits.saturating_add(n);
            if n > 0 {
                matched_leaves += 1;
            }
            if exceeded {
                limit_exceeded = true;
                return false;
            }
        }
        true
    });
    if limit_exceeded { (max_hits.saturating_add(1), max_leaves.saturating_add(1)) } else { (hits, matched_leaves) }
}

/// 文書のすべての一致の数と、一致を含む葉の数 (一覧は作らない。上限超過時は上限 + 1)
pub fn count_all(doc: &MdDoc, q: &str, cs: bool) -> (usize, usize) {
    count_all_with_limit(doc, q, cs, crate::search::MAX_REPLACE_RESULT)
}

/// 文書のすべての一致 (プレビューの描画の検索と同じ数え方)
pub fn find_all(doc: &MdDoc, q: &str, cs: bool) -> Vec<(HitKey, Range<usize>)> {
    let mut out = Vec::new();
    if q.is_empty() {
        return out;
    }
    let matcher = Matcher::new(q, cs);
    let _ = visit_leaves(&doc.blocks, &mut |l| {
        if let Some(t) = leaf_text(l.b) {
            visit_match_ranges(&t, &matcher, |r| {
                out.push((HitKey { start: l.b.src.start, idx: 0 }, r));
                true
            });
        }
        true
    });
    out
}

/// 通常の差し替え・書き直し・取りやめの検証を確保し、小さな文書でも再試行を有限にする。
fn retry_budget(cost: usize, limit: usize) -> usize {
    limit.saturating_mul(4).min(cost.saturating_mul(16))
}

/// 一致 `targets` (プレビューの一致の識別と本文の位置) を `repl` に置き換えた全文を作る。
/// `doc` は `text` を解析したもの。`q`・`cs` は一致を探した検索語と、大文字小文字の区別
/// 置き換えた結果が `limit` バイトを超えそうなら、全文を作らずに `too_large` を返す
pub fn replace_hits(text: &str, doc: &MdDoc, targets: &[(HitKey, Range<usize>)], q: &str, cs: bool, repl: &str, limit: usize) -> Replaced {
    if targets.is_empty() || q.is_empty() {
        return Replaced { text: text.to_string(), done: 0, failed: 0, edit: None, too_large: false };
    }
    // 大きさの見積もり (書き直しでは記号のエスケープなどで増えるので、置き換える文字の 2 倍と少しまで見込む。
    // 一致ごとに持つ一覧の分も足す)
    let grow = repl.len().saturating_mul(2).saturating_add(HIT_BYTES);
    let Some(target_cost) = targets.len().checked_mul(grow) else {
        return Replaced { text: text.to_string(), done: 0, failed: 0, edit: None, too_large: true };
    };
    let Some(base_cost) = text.len().checked_add(target_cost) else {
        return Replaced { text: text.to_string(), done: 0, failed: 0, edit: None, too_large: true };
    };
    if base_cost > limit {
        return Replaced { text: text.to_string(), done: 0, failed: 0, edit: None, too_large: true };
    }
    // 葉の一覧・検索用の索引・再解析結果を作る前に、文書全体の葉数を見積もる
    let max_leaves = limit.saturating_sub(base_cost) / LEAF_BYTES;
    if count_leaves_until(&doc.blocks, max_leaves) > max_leaves {
        return Replaced { text: text.to_string(), done: 0, failed: 0, edit: None, too_large: true };
    }
    let repl: String = repl.replace("\r\n", "\n").chars().filter(|&c| c != ATOM_CHAR).collect();
    let repl_chars_len = repl.chars().count();
    let matcher = Matcher::new(q, cs);
    let mut ls = Vec::new();
    leaves(&doc.blocks, &mut ls);
    let mut by_start: HashMap<usize, usize> = HashMap::new();
    for (i, l) in ls.iter().enumerate() {
        by_start.entry(l.b.src.start).or_insert(i);
    }
    let (mut failed, mut same) = (0usize, 0usize);
    // 置換中の作業域は葉ごとに解放する。描画時に残るのは異なる組版結果の分。
    let mut retained_growth = 0usize;
    let mut shared = std::collections::HashSet::new();
    // 葉ごとにまとめる (葉の番号 → 一致)
    let mut groups: Vec<(usize, Vec<Range<usize>>)> = Vec::new();
    let mut gi: HashMap<usize, usize> = HashMap::new();
    for (k, r) in targets {
        match by_start.get(&k.start).filter(|_| k.idx == 0) {
            Some(&li) => {
                let g = *gi.entry(li).or_insert_with(|| {
                    groups.push((li, Vec::new()));
                    groups.len() - 1
                });
                groups[g].1.push(r.clone());
            }
            None => failed += 1,
        }
    }
    drop(gi);
    drop(by_start);
    let mut jobs: Vec<Job> = Vec::with_capacity(groups.len());
    for (li, mut rs) in groups {
        let l = &ls[li];
        let Some(t) = leaf_text(l.b) else {
            failed += rs.len();
            continue;
        };
        rs.sort_unstable_by_key(|r| (r.start, r.end));
        rs.dedup();
        let n = rs.len();
        // 全一致を配列化せず、今の検索結果にある対象位置だけを残す
        let (current, ordinals, match_count) = current_targets(&t, &matcher, &rs);
        drop(rs);
        failed += n - current.len();
        // 一致した文字が置き換える文字と同じなら、書き換えない (書き直しで書式などが変わらないように)。
        // 置き換えたものとして数える
        let mut active = Vec::with_capacity(current.len());
        let mut active_ordinals = Vec::with_capacity(ordinals.len());
        for ((r, ordinal), bytes) in current.iter().zip(ordinals).zip(target_bytes(&t, &current)) {
            if t[bytes] == repl {
                same += 1;
            } else {
                active.push(r.clone());
                active_ordinals.push(ordinal);
            }
        }
        if active.is_empty() {
            continue;
        }
        let old_chars = t.chars().count();
        let cut = active.iter().map(|r| r.len()).sum::<usize>();
        let new_chars = old_chars.saturating_sub(cut).saturating_add(active.len().saturating_mul(repl_chars_len));
        let growth = new_chars.saturating_sub(old_chars);
        // 600 字 × 1000 件での egui 0.29 のピーク増分は、折り返さないコードで
        // 約 176 B/字、別々の段落で約 190 B/字。同一内容の段落は Galley を共有する。
        // 同じ幅・書式であると判断できる、文書直下の同じ原文を全件置換する場合だけまとめる。
        let repeated = growth > 0 && active.len() == match_count && l.kind == Kind::Rich(None)
            && doc.blocks.binary_search_by_key(&l.b.src.start, |b| b.src.start)
                .is_ok_and(|i| std::ptr::eq(&doc.blocks[i], l.b))
            && text.get(l.b.src.clone()).is_some_and(|src| !shared.insert(src.trim_end_matches(['\r', '\n'])));
        if !repeated {
            let per_char = if l.kind == Kind::Code { 176 } else { 192 };
            retained_growth = retained_growth.saturating_add(growth.saturating_mul(per_char));
        }
        let work = if l.kind == Kind::Code {
            // コードは書式の配列を作らず、書き戻し用の文字列を作る。
            active.len().saturating_mul(repl.len()).saturating_mul(3)
        } else {
            old_chars.max(new_chars).saturating_mul(4 * std::mem::size_of::<rich::RichStyle>())
        };
        if work > limit || base_cost.saturating_add(retained_growth) > limit {
            return Replaced { text: text.to_string(), done: 0, failed: 0, edit: None, too_large: true };
        }
        let inlines = match &l.b.kind {
            BlockKind::Heading { inlines, .. } | BlockKind::Paragraph { inlines } => inlines.clone(),
            _ => Vec::new(),
        };
        jobs.push(Job {
            leaf_index: li,
            src: l.b.src.clone(),
            kind: l.kind,
            t,
            inlines,
            targets: active,
            ordinals: active_ordinals,
            match_count,
            how: How::Literal,
        });
    }
    drop(shared);
    drop(ls);
    if jobs.is_empty() {
        return Replaced { text: text.to_string(), done: same, failed, edit: None, too_large: false };
    }
    let (spans, fences) = crate::markdown::parse::literal_spans(text);
    let mut old_shape = Vec::new();
    let mut old_tails = Vec::new();
    shape(text, &doc.blocks, &mut old_shape, &mut old_tails);
    // 確かめて、だめな葉の書き換え方を替えながら繰り返す (葉ごとに高々 2 回替わるので終わる)
    // 文書全体の照合で毎回 1 葉だけ失敗する場合も、葉数に比例する回数の再解析はしない。
    let mut remaining_work = retry_budget(base_cost, limit);
    let result = loop {
        let Some(left) = remaining_work.checked_sub(base_cost) else {
            return Replaced { text: text.to_string(), done: 0, failed: 0, edit: None, too_large: true };
        };
        remaining_work = left;
        // 葉ごとの差し替え
        let mut all: Vec<(Splice, usize)> = Vec::with_capacity(targets.len());
        // 置き換えた後の大きさ (書き直しで、参照リンクの行き先などを書き出して増える分も数える)
        let mut size = text.len();
        for (ji, job) in jobs.iter_mut().enumerate() {
            let sp = loop {
                let r = match job.how {
                    How::Literal => Ok(literal(text, &spans, job, &matcher, &repl)),
                    How::Rewrite => rewrite(text, job, &repl, limit, &fences),
                    How::Skip => break Vec::new(),
                };
                match r {
                    Ok(Some(v)) => break v,
                    Ok(None) => job.how = if job.how == How::Literal { How::Rewrite } else { How::Skip },
                    Err(()) => return Replaced { text: text.to_string(), done: 0, failed: 0, edit: None, too_large: true },
                }
            };
            for (r, n) in &sp {
                size = (size + n.len()).saturating_sub(r.len());
            }
            if size > limit {
                return Replaced { text: text.to_string(), done: 0, failed: 0, edit: None, too_large: true };
            }
            all.extend(sp.into_iter().map(|s| (s, ji)));
        }
        all.sort_unstable_by_key(|((r, _), ji)| (r.start, r.end, *ji));
        // 重なる差し替えは、後ろの葉を書き直しに替える (書き直しなら置き換えない)
        let mut clashes: Vec<usize> = all.windows(2).filter(|w| w[1].0 .0.start < w[0].0 .0.end).map(|w| w[1].1).collect();
        if !clashes.is_empty() {
            clashes.sort_unstable();
            clashes.dedup();
            for ji in clashes {
                let job = &mut jobs[ji];
                job.how = if job.how == How::Literal { How::Rewrite } else { How::Skip };
            }
            continue;
        }
        let mut out = String::with_capacity(size);
        let mut last = 0usize;
        for ((r, s), _) in &all {
            out.push_str(&text[last..r.start]);
            out.push_str(s);
            last = r.end;
        }
        out.push_str(&text[last..]);
        // 解析し直して確かめる
        let Some(nd) = crate::markdown::parse::parse_for_replace(&out) else {
            return Replaced { text: text.to_string(), done: 0, failed: 0, edit: None, too_large: true };
        };
        let max_output_leaves = limit.saturating_sub(out.len()) / LEAF_BYTES;
        if count_leaves_until(&nd.blocks, max_output_leaves) > max_output_leaves {
            return Replaced { text: text.to_string(), done: 0, failed: 0, edit: None, too_large: true };
        }
        let mut nls = Vec::new();
        leaves(&nd.blocks, &mut nls);
        let nmap: HashMap<usize, &Leaf> = nls.iter().map(|l| (l.b.src.start, l)).collect();
        let mut bad: Vec<usize> = Vec::new();
        // 差し替えのずれの累計 (差し替えは昇順で重ならないので、終わりの位置も昇順)
        let mut acc: Vec<isize> = Vec::with_capacity(all.len() + 1);
        acc.push(0);
        for ((r, s), _) in &all {
            acc.push(acc[acc.len() - 1] + s.len() as isize - r.len() as isize);
        }
        for (ji, job) in jobs.iter().enumerate() {
            if job.how == How::Skip {
                continue;
            }
            // 葉の前の差し替えで、開始位置がずれる
            let k = all.partition_point(|((r, _), _)| r.end <= job.src.start && r.start < job.src.start);
            let ns = (job.src.start as isize + acc[k]) as usize;
            let want = replaced(&job.t, &job.targets, &repl);
            // 空になったセルの位置は区切りや余白の補完でずれる。表は解析順で対応させる。
            let candidate = if matches!(job.kind, Kind::Cell { .. }) {
                nls.get(job.leaf_index)
            } else {
                nmap.get(&ns).copied()
            };
            let ok = candidate.is_some_and(|l| {
                l.kind == job.kind
                    && leaf_text(l.b).as_deref() == Some(want.as_str())
                    && (job.kind == Kind::Code || attrs_of(&expected_rt(job, &repl)) == attrs(l.b))
            });
            if !ok {
                bad.push(ji);
            }
        }
        if bad.is_empty() {
            let mut new_shape = Vec::new();
            let mut new_tails = Vec::new();
            shape(&out, &nd.blocks, &mut new_shape, &mut new_tails);
            // 補完セルは同じ開始位置を共有する。再解析後も行・列の順に照合する。
            let mut next = nls.iter();
            let intact = old_tails.is_empty() || visit_leaves(&doc.blocks, &mut |old| {
                let Some(new) = next.next() else { return false };
                if !matches!(old.kind, Kind::Cell { .. }) {
                    return true;
                }
                let src = &old.b.src;
                let i = all.partition_point(|((r, _), _)| r.start < src.start);
                let changed = all.get(i).is_some_and(|(_, ji)| jobs[*ji].src == *src);
                changed || (old.b.kind == new.b.kind && text[src.clone()] == out[new.b.src.clone()])
            });
            if new_shape != old_shape || !tableops::tails_preserved(&old_tails, &new_tails) || !intact {
                // どの葉のせいか分からないので、すべての葉の書き換え方を替える
                bad = (0..jobs.len()).filter(|&ji| jobs[ji].how != How::Skip).collect();
            }
        }
        if bad.is_empty() {
            break (out, all);
        }
        for ji in bad {
            let job = &mut jobs[ji];
            job.how = if job.how == How::Literal { How::Rewrite } else { How::Skip };
        }
    };
    let (out, all) = result;
    let mut done = same;
    for job in &jobs {
        if job.how == How::Skip {
            failed += job.targets.len();
        } else {
            done += job.targets.len();
        }
    }
    let edit = match (all.first(), all.last()) {
        (Some(((f, _), _)), Some(((l, _), _))) => {
            let range = f.start..l.end;
            let delta: isize = all.iter().map(|((r, s), _)| s.len() as isize - r.len() as isize).sum();
            Some((range.clone(), (range.len() as isize + delta) as usize))
        }
        _ => None,
    };
    Replaced { text: out, done, failed, edit, too_large: false }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(text: &str, q: &str, repl: &str) -> Replaced {
        let doc = crate::markdown::parse(text);
        let hits = find_all(&doc, q, false);
        replace_hits(text, &doc, &hits, q, false, repl, usize::MAX)
    }

    #[test]
    fn review5_batch_fences() {
        use crate::markdown::parse::FENCE_SCANS;
        for prefix in ["", "> "] {
            let src = format!("{prefix}~~~\n{prefix}old\n{prefix}~~~\n\n").repeat(150);
            FENCE_SCANS.with(|n| n.set(0));
            let r = all(&src, "old", "~~~");
            assert_eq!(r.done, 150);
            assert_eq!(r.text, format!("{prefix}~~~~\n{prefix}~~~\n{prefix}~~~~\n\n").repeat(150));
            let scans = FENCE_SCANS.with(|n| n.get());
            assert!(scans <= 1, "{scans}");
        }
    }

    /// リンクの行き先 (参照・自動リンク) は変えない: 見た目の文字だけを替えて、行き先は元のまま書き直す
    #[test]
    fn keeps_link_destinations() {
        let r = all("[abc]\n\n[abc]: /a\n[xyz]: /b\n", "abc", "xyz");
        assert_eq!(r.text, "[xyz](/a)\n\n[abc]: /a\n[xyz]: /b\n");
        let r = all("see <https://abc.com> x\n", "abc", "xyz");
        assert_eq!(r.text, "see [https://xyz.com](https://abc.com) x\n");
        assert_eq!(r.done, 1);
    }

    /// 同じ行き先のリンクが前後にあっても、参照リンクの行き先が替わるのを見逃さない
    #[test]
    fn keeps_link_destinations_among_links() {
        let r = all("[one](/a) [abc] [two](/b)\n\n[abc]: /a\n[xyz]: /b\n", "abc", "xyz");
        assert_eq!(r.text, "[one](/a) [xyz](/a) [two](/b)\n\n[abc]: /a\n[xyz]: /b\n");
        // 隣り合うリンク (境目がずれる)
        let r = all("[one](/a)[abc][][two](/b)\n\n[abc]: /a\n[xyz]: /b\n", "abc", "xyz");
        // (書き直しで、同じ行き先の隣り合うリンクは 1 つにまとまる。行き先と見た目は同じ)
        assert_eq!(r.text, "[onexyz](/a)[two](/b)\n\n[abc]: /a\n[xyz]: /b\n");
    }

    /// リンクの文字を空にしても、ほかの一致は置き換える
    #[test]
    fn emptying_link_text() {
        let r = all("text [abc](url) abc end\n", "abc", "");
        assert_eq!(r.done, 2, "{r:?}");
        assert!(!r.text.contains("abc"), "{}", r.text);
    }

    /// 同じ文字への置換は、書式もほかの書き方も変えない
    #[test]
    fn same_text_keeps_source() {
        for t in ["a**b**c abc\n", "a**b**c [untouched][t]\n\n[t]: /test\n"] {
            let r = all(t, "abc", "abc");
            assert_eq!(r.text, t);
            assert_eq!((r.done, r.failed), (if t.starts_with("a**b**c abc") { 2 } else { 1 }, 0));
        }
        // 大文字小文字を区別しないときは、一致した文字と比べる (替える)
        let r = all("ABC\n", "abc", "abc");
        assert_eq!(r.text, "abc\n");
    }

    /// 書き直しで参照リンクの行き先を書き出して増える分も、大きさの上限に数える
    #[test]
    fn size_limit_counts_rewrites() {
        // 行き先を長くする: 書式の見積もり (段落の文字は 100 ほど) は上限の内で、書き直しで行き先を
        // 書き出した本文が上限を超える
        let long = "/".to_string() + &"x".repeat(20000);
        let text = "[a**b**c][x] ".repeat(20) + "\n\n[x]: " + &long + "\n";
        let doc = crate::markdown::parse(&text);
        let hits = find_all(&doc, "abc", false);
        assert_eq!(hits.len(), 20);
        // (一致ごとに持つ一覧の見積もり 20 × (HIT_BYTES + 2) は上限の内)
        let r = replace_hits(&text, &doc, &hits, "abc", false, "z", text.len() + 5000);
        assert!(r.too_large);
        assert_eq!(r.text, text);
    }

    /// 長い置換語でも、書式 (リンクの行き先) を文字ごとに複製しない
    #[test]
    fn long_replacement_in_link_keeps_runs_small() {
        let text = format!("[a**b**c](/{})\n", "x".repeat(4096));
        let doc = crate::markdown::parse(&text);
        let hits = find_all(&doc, "abc", false);
        let mut ls = Vec::new();
        leaves(&doc.blocks, &mut ls);
        let BlockKind::Paragraph { inlines } = &ls[0].b.kind else { panic!() };
        let job = Job {
            leaf_index: 0,
            src: ls[0].b.src.clone(),
            kind: Kind::Rich(None),
            t: leaf_text(ls[0].b).unwrap(),
            inlines: inlines.clone(),
            targets: vec![hits[0].1.clone()],
            ordinals: vec![0],
            match_count: 1,
            how: How::Rewrite,
        };
        let rt = expected_rt(&job, &"b".repeat(100_000));
        assert_eq!(rt.runs.len(), 1, "{:?}", rt.runs.iter().map(|r| r.range.clone()).collect::<Vec<_>>());
        assert_eq!(rt.runs[0].range, 0..100_000);
    }

    /// 長いリンクの行き先の中を長い文字に置き換えて、書き直し (Markdown への書き出し) まで通しても、
    /// 書式の行き先を文字ごとに複製しない (行き先は共有の文字列)
    #[test]
    fn long_replacement_in_link_through_rewrite() {
        let text = format!("[a**b**c](/{})\n", "x".repeat(4096));
        let r = all(&text, "abc", &"b".repeat(200_000));
        assert_eq!(r.done, 1);
        assert!(r.text.starts_with("[bbbb"), "{}", &r.text[..20]);
        assert!(r.text.contains(&"x".repeat(4096)));
    }

    /// 書き直しの葉の文字が、置き換えると多くなりすぎるなら、書式を作る前に断る
    #[test]
    fn rewrite_too_many_chars_is_too_large() {
        let text = "a**b**c ".repeat(100) + "\n";
        let doc = crate::markdown::parse(&text);
        let hits = find_all(&doc, "abc", false);
        assert_eq!(hits.len(), 100);
        let repl = "x".repeat(1000);
        // 結果は 10 万文字ほど (上限 4 MB 以内) だが、書式は 10 万 × 書式の大きさ × 4 で上限を超える
        let r = replace_hits(&text, &doc, &hits, "abc", false, &repl, 4 << 20);
        assert!(r.too_large);
        assert_eq!(r.text, text);
        // 原文をそのまま差し替えられる (書き直さない) 段落でも同じ (置き換えた後の描画で書式を作る)
        let text = "abc ".repeat(100) + "\n";
        let doc = crate::markdown::parse(&text);
        let hits = find_all(&doc, "abc", false);
        let r = replace_hits(&text, &doc, &hits, "abc", false, &repl, 4 << 20);
        assert!(r.too_large);
        // 消す文字を差し引いて見積もる: 同じ長さへの置換は、文字数が増えないので断らない
        let text = "a".repeat(2000) + "**b**c\n";
        let doc = crate::markdown::parse(&text);
        let q = "a".repeat(2000) + "bc";
        let hits = find_all(&doc, &q, false);
        assert_eq!(hits.len(), 1);
        let lim = 2002 * 4 * std::mem::size_of::<rich::RichStyle>() + 10;
        let r = replace_hits(&text, &doc, &hits, &q, false, &"x".repeat(2002), lim.max(text.len() * 3));
        assert!(!r.too_large);
        assert_eq!(r.done, 1);
    }

    /// 件数だけ数える (一覧と同じ数え方)。リンクの行き先は、行内の要素ごとに複製しない
    #[test]
    fn count_all_and_shared_link() {
        let text = "# abc\n\nabc [abc](/u) ![abc](i.png) abc\n\n| abc |\n|---|\n| abc |\n\n```\nabc\n```\n";
        let doc = crate::markdown::parse(text);
        assert_eq!(count_all(&doc, "abc", false), (find_all(&doc, "abc", false).len(), 5));
        let text = format!("[{}](/{})\n", "`x` ".repeat(50), "x".repeat(1000));
        let doc = crate::markdown::parse(&text);
        let BlockKind::Paragraph { inlines } = &doc.blocks[0].kind else { panic!() };
        let links: Vec<&std::sync::Arc<str>> = inlines
            .iter()
            .filter_map(|i| match i {
                Inline::Text { style, .. } => style.link.as_ref(),
                _ => None,
            })
            .collect();
        assert!(links.len() > 50);
        assert!(links.iter().all(|l| std::sync::Arc::ptr_eq(l, links[0])), "同じ行き先を共有する");
    }

    #[test]
    fn count_all_stops_at_small_budget() {
        let doc = crate::markdown::parse("aaaaaaa\n");
        let (hits, leaves) = count_all_with_limit(&doc, "a", false, LEAF_BYTES);
        assert_eq!(hits, LEAF_BYTES / HIT_BYTES + 1);
        assert_eq!(leaves, 2);

        let doc = crate::markdown::parse("a\n\na\n\na\n");
        let limit = 2 * LEAF_BYTES;
        let (hits, leaves) = count_all_with_limit(&doc, "a", false, limit);
        assert_eq!(hits, limit / HIT_BYTES + 1);
        assert_eq!(leaves, limit / LEAF_BYTES + 1);
    }

    #[test]
    fn replace_checks_leaf_budget_before_building_leaf_index() {
        let text = "a\n\n".repeat(5);
        let doc = crate::markdown::parse(&text);
        let hits = find_all(&doc, "a", false);
        let limit = text.len() + HIT_BYTES + 2 * LEAF_BYTES;
        let r = replace_hits(&text, &doc, &hits[..1], "a", false, "z", limit);
        assert!(r.too_large);
        assert_eq!(r.text, text);
    }

    #[test]
    fn replacing_one_code_hit_does_not_store_all_candidates() {
        let text = format!("```\n{}\n```\n", "a".repeat(1000));
        let doc = crate::markdown::parse(&text);
        let hits = find_all(&doc, "a", false);
        assert_eq!(hits.len(), 1000);
        let limit = text.len() + 2 + HIT_BYTES + LEAF_BYTES;
        assert!(hits.len() * HIT_BYTES > limit);
        let r = replace_hits(&text, &doc, &hits[..1], "a", false, "z", limit);
        assert!(!r.too_large, "{r:?}");
        assert_eq!(r.done, 1);
        assert!(r.text.contains(&format!("z{}", "a".repeat(999))));
    }

    #[test]
    fn replacement_growth_is_budgeted_across_leaves() {
        let text = "a1\n\na2\n\na3\n\n".to_owned();
        let doc = crate::markdown::parse(&text);
        let hits = find_all(&doc, "a", false);
        let r = replace_hits(&text, &doc, &hits, "a", false, &"x".repeat(20), 8 * 1024);
        assert!(r.too_large);
        assert_eq!(r.text, text);
        // 同じ組版を 3 回使う場合は 1 回分で足りる。
        let text = "a1\n\n".repeat(3);
        let doc = crate::markdown::parse(&text);
        let hits = find_all(&doc, "a", false);
        let r = replace_hits(&text, &doc, &hits, "a", false, &"x".repeat(20), 8 * 1024);
        assert!(!r.too_large);
        assert_eq!(r.done, 3);
    }

    #[test]
    fn replacement_growth_in_many_paragraphs_fits_budget() {
        let text = "TOKEN\n\n".repeat(5000);
        let doc = crate::markdown::parse(&text);
        let hits = find_all(&doc, "TOKEN", false);
        let repl = "x".repeat(600);
        let r = replace_hits(&text, &doc, &hits, "TOKEN", false, &repl, crate::search::MAX_REPLACE_RESULT);
        assert!(!r.too_large, "{}", r.text.len());
        assert_eq!(r.done, 5000);
        assert_eq!(r.text.matches(&repl).count(), 5000);
    }

    #[test]
    fn replacement_growth_in_code_fits_budget() {
        let text = format!("```\n{}\n```\n", "TOKEN\n".repeat(5000));
        let doc = crate::markdown::parse(&text);
        let hits = find_all(&doc, "TOKEN", false);
        let repl = "x".repeat(600);
        let r = replace_hits(&text, &doc, &hits, "TOKEN", false, &repl, crate::search::MAX_REPLACE_RESULT);
        assert!(!r.too_large, "{}", r.text.len());
        assert_eq!(r.done, 5000);
        assert_eq!(r.text.matches(&repl).count(), 5000);
    }

    #[test]
    fn rewrite_limits_retries_and_repeated_prefixes() {
        assert_eq!(retry_budget(100, 100) / 100, 4);
        assert_eq!(retry_budget(100, 10000) / 100, 16);
        let text = "> ".repeat(64) + "a**b**c\n";
        let doc = crate::markdown::parse(&text);
        let hits = find_all(&doc, "abc", true);
        assert_eq!(hits.len(), 1);
        let repl = "x\n".repeat(8);
        let r = replace_hits(&text, &doc, &hits, "abc", true, &repl, 65536);
        assert!(!r.too_large);
        let table = "| h | h |\n|---|---|\n| a**b**c | a**b**c |\n";
        assert_eq!(all(table, "abc", "x").text, "| h | h |\n|---|---|\n| x | x |\n");
    }

    #[test]
    fn replacement_byte_ranges_skip_atoms_without_index() {
        let text = format!("あ{ATOM_CHAR}𝒳xy{ATOM_CHAR}漢");
        assert_eq!(replaced(&text, &[1..3, 3..4, 4..5], "!"), format!("あ{ATOM_CHAR}!!{ATOM_CHAR}!"));
        assert_eq!(replaced(&text, &[], "!"), text);
    }

    /// 一致が多くても、件数に比例する時間で終わる (段落 1 つに全件・段落ごとに 1 件)
    #[test]
    fn many_hits_are_fast() {
        for text in ["a".repeat(20000) + "\n", "a\n\n".repeat(20000)] {
            let t0 = std::time::Instant::now();
            let r = all(&text, "a", "z");
            assert_eq!(r.done, 20000);
            assert!(t0.elapsed().as_secs_f64() < 2.0, "{:?}", t0.elapsed());
        }
        // 大きさの上限
        let doc = crate::markdown::parse("aaaa\n");
        let hits = find_all(&doc, "a", false);
        let r = replace_hits("aaaa\n", &doc, &hits, "a", false, "0123456789", 30);
        assert!(r.too_large);
        assert_eq!(r.text, "aaaa\n");
    }

    #[test]
    fn literal_keeps_markup_and_line_breaks() {
        let r = all("# abc\n\nx **abc** y\nabc z [abc](http://abc.example)\n", "abc", "QQ");
        assert_eq!(r.text, "# QQ\n\nx **QQ** y\nQQ z [QQ](http://abc.example)\n", "URL は替えない");
        assert_eq!((r.done, r.failed), (4, 0));
    }

    #[test]
    fn rewrites_when_the_match_spans_markup() {
        // `a**b**c` の `abc` は原文にそのままは無い: 段落を書き直す
        let r = all("x a**b**c y\n\nkeep\n", "abc", "Z");
        assert_eq!(r.text, "x Z y\n\nkeep\n");
        assert_eq!((r.done, r.failed), (1, 0));
        // エスケープを含む一致
        let r = all("a\\*b and a*b\n", "a*b", "c");
        assert_eq!(r.text, "c and c\n");
    }

    #[test]
    fn code_lists_quotes_and_cells() {
        let src = "- one abc\n- two\n\n> q abc\n\n```\nabc();\n```\n\n| h | abc |\n|---|---|\n| abc | x |\n";
        let r = all(src, "abc", "XY");
        assert_eq!(r.text, "- one XY\n- two\n\n> q XY\n\n```\nXY();\n```\n\n| h | XY |\n|---|---|\n| XY | x |\n");
        assert_eq!((r.done, r.failed), (5, 0));
    }

    #[test]
    fn review3_rewrite_cell_keeps_hidden_suffix() {
        let src = "> | h | h |\n> |---|---|\n> |a**b**c|y|保留\\|値 \t\n";
        let result = all(src, "abc", "z\\");
        assert_eq!((result.done, result.failed), (1, 0));
        assert!(result.text.ends_with(" |y|保留\\|値 \t\n"), "{:?}", result.text);
    }

    #[test]
    fn review3_replace_cell_before_pipe() {
        for ws in ["", " ", "\t"] {
            let src = format!("名前|パス|備考\r\n---|---|---\r\nA|C:\\work{ws}|使用中|非表示 \t\r\nB|D:\\work{ws}|保管中|work");
            let doc = crate::markdown::parse(&src);
            let hits = find_all(&doc, "work", false);
            assert_eq!(hits.len(), 2);
            for count in 1..=2 {
                let r = replace_hits(&src, &doc, &hits[..count], "work", false, "work\\", usize::MAX);
                assert_eq!((r.done, r.failed), (count, 0), "{:?}", r.text);
                let pad = if ws.is_empty() { " " } else { "" };
                assert_eq!(r.text, src.replacen("work", &format!("work\\{pad}"), count));
            }
        }
    }

    #[test]
    fn review4_list_fence_replacement() {
        for (parent, pre) in [("- 項目", "  "), ("1. 項目", "   "), ("> - 項目", ">   ")] {
            for mark in ["~~~", "```"] {
                for eol in ["\n", "\r\n"] {
                    let blank = if pre.starts_with('>') { ">" } else { "" };
                    let src = format!("{parent}\n{blank}\n{pre}  {mark}\n{pre}  old\n{pre}{mark}\n{pre}続き\n").replace('\n', eol);
                    let doc = crate::markdown::parse(&src);
                    let mut ls = Vec::new();
                    leaves(&doc.blocks, &mut ls);
                    let b = ls.iter().find(|l| l.kind == Kind::Code).unwrap().b;
                    let direct = ops::write_code(&src, &b.src, &ops::prefix_for(&src, b.src.start), mark, None).0;
                    let result = all(&src, "old", mark);
                    assert_eq!((result.done, result.failed), (1, 0), "{src:?}");
                    assert_eq!(result.text, direct);
                }
            }
        }
    }

    #[test]
    fn review4_every_cell_accepts_edits() {
        for width in 1..=4 {
            for (open, close) in [("", ""), ("|", "|"), ("", "|"), ("|", "")] {
                if width == 1 && (open.is_empty() || close.is_empty()) {
                    continue;
                }
                for ws in [" ", "", "  ", "\t"] {
                    for rule in ["---", ":---", "---:", ":---:"] {
                        let sep = format!("{ws}|{ws}");
                        let line = |r| format!("{open}{}{close}", (0..width).map(|c| format!("v{r}{c}")).collect::<Vec<_>>().join(&sep));
                        let src = format!("{}\n{open}{}{close}\n{}\n{}", line(0), vec![rule; width].join(&sep.replace('\t', " ")), line(1), line(2));
                        for r in 0..3 {
                            for c in 0..width {
                                let check = |new: &str, value: &str| {
                                    let doc = crate::markdown::parse(new);
                                    let BlockKind::Table { cells, .. } = &doc.blocks[0].kind else { panic!("{new:?}") };
                                    assert_eq!(cells.len(), 3);
                                    for (i, row) in cells.iter().enumerate() {
                                        assert_eq!(row.len(), width);
                                        for (j, cell) in row.iter().enumerate() {
                                            let old = format!("v{i}{j}");
                                            assert_eq!(&new[cell.src.clone()], if (i,j) == (r,c) { value } else { &old }, "{src:?} => {new:?}");
                                        }
                                    }
                                };
                                for value in ["", "変更"] {
                                    let (new, _) = tableops::write_cell_at(&src, 0, r, c, value).unwrap_or_else(|| panic!("入力 {src:?} {r} {c} {value}"));
                                    check(&new, value);
                                    if value.is_empty() {
                                        let (again, _) = tableops::write_cell_at(&new, 0, r, c, "再入力")
                                            .unwrap_or_else(|| panic!("再入力 {new:?} {r} {c}"));
                                        check(&again, "再入力");
                                    }
                                    let (new, _) = tableops::fill(&src, 0, r, c, &[vec![value.into()]]).unwrap_or_else(|| panic!("貼付 {src:?} {r} {c} {value}"));
                                    check(&new, value);
                                    let result = all(&src, &format!("v{r}{c}"), value);
                                    assert_eq!((result.done, result.failed), (1, 0), "置換 {src:?} {r} {c} {value}");
                                    check(&result.text, value);
                                }
                            }
                        }
                        let new = tableops::clear_cells(&src, 0, (1, 2), (width-1, width-1)).unwrap();
                        assert!(!new.contains(&format!("v1{}", width-1)));
                    }
                }
            }
        }
    }

    #[test]
    fn one_hit_and_edit_range() {
        let text = "abc abc\n\nabc\n";
        let doc = crate::markdown::parse(text);
        let hits = find_all(&doc, "abc", false);
        assert_eq!(hits.len(), 3);
        let r = replace_hits(text, &doc, &hits[1..2], "abc", false, "Z", usize::MAX);
        assert_eq!(r.text, "abc Z\n\nabc\n");
        assert_eq!(r.edit, Some((4..7, 1)));
        // 古い一致 (今の文字で一致にならない) は置き換えない
        let r = replace_hits(text, &doc, &[(HitKey { start: 0, idx: 0 }, 1..4)], "abc", false, "Z", usize::MAX);
        assert_eq!((r.done, r.failed), (0, 1));
        assert_eq!(r.text, text);
    }

    #[test]
    fn does_not_break_structure() {
        // 段落の先頭を `# ` にすると見出しになってしまう: 書き直しても同じなので置き換えない
        let r = all("abc\n", "abc", "# x");
        assert_eq!(r.text, "\\# x\n", "書き直しでエスケープして段落のまま");
        assert_eq!(r.done, 1);
        // 段落を空にする置き換えはしない
        let r = all("abc\n\nz\n", "abc", "");
        assert_eq!((r.done, r.failed), (0, 1));
        assert_eq!(r.text, "abc\n\nz\n");
    }

    #[test]
    fn crlf_and_images() {
        let r = all("a abc\r\n\r\nb ![abc](abc.png) abc\r\n", "abc", "Q");
        assert_eq!(r.text, "a Q\r\n\r\nb ![abc](abc.png) Q\r\n", "画像の代わりの文字・行き先は替えない");
        assert_eq!(r.done, 2);
    }
}
