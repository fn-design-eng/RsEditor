//! ツリーでの編集 (値・キーの書き換え、要素の追加・削除・並べ替え)。
//!
//! 編集は原文の一部の置き換え (`Splice`) として作る。置き換えるのはその値・キーの所だけで、
//! 周りの書式やコメントはそのまま残す。本文への反映 (と Ctrl+Z の履歴) は呼ぶ側で行う。

use std::ops::Range;

use super::parse::{self, decode_str, key_units, JsonDoc, Kind, Opts, NONE};

/// 原文の `range` を `text` に置き換える。`caret` は置き換えた後の本文のバイト位置 (カーソルを置く所)
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Splice {
    pub range: Range<usize>,
    pub text: String,
    pub caret: usize,
    /// 当てた後、カーソルの所の値で開く入力欄 (足した要素のキー・値)
    pub then: Option<Field>,
}

impl Splice {
    /// `src` に当てた後の本文
    pub fn apply_to(&self, src: &str) -> String {
        let mut s = String::with_capacity(src.len() - self.range.len() + self.text.len());
        s.push_str(&src[..self.range.start]);
        s.push_str(&self.text);
        s.push_str(&src[self.range.end..]);
        s
    }
}

/// 書き換えるもの
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Value,
    Key,
}

/// 入力欄の最初の中身と、エスケープのまま編集するか (キーだけ)
/// (改行などの制御文字や、対になっていないサロゲートを含むキーは、1 行の欄で崩さないよう `\n` の形のまま出す)
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Start {
    pub text: String,
    pub raw: bool,
}

/// 文字列の原文 (両端の `"` を含む) を入力欄の中身にする
fn start_of_str(raw: &str) -> Start {
    let inner = &raw[1..raw.len() - 1];
    let lone = String::from_utf16(&key_units(raw)).is_err();
    let s = decode_str(raw);
    if lone || s.chars().any(|c| c.is_control()) {
        Start { text: inner.to_string(), raw: true }
    } else {
        Start { text: s, raw: false }
    }
}

/// 入力欄の最初の中身。書き換えられない (キーの無い値のキー・オブジェクト・配列の値) なら `None`
pub fn start(doc: &JsonDoc, src: &str, n: u32, f: Field) -> Option<Start> {
    let node = &doc.nodes[n as usize];
    match f {
        Field::Key => node.key_span().map(|k| start_of_str(&src[k])),
        Field::Value => match node.kind {
            Kind::Object | Kind::Array => None,
            Kind::String => {
                // そのまま出して確定し直しても同じ文字列に戻るなら、引用符なしで出す (改行・タブは欄の中でそのまま)。
                // 数値・true などに読める文字列、「"」で囲まれた文字列、改行・タブのほかの制御文字や
                // 対になっていないサロゲートを含む文字列は、原文 (引用符付き) で出す
                let raw = &src[node.span()];
                let lone = String::from_utf16(&key_units(raw)).is_err();
                let s = decode_str(raw);
                let odd = lone || s.chars().any(|c| c.is_control() && c != '\n' && c != '\t');
                let plain = !odd && value_from_input(&s).is_ok_and(|t| t == encode_str(&s));
                Some(Start { text: if plain { s } else { raw.to_string() }, raw: false })
            }
            _ => Some(Start { text: src[node.span()].to_string(), raw: false }),
        },
    }
}

/// 文字を JSON の文字列にする (`"`・`\`・制御文字をエスケープする。他の文字はそのまま)
pub fn encode_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// 入力欄の中身から、文字列の原文 (両端の `"` を含む) を作る
fn str_from_input(input: &str, raw: bool) -> Result<String, String> {
    if !raw {
        return Ok(encode_str(input));
    }
    let s = format!("\"{input}\"");
    match parse::parse(&s, Opts::default()) {
        Ok(d) if d.nodes.len() == 1 && d.nodes[0].kind == Kind::String => Ok(s),
        _ => Err("エスケープの書き方が正しくありません (\\n・\\t・\\\"・\\\\・\\uXXXX が使えます)".into()),
    }
}

/// 値・キーを、入力欄の中身 `input` に書き換える。変わらないなら `Ok(None)`
///
/// - キー: 打った文字をそのまま文字列にする (`raw` ならエスケープの形のまま読む)
/// - 値: `value_from_input` (元の値の種類によらない)
pub fn rewrite(doc: &JsonDoc, src: &str, n: u32, f: Field, input: &str, raw: bool) -> Result<Option<Splice>, String> {
    let node = &doc.nodes[n as usize];
    let (range, text) = match f {
        Field::Key => {
            let k = node.key_span().ok_or("キーがありません")?;
            (k, str_from_input(input, raw)?)
        }
        Field::Value => match node.kind {
            Kind::Object | Kind::Array => return Err("オブジェクト・配列はまとめて書き換えられません".into()),
            _ => (node.span(), value_from_input(input)?),
        },
    };
    if src[range.clone()] == text {
        return Ok(None);
    }
    let caret = match f {
        Field::Key => range.start,
        // メンバーなら、キーの先頭 (ツリーで同じ行を選び直すため)
        Field::Value => node.key_span().map_or(range.start, |k| k.start),
    };
    Ok(Some(Splice { range, text, caret, then: None }))
}

/// 要素の操作
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    /// 同じ親の、直後に足す
    AddAfter,
    /// オブジェクト・配列の最後に足す
    AddChild,
    Delete,
    MoveUp,
    MoveDown,
}

/// 要素の書き始め・終わり (メンバーならキーから値の終わりまで)
fn item(doc: &JsonDoc, n: u32) -> Range<usize> {
    doc.head(n)..doc.nodes[n as usize].end as usize
}

/// 同じ親の、前と後ろの要素
fn neighbors(doc: &JsonDoc, n: u32) -> (Option<u32>, Option<u32>) {
    let node = &doc.nodes[n as usize];
    let next = (node.next != NONE).then_some(node.next);
    if node.index == 0 || node.parent == NONE {
        return (None, next);
    }
    let prev = doc.children(node.parent).take_while(|&c| c != n).last();
    (prev, next)
}

/// 位置 `at` が行の書き始め (前が空白だけ) なら、その字下げ
fn line_indent(src: &str, at: usize) -> Option<&str> {
    let ls = src[..at].rfind('\n').map_or(0, |i| i + 1);
    let s = &src[ls..at];
    s.chars().all(|c| c == ' ' || c == '\t').then_some(s)
}

/// 位置 `at` の行の前の改行 (`\r\n` か `\n`)
fn eol_before(src: &str, at: usize) -> &'static str {
    match src[..at].rfind('\n') {
        Some(i) if i > 0 && src.as_bytes()[i - 1] == b'\r' => "\r\n",
        _ => "\n",
    }
}

/// 親 `parent` に足す要素の原文と、開く入力欄。オブジェクトなら、ほかと重ならないキーを付ける
fn new_item(doc: &JsonDoc, src: &str, parent: u32) -> (String, Field) {
    if doc.nodes[parent as usize].kind != Kind::Object {
        return ("null".into(), Field::Value);
    }
    let keys: Vec<String> = doc.children(parent).filter_map(|c| doc.nodes[c as usize].key_span()).map(|k| decode_str(&src[k])).collect();
    let mut name = "新しいキー".to_string();
    let mut i = 2;
    while keys.contains(&name) {
        name = format!("新しいキー{i}");
        i += 1;
    }
    (format!("{}: null", encode_str(&name)), Field::Key)
}

/// 要素 `n` を足す・消す・動かす。できない (根・端の要素を外へ動かすなど) なら `None`
pub fn op(doc: &JsonDoc, src: &str, n: u32, op: Op) -> Option<Splice> {
    let node = &doc.nodes[n as usize];
    match op {
        Op::AddAfter => {
            if node.parent == NONE {
                return None;
            }
            let (text, then) = new_item(doc, src, node.parent);
            let ItemComments { start: head, before, comma, end, line } = item_comments(doc, src, n);
            let e = node.end as usize;
            let after = comma.map_or(e, |c| c + 1);
            // 同じ行にほかの要素や開き括弧があっても、行末コメントの次の行に足す。
            let le = spaces_after(src, end);
            if line || (end > after && after_eol(src, le) > le) {
                let end = le;
                let ind = leading_spaces(src, head);
                let eol = &src[end..after_eol(src, end)];
                let sep = format!("{eol}{ind}");
                if comma.is_some() {
                    return Some(Splice { range: end..end, text: format!("{sep}{text},"), caret: end + sep.len(), then: Some(then) });
                }
                return Some(Splice { range: e..end, text: format!(",{}{sep}{text}", &src[e..end]), caret: end + 1 + sep.len(), then: Some(then) });
            }
            let indent = line_indent(src, head);
            // 同じ行に足すと「値, /* 説明 */ 新しい値」の説明が新しい値に付く。
            // 元の値に属するブロックだけを区切りの前に置き、末尾カンマも残す。
            if let Some(c) = comma.filter(|_| end > after && indent.is_none()) {
                let sep = format!("{}, ", &src[after..end]);
                return Some(Splice { range: c..end, caret: c + sep.len(), text: format!("{sep}{text},"), then: Some(then) });
            }
            let (at, suffix) = if comma.is_some() && (before > e || end > after) {
                (end, ",")
            } else {
                (before, "")
            };
            let sep = match indent {
                Some(ind) => format!("{}{ind}", eol_before(src, head)),
                None => " ".into(),
            };
            let sep = if suffix.is_empty() { format!(",{sep}") } else { sep };
            Some(Splice { range: at..at, caret: at + sep.len(), text: format!("{sep}{text}{suffix}"), then: Some(then) })
        }
        Op::AddChild => {
            if !node.kind.is_container() {
                return None;
            }
            if node.len == 0 {
                let (text, then) = new_item(doc, src, n);
                let at = node.start as usize + 1;
                return Some(Splice { range: at..at, text, caret: at, then: Some(then) });
            }
            let last = doc.children(n).last()?;
            self::op(doc, src, last, Op::AddAfter)
        }
        Op::Delete => {
            if node.parent == NONE {
                return None;
            }
            Some(delete(doc, src, n))
        }
        Op::MoveUp | Op::MoveDown => {
            let (prev, next) = neighbors(doc, n);
            let (a, b) = if op == Op::MoveUp { (prev?, n) } else { (n, next?) };
            move_items_with_comments(doc, src, a, b, op)
        }
    }
}

/// 要素の直前のブロックコメントの先頭、値の後ろのコメントの終端 (区切りの前と後)。
struct ItemComments {
    start: usize,
    before: usize,
    comma: Option<usize>,
    end: usize,
    line: bool,
}

/// 区切りの後で次の値まで同じ行に続くブロックは次の要素に、行末までなら前の要素に付ける。
/// 間に独立したコメントや空行があっても、値の直前のまとまりまで順に読み進める。
fn item_comments(doc: &JsonDoc, src: &str, n: u32) -> ItemComments {
    let r = item(doc, n);
    let node = &doc.nodes[n as usize];
    let mut at = neighbors(doc, n).0.and_then(|p| comma_after(src, item(doc, p).end))
        .unwrap_or(doc.nodes[node.parent as usize].start as usize) + 1;
    let mut start = r.start;
    while at < r.start {
        at = r.start - src[at..r.start].trim_start().len();
        if at == r.start {
            break;
        }
        let (tail, line) = inline_comments(src, at);
        if tail == at {
            break;
        }
        if !line && spaces_after(src, tail) == r.start {
            start = at;
            break;
        }
        at = tail;
    }
    let comma = comma_after(src, r.end);
    let (before, before_line) = inline_comments(src, r.end);
    let (end, line) = if let Some(c) = comma {
        let (tail, line) = inline_comments(src, c + 1);
        if !line && node.next != NONE && spaces_after(src, tail) == doc.head(node.next) {
            (c + 1, false)
        } else {
            (tail, line)
        }
    } else {
        (before, before_line)
    };
    ItemComments { start, before, comma, end, line }
}

/// 隣り合う要素とその説明を入れ替える。区切りの有無は位置に従い、
/// 行コメントの移動先に改行がなければ、元の改行を補う。
fn move_items_with_comments(doc: &JsonDoc, src: &str, a: u32, b: u32, op: Op) -> Option<Splice> {
    let mut left = item_comments(doc, src, a);
    let right = item_comments(doc, src, b);
    let last_comma = right.comma.is_some();
    // 末尾カンマがなければ、区切り直前の空白も区切りと一緒に扱う。
    // 改行してから書いた区切りは、両要素の間にそのまま残す。
    let c = left.comma?;
    let gap = &src[left.before..c];
    let separate = !last_comma && left.end == c + 1 && is_blank(gap) && gap.contains('\n');
    let padding = if !last_comma && is_blank(gap) && !gap.contains('\n') { gap } else { "" };
    if separate {
        left.end = left.before;
        left.comma = None;
        left.line = inline_comments(src, item(doc, a).end).1;
    }
    let mut mid = &src[left.end..right.start];
    // 次の行が説明付きの要素なら「値, /* 行末 */」の配置を往復時にも使う。
    let before_prefix = left.start < doc.head(a) && padding.is_empty();
    let part = |n, comments: ItemComments, needs_comma: bool, at_eol: bool| {
        let r = item(doc, n);
        let ItemComments { start, comma, end, line, .. } = comments;
        let mut text = src[start..end].to_owned();
        match (comma, needs_comma) {
            // ブロックコメントの後ろ、行コメントの手前に区切りを置く。
            // 「値, /* 説明 */ 次の値」になると、逆に動かすときに次の値の説明と読まれる。
            (None, true) => {
                let at = if at_eol && before_prefix { r.end } else { inline_blocks(src, r.end) };
                text.insert_str(at - start, &format!("{padding},"));
            }
            (Some(c), true) if !at_eol && !line && end > c + 1 => {
                text.remove(c - start);
                text.push(',');
            }
            (Some(c), false) => { text.replace_range(c - padding.len() - start..c + 1 - start, ""); }
            _ => {}
        }
        (start..end, text, r.start - start, line)
    };
    let at_eol = |i| src[spaces_after(src, i)..].starts_with(['\r', '\n']);
    let at_end = doc.nodes[b as usize].next == NONE;
    let (ra, mut ta, ca, la) = part(a, left, last_comma, at_end || at_eol(right.end));
    let keep_newline = !la || right.line || after_eol(src, right.end) != right.end || !is_blank(mid);
    let (rb, mut tb, cb, lb) = part(b, right, !separate, at_eol(ra.end) && keep_newline);
    let mut end = rb.end;
    // 行コメントに必要な改行は移動先に無ければ元の位置から移す。
    if lb && !at_eol(ra.end) {
        tb.push_str(&src[rb.end..after_eol(src, rb.end)]);
    }
    // 次の行に別のコメントがあれば、その行の境界は残す。
    if lb && !la && (separate || !at_eol(ra.end)) {
        let nl = after_eol(src, rb.end);
        if !src[spaces_after(src, nl)..].starts_with('/') {
            end = nl;
        }
    }
    if la && after_eol(src, rb.end) == rb.end {
        let nl = after_eol(src, ra.end);
        ta.push_str(&src[ra.end..nl]);
        if !keep_newline {
            mid = &src[nl..rb.start];
        }
    }
    let caret = ra.start + if op == Op::MoveUp { cb } else { tb.len() + mid.len() + ca };
    Some(Splice { range: ra.start..end, text: format!("{tb}{mid}{ta}"), caret, then: None })
}

/// 空白だけか
fn is_blank(s: &str) -> bool {
    s.chars().all(char::is_whitespace)
}

/// 位置 `at` から、空白とコメントを読み飛ばした所
fn skip_trivia(src: &str, mut at: usize) -> usize {
    let b = src.as_bytes();
    loop {
        while at < b.len() && (b[at] as char).is_ascii_whitespace() {
            at += 1;
        }
        if src[at..].starts_with("//") {
            at = src[at..].find('\n').map_or(src.len(), |i| at + i);
        } else if src[at..].starts_with("/*") {
            at = src[at + 2..].find("*/").map_or(src.len(), |i| at + 2 + i + 2);
        } else {
            return at;
        }
    }
}

/// 位置 `at` の後ろ (空白・コメントを除く) が `,` なら、その位置
fn comma_after(src: &str, at: usize) -> Option<usize> {
    let c = skip_trivia(src, at);
    (src.as_bytes().get(c) == Some(&b',')).then_some(c)
}

/// 位置 `at` から行末までが、空白と行コメント (`//`) だけなら、行の中身の終わり (改行の前) の位置
fn line_comment_rest(src: &str, at: usize) -> Option<usize> {
    let le = src[at..].find('\n').map_or(src.len(), |i| at + i);
    let le = if le > at && src.as_bytes()[le - 1] == b'\r' { le - 1 } else { le };
    let t = src[at..le].trim_start_matches([' ', '\t']);
    (t.is_empty() || t.starts_with("//")).then_some(le)
}

/// 位置 `at` の前の空白 (改行を含む) の始まり。`floor` より前には戻らない
/// 直前の行コメントを終わらせる改行は残す (消すと、後ろの本文がコメントに取り込まれる)
fn blank_before(src: &str, at: usize, floor: usize) -> usize {
    let t = src[floor..at].trim_end_matches(char::is_whitespace);
    let start = floor + t.len();
    match last_line_comment_eol(src, floor, at) {
        Some(nl) => start.max(nl + 1),
        None => start,
    }
}

/// `floor..at` (空白とコメントだけの所) にある、最後の行コメントを終わらせる改行 (`\n`) の位置
fn last_line_comment_eol(src: &str, floor: usize, at: usize) -> Option<usize> {
    let (mut i, mut found) = (floor, None);
    while i < at {
        if src[i..].starts_with("//") {
            let nl = src[i..].find('\n').map(|k| i + k).filter(|&k| k < at)?;
            found = Some(nl);
            i = nl + 1;
        } else if src[i..].starts_with("/*") {
            i = src[i + 2..].find("*/").map_or(at, |k| i + 2 + k + 2);
        } else {
            i += 1;
            while i < at && !src.is_char_boundary(i) {
                i += 1;
            }
        }
    }
    found
}

/// 行の途中の要素でも、その行の頭の空白を取る。
fn leading_spaces(src: &str, at: usize) -> &str {
    let start = src[..at].rfind('\n').map_or(0, |i| i + 1);
    &src[start..spaces_after(src, start)]
}

/// 同じ行から始まるコメントの終わりと、最後が行コメントかどうか。
/// ブロック内の改行や // は読み飛ばす。
fn inline_comments(src: &str, at: usize) -> (usize, bool) {
    let end = inline_blocks(src, at);
    let i = spaces_after(src, end);
    if src[i..].starts_with("//") {
        return (line_comment_rest(src, i).unwrap_or(i), true);
    }
    (end, false)
}

fn inline_blocks(src: &str, mut end: usize) -> usize {
    loop {
        let i = spaces_after(src, end);
        if src[i..].starts_with("/*") {
            let Some(k) = src[i + 2..].find("*/") else { return end };
            end = i + 4 + k;
        } else {
            return end;
        }
    }
}

/// 位置 `at` の後ろの、行の中の空白 (スペース・タブ) の終わり
fn spaces_after(src: &str, at: usize) -> usize {
    at + (src[at..].len() - src[at..].trim_start_matches([' ', '\t']).len())
}

/// 位置 `le` (行の中身の終わり) の改行の後ろ
fn after_eol(src: &str, le: usize) -> usize {
    if src[le..].starts_with("\r\n") {
        le + 2
    } else if src[le..].starts_with('\n') {
        le + 1
    } else {
        le
    }
}

/// 前の行コメントの改行を残した (`start` の前が改行) とき、消す要素の行の残りが空なら、その行の改行も消す
/// (残した改行と重なって、空行ができないように)
fn eat_eol_if_kept(src: &str, start: usize, end: usize, own_line: bool) -> usize {
    if own_line && src[..start].ends_with('\n') {
        if let Some(le) = line_comment_rest(src, end).filter(|&le| is_blank(&src[end..le])) {
            return after_eol(src, le);
        }
    }
    end
}

/// 要素 `n` を消す。区切りの `,` と、その要素だけの行は消すが、ほかの要素のコメントは残す。
/// その要素の行の行末コメントは、その要素の説明として一緒に消す
fn delete(doc: &JsonDoc, src: &str, n: u32) -> Splice {
    let node = &doc.nodes[n as usize];
    let ItemComments { start, before, comma, end, .. } = item_comments(doc, src, n);
    let (prev, next) = neighbors(doc, n);
    let h = if prev.is_none() && next.is_none() { doc.head(n) } else { start };
    let e = node.end as usize;
    let own_line = line_indent(src, h).is_some();
    let ls = h - line_indent(src, h).map_or(0, str::len);
    let mut cuts: Vec<Range<usize>> = Vec::new();
    // 消す値の直後のブロックコメントは、前後の値に付かないよう独立した行に残す。
    let mut blocks = Vec::new();
    if h < doc.head(n) {
        blocks.push(src[h..doc.head(n)].trim_end());
    }
    let mut keep_blocks = |at, tail| {
        if tail > at {
            let block = inline_blocks(src, at);
            if block > at {
                blocks.push(&src[at..block]);
            }
        }
    };
    let caret;
    match (prev, next) {
        // 後ろに要素がある: 要素と、後ろの `,` を消す
        (_, Some(nx)) => {
            let c = comma.unwrap_or(e);
            keep_blocks(e, before);
            keep_blocks(c + 1, end);
            let joined = is_blank(&src[before..c]);
            let end = spaces_after(src, end);
            match line_comment_rest(src, c + 1).filter(|_| own_line && joined) {
                // その要素だけの行: 行ごと (字下げ・行末コメント・改行も)
                Some(le) => cuts.push(ls..after_eol(src, le)),
                None => {
                    if joined {
                        cuts.push(h..end);
                    } else {
                        cuts.push(h..before);
                        cuts.push(c..end);
                    }
                }
            }
            caret = doc.head(nx);
        }
        // 最後の要素: 前の要素の後ろの `,` と、要素 (と前の空白) を消す
        (Some(pv), None) => {
            let pe = doc.nodes[pv as usize].end as usize;
            let c = comma_after(src, pe).unwrap_or(pe);
            cuts.push(if is_blank(&src[pe..c]) { pe..c + 1 } else { c..c + 1 });
            keep_blocks(e, before);
            let start = blank_before(src, h, c + 1);
            cuts.push(start..eat_eol_if_kept(src, start, before, own_line));
            if let Some(last) = comma {
                keep_blocks(last + 1, end);
                if end > last + 1 {
                    cuts.push(last + 1..end);
                }
            }
            caret = doc.head(pv);
        }
        // ただ 1 つの要素: 要素と、その後ろの `,` (あれば) を消す
        (None, None) => {
            let open = doc.nodes[node.parent as usize].start as usize + 1;
            // 値と末尾の `,` の間にコメントがあっても、`,` は消す (間のコメントは残す)
            let after = comma.map_or(e, |c| c + 1);
            keep_blocks(after, end);
            let start = blank_before(src, h, open);
            match comma.filter(|&c| !is_blank(&src[e..c])) {
                Some(c) => {
                    cuts.push(start..e);
                    cuts.push(c..end);
                }
                None => cuts.push(start..eat_eol_if_kept(src, start, end, own_line)),
            }
            caret = doc.head(node.parent);
        }
    }
    if !blocks.is_empty() && cuts[0].start == h && !own_line {
        cuts[0].start = src[..h].trim_end_matches([' ', '\t']).len();
    }
    let (a, b) = (cuts[0].start, cuts[cuts.len() - 1].end);
    let mut text = String::new();
    let mut at = a;
    for c in &cuts {
        text.push_str(&src[at..c.start]);
        at = c.end;
    }
    // カーソルは消した所の後ろなら、消した分だけ前へ
    let removed: usize = cuts.iter().filter(|c| c.end <= caret).map(|c| c.len()).sum();
    let mut caret = if caret >= b { caret - removed } else { caret.min(a) };
    if !blocks.is_empty() {
        let eol = src[h..].find('\n').map_or_else(|| eol_before(src, h), |i| eol_before(src, h + i + 1));
        let old_len = text.len();
        if !text.ends_with('\n') && !(text.is_empty() && src[..a].ends_with('\n')) {
            text.push_str(eol);
        }
        text.push_str(leading_spaces(src, h));
        text.push_str(blocks.concat().trim_start());
        if after_eol(src, b) == b {
            text.push_str(eol);
        }
        if caret >= a && next.is_some() {
            caret += text.len() - old_len;
        }
    }
    Splice { range: a..b, text, caret, then: None }
}

/// 値の入力欄の中身から、値の原文を作る
///
/// - 「"」で始まり「"」で終わる: JSON の文字列として読む (`"123"` で、数字のままの文字列。中の `"` は `\"`)
/// - 数値・true・false・null (と `[]`・`{}` などの JSON の値) として読める: その値
/// - ほか: 打った文字をそのまま文字列にする
fn value_from_input(input: &str) -> Result<String, String> {
    let t = input.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        return match parse::parse(t, Opts::default()) {
            Ok(d) if d.nodes.len() == 1 && d.nodes[0].kind == Kind::String => Ok(t.to_string()),
            _ => Err("「\"」で囲んだ文字列の書き方が正しくありません (中の「\"」は \\\" と書きます。\\n・\\t・\\\\・\\uXXXX も使えます)".into()),
        };
    }
    // 値の全体が入力のすべてのときだけ (先頭の BOM などを読み飛ばしたものは、文字として扱う)
    if !t.is_empty() && parse::parse(t, Opts::default()).is_ok_and(|d| d.nodes[0].start == 0 && d.nodes[0].end as usize == t.len()) {
        return Ok(t.to_string());
    }
    Ok(encode_str(input))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(s: &str) -> JsonDoc {
        parse::parse(s, Opts { lenient: true, ..Opts::default() }).unwrap()
    }

    /// 書き換えて、全文を返す (変わらなければ元のまま)
    fn run(s: &str, n: u32, f: Field, input: &str) -> Result<String, String> {
        let d = doc(s);
        let raw = start(&d, s, n, f).unwrap().raw;
        Ok(match rewrite(&d, s, n, f, input, raw)? {
            Some(sp) => sp.apply_to(s),
            None => s.to_string(),
        })
    }

    #[test]
    fn start_text() {
        let s = r#"{"a\"b": "x\ty", "n": 1.50, "m": "改行\n", "l": "\uD800", "o": {}}"#;
        let d = doc(s);
        let kids: Vec<u32> = d.children(0).collect();
        assert_eq!(start(&d, s, kids[0], Field::Key).unwrap(), Start { text: "a\"b".into(), raw: false });
        assert_eq!(start(&d, s, kids[0], Field::Value).unwrap(), Start { text: "x\ty".into(), raw: false }, "タブはそのまま");
        assert_eq!(start(&d, s, kids[1], Field::Value).unwrap(), Start { text: "1.50".into(), raw: false });
        assert_eq!(start(&d, s, kids[2], Field::Value).unwrap(), Start { text: "改行\n".into(), raw: false }, "改行もそのまま");
        assert_eq!(start(&d, s, kids[3], Field::Value).unwrap(), Start { text: "\"\\uD800\"".into(), raw: false });
        assert!(start(&d, s, kids[4], Field::Value).is_none(), "オブジェクトは書き換えない");
        assert!(start(&d, s, 0, Field::Key).is_none(), "根にキーは無い");
        // 確定し直すと別の種類になる文字列は、引用符付きで出す
        let s = r#"["abc", "123", "true", " null ", "\"q\"", "a\"b", "", "[]", "a\r\nb", "1\n"]"#;
        let d = doc(s);
        let texts: Vec<String> = d.children(0).map(|c| start(&d, s, c, Field::Value).unwrap().text).collect();
        assert_eq!(
            texts,
            ["abc", "\"123\"", "\"true\"", "\" null \"", "\"\\\"q\\\"\"", "a\"b", "", "\"[]\"", "\"a\\r\\nb\"", "\"1\\n\""]
        );
    }

    #[test]
    fn rewrite_values_and_keys() {
        let s = "{\n  \"a\": \"x\", // c\n  \"b\": 1\n}";
        assert_eq!(run(s, 1, Field::Value, "y \"q\" \\").unwrap(), "{\n  \"a\": \"y \\\"q\\\" \\\\\", // c\n  \"b\": 1\n}");
        assert_eq!(run(s, 1, Field::Key, "あ").unwrap(), "{\n  \"あ\": \"x\", // c\n  \"b\": 1\n}");
        assert_eq!(run(s, 2, Field::Value, " true ").unwrap(), "{\n  \"a\": \"x\", // c\n  \"b\": true\n}");
        assert_eq!(run(s, 2, Field::Value, "\"1\"").unwrap(), "{\n  \"a\": \"x\", // c\n  \"b\": \"1\"\n}", "引用符付きは文字列");
        assert_eq!(run(s, 2, Field::Value, "[]").unwrap(), "{\n  \"a\": \"x\", // c\n  \"b\": []\n}");
        // 数値・true/false/null に読めない文字は、元が数値でも文字列にする
        assert_eq!(run(s, 2, Field::Value, "True").unwrap(), "{\n  \"a\": \"x\", // c\n  \"b\": \"True\"\n}");
        assert_eq!(run(s, 2, Field::Value, "").unwrap(), "{\n  \"a\": \"x\", // c\n  \"b\": \"\"\n}");
        // 数字は、元が文字列でも数値にする
        assert_eq!(run(s, 1, Field::Value, "-2.5").unwrap(), "{\n  \"a\": -2.5, // c\n  \"b\": 1\n}");
        assert_eq!(run(s, 1, Field::Value, "null").unwrap(), "{\n  \"a\": null, // c\n  \"b\": 1\n}");
        // 「"」で囲めば、数字のままの文字列
        assert_eq!(run(s, 1, Field::Value, "\"7\"").unwrap(), "{\n  \"a\": \"7\", // c\n  \"b\": 1\n}");
        assert!(run(s, 1, Field::Value, "\"a\"b\"").unwrap_err().contains("囲んだ"));
        // 片側だけの「"」は、そのまま文字
        assert_eq!(run(s, 1, Field::Value, "\"a").unwrap(), "{\n  \"a\": \"\\\"a\", // c\n  \"b\": 1\n}");
        // 変わらなければ何もしない
        let d = doc(s);
        assert_eq!(rewrite(&d, s, 1, Field::Value, "x", false), Ok(None));
        // 置いたカーソルはメンバーのキーの先頭
        let sp = rewrite(&d, s, 2, Field::Value, "2", false).unwrap().unwrap();
        assert_eq!(&sp.apply_to(s)[sp.caret..sp.caret + 3], "\"b\"");
    }

    #[test]
    fn raw_strings_are_checked() {
        // 値: 欄の改行・タブは、文字列の \n・\t になる。「"」で囲めば JSON の文字列として読む
        let s = "[\"a\\nb\"]";
        assert_eq!(run(s, 1, Field::Value, "a\nc\td").unwrap(), "[\"a\\nc\\td\"]");
        assert_eq!(run(s, 1, Field::Value, "\"a\\nc\"").unwrap(), "[\"a\\nc\"]");
        assert!(run(s, 1, Field::Value, "\"a\\\"").unwrap_err().contains("囲んだ"));
        // キー: エスケープの形のまま読む
        let s = "{\"a\\nb\": 1}";
        assert_eq!(run(s, 1, Field::Key, "a\\nc").unwrap(), "{\"a\\nc\": 1}");
        assert!(run(s, 1, Field::Key, "a\"b").unwrap_err().contains("エスケープ"));
        assert!(run(s, 1, Field::Key, "a\\").unwrap_err().contains("エスケープ"));
    }

    /// 操作して、全文とカーソルの後ろを返す
    fn run_op(s: &str, n: u32, o: Op) -> Option<(String, String)> {
        let d = doc(s);
        let sp = op(&d, s, n, o)?;
        let out = sp.apply_to(s);
        let rest = out[sp.caret..].to_string();
        // 当てた後も JSON として読める
        parse::parse(&out, Opts { lenient: true, ..Opts::default() }).unwrap_or_else(|e| panic!("{out:?}: {e:?}"));
        Some((out, rest))
    }

    #[test]
    fn add_items() {
        let s = "{\n  \"a\": 1,\n  \"b\": [2, 3]\n}";
        // 行ごとに書いたオブジェクト: 改行と字下げを合わせる。キーはほかと重ならない名前
        let (out, rest) = run_op(s, 1, Op::AddAfter).unwrap();
        assert_eq!(out, "{\n  \"a\": 1,\n  \"新しいキー\": null,\n  \"b\": [2, 3]\n}");
        assert!(rest.starts_with("\"新しいキー\""));
        assert_eq!(op(&doc(s), s, 1, Op::AddAfter).unwrap().then, Some(Field::Key));
        // 1 行の配列: 「, 」で足す
        assert_eq!(run_op(s, 3, Op::AddAfter).unwrap().0, "{\n  \"a\": 1,\n  \"b\": [2, null, 3]\n}");
        assert_eq!(op(&doc(s), s, 3, Op::AddAfter).unwrap().then, Some(Field::Value));
        // 子を足す: 最後の後ろへ。根のオブジェクトでも
        assert_eq!(run_op(s, 2, Op::AddChild).unwrap().0, "{\n  \"a\": 1,\n  \"b\": [2, 3, null]\n}");
        assert_eq!(run_op(s, 0, Op::AddChild).unwrap().0, "{\n  \"a\": 1,\n  \"b\": [2, 3],\n  \"新しいキー\": null\n}");
        // 空のもの
        assert_eq!(run_op("{\"o\": {}}", 1, Op::AddChild).unwrap().0, "{\"o\": {\"新しいキー\": null}}");
        assert_eq!(run_op("[]", 0, Op::AddChild).unwrap().0, "[null]");
        // 重ならない名前
        assert_eq!(run_op("{\"新しいキー\": 1}", 1, Op::AddAfter).unwrap().0, "{\"新しいキー\": 1, \"新しいキー2\": null}");
        // CRLF の本文では CRLF で
        assert_eq!(run_op("[\r\n  1\r\n]", 1, Op::AddAfter).unwrap().0, "[\r\n  1,\r\n  null\r\n]");
        // 根の後ろ・値の子には足さない
        assert!(run_op("[1]", 0, Op::AddAfter).is_none());
        assert!(run_op("[1]", 1, Op::AddChild).is_none());
    }

    #[test]
    fn delete_items() {
        let s = "{\n  \"a\": 1,\n  \"b\": 2,\n  \"c\": 3\n}";
        let (out, rest) = run_op(s, 1, Op::Delete).unwrap();
        assert_eq!(out, "{\n  \"b\": 2,\n  \"c\": 3\n}");
        assert!(rest.starts_with("\"b\""), "後ろの要素を選ぶ");
        assert_eq!(run_op(s, 2, Op::Delete).unwrap().0, "{\n  \"a\": 1,\n  \"c\": 3\n}");
        let (out, rest) = run_op(s, 3, Op::Delete).unwrap();
        assert_eq!(out, "{\n  \"a\": 1,\n  \"b\": 2\n}");
        assert!(rest.starts_with("\"b\""), "最後なら前の要素を選ぶ");
        assert_eq!(run_op("[[1]]", 2, Op::Delete).unwrap().0, "[[]]");
        assert_eq!(run_op("[1, 2,]", 2, Op::Delete).unwrap().0, "[1,]");
        assert_eq!(run_op("[1,]", 1, Op::Delete).unwrap().0, "[]", "末尾の , ごと空にする");
        assert!(run_op("[1]", 0, Op::Delete).is_none(), "根は消さない");
        assert_eq!(run_op("[1, 2, 3]", 2, Op::Delete).unwrap().0, "[1, 3]");
        assert_eq!(run_op("[\n  1\n]", 1, Op::Delete).unwrap().0, "[\n]");
    }

    #[test]
    fn delete_keeps_other_comments() {
        // 次の要素の前のコメントは残す
        let s = "[\n  1,\n  // 2 の説明\n  2\n]";
        let (out, rest) = run_op(s, 1, Op::Delete).unwrap();
        assert_eq!(out, "[\n  // 2 の説明\n  2\n]");
        assert!(rest.starts_with('2'));
        // 前の要素の後ろのコメントは残す
        assert_eq!(run_op("[1 /* 1 の説明 */, 2]", 2, Op::Delete).unwrap().0, "[1 /* 1 の説明 */]");
        assert_eq!(run_op("[\n  1, // 1 の説明\n  2\n]", 2, Op::Delete).unwrap().0, "[\n  1 // 1 の説明\n]");
        assert_eq!(run_op("[1, /* 2 の説明 */ 2, 3]", 2, Op::Delete).unwrap().0, "[1,\n/* 2 の説明 */\n3]");
        // 消す要素の行の行末コメントは、一緒に消す
        assert_eq!(run_op("[\n  1, // 1 の説明\n  2\n]", 1, Op::Delete).unwrap().0, "[\n  2\n]");
        assert_eq!(run_op("[\n  1,\n  2 // 2 の説明\n]", 2, Op::Delete).unwrap().0, "[\n  1\n]");
        assert_eq!(run_op("[\r\n  1, // c\r\n  2\r\n]", 1, Op::Delete).unwrap().0, "[\r\n  2\r\n]");
        // ただ 1 つの要素: 括弧の中のコメントは残す
        assert_eq!(run_op("[ /* a */ 1 ]", 1, Op::Delete).unwrap().0, "[ /* a */ ]");
    }

    #[test]
    fn add_after_line_comment() {
        // 後ろの `,` に行末コメントが続くなら、その行の後ろに足す
        let s = "[\n  1, // 1 の説明\n  2\n]";
        let (out, rest) = run_op(s, 1, Op::AddAfter).unwrap();
        assert_eq!(out, "[\n  1, // 1 の説明\n  null,\n  2\n]");
        assert!(rest.starts_with("null"));
        let s = "[\r\n  1, // c\r\n  2\r\n]";
        assert_eq!(run_op(s, 1, Op::AddAfter).unwrap().0, "[\r\n  1, // c\r\n  null,\r\n  2\r\n]");
    }

    /// 解析し直した値を、「パス=値」の並びにする (コメントや空白によらない中身の比較用)
    fn flat(s: &str) -> Vec<String> {
        fn walk(d: &JsonDoc, src: &str, n: u32, path: &str, out: &mut Vec<String>) {
            let node = &d.nodes[n as usize];
            if node.kind.is_container() {
                out.push(format!("{path}:container"));
                for c in d.children(n) {
                    let key = match d.nodes[c as usize].key_span() {
                        Some(k) => decode_str(&src[k]),
                        None => d.nodes[c as usize].index.to_string(),
                    };
                    walk(d, src, c, &format!("{path}/{key}"), out);
                }
            } else {
                out.push(format!("{path}={}", &src[node.span()]));
            }
        }
        let d = doc(s);
        let mut out = Vec::new();
        walk(&d, s, 0, "", &mut out);
        out
    }

    #[test]
    fn delete_after_line_comment_keeps_the_newline() {
        // 最後の要素: 直前の行コメントを終わらせる改行を残す (後ろの b がコメントに取り込まれない)
        let s = "{\"a\":[1, // note\n 2], \"b\":[3\n]}";
        let (out, _) = run_op(s, 3, Op::Delete).unwrap();
        assert_eq!(flat(&out), flat("{\"a\":[1],\"b\":[3]}"), "{out:?}");
        assert!(out.contains("// note\n"), "{out:?}");
        // 要素が行頭にある形
        let s = "{\"a\":[1, // note\n  2\n], \"b\":[3]}";
        let (out, _) = run_op(s, 3, Op::Delete).unwrap();
        assert_eq!(flat(&out), flat("{\"a\":[1],\"b\":[3]}"), "{out:?}");
        // 唯一の要素
        let s = "{\"a\":[ // note\n 2], \"b\":[3\n]}";
        let (out, _) = run_op(s, 2, Op::Delete).unwrap();
        assert_eq!(flat(&out), flat("{\"a\":[],\"b\":[3]}"), "{out:?}");
        assert!(out.contains("// note\n"), "{out:?}");
        // CRLF
        let s = "{\"a\":[1, // note\r\n 2], \"b\":[3\r\n]}";
        let (out, _) = run_op(s, 3, Op::Delete).unwrap();
        assert_eq!(flat(&out), flat("{\"a\":[1],\"b\":[3]}"), "{out:?}");
        // ブロックコメント内の // は行コメントではない
        let s = "[1, /* // x */ 2, 3]";
        assert_eq!(run_op(s, 3, Op::Delete).unwrap().0, "[1, /* // x */ 2]");
    }

    #[test]
    fn delete_sole_item_with_comment_before_comma() {
        let s = "{\n  \"a\": 1 /* 設定値 */,\n}";
        let (out, _) = run_op(s, 1, Op::Delete).unwrap();
        assert!(out.contains("/* 設定値 */"), "{out:?}");
        assert!(!out.contains(','), "{out:?}");
        assert_eq!(flat(&out), flat("{}"));
        let (out, _) = run_op("[1 /* c */,]", 1, Op::Delete).unwrap();
        assert_eq!(out, "[ /* c */]");
        let (out, _) = run_op("[1 // c\n ,]", 1, Op::Delete).unwrap();
        assert_eq!(flat(&out), flat("[]"));
        assert!(out.contains("// c"), "{out:?}");
    }

    #[test]
    fn add_after_last_item_with_line_comment() {
        // 末尾の `,` が無い最後の要素: コメントは元の要素に残り、新しい要素はその次の行へ
        let s = "{\n  \"timeout\": 30 // 秒\n}";
        let (out, rest) = run_op(s, 1, Op::AddAfter).unwrap();
        assert_eq!(out, "{\n  \"timeout\": 30, // 秒\n  \"新しいキー\": null\n}");
        assert!(rest.starts_with("\"新しいキー\""));
        assert_eq!(run_op(s, 0, Op::AddChild).unwrap().0, out);
        let s = "[\r\n  1 /* a */ // c\r\n]";
        assert_eq!(run_op(s, 1, Op::AddAfter).unwrap().0, "[\r\n  1, /* a */ // c\r\n  null\r\n]");
        // 行末コメントが無ければ今までどおり
        assert_eq!(run_op("[\n  1\n]", 1, Op::AddAfter).unwrap().0, "[\n  1,\n  null\n]");
    }

    #[test]
    fn mixed_line_add_last() {
        for (s, expected, values, prefix) in [
            ("{\n  \"enabled\": true, \"timeout\": 30 // 秒\n}",
             "{\n  \"enabled\": true, \"timeout\": 30, // 秒\n  \"新しいキー\": null\n}",
             r#"{"enabled":true,"timeout":30,"新しいキー":null}"#, "\"新しいキー\""),
            ("[1, 2 // 2 の説明\n]", "[1, 2, // 2 の説明\nnull\n]", "[1,2,null]", "null"),
            ("[\r\n\t1, 2 /* // */ // 秒\r\n]", "[\r\n\t1, 2, /* // */ // 秒\r\n\tnull\r\n]", "[1,2,null]", "null"),
        ] {
            for (n, op) in [(2, Op::AddAfter), (0, Op::AddChild)] {
                let (out, rest) = run_op(s, n, op).unwrap();
                assert_eq!(flat(&out), flat(values));
                assert_eq!(out, expected);
                assert!(rest.starts_with(prefix));
            }
        }
    }

    #[test]
    fn mixed_line_add_with_comma_and_blocks() {
        for (s, expected) in [
            ("[1, 2 /* 秒 */, /* // */ // 注\r\n 3]", "[1, 2 /* 秒 */, /* // */ // 注\r\nnull,\r\n 3]"),
            ("[1, 2 // 秒\r\n, 3]", "[1, 2 // 秒\r\n, null, 3]"),
            ("[1, 2 /* 秒 */, /* 次 */ 3]", "[1, 2 /* 秒 */, null, /* 次 */ 3]"),
        ] {
            let (out, rest) = run_op(s, 2, Op::AddAfter).unwrap();
            assert_eq!(flat(&out), flat("[1,2,null,3]"));
            assert_eq!(out, expected);
            assert!(rest.starts_with("null"));
        }
        let (out, _) = run_op("[1, 2, // 秒\r\n]", 0, Op::AddChild).unwrap();
        assert_eq!(out, "[1, 2, // 秒\r\nnull,\r\n]");
        assert_eq!(flat(&out), flat("[1,2,null]"));
    }

    #[test]
    fn mixed_line_delete() {
        for (s, values) in [
            ("[1, 2 // 秒\r\n]", "[1]"),
            ("[1, 2, // 秒\r\n]", "[1]"),
            ("[1, 2, // 秒\r\n /* 3 */ 3]", "[1,3]"),
            ("[1, 2 /* // */, // 秒\r\n 3, 4]", "[1,3,4]"),
        ] {
            let (out, _) = run_op(s, 2, Op::Delete).unwrap();
            assert_eq!(flat(&out), flat(values));
            assert!(!out.contains("// 秒"), "{out:?}");
            assert_eq!(out.contains("/* 3 */ 3"), s.contains("/* 3 */ 3"));
        }
        let (out, rest) = run_op("[1, 2 /* 秒 */, /* 回 */ 3, 4\r\n]", 2, Op::Delete).unwrap();
        assert_eq!(flat(&out), flat("[1,3,4]"));
        assert!(out.contains("\r\n/* 秒 */\r\n/* 回 */ 3"), "{out:?}");
        assert!(rest.starts_with('3'));
        let (out, _) = run_op("[1, 2 /* 秒 */]", 2, Op::Delete).unwrap();
        assert_eq!(out, "[1\n/* 秒 */\n]");
    }

    #[test]
    fn mixed_line_move() {
        let s = "[1, 2 /* 秒 */, 3 // 回\r\n]";
        for (n, op, prefix) in [(2, Op::MoveDown, "2"), (3, Op::MoveUp, "3")] {
            let (out, rest) = run_op(s, n, op).unwrap();
            assert_eq!(flat(&out), flat("[1,3,2]"));
            assert!(out.contains("3, // 回\r\n"), "{out:?}");
            assert!(out.contains("2 /* 秒 */"), "{out:?}");
            assert!(rest.starts_with(prefix));
        }
        let s = "{\"a\":1, \"b\":2, // 秒\r\n /* 回 */ \"c\":3, \"d\":4}";
        let (out, rest) = run_op(s, 2, Op::MoveDown).unwrap();
        assert_eq!(flat(&out), flat(r#"{"a":1,"c":3,"b":2,"d":4}"#));
        assert!(out.contains("\"b\":2, // 秒\r\n"), "{out:?}");
        assert!(out.contains("/* 回 */ \"c\":3"), "{out:?}");
        assert!(rest.starts_with("\"b\""));
    }

    #[test]
    fn move_trailing_blocks_round_trip() {
        for (s, swapped, values) in [
            ("[1, 2 /* 秒 */]", "[2 /* 秒 */, 1]", "[2,1]"),
            (r#"{"enabled": true, "timeout": 30 /* 秒 */}"#,
             r#"{"timeout": 30 /* 秒 */, "enabled": true}"#, r#"{"timeout":30,"enabled":true}"#),
            ("[\r\n  1, // 回\r\n  2 /* 秒 */ /* 値 */ // 設定値\r\n]",
             "[\r\n  2 /* 秒 */ /* 値 */, // 設定値\r\n  1 // 回\r\n]", "[2,1]"),
        ] {
            for (n, op) in [(2, Op::MoveUp), (1, Op::MoveDown)] {
                let (out, _) = run_op(s, n, op).unwrap();
                assert_eq!(flat(&out), flat(values));
                assert_eq!(out, swapped);
                assert_eq!(run_op(&out, n, op).unwrap().0, s);
            }
        }
        let (out, _) = run_op("[1, 2, /* 秒 */\n]", 2, Op::MoveUp).unwrap();
        assert_eq!(out, "[2 /* 秒 */, 1,\n]");
        assert!(run_op(&out, 1, Op::MoveDown).unwrap().0.contains("2 /* 秒 */,"));
    }

    #[test]
    fn move_between_trailing_and_leading_comments() {
        for nl in ["\n", "\r\n"] {
            for indent in ["", "  ", "\t"] {
                for space in ["", " ", "\t"] {
                    for comment in ["/* 回 */", "/* 回 */ /* // */", "/* 回 */ // 注", "// 回"] {
                        for prefix in ["/* 秒 */", "/* 秒 */\t/* 単位 */"] {
                            for (open, a, b, close) in [
                                ("[", "1", "2", "]"),
                                ("{", r#""a": "x\\y""#, r#""b": [2]"#, "}"),
                            ] {
                                let gap = format!("{nl}{indent}");
                                let s = format!("{open}{gap}{a},{space}{comment}{gap}{prefix}{space}{b}{nl}{close}");
                                let expected = format!("{open}{gap}{prefix}{space}{b},{gap}{a}{space}{comment}{nl}{close}");
                                for (n, op, selected) in [(2, Op::MoveUp, b), (1, Op::MoveDown, a)] {
                                    let (out, rest) = run_op(&s, n, op).unwrap();
                                    assert_eq!(out, expected);
                                    assert!(rest.starts_with(selected));
                                    let moved = if op == Op::MoveUp { 1 } else { doc(&out).children(0).last().unwrap() };
                                    let back = if op == Op::MoveUp { Op::MoveDown } else { Op::MoveUp };
                                    assert_eq!(run_op(&out, moved, back).unwrap().0, s);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn comments_across_edits() {
        let s = "[1, /* 回 */\r\n // 独立\r\n\r\n /* 秒 */ 2, 3]";
        let (out, _) = run_op(s, 2, Op::MoveDown).unwrap();
        assert_eq!(out, "[1, /* 回 */\r\n // 独立\r\n\r\n 3, /* 秒 */ 2]");
        assert_eq!(run_op(&out, 3, Op::MoveUp).unwrap().0, s);
        let (out, _) = run_op(s, 1, Op::AddAfter).unwrap();
        assert!(out.starts_with("[1, /* 回 */\r\nnull,"), "{out:?}");
        assert!(out.ends_with("/* 秒 */ 2, 3]"));
        let (out, _) = run_op(s, 2, Op::Delete).unwrap();
        assert_eq!(flat(&out), flat("[1,3]"));
        assert!(out.contains("1, /* 回 */") && out.contains("/* 秒 */\r\n"), "{out:?}");
        for s in ["[1, 2 // 秒\n // 独立\n]", "[1, // 回\n // 独立\n 2]"] {
            let (out, _) = run_op(s, 2, Op::MoveUp).unwrap();
            assert_eq!(flat(&out), flat("[2,1]"));
            assert!(out.contains("\n // 独立\n"), "{out:?}");
        }
    }

    /// 再解析時に要素と一緒に動く原文。区切りのカンマだけは位置によって変わる。
    fn with_comments(s: &str, n: u32) -> String {
        let d = doc(s);
        let ItemComments { start, comma, end, .. } = item_comments(&d, s, n);
        let mut text = s[start..end].to_owned();
        if let Some(c) = comma {
            text.remove(c - start);
        }
        text
    }

    #[test]
    fn add_after_trailing_comma_blocks() {
        for (open, value, new, close) in [
            ("[", "30", "null", "]"),
            ("{", r#""timeout":30"#, r#""新しいキー": null"#, "}"),
        ] {
            for prefix in ["", "/* 前 */\t"] {
                for before in ["", " /* 設定 */"] {
                    for space in ["", " ", "\t"] {
                        for blocks in ["/* 秒 */", "/* 秒 *//* // */", "/* 秒 */\t/* a,b */", "/* 単位\r\n秒 */"] {
                            for pad in ["", " \t"] {
                                let s = format!("{open}{prefix}{value}{before},{space}{blocks}{pad}{close}");
                                let original = format!("{prefix}{value}{before}{space}{blocks}");
                                for (n, op) in [(1, Op::AddAfter), (0, Op::AddChild)] {
                                    let (out, rest) = run_op(&s, n, op).unwrap();
                                    assert_eq!(out, format!("{open}{original}, {new},{pad}{close}"));
                                    assert!(rest.starts_with(new));
                                    assert_eq!(with_comments(&out, 1), original);
                                    assert_eq!(with_comments(&out, 2), new);
                                    let (up, _) = run_op(&out, 2, Op::MoveUp).unwrap();
                                    assert_eq!(with_comments(&up, 1), new);
                                    assert_eq!(with_comments(&up, 2), original);
                                    assert_eq!(run_op(&up, 1, Op::MoveDown).unwrap().0, out);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn add_keeps_block_owners_across_lines() {
        for nl in ["\n", "\r\n"] {
            for indent in ["", "\t", "  "] {
                for tail in ["", " // 注"] {
                    let s = format!("[1, /* 回 */{nl}{indent}/* 前 */ 30, /* 秒 */{tail}{nl}]");
                    for (n, op) in [(2, Op::AddAfter), (0, Op::AddChild)] {
                        let (out, _) = run_op(&s, n, op).unwrap();
                        assert_eq!(flat(&out), flat("[1,30,null]"));
                        assert_eq!(with_comments(&out, 1), "1 /* 回 */");
                        assert_eq!(with_comments(&out, 2), format!("/* 前 */ 30 /* 秒 */{tail}"));
                        assert_eq!(with_comments(&out, 3), "null");
                        assert!(out.contains(&format!("{tail}{nl}{indent}null,{nl}")));
                    }
                }
            }
        }
    }

    #[test]
    fn mixed_line_values_survive_comments() {
        for lead in ["", "/* 直前 */\t"] {
            for sep in [", ", " /* // */, ", ", /* 前 */ ", ", // 注\r\n ", " // 注\r\n, ", " /* 注\r\n */ , // 注\r\n "] {
                for (tail, moved) in [
                    ("", ","), (",", ","), (" // 末尾\r\n", ", // 末尾\r\n"),
                    (" /* 末尾 */, // 注\r\n", " /* 末尾 */, // 注\r\n"),
                    (" /* 末尾 */", " /* 末尾 */,"), (" /* 末尾 */ // 注\r\n", " /* 末尾 */, // 注\r\n"),
                ] {
                    let s = format!("{{\r\n\"a\":[1, 2{sep}{lead}3{tail}], \"b\":4}}");
                    for (n, op, values) in [
                        (3, Op::AddAfter, "[1,2,null,3]"), (1, Op::AddChild, "[1,2,3,null]"),
                        (3, Op::Delete, "[1,3]"), (4, Op::Delete, "[1,2]"),
                        (3, Op::MoveDown, "[1,3,2]"), (4, Op::MoveUp, "[1,3,2]"),
                    ] {
                        let (out, _) = run_op(&s, n, op).unwrap();
                        assert_eq!(flat(&out), flat(&format!("{{\"a\":{values},\"b\":4}}")), "{s:?} -> {out:?}");
                        assert!(!out.replace("\r\n", "").contains('\n'), "{out:?}");
                        if matches!(op, Op::AddAfter | Op::AddChild) {
                            let (added, third) = if op == Op::AddAfter { (4, 5) } else { (5, 4) };
                            assert_eq!(with_comments(&out, added), "null", "{s:?} -> {out:?}");
                            assert_eq!(with_comments(&out, 3), with_comments(&s, 3), "{s:?} -> {out:?}");
                            assert_eq!(with_comments(&out, third), with_comments(&s, 4), "{s:?} -> {out:?}");
                        }
                        if matches!(op, Op::MoveDown | Op::MoveUp) {
                            let prefix = if sep == ", /* 前 */ " { "/* 前 */ " } else { "" };
                            let (moved, suffix) = if !tail.contains(',') && sep == " // 注\r\n, " {
                                (format!("{}\r\n,", tail.trim_end()), " // 注".to_owned())
                            } else if !tail.contains(',') && sep.ends_with(" , // 注\r\n ") {
                                (moved.replace(',', " ,"), " /* 注\r\n */ // 注".to_owned())
                            } else {
                                let suffix = if prefix.is_empty() { sep.trim_end() } else { "," };
                                (moved.to_owned(), if tail.contains(',') { suffix.to_owned() } else { suffix.replace(',', "") })
                            };
                            assert!(out.contains(&format!("{prefix}{lead}3{moved}")), "{s:?} -> {out:?}");
                            let restored = run_op(&out, n, op).unwrap().0;
                            assert_eq!(restored, s, "{s:?} -> {out:?}");
                            assert!(out.contains(&format!("2{}", suffix.trim_end())), "{s:?} -> {out:?}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn bom_is_not_a_value() {
        let s = "[0]";
        assert_eq!(run(s, 1, Field::Value, "\u{feff}1").unwrap(), "[\"\u{feff}1\"]", "BOM 付きは文字列");
    }

    #[test]
    fn move_items() {
        let s = "{\n  \"a\": 1, // x\n  \"b\": [2]\n}";
        let (out, rest) = run_op(s, 2, Op::MoveUp).unwrap();
        assert_eq!(out, "{\n  \"b\": [2],\n  \"a\": 1 // x\n}", "行末コメントも一緒に動かす");
        assert!(rest.starts_with("\"b\""));
        let (out, rest) = run_op(s, 1, Op::MoveDown).unwrap();
        assert_eq!(out, "{\n  \"b\": [2],\n  \"a\": 1 // x\n}");
        assert!(rest.starts_with("\"a\""), "動かした要素を選ぶ");
        assert!(run_op(s, 1, Op::MoveUp).is_none());
        assert!(run_op(s, 2, Op::MoveDown).is_none());
        assert!(run_op(s, 3, Op::MoveUp).is_none(), "ただ 1 つの要素");
        assert!(run_op(s, 0, Op::MoveUp).is_none());
        assert_eq!(run_op("[1, 2, 3]", 2, Op::MoveDown).unwrap().0, "[1, 3, 2]");
    }

    #[test]
    fn encode_controls() {
        assert_eq!(encode_str("a\u{1}\u{7f}é"), "\"a\\u0001\u{7f}é\"");
        assert_eq!(encode_str("\r\n\t\u{8}\u{c}"), "\"\\r\\n\\t\\b\\f\"");
    }
}
