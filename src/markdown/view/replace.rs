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
}

/// 文字を持つ葉の種類
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// 段落 (`None`)・見出し (段階)
    Rich(Option<u8>),
    /// 表のセル
    Cell,
    /// コードブロック
    Code,
}

struct Leaf<'a> {
    b: &'a Block,
    kind: Kind,
}

/// 文字を持つ葉 (入れ物の中も)。描画で `find_scope` するブロックと同じ
fn leaves<'a>(blocks: &'a [Block], out: &mut Vec<Leaf<'a>>) {
    for b in blocks {
        match &b.kind {
            BlockKind::Heading { level, .. } => out.push(Leaf { b, kind: Kind::Rich(Some(*level)) }),
            BlockKind::Paragraph { .. } => out.push(Leaf { b, kind: Kind::Rich(None) }),
            BlockKind::Code { .. } => out.push(Leaf { b, kind: Kind::Code }),
            BlockKind::Quote { blocks } | BlockKind::Footnote { blocks, .. } => leaves(blocks, out),
            BlockKind::List { items, .. } => items.iter().for_each(|it| leaves(&it.blocks, out)),
            BlockKind::Table { cells, .. } => {
                for c in cells.iter().flatten() {
                    if matches!(c.kind, BlockKind::Paragraph { .. }) {
                        out.push(Leaf { b: c, kind: Kind::Cell });
                    }
                }
            }
            BlockKind::Rule | BlockKind::Math { .. } | BlockKind::Html { .. } => {}
        }
    }
}

/// 葉の文字 (場所取りは `ATOM_CHAR` 1 文字。コードは改行を LF にして最後の改行を除く)
fn leaf_text(b: &Block) -> Option<String> {
    match &b.kind {
        BlockKind::Heading { inlines, .. } | BlockKind::Paragraph { inlines } => Some(RichText::from_inlines(inlines).text),
        BlockKind::Code { text, .. } => Some(code_buf(text)),
        _ => None,
    }
}

/// 葉の文字 `t` の中の一致 (本文の位置。場所取りの所で区切って探す)
fn matches(t: &str, q: &str, cs: bool) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut base = 0usize;
    for part in t.split(ATOM_CHAR) {
        let mut b: Vec<(usize, usize)> = Vec::new();
        crate::search::for_each_match(part, q, cs, |s, e| {
            b.push((s, e));
            true
        });
        out.extend(crate::search::bytes_to_chars(part, &b).into_iter().map(|(s, e)| base + s..base + e));
        base += part.chars().count();
    }
    out
}

/// 本文の位置 (場所取りを数えない) → 文字の位置。`p` 番目の本文の文字の位置 (本文の長さなら文字数)
fn idx_map(t: &str) -> Vec<usize> {
    let mut v: Vec<usize> = t.chars().enumerate().filter(|&(_, c)| c != ATOM_CHAR).map(|(i, _)| i).collect();
    v.push(t.chars().count());
    v
}

/// `t` の一致 `targets` (本文の位置。昇順) を `repl` にした文字
fn replaced(t: &str, targets: &[Range<usize>], repl: &str) -> String {
    let map = idx_map(t);
    let cs: Vec<char> = t.chars().collect();
    let mut out = String::with_capacity(t.len() + repl.len() * targets.len());
    let mut last = 0usize;
    for r in targets {
        let s = map[r.start];
        out.extend(&cs[last..s]);
        out.push_str(repl);
        last = s + r.len();
    }
    out.extend(&cs[last..]);
    out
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
    /// 葉の原文の範囲 (元の全文)
    src: Range<usize>,
    kind: Kind,
    /// 葉の文字
    t: String,
    /// 段落・見出し・セルの行内の要素 (書き直し用。コードは空)
    inlines: Vec<Inline>,
    /// 置き換える一致 (本文の位置。昇順・重ならない)
    targets: Vec<Range<usize>>,
    how: How,
}

/// 原文の差し替え (元の全文のバイト範囲 → 新しい文字)
type Splice = (Range<usize>, String);

/// 原文の文字をそのまま差し替える。ブロックの原文の中の、見える文字の所 (`spans`) にある一致を数え、
/// プレビューの一致の数と違えば `None`
fn literal(text: &str, spans: &[Range<usize>], job: &Job, q: &str, cs: bool, repl: &str) -> Option<Vec<Splice>> {
    let src = job.src.start.min(text.len())..job.src.end.min(text.len());
    let mut occ: Vec<(usize, usize)> = Vec::new();
    crate::search::for_each_match(&text[src.clone()], q, cs, |s, e| {
        let (a, b) = (src.start + s, src.start + e);
        // 見える文字の所に収まる一致だけ (リンクの行き先などの一致は数えない)
        let i = spans.partition_point(|r| r.end < b);
        if spans.get(i).is_some_and(|r| r.start <= a && b <= r.end) {
            occ.push((a, b));
        }
        true
    });
    let all = matches(&job.t, q, cs);
    if occ.len() != all.len() {
        return None;
    }
    job.targets
        .iter()
        .map(|r| all.iter().position(|a| a == r).map(|k| (occ[k].0..occ[k].1, repl.to_string())))
        .collect()
}

/// ブロックを書き直す (プレビューの編集と同じ書き戻し)。差し替えは、ブロックのある行だけを書き直して、
/// 変わった所だけにする
fn rewrite(text: &str, job: &Job, repl: &str) -> Option<Vec<Splice>> {
    let len = text.len();
    let (s0, e0) = (job.src.start.min(len), job.src.end.min(len));
    let w0 = ops::line_start(text, s0);
    let w1 = if e0 > s0 && text[..e0].ends_with('\n') {
        e0
    } else {
        text[e0..].find('\n').map_or(len, |i| e0 + i + 1)
    };
    let win = &text[w0..w1];
    let s = s0 - w0..e0 - w0;
    let new = match job.kind {
        Kind::Code => {
            let buf = replaced(&job.t, &job.targets, repl);
            let prefix = ops::prefix_for(win, s.start);
            ops::write_code(win, &s, &prefix, &buf, None).0
        }
        Kind::Rich(_) | Kind::Cell => {
            let mut rt = RichText::from_inlines(&job.inlines);
            let map = idx_map(&job.t);
            // 後ろから置き換える (前の位置は変わらない)
            for r in job.targets.iter().rev() {
                let si = map[r.start];
                let ei = si + r.len();
                let mut style = rt.styles().get(si).cloned().unwrap_or_default();
                style.raw_html = false;
                let cs: Vec<char> = rt.text.chars().collect();
                let mut nt: String = cs[..si].iter().collect();
                nt.push_str(repl);
                nt.extend(&cs[ei..]);
                rt.apply_edit(&nt, Some(&style));
            }
            if rt.text.trim().is_empty() && rt.atoms.is_empty() && job.kind != Kind::Cell {
                // ブロックが空になる置き換えはしない (ブロックを消すことになる)
                return None;
            }
            let mut conv = Conventions::detect(&win[s.clone()]);
            if let Kind::Rich(level) = job.kind {
                let body = body_of(level, &rt, &conv);
                let body = ops::with_prefix(&body, &ops::prefix_for(win, s.start));
                rich::replace_block_source(win, s, &body).0
            } else {
                conv.hard_break = rich::HardBreak::Backslash;
                let body = if rt.text.trim().is_empty() && rt.atoms.is_empty() {
                    String::new()
                } else {
                    tableops::cell_markdown(&rt.to_markdown(&conv))
                };
                tableops::write_cell(win, s, &body).0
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
        return Some(Vec::new());
    }
    Some(vec![(w0 + p..w0 + a.len() - q, new[p..b.len() - q].to_string())])
}

/// ブロックの構造 (入れ物と葉の種類の並び)。書き換えで、ほかのブロックの構造が変わっていないかを見る
fn shape(blocks: &[Block], out: &mut Vec<u8>) {
    for b in blocks {
        match &b.kind {
            BlockKind::Heading { level, .. } => out.push(b'0' + level),
            BlockKind::Paragraph { .. } => out.push(b'p'),
            BlockKind::Code { .. } => out.push(b'c'),
            BlockKind::Quote { blocks } => {
                out.push(b'q');
                shape(blocks, out);
                out.push(b')');
            }
            BlockKind::List { ordered, items, .. } => {
                out.push(if *ordered { b'o' } else { b'l' });
                for it in items {
                    out.push(b'i');
                    shape(&it.blocks, out);
                    out.push(b')');
                }
                out.push(b')');
            }
            BlockKind::Table { cells, .. } => {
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
                shape(blocks, out);
                out.push(b')');
            }
        }
    }
}

/// 文書のすべての一致 (プレビューの描画の検索と同じ数え方)
pub fn find_all(doc: &MdDoc, q: &str, cs: bool) -> Vec<(HitKey, Range<usize>)> {
    let mut ls = Vec::new();
    leaves(&doc.blocks, &mut ls);
    let mut out = Vec::new();
    if q.is_empty() {
        return out;
    }
    for l in ls {
        if let Some(t) = leaf_text(l.b) {
            out.extend(matches(&t, q, cs).into_iter().map(|r| (HitKey { start: l.b.src.start, idx: 0 }, r)));
        }
    }
    out
}

/// 一致 `targets` (プレビューの一致の識別と本文の位置) を `repl` に置き換えた全文を作る。
/// `doc` は `text` を解析したもの。`q`・`cs` は一致を探した検索語と、大文字小文字の区別
pub fn replace_hits(text: &str, doc: &MdDoc, targets: &[(HitKey, Range<usize>)], q: &str, cs: bool, repl: &str) -> Replaced {
    let repl: String = repl.replace("\r\n", "\n").chars().filter(|&c| c != ATOM_CHAR).collect();
    let mut ls = Vec::new();
    leaves(&doc.blocks, &mut ls);
    let mut by_start: HashMap<usize, usize> = HashMap::new();
    for (i, l) in ls.iter().enumerate() {
        by_start.entry(l.b.src.start).or_insert(i);
    }
    let mut failed = 0usize;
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
    let mut jobs: Vec<Job> = Vec::new();
    for (li, mut rs) in groups {
        let l = &ls[li];
        let Some(t) = leaf_text(l.b) else {
            failed += rs.len();
            continue;
        };
        rs.sort_by_key(|r| r.start);
        rs.dedup();
        // 今の文字の一致になっているものだけ (古い一覧の一致は置き換えない)
        let all = matches(&t, q, cs);
        let n = rs.len();
        rs.retain(|r| all.contains(r));
        failed += n - rs.len();
        if rs.is_empty() {
            continue;
        }
        let inlines = match &l.b.kind {
            BlockKind::Heading { inlines, .. } | BlockKind::Paragraph { inlines } => inlines.clone(),
            _ => Vec::new(),
        };
        jobs.push(Job { src: l.b.src.clone(), kind: l.kind, t, inlines, targets: rs, how: How::Literal });
    }
    let spans = crate::markdown::parse::literal_spans(text);
    let mut old_shape = Vec::new();
    shape(&doc.blocks, &mut old_shape);
    // 確かめて、だめな葉の書き換え方を替えながら繰り返す (葉ごとに高々 2 回替わるので終わる)
    let result = loop {
        // 葉ごとの差し替え
        let mut all: Vec<(Splice, usize)> = Vec::new();
        for (ji, job) in jobs.iter_mut().enumerate() {
            let sp = loop {
                let r = match job.how {
                    How::Literal => literal(text, &spans, job, q, cs, &repl),
                    How::Rewrite => rewrite(text, job, &repl),
                    How::Skip => break Vec::new(),
                };
                match r {
                    Some(v) => break v,
                    None => job.how = if job.how == How::Literal { How::Rewrite } else { How::Skip },
                }
            };
            all.extend(sp.into_iter().map(|s| (s, ji)));
        }
        all.sort_by_key(|((r, _), _)| (r.start, r.end));
        // 重なる差し替えは、後ろの葉を書き直しに替える (書き直しなら置き換えない)
        let clash = all.windows(2).find(|w| w[1].0 .0.start < w[0].0 .0.end).map(|w| w[1].1);
        if let Some(ji) = clash {
            let job = &mut jobs[ji];
            job.how = if job.how == How::Literal { How::Rewrite } else { How::Skip };
            continue;
        }
        let mut out = String::with_capacity(text.len());
        let mut last = 0usize;
        for ((r, s), _) in &all {
            out.push_str(&text[last..r.start]);
            out.push_str(s);
            last = r.end;
        }
        out.push_str(&text[last..]);
        // 解析し直して確かめる
        let nd = crate::markdown::parse(&out);
        let mut nls = Vec::new();
        leaves(&nd.blocks, &mut nls);
        let nmap: HashMap<usize, &Leaf> = nls.iter().map(|l| (l.b.src.start, l)).collect();
        let mut bad: Vec<usize> = Vec::new();
        for (ji, job) in jobs.iter().enumerate() {
            if job.how == How::Skip {
                continue;
            }
            // 葉の前の差し替えで、開始位置がずれる
            let shift: isize = all
                .iter()
                .filter(|((r, _), _)| r.start < job.src.start && r.end <= job.src.start)
                .map(|((r, s), _)| s.len() as isize - r.len() as isize)
                .sum();
            let ns = (job.src.start as isize + shift) as usize;
            let want = replaced(&job.t, &job.targets, &repl);
            let ok = nmap.get(&ns).is_some_and(|l| l.kind == job.kind && leaf_text(l.b).as_deref() == Some(want.as_str()));
            if !ok {
                bad.push(ji);
            }
        }
        if bad.is_empty() {
            let mut new_shape = Vec::new();
            shape(&nd.blocks, &mut new_shape);
            if new_shape != old_shape {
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
    let mut done = 0usize;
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
    Replaced { text: out, done, failed, edit }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(text: &str, q: &str, repl: &str) -> Replaced {
        let doc = crate::markdown::parse(text);
        let hits = find_all(&doc, q, false);
        replace_hits(text, &doc, &hits, q, false, repl)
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
    fn one_hit_and_edit_range() {
        let text = "abc abc\n\nabc\n";
        let doc = crate::markdown::parse(text);
        let hits = find_all(&doc, "abc", false);
        assert_eq!(hits.len(), 3);
        let r = replace_hits(text, &doc, &hits[1..2], "abc", false, "Z");
        assert_eq!(r.text, "abc Z\n\nabc\n");
        assert_eq!(r.edit, Some((4..7, 1)));
        // 古い一致 (今の文字で一致にならない) は置き換えない
        let r = replace_hits(text, &doc, &[(HitKey { start: 0, idx: 0 }, 1..4)], "abc", false, "Z");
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
