//! 表 (GFM) の原文の書き換え (dev22〜)。
//!
//! - セルの中身の書き込み (`write_cell`。`|` と改行は `\|`・`<br>` にする)
//! - 行・列の追加と削除、列の寄せ (`apply`)。書き換えるのは、変わる行・部分だけ
//! - TSV (Excel などからの貼り付け) の読み取り、表の原文の作成、セルへの流し込み (`fill`)
//! - セルの範囲への操作 (`apply_range`・`clear_cells`・`write_cells`。dev24〜)
//! - 表の範囲のコピー (`TableClip`: セルの中身の原文。Markdown・HTML の表にする。dev25〜)
//!
//! 行の番号は、見出しの行が 0、本文の行が 1〜 (区切りの行は数えない)。
//! 原文の行の番号は、見出しの行が 0、区切りの行が 1、本文の行 r が r + 1

use std::ops::Range;

use super::{Align, Block, BlockKind, Inline};

/// 表の書き換えの指示
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableCmd {
    /// 上に行を入れる (見出しの行では使えない)
    RowAbove,
    /// 下に行を入れる
    RowBelow,
    /// 左に列を入れる
    ColLeft,
    /// 右に列を入れる
    ColRight,
    /// 行を消す (見出しの行は消せない)
    DelRow,
    /// 列を消す (列が 1 つなら消せない)
    DelCol,
    /// 列の寄せ
    Align(Align),
}

/// 表の原文の 1 行
#[derive(Clone, Debug, PartialEq)]
struct Line {
    /// 行の先頭 (接頭辞を含む)
    full_start: usize,
    /// 接頭辞 (引用の `>`・字下げ。見出しの行では表の開始位置まで) の後ろ
    start: usize,
    /// 行の終わり (改行・`\r` を除く)
    end: usize,
}

fn eol_of(text: &str) -> &'static str {
    if text.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

/// 表の原文の行
fn lines(text: &str, src: &Range<usize>) -> Vec<Line> {
    let end = src.end.min(text.len());
    let mut out = Vec::new();
    let mut pos = src.start.min(end);
    let mut first = true;
    while pos < end {
        let le = text[pos..end].find('\n').map_or(end, |i| pos + i);
        let full_start = if first { text[..pos].rfind('\n').map_or(0, |i| i + 1) } else { pos };
        // 表の終端は解析器の範囲に従う。全角空白だけの本文行も飛ばさない。
        let content = text[pos..le].strip_suffix('\r').unwrap_or(&text[pos..le]);
        let start = if first {
            pos
        } else {
            pos + content.len() - content.trim_start_matches([' ', '\t', '>']).len()
        };
        out.push(Line { full_start, start, end: pos + content.len() });
        first = false;
        pos = le + 1;
    }
    out
}

/// 行頭の外枠を除く区切りの位置。pulldown-cmark はバックスラッシュの連続数が偶数でも直後の縦線を本文に含める。
fn separators(s: &str) -> impl Iterator<Item = usize> + '_ {
    let b = s.as_bytes();
    (1..b.len()).filter(move |&i| b[i] == b'|' && b[i - 1] != b'\\')
}

/// 行のセルの範囲 (区切りの縦線の間。絶対位置)
fn split(text: &str, l: &Line) -> Vec<Range<usize>> {
    let s = &text[l.start..l.end];
    let mut cells = Vec::new();
    let mut start = usize::from(s.starts_with('|'));
    for k in separators(s) {
        cells.push(l.start + start..l.start + k);
        start = k + 1;
    }
    if cells.is_empty() || !s[start..].trim_matches([' ', '\t']).is_empty() {
        cells.push(l.start + start..l.end);
    }
    cells
}

/// 表を含む最も内側の項目の印を探す。引用の内側では最後の > から数え直す。
fn table_line_start(text: &str, root: &Block, at: usize, line: &Line) -> usize {
    let mut block = root;
    let mut item = None;
    let mut quoted = false;
    let mut footnote = None;
    loop {
        let children = match &block.kind {
            BlockKind::Footnote { blocks, .. } => {
                item = None;
                footnote = Some(block.src.start);
                blocks
            }
            BlockKind::Quote { blocks } => {
                footnote = None;
                item = None;
                quoted = true;
                blocks
            }
            BlockKind::List {items,..} => {
                let Some(parent) = items.iter().find(|p| p.src.contains(&at)) else { return line.start };
                item = Some(parent.src.start);
                &parent.blocks
            }
            BlockKind::Table {..} => break,
            _ => return line.start,
        };
        let Some(child) = children.iter().find(|c| c.src.contains(&at)) else {return line.start};
        block = child;
    }
    let head = &text[line.full_start..line.start];
    let quote = head.rfind('>').map_or(0, |i| i+1);
    let Some(mark) = item.or(footnote) else {
        return line.full_start + quote + usize::from(quoted && head[quote..].starts_with([' ','\t']));
    };
    // 最初の行の印と字下げは項目の一部。表が項目の途中なら見出し行にも余白があり得る。
    if mark >= line.full_start { return line.start; }
    let rest = &text[mark..];
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    let end = mark + digits + 1;
    let pad = text.as_bytes()[end..].iter().take_while(|&&b| matches!(b,b' '|b'\t')).count();
    let origin = super::blockops::line_start(text,mark);
    let cols = |s:&str| s.bytes().fold(0usize,|n,b| if b==b'\t' {n+4-n%4} else {n+1});
    // 脚注の継続行はラベルの長さによらず4桁。残りは先頭セルの余白。
    let target = if item.is_none() { cols(&text[origin..mark]) + 4 } else { cols(&text[origin..end+pad.min(4)]) };
    let mut n = cols(&head[..quote]);
    let mut offset = quote;
    for b in head[quote..].bytes() {
        if n>=target {break;}
        n += if b==b'\t' {4-n%4} else {1};
        offset+=1;
    }
    line.full_start + offset
}

/// 貼り付けの判定は余白を含む。書き戻しには従来どおり各セルの src を使う。
pub(super) fn paste_cell(text: &str, table: &Block, root: &Block, selection: &Range<usize>) -> Option<(usize, usize, Range<usize>)> {
    let ls = lines(text, &table.src);
    let i = ls.iter().position(|l| l.full_start <= selection.start && selection.end <= l.end)?;
    if i == 1 { return None; }
    let row = i.saturating_sub(1);
    let line = &ls[i];
    let mut spans = split(text, line);
    // 外枠のない行は、親の記号・継続行の字下げの直後から先頭セルの余白。
    // 解析用の行頭位置は書き戻しにも使うため、ここでの判定だけを広げる。
    if !text[line.start..line.end].starts_with('|') {
        if let Some(first) = spans.first_mut() {
            first.start = table_line_start(text,root,table.src.start,line);
        }
    }
    for col in 0..ncol_of(table) {
        let inner = cell_block(table, row, col)?.src.clone();
        // 行末の縦線に続く余白は最初の省略セルに割り当てる。
        let outer = spans.get(col).cloned().unwrap_or_else(|| {
            let start = spans.last().map_or(inner.start, |s| (s.end + 1).min(inner.start));
            start..inner.end
        });
        if outer.start <= selection.start && selection.end <= outer.end {
            return Some((row, col, inner));
        }
    }
    None
}

/// 表示列に続く縦線から行末まで。余分な列がいくつあっても、全列の範囲を確保しない。
fn row_tail(s: &str, width: usize) -> &str {
    let end = s.trim_end_matches([' ', '\t']).len();
    let mut start = end;
    for (i, k) in separators(s).enumerate() {
        if i + 1 == width || k + 1 == end {
            start = k;
            break;
        }
    }
    &s[start..]
}

pub(super) fn row_tails<'a>(text: &'a str, table: &Block) -> Vec<&'a str> {
    let width = ncol_of(table);
    lines(text, &table.src).iter().map(|l| row_tail(&text[l.start..l.end], width)).collect()
}

/// 外枠とその周りの半角空白だけなら本文はない。非表示列は空セルも含め原文で比較する。
fn hidden_tail(tail: &str) -> &str {
    if tail.strip_prefix('|').is_some_and(|s| !s.trim_matches([' ', '\t']).is_empty()) { tail } else { "" }
}

pub(super) fn tails_preserved(before: &[&str], after: &[&str]) -> bool {
    before.len() == after.len() && before.iter().zip(after).all(|(a, b)| hidden_tail(a) == hidden_tail(b))
}

/// 行末にセルを足すとき、末尾のバックスラッシュが区切りを本文に取り込まないようにする。
fn append_cells(text: &str, line: &Line, cell: &str, count: usize) -> (Range<usize>, String) {
    // 末尾の空白を新しい空セルに取り込まない。
    let tail = text[line.start..line.end].trim_end_matches([' ', '\t']);
    let closed = tail.strip_suffix('|').is_some_and(|s| !s.ends_with('\\'));
    let lead = if closed { "" } else if tail.ends_with('\\') { " |" } else { "|" };
    let at = line.start + tail.len();
    (at..at, format!("{lead}{}", format!("{cell}|").repeat(count)))
}

/// 表の行 `row` (見出しが 0) の、原文の行の番号
fn line_of(row: usize) -> usize {
    if row == 0 {
        0
    } else {
        row + 1
    }
}

/// 文字列の `edits` (範囲, 入れる文字列) をまとめて適用する (範囲は重ならないこと)
fn splice(text: &str, mut edits: Vec<(Range<usize>, String)>) -> String {
    edits.sort_by_key(|e| std::cmp::Reverse(e.0.start));
    let mut s = text.to_string();
    for (r, w) in edits {
        s.replace_range(r, &w);
    }
    s
}

/// 空の行 (`ncol` 列)
fn empty_row(prefix: &str, ncol: usize) -> String {
    format!("{prefix}|{}", "   |".repeat(ncol.max(1)))
}

/// 表の列の数 (区切りの行のセルの数)
fn ncol_of(table: &Block) -> usize {
    match &table.kind {
        BlockKind::Table { aligns, .. } => aligns.len(),
        _ => 0,
    }
}

/// 表を書き換える。書き換えた全文と、書き換えた後に編集するセル (行, 列) を返す。できない指示なら `None`
pub fn apply(text: &str, table: &Block, row: usize, col: usize, cmd: TableCmd) -> Option<(String, (usize, usize))> {
    let ls = lines(text, &table.src);
    if ls.len() < 2 {
        return None;
    }
    let nrows = ls.len() - 1; // 見出し + 本文
    let ncol = ncol_of(table);
    let eol = eol_of(text);
    let prefix = &text[ls[1].full_start..ls[1].start];
    match cmd {
        TableCmd::RowAbove => {
            if row == 0 || row >= nrows {
                return None;
            }
            let at = ls[line_of(row)].full_start;
            let new = splice(text, vec![(at..at, format!("{}{eol}", empty_row(prefix, ncol)))]);
            Some((new, (row, col)))
        }
        TableCmd::RowBelow => {
            let l = ls.get(line_of(row).max(1))?;
            let new = splice(text, vec![(l.end..l.end, format!("{eol}{}", empty_row(prefix, ncol)))]);
            Some((new, (row + 1, col)))
        }
        TableCmd::DelRow => {
            if row == 0 || row >= nrows {
                return None;
            }
            let k = line_of(row);
            let r = match ls.get(k + 1) {
                Some(next) => ls[k].full_start..next.full_start,
                None => ls[k - 1].end..ls[k].end,
            };
            let new = splice(text, vec![(r, String::new())]);
            let left = nrows - 1;
            Some((new, (row.min(left.saturating_sub(1)), col)))
        }
        TableCmd::ColLeft | TableCmd::ColRight => {
            let k = if cmd == TableCmd::ColLeft { col } else { col + 1 };
            let mut edits = Vec::new();
            for (i, l) in ls.iter().enumerate() {
                let spans = split(text, l);
                let cell = if i == 1 { " --- " } else { "   " };
                if k < spans.len() {
                    let at = spans[k].start;
                    // 行頭の `|` がない行の先頭に足すときは、行頭の `|` も付ける (付けないと、行頭の `|` として読まれる)
                    let open = k > 0 || text[l.start..].starts_with('|');
                    edits.push((at..at, if open { format!("{cell}|") } else { format!("|{cell}|") }));
                } else if k == spans.len() {
                    edits.push(append_cells(text, l, cell, 1));
                }
            }
            Some((splice(text, edits), (row, k)))
        }
        TableCmd::DelCol => {
            if ncol <= 1 || col >= ncol {
                return None;
            }
            let mut edits = Vec::new();
            for l in &ls {
                let spans = split(text, l);
                if col >= spans.len() {
                    continue;
                }
                // 行頭・行末の `|` がない行では、消した側に `|` を残す (1 列になっても表として読めるように)
                let (r, keep) = if col + 1 < spans.len() {
                    let open = col > 0 || text[l.start..].starts_with('|');
                    (spans[col].start..spans[col + 1].start, if open { "" } else { "|" })
                } else if col > 0 {
                    let closed = text[spans[col].end..l.end].trim_start().starts_with('|');
                    (spans[col - 1].end..spans[col].end, if closed { "" } else { "|" })
                } else {
                    // この行で唯一書かれている値を削除する。空行になると表から外れる。
                    let end = l.start + text[l.start..l.end].trim_end_matches([' ', '\t']).len();
                    edits.push((l.start..end, empty_row("", ncol - 1)));
                    continue;
                };
                edits.push((r, keep.to_string()));
            }
            let new = splice(text, edits);
            let doc = super::parse(&new);
            let after = find_table(&doc.blocks, table.src.start)?;
            let BlockKind::Table { cells, aligns, .. } = &table.kind else { return None };
            let BlockKind::Table { cells: result, aligns: next, .. } = &after.kind else { return None };
            if result.len() != cells.len()
                || !aligns.iter().take(col).chain(aligns.iter().skip(col + 1)).eq(next)
                || !tails_preserved(&row_tails(text, table), &row_tails(&new, after)) {
                return None;
            }
            for (old, line) in cells.iter().zip(result) {
                if old.len() != line.len() + 1 || old.iter().take(col).chain(old.iter().skip(col + 1)).zip(line)
                    .any(|(a, b)| a.kind != b.kind || text[a.src.clone()] != new[b.src.clone()]) {
                    return None;
                }
            }
            Some((new, (row, col.min(ncol - 2))))
        }
        TableCmd::Align(a) => {
            let spans = split(text, &ls[1]);
            let sp = spans.get(col)?.clone();
            let dashes = text[sp.clone()].matches('-').count().max(3);
            let (l, r) = match a {
                Align::Left => (":", ""),
                Align::Center => (":", ":"),
                Align::Right => ("", ":"),
                Align::None => ("", ""),
            };
            let new = splice(text, vec![(sp, format!(" {l}{}{r} ", "-".repeat(dashes)))]);
            Some((new, (row, col)))
        }
    }
}

/// 表 (開始位置 `table_start`) の範囲 (行 `rows`・列 `cols`。両端を含む) への書き換え。
/// 行・列を入れるのは範囲の端 (上・下・左・右) に 1 つ、削除は範囲の行・列をまとめて、寄せは範囲の列のすべて。
/// 書き換えた全文と、書き換えた後に編集するセル (行, 列) を返す。できない指示 (見出しの行を消す・列をすべて消す) なら `None`
pub fn apply_range(
    text: &str,
    table_start: usize,
    rows: (usize, usize),
    cols: (usize, usize),
    cmd: TableCmd,
) -> Option<(String, (usize, usize))> {
    let ((r0, r1), (c0, c1)) = ((rows.0.min(rows.1), rows.0.max(rows.1)), (cols.0.min(cols.1), cols.0.max(cols.1)));
    let get = |text: &str| -> Option<Block> { find_table(&super::parse(text).blocks, table_start).cloned() };
    match cmd {
        TableCmd::RowAbove | TableCmd::ColLeft => apply(text, &get(text)?, r0, c0, cmd),
        TableCmd::RowBelow => apply(text, &get(text)?, r1, c0, cmd),
        TableCmd::ColRight => apply(text, &get(text)?, r0, c1, cmd),
        TableCmd::DelRow => {
            if r0 == 0 {
                return None;
            }
            let mut t = text.to_string();
            for r in (r0..=r1).rev() {
                t = apply(&t, &get(&t)?, r, c0, cmd)?.0;
            }
            let tb = get(&t)?;
            let nrows = lines(&t, &tb.src).len().saturating_sub(1);
            Some((t, (r0.min(nrows.saturating_sub(1)), c0)))
        }
        TableCmd::DelCol => {
            let ncol = ncol_of(&get(text)?);
            if c1 >= ncol || c1 - c0 + 1 >= ncol {
                return None;
            }
            let mut t = text.to_string();
            for c in (c0..=c1).rev() {
                t = apply(&t, &get(&t)?, r0, c, cmd)?.0;
            }
            let left = ncol - (c1 - c0 + 1);
            Some((t, (r0, c0.min(left - 1))))
        }
        TableCmd::Align(_) => {
            let mut t = text.to_string();
            for c in c0..=c1 {
                t = apply(&t, &get(&t)?, r0, c, cmd)?.0;
            }
            Some((t, (r0, c0)))
        }
    }
}

/// 表の範囲のセルの中身を消す (表の形はそのまま)。消すものがなければ `None`
pub fn clear_cells(text: &str, table_start: usize, rows: (usize, usize), cols: (usize, usize)) -> Option<String> {
    let doc = super::parse(text);
    let t = find_table(&doc.blocks, table_start)?;
    let mut items = Vec::new();
    for r in rows.0.min(rows.1)..=rows.0.max(rows.1) {
        for c in cols.0.min(cols.1)..=cols.0.max(cols.1) {
            if cell_block(t, r, c).is_some_and(|cb| !cb.src.is_empty()) {
                items.push(((r, c), ""));
            }
        }
    }
    if items.is_empty() {
        return None;
    }
    edit_cells(text, doc, table_start, items.into_iter()).map(|(new, _)| new)
}

/// 表のセル ((行, 列), 中身の原文) をまとめて書き換える。対象がないか、変わらなければ `None`。
/// 列が足りない行の、書いていないセルに中身を書くときは、先に行の末尾に区切りを足す
pub fn write_cells(text: &str, table_start: usize, items: &[((usize, usize), String)]) -> Option<String> {
    let (new, _) = edit_cells(text, super::parse(text), table_start, items.iter().map(|(at, body)| (*at, body.as_str())))?;
    (new != text).then_some(new)
}

/// 直接入力・範囲書式・貼り付けに共通の書き戻し。単一セルの編集時には入力本文の範囲も返す。
fn edit_cells<'a>(
    text: &str,
    doc: super::MdDoc,
    table_start: usize,
    items: impl Iterator<Item = ((usize, usize), &'a str)>,
) -> Option<(String, Option<Range<usize>>)> {
    let items: std::collections::BTreeMap<_, _> = items.collect();
    let t = find_table(&doc.blocks, table_start)?;
    let need: Vec<_> = items.iter().filter(|(_, b)| !b.is_empty()).map(|(&at, _)| at).collect();
    let (text, doc) = match pad_rows(text, t, &need)? {
        Some(pair) => pair,
        None => (text.to_string(), doc),
    };
    let t = find_table(&doc.blocks, table_start)?;
    let mut edits = Vec::new();
    let mut range = None;
    // items は原文順。先行するセルで増減したバイト数を、最後に書いた値の位置に反映する。
    let mut shift = 0isize;
    for (&(row, col), &body) in &items {
        let cb = cell_block(t, row, col)?;
        if text.get(cb.src.clone()) == Some(body) {
            range = Some(cb.src.start.checked_add_signed(shift)?..cb.src.end.checked_add_signed(shift)?);
            continue;
        }
        let (rg, w, off) = cell_edit(&text, t, row, col, body)?;
        let start = rg.start.checked_add_signed(shift)? + off;
        range = Some(start..start + body.len());
        shift += w.len() as isize - rg.len() as isize;
        edits.push((rg, w));
    }
    let new = splice(&text, edits);
    // 表の形だけではセルの結合・列ずれを検出できない。書き込み先の原文と、ほかのセルの内容を照合する。
    let parsed = super::parse(&new);
    let after = find_table(&parsed.blocks, table_start)?;
    let BlockKind::Table { cells, aligns, .. } = &t.kind else { return None };
    let BlockKind::Table { cells: result, aligns: next, .. } = &after.kind else { return None };
    if aligns != next || cells.len() != result.len() || !tails_preserved(&row_tails(&text, t), &row_tails(&new, after)) {
        return None;
    }
    for (row, (before, after)) in cells.iter().zip(result).enumerate() {
        if before.len() != after.len() {
            return None;
        }
        for (col, (a, b)) in before.iter().zip(after).enumerate() {
            if let Some(body) = items.get(&(row, col)) {
                if &new[b.src.clone()] != body.trim_matches([' ', '\t']) {
                    return None;
                }
            } else if a.kind != b.kind || text[a.src.clone()] != new[b.src.clone()] {
                return None;
            }
        }
    }
    Some((new, range))
}

/// `need` の (行, 列) のセルが原文に書いてない行 (列が足りない行) の末尾に、そのセルまでの区切りを足す。
/// 足すものがなければ `Some(None)`、表が読めなければ `None`
fn pad_rows(text: &str, table: &Block, need: &[(usize, usize)]) -> Option<Option<(String, super::MdDoc)>> {
    let mut want: std::collections::BTreeMap<usize, usize> = std::collections::BTreeMap::new();
    for &(row, col) in need {
        if row == 0 {
            continue;
        }
        let e = want.entry(row).or_insert(col);
        *e = (*e).max(col);
    }
    if want.is_empty() {
        return Some(None);
    }
    let mut edits = Vec::new();
    let ls = lines(text, &table.src);
    let mut padded_rows = Vec::new();
    for (row, col) in want {
        let l = ls.get(line_of(row))?;
        let n = split(text, l).len();
        if n > col {
            continue;
        }
        padded_rows.push((row, col));
        edits.push(append_cells(text, l, "   ", col + 1 - n));
    }
    if edits.is_empty() {
        return Some(None);
    }
    // 区切りを補っただけで既存の内容が変わったり、対象が補完セルのままなら書かない。
    let padded = splice(text, edits);
    let doc = super::parse(&padded);
    let after = find_table(&doc.blocks, table.src.start)?;
    let BlockKind::Table { head, rows, .. } = &table.kind else { return None };
    let BlockKind::Table { head: new_head, rows: new_rows, .. } = &after.kind else { return None };
    let tails = row_tails(text, table);
    let new_tails = row_tails(&padded, after);
    if head != new_head || rows != new_rows || tails.len() != new_tails.len()
        || tails.iter().zip(new_tails).any(|(old, new)| !new.ends_with(old))
    {
        return None;
    }
    let ls = lines(&padded, &after.src);
    for (row, col) in padded_rows {
        let cell = cell_block(after, row, col)?;
        let line = ls.get(line_of(row))?;
        let spans = split(&padded, line);
        let span = spans.get(col)?;
        if !cell.src.is_empty() || !span.contains(&cell.src.start) {
            return None;
        }
    }
    Some(Some((padded, doc)))
}

/// 表のセル (`row`, `col`) の中身を `body` にする書き換え (範囲, 入れる文字列, 文字列の中の `body` の開始位置)。
/// 外側の縦線のない行の最初のセルを空にするときは、行頭の縦線を補う (補わないと、後ろのセルが左にずれる)
fn cell_edit(text: &str, table: &Block, row: usize, col: usize, body: &str) -> Option<(Range<usize>, String, usize)> {
    let cb = cell_block(table, row, col)?;
    Some(cell_value(text, cb.src.clone(), body, col == 0, row == 0 && col + 1 == ncol_of(table)))
}

/// 空欄になっても先頭列を外枠と誤認させず、見出しの列数を維持する。検索置換でも共用する。
pub(super) fn cell_value(text: &str, src: Range<usize>, body: &str, first: bool, last_header: bool) -> (Range<usize>, String, usize) {
    if body.is_empty() && !src.is_empty() {
        let open = first && !text[..src.start].trim_end_matches([' ', '\t']).ends_with('|');
        let close = last_header && !text[src.end..].trim_start_matches([' ', '\t']).starts_with('|');
        if open || close {
            let left = if open { "| " } else { "" };
            let right = if close { " |" } else { "" };
            return (src, format!("{left}{right}"), left.len());
        }
    }
    cell_splice(text, src, body)
}

/// 表 (開始位置 `table_start`) のセル (`row`, `col`) の中身を `body` に書き換える。書き換えた全文と、中身の新しい範囲を返す。
/// 表が読めない・セルがないときは `None`。列が足りない行の、書いていないセルに書くときは、
/// その行の改行の直前に、そのセルまでの区切りを足してから書く (次の行には書かない)
pub fn write_cell_at(text: &str, table_start: usize, row: usize, col: usize, body: &str) -> Option<(String, Range<usize>)> {
    let (new, range) = edit_cells(text, super::parse(text), table_start, std::iter::once(((row, col), body)))?;
    Some((new, range?))
}

/// TSV の 1 つの値 (タブ・改行・引用符を含むなら引用符で囲む)
pub fn tsv_quote(v: &str) -> String {
    if v.contains(['\t', '\n', '\r', '"']) {
        format!("\"{}\"", v.replace('"', "\"\""))
    } else {
        v.to_string()
    }
}

/// 段落の原文 (書式つきテキストから作ったもの) を、セルの中身の原文にする。
/// 強制改行は `<br>` に、区切りにならないよう `|` は `\|` にする
pub fn cell_markdown(md: &str) -> String {
    let md = md.replace("\r\n", "\n").replace("\\\n", "<br>").replace("  \n", "<br>").replace('\n', "<br>");
    escape_pipes(&md)
}

/// エスケープされていない `|` を `\|` にする
pub(super) fn escape_pipes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut bs = 0usize;
    for c in s.chars() {
        if c == '|' && bs % 2 == 0 {
            out.push('\\');
        }
        bs = if c == '\\' { bs + 1 } else { 0 };
        out.push(c);
    }
    out
}

/// セルの中身 (範囲 `inner`。空のセルは長さ 0) を `body` に書き換える。書き換えた全文と、中身の新しい範囲を返す。
/// 空のセルに書くときは、区切りの `|` との間に空白を入れる
pub fn write_cell(text: &str, inner: Range<usize>, body: &str) -> (String, Range<usize>) {
    let (r, w, off) = cell_splice(text, inner, body);
    let start = r.start + off;
    let mut new = String::with_capacity(text.len() + w.len());
    new.push_str(&text[..r.start]);
    new.push_str(&w);
    new.push_str(&text[r.end..]);
    (new, start..start + body.len())
}

/// 縦線の手前で終わる置換・入力に共通の区切り保護。
pub(super) fn protect_separator(text: &str, end: usize, value: &mut String) {
    if value.ends_with('\\') && text[end..].starts_with('|') {
        value.push(' ');
    }
}

/// セルの中身を `body` にするために書き換える (範囲, 入れる文字列, 文字列の中の `body` の開始位置)。
/// 空のセルに書くときは、区切りの `|` までの空白を `" body "` の形にそろえる
fn cell_splice(text: &str, inner: Range<usize>, body: &str) -> (Range<usize>, String, usize) {
    let (s, e) = (inner.start.min(text.len()), inner.end.min(text.len()));
    if s != e || body.is_empty() {
        let mut value = body.to_string();
        protect_separator(text, e, &mut value);
        return (s..e, value, 0);
    }
    let line_end = text[s..].find('\n').map_or(text.len(), |i| s + i);
    let pipe = text[s..line_end].find('|').filter(|&i| text[s..s + i].trim().is_empty());
    let end = pipe.map_or(s, |i| s + i);
    let pre = if text[..s].ends_with('|') { " " } else { "" };
    let post = if pipe.is_some() { " " } else { "" };
    (s..end, format!("{pre}{body}{post}"), pre.len())
}

/// 開始位置が `start` の表を探す (引用・リストの中も)
pub fn find_table(blocks: &[Block], start: usize) -> Option<&Block> {
    lookup_table(blocks, Some(start))
}

fn lookup_table(blocks: &[Block], start: Option<usize>) -> Option<&Block> {
    for b in blocks {
        match &b.kind {
            BlockKind::Table { .. } if start.is_none_or(|pos| b.src.start == pos) => return Some(b),
            BlockKind::Quote { blocks } | BlockKind::Footnote { blocks, .. } => {
                if let Some(t) = lookup_table(blocks, start) {
                    return Some(t);
                }
            }
            BlockKind::List { items, .. } => {
                for it in items {
                    if let Some(t) = lookup_table(&it.blocks, start) {
                        return Some(t);
                    }
                }
            }
            _ => {}
        }
    }
    None
}

/// 表のセル (行, 列) の段落
pub fn cell_block(table: &Block, row: usize, col: usize) -> Option<&Block> {
    match &table.kind {
        BlockKind::Table { cells, .. } => cells.get(row)?.get(col),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// TSV (Excel などからの貼り付け)
// ---------------------------------------------------------------------------

/// TSV を読む。`"` で囲んだ値 (中の改行・タブ・`""`) も読む。最後の改行は除く。
/// 閉じの `"` (後ろが区切り・行末・終わり) がない `"` は、ただの文字として読む
pub fn parse_tsv(s: &str) -> Vec<Vec<String>> {
    let s = s.replace("\r\n", "\n");
    let s = s.strip_suffix('\n').unwrap_or(&s);
    let ch: Vec<char> = s.chars().collect();
    let mut rows = vec![Vec::new()];
    let mut cur = String::new();
    let mut i = 0;
    let mut at_start = true;
    // `"` で囲んだ値の閉じの位置 (`open` は開きの `"` の位置)
    let close_of = |open: usize| -> Option<usize> {
        let mut k = open + 1;
        while k < ch.len() {
            if ch[k] == '"' {
                if ch.get(k + 1) == Some(&'"') {
                    k += 2;
                    continue;
                }
                return matches!(ch.get(k + 1), None | Some('\t') | Some('\n')).then_some(k);
            }
            k += 1;
        }
        None
    };
    while i < ch.len() {
        let c = ch[i];
        if at_start && c == '"' {
            if let Some(end) = close_of(i) {
                let mut k = i + 1;
                while k < end {
                    cur.push(ch[k]);
                    k += if ch[k] == '"' { 2 } else { 1 };
                }
                i = end + 1;
                at_start = false;
                continue;
            }
        }
        match c {
            '\t' => {
                rows.last_mut().expect("row").push(std::mem::take(&mut cur));
                at_start = true;
            }
            '\n' => {
                rows.last_mut().expect("row").push(std::mem::take(&mut cur));
                rows.push(Vec::new());
                at_start = true;
            }
            _ => {
                cur.push(c);
                at_start = false;
            }
        }
        i += 1;
    }
    rows.last_mut().expect("row").push(cur);
    rows
}

/// 既存の編集テストで OS のクリップボード形式を指定する。
#[cfg(test)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PasteKind {
    Table, Html(String), Text,
    #[default]
    Plain,
}

#[cfg(test)]
impl PasteKind {
    pub fn content(&self, raw: &str, table: Option<TableClip>, document: Option<String>) -> super::paste::Content {
        super::paste::classify(super::paste::Formats {
            table, document, text: Some(raw.to_owned()), sheet: matches!(self, Self::Table),
            html: match self { Self::Html(s) => Some(s.clone()), Self::Text => Some("<p>本文</p>".into()), _ => None },
        })
    }
}

/// セルの値を原文にする (先頭・末尾を含めて改行は `<br>`、`|` は `\|`)
pub fn tsv_cell(v: &str) -> String {
    let v = v.replace("\r\n", "\n");
    // 空白だけの値を空セルに変えない。全角空白も本文の一部。
    let v = v.split('\n').map(|line| {
        let trimmed = line.trim_matches([' ', '\t']);
        if line.trim().is_empty() { line } else { trimmed }
    }).collect::<Vec<_>>().join("<br>");
    escape_pipes(&v)
}

/// TSV から表の原文を作る (最初の行を見出しにする)。各行の先頭に `prefix` を付け、改行は `eol`。最後の改行は付けない
#[cfg(test)]
pub fn table_markdown(grid: &[Vec<String>], prefix: &str, eol: &str) -> String {
    TableClip::from_tsv(grid).markdown(prefix, eol)
}

/// 表 (の一部) の写し。`cells` はセルの中身の原文 (最初の行が見出し)。`aligns` は列の寄せ (なければ寄せなし)
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TableClip {
    pub aligns: Vec<Align>,
    pub cells: Vec<Vec<String>>,
    /// 表全体のコピーだけ、行末や非表示列を含む行の原文を持つ。
    pub(super) source: Option<Vec<String>>,
    /// 専用形式から読み戻した原文。元の位置への貼り戻しだけで使う。
    pub(super) original: Option<String>,
}

impl TableClip {
    /// TSV の値から (セルの中身の原文にする)
    pub fn from_tsv(grid: &[Vec<String>]) -> TableClip {
        TableClip { original: None, source: None, aligns: Vec::new(), cells: grid.iter().map(|r| r.iter().map(|v| tsv_cell(v)).collect()).collect() }
    }

    /// Markdown の表 (最初の表) から
    pub fn from_markdown(md: &str) -> Option<TableClip> {
        fn read(text: &str) -> Option<TableClip> {
            let doc = super::parse(text);
            let b = lookup_table(&doc.blocks, None)?;
            let BlockKind::Table { aligns, cells, .. } = &b.kind else { return None };
            Some(TableClip {
                original: None,
                source: Some(clip_lines(text, b)?),
                aligns: aligns.clone(),
                cells: cells.iter().map(|r| r.iter().map(|c| text.get(c.src.clone()).unwrap_or("").to_string()).collect()).collect(),
            })
        }
        let mut clip = read(md).or_else(|| {
            // リストの続きの行だけを切り出すと、深い字下げがコードとして読まれることがある。
            let first = md.lines().next()?;
            let prefix = &first[..first.len() - first.trim_start_matches([' ', '\t', '>']).len()];
            if prefix.is_empty() {
                return None;
            }
            let body = md.lines().map(|line| line.strip_prefix(prefix).unwrap_or(line)).collect::<Vec<_>>().join("\n");
            read(&body)
        })?;
        clip.original = Some(md.to_string());
        Some(clip)
    }

    /// 行の接頭辞と改行は貼り付け先に依存する。セル・寄せ・非表示部分を含む各行を照合する。
    pub(super) fn same_table(&self, other: &Self) -> bool {
        self.cells == other.cells && self.aligns == other.aligns && self.source == other.source
    }

    pub(super) fn has_hidden_columns(&self) -> bool {
        self.source.as_ref().is_some_and(|lines| {
            let width = self.ncol();
            lines.iter().any(|s| !hidden_tail(row_tail(s, width)).is_empty())
        })
    }

    /// 表示セルだけのコピーでは失われる非表示列・行末の空白があるか。
    pub(super) fn needs_source(&self) -> bool {
        self.has_hidden_columns() || self.source.as_ref().is_some_and(|lines| lines.iter().any(|s| s.ends_with([' ', '\t'])))
    }

    /// 列の数
    pub fn ncol(&self) -> usize {
        self.cells.iter().map(|r| r.len()).max().unwrap_or(0).max(self.aligns.len()).max(1)
    }

    /// Markdown の表の原文 (各行に `prefix` を付け、`eol` でつなぐ。最後の改行はなし)
    pub fn markdown(&self, prefix: &str, eol: &str) -> String {
        if let Some(lines) = &self.source {
            return lines.iter().map(|line| format!("{prefix}{line}")).collect::<Vec<_>>().join(eol);
        }
        let ncol = self.ncol();
        let row = |r: &[String]| {
            let mut s = format!("{prefix}|");
            for c in 0..ncol {
                let v = r.get(c).map(String::as_str).unwrap_or("");
                if v.is_empty() {
                    s.push_str("   |");
                } else {
                    s.push_str(&format!(" {v} |"));
                }
            }
            s
        };
        let mut out = Vec::new();
        out.push(row(self.cells.first().map(Vec::as_slice).unwrap_or(&[])));
        let sep: String = (0..ncol)
            .map(|c| match self.aligns.get(c) {
                Some(Align::Left) => " :--- |",
                Some(Align::Center) => " :---: |",
                Some(Align::Right) => " ---: |",
                _ => " --- |",
            })
            .collect();
        out.push(format!("{prefix}|{sep}"));
        for r in self.cells.iter().skip(1) {
            out.push(row(r));
        }
        out.join(eol)
    }
}

fn clip_lines(text: &str, table: &Block) -> Option<Vec<String>> {
    let BlockKind::Table { cells, .. } = &table.kind else { return None };
    let rows = lines(text, &table.src);
    if rows.len() != cells.len() + 1 {
        return None;
    }
    let prefix = super::blockops::prefix_for(text, table.src.start);
    Some(rows.iter().map(|l| {
        text[l.full_start..l.end].strip_prefix(&prefix).unwrap_or(&text[l.start..l.end]).to_string()
    }).collect())
}

/// 表の範囲の写し (ないセルは空)
pub fn range_clip(text: &str, table_start: usize, rows: (usize, usize), cols: (usize, usize)) -> Option<TableClip> {
    let doc = super::parse(text);
    let t = find_table(&doc.blocks, table_start)?;
    let BlockKind::Table { aligns, .. } = &t.kind else { return None };
    let ((r0, r1), (c0, c1)) = ((rows.0.min(rows.1), rows.0.max(rows.1)), (cols.0.min(cols.1), cols.0.max(cols.1)));
    let cells = (r0..=r1)
        .map(|r| (c0..=c1).map(|c| cell_block(t, r, c).and_then(|cb| text.get(cb.src.clone())).unwrap_or("").to_string()).collect())
        .collect();
    let aligns = (c0..=c1).map(|c| aligns.get(c).copied().unwrap_or(Align::None)).collect();
    let whole = matches!(&t.kind, BlockKind::Table { cells, .. } if r0 == 0 && r1 + 1 == cells.len() && c0 == 0 && c1 + 1 == ncol_of(t));
    Some(TableClip { original: None, aligns, cells, source: if whole { Some(clip_lines(text, t)?) } else { None } })
}

/// 非表示部分を持つ表の貼り付け。貼り付け先にも保護が必要な原文があれば上書きしない。
pub(super) fn replace_whole(text: &str, start: usize, clip: &TableClip) -> Option<String> {
    let doc = super::parse(text);
    let table = doc.blocks.iter().find(|b| b.src.start == start && matches!(b.kind, BlockKind::Table { .. }))?;
    let ls = lines(text, &table.src);
    let width = ncol_of(table);
    if ls.iter().any(|l| {
        let s = &text[l.start..l.end];
        s.ends_with([' ', '\t']) || !hidden_tail(row_tail(s, width)).is_empty()
    }) {
        return None;
    }
    let end = ls.last()?.end;
    let new = splice(text, vec![(start..end, clip.markdown("", eol_of(text)))]);
    let parsed = super::parse(&new);
    let after = find_table(&parsed.blocks, start)?;
    if clip.source.as_ref()? != &clip_lines(&new, after)? {
        return None;
    }
    Some(new)
}

/// 表の範囲を HTML の表にする (Excel・Word などに貼り付けるため)。見出しの行は `<th>`
pub fn range_html(text: &str, table_start: usize, rows: (usize, usize), cols: (usize, usize)) -> Option<String> {
    let doc = super::parse(text);
    let t = find_table(&doc.blocks, table_start)?;
    let BlockKind::Table { aligns, .. } = &t.kind else { return None };
    let ((r0, r1), (c0, c1)) = ((rows.0.min(rows.1), rows.0.max(rows.1)), (cols.0.min(cols.1), cols.0.max(cols.1)));
    let mut s = String::from("<table>");
    for r in r0..=r1 {
        s.push_str("<tr>");
        for c in c0..=c1 {
            let tag = if r == 0 { "th" } else { "td" };
            let style = match aligns.get(c) {
                Some(Align::Left) => " style=\"text-align:left\"",
                Some(Align::Center) => " style=\"text-align:center\"",
                Some(Align::Right) => " style=\"text-align:right\"",
                _ => "",
            };
            let body = match cell_block(t, r, c).map(|cb| &cb.kind) {
                Some(BlockKind::Paragraph { inlines }) => inlines_html(inlines),
                _ => String::new(),
            };
            s.push_str(&format!("<{tag}{style}>{body}</{tag}>"));
        }
        s.push_str("</tr>");
    }
    s.push_str("</table>");
    Some(s)
}

pub(crate) fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// 行内の要素を HTML にする (太字・斜体・取り消し線・コード・リンク・改行)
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
            Inline::SoftBreak => s.push(' '),
            // セルの中の改行 (Excel では同じセルの中の改行として読む)
            Inline::HardBreak => s.push_str("<br style=\"mso-data-placement:same-cell\">"),
            Inline::Image { alt, .. } => s.push_str(&html_escape(alt)),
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

/// TSV の値を、表のセル (`row`, `col`) から右下へ流し込む。足りない行・列は足す。
/// 書き換えた全文と、流し込んだ最初のセルを返す
#[cfg(test)]
pub fn fill(text: &str, table_start: usize, row: usize, col: usize, grid: &[Vec<String>]) -> Option<(String, (usize, usize))> {
    fill_cells(text, table_start, row, col, &TableClip::from_tsv(grid).cells).map(|(new, _)| (new, (row, col)))
}

/// セルの原文を流し込み、書き換えた全文と最後に書いた値の範囲を返す。
pub fn fill_cells(text: &str, table_start: usize, row: usize, col: usize, grid: &[Vec<String>]) -> Option<(String, Range<usize>)> {
    let h = grid.len();
    let w = grid.iter().map(|r| r.len()).max().unwrap_or(0);
    if h == 0 || w == 0 {
        return None;
    }
    // 既存の本文行は非表示列を保護し、書き込み先の不足分だけを edit_cells で補う。
    let doc = super::parse(text);
    let t = find_table(&doc.blocks, table_start)?;
    let ls = lines(text, &t.src);
    let ncol = ncol_of(t);
    let width = ncol.max(col.checked_add(w)?);
    let height = row.checked_add(h)?;
    let mut edits = Vec::new();
    if width > ncol {
        for (l, cell) in [(ls.first()?, "   "), (ls.get(1)?, " --- ")] {
            edits.push(append_cells(text, l, cell, width - ncol));
        }
        // 非表示列の直前に空欄を挿入し、貼り付け対象外の行も含めて元の末尾を右へ送る。
        for line in ls.iter().skip(2) {
            let tail = row_tail(&text[line.start..line.end], ncol);
            if !hidden_tail(tail).is_empty() {
                let at = line.end - tail.len();
                edits.push((at..at, "|   ".repeat(width - ncol)));
            }
        }
    }
    let nrows = ls.len().checked_sub(1)?;
    if height > nrows {
        let prefix = &text[ls.get(1)?.full_start..ls[1].start];
        let at = ls.last()?.end;
        let rows = format!("{}{}", eol_of(text), empty_row(prefix, width)).repeat(height - nrows);
        // 本文がまだない場合、区切り行の列追加と挿入位置が同じになる。
        edits.insert(0, (at..at, rows));
    }
    let expanded = splice(text, edits);
    let doc = if expanded != text {
        let parsed = super::parse(&expanded);
        let after = find_table(&parsed.blocks, table_start)?;
        let BlockKind::Table { cells, .. } = &t.kind else { return None };
        let BlockKind::Table { cells: result, .. } = &after.kind else { return None };
        if ncol_of(after) != width || result.len() != nrows.max(height) {
            return None;
        }
        let tails = row_tails(text, t);
        let new_tails = row_tails(&expanded, after);
        if !tails_preserved(tails.get(2..)?, new_tails.get(2..tails.len())?)
            || result.iter().any(|row| row.iter().skip(ncol).any(|c| !c.src.is_empty()))
        {
            return None;
        }
        for (r, line) in cells.iter().enumerate() {
            for (c, old) in line.iter().enumerate() {
                let new = cell_block(after, r, c)?;
                if old.kind != new.kind || text[old.src.clone()] != expanded[new.src.clone()] {
                    return None;
                }
            }
        }
        parsed
    } else {
        doc
    };
    let items = grid.iter().enumerate().flat_map(|(i, line)| {
        line.iter().enumerate().map(move |(j, body)| ((row + i, col + j), body.as_str()))
    });
    let (new, written) = edit_cells(&expanded, doc, table_start, items)?;
    Some((new, written?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown::parse;

    fn table(text: &str) -> Block {
        fn go(bs: &[Block]) -> Option<Block> {
            bs.iter().find_map(|b| match &b.kind {
                BlockKind::Table { .. } => Some(b.clone()),
                BlockKind::Quote { blocks } => go(blocks),
                BlockKind::List { items, .. } => items.iter().find_map(|it| go(&it.blocks)),
                _ => None,
            })
        }
        go(&parse(text).blocks).unwrap_or_else(|| panic!("no table: {text:?}"))
    }

    fn cell_texts(text: &str) -> Vec<Vec<String>> {
        let t = table(text);
        let BlockKind::Table { cells, .. } = &t.kind else { unreachable!() };
        cells.iter().map(|r| r.iter().map(|c| text[c.src.clone()].to_string()).collect()).collect()
    }

    #[test]
    fn cell_ranges_are_trimmed_contents() {
        let t = "| a | b |\n|---|:-:|\n| x |  |\n|| y |\n";
        assert_eq!(cell_texts(t), vec![vec!["a", "b"], vec!["x", ""], vec!["", "y"]]);
        let tb = table(t);
        let BlockKind::Table { cells, .. } = &tb.kind else { unreachable!() };
        assert_eq!(cells[1][1].src, 26..26, "空のセルは最初の空白の後ろ");
        assert_eq!(cells[2][0].src, 30..30, "空白もないセルは区切りの直後");
        let q = "> | a | b |\n> |---|---|\n> | `c\\|d` | **e** |\n";
        assert_eq!(cell_texts(q), vec![vec!["a", "b"], vec!["`c\\|d`", "**e**"]]);
        let n = "a | b\n--|--\n1 | 2";
        assert_eq!(cell_texts(n), vec![vec!["a", "b"], vec!["1", "2"]]);
    }

    #[test]
    fn omitted_cells_sit_at_the_end_of_their_own_row() {
        let t = "| a | b | c |\n|---|---|---|\n| x |\nz | 1 | 2 |\n| q |";
        let tb = table(t);
        let BlockKind::Table { cells, .. } = &tb.kind else { unreachable!() };
        let row1_end = t.find("| x |").unwrap() + "| x |".len();
        assert_eq!(cells[1][1].src, row1_end..row1_end, "{cells:?}");
        assert_eq!(cells[1][2].src, row1_end..row1_end);
        assert_eq!(cells[2][0].src.start, t.find("z").unwrap());
        assert_eq!(cells[3][1].src, t.len()..t.len(), "文書の末尾の行");
        // CRLF
        let t = "| a | b |\r\n|---|---|\r\n| x |\r\n| y | 1 |\r\n";
        let tb = table(t);
        let BlockKind::Table { cells, .. } = &tb.kind else { unreachable!() };
        let e = t.find("| x |").unwrap() + 5;
        assert_eq!(cells[1][1].src, e..e);
    }

    #[test]
    fn regression_padding_after_backslashes() {
        for n in 1..=4 {
            let path = format!("C:\\work{}", "\\".repeat(n));
            let src = format!("名前 | パス | 備考\n---|---|---\nA | {path}\nB | D:\\data | 使用中\n");
            let (new, _) = write_cell_at(&src, 0, 1, 2, "確認済").unwrap_or_else(|| panic!("末尾の連続数 {n}"));
            let doc = super::super::parse(&new);
            let t = &doc.blocks[0];
            for (row, col, expected) in [(1, 0, "A"), (1, 1, path.as_str()), (1, 2, "確認済"), (2, 2, "使用中")] {
                assert_eq!(&new[cell_block(t, row, col).unwrap().src.clone()], expected, "{new}");
            }
        }
    }

    #[test]
    fn writing_an_omitted_cell_pads_its_own_row() {
        let t = "| a | b | c |\n|---|---|---|\n| x |\n| y | 2 | 3 |\n";
        let (n, r) = write_cell_at(t, 0, 1, 1, "B").unwrap();
        assert_eq!(n, "| a | b | c |\n|---|---|---|\n| x | B |\n| y | 2 | 3 |\n");
        assert_eq!(&n[r.clone()], "B");
        assert_eq!(cell_block(&table(&n), 1, 1).unwrap().src, r);
        let (n, r) = write_cell_at(t, 0, 1, 2, "C").unwrap();
        assert_eq!(n, "| a | b | c |\n|---|---|---|\n| x |   | C |\n| y | 2 | 3 |\n");
        assert_eq!(cell_block(&table(&n), 1, 2).unwrap().src, r);
        // 空を書くだけなら、何も足さない
        assert_eq!(write_cell_at(t, 0, 1, 2, "").unwrap().0, t);
        // 外側の縦線のない行・文書の末尾・CRLF
        let t = "a | b | c\n--|--|--\nx | y";
        let (n, r) = write_cell_at(t, 0, 1, 2, "Z").unwrap();
        assert_eq!(cell_texts(&n)[1], vec!["x", "y", "Z"], "{n:?}");
        assert_eq!(&n[r], "Z");
        let t = "| a | b |\r\n|---|---|\r\n| x |\r\n| y | 1 |\r\n";
        let (n, _) = write_cell_at(t, 0, 1, 1, "B").unwrap();
        assert_eq!(n, "| a | b |\r\n|---|---|\r\n| x | B |\r\n| y | 1 |\r\n");
        // 書き込み (複数) も同じ
        let t = "| a | b |\n|---|---|\n| x |\n| y |\n";
        let n = write_cells(t, 0, &[((1, 1), "p".into()), ((2, 1), "q".into())]).unwrap();
        assert_eq!(cell_texts(&n), vec![vec!["a", "b"], vec!["x", "p"], vec!["y", "q"]], "{n:?}");
    }

    #[test]
    fn emptying_the_first_cell_without_outer_pipes_keeps_columns() {
        let t = "a | b | c\n--|--|--\nx | 1 | 2\ny | 3 | 4";
        let (n, r) = write_cell_at(t, 0, 1, 0, "").unwrap();
        assert_eq!(cell_texts(&n), vec![vec!["a", "b", "c"], vec!["", "1", "2"], vec!["y", "3", "4"]], "{n:?}");
        assert_eq!(cell_block(&table(&n), 1, 0).unwrap().src, r);
        let n = clear_cells(t, 0, (1, 2), (0, 1)).unwrap();
        assert_eq!(cell_texts(&n), vec![vec!["a", "b", "c"], vec!["", "", "2"], vec!["", "", "4"]], "{n:?}");
        let q = "> a | b\n> --|--\n> x | 1";
        let (n, _) = write_cell_at(q, 2, 1, 0, "").unwrap();
        assert_eq!(cell_texts(&n)[1], vec!["", "1"], "{n:?}");
        // 外側の縦線のある表は、今までどおり
        let t = "| a | b |\n|---|---|\n| x | 1 |\n";
        assert_eq!(write_cell_at(t, 0, 1, 0, "").unwrap().0, "| a | b |\n|---|---|\n|  | 1 |\n");
    }

    #[test]
    fn br_in_cell_is_hard_break() {
        let tb = table("| a |\n|---|\n| x<br>y |\n");
        let BlockKind::Table { rows, cells, .. } = &tb.kind else { unreachable!() };
        assert!(rows[0][0].contains(&crate::markdown::Inline::HardBreak));
        assert!(matches!(&cells[1][0].kind, BlockKind::Paragraph { inlines } if inlines.contains(&crate::markdown::Inline::HardBreak)));
    }

    #[test]
    fn split_matches_parser_spans() {
        for t in ["| a | b |\n|---|---|\n| 1 | 2 |\n", "a | b\n--|--\n1 | 2\n", "> | a | b |\n> |---|---|\n> | 1 \\| x | 2 |\n", "- | a | b |\n  |---|---|\n  | 1 | 2 |\n"] {
            let tb = table(t);
            let ls = lines(t, &tb.src);
            assert_eq!(ls.len(), 3, "{t:?}");
            let BlockKind::Table { cells, .. } = &tb.kind else { unreachable!() };
            for (row, k) in [(0usize, 0usize), (1, 2)] {
                let spans = split(t, &ls[k]);
                let trimmed: Vec<String> = spans.iter().map(|s| t[s.clone()].trim().to_string()).collect();
                let want: Vec<String> = cells[row].iter().map(|c| t[c.src.clone()].to_string()).collect();
                assert_eq!(trimmed, want, "{t:?}");
            }
        }
    }

    fn run(t: &str, row: usize, col: usize, cmd: TableCmd) -> Option<(String, (usize, usize))> {
        apply(t, &table(t), row, col, cmd)
    }

    #[test]
    fn rows_are_added_and_removed() {
        let t = "| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n";
        assert_eq!(run(t, 1, 1, TableCmd::RowAbove), Some(("| a | b |\n|---|---|\n|   |   |\n| 1 | 2 |\n| 3 | 4 |\n".into(), (1, 1))));
        assert_eq!(run(t, 2, 0, TableCmd::RowBelow), Some(("| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n|   |   |\n".into(), (3, 0))));
        assert_eq!(run(t, 0, 0, TableCmd::RowBelow).unwrap().0, "| a | b |\n|---|---|\n|   |   |\n| 1 | 2 |\n| 3 | 4 |\n");
        assert_eq!(run(t, 0, 0, TableCmd::RowAbove), None, "見出しの上には入れない");
        assert_eq!(run(t, 1, 0, TableCmd::DelRow), Some(("| a | b |\n|---|---|\n| 3 | 4 |\n".into(), (1, 0))));
        assert_eq!(run(t, 2, 0, TableCmd::DelRow), Some(("| a | b |\n|---|---|\n| 1 | 2 |\n".into(), (1, 0))));
        assert_eq!(run(t, 0, 0, TableCmd::DelRow), None, "見出しは消せない");
        // 最後の行に改行がない・CRLF・引用の中
        let n = "| a |\n|---|\n| 1 |";
        assert_eq!(run(n, 1, 0, TableCmd::RowBelow).unwrap().0, "| a |\n|---|\n| 1 |\n|   |");
        assert_eq!(run(n, 1, 0, TableCmd::DelRow).unwrap().0, "| a |\n|---|");
        let c = "| a |\r\n|---|\r\n| 1 |\r\n";
        assert_eq!(run(c, 1, 0, TableCmd::RowBelow).unwrap().0, "| a |\r\n|---|\r\n| 1 |\r\n|   |\r\n");
        let q = "> | a |\n> |---|\n> | 1 |\n";
        assert_eq!(run(q, 1, 0, TableCmd::RowAbove).unwrap().0, "> | a |\n> |---|\n> |   |\n> | 1 |\n");
        // 書き換えた後も表として読める
        for (s, _) in [run(q, 1, 0, TableCmd::RowAbove).unwrap()] {
            assert_eq!(cell_texts(&s).len(), 3);
        }
    }

    #[test]
    fn columns_are_added_and_removed() {
        let t = "| a | b |\n|:--|--:|\n| 1 | 2 |\n";
        assert_eq!(run(t, 1, 0, TableCmd::ColLeft), Some(("|   | a | b |\n| --- |:--|--:|\n|   | 1 | 2 |\n".into(), (1, 0))));
        assert_eq!(run(t, 1, 0, TableCmd::ColRight), Some(("| a |   | b |\n|:--| --- |--:|\n| 1 |   | 2 |\n".into(), (1, 1))));
        assert_eq!(run(t, 1, 1, TableCmd::ColRight), Some(("| a | b |   |\n|:--|--:| --- |\n| 1 | 2 |   |\n".into(), (1, 2))));
        assert_eq!(run(t, 1, 0, TableCmd::DelCol), Some(("| b |\n|--:|\n| 2 |\n".into(), (1, 0))));
        assert_eq!(run(t, 1, 1, TableCmd::DelCol), Some(("| a |\n|:--|\n| 1 |\n".into(), (1, 0))));
        assert_eq!(run("| a |\n|---|\n| 1 |\n", 1, 0, TableCmd::DelCol), None, "最後の 1 列は消せない");
        let n = "a | b\n--|--\n1 | 2";
        assert_eq!(cell_texts(&run(n, 1, 1, TableCmd::ColRight).unwrap().0), vec![vec!["a", "b", ""], vec!["1", "2", ""]]);
        assert_eq!(cell_texts(&run(n, 1, 0, TableCmd::ColLeft).unwrap().0), vec![vec!["", "a", "b"], vec!["", "1", "2"]]);
        assert_eq!(cell_texts(&run(n, 1, 0, TableCmd::DelCol).unwrap().0), vec![vec!["b"], vec!["2"]]);
        // 列が足りない行 (書いていないセル) は、そのまま
        let s = "| a | b |\n|---|---|\n| 1 |\n";
        assert_eq!(run(s, 0, 1, TableCmd::ColRight).unwrap().0, "| a | b |   |\n|---|---| --- |\n| 1 |\n");
    }

    #[test]
    fn alignment_rewrites_only_the_delimiter_cell() {
        let t = "| a | b |\n|---|-----|\n| 1 | 2 |\n";
        assert_eq!(run(t, 1, 1, TableCmd::Align(Align::Center)).unwrap().0, "| a | b |\n|---| :-----: |\n| 1 | 2 |\n");
        assert_eq!(run(t, 0, 0, TableCmd::Align(Align::Right)).unwrap().0, "| a | b |\n| ---: |-----|\n| 1 | 2 |\n");
        let tb = table(&run(t, 0, 0, TableCmd::Align(Align::Left)).unwrap().0);
        let BlockKind::Table { aligns, .. } = &tb.kind else { unreachable!() };
        assert_eq!(aligns, &vec![Align::Left, Align::None]);
    }

    #[test]
    fn writing_cells() {
        let t = "| a | b |\n|---|---|\n| x |  |\n||y|\n";
        let tb = table(t);
        let c = |r: usize, k: usize| cell_block(&tb, r, k).unwrap().src.clone();
        assert_eq!(write_cell(t, c(1, 0), "xyz").0, "| a | b |\n|---|---|\n| xyz |  |\n||y|\n");
        assert_eq!(write_cell(t, c(1, 1), "z"), ("| a | b |\n|---|---|\n| x | z |\n||y|\n".into(), 26..27));
        assert_eq!(write_cell(t, c(2, 0), "z"), ("| a | b |\n|---|---|\n| x |  |\n| z |y|\n".into(), 31..32));
        assert_eq!(write_cell(t, c(1, 0), "").0, "| a | b |\n|---|---|\n|  |  |\n||y|\n");
        // 書いた後の範囲は、解析し直したセルの範囲と同じ
        let (n, r) = write_cell(t, c(2, 0), "z");
        assert_eq!(cell_block(&table(&n), 2, 0).unwrap().src, r);
        assert_eq!(cell_markdown("a\\\nb  \nc|d\\|e"), "a<br>b<br>c\\|d\\|e");
        assert_eq!(cell_markdown("a\\\\|b"), "a\\\\\\|b");
    }

    #[test]
    fn tsv_reading_and_tables() {
        assert_eq!(parse_tsv("a\tb\r\n1\t2\r\n"), vec![vec!["a", "b"], vec!["1", "2"]]);
        assert_eq!(parse_tsv("\"x\ny\"\t\"q\"\"q\"\n3\t"), vec![vec!["x\ny", "q\"q"], vec!["3", ""]]);
        assert_eq!(parse_tsv("\"a\tb"), vec![vec!["\"a", "b"]], "閉じていない引用符は文字のまま");
        assert_eq!(parse_tsv("abc"), vec![vec!["abc"]]);
        assert_eq!(parse_tsv("a\tb"), vec![vec!["a", "b"]]);
        let g = parse_tsv("名前\t値\nx|y\t1\n\"改\n行\"\t");
        assert_eq!(table_markdown(&g, "", "\n"), "| 名前 | 値 |\n| --- | --- |\n| x\\|y | 1 |\n| 改<br>行 |   |");
        assert_eq!(cell_texts(&format!("{}\n", table_markdown(&g, "", "\n"))).len(), 3);
        assert_eq!(table_markdown(&parse_tsv("a\tb"), "> ", "\r\n"), "> | a | b |\r\n> | --- | --- |");
    }

    #[test]
    fn range_commands() {
        let t = "| a | b | c |\n|---|---|---|\n| 1 | 2 | 3 |\n| 4 | 5 | 6 |\n| 7 | 8 | 9 |\n";
        // 行をまとめて消す
        let (n, at) = apply_range(t, 0, (1, 2), (0, 1), TableCmd::DelRow).unwrap();
        assert_eq!(cell_texts(&n), vec![vec!["a", "b", "c"], vec!["7", "8", "9"]]);
        assert_eq!(at, (1, 0));
        let (n, at) = apply_range(t, 0, (3, 2), (0, 0), TableCmd::DelRow).unwrap();
        assert_eq!(cell_texts(&n), vec![vec!["a", "b", "c"], vec!["1", "2", "3"]]);
        assert_eq!(at, (1, 0));
        assert!(apply_range(t, 0, (0, 1), (0, 0), TableCmd::DelRow).is_none(), "見出しの行は消せない");
        // 列をまとめて消す
        let (n, at) = apply_range(t, 0, (0, 3), (1, 2), TableCmd::DelCol).unwrap();
        assert_eq!(cell_texts(&n), vec![vec!["a"], vec!["1"], vec!["4"], vec!["7"]]);
        assert_eq!(at, (0, 0));
        assert!(apply_range(t, 0, (0, 0), (0, 2), TableCmd::DelCol).is_none(), "列をすべては消せない");
        // 寄せは範囲の列のすべて
        let (n, _) = apply_range(t, 0, (1, 1), (0, 1), TableCmd::Align(Align::Right)).unwrap();
        assert!(n.contains("| ---: | ---: |---|"), "{n}");
        // 行・列を入れるのは範囲の端
        let (n, at) = apply_range(t, 0, (1, 2), (0, 0), TableCmd::RowBelow).unwrap();
        assert_eq!(cell_texts(&n)[3], vec!["", "", ""]);
        assert_eq!(at, (3, 0));
        let (n, at) = apply_range(t, 0, (1, 1), (0, 1), TableCmd::ColRight).unwrap();
        assert_eq!(cell_texts(&n)[1], vec!["1", "2", "", "3"]);
        assert_eq!(at, (1, 2));
    }

    #[test]
    fn clearing_and_writing_cells() {
        let t = "| a | b |\n|---|---|\n| 1 | 2 |\n| 3 |\n";
        let n = clear_cells(t, 0, (2, 1), (1, 0)).unwrap();
        assert_eq!(cell_texts(&n)[..2], [vec!["a", "b"], vec!["", ""]]);
        assert_eq!(cell_texts(&n)[2][0], "");
        assert!(clear_cells(&n, 0, (1, 1), (0, 1)).is_none(), "消すものがない");
        let n = write_cells(t, 0, &[((1, 0), "**1**".into()), ((1, 1), "2".into()), ((2, 1), "x".into())]).unwrap();
        assert_eq!(cell_texts(&n)[..2], [vec!["a", "b"], vec!["**1**", "2"]]);
        assert_eq!(cell_texts(&n)[2][0], "3");
        assert!(write_cells(t, 0, &[((1, 1), "2".into())]).is_none());
        assert_eq!(tsv_quote("a"), "a");
        assert_eq!(tsv_quote("a\"b\nc"), "\"a\"\"b\nc\"");
    }

    #[test]
    fn clips_to_markdown_and_html() {
        let t = "| a | **b** |\n|:-:|---:|\n| 1 | x<br>y |\n| `c\\|d` |\n";
        let c = range_clip(t, 0, (0, 2), (0, 1)).unwrap();
        assert_eq!(c.aligns, vec![Align::Center, Align::Right]);
        assert_eq!(c.cells, vec![vec!["a", "**b**"], vec!["1", "x<br>y"], vec!["`c\\|d`", ""]]);
        let md = c.markdown("", "\n");
        assert_eq!(md, t.trim_end_matches('\n'), "表全体は区切り行と省略セルも原文を保つ");
        assert!(TableClip::from_markdown(&md).unwrap().same_table(&c), "Markdown から読み戻せる");
        let h = range_html(t, 0, (0, 1), (0, 1)).unwrap();
        assert_eq!(
            h,
            "<table><tr><th style=\"text-align:center\">a</th><th style=\"text-align:right\"><b>b</b></th></tr>\
             <tr><td style=\"text-align:center\">1</td><td style=\"text-align:right\">x<br style=\"mso-data-placement:same-cell\">y</td></tr></table>"
        );
        // 一部だけ (見出しを含まない) は、最初の行が見出しになる
        let c = range_clip(t, 0, (1, 2), (1, 1)).unwrap();
        assert_eq!(c.markdown("> ", "\n"), "> | x<br>y |\n> | ---: |\n> |   |");
        // 書式つきの値の流し込み
        let (n, _) = fill_cells(t, 0, 1, 0, &[vec!["**z**".to_string()]]).unwrap();
        assert!(n.contains("| **z** | x<br>y |"), "{n}");
    }

    #[test]
    fn review2_paste_leaves_unrelated_paths_untouched() {
        let src = "名前 | パス | 備考\n---|---|---\nA | C:\\work\\\nB | D:\\data | 使用中\nC | E:\\data | 保管中\n";
        let (new, _) = fill(src, 0, 2, 2, &parse_tsv("確認済\n未確認")).unwrap();
        assert_eq!(new, src.replace("使用中", "確認済").replace("保管中", "未確認"));
        let clip = range_clip(src, 0, (3, 3), (1, 2)).unwrap();
        let (new, _) = fill_cells(src, 0, 2, 1, &clip.cells).unwrap();
        assert_eq!(new, src.replace("D:\\data | 使用中", "E:\\data | 保管中"));
        let (new, _) = fill(src, 0, 1, 2, &parse_tsv("一\n二")).unwrap();
        assert_eq!(cell_texts(&new)[1], ["A", "C:\\work\\", "一"]);
    }

    #[test]
    fn review2_paste_expands_only_needed_rows() {
        let src = "a|b\n---|---\nA|C:\\work\\\nB|D:\\data\n";
        let (new, _) = fill(src, 0, 2, 1, &parse_tsv("X\tY")).unwrap();
        assert!(new.contains("\nA|C:\\work\\\n"));
        assert_eq!(cell_texts(&new)[2], ["B", "X", "Y"]);
        let (new, _) = fill("a|b\n---|---", 0, 0, 1, &parse_tsv("X\tY\nP\tQ")).unwrap();
        assert_eq!(cell_texts(&new), [["a", "X", "Y"], ["", "P", "Q"]]);
    }

    #[test]
    fn review2_backslash_before_separator() {
        let src = "名前|パス|備考\n---|---|---\nA|C:\\work|使用中\nB|D:\\data|保管中\n";
        for body in [r"C:\work\\", r"C:\work\"] {
            let (new, range) = write_cell_at(src, 0, 1, 1, body).unwrap();
            assert_eq!(cell_texts(&new)[1], ["A", body, "使用中"]);
            assert_eq!(&new[range], body);
        }
        assert!(write_cell_at(src, 0, 1, 1, "x|y").is_none());
        assert!(fill_cells(src, 0, 1, 1, &[vec!["x|y".into()]]).is_none());
    }

    #[test]
    fn review2_even_backslashes_inside_cell() {
        let src = "列1 | 列2 | 列3\n---|---|---\nA | B\\\\|C\nD | E | F\n";
        let (new, _) = write_cell_at(src, 0, 1, 2, "X").unwrap();
        assert_eq!(cell_texts(&new)[1], ["A", r"B\\|C", "X"]);
        let (new, _) = fill(src, 0, 1, 2, &parse_tsv("X\nY")).unwrap();
        assert_eq!(cell_texts(&new)[1], ["A", r"B\\|C", "X"]);
    }

    #[test]
    fn review3_last_cell_without_outer_pipe() {
        for tail in ["", " ", " \t"] {
            let src = format!("a|b\n---|---\nx|y{tail}\nu|v|保留");
            let (new, _) = write_cell_at(&src, 0, 1, 1, "").unwrap();
            assert_eq!(new, src.replace("x|y", "x|"));
            let (new, _) = write_cell_at(&src, 0, 1, 1, "z ").unwrap();
            assert_eq!(new, src.replace("x|y", "x|z "));
        }
    }

    #[test]
    fn review3_padding_preserves_line_endings() {
        for ending in [" \t", "\t", "  "] {
            for close in ["|", ""] {
                let src = format!("a|b|c\r\n---|---|---\r\nA|B\\{close}{ending}\r\nD|E|F");
                let (new, _) = write_cell_at(&src, 0, 1, 2, "X").unwrap();
                assert!(new.contains(&format!("| X |{ending}\r\nD|E|F")), "{new:?}");
                assert_eq!(cell_texts(&new)[1][1], format!("B\\{close}"));
                let src = format!("a|b|c\n---|---|---\nA|B{close}{ending}");
                let (new, _) = fill(&src, 0, 1, 2, &parse_tsv("Y")).unwrap();
                assert!(new.ends_with(&format!("| Y |{ending}")), "{new:?}");
            }
        }
    }

    #[test]
    fn review3_hidden_columns_survive_table_edits() {
        for width in 2..=4 {
            for outer in ["", "|"] {
                for ws in ["", " ", "\t"] {
                    for n in 0..=4 {
                        for eol in ["\n", "\r\n"] {
                            let head = format!("{outer}h{}{}", "|h".repeat(width - 1), outer);
                            let rule = format!("{outer}---{}{}", "|---".repeat(width - 1), outer);
                            let left = format!("{outer}A{}{}{}", "|x".repeat(width - 2), "\\".repeat(n), ws);
                            let left = if n > 0 && ws.is_empty() { format!("{left}|中") } else { left };
                            let tail = format!("|{ws}保留{ws}||末尾\\|値{outer} \t");
                            let row = format!("{left}|{ws}10{ws}{tail}");
                            let other = row.replace("10", "20").replace("保留", "発注済");
                            let src = [head, rule, row.clone(), other.clone()].join(eol);
                            let at = width - 1;
                            let (direct, _) = write_cell_at(&src, 0, 1, at, "15").unwrap();
                            assert_eq!(direct, src.replacen("10", "15", 1));
                            let styled = write_cells(&src, 0, &[((1, at), "**10**".into()), ((2, at), "**20**".into())]).unwrap();
                            assert_eq!(styled, src.replace("10", "**10**").replace("20", "**20**"));
                            for extra in 1..=2 {
                                let grid = vec![vec!["M".to_string(); extra + 1]];
                                let (new, _) = fill(&src, 0, 1, at, &grid).unwrap();
                                let rows = cell_texts(&new);
                                assert_eq!(rows[1][at..], grid[0], "{src:?}");
                                assert!(rows[2][width..].iter().all(String::is_empty), "{new:?}");
                                let lines: Vec<_> = new.split(eol).collect();
                                assert!(lines[2].ends_with(&tail), "{new:?}");
                                assert!(lines[3].ends_with(&tail.replace("保留", "発注済")), "{new:?}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn review5_clip_covers_parser_rows() {
        for eol in ["\n", "\r\n"] {
            for (head, cont) in [("", ""), ("> ", "> "), ("- ", "  "), ("> - ", ">   ")] {
                for width in 2..=4 {
                    let header = vec!["h"; width].join("|");
                    let sep = vec!["---"; width].join("|");
                    for space in ["　", "\u{a0}", " \u{2003}", "　\t", " ", "\t", ""] {
                        for slashes in 0..=3 {
                            let tail = format!("{}|{}保留", vec!["値"; width].join("|"), "\\".repeat(slashes));
                            let raw = [&header[..], &sep, "a|b", space, &tail];
                            let text = format!("{head}{}", raw.join(&format!("{eol}{cont}")));
                            let doc = super::super::parse(&text);
                            let t = find_table(&doc.blocks, head.len()).unwrap_or_else(|| panic!("{text:?}"));
                            let BlockKind::Table { cells, .. } = &t.kind else { unreachable!() };
                            let clip = range_clip(&text, head.len(), (0, cells.len()-1), (0, width-1)).unwrap();
                            let md = clip.markdown("", eol);
                            assert_eq!(md, raw[..cells.len()+1].join(eol), "{text:?}");
                            assert!(TableClip::from_markdown(&md).unwrap().same_table(&clip), "{text:?}");
                            if !space.trim_matches([' ', '\t']).is_empty() {
                                assert!(md.ends_with(&tail) && clip.needs_source(), "{text:?}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn review4_whole_clip_preserves_source() {
        for end in ["", " |", " \t"] {
            for tail in ["|保留", "|a\\|b||確認", "|　", ""] {
                let src = format!("名前 | 数量\n---|---\nA | 10{tail}{end}\nB | 20 | 発注済{end}");
                let clip = range_clip(&src, 0, (0, 2), (0, 1)).unwrap();
                let md = clip.markdown("", "\r\n");
                assert_eq!(md, src.replace('\n', "\r\n"));
                let back = TableClip::from_markdown(&md).unwrap();
                assert_eq!(back.markdown("", "\n"), src);
                assert!(!range_clip(&src, 0, (1, 2), (0, 1)).unwrap().markdown("", "\n").contains("発注済"));
            }
        }
    }

    #[test]
    fn review4_replace_whole_preserves_both_sources() {
        let md = "h|h\n---|---\nx|y|保留 \t";
        let clip = TableClip::from_markdown(md).unwrap();
        let dst = "a|b\n---|---\n1|2";
        assert_eq!(replace_whole(dst, 0, &clip).unwrap(), md);
        assert!(replace_whole(&format!("{dst}|既存"), 0, &clip).is_none());
        assert!(replace_whole(&format!("{dst} \t"), 0, &clip).is_none());
        let (new, _) = fill(&format!("{dst}|既存 \t"), 0, 0, 0, &parse_tsv("h\th\nx\ty")).unwrap();
        assert!(new.ends_with("x|y|既存 \t"));
    }

    #[test]
    fn review4_clear_final_spaced_cells() {
        for ws in [" ", "  ", "\t", " \t "] {
            let src = format!("名前 | 数量\n--- | ---\nA |{ws}10\nB |{ws}20");
            let (new, _) = write_cell_at(&src, 0, 1, 1, "").unwrap();
            assert_eq!(new, src.replace("10", ""));
            assert_eq!(clear_cells(&src, 0, (1, 2), (1, 1)).unwrap(), new.replace("20", ""));
        }
    }

    #[test]
    fn review4_delete_short_columns() {
        for width in 2..=4 {
            for written in 1..width {
                for outer in ["|", ""] {
                    for ws in ["", " ", "\t"] {
                        let sep = format!("{ws}|{ws}");
                        let line = |n| format!("{outer}{}{outer}", (0..n).map(|i| format!("値{i}")).collect::<Vec<_>>().join(&sep));
                        let src = format!("{}\n{outer}{}{outer}\n{}\n{}|保留", line(width), vec!["---"; width].join(&sep.replace('\t', " ")), line(written), line(width));
                        let cells = cell_texts(&src);
                        for start in 0..width {
                            for end in start..width {
                                if end - start + 1 == width { continue; }
                                let (new, _) = apply_range(&src, 0, (0, 1), (start, end), TableCmd::DelCol)
                                    .unwrap_or_else(|| panic!("{src:?} {start}..={end}"));
                                let mut expected = cells.clone();
                                for row in &mut expected { row.drain(start..=end); }
                                assert_eq!(cell_texts(&new), expected, "{src:?} => {new:?}");
                                assert!(new.ends_with("保留"));
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn fill_grows_the_table() {
        let t = "前\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n後\n";
        let start = table(t).src.start;
        let g = parse_tsv("x\ty\tz\np\tq\tr");
        let (n, at) = fill(t, start, 1, 1, &g).unwrap();
        assert_eq!(at, (1, 1));
        assert_eq!(cell_texts(&n), vec![vec!["a", "b", "", ""], vec!["1", "x", "y", "z"], vec!["", "p", "q", "r"]]);
        assert!(n.starts_with("前\n\n") && n.ends_with("\n\n後\n"));
        // 行の短い表も埋める
        let s = "| a | b |\n|---|---|\n| 1 |\n";
        let (n, _) = fill(s, 0, 1, 1, &parse_tsv("v")).unwrap();
        assert_eq!(cell_texts(&n), vec![vec!["a", "b"], vec!["1", "v"]]);
    }
}
