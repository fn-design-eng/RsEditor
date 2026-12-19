//! ソースとプレビューで共有する貼り付け規則。形式を読むのは classify、貼り方を選ぶのは decide だけ。
use super::parse::html_space;
use super::tableops::{self, TableClip};

type Grid = Vec<Vec<String>>;

#[derive(Default)]
pub(crate) struct Formats {
    pub table: Option<TableClip>,
    pub document: Option<String>,
    pub sheet: bool,
    pub html: Option<String>,
    pub text: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) enum Content {
    Native(Native),
    Sheet(Grid, String),
    Html(Grid),
    Text { value: String, plain: bool },
}

#[derive(Debug, Clone)]
pub(crate) enum Native {
    Table(TableClip, String),
    Document(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Destination {
    Code,
    Cell,
    Whole,
    Insert,
}

#[derive(Debug, PartialEq)]
pub(crate) enum Action {
    Text(String),
    Document(String),
    Fill(TableClip),
    Clear,
    Replace(TableClip),
    Insert(TableClip),
}

pub(crate) fn classify(f: Formats) -> Content {
    if let Some(table) = f.table {
        let raw = f.text.unwrap_or_else(|| tsv(&table.cells));
        return Content::Native(Native::Table(table, raw));
    }
    if let Some(md) = f.document {
        return Content::Native(Native::Document(md));
    }
    if f.sheet {
        let raw = f.text.unwrap_or_default();
        return Content::Sheet(tableops::parse_tsv(&raw), raw);
    }
    if let Some(html) = f.html {
        let (grid, fallback) = read_html(&html);
        return match grid {
            Some(rows) => Content::Html(rows),
            None => Content::Text {
                value: f.text.unwrap_or(fallback),
                plain: false,
            },
        };
    }
    Content::Text {
        value: f.text.unwrap_or_default(),
        plain: true,
    }
}

pub(crate) fn tsv(grid: &Grid) -> String {
    grid.iter()
        .map(|row| row.iter().map(|s| tableops::tsv_quote(s)).collect::<Vec<_>>().join("\t"))
        .collect::<Vec<_>>()
        .join("\n")
}

// 書式なしの文字は区切りだけを見る。引用符は値の一部。
fn rectangular(text: &str) -> Option<Grid> {
    let rows: Grid = text.lines().map(|line| line.split('\t').map(str::to_owned).collect()).collect();
    let n = rows.first()?.len();
    (n >= 2 && rows.iter().all(|r| r.len() == n && !r[0].trim().is_empty())).then_some(rows)
}

fn cell_text(value: &str) -> String {
    tableops::escape_pipes(&value.replace("\r\n", "\n").replace('\n', "<br>"))
}

pub(crate) fn decide(content: &Content, dest: Destination) -> Action {
    use Destination::*;
    let table = match content {
        Content::Text { value, plain } => {
            if dest == Cell && *plain {
                if let Some(rows) = rectangular(value) {
                    return Action::Fill(TableClip::from_tsv(&rows));
                }
            }
            return Action::Text(value.clone());
        }
        Content::Native(Native::Document(md)) => {
            return match dest {
                Code | Cell => Action::Text(md.clone()),
                Whole | Insert => Action::Document(md.clone()),
            }
        }
        Content::Native(Native::Table(_, raw)) | Content::Sheet(_, raw) if dest == Code => return Action::Text(raw.clone()),
        Content::Native(Native::Table(table, _)) => table.clone(),
        Content::Html(grid) if dest == Code => return Action::Text(tsv(grid)),
        Content::Sheet(grid, _) => TableClip::from_tsv(grid),
        Content::Html(grid) => TableClip {
            cells: grid.iter().map(|row| row.iter().map(|s| cell_text(s)).collect()).collect(),
            ..Default::default()
        },
    };
    match dest {
        Code => unreachable!(),
        Cell if table.cells.len() == 1 && table.cells[0].len() == 1 && table.cells[0][0].is_empty() && !table.needs_source() => {
            Action::Clear
        }
        Cell => Action::Fill(table),
        Whole => Action::Replace(table),
        Insert => Action::Insert(table),
    }
}

/// CF_HTML のバイト位置があれば選択された断片だけを読む。位置が壊れていたら表にしない。
fn clipboard_fragment(html: &str) -> Option<&str> {
    let header = html.split_once('<')?.0;
    let offset = |key: &str| header.lines().find_map(|l| l.strip_prefix(key));
    for (from, to) in [("StartSelection:", "EndSelection:"), ("StartFragment:", "EndFragment:")] {
        match (offset(from), offset(to)) {
            (Some(start), Some(end)) => {
                return html.get(start.trim_matches(html_space).parse().ok()?..end.trim_matches(html_space).parse().ok()?)
            }
            (None, None) => {}
            _ => return None,
        }
    }
    if let Some((_, rest)) = html.split_once("<!--StartFragment-->") {
        return Some(rest.split_once("<!--EndFragment-->")?.0);
    }
    Some(if header.starts_with("Version:") {
        html.split_once('\n')?.1
    } else {
        html
    })
}

fn decode_html_cell(value: &str) -> String {
    // 文字参照だけを解く。セル本文に含まれる Markdown はそのまま保つ。
    let mut decoded = String::new();
    let mut rest = value;
    while let Some((before, after)) = rest.split_once('&') {
        decoded.push_str(before);
        let len = after
            .bytes()
            .take(32)
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'#')
            .count();
        if len > 0 && after.as_bytes().get(len) == Some(&b';') {
            let entity = format!("&{};", &after[..len]);
            for event in pulldown_cmark::Parser::new(&entity) {
                if let pulldown_cmark::Event::Text(t) = event {
                    decoded.push_str(&t);
                }
            }
            rest = &after[len + 1..];
        } else {
            decoded.push('&');
            rest = after;
        }
    }
    decoded.push_str(rest);
    decoded
}

/// 属性値の中の空白や「colspan=」は属性名として拾わない。
fn spans(mut attrs: &str) -> (usize, usize) {
    let (mut width, mut height) = (1, 1);
    while !attrs.trim_start_matches(html_space).is_empty() {
        attrs = attrs.trim_start_matches(html_space);
        let n = attrs.find(|c: char| html_space(c) || c == '=').unwrap_or(attrs.len());
        let key = &attrs[..n];
        attrs = attrs[n..].trim_start_matches(html_space);
        let Some(rest) = attrs.strip_prefix('=') else { continue };
        let rest = rest.trim_start_matches(html_space);
        let value;
        if let Some(q @ ('\'' | '"')) = rest.chars().next() {
            let Some((v, tail)) = rest[1..].split_once(q) else { break };
            value = v;
            attrs = tail;
        } else {
            (value, attrs) = rest.split_at(rest.find(|c: char| html_space(c)).unwrap_or(rest.len()));
        }
        if let Ok(n) = value.trim_matches(html_space).parse::<usize>() {
            if key.eq_ignore_ascii_case("colspan") {
                width = n.max(1);
            }
            if key.eq_ignore_ascii_case("rowspan") {
                height = n;
            }
        }
    }
    (width, height)
}

/// 前の行から続く結合の終了行を列ごとに記録する。重なる結合や過大な展開は文字に戻す。
fn expand_spans(rows: Grid, spans: &std::collections::BTreeMap<(usize, usize), (usize, usize)>) -> Option<Grid> {
    if spans.is_empty() {
        return Some(rows);
    }
    let height = rows.len();
    let mut until = Vec::new();
    let mut out = Grid::new();
    let mut budget = 1_000_000usize;
    for (r, row) in rows.into_iter().enumerate() {
        let mut line = Vec::new();
        for (c, value) in row.into_iter().enumerate() {
            while until.get(line.len()).is_some_and(|&end| end > r) {
                line.push(String::new());
            }
            let (w, h) = spans.get(&(r, c)).copied().unwrap_or((1, 1));
            let end = line.len().checked_add(w)?;
            if end > budget || w > 1000 {
                return None;
            }
            until.resize(until.len().max(end), 0);
            for slot in &mut until[line.len()..end] {
                if *slot > r {
                    return None;
                }
                *slot = if h == 0 { height } else { r.saturating_add(h).min(height) };
            }
            line.push(value);
            line.resize(end, String::new());
        }
        while until.last().is_some_and(|&end| end <= r) {
            until.pop();
        }
        line.resize(until.len(), String::new());
        budget = budget.checked_sub(line.len())?;
        out.push(line);
    }
    Some(out)
}

#[derive(Default)]
struct HtmlText {
    boundary: bool,
    space: bool,
    paragraph: bool,
    explicit_break: bool,
    start: bool,
}

/// セルの中の段落・改行・文字の空白規則。区切りは次の本文が来るまで保留し、
/// 入れ子の境界や空の段落では重ねない。段落のないセルの値は表計算の原文を保つ。
fn html_text(state: &mut HtmlText, out: &mut String, tag: &str, value: &str) {
    match tag.trim_start_matches('/') {
        "p" | "div" | "li" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "ul" | "ol" | "section" | "blockquote" | "tr" => {
            if !state.paragraph && !state.explicit_break && out.trim_matches(html_space).is_empty() {
                out.clear();
            }
            state.paragraph = true;
            state.boundary = !out.is_empty() && !out.ends_with('\n');
            state.start = !tag.starts_with('/');
            state.space = false;
        }
        "br" => {
            state.explicit_break = true;
            if state.start && state.boundary {
                out.push('\n');
            }
            out.push('\n');
            state.space = false;
            state.boundary = false;
            state.start = false;
        }
        "" if !state.paragraph => out.push_str(value),
        "" => {
            for c in value.chars() {
                if html_space(c) {
                    state.space = true;
                    continue;
                }
                if state.boundary {
                    out.push('\n');
                } else if state.space && !out.is_empty() && !out.ends_with('\n') {
                    out.push(' ');
                }
                out.push(c);
                state.space = false;
                state.boundary = false;
                state.start = false;
            }
        }
        _ => {}
    }
}

/// 断片を一度走査して表と書式なし文字を作る。表の外に本文があれば文字だけを採用する。
fn read_html(html: &str) -> (Option<Grid>, String) {
    let fragment = clipboard_fragment(html);
    let mut rest = fragment.unwrap_or(html);
    let mut rows = Grid::new();
    let mut merges = std::collections::BTreeMap::<(usize, usize), (usize, usize)>::new();
    let mut group_start = 0;
    let mut flow = HtmlText::default();
    let mut plain = String::new();
    // 段落と行の区切りは次の本文の直前に補い、明示された <br> は末尾も残す。
    let mut separator = false;
    let mut valid = fragment.is_some();
    let (mut table, mut row, mut cell) = (false, false, false);
    let mut implicit = 0;
    let mut skip = None;
    while !rest.is_empty() {
        let (body, tag) = rest.split_once('<').unwrap_or((rest, ""));
        let value = if skip.is_none() { decode_html_cell(body) } else { String::new() };
        if cell || !value.trim_matches(html_space).is_empty() {
            if separator && !plain.is_empty() && !plain.ends_with('\n') {
                plain.push('\n');
            }
            separator = false;
            if cell {
                html_text(&mut flow, rows.last_mut().unwrap().last_mut().unwrap(), "", &value);
            } else {
                plain.push_str(&value);
                valid = false;
            }
        }
        if tag.is_empty() {
            break;
        }
        if let Some(comment) = tag.strip_prefix("!--") {
            let Some((_, tail)) = comment.split_once("-->") else {
                return (None, plain);
            };
            rest = tail;
            continue;
        }
        let mut quote = None;
        let Some(end) = tag.find(|ch| {
            match quote {
                Some(q) if q == ch => quote = None,
                None if matches!(ch, '"' | '\'') => quote = Some(ch),
                None if ch == '>' => return true,
                _ => {}
            }
            false
        }) else {
            return (None, plain);
        };
        rest = &tag[end + 1..];
        let tag = tag[..end].trim_matches(html_space).trim_end_matches('/');
        let name = tag
            .split(html_space)
            .filter(|s| !s.is_empty())
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        let name = name.as_str();
        if let Some(hidden) = skip {
            if name.strip_prefix('/') == Some(hidden) {
                skip = None;
            }
            continue;
        }
        if matches!(name, "script" | "style" | "head") {
            skip = Some(match name {
                "script" => "script",
                "style" => "style",
                _ => "head",
            });
            continue;
        }
        if !table && rows.is_empty() {
            match name {
                "tr" | "thead" | "tbody" | "tfoot" => {
                    implicit = 1;
                    table = true;
                }
                "th" | "td" => {
                    implicit = 2;
                    table = true;
                    row = true;
                    rows.push(Vec::new());
                }
                _ => {}
            }
        }
        match name {
            "table" if !table && rows.is_empty() => table = true,
            "thead" | "tbody" | "tfoot" | "/thead" | "/tbody" | "/tfoot" if table && !row => {
                // rowspan=0 は行グループの最後まで。正の値も次のグループに持ち越さない。
                for (&(r, _), (_, h)) in merges.range_mut((group_start, 0)..) {
                    let rest = rows.len() - r;
                    if *h == 0 || *h > rest {
                        *h = rest;
                    }
                }
                group_start = rows.len();
            }
            "/table" if table && !row => table = false,
            "tr" if table && !row => {
                rows.push(Vec::new());
                row = true;
            }
            "/tr" if row && !cell => {
                row = false;
                separator = true;
            }
            "td" | "th" if row && !cell => {
                let size = spans(&tag[name.len()..]);
                if size != (1, 1) {
                    merges.insert((rows.len() - 1, rows.last().unwrap().len()), size);
                }
                flow = HtmlText::default();
                let r = rows.last_mut().unwrap();
                if !r.is_empty() {
                    plain.push('\t');
                }
                r.push(String::new());
                cell = true;
            }
            "/td" | "/th" if cell => {
                plain.push_str(rows.last().unwrap().last().unwrap());
                cell = false;
            }
            "table" | "/table" | "tr" | "/tr" | "td" | "th" | "/td" | "/th" => valid = false,
            "img" | "object" | "iframe" => valid = false,
            _ if cell => html_text(&mut flow, rows.last_mut().unwrap().last_mut().unwrap(), name, ""),
            "br" => plain.push('\n'),
            "/p" | "/div" | "/li" if !cell => separator = true,
            _ => {}
        }
    }
    valid &= !cell && table == (implicit > 0) && row == (implicit == 2) && !rows.is_empty();
    let grid = valid
        .then_some(rows)
        .and_then(|rows| expand_spans(rows, &merges))
        .filter(|grid| grid.iter().all(|r| !r.is_empty()));
    (grid, plain)
}

use super::{blockops as ops, Block, BlockKind, Inline};
use std::ops::Range;

/// 解析器の通常のブロックに加えて、表示されない原文にも位置を持たせる。
#[derive(Clone, Copy)]
enum ContentAt<'a> {
    Block(&'a Block, &'a Block),
    Definition,
    EmptyItem,
    FootnoteLabel,
}

struct Part<'a> {
    content: ContentAt<'a>,
    parents: Vec<usize>,
    start: usize,
    end: usize,
}

impl Part<'_> {
    fn kind(&self) -> Option<&BlockKind> {
        match self.content {
            ContentAt::Block(b, _) => Some(&b.kind),
            _ => None,
        }
    }

    fn same_kind(&self, other: &Self) -> bool {
        std::mem::discriminant(&self.content) == std::mem::discriminant(&other.content)
            && self.kind().map(std::mem::discriminant) == other.kind().map(std::mem::discriminant)
    }
}

struct Projection<'a> {
    text: &'a str,
    definitions: std::collections::BTreeMap<usize, usize>,
    path: Vec<usize>,
    out: Vec<Part<'a>>,
}

impl<'a> Projection<'a> {
    fn push(&mut self, content: ContentAt<'a>, start: usize, end: usize) {
        self.out.push(Part {
            content,
            start,
            end,
            parents: self.path.clone(),
        });
    }

    /// 通常の子ブロックのない区間だけを調べる。コードや HTML の中の定義風の文字は対象外。
    fn gap(&mut self, mut at: usize, end: usize) {
        while at < end {
            let remaining = &self.text[at..end];
            let Some(offset) = remaining.find('[') else { break };
            at += offset;
            if let Some(&to) = self.definitions.get(&at).filter(|&&to| to <= end) {
                self.push(ContentAt::Definition, at, to);
                at = to;
            } else {
                // 同名の2個目以降は定義一覧にない。解析器が本文にしなかった行も数える。
                let mut e = ops::line_end(self.text, at).min(end);
                // 後続の定義や親の印だけの行に達するまで、複数行のラベル・URL・題も含める。
                while e < end {
                    let next = ops::line_end(self.text, e + 1).min(end);
                    let line = self.text[e + 1..next].trim_matches([' ', '\t', '\r', '>']);
                    if line.is_empty() || line.starts_with('[') {
                        break;
                    }
                    e = next;
                }
                let raw = self.text[at..e].trim_end_matches('\r');
                if raw.contains("]:") {
                    self.push(ContentAt::Definition, at, at + raw.len());
                }
                at = e;
            }
        }
    }

    fn children(&mut self, blocks: &'a [Block], root: Option<&'a Block>, mut pos: usize, end: usize) {
        for b in blocks {
            self.gap(pos, b.src.start);
            let top = root.unwrap_or(b);
            match &b.kind {
                BlockKind::Quote { blocks } if !blocks.is_empty() || self.text[b.src.clone()].contains("]:") => {
                    self.path.push(b.src.start);
                    self.children(blocks, Some(top), b.src.start, b.src.end);
                    self.path.pop();
                }
                BlockKind::Footnote { blocks, .. } => {
                    let label_end = self.text[b.src.clone()].find("]:").map_or(b.src.start, |i| b.src.start + i + 2);
                    self.push(ContentAt::FootnoteLabel, b.src.start, label_end);
                    self.path.push(b.src.start);
                    self.children(blocks, Some(top), label_end, b.src.end);
                    self.path.pop();
                }
                BlockKind::List { items, .. } => {
                    for item in items {
                        let marker = item.src.start
                            + self.text[item.src.clone()]
                                .bytes()
                                .take_while(|b| matches!(b, b' ' | b'\t'))
                                .count();
                        let from = ops::parse_marker(self.text, marker).map_or(marker, |m| marker + m.text_at);
                        let before = self.out.len();
                        self.path.push(marker);
                        self.children(&item.blocks, Some(top), from, item.src.end);
                        self.path.pop();
                        if self.out.len() == before {
                            let end = ops::line_end(self.text, marker).min(item.src.end);
                            let end = self.text[..end].trim_end_matches('\r').len();
                            self.push(ContentAt::EmptyItem, marker, end);
                        }
                    }
                }
                _ => self.push(
                    ContentAt::Block(b, top),
                    b.src.start,
                    b.src.start + self.text[b.src.clone()].trim_end_matches([' ', '\t', '\r', '\n']).len(),
                ),
            }
            pos = b.src.end;
        }
        self.gap(pos, end);
    }
}

fn parts<'a>(text: &'a str, blocks: &'a [Block]) -> Vec<Part<'a>> {
    let mut p = Projection {
        text,
        definitions: super::parse::definition_spans(text),
        path: Vec::new(),
        out: Vec::new(),
    };
    p.children(blocks, None, 0, text.len());
    p.out
}

struct Placement {
    body: Range<usize>,
    selected: Range<usize>,
    parents: Vec<usize>,
    /// 表の前に書く項目の印 (中身の無い項目だけを選んだとき)
    lead: String,
    /// 項目を印ごと置き換える (残りの項目は別のリストになる)
    items: bool,
}

/// 表の 2 行目以降の接頭辞。脚注の本文は、ラベルの長さによらず 4 桁の字下げで続く。
fn continuation(text: &str, start: usize, parents: &[usize]) -> String {
    let line = ops::line_start(text, start);
    let blank = |s: &str| s.chars().map(|c| if c == '>' || c.is_whitespace() { c } else { ' ' }).collect::<String>();
    // チェック欄は項目の本文の一部。続きの行の字下げは、チェック欄の位置まで。
    let at = task_box(text, start, parents).unwrap_or(start);
    let footnote = parents
        .iter()
        .rev()
        .copied()
        .find(|&p| line <= p && p < start && text[p..].starts_with("[^"))
        .and_then(|p| Some((p, p + text[p..start].find("]:")? + 2)))
        .filter(|&(_, label_end)| label_end <= at);
    match footnote {
        Some((p, label_end)) => {
            let rest = text[label_end..at].trim_start_matches([' ', '\t']);
            format!("{}    {}", ops::prefix_for(text, p), blank(rest))
        }
        None => ops::prefix_for(text, at),
    }
}

/// `start` と同じ行の一番内側の項目にチェック欄があれば、その `[` の位置。
fn task_box(text: &str, start: usize, parents: &[usize]) -> Option<usize> {
    let line = ops::line_start(text, start);
    let p = parents.iter().rev().copied().find(|&p| line <= p && p < start)?;
    Some(p + ops::parse_marker(text, p)?.box_at?).filter(|&c| c < start)
}

/// 選択にかかる最初と最後のブロックが両方とも丸ごと入る場合だけ C。
/// 間のブロックはすべて選択内にあり、両端の祖先の共通部分が置換先になる。
fn placement(text: &str, span: Range<usize>, all: &[Part]) -> Option<Placement> {
    let (a, b) = (span.start, span.end);
    let lo = all.partition_point(|p| p.end <= a);
    let hi = all.partition_point(|p| p.start < b);
    if a == b || lo >= hi {
        return (a == 0 && b == text.len() && all.is_empty()).then_some(Placement {
            body: span,
            selected: 0..0,
            parents: vec![],
            lead: String::new(),
            items: false,
        });
    }
    let (first, last) = (&all[lo], &all[hi - 1]);
    // 中身の無い項目だけを選んだときは、項目の印 (チェック欄は除く) を残し、その項目の中に表を作る。
    if hi == lo + 1 && matches!(first.content, ContentAt::EmptyItem) {
        let m = ops::parse_marker(text, first.start)?;
        // 印 (とチェック欄) まで選んでいれば足りる。後ろの空白は選ばなくてもよく、選ばなかった空白は残す。
        let core = first.start + text[first.start..first.end].trim_end_matches([' ', '\t']).len();
        if a > first.start || b < core {
            return None;
        }
        let mut parents = first.parents.clone();
        parents.push(first.start);
        return Some(Placement {
            body: first.start..first.end.min(b),
            selected: lo..hi,
            parents,
            lead: format!("{} ", &text[first.start..first.start + m.marker_len]),
            items: false,
        });
    }
    let count = first.parents.iter().zip(&last.parents).take_while(|(l, r)| l == r).count();
    let parents = first.parents[..count].to_vec();
    // 複数の項目をまたぐ場合は最初の項目の印も本文。単一項目なら印の後から。
    let marker = first.parents.get(count).copied();
    let mut start = marker.unwrap_or(first.start);
    // 先頭のブロックが親の途中から始まり、選択が親の外まで続く場合は、
    // その行にある継続用の字下げ・引用記号も置き換える。
    if start < a {
        let line = ops::line_start(text, first.start);
        let outer = ops::prefix_for(text, start);
        if marker.is_none() || start >= line || !text[line..first.start].starts_with(&outer) {
            return None;
        }
        start = line + outer.len();
    }
    if start == first.start && matches!(first.kind(), Some(BlockKind::Code { .. })) {
        start = super::parse::code_prefix_end(text, start);
    }
    let line = ops::line_start(text, start);
    if let Some(&pos) = parents.last().filter(|&&p| p >= line) {
        if let Some(mark) = ops::parse_marker(text, pos) {
            if let Some(check) = mark.box_at {
                if a <= pos + check {
                    start = pos + check;
                }
            }
        }
    }
    // 最後が中身の無い項目なら、印 (とチェック欄) まで選べば足りる。選ばなかった後ろの空白は残す。
    let last_core = match last.content {
        ContentAt::EmptyItem => last.start + text[last.start..last.end].trim_end_matches([' ', '\t']).len(),
        _ => last.end,
    };
    if a > start || b < last_core {
        return None;
    }
    // チェック欄を残して項目の本文だけを表に置き換えると、チェック欄と表の見出しが同じ行になり、
    // チェック欄として読まれなくなるので、ブロックの置き換えにしない。
    if task_box(text, start, &parents).is_some() {
        return None;
    }
    // 文末の改行ひとつは、従来どおり親のない本文の終端として扱う。
    let mut end = last.end.min(b);
    if b == text.len()
        && a == 0
        && parents.is_empty()
        && !(hi == lo + 1 && matches!(first.kind(), Some(BlockKind::Table { .. })))
        && matches!(&text[end..b], "\n" | "\r\n")
    {
        end = b;
    }
    Some(Placement {
        body: start..end,
        selected: lo..hi,
        parents,
        lead: String::new(),
        items: marker.is_some(),
    })
}

impl Placement {
    fn render(&self, text: &str, span: Range<usize>, all: &[Part], clip: &TableClip, keep: &[Range<usize>]) -> Option<String> {
        let (a, b) = (span.start, span.end);
        let (start, end) = (self.body.start, self.body.end);
        let prefix = continuation(text, start, &self.parents) + &" ".repeat(self.lead.len());
        let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let md = clip.markdown(&prefix, nl);
        let gap = format!("{nl}{}", prefix.trim_end());
        let lo = self.selected.start;
        let hi = self.selected.end;
        let retained: Vec<_> = all[lo..hi]
            .iter()
            .filter(|p| {
                keep.get(keep.partition_point(|r| r.end <= p.start))
                    .is_some_and(|r| r.contains(&p.start))
            })
            .collect();
        // 後続の本文が表に取り込まれる場合などは、親の内側で空行を補って再確認する。
        // 項目を印ごと置き換えて、表のすぐ次の行に残りの項目が続くときは、空行を挟む形を先に試す。
        // 項目の中に表を作るときは挟まない (リストの項目の間が空くと、リストの読み方が変わる)。
        // 次の行は、表の後ろに残る原文の最初の行 (選択が改行まで含むなら、選択の終わりの行)。
        // 選択に元からある空行が含まれていれば (表の終わりの行と次の行の間に行がある)、空行は足りている。
        let next = if b > end && text[..b].ends_with('\n') { b } else { ops::line_end(text, end) + 1 };
        let busy = self.items
            && next == ops::line_end(text, end) + 1
            && next < text.len()
            && !text[next..ops::line_end(text, next)].trim_matches(|c: char| c == '>' || c.is_whitespace()).is_empty();
        let order = if busy {
            [(false, true), (true, true), (false, false), (true, false)]
        } else {
            [(false, false), (false, true), (true, false), (true, true)]
        };
        for (left, right) in order {
            // 項目の印の後ろに書く表は、印と同じ行から始める。
            if left && !self.lead.is_empty() {
                continue;
            }
            let mut out = text[a..start].to_owned();
            if left {
                out.push_str(nl);
                out.push_str(&prefix);
            }
            out.push_str(&self.lead);
            let at = a + out.len();
            out.push_str(md.strip_prefix(&prefix)?);
            let table_end = a + out.len();
            for r in keep {
                out.push_str(&gap);
                out.push_str(nl);
                out.push_str(&text[r.clone()]);
            }
            if right {
                out.push_str(&gap);
            }
            out.push_str(&text[end..b]);
            let candidate = format!("{}{out}{}", &text[..a], &text[b..]);
            let doc = super::parse(&candidate);
            let after = parts(&candidate, &doc.blocks);
            if after.len() != all.len() - (hi - lo) + 1 + retained.len()
                || !retained.iter().zip(&after[lo + 1..]).all(|(old, new)| {
                    old.same_kind(new)
                        && old.parents.len() == new.parents.len()
                        && text[old.start..old.end] == candidate[new.start..new.end]
                })
            {
                continue;
            }
            let table = &after[lo];
            if !matches!(table.kind(), Some(BlockKind::Table { aligns, cells, .. })
                if aligns.len() == clip.ncol() && cells.len() == clip.cells.len()
                    && (clip.aligns.is_empty() || *aligns == clip.aligns))
                || table.parents != self.parents
                || table.start != at
                || table.end != candidate[..table_end].trim_end_matches([' ', '\t', '\r', '\n']).len()
            {
                continue;
            }
            let suffix = candidate.len() - (text.len() - end);
            let shift = |p: usize| if p >= end { p - end + suffix } else { p };
            let outside = all[..lo]
                .iter()
                .chain(&all[hi..])
                .zip(after[..lo].iter().chain(&after[lo + 1 + retained.len()..]));
            if outside.into_iter().all(|(old, new)| {
                old.same_kind(new)
                    && shift(old.start) == new.start
                    && old.parents.len() == new.parents.len()
                    && old.parents.iter().zip(&new.parents).all(|(&p, &q)| {
                        // 引用の先頭を削っても、残る行の引用記号で同じ深さを保てる。
                        shift(p) == q || ((start..end).contains(&p) && text.as_bytes()[p] == b'>' && candidate.as_bytes()[q] == b'>')
                    })
            }) {
                return Some(out);
            }
        }
        None
    }
}

/// プレビューの選択位置も原文に直してソースと同じ判定を使う。
pub(crate) fn replace_selection(text: &str, span: Range<usize>, clip: &TableClip, whole_document: bool) -> Option<String> {
    let doc = super::parse(text);
    let all = parts(text, &doc.blocks);
    let place = placement(text, span.clone(), &all)?;
    // 末尾に別掲する脚注と非表示の参照定義は、画面上の段落をまたぐ選択には含まれない。
    let mut keep = Vec::new();
    if !whole_document {
        for part in &all[place.selected.clone()] {
            let end = match part.content {
                ContentAt::FootnoteLabel if part.parents.is_empty() => {
                    let i = doc.blocks.partition_point(|b| b.src.start < part.start);
                    text[..doc.blocks.get(i)?.src.end].trim_end_matches(['\r', '\n']).len()
                }
                ContentAt::Definition => part.end,
                _ => continue,
            };
            if keep.last().is_some_and(|r: &Range<usize>| r.end > part.start) {
                continue;
            }
            let start = ops::line_start(text, part.start);
            let end = text[..ops::line_end(text, end)].trim_end_matches('\r').len();
            if start < place.body.start || end > place.body.end {
                return None;
            }
            if let Some(prev) = keep
                .last_mut()
                .filter(|r| text[r.end..start].bytes().all(|c| c.is_ascii_whitespace()))
            {
                prev.end = end;
            } else {
                keep.push(start..end);
            }
        }
    }
    place.render(text, span, &all, clip, &keep)
}

pub(crate) enum SourcePaste {
    Input(String),
    // 編集前の選択とは独立した、書き換えた全文と新しいバイト位置。
    Cells { new: String, caret: usize },
}

pub(crate) fn source(text: &str, a: usize, b: usize, content: &Content) -> Option<SourcePaste> {
    source_at(text, a, b, content, false)
}

/// `from_mark`: 引用の行の頭の印の中から、印の後ろへずらして呼んだとき。そのときは既にある表のセルへは貼らない
/// (利用者はセルの外にカーソルを置いている。外側の縦線の無い表では、印の後ろが最初のセルの中になる)。
fn source_at(text: &str, a: usize, b: usize, content: &Content, from_mark: bool) -> Option<SourcePaste> {
    let span = a..b;
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let doc = super::parse(text);
    // 表のデータを貼るとき、カーソルが引用の 2 行目以降の行の頭の印 (`>`・空白) の中にあれば、印の後ろに
    // あるのと同じにする (段落でない行 — 表の行や `>` だけの行 — でも同じ。1 行目の頭は引用の外)。
    // 文字や自前の段落は、元の位置にそのまま書く (写した `>` 付きの行を行の頭に入れられるように)。
    let table_data = matches!(content, Content::Native(Native::Table(..)) | Content::Sheet(..) | Content::Html(_));
    if a == b && table_data && !from_mark {
        let line = ops::line_start(text, a);
        let depth = quote_depth_at(text, &doc.blocks, line, 0);
        if depth > 0 {
            let row = text[line..ops::line_end(text, line)].trim_end_matches('\r').as_bytes();
            // `mark`: 最後の `>` の後ろ。その後ろの空白の中は、今までどおり (外側の縦線の無い表ではセルの余白)。
            let (mut i, mut left, mut mark) = (0, depth, 0);
            loop {
                while i < row.len() && (row[i] == b' ' || row[i] == b'\t') {
                    i += 1;
                }
                if left > 0 && i < row.len() && row[i] == b'>' {
                    i += 1;
                    left -= 1;
                    mark = i;
                } else {
                    break;
                }
            }
            if a < line + mark && left == 0 {
                // 書く位置をずらしたので、全文とカーソルで返す (呼び出し元は元の位置 a に書くため)
                let p = line + i;
                return match source_at(text, p, p, content, true)? {
                    SourcePaste::Input(v) => {
                        Some(SourcePaste::Cells { new: format!("{}{v}{}", &text[..p], &text[p..]), caret: p + v.len() })
                    }
                    cells => Some(cells),
                };
            }
        }
    }
    let all = parts(text, &doc.blocks);
    let block = placement(text, span.clone(), &all);
    let mut cell = None;
    let mut continuation = None;
    // 表を書く原文の範囲を、選択 a..b からずらしたとき
    let mut moved = None;
    let mut task_start = false;
    let mut dest = if block.is_some() { Destination::Whole } else { Destination::Insert };
    if block.is_none() {
        let line = ops::line_start(text, a);
        for part in &all {
            let ContentAt::Block(block, root) = part.content else { continue };
            let src = &block.src;
            // 本文の末尾の空白 (半角空白・タブ) の中や後ろも、その段落の中。
            // 空行の無いリストでは、段落の原文の範囲に末尾の空白が入らないことがある。
            let space = |c: u8| c == b' ' || c == b'\t';
            let tail = |p: usize| p <= part.end || text[part.end..p].bytes().all(space);
            if src.end < a && !tail(a) {
                continue;
            }
            // 選択の終わりは、段落の後ろの改行と、次の行の頭の印 (`>`・空白) の中まで。
            let tail_end = |p: usize| {
                tail(p)
                    || text[part.end..p].split_once('\n').is_some_and(|(rest, next)| {
                        rest.trim_end_matches('\r').bytes().all(space) && next.bytes().all(|c| c == b'>' || space(c))
                    })
            };
            if ops::line_start(text, src.start) > b {
                break;
            }
            match block.kind {
                BlockKind::Code { .. } if a < part.end && (a == b || b > ops::line_start(text, src.start)) => {
                    dest = Destination::Code;
                    break;
                }
                // 既にある表の 2 行目以降 (区切りの行・データの行) の頭の印の中から来たときは断る (仕様)。
                // 見出しの行の頭からは、セルではなく表の前への挿入として扱う。
                BlockKind::Table { .. } if from_mark => {
                    if ops::line_start(text, src.start) < line && line < src.end {
                        return None;
                    }
                }
                BlockKind::Table { .. } => {
                    if let Some((row, col, inner)) = tableops::paste_cell(text, block, root, &span) {
                        dest = Destination::Cell;
                        cell = Some((src.start, row, col, inner));
                        break;
                    }
                }
                // 貼る位置 (選択の始まり) は段落の行の中。選択の終わりだけ、次の行の頭の印の中まで。
                BlockKind::Paragraph { .. } | BlockKind::Heading { .. } if src.start <= a && tail(a) && tail_end(b) => {
                    // 行の頭の印の長さ (原文のバイト数) と、表の 2 行目以降に書く字下げは分けて渡す。
                    // 脚注のラベルの行では、字下げはラベルの長さによらず 4 桁。段落の 2 行目以降でも同じ字下げ。
                    // 2 行目以降の行の頭の印の長さ。`>` は段落を囲む引用の数まで (それより後ろの `>` は本文の文字)。
                    let quotes = part.parents.iter().filter(|&&p| text[p..].trim_start_matches([' ', '\t']).starts_with('>')).count();
                    let row_head = |l: usize| {
                        let row = text[l..ops::line_end(text, l)].trim_end_matches('\r').as_bytes();
                        let (mut i, mut left) = (0, quotes);
                        loop {
                            while i < row.len() && space(row[i]) {
                                i += 1;
                            }
                            if left > 0 && i < row.len() && row[i] == b'>' {
                                i += 1;
                                left -= 1;
                            } else {
                                break i;
                            }
                        }
                    };
                    let (mut ia, mut ib) = (a, b);
                    let head = if line <= src.start {
                        // チェック欄のある項目の本文の先頭には表を書けない (チェック欄と表の見出しが同じ行にあっても、
                        // チェック欄だけの行の後ろに表を書いても、チェック欄として読まれない) ので断る。
                        task_start = a == src.start && task_box(text, src.start, &part.parents).is_some();
                        src.start - line
                    } else {
                        let head = row_head(line);
                        // 2 行目以降の行の頭の印の中に入れるときは、印の後ろに入れたのと同じにする
                        // (その行の本文の前の印を二重にしない)。
                        // 選択の始まりが印の中なら、印は残して印の後ろから選んだのと同じにする。
                        if a < line + head {
                            ia = line + head;
                            ib = ib.max(ia);
                        }
                        head
                    };
                    // 選択の終わりが後ろの行の頭 (その行の印 `>`・空白の中) なら、その行には手を付けず、
                    // 前の行の終わりまで選んだのと同じにする (残りの行の印をそのまま残す。引用の外の行を
                    // 引用に入れたり、印を二重にしたりしない)。
                    let lb = ops::line_start(text, b);
                    if lb > line && text[lb..b].bytes().all(|c| c == b'>' || space(c)) {
                        ib = lb - if text[..lb].ends_with("\r\n") { 2 } else { 1 };
                    }
                    if (ia, ib) != (a, b) {
                        moved = Some((ia, ib));
                    }
                    continuation = Some((head, self::continuation(text, src.start, &part.parents)));
                    break;
                }
                _ => {}
            }
        }
        if dest == Destination::Insert && continuation.is_none() && super::parse::code_context(text, line).is_some() {
            dest = Destination::Code;
        }
    }
    let action = decide(content, dest);
    let value = match action {
        Action::Text(t) if dest == Destination::Cell && !t.is_empty() => {
            let (table, row, col, inner) = cell?;
            let left = &text[inner.start..a.clamp(inner.start, inner.end)];
            let right = &text[b.clamp(inner.start, inner.end)..inner.end];
            let value = cell_text(&t);
            let body = format!("{left}{value}{right}");
            let (new, written) = tableops::write_cell_at(text, table, row, col, &body)?;
            let caret = written.start + left.len() + value.len();
            return Some(SourcePaste::Cells { new, caret });
        }
        Action::Text(t) | Action::Document(t) => t,
        Action::Fill(_) | Action::Clear => {
            let (table, row, col, _) = cell?;
            let (new, written) = match action {
                Action::Fill(clip) if !clip.needs_source() => tableops::fill_cells(text, table, row, col, &clip.cells)?,
                Action::Clear => tableops::write_cell_at(text, table, row, col, "")?,
                _ => return None,
            };
            return Some(SourcePaste::Cells { new, caret: written.end });
        }
        // 表を書いたときは全文を書き換え、カーソルを表のすぐ後ろのブロックの本文の始まりに置く。
        Action::Replace(clip) => {
            let value = block?.render(text, span.clone(), &all, &clip, &[])?;
            let new = format!("{}{value}{}", &text[..a], &text[b..]);
            let caret = caret_after_table(text, b, b, &new, a, a + value.len());
            if caret == a + value.len() {
                value
            } else {
                return Some(SourcePaste::Cells { new, caret });
            }
        }
        Action::Insert(_) if task_start => return None,
        Action::Insert(clip) => {
            // 書く範囲は、行の頭の印の後ろへずらすことがある (`moved`)。
            let (ia, ib) = moved.unwrap_or((a, b));
            let value = crate::md_insert_table(text, ia, ib, &clip, continuation)?.replace('\n', eol);
            let new = format!("{}{value}{}", &text[..ia], &text[ib..]);
            // 書いた後に読み直し、表が 1 つ増えて、ほかが変わっていないことを確かめる。合わなければ貼らない。
            if !insert_kept(text, a, b, &new, &clip) {
                return None;
            }
            // 書いた文字の終わり以外にカーソルを置くとき・書く範囲をずらしたときだけ、全文とカーソルを返す。
            let caret = caret_after_table(text, b, ib, &new, ia, ia + value.len());
            if moved.is_none() && caret == a + value.len() {
                value
            } else {
                return Some(SourcePaste::Cells { new, caret });
            }
        }
    };
    Some(SourcePaste::Input(value))
}

/// 行の頭 `line` を、1 行目より後ろの行として含む引用の入れ子の数 (リスト・脚注の中の引用も数える)。
fn quote_depth_at(text: &str, blocks: &[Block], line: usize, nest: usize) -> usize {
    if nest > 64 {
        return 0;
    }
    for b in blocks {
        let inside = ops::line_start(text, b.src.start) < line && line < b.src.end;
        match &b.kind {
            BlockKind::Quote { blocks } if inside => return 1 + quote_depth_at(text, blocks, line, nest + 1),
            // 脚注そのものは数えず、中の引用だけを数える
            BlockKind::Footnote { blocks, .. } if inside => return quote_depth_at(text, blocks, line, nest + 1),
            BlockKind::List { items, .. } if inside => {
                for item in items {
                    let d = quote_depth_at(text, &item.blocks, line, nest + 1);
                    if d > 0 {
                        return d;
                    }
                }
                return 0;
            }
            _ => {}
        }
    }
    0
}

/// 表を書いた後のカーソルの位置。ふつうは `default` (書いた文字の終わり)。元の原文で選択の終わり `b` が、
/// `from` 以降の最初の表のすぐ後ろの段落・見出しの行の頭の印の中にあったときは、その本文の始まり
/// (見出しの `#`・脚注のラベル・引用の印・項目の印の後ろ)。`kept` は、書いた文字の後ろに残した原文の始まり。
fn caret_after_table(text: &str, b: usize, kept: usize, new: &str, from: usize, default: usize) -> usize {
    let doc = super::parse(new);
    let mut got = Vec::new();
    leaves(&doc.blocks, &mut Vec::new(), &mut got);
    let Some(k) = got.iter().position(|(_, b)| matches!(b.kind, BlockKind::Table { .. }) && b.src.start >= from) else {
        return default;
    };
    let Some((holder, next)) = got.get(k + 1) else { return default };
    let mut start = next.src.start;
    // 脚注の定義の本文なら、ラベル `[^…]:` の後ろ
    if matches!(holder.last(), Some(Holder::Footnote(_))) && new[start..].starts_with("[^") {
        if let Some(p) = new[start..ops::line_end(new, start)].find("]:") {
            start += p + 2;
        }
    }
    match next.kind {
        BlockKind::Paragraph { .. } => {}
        // `#` の見出し (1〜6 個の `#` の後ろが空白か行の終わり) の印だけ飛ばす。下線の見出しの本文の `#` は文字。
        BlockKind::Heading { .. }
            if {
                let rest = new[start..].trim_start_matches('#');
                let n = new.len() - start - rest.len();
                (1..=6).contains(&n) && (rest.is_empty() || rest.starts_with([' ', '\t', '\r', '\n']))
            } =>
        {
            start = new.len() - new[start..].trim_start_matches('#').len();
        }
        BlockKind::Heading { .. } => {}
        _ => return default,
    }
    start += new[start..].len() - new[start..].trim_start_matches([' ', '\t']).len();
    // 元の原文で、選択の終わり `b` がそのブロックの行の頭の印 (`>`・`#`・ラベルなど) の中にあったときだけ、
    // 印の後ろへ動かす (選択の終わりとブロックの間に改行や空行があったときは、書いた文字の終わりのまま)。
    // 書いた文字より後ろの原文は、元の原文の `kept` 以降をそのまま残したもの。
    // 選択の終わりが本文の中のとき (段落の途中の空白の前など) は動かさない。元の原文を読み、選択の終わりの行で
    // 始まるブロックがあって、選択の終わりがその原文の始まり (`#` の見出しでは印の中) より前にあるときだけ。
    let Some(orig) = start.checked_sub(default).map(|d| kept + d) else { return default };
    let before_block = || {
        let doc = super::parse(text);
        let mut v = Vec::new();
        leaves(&doc.blocks, &mut Vec::new(), &mut v);
        let line = ops::line_start(text, b);
        // 同じ段落の続きの行なら、行の頭の印の中 (空白と、その段落を囲む引用の数までの `>`。本文の `>` は数えない)
        let quotes = v
            .iter()
            .find(|(_, blk)| blk.src.start < line && line < blk.src.end)
            .map_or(0, |(h, _)| h.iter().filter(|h| matches!(h, Holder::Quote { .. })).count());
        let mut first = line;
        let mut left = quotes;
        for c in text[line..].bytes() {
            match c {
                b' ' | b'\t' => {}
                b'>' if left > 0 => left -= 1,
                _ => break,
            }
            first += 1;
        }
        b <= first || v.iter().any(|(_, blk)| {
            let s = blk.src.start;
            ops::line_start(text, s) == line
                && s < text.len()
                && (b <= s
                    || matches!(blk.kind, BlockKind::Heading { .. })
                        && text[s..b].bytes().all(|c| c == b'#' || c == b' ' || c == b'\t'))
        })
    };
    if start > default && b <= orig && !text[b..orig].contains('\n') && before_block() {
        start
    } else {
        default
    }
}

/// 読み直した文書の葉 (段落・見出し・コード・表など) の親。
/// 引用とリストは、同じ並びの中で前にいくつ同じ種類があるか (`nth`) で見分ける
/// (1 つの引用が 2 つに分かれたり、リストが分かれたりすると変わる)。
#[derive(Clone, Debug, PartialEq)]
enum Holder {
    Quote { nth: usize },
    Footnote(String),
    Item { nth: usize, ordered: bool, index: usize, task: Option<bool> },
}

fn leaves<'a>(blocks: &'a [Block], path: &mut Vec<Holder>, out: &mut Vec<(Vec<Holder>, &'a Block)>) {
    if path.len() > 64 {
        return;
    }
    let (mut quotes, mut lists) = (0, 0);
    for b in blocks {
        match &b.kind {
            BlockKind::Quote { blocks } => {
                path.push(Holder::Quote { nth: quotes });
                quotes += 1;
                leaves(blocks, path, out);
                path.pop();
            }
            BlockKind::Footnote { label, blocks } => {
                path.push(Holder::Footnote(label.clone()));
                leaves(blocks, path, out);
                path.pop();
            }
            BlockKind::List { ordered, items, .. } => {
                for (index, item) in items.iter().enumerate() {
                    path.push(Holder::Item { nth: lists, ordered: *ordered, index, task: item.task });
                    leaves(&item.blocks, path, out);
                    path.pop();
                }
                lists += 1;
            }
            _ => out.push((path.clone(), b)),
        }
    }
}

/// 段落・見出しの文字 (空白を除く)。ほかのブロックは None。
fn plain(b: &Block) -> Option<String> {
    let inlines = match &b.kind {
        BlockKind::Paragraph { inlines } | BlockKind::Heading { inlines, .. } => inlines,
        _ => return None,
    };
    let mut s = String::new();
    for i in inlines {
        match i {
            Inline::Text { text, .. } => s.push_str(text),
            // 代替文字の無い画像もあるので、行き先も数える
            Inline::Image { alt, url, .. } => {
                s.push_str(alt);
                s.push_str(url);
            }
            Inline::Math { tex, .. } => s.push_str(tex),
            Inline::Html(h) => s.push_str(h),
            Inline::FootnoteRef(l) => s.push_str(l),
            Inline::SoftBreak | Inline::HardBreak => {}
        }
    }
    Some(s.chars().filter(|c| !c.is_whitespace()).collect())
}

/// 原文の位置を変えずに比べられるブロックの中身 (原文の範囲は比べない)
fn same_block(x: &Block, y: &Block) -> bool {
    use BlockKind::*;
    match (&x.kind, &y.kind) {
        (Paragraph { inlines: p }, Paragraph { inlines: q }) => p == q,
        (Heading { level: l, inlines: p }, Heading { level: m, inlines: q }) => l == m && p == q,
        (Code { lang: l, text: t }, Code { lang: m, text: u }) => l == m && t == u,
        (Table { aligns: a, head: h, rows: r, .. }, Table { aligns: b, head: g, rows: s, .. }) => a == b && h == g && r == s,
        (Rule, Rule) => true,
        (Math { tex: t }, Math { tex: u }) => t == u,
        (Html { raw: r }, Html { raw: s }) => r == s,
        _ => false,
    }
}

/// 選択 a..b に表を書いた全文 `new` が、元の文書から次のとおりにだけ変わったか:
/// 選択にかかる段落・見出しが、選択の前の部分・表・選択の後ろの部分に分かれ (前後の部分は同じ親、
/// 文字は元の段落の選択の外と同じ)、表は同じ親の中に 1 つだけ増え、ほかのブロック・その親
/// (引用・脚注・リストの項目とチェック欄)・リンクの定義は変わらない。
fn insert_kept(text: &str, a: usize, b: usize, new: &str, clip: &TableClip) -> bool {
    let (old_doc, new_doc) = (super::parse(text), super::parse(new));
    if super::parse::ref_defs(text) != super::parse::ref_defs(new) {
        return false;
    }
    let (mut old, mut got) = (Vec::new(), Vec::new());
    leaves(&old_doc.blocks, &mut Vec::new(), &mut old);
    leaves(&new_doc.blocks, &mut Vec::new(), &mut got);
    // 選択にかかる段落・見出し (末尾の空白を含めて a..b と重なるもの。選択の終わりで始まるものは含まない)
    let reach = |blk: &Block| {
        // 段落の原文の範囲は行の終わりの改行を含むことがあるので、その行の中の終わり (後ろの空白まで) で比べる。
        let te = ops::trimmed_end(text, &blk.src);
        let end = te + (text[te..].len() - text[te..].trim_start_matches([' ', '\t']).len());
        plain(blk).is_some() && (blk.src.start < b || blk.src.start <= a) && a <= end
    };
    let i = old.iter().position(|(_, blk)| reach(blk)).unwrap_or_else(|| old.partition_point(|(_, blk)| blk.src.end <= a));
    let j = old.iter().rposition(|(_, blk)| reach(blk)).map_or(i, |j| j + 1);
    let tail = old.len() - j;
    if got.len() < i + tail || !old[..i].iter().zip(&got[..i]).all(|(o, n)| o.0 == n.0 && same_block(o.1, n.1)) {
        return false;
    }
    if !old[j..].iter().zip(&got[got.len() - tail..]).all(|(o, n)| o.0 == n.0 && same_block(o.1, n.1)) {
        return false;
    }
    let middle = &got[i..got.len() - tail];
    // 選択の前・後ろに残る文字。原文を選択の端で切って読み直した段落の文字から求める
    // (段落より後ろの原文はそのまま付けて読む。後ろにあるリンクや脚注の定義を効かせるため)。
    let cut = |at: usize, blk: &Block| {
        let doc = super::parse(&format!("{}\n\n{}", &text[..at], &text[blk.src.end.max(at)..]));
        let mut v = Vec::new();
        leaves(&doc.blocks, &mut Vec::new(), &mut v);
        v.iter().find(|(_, c)| c.src.start == blk.src.start).and_then(|(_, c)| plain(c)).unwrap_or_default()
    };
    // (前の部分の文字と親, 後ろの部分の文字と親, 表の親)
    let (left, right, holder) = match (old.get(i), j > i) {
        (Some((h, first)), true) => {
            let (lh, last) = (&old[j - 1].0, old[j - 1].1);
            let Some(all) = plain(last) else { return false };
            let Some(right) = all.strip_prefix(cut(b, last).as_str()).map(str::to_owned) else { return false };
            if plain(first).is_none() {
                return false;
            }
            ((cut(a, first), Some(h)), (right, Some(lh)), Some(h))
        }
        _ => ((String::new(), None), (String::new(), None), None),
    };
    // 前の部分・表・後ろの部分 (前後の部分は、文字が残るときだけ)
    let mut rest = middle.iter();
    let piece = |item: Option<&(Vec<Holder>, &Block)>, (want, at): &(String, Option<&Vec<Holder>>)| {
        item.is_some_and(|(h, blk)| Some(h) == *at && plain(blk).as_deref() == Some(want.as_str()))
    };
    if !left.0.is_empty() && !piece(rest.next(), &left) {
        return false;
    }
    let table = rest.next().is_some_and(|(h, blk)| {
        holder.is_none_or(|w| w == h)
            && matches!(&blk.kind, BlockKind::Table { aligns, cells, .. }
                if aligns.len() == clip.ncol() && cells.len() == clip.cells.len())
    });
    table && (right.0.is_empty() || piece(rest.next(), &right)) && rest.next().is_none()
}

#[cfg(test)]
pub(crate) fn source_edit(text: &str, a: usize, b: usize, content: &Content) -> Option<(Range<usize>, String)> {
    match source(text, a, b, content)? {
        SourcePaste::Input(value) => Some((a..b, value)),
        // 選択の外を変えていなければ (カーソルの位置だけのために全文を返したときなど)、選択の範囲の書き換えにする
        SourcePaste::Cells { new, .. }
            if new.len() >= text.len() - (b - a) && new.starts_with(&text[..a]) && new.ends_with(&text[b..]) =>
        {
            Some((a..b, new[a..new.len() - (text.len() - b)].to_owned()))
        }
        SourcePaste::Cells { new, .. } => Some((0..text.len(), new)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Destination::*;

    fn formats(kind: &str, s: &str) -> Formats {
        match kind {
            "html" => Formats {
                html: Some(s.to_owned()),
                ..Default::default()
            },
            "sheet" => Formats {
                sheet: true,
                text: Some(s.to_owned()),
                ..Default::default()
            },
            "own" => Formats {
                table: TableClip::from_markdown("A|B\n---|---\nx|y"),
                text: Some("A\tB\nx\ty".into()),
                ..Default::default()
            },
            "doc" => Formats {
                document: Some(s.to_owned()),
                ..Default::default()
            },
            _ => Formats {
                text: Some(s.to_owned()),
                ..Default::default()
            },
        }
    }

    #[test]
    fn hand_written_rules() {
        for (kind, raw, dest, want) in [
            ("own", "", Code, "text:A\tB\nx\ty"),
            ("own", "", Cell, "fill:A|B\n---|---\nx|y"),
            ("own", "", Whole, "replace:A|B\n---|---\nx|y"),
            ("doc", "**本文**", Insert, "md:**本文**"),
            ("sheet", "\"a\nb\"", Code, "text:\"a\nb\""),
            ("sheet", "\"a\nb\"", Cell, "fill:| a<br>b |\n| --- |"),
            ("sheet", "\"a\"\"b\"", Whole, "replace:| a\"b |\n| --- |"),
            ("sheet", "a\nb\n", Insert, "insert:| a |\n| --- |\n| b |"),
            ("sheet", "\"\"\r\n", Cell, "clear"),
            ("html", "<!--注--><td>\"\"</td>", Cell, "fill:| \"\" |\n| --- |"),
            ("html", "<td></td>", Cell, "clear"),
            ("html", "<td>a<br/>b</td>", Whole, "replace:| a<br>b |\n| --- |"),
            ("html", "<tr><td>x</td><td>y</td></tr>", Code, "text:x\ty"),
            ("html", "<td title='>'>&lt;値&gt;</td>", Insert, "insert:| <値> |\n| --- |"),
            ("html", "<p>前</p><table><tr><td>a</td></tr></table>後", Cell, "text:前\na\n後"),
            ("html", "<p>A&amp;B<br>C</p>", Whole, "text:A&B\nC"),
            ("plain", "\"\"", Cell, "text:\"\""),
            ("plain", "\"a\"", Whole, "text:\"a\""),
            ("plain", "\"a\"\t\"\"", Cell, "fill:| \"a\" | \"\" |\n| --- | --- |"),
            ("plain", "a\tb\nc", Cell, "text:a\tb\nc"),
            ("plain", "a\tb\n\tc", Cell, "text:a\tb\n\tc"),
            ("plain", "a\tb", Insert, "text:a\tb"),
            ("plain", "{\"a\":\"\"}", Code, "text:{\"a\":\"\"}"),
            ("plain", "let x = \"\";", Whole, "text:let x = \"\";"),
        ] {
            let got = match decide(&classify(formats(kind, raw)), dest) {
                Action::Clear => "clear".into(),
                Action::Text(t) => format!("text:{t}"),
                Action::Document(t) => format!("md:{t}"),
                Action::Fill(t) => format!("fill:{}", t.markdown("", "\n")),
                Action::Replace(t) => format!("replace:{}", t.markdown("", "\n")),
                Action::Insert(t) => format!("insert:{}", t.markdown("", "\n")),
            };
            assert_eq!(got, want, "{kind} {raw:?} {dest:?}");
        }
    }

    #[test]
    fn priority_and_literal_text() {
        assert_eq!(
            decide(&classify(formats("html", "<p>本文<br><br></p>")), Whole),
            Action::Text("本文\n\n".into())
        );
        assert_eq!(
            decide(&classify(formats("html", "<td><br></td>")), Cell),
            Action::Fill(TableClip::from_tsv(&[vec!["<br>".into()]]))
        );
        let mut f = formats("own", "");
        f.sheet = true;
        f.html = Some("<td>HTML</td>".into());
        assert!(matches!(classify(f), Content::Native(_)));
        let mut f = formats("sheet", "\"a\"\"b\"");
        f.html = Some("<td>HTML</td>".into());
        assert_eq!(
            decide(&classify(f), Whole),
            Action::Replace(TableClip::from_tsv(&[vec!["a\"b".into()]]))
        );
        for plain in ["\"\"", "a\tb", "前\nA\tB\n後"] {
            let mut f = formats("html", "前<table><tr><td>A</td></tr></table>後");
            f.text = Some(plain.into());
            assert_eq!(decide(&classify(f), Cell), Action::Text(plain.into()));
            let mut f = formats("html", "<!--表--><tr><td>\"\"</td><td>A<br>B</td></tr>");
            f.text = Some(plain.into());
            assert_eq!(
                decide(&classify(f), Cell),
                Action::Fill(TableClip::from_tsv(&[vec!["\"\"".into(), "A\nB".into()]]))
            );
        }
    }

    #[test]
    fn multiple_paragraphs() {
        for nl in ["\n", "\r\n"] {
            for (first, cont) in [("- ", "  "), ("12. ", "    "), ("> - ", ">   "), ("- - ", "    ")] {
                let gap = format!("{nl}{}{nl}", cont.trim_end());
                let left = format!("前{nl}{nl}");
                let right = format!("{nl}{nl}後");
                let text = format!("{left}{first}一{gap}{cont}二{right}");
                for a in [left.len(), left.len() + first.len()] {
                    let (span, out) = source_edit(&text, a, text.len() - right.len(), &classify(formats("html", "<td>値</td>"))).unwrap();
                    let got = format!("{}{out}{}", &text[..span.start], &text[span.end..]);
                    assert_eq!(got, format!("{left}{first}| 値 |{nl}{cont}| --- |{right}"));
                }
            }
        }
    }

    fn example(src: &str, selected: &str, expected: &str) {
        let a = src.find(selected).unwrap();
        let b = a + selected.len();
        let (span, value) = source_edit(src, a, b, &classify(formats("sheet", "新"))).expect(src);
        assert_eq!(
            format!("{}{value}{}", &src[..span.start], &src[span.end..]),
            src.replacen(selected, expected, 1),
            "{src:?}"
        );
    }

    #[test]
    fn review19_definitions() {
        for nl in ["\n", "\r\n"] {
            for def in [
                "[k]: /keep",
                "[k]: /keep \"タイトル\"",
                "[k]: /keep\n  \"題\"",
                "[k]: /keep\n[k]: /later",
            ] {
                for body in [
                    format!("本文\n\n{def}"),
                    format!("{def}\n\n本文"),
                    format!("本文\n\n{def}\n\n末尾"),
                    def.into(),
                ] {
                    let src = body.replace('\n', nl);
                    let (_, out) = source_edit(&src, 0, src.len(), &classify(formats("sheet", "新"))).expect(&src);
                    assert_eq!(
                        out,
                        format!("| 新 |{}| --- |", if src.contains('\n') { nl } else { "\n" }),
                        "{src:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn review19_empty_items() {
        for nl in ["\n", "\r\n"] {
            for (mark, empty) in [("- ", "- "), ("* ", "*\t"), ("1. ", "2. "), ("- ", "- [ ] "), ("- ", "- [x] ")] {
                for body in [
                    format!("{mark}A\n{mark}B\n{empty}"),
                    format!("{empty}\n{mark}A\n{mark}B"),
                    format!("{mark}A\n{empty}\n{mark}B"),
                ] {
                    let src = body.replace('\n', nl);
                    let (_, out) = source_edit(&src, 0, src.len(), &classify(formats("sheet", "新"))).expect(&src);
                    assert_eq!(out, format!("| 新 |{nl}| --- |"), "{src:?}");
                }
            }
        }
    }

    #[test]
    fn review19_footnote_cell() {
        for nl in ["\n", "\r\n"] {
            for marker in ["    ", "\t", "    > ", "      "] {
                for bars in ["|", ""] {
                    let src = format!(
                        "R[^a]\n\n[^a]: 本文\n\n{marker}{bars}H | I{bars}\n{marker}{bars}---|---{bars}\n{marker}{bars}A | B{bars}\n\n後"
                    )
                    .replace('\n', nl);
                    let a = src.find('A').unwrap();
                    if marker == "      " && bars == "" {
                        for pos in a - 2..a {
                            let Some(SourcePaste::Cells { new, .. }) = source(&src, pos, pos, &classify(formats("sheet", "新"))) else {
                                panic!("余白 {src:?}")
                            };
                            assert_eq!(new, src.replace("A | B", "新 | B"));
                        }
                    }
                    for (kind, raw, want) in [
                        ("sheet", "新\t値", "新 | 値"),
                        ("html", "<td>新</td>", "新 | B"),
                        ("plain", "a|b\nc", "a\\|b<br>c | B"),
                    ] {
                        let Some(SourcePaste::Cells { new, .. }) = source(&src, a, a + 1, &classify(formats(kind, raw))) else {
                            panic!("{src:?}")
                        };
                        assert_eq!(new, src.replace("A | B", want));
                    }
                }
            }
        }
    }

    /// 中身の無い項目だけを選んで表を貼ると、項目の印を残して、その項目の中に表を作る。
    #[test]
    fn review20_empty_item_alone() {
        for nl in ["\n", "\r\n"] {
            for (quote, item, lead) in [
                ("", "-", "- "),
                ("", "- ", "- "),
                ("", "*\t", "* "),
                ("", "- [ ]", "- "),
                ("", "- [x] ", "- "),
                ("", "2.", "2. "),
                ("", "2. ", "2. "),
                ("> ", "-", "- "),
                ("  ", "- ", "- "),
            ] {
                let (first, last) = if item.starts_with('2') { ("1. A", "3. C") } else { ("- A", "- C") };
                let src = format!("{quote}{first}\n{quote}{item}\n{quote}{last}").replace('\n', nl);
                let a = src.find(nl).unwrap() + nl.len();
                let b = a + quote.len() + item.len();
                let (span, value) = source_edit(&src, a, b, &classify(formats("sheet", "新"))).expect(&src);
                let got = format!("{}{value}{}", &src[..span.start], &src[span.end..]);
                let pad = " ".repeat(lead.len());
                let want = format!("{quote}{first}\n{quote}{lead}| 新 |\n{quote}{pad}| --- |\n{quote}{last}").replace('\n', nl);
                assert_eq!(got, want, "{src:?}");
            }
        }
    }

    /// 脚注のラベルと同じ行の本文を表にすると、続きの行はラベルの長さによらず 4 桁の字下げ。
    #[test]
    fn review20_footnote_label_line() {
        for nl in ["\n", "\r\n"] {
            for label in ["[^a]", "[^note]", "[^longer-label]"] {
                for quote in ["", "> "] {
                    let src = format!("説明{label}\n\n{quote}{label}: 補足情報\n\n後").replace('\n', nl);
                    example(&src, "補足情報", &format!("| 新 |{nl}{quote}    | --- |"));
                }
            }
        }
    }

    /// 項目を印ごと表にして残りの項目が続くとき、選択の終わりが文字の直後でも改行の後でも、間に空行を 1 つ入れる。
    #[test]
    fn review21_selection_end() {
        for nl in ["\n", "\r\n"] {
            for (body, upto, want) in [
                ("- Aa\n- Bb\n- Cc\n\n後", "Bb", "| 新 |\n| --- |\n\n- Cc\n\n後"),
                ("- Aa\n- Bb\n- Cc\n\n後", "Bb\n", "| 新 |\n| --- |\n\n- Cc\n\n後"),
                ("1. Aa\n2. Bb\n3. Cc", "Bb\n", "| 新 |\n| --- |\n\n3. Cc"),
                ("> - Aa\n> - Bb\n> - Cc", "Bb\n", "> | 新 |\n> | --- |\n>\n> - Cc"),
            ] {
                let src = body.replace('\n', nl);
                let upto = upto.replace('\n', nl);
                let a = src.find('-').or_else(|| src.find('1')).unwrap();
                let b = src.find(&upto).unwrap() + upto.len();
                let (span, value) = source_edit(&src, a, b, &classify(formats("sheet", "新"))).expect(&src);
                let got = format!("{}{value}{}", &src[..span.start], &src[span.end..]);
                assert_eq!(got, want.replace('\n', nl), "{src:?} {upto:?}");
            }
        }
    }

    /// 中身の無い項目は、印の後ろの空白を選ばなくても、項目の中に表を作る。選んでいない空白はそのまま残す。
    #[test]
    fn review21_empty_item_without_space() {
        for nl in ["\n", "\r\n"] {
            for (item, sel, lead, rest) in [("- ", "-", "- ", " "), ("- [ ] ", "- [ ]", "- ", " "), ("2.  ", "2.", "2. ", "  ")] {
                let (first, last) = if item.starts_with('2') { ("1. A", "3. C") } else { ("- A", "- C") };
                let src = format!("{first}\n{item}\n{last}").replace('\n', nl);
                let a = src.find(nl).unwrap() + nl.len();
                let (span, value) = source_edit(&src, a, a + sel.len(), &classify(formats("sheet", "新"))).expect(&src);
                let got = format!("{}{value}{}", &src[..span.start], &src[span.end..]);
                let pad = " ".repeat(lead.len());
                assert_eq!(got, format!("{first}\n{lead}| 新 |\n{pad}| --- |{rest}\n{last}").replace('\n', nl), "{src:?}");
            }
        }
    }

    /// 脚注のラベルと同じ行の本文の途中に表を入れても、続きの行は 4 桁の字下げ (ラベルが長くてもコードにならない)。
    #[test]
    fn review21_footnote_insert() {
        for nl in ["\n", "\r\n"] {
            for label in ["[^a]", "[^note]", "[^longer-label]", "[^注釈]"] {
                for quote in ["", "> "] {
                    let src = format!("説明{label}\n\n{quote}{label}: 補足情報\n\n後").replace('\n', nl);
                    let at = src.find("情報").unwrap();
                    let (span, value) = source_edit(&src, at, at, &classify(formats("sheet", "新"))).expect(&src);
                    let got = format!("{}{value}{}", &src[..span.start], &src[span.end..]);
                    let q = quote.trim_end();
                    let want = format!("説明{label}\n\n{quote}{label}: 補足\n{q}\n{quote}    | 新 |\n{quote}    | --- |\n{q}\n{quote}    情報\n\n後");
                    assert_eq!(got, want.replace('\n', nl), "{src:?}");
                    let doc = crate::markdown::parse(&got);
                    assert!(
                        format!("{:?}", doc.blocks).contains("Table") && !format!("{:?}", doc.blocks).contains("Code"),
                        "{got:?}"
                    );
                }
            }
        }
    }

    fn paste_at(src: &str, a: usize, b: usize) -> String {
        let (span, value) = source_edit(src, a, b, &classify(formats("sheet", "新"))).expect(src);
        format!("{}{value}{}", &src[..span.start], &src[span.end..])
    }

    /// 選択に元からある空行が含まれていれば、表と残りの項目の間に空行を足さない。
    #[test]
    fn review22_blank_line_selected() {
        for nl in ["\n", "\r\n"] {
            for (body, rest, want) in [
                ("- Aa\n- Bb\n\n- Cc", "- Cc", "| 新 |\n| --- |\n\n- Cc"),
                ("- Aa\n- Bb\n\n\n- Cc", "- Cc", "| 新 |\n| --- |\n\n\n- Cc"),
                ("> - Aa\n> - Bb\n>\n> - Cc", "> - Cc", "> | 新 |\n> | --- |\n>\n> - Cc"),
            ] {
                let src = body.replace('\n', nl);
                let a = src.find('-').unwrap();
                let b = src.find(rest).unwrap();
                assert_eq!(paste_at(&src, a, b), want.replace('\n', nl), "{src:?}");
            }
        }
    }

    /// 複数の項目の最後が中身の無い項目でも、印の後ろの空白を選ばなくてよい。
    #[test]
    fn review22_empty_last_item() {
        for nl in ["\n", "\r\n"] {
            for (body, want) in [
                ("> - Aa\n> - \n> - Cc", "> | 新 |\n> | --- |\n> \n> - Cc"),
                ("- Aa\n- \n- Cc", "| 新 |\n| --- |\n \n- Cc"),
            ] {
                let src = body.replace('\n', nl);
                let a = src.find('-').unwrap();
                let b = src.find(&format!("{nl}{}- {nl}", if body.starts_with('>') { "> " } else { "" })).unwrap()
                    + nl.len()
                    + if body.starts_with('>') { 3 } else { 1 };
                assert_eq!(paste_at(&src, a, b), want.replace('\n', nl), "{src:?}");
            }
        }
    }

    /// 段落の 2 行目以降の途中に表を入れても、親 (脚注・リスト・引用) の中に作る。
    #[test]
    fn review22_paragraph_later_line() {
        for nl in ["\n", "\r\n"] {
            for (body, at, want) in [
                (
                    "説明[^note]\n\n[^note]: 最初の説明\n    補足情報の続き\n\n後の文章",
                    "の続き",
                    "説明[^note]\n\n[^note]: 最初の説明\n    補足情報\n\n    | 新 |\n    | --- |\n\n    の続き\n\n後の文章",
                ),
                (
                    "説明[^注釈]\n\n> [^注釈]: 最初の説明\n>     補足情報の続き\n\n後",
                    "の続き",
                    "説明[^注釈]\n\n> [^注釈]: 最初の説明\n>     補足情報\n>\n>     | 新 |\n>     | --- |\n>\n>     の続き\n\n後",
                ),
                ("- 最初\n  続きの行\n\n後", "の行", "- 最初\n  続き\n\n  | 新 |\n  | --- |\n\n  の行\n\n後"),
                ("> 最初\n> 続きの行\n\n後", "の行", "> 最初\n> 続き\n>\n> | 新 |\n> | --- |\n>\n> の行\n\n後"),
            ] {
                let src = body.replace('\n', nl);
                let p = src.find(at).unwrap();
                let got = paste_at(&src, p, p);
                assert_eq!(got, want.replace('\n', nl), "{src:?}");
            }
        }
    }

    /// 脚注の本文の末尾の空白の中・後ろに表を入れても、脚注の中に作る。
    #[test]
    fn review22_footnote_trailing_space() {
        fn in_footnote(blocks: &[Block]) -> bool {
            blocks.iter().any(|b| match &b.kind {
                BlockKind::Footnote { blocks, .. } => blocks.iter().any(|c| matches!(c.kind, BlockKind::Table { .. })),
                BlockKind::Quote { blocks } => in_footnote(blocks),
                _ => false,
            })
        }
        for nl in ["\n", "\r\n"] {
            for quote in ["", "> "] {
                let src = format!("説明[^note]\n\n{quote}[^note]: 補足情報  \n\n後").replace('\n', nl);
                let end = src.find("情報").unwrap() + "情報".len();
                for p in [end + 1, end + 2] {
                    let got = paste_at(&src, p, p);
                    let doc = crate::markdown::parse(&got);
                    assert!(in_footnote(&doc.blocks), "{src:?} {p} {got:?}");
                }
            }
        }
    }

    /// チェック欄のある項目の本文に表を入れても、続きの行の字下げは項目の本文の位置 (チェック欄の位置)。
    #[test]
    fn review23_task_item() {
        for nl in ["\n", "\r\n"] {
            for (body, at, want) in [
                ("- [ ] 作業内容\n  補足情報の続き", "の続き", "- [ ] 作業内容\n  補足情報\n\n  | 新 |\n  | --- |\n\n  の続き"),
                ("- [ ] 作業内容", "内容", "- [ ] 作業\n\n  | 新 |\n  | --- |\n\n  内容"),
                ("> 1. [x] 作業内容\n>    補足情報の続き", "の続き", "> 1. [x] 作業内容\n>    補足情報\n>\n>    | 新 |\n>    | --- |\n>\n>    の続き"),
            ] {
                let src = body.replace('\n', nl);
                let p = src.find(at).unwrap();
                // 1 行だけの文書は改行の種類を持たないので、"\n" で書く。
                let nl = if src.contains('\n') { nl } else { "\n" };
                assert_eq!(paste_at(&src, p, p), want.replace('\n', nl), "{src:?}");
            }
        }
    }

    /// 段落の 2 行目以降の行の頭の印 (`>`・字下げ) の中に表を入れても、その行の本文の印は二重にならない。
    #[test]
    fn review23_inside_line_prefix() {
        for nl in ["\n", "\r\n"] {
            for (body, cols, want) in [
                ("> 最初の説明\n> 補足情報", &[0usize, 1][..], "> 最初の説明\n> \n> | 新 |\n> | --- |\n>\n> 補足情報"),
                ("- 最初\n  続きの行", &[0, 1][..], "- 最初\n  \n  | 新 |\n  | --- |\n\n  続きの行"),
            ] {
                let src = body.replace('\n', nl);
                let line = src.find(nl).unwrap() + nl.len();
                for &c in cols {
                    assert_eq!(paste_at(&src, line + c, line + c), want.replace('\n', nl), "{src:?} {c}");
                }
            }
        }
    }

    /// 空行の無いリストでも、項目の本文の末尾の空白の中・後ろに入れた表は項目の中。
    #[test]
    fn review23_list_trailing_space() {
        fn in_list(blocks: &[Block]) -> bool {
            blocks.iter().any(|b| match &b.kind {
                BlockKind::List { items, .. } => {
                    items.iter().any(|i| i.blocks.iter().any(|c| matches!(c.kind, BlockKind::Table { .. })) || in_list(&i.blocks))
                }
                BlockKind::Quote { blocks } => in_list(blocks),
                _ => false,
            })
        }
        for nl in ["\n", "\r\n"] {
            for quote in ["", "> "] {
                let src = format!("{quote}- 商品A  \n{quote}- 商品B").replace('\n', nl);
                let end = src.find("商品A").unwrap() + "商品A".len();
                for p in [end + 1, end + 2] {
                    let got = paste_at(&src, p, p);
                    assert!(in_list(&crate::markdown::parse(&got).blocks), "{src:?} {p} {got:?}");
                }
            }
        }
    }

    /// 引用の外 (`>` の前) から、中身の無い最後の項目の印までを選んでも、表は引用の中。
    #[test]
    fn review23_empty_last_item_from_line_start() {
        for nl in ["\n", "\r\n"] {
            let src = "> - Aa\n> - \n> - Cc".replace('\n', nl);
            let b = src.find(&format!("{nl}> - {nl}")).unwrap() + nl.len() + 3;
            assert_eq!(paste_at(&src, 0, b), "> | 新 |\n> | --- |\n> \n> - Cc".replace('\n', nl), "{src:?}");
        }
    }

    fn tables_and_code(blocks: &[Block]) -> (usize, usize) {
        let mut n = (0, 0);
        for b in blocks {
            let inner = match &b.kind {
                BlockKind::Table { .. } => {
                    n.0 += 1;
                    continue;
                }
                BlockKind::Code { .. } => {
                    n.1 += 1;
                    continue;
                }
                BlockKind::Quote { blocks } | BlockKind::Footnote { blocks, .. } => tables_and_code(blocks),
                BlockKind::List { items, .. } => items.iter().fold((0, 0), |s, i| {
                    let t = tables_and_code(&i.blocks);
                    (s.0 + t.0, s.1 + t.1)
                }),
                _ => continue,
            };
            n = (n.0 + inner.0, n.1 + inner.1);
        }
        n
    }

    /// 脚注のラベルと同じ行のチェック欄のある項目でも、表の字下げはチェック欄の位置まで (コードにならない)。
    #[test]
    fn review24_footnote_task() {
        for nl in ["\n", "\r\n"] {
            for (body, at) in [("説明[^a]\n\n[^a]: - [ ] 作業内容", "内容"), ("説明[^a]\n\n[^a]: - [ ] 作業内容\n      続きの行", "の行")] {
                let src = body.replace('\n', nl);
                let p = src.find(at).unwrap();
                let got = paste_at(&src, p, p);
                assert_eq!(tables_and_code(&crate::markdown::parse(&got).blocks), (1, 0), "{src:?} {got:?}");
            }
        }
    }

    /// 選択の終わりや貼る位置が、段落の 2 行目以降の行の頭の印 (`>`・字下げ) の中にあっても、印は二重にならず、
    /// 行ごとに印の書き方が違っても断らない。貼った後のカーソルは、残りの本文の前 (印の後ろ)。
    #[test]
    fn review24_line_prefix() {
        for nl in ["\n", "\r\n"] {
            for (body, from, to, want) in [
                ("> 最初の説明\n> 補足情報", "説明", "\n", "> 最初の\n>\n> | 新 |\n> | --- |\n>\n> 補足情報"),
                ("> 最初の説明\n> 補足情報", "説明", "\n>", "> 最初の\n>\n> | 新 |\n> | --- |\n>\n> 補足情報"),
                ("> 最初の説明\n>補足情報", "", "\n", "> 最初の説明\n>\n> | 新 |\n> | --- |\n>\n> 補足情報"),
                ("- 最初\n   続きの行", "", "\n", "- 最初\n   \n  | 新 |\n  | --- |\n\n  続きの行"),
            ] {
                let src = body.replace('\n', nl);
                let to = to.replace('\n', nl);
                let b = src.find(&to).unwrap() + to.len();
                let a = if from.is_empty() { b } else { src.find(from).unwrap() };
                let Some(SourcePaste::Cells { new, caret }) = source(&src, a, b, &classify(formats("sheet", "新"))) else {
                    panic!("{src:?}")
                };
                assert_eq!(new, want.replace('\n', nl), "{src:?} {a} {b}");
                assert!(new[caret..].starts_with("補足情報") || new[caret..].starts_with("続きの行"), "{new:?} {caret}");
            }
        }
    }

    /// チェック欄のある項目の本文の先頭には表を書けない (チェック欄として読まれなくなる) ので断る。
    /// 本文の途中なら、改行してから項目の中に表を書く。
    #[test]
    fn review24_task_body_start() {
        for nl in ["\n", "\r\n"] {
            for body in ["- [x] 作業内容\n- [ ] 次", "> - [x] 作業内容\n> - [ ] 次"] {
                let src = body.replace('\n', nl);
                let p = src.find("作業").unwrap();
                assert!(source(&src, p, p, &classify(formats("sheet", "新"))).is_none(), "{src:?}");
                // 文字の貼り付けは断らない
                assert!(matches!(source(&src, p, p, &classify(formats("text", "新"))), Some(SourcePaste::Input(t)) if t == "新"), "{src:?}");
                let p = src.find("内容").unwrap();
                let got = paste_at(&src, p, p);
                let doc = crate::markdown::parse(&got);
                let BlockKind::List { items, .. } = &doc.blocks.iter().map(|b| match &b.kind {
                    BlockKind::Quote { blocks } => &blocks[0],
                    _ => b,
                }).next().unwrap().kind else { panic!("{got:?}") };
                assert!(items[0].task == Some(true) && items[0].blocks.iter().any(|c| matches!(c.kind, BlockKind::Table { .. })), "{got:?}");
            }
        }
    }

    /// 貼った結果 (断ったら None)
    fn try_paste(src: &str, a: usize, b: usize) -> Option<String> {
        let (span, value) = source_edit(src, a, b, &classify(formats("sheet", "新")))?;
        Some(format!("{}{value}{}", &src[..span.start], &src[span.end..]))
    }

    fn quote_depth(blocks: &[Block]) -> usize {
        blocks
            .iter()
            .map(|b| match &b.kind {
                BlockKind::Quote { blocks } => 1 + quote_depth(blocks),
                BlockKind::Footnote { blocks, .. } => quote_depth(blocks),
                BlockKind::List { items, .. } => items.iter().map(|i| quote_depth(&i.blocks)).max().unwrap_or(0),
                _ => 0,
            })
            .max()
            .unwrap_or(0)
    }

    /// 本文として書かれた `>` は、行の頭の印として消さない (表を入れると読み方が変わるなら断る)。
    #[test]
    fn review25_body_gt() {
        for nl in ["\n", "\r\n"] {
            for body in ["判定条件\n    >= 10", "> 判定条件\n>     >= 10", "- 条件\n      >= 10"] {
                let src = body.replace('\n', nl);
                let line = src.find(nl).unwrap() + nl.len();
                let a = src.find("条件").unwrap();
                for (a, b) in [(a, line), (line, line), (src.len(), src.len())] {
                    if let Some(got) = try_paste(&src, a, b) {
                        let doc = crate::markdown::parse(&got);
                        let want = quote_depth(&crate::markdown::parse(&src).blocks);
                        assert_eq!(quote_depth(&doc.blocks), want, "{src:?} {a} {b} {got:?}");
                        assert!(got.contains(">= 10"), "{src:?} {a} {b} {got:?}");
                        assert!(!format!("{:?}", doc.blocks).contains("Code"), "{src:?} {a} {b} {got:?}");
                    }
                }
            }
        }
    }

    /// 選択の終わりが、引用の中の次のブロック (見出しなど) の行の頭の印の中でも、印は二重にならない。
    #[test]
    fn review25_next_block_prefix() {
        for nl in ["\n", "\r\n"] {
            let src = "> 最初の説明\n> # 次の見出し".replace('\n', nl);
            let a = src.find("説明").unwrap();
            let line = src.find(nl).unwrap() + nl.len();
            for b in [line, line + 1] {
                assert_eq!(
                    try_paste(&src, a, b).as_deref(),
                    Some("> 最初の\n>\n> | 新 |\n> | --- |\n>\n> # 次の見出し".replace('\n', nl).as_str()),
                    "{src:?} {b}"
                );
            }
        }
    }

    /// 同じ行の頭の印の一部だけを選んで貼っても、引用は深くならない。
    #[test]
    fn review25_same_line_prefix() {
        for nl in ["\n", "\r\n"] {
            let src = "> 最初の説明\n  > 補足情報".replace('\n', nl);
            let line = src.find(nl).unwrap() + nl.len();
            for (a, b) in [(line, line + 2), (line, line + 1), (line + 1, line + 3)] {
                let got = try_paste(&src, a, b).expect(&src);
                let doc = crate::markdown::parse(&got);
                assert!(quote_depth(&doc.blocks) == 1 && got.contains("補足情報") && got.contains("| 新 |"), "{a} {b} {got:?}");
            }
        }
    }

    /// チェック欄のある項目は、表を入れてもチェック欄のまま。保てない位置なら断る。
    #[test]
    fn review25_task_kept() {
        fn tasks(blocks: &[Block], out: &mut Vec<Option<bool>>) {
            for b in blocks {
                match &b.kind {
                    BlockKind::List { items, .. } => {
                        for i in items {
                            out.push(i.task);
                            tasks(&i.blocks, out);
                        }
                    }
                    BlockKind::Quote { blocks } | BlockKind::Footnote { blocks, .. } => tasks(blocks, out),
                    _ => {}
                }
            }
        }
        for nl in ["\n", "\r\n"] {
            for (body, from, to) in [
                ("- [x] 作業内容\n- [ ] 次", "作業", "作業内容"),
                ("- [x]  作業内容\n- [ ] 次", "]  ", "]  "),
                ("- [x]  作業内容\n- [ ] 次", "]  ", "] "),
                ("- [\t] 作業内容\n- [ ] 次", "作業", "作業"),
                ("- [\t] 作業内容\n- [ ] 次", "内容", "内容"),
            ] {
                let src = body.replace('\n', nl);
                let a = src.find(from).unwrap() + if from.starts_with(']') { from.len() - 1 } else { 0 };
                let b = src.find(to).unwrap() + if to.starts_with(']') { to.len() } else if from == to { 0 } else { to.len() };
                let mut want = Vec::new();
                tasks(&crate::markdown::parse(&src).blocks, &mut want);
                if let Some(got) = try_paste(&src, a, b) {
                    let mut have = Vec::new();
                    tasks(&crate::markdown::parse(&got).blocks, &mut have);
                    assert_eq!(have, want, "{src:?} {a} {b} {got:?}");
                    assert!(got.contains("| 新 |"), "{got:?}");
                }
            }
        }
    }

    /// 後ろに定義のある参照リンク・脚注や、代替文字の無い画像だけの段落の前後にも、表を入れられる。
    #[test]
    fn review26_definitions_and_images() {
        for nl in ["\n", "\r\n"] {
            for (body, at, want) in [
                (
                    "詳細は[資料][ref]をご覧ください。\n\n[ref]: https://example.com/",
                    "。",
                    "詳細は[資料][ref]をご覧ください。\n\n| 新 |\n| --- |\n\n[ref]: https://example.com/",
                ),
                ("説明文です[^1]。\n\n[^1]: 補足情報", "。", "説明文です[^1]。\n\n| 新 |\n| --- |\n\n[^1]: 補足情報"),
                ("![](a.png)\n\n後", "\n\n後", "![](a.png)\n\n| 新 |\n| --- |\n\n後"),
            ] {
                let src = body.replace('\n', nl);
                let at = at.replace('\n', nl);
                let p = src.find(&at).unwrap() + if at.starts_with('。') { at.len() } else { 0 };
                assert_eq!(try_paste(&src, p, p).as_deref(), Some(want.replace('\n', nl).as_str()), "{src:?}");
            }
        }
    }

    /// 引用の後ろの空行 (印の無い行) に貼った表は、引用の外。
    #[test]
    fn review26_after_quote() {
        for nl in ["\n", "\r\n"] {
            for (body, want) in [("> 引用文\n", "> 引用文\n| 新 |\n| --- |"), ("> 引用文\n\n通常の本文", "> 引用文\n\n| 新 |\n| --- |\n\n通常の本文")] {
                let src = body.replace('\n', nl);
                let p = src.find(nl).unwrap() + nl.len();
                let got = try_paste(&src, p, p).expect(&src);
                let doc = crate::markdown::parse(&got);
                assert!(
                    matches!(doc.blocks.last().map(|b| &b.kind), Some(BlockKind::Table { .. }) | Some(BlockKind::Paragraph { .. }))
                        && quote_depth(&doc.blocks) == 1
                        && doc.blocks.iter().any(|b| matches!(b.kind, BlockKind::Table { .. })),
                    "{src:?} {got:?} (例: {want:?})"
                );
            }
        }
    }

    /// 選択の終わりが、引用の外の次の行の頭でも、その行を引用に入れない。引用の 2 行目の印から本文の途中まで選んでも、
    /// 引用は 1 つのまま。
    #[test]
    fn review26_quote_boundary() {
        for nl in ["\n", "\r\n"] {
            let src = "> 最初の説明\n# 次の見出し".replace('\n', nl);
            let a = src.find("説明").unwrap();
            let b = src.find('#').unwrap();
            let got = try_paste(&src, a, b).expect(&src);
            let doc = crate::markdown::parse(&got);
            assert!(matches!(doc.blocks.last().map(|b| &b.kind), Some(BlockKind::Heading { .. })), "{got:?}");
            let src = "> 最初の説明\n> 補足情報".replace('\n', nl);
            let a = src.find(nl).unwrap() + nl.len();
            let b = src.find("情報").unwrap();
            let got = try_paste(&src, a, b).expect(&src);
            let doc = crate::markdown::parse(&got);
            assert!(doc.blocks.len() == 1 && got.contains("情報") && got.contains("| 新 |"), "{got:?}");
        }
    }

    /// 選択の終わりが次の引用の行の頭なら、貼った後のカーソルはその引用の本文の前 (`>` の後ろ)。
    #[test]
    fn review27_caret_before_next_quote() {
        for nl in ["\n", "\r\n"] {
            for body in ["通常の段落\n> 引用", "通常の段落\n>> 引用", "> 最初\n> 引用"] {
                let src = body.replace('\n', nl);
                let a = src.find("段落").or_else(|| src.find("最初")).unwrap();
                let lb = src.find(nl).unwrap() + nl.len();
                for b in [lb, lb + 1] {
                    let Some(SourcePaste::Cells { new, caret }) = source(&src, a, b, &classify(formats("sheet", "新"))) else {
                        panic!("{src:?} {b}")
                    };
                    assert!(new[caret..].starts_with("引用"), "{src:?} {b} {new:?} {caret}");
                }
            }
        }
    }

    /// 表を貼った後のカーソルは、表のすぐ後ろのブロックの本文の始まり (印・`#`・脚注のラベルの後ろ)。
    #[test]
    fn review28_caret_rule() {
        for nl in ["\n", "\r\n"] {
            for (body, from, to, want) in [
                ("通常の段落\n> 引用", "通常の段落", "\n", "引用"),
                ("通常の段落\n> 引用", "通常の段落", "\n>", "引用"),
                ("通常の段落\n# 見出し", "段落", "\n", "見出し"),
                ("前\n\n通常の段落\n> 引用", "通常の段落", "通常の段落\n", "引用"),
                ("通常の段落\n[^1]: 補足\n\n本文[^1]", "段落", "\n", "補足"),
            ] {
                let src = body.replace('\n', nl);
                let to = to.replace('\n', nl);
                let a = src.find(from).unwrap();
                let b = src.find(&to).unwrap() + to.len();
                let Some(SourcePaste::Cells { new, caret }) = source(&src, a, b, &classify(formats("sheet", "新"))) else {
                    panic!("{src:?} {a} {b}")
                };
                assert!(new[caret..].starts_with(want), "{src:?} {a} {b} {new:?} {caret}");
            }
        }
    }

    /// 段落の途中 (空白の前) に貼ったときや、下線の見出しの本文が `#` で始まるときは、カーソルを飛ばさない。
    #[test]
    fn review29_caret_stays() {
        for nl in ["\n", "\r\n"] {
            for src in ["前の文 後の文", "2026 年の予定", "12:30 開始", "1-2 個", "> 2026 年"] {
                let p = src.rfind(' ').unwrap();
                match source(src, p, p, &classify(formats("sheet", "新"))).expect(src) {
                    SourcePaste::Cells { new, caret } => assert!(new[caret..].starts_with(' '), "{new:?} {caret}"),
                    SourcePaste::Input(value) => assert!(value.contains("| 新 |"), "{value:?}"),
                }
            }
            let src = "通常の段落\n#タグ\n---".replace('\n', nl);
            let b = src.find('#').unwrap();
            let Some(SourcePaste::Cells { new, caret }) = source(&src, 0, b, &classify(formats("sheet", "新"))) else {
                panic!("{src:?}")
            };
            assert!(new[caret..].starts_with("#タグ"), "{new:?} {caret}");
            // 段落の続きの行の本文の `>` の後ろの空白
            for body in ["判定条件\n    > 10", "判定条件\n\t> 10", "> 判定条件\n>     > 10"] {
                let src = body.replace('\n', nl);
                let p = src.rfind("> ").unwrap() + 1;
                match source(&src, p, p, &classify(formats("sheet", "新"))).expect(&src) {
                    SourcePaste::Cells { new, caret } => assert!(new[caret..].starts_with(" 10"), "{new:?} {caret}"),
                    SourcePaste::Input(value) => assert!(value.contains("| 新 |"), "{value:?}"),
                }
            }
            let src = "通常の段落\n## 見出し".replace('\n', nl);
            let b = src.find('#').unwrap();
            let Some(SourcePaste::Cells { new, caret }) = source(&src, 0, b, &classify(formats("sheet", "新"))) else { panic!() };
            assert!(new[caret..].starts_with("見出し"), "{new:?} {caret}");
        }
    }

    /// 実機の確認: 表の入った引用の 2 行目以降の行の頭 (`>` の左) に表を貼ると、断られていた。
    /// 引用の 2 行目以降では、`>` の左に貼っても右に貼っても同じ結果になる。
    #[test]
    fn device_quote_line_head() {
        for nl in ["\n", "\r\n"] {
            for body in [
                "> 説明\n>\n> | a | b |\n> | --- | --- |\n> | c | d |\n>\n> 後",
                "前\n\n> 説明\n>\n> | a | b |\n> | --- | --- |\n> | c | d |\n\n後",
                "> 最初の説明\n> 補足情報",
                "> > 入れ子\n> >\n> > | a |\n> > | --- |",
            ] {
                let src = body.replace('\n', nl);
                let mut line = 0;
                let mut prev_quoted = false;
                for (k, l) in src.split_inclusive('\n').enumerate() {
                    let head = l.len() - l.trim_start_matches(['>', ' ']).len();
                    // 引用の 1 行目の頭は引用の外 (左と右で結果が違ってよい) なので、2 行目以降だけ比べる
                    let quoted = l.starts_with('>');
                    if prev_quoted && head > 0 {
                        let left = source(&src, line, line, &classify(formats("sheet", "新")));
                        let right = source(&src, line + head, line + head, &classify(formats("sheet", "新")));
                        let text = |r: &Option<SourcePaste>, at: usize| match r {
                            None => None,
                            Some(SourcePaste::Input(v)) => Some(format!("{}{v}{}", &src[..at], &src[at..])),
                            Some(SourcePaste::Cells { new, .. }) => Some(new.clone()),
                        };
                        assert_eq!(text(&left, line), text(&right, line + head), "{src:?} 行 {k}");
                    }
                    prev_quoted = quoted;
                    line += l.len();
                }
                // 表の前の `>` だけの行・表の見出しの行の頭では貼れる
                if body.contains("説明\n>\n") {
                    for at in [src.find(&format!("{nl}>{nl}")).unwrap() + nl.len(), src.find("> | a").unwrap()] {
                        let got = source(&src, at, at, &classify(formats("sheet", "新"))).expect(&src);
                        let new = match got {
                            SourcePaste::Input(v) => format!("{}{v}{}", &src[..at], &src[at..]),
                            SourcePaste::Cells { new, .. } => new,
                        };
                        assert_eq!(quote_depth(&crate::markdown::parse(&new).blocks), 1, "{new:?}");
                        assert!(new.contains("| 新 |") && new.contains("| a | b |"), "{new:?}");
                    }
                }
            }
        }
    }

    /// 34 回目: 引用の行の頭の印の中から印の後ろへずらすのは表のデータだけ。ずらした先が既にある表の
    /// 2 行目以降 (外側の縦線の無い表の最初のセルの中も) なら断り、セルを上書きしない。脚注の中の引用も同じ。
    #[test]
    fn review34_quote_line_head_kinds() {
        let fill = |src: &str, at: usize, r: Option<SourcePaste>| match r {
            None => None,
            Some(SourcePaste::Input(v)) => Some(format!("{}{v}{}", &src[..at], &src[at..])),
            Some(SourcePaste::Cells { new, .. }) => Some(new),
        };
        let starts = |src: &str| -> Vec<usize> {
            let mut v = vec![0];
            v.extend(src.match_indices('\n').map(|(i, _)| i + 1));
            v
        };
        for nl in ["\n", "\r\n"] {
            // 外側の縦線の無い表・ある表: 区切りの行・データの行の頭 (`>` の左) からは断る。見出しの行の頭からは表の前に入る
            for body in [
                "> 説明\n>\n> 名前 | 数量\n> --- | ---\n> りんご | 10\n> みかん | 20",
                "> 説明\n>\n> | 名前 | 数量 |\n> | --- | --- |\n> | りんご | 10 |\n> | みかん | 20 |",
                "> 説明\n>\n> 名前 | 数量 |\n> --- | --- |\n> りんご | 10 |",
            ] {
                let src = body.replace('\n', nl);
                let lines = starts(&src);
                for (kind, s) in [("sheet", "新"), ("sheet", "ぶどう\t30"), ("html", "<table><tr><td>新</td></tr></table>"), ("own", "")] {
                    for &at in &lines[3..] {
                        assert!(source(&src, at, at, &classify(formats(kind, s))).is_none(), "{src:?} {at}");
                    }
                    let at = lines[2];
                    let new = fill(&src, at, source(&src, at, at, &classify(formats(kind, s)))).expect(&src);
                    assert!(new.contains("りんご") && new.contains("名前"), "{new:?}");
                    assert_eq!(quote_depth(&crate::markdown::parse(&new).blocks), 1, "{new:?}");
                    assert_eq!(tables_and_code(&crate::markdown::parse(&new).blocks).0, 2, "{new:?}");
                }
            }
            // 文字・自前の段落は元の位置 (行の一番左) に書く
            let src = "> 最初の行\n> 既存の行".replace('\n', nl);
            let at = starts(&src)[1];
            let text = format!("> 追加の行{nl}");
            for kind in ["text", "doc"] {
                let got = fill(&src, at, source(&src, at, at, &classify(formats(kind, &text))));
                assert_eq!(got, Some(format!("> 最初の行{nl}> 追加の行{nl}> 既存の行")), "{kind}");
            }
            // 脚注の中の引用でも、2 行目以降の `>` の左と右は同じ結果
            let src = "本文[^a]\n\n[^a]: > 説明\n    >\n    > | a | b |\n    > | --- | --- |\n    > | c | d |\n".replace('\n', nl);
            let at = starts(&src)[3];
            let head = src[at..].find('>').unwrap() + 1;
            let left = fill(&src, at, source(&src, at, at, &classify(formats("sheet", "新"))));
            let right = fill(&src, at + head, source(&src, at + head, at + head, &classify(formats("sheet", "新"))));
            assert!(left.is_some(), "{src:?}");
            assert_eq!(left, right, "{src:?}");
        }
    }

    #[test]
    fn review19_html_space() {
        let table = "<table><tr><td>A</td><td>B</td></tr></table>";
        for (gap, valid) in [
            ("　", false),
            ("&#x3000;", false),
            ("&nbsp;", false),
            ("\u{a0}", false),
            ("\u{c}", false),
            (" \t\r\n", true),
            ("&#32;&#9;", true),
            ("<!--空-->", true),
        ] {
            for outside in [format!("<p>{gap}</p>"), format!("<div><b>{gap}</b></div>"), gap.into()] {
                for html in [format!("{outside}{table}"), format!("{table}{outside}")] {
                    let (grid, plain) = read_html(&html);
                    assert_eq!(grid.is_some(), valid, "{html:?}");
                    if !valid {
                        assert!(plain.contains(&decode_html_cell(gap)), "{plain:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn review19_generated() {
        // 解析結果から期待値を作らず、生成時に各断片の位置と画面での選択可否を記録する。
        let mut docs = 0;
        let mut selections = 0;
        for (fragment, hidden) in [
            ("[^a]: 注", true),
            ("[^a]: 注\n\n    - 子", true),
            ("[^a]: 注\n\n    H|I\n    ---|---\n    a|b", true),
            ("[^a]: 注\n\n    ~~~\n    x\n    ~~~", true),
            ("[k]: /dest\n[k]: /later\n  \"題\"", true),
            ("[k]: /dest", true),
            ("[k]: /dest\n  \"題\"", true),
            ("> [k]: /dest", true),
            ("- [k]: /dest", true),
            ("- \n- A", false),
            ("- A\n- \n- B", false),
            ("- A\n- ", false),
            ("1. \n2. A", false),
            ("1. A\n2. \n3. B", false),
            ("1. A\n2. ", false),
            ("<!-- [k]: /comment -->", false),
            ("---\nkey: value\n---", false),
        ] {
            for nl in ["\n", "\r\n"] {
                for margin in ["", nl] {
                    for context in [false, true] {
                        for slot in 0..3 {
                            let frag = fragment.replace('\n', nl);
                            let gap = format!("{nl}{nl}");
                            let mut chunks = vec!["Aa[^a]".to_string(), "Bb [L][k]".to_string()];
                            chunks.insert(slot, frag.clone());
                            let left = if context { format!("前{gap}") } else { String::new() };
                            let right = if context { format!("{gap}後") } else { String::new() };
                            let text = format!("{left}{margin}{}{margin}{right}", chunks.join(&gap));
                            let a = text.find("Aa").unwrap();
                            let b = text.find("Bb").unwrap();
                            let z = b + "Bb [L][k]".len();
                            docs += 1;
                            let parsed = super::super::parse(&text);
                            let all = parts(&text, &parsed.blocks);
                            for cut in [a..a + 1, a + 1..z] {
                                assert!(placement(&text, cut, &all).is_none(), "{text:?}");
                            }
                            for (start, end, whole) in [(a, a + "Aa[^a]".len(), false), (b, z, false), (a, z, false), (0, text.len(), true)]
                            {
                                selections += 1;
                                for (kind, raw) in [("sheet", "新"), ("html", "<td>新</td>"), ("plain", "字")] {
                                    let content = classify(formats(kind, raw));
                                    let (range, value) = source_edit(&text, start, end, &content).expect(&text);
                                    assert_eq!(range, start..end);
                                    let mut want = if kind == "plain" {
                                        "字".into()
                                    } else {
                                        format!("| 新 |{nl}| --- |")
                                    };
                                    if whole && !context && kind != "plain" {
                                        want.insert_str(0, margin);
                                    }
                                    assert_eq!(value, want, "source {text:?} {range:?}");
                                    let Action::Replace(clip) = decide(&content, Destination::Whole) else {
                                        continue;
                                    };
                                    if !whole && start == a && end == z && slot == 1 && hidden {
                                        want += &gap;
                                        want += &frag;
                                    }
                                    let out = replace_selection(&text, range.clone(), &clip, whole).expect(&text);
                                    assert_eq!(out, want, "preview {text:?} {range:?}");
                                    let candidate = format!("{}{out}{}", &text[..start], &text[end..]);
                                    let doc = super::super::parse(&candidate);
                                    assert!(matches!(
                                        doc.blocks
                                            .iter()
                                            .find(|b| b.src.contains(&(start + out.find('|').unwrap())))
                                            .unwrap()
                                            .kind,
                                        BlockKind::Table { .. }
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
        assert_eq!((docs, selections), (408, 1632));
    }

    #[test]
    fn review18_generated() {
        let mut seed = 238u32;
        let mut docs = 0;
        let mut selections = 0;
        let mut rejected = 0;
        let mut errors = std::collections::BTreeMap::new();
        let cases = [
            "本文",
            "# 見出し",
            "***",
            "~~~\nabc\n~~~",
            "H|I\n---|---\nx|y",
            "<div>字</div>",
            "- [x] 完了",
            "12. 番号",
            "$$x$$",
        ];
        for (parent, cont) in [
            ("", ""),
            ("> ", "> "),
            ("- ", "  "),
            ("2. ", "   "),
            ("- [ ] ", "  "),
            ("> - ", ">   "),
            ("- > ", "  > "),
            ("> 1. - ", ">      "),
            ("- > - ", "  >   "),
        ] {
            for nl in ["\n", "\r\n"] {
                for n in 0..4 {
                    let pad = " ".repeat(n);
                    let base = format!("{pad}{cont}");
                    let gap = format!("{nl}{}{nl}", base.trim_end());
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    for i in 0..cases.len() {
                        let k = (i + seed as usize) % cases.len();
                        let b = cases[k];
                        let second = format!("{base}{}", b.replace('\n', &format!("{nl}{base}")));
                        let first = format!("{pad}{parent}**先頭**");
                        let core = format!("{first}{gap}{second}");
                        for margin in ["", nl] {
                            for outside in [false, true] {
                                let left = if outside { format!("前{nl}{nl}") } else { String::new() };
                                let right = if outside { format!("{nl}{nl}後") } else { String::new() };
                                let text = format!("{left}{margin}{core}{margin}{right}");
                                docs += 1;
                                let lo = left.len() + margin.len();
                                let hi = lo + core.len();
                                let inner = if k == 6 {
                                    "- "
                                } else if k == 7 {
                                    "12. "
                                } else {
                                    ""
                                };
                                let head = format!("{pad}{}", parent.trim_end_matches("[ ] "));
                                let mut spans = vec![
                                    (lo, lo + first.len(), head.clone(), base.clone()),
                                    (
                                        lo + first.len() + gap.len(),
                                        hi,
                                        format!("{base}{inner}"),
                                        format!("{base}{}", " ".repeat(inner.len())),
                                    ),
                                    (lo, hi, head.clone(), base.clone()),
                                ];
                                if !margin.is_empty() {
                                    spans.push((left.len(), hi + margin.len(), format!("{margin}{head}"), base.clone()));
                                    spans.push((left.len(), hi, format!("{margin}{head}"), base.clone()));
                                    spans.push((lo, hi + margin.len(), head.clone(), base.clone()));
                                }
                                if outside {
                                    let first_end = lo + first.len();
                                    let second_start = first_end + gap.len();
                                    // 前後の独立段落も含めた全連続区間（4 ブロックなら計10区間）。
                                    for end in ["前".len(), first_end, hi, text.len()] {
                                        spans.push((0, end, String::new(), String::new()));
                                    }
                                    for start in [lo, second_start] {
                                        spans.push((start, text.len(), pad.clone(), pad.clone()));
                                    }
                                    spans.push((text.len() - "後".len(), text.len(), String::new(), String::new()));
                                }
                                let parsed = super::super::parse(&text);
                                let projected = parts(&text, &parsed.blocks);
                                let cut = text.find("先頭").unwrap() + "先".len();
                                for span in [lo..cut, cut..hi] {
                                    assert!(placement(&text, span.clone(), &projected).is_none(), "{text:?} {span:?}");
                                }
                                for (a, z, prefix, next) in spans {
                                    selections += 1;
                                    let tail = if z == hi + margin.len() && (outside || a != 0 || !parent.is_empty()) {
                                        margin
                                    } else {
                                        ""
                                    };
                                    for (kind, raw) in [("sheet", "新"), ("html", "<td>新</td>"), ("plain", "字")] {
                                        let expected = if kind == "plain" {
                                            "字".into()
                                        } else {
                                            format!("{prefix}| 新 |{nl}{next}| --- |{tail}")
                                        };
                                        let got = source_edit(&text, a, z, &classify(formats(kind, raw)));
                                        if got.is_none()
                                            && outside
                                            && a == 0
                                            && z == lo + first.len()
                                            && !parent.is_empty()
                                            && kind != "plain"
                                        {
                                            // リストの印まで消すと選択外の2つ目の本文が親から外れる。
                                            // 候補を独立に解析し、選択外の親の印が失われた場合だけ拒否を認める。
                                            let new = format!("{expected}{}", &text[z..]);
                                            let doc = super::super::parse(&new);
                                            let result = parts(&new, &doc.blocks);
                                            let old = &projected[2];
                                            assert!(
                                                result.get(1).is_none_or(|p| p.parents.len() != old.parents.len()
                                                    || p.parents
                                                        .iter()
                                                        .zip(&old.parents)
                                                        .any(|(&q, &r)| new.as_bytes()[q] != text.as_bytes()[r])
                                                    || !p.same_kind(old)),
                                                "{text:?} {new:?}"
                                            );
                                            rejected += 1;
                                            continue;
                                        }
                                        if got == Some((a..z, expected.clone())) && kind != "plain" {
                                            let new = format!("{}{expected}{}", &text[..a], &text[z..]);
                                            let at = a + prefix.len();
                                            let doc = super::super::parse(&new);
                                            let result = parts(&new, &doc.blocks);
                                            let table = result
                                                .iter()
                                                .find(|p| p.start == at && matches!(p.kind(), Some(BlockKind::Table { .. })))
                                                .expect(&new);
                                            let depth = if a < lo && a == 0 && outside || z > hi + margin.len() {
                                                0
                                            } else {
                                                parent.split_whitespace().filter(|s| matches!(*s, ">" | "-" | "1." | "2.")).count()
                                                    + usize::from(a > lo && !inner.is_empty())
                                            };
                                            assert_eq!(table.parents.len(), depth, "{text:?} {new:?}");
                                        } else if got != Some((a..z, expected.clone())) {
                                            errors
                                                .entry((parent, k, kind))
                                                .or_insert_with(|| format!("{text:?} {a}..{z} {expected:?} {got:?}"));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        assert_eq!((docs, selections), (2592, 20736));
        eprintln!("{docs} 文書 {selections} 選択 {rejected} 拒否");
        assert!(
            errors.is_empty(),
            "{} 種 {:?}",
            errors.len(),
            errors.iter().take(12).collect::<Vec<_>>()
        );
    }

    #[test]
    fn review18_quote() {
        for end in ["\n", "\n\n後"] {
            for rule in ["***", "---"] {
                let quote = format!("> 本文\n>\n> {rule}");
                example(&format!("前\n\n{quote}{end}"), &quote, "> | 新 |\n> | --- |");
            }
        }
    }

    #[test]
    fn review18_list() {
        example("前\n\n- A\n- B\n- C\n\n後", "- A\n- B\n- C", "| 新 |\n| --- |");
    }

    #[test]
    fn review18_task() {
        example("- [x] **済**\n- [ ] 次", "- [x] **済**", "- | 新 |\n  | --- |");
    }

    #[test]
    fn review18_html() {
        for tag in ["p", "div", "li", "h2"] {
            for wrapper in ["div", "li"] {
                for gap in [" ", "\n\t ", " \r\n <!--注--> \t"] {
                    for (body, want) in [
                        ("", ""),
                        ("A   B", "A B"),
                        ("A\t <b>B</b>  C", "A B C"),
                        ("　", "　"),
                        ("<br>", "\n"),
                        ("A  <br>  B", "A\nB"),
                    ] {
                        let html = format!("<td><{wrapper}>{gap}<{tag}>{gap}{body}{gap}</{tag}>{gap}</{wrapper}></td>");
                        assert_eq!(read_html(&html).0.unwrap()[0][0], want, "{html}");
                    }
                }
            }
        }
    }

    #[test]
    fn review17_shared() {
        for (head, marker) in [("", "- "), ("- 親\n", "  - "), ("", "> - ")] {
            // 小さい入力で共有を先に確認し、複製が復活しても大量に確保しない。
            for n in [32, 10_000, 30_000] {
                let src = format!("{head}{}", format!("{marker}本文\n").repeat(n));
                let timer = std::time::Instant::now();
                let leaves = ops::collect_leaves(&super::super::parse(&src).blocks, &|_| true);
                let list = &leaves[leaves.len() - n..];
                let ranges = &list[0].item.as_ref().unwrap().items;
                assert_eq!(ranges.len(), n);
                assert!(list.iter().all(|l| l.item.as_ref().unwrap().items.as_ptr() == ranges.as_ptr()));
                drop(leaves);
                let a = src.rfind("本文").unwrap();
                for (kind, raw) in [("sheet", "新"), ("html", "<td>新</td>"), ("plain", "文字")] {
                    for start in [0, a] {
                        let (_, out) = source_edit(&src, start, src.len(), &classify(formats(kind, raw))).unwrap();
                        assert!(!out.contains("本文"));
                        assert!(out.contains(if kind == "plain" { "文字" } else { "| 新 |" }));
                    }
                }
                eprintln!("{marker:?} {n} 項目、全選択と部分選択の合計 {:?}", timer.elapsed());
            }
        }
    }

    #[test]
    fn review17_parent_lines() {
        for (text, want) in [
            (">\n> **本文**\n>\n", ">\n> | 新 |\n> | --- |\n>\n"),
            ("- \n  **本文**\n", "- \n  | 新 |\n  | --- |\n"),
            ("> -\n>   ***\n>\n>   本文\n>\n", "> -\n>   | 新 |\n>   | --- |\n>\n"),
            ("> 前 >\n>\n> ***\n>\n", "> | 新 |\n> | --- |\n>\n"),
        ] {
            for nl in ["\n", "\r\n"] {
                let text = text.replace('\n', nl);
                let (_, out) = source_edit(&text, 0, text.len(), &classify(formats("sheet", "新"))).expect(&text);
                assert_eq!(out, want.replace('\n', nl), "{text:?}");
            }
        }
    }

    #[test]
    fn review17_partial_inline() {
        for body in [
            "**太字**",
            "*斜体*",
            "[資料](url)",
            "![図](img)",
            "`code`",
            "~~取消~~",
            "<b>字</b>",
            r"\[例",
            "$x$",
        ] {
            let text = format!("前\n\n> - {body}\n\n後");
            let start = text.find(body).unwrap();
            let (span, out) = source_edit(&text, start, start + body.len(), &classify(formats("sheet", "新"))).expect(&text);
            assert_eq!(
                format!("{}{out}{}", &text[..span.start], &text[span.end..]),
                "前\n\n> - | 新 |\n>   | --- |\n\n後",
                "{text:?}"
            );
        }
    }

    #[test]
    fn review17_inline() {
        for (parent, cont) in [("", ""), ("> ", "> "), ("- ", "  "), ("> - ", ">   ")] {
            for mark in ["- ", "12. ", "- [x] ", "- [ ] "] {
                let item = mark.split_once('[').map_or(mark, |p| p.0);
                for body in [
                    "**太字**",
                    "*斜体*",
                    "[資料](url)",
                    "![図](img)",
                    "`code`",
                    "~~取消~~",
                    "<b>字</b>",
                    r"\[例",
                    "$x$",
                ] {
                    for nl in ["\n", "\r\n"] {
                        for gap in ["", nl] {
                            let text = format!("{gap}{parent}{mark}{body}{nl}{gap}");
                            let want = format!("{gap}{parent}{item}| 新 |{nl}{cont}{}| --- |{nl}{gap}", " ".repeat(item.len()));
                            let (_, out) = source_edit(&text, 0, text.len(), &classify(formats("sheet", "新"))).expect(&text);
                            assert_eq!(out, want, "{text:?}");
                        }
                    }
                }
            }
        }
    }

    fn check_parent(body: &str, indent: usize) {
        for (parent, cont) in [("", ""), ("> ", "> "), ("- ", "  "), ("> - ", ">   "), ("- > ", "  > ")] {
            for nl in ["\n", "\r\n"] {
                let pad = " ".repeat(indent);
                let text = format!("{nl}{pad}{parent}{}{nl}{nl}", body.replace('\n', &format!("{nl}{pad}{cont}")));
                let want = format!("{nl}{pad}{parent}| 新 |{nl}{pad}{cont}| --- |{nl}{nl}");
                let (_, out) = source_edit(&text, 0, text.len(), &classify(formats("html", "<td>新</td>"))).expect(&text);
                assert_eq!(out, want, "{text:?}");
            }
        }
    }

    #[test]
    fn review17_many_blocks() {
        for n in 0..=3 {
            for first in ["***", "本文", "# 見出し", "~~~\nx\n~~~", "A|B\n---|---"] {
                for last in ["段落", "***", "# 末", "~~~\ny\n~~~", "C|D\n---|---"] {
                    check_parent(&format!("{first}\n\n{last}"), n);
                }
            }
        }
    }

    #[test]
    fn review17_indent() {
        for n in [2, 1, 3, 0] {
            for body in ["本文", "# 見出し", "***", "~~~\nx\n~~~", "A|B\n---|---"] {
                check_parent(body, n);
            }
        }
    }

    #[test]
    fn review17_nested_html() {
        for outer in ["div", "li"] {
            for inner in ["p", "li", "div"] {
                for gap in ["\n  ", "\r\n\t", " ", " <!-- 注 -->\n", ""] {
                    for (mid, want) in [
                        ("", "A\nB"),
                        ("<br>", "A\nB"),
                        ("<p></p>", "A\nB"),
                        ("<p>　</p>", "A\n　\nB"),
                        ("<p><br></p>", "A\n\nB"),
                    ] {
                        let html = format!("<td><{outer}>{gap}<{inner}>A</{inner}>{gap}{mid}{gap}<{inner}>B</{inner}>{gap}</{outer}></td>");
                        assert_eq!(read_html(&html).0.unwrap()[0][0], want, "{html}");
                    }
                }
            }
        }
    }

    #[test]
    fn review16_outer_padding() {
        for (marker, cont) in [
            ("", ""),
            ("- ", "  "),
            ("> ", "> "),
            ("> - ", ">   "),
            ("- > ", "  > "),
            ("- - ", "    "),
        ] {
            for (open, close) in [("", ""), ("|", ""), ("", "|"), ("|", "|")] {
                for nl in ["\n", "\r\n"] {
                    let head = format!("{marker}{open}H | I | J{close}{nl}{cont}{open}---|---|---{close}{nl}");
                    let body = format!("{cont}{open}  A  |  B  |  C  {close}");
                    let src = format!("{head}{body}{nl}{cont}{open}x | y | z{close}{nl}");
                    for ch in ['A', 'B', 'C'] {
                        let pos = src.find(ch).unwrap();
                        for a in pos - 2..=pos + 3 {
                            for (kind, raw) in [("plain", "字"), ("sheet", "字"), ("html", "<td>字</td>")] {
                                let (span, out) = source_edit(&src, a, a, &classify(formats(kind, raw))).unwrap();
                                let got = format!("{}{out}{}", &src[..span.start], &src[span.end..]);
                                let mut want = src.clone();
                                if kind == "plain" {
                                    want.insert_str(a.clamp(pos, pos + 1), "字");
                                } else {
                                    want.replace_range(pos..pos + 1, "字");
                                }
                                assert_eq!(got, want, "{src:?} {ch} {a} {kind}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn review16_header_and_continuation() {
        for (before, prefix) in [
            ("", ""),
            ("", "> "),
            ("- 項目\n\n", "  "),
            ("> - 項目\n>\n", ">   "),
            ("- > 項目\n  >\n", "  > "),
        ] {
            let text = format!("{before}{prefix}  H | I  \n{prefix}---|---\n{prefix}  A | B  ");
            for (field, off) in [("H", -2), ("I", 3), ("A", -2), ("B", 3)] {
                let at = text.find(field).unwrap().checked_add_signed(off).unwrap();
                let (span, out) = source_edit(&text, at, at, &classify(formats("sheet", "新"))).unwrap();
                assert_eq!(
                    format!("{}{out}{}", &text[..span.start], &text[span.end..]),
                    text.replace(field, "新"),
                    "{text:?} {field}"
                );
            }
        }
    }

    #[test]
    fn review16_parent() {
        for (marker, cont) in [
            ("> ", "> "),
            ("- ", "  "),
            ("12. ", "    "),
            ("> - ", ">   "),
            ("- > ", "  > "),
            ("- - ", "    "),
        ] {
            for nl in ["\n", "\r\n"] {
                for body in ["本文", "~~~\nx\n~~~", "| H |\n|---|\n| x |"] {
                    for margin in ["", "\n\n"] {
                        for end in ["", "\n", "\n\n"] {
                            let head = margin.replace('\n', nl);
                            let tail = end.replace('\n', nl);
                            let text = format!("{head}{marker}{}{tail}", body.replace('\n', &format!("{nl}{cont}")));
                            for (kind, raw, md) in [
                                ("sheet", "新", "| 新 |\n| --- |"),
                                ("html", "<td>新</td>", "| 新 |\n| --- |"),
                                ("own", "", "A|B\n---|---\nx|y"),
                                ("plain", "文字", "文字"),
                            ] {
                                let (_, out) = source_edit(&text, 0, text.len(), &classify(formats(kind, raw))).unwrap();
                                let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
                                let want = if kind == "plain" {
                                    md.into()
                                } else {
                                    format!("{head}{marker}{}{tail}", md.replace('\n', &format!("{nl}{cont}")))
                                };
                                assert_eq!(out, want, "{text:?} {kind}");
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn review16_html_padding() {
        assert_eq!(read_html("<td><br><p>A</p><br></td>").0.unwrap()[0][0], "\nA\n");
        assert_eq!(read_html("<td> \t </td>").0.unwrap()[0][0], " \t ");
        for tag in ["p", "div", "li"] {
            for gap in ["\n  ", " ", "\t", "\r\n\t", " <!-- 注 -->\n"] {
                for (mid, want) in [("", "A\nB"), ("<p></p>", "A\nB"), ("<br>", "A\nB")] {
                    let html = format!("<td>{gap}<{tag}>A</{tag}>{gap}{mid}{gap}<{tag}>B</{tag}>{gap}</td>");
                    assert_eq!(read_html(&html).0.unwrap()[0][0], want, "{html}");
                }
            }
        }
    }

    #[test]
    fn review16_html_wide() {
        for (body, v) in [("　", "　"), ("　　", "　　"), ("&#x3000;", "　"), ("&nbsp;", "\u{a0}")] {
            for gap in ["", "\n\t"] {
                let html = format!("<td><p>A</p>{gap}<p>{body}</p>{gap}<p>B</p></td>");
                assert_eq!(read_html(&html).0.unwrap()[0][0], format!("A\n{v}\nB"), "{html}");
            }
        }
    }

    #[test]
    fn review15_spans() {
        for n in 2..=5 {
            let html = format!("<table><tr><th title='x > y' COLSPAN = '{n}' rowspan=2>A</th><td>B</td></tr><tr><td>C</td></tr></table>");
            assert_eq!(
                decide(&classify(formats("html", &html)), Code),
                Action::Text(format!("A{}B\n{}C", "\t".repeat(n), "\t".repeat(n)))
            );
        }
        for (html, want) in [
            ("<tr><td colspan=2>A</td><td>B</td></tr>", "A\t\tB"),
            ("<tr><td>A</td><td rowspan=2>B</td></tr><tr><td>C</td></tr>", "A\tB\nC\t"),
            ("<tr><td rowspan=2>A</td></tr><tr></tr>", "A\n"),
            (
                "<thead><tr><th rowspan=0>A</th></tr></thead><tbody><tr><td>B</td></tr></tbody>",
                "A\nB",
            ),
            (
                "<tr><td title='colspan=3' colspan=2><p>A</p><p>B</p></td><td>C</td></tr>",
                "\"A\nB\"\t\tC",
            ),
        ] {
            assert_eq!(decide(&classify(formats("html", html)), Code), Action::Text(want.into()));
        }
    }

    #[test]
    fn review15_paragraphs() {
        for tag in ["p", "div", "li"] {
            for (mid, want) in [
                ("", "A\nB"),
                ("<br>", "A\nB"),
                ("<p></p>", "A\nB"),
                ("<p><br></p>", "A\n\nB"),
                ("<br><br>", "A\n\nB"),
            ] {
                let html = format!("<td><{tag}>A</{tag}>{mid}<{tag}>B</{tag}></td>");
                assert_eq!(read_html(&html).0.unwrap()[0][0], want, "{html}");
            }
        }
    }

    #[test]
    fn review15_table_parent() {
        for (marker, cont) in [("- ", "  "), ("12. ", "    "), ("> ", "> "), ("> - ", ">   "), ("- - ", "    ")] {
            for nl in ["\n", "\r\n"] {
                let left = format!("前{nl}{nl}");
                let right = format!("{nl}{nl}後");
                let body = format!("{marker}| H |{nl}{cont}|---|{nl}{cont}| 古 |");
                let text = format!("{left}{body}{right}");
                for a in [left.len() - nl.len(), left.len(), left.len() + marker.len()] {
                    for b in [left.len() + body.len(), text.len() - "後".len()] {
                        for (kind, raw, expected) in [
                            ("sheet", "新", "| 新 |\n| --- |"),
                            ("html", "<td>新</td>", "| 新 |\n| --- |"),
                            ("own", "", "A|B\n---|---\nx|y"),
                            ("plain", "文字", "文字"),
                        ] {
                            let (span, out) = source_edit(&text, a, b, &classify(formats(kind, raw))).unwrap();
                            let got = format!("{}{out}{}", &text[..span.start], &text[span.end..]);
                            let want = if kind == "plain" {
                                format!("{}文字{}", &text[..a], &text[b..])
                            } else {
                                format!("{left}{marker}{}{right}", expected.replace('\n', &format!("{nl}{cont}")))
                            };
                            assert_eq!(got, want, "{text:?} {a}..{b}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn review15_table_continuation() {
        for (head, cont) in [
            ("- 項目\n\n", "  "),
            ("10. 項目\n\n", "    "),
            ("> - 項目\n>\n", ">   "),
            ("- > 段落\n  >\n", "  > "),
        ] {
            for nl in ["\n", "\r\n"] {
                let left = head.replace('\n', nl);
                let right = format!("{nl}{}{nl}{cont}補足", cont.trim_end());
                let body = format!("{cont}| A | B |{nl}{cont}| --- | --- |{nl}{cont}| 1 | 2 |");
                let src = format!("{left}{body}{right}");
                for a in [left.len(), left.len() - nl.len()] {
                    for b in [left.len() + body.len(), src.len() - cont.len() - "補足".len()] {
                        let (span, out) = source_edit(&src, a, b, &classify(formats("sheet", "新\t表"))).unwrap();
                        assert_eq!(
                            format!("{}{out}{}", &src[..span.start], &src[span.end..]),
                            format!("{left}{cont}| 新 | 表 |{nl}{cont}| --- | --- |{right}")
                        );
                    }
                }
            }
        }
        let src = "> - | H |\n>   |---|\n>   | 古 |";
        assert_eq!(
            source_edit(src, 0, src.len(), &classify(formats("sheet", "新"))).unwrap().1,
            "> - | 新 |\n>   | --- |"
        );
    }

    #[test]
    fn source_matrix() {
        // 期待値の元は、入力の種類、文字表現、各セルの値。実装の分類・決定は使わない。
        for (kind, raw, literal, rows) in [
            ("own", "", "A\tB\nx\ty", vec![vec!["A", "B"], vec!["x", "y"]]),
            ("sheet", "a\tb\n1\t2", "a\tb\n1\t2", vec![vec!["a", "b"], vec!["1", "2"]]),
            ("sheet", "a\nb", "a\nb", vec![vec!["a"], vec!["b"]]),
            ("sheet", "\"\"", "\"\"", vec![vec![""]]),
            ("sheet", "\"a\nb\"", "\"a\nb\"", vec![vec!["a<br>b"]]),
            ("sheet", "\"a\"\"b\"", "\"a\"\"b\"", vec![vec!["a\"b"]]),
            ("html", " <!--x--> <td>\"\"</td>", "\"\"\"\"\"\"", vec![vec!["\"\""]]),
            ("html", "<td></td>", "", vec![vec![""]]),
            ("html", "<td>a<br>b</td>", "\"a\nb\"", vec![vec!["a<br>b"]]),
            ("html", "<p>前</p><table><tr><td>A</td></tr></table>後", "前\nA\n後", vec![]),
            ("html", "<p>本文</p>", "本文", vec![]),
            ("plain", "\"\"", "\"\"", vec![]),
            ("plain", "\"a\"", "\"a\"", vec![]),
            ("plain", "a\tb", "a\tb", vec![]),
            ("plain", "\tcode", "\tcode", vec![]),
            ("plain", "{\"a\":\"\"}", "{\"a\":\"\"}", vec![]),
            ("plain", "let x = \"\";", "let x = \"\";", vec![]),
        ] {
            let content = classify(formats(kind, raw));
            for nl in ["\n", "\r\n"] {
                for (head, prefix) in [
                    ("前\n\n", ""),
                    ("- 前\n\n", "  "),
                    ("> 前\n>\n", "> "),
                    ("> - 前\n>\n", ">   "),
                    ("- 親\n  - 子\n\n", "    "),
                ] {
                    let head = head.replace('\n', nl);
                    let gap = format!("{nl}{}{nl}", prefix.trim_end());
                    let tail = format!("{gap}{prefix}後");
                    let lines = |s: &str| format!("{prefix}{}", s.replace('\n', &format!("{nl}{prefix}")));
                    let mut table = Vec::new();
                    for (i, row) in rows.iter().enumerate() {
                        table.push(format!(
                            "| {} |",
                            row.iter()
                                .map(|s| if s.is_empty() { " " } else { s })
                                .collect::<Vec<_>>()
                                .join(" | ")
                        ));
                        if i == 0 {
                            table.push(format!("|{}", " --- |".repeat(row.len())));
                        }
                    }
                    let md = if kind == "own" {
                        "A|B\n---|---\nx|y".into()
                    } else {
                        table.join("\n")
                    };
                    for block in ["~~~\nold\n~~~", "    old", "old"] {
                        let body = lines(block);
                        let text = format!("{head}{body}{tail}");
                        let mid = text.find("old").unwrap() + 1;
                        for (a, b, dest) in [
                            (head.len(), head.len() + body.len(), Whole),
                            (head.len() + prefix.len(), head.len() + body.len(), Whole),
                            (mid, mid + 1, if block == "old" { Insert } else { Code }),
                        ] {
                            let (span, out) = source_edit(&text, a, b, &content).unwrap_or_else(|| panic!("{kind} {text:?} {a}..{b}"));
                            let got = format!("{}{out}{}", &text[..span.start], &text[span.end..]);
                            if dest == Whole && !rows.is_empty() {
                                assert_eq!(got, format!("{head}{}{tail}", lines(&md)), "{kind} {text:?}");
                            } else if rows.is_empty() || dest == Code {
                                assert_eq!(got, format!("{}{literal}{}", &text[..a], &text[b..]), "{kind} {text:?}");
                            } else {
                                assert_eq!(
                                    got,
                                    format!("{}{gap}{}{gap}{prefix}{}", &text[..a], lines(&md), &text[b..]),
                                    "{kind} {text:?}"
                                );
                            }
                        }
                    }
                    let text = format!("{head}{}{tail}", lines("| h | k |\n| --- | --- |\n| old | keep |\n| z | end |"));
                    let a = text.find("old").unwrap();
                    let (span, out) = source_edit(&text, a, a + 3, &content).unwrap_or_else(|| panic!("{kind} {text:?}"));
                    let got = format!("{}{out}{}", &text[..span.start], &text[span.end..]);
                    let mut expect = rows.clone();
                    if kind == "plain" && raw == "a\tb" {
                        expect = vec![vec!["a", "b"]];
                    }
                    let body = literal.replace('\n', "<br>");
                    let mut data = [["old", "keep"], ["z", "end"]];
                    if expect.is_empty() {
                        data[0][0] = &body;
                    }
                    for (r, row) in expect.iter().enumerate() {
                        for (c, v) in row.iter().enumerate() {
                            data[r][c] = v;
                        }
                    }
                    let want = format!(
                        "| h | k |\n| --- | --- |\n| {} | {} |\n| {} | {} |",
                        data[0][0], data[0][1], data[1][0], data[1][1]
                    );
                    assert_eq!(got, format!("{head}{}{tail}", lines(&want)), "{kind} {raw:?} {text:?}");
                }
            }
        }
    }
}
