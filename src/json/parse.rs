//! JSON の解析 (自前の小さなパーサ)。
//!
//! - 値ごとに原文のバイト範囲を持つ (ツリーとソースの位置の対応づけのため)
//! - オブジェクトのキーは書いた順のまま、同じ名前のキーもそのまま残す
//! - 深い入れ子でもスタックが溢れないよう、再帰を使わずに読む
//! - `.jsonc` では `//`・`/* */` のコメントと、末尾の余分な `,` を受け付ける
//! - `.json` でも、コメントと末尾の余分な `,` は読み飛ばして続け、その場所をすべて覚える
//!   (`parse_report`。取り除けば正しくなる誤りなので、続きのつくりを読み違えない)
//!
//! ノードは 1 本の配列 (`JsonDoc::nodes`) に、先頭から順 (前順) に並べる。`nodes[0]` が根。

use std::ops::Range;

/// 子・兄弟・親が無いことを表す番号
pub const NONE: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Object,
    Array,
    String,
    Number,
    True,
    False,
    Null,
}

impl Kind {
    pub fn is_container(self) -> bool {
        matches!(self, Kind::Object | Kind::Array)
    }
}

/// 値 1 つ。位置はすべて原文のバイト位置 (メモリを抑えるため u32)
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    pub kind: Kind,
    /// 値の範囲 (文字列は両端の `"` を含む。オブジェクト・配列は括弧を含む)
    pub start: u32,
    pub end: u32,
    /// オブジェクトのメンバーなら、キーの文字列の範囲 (両端の `"` を含む)。それ以外は `NONE`
    pub key_start: u32,
    pub key_end: u32,
    pub parent: u32,
    pub first_child: u32,
    pub next: u32,
    /// 子の数 (オブジェクト・配列のとき)
    pub len: u32,
    /// 親の中で何番目か (0 から)
    pub index: u32,
    /// 根からの深さ (根は 0)
    pub depth: u32,
}

impl Node {
    pub fn span(&self) -> Range<usize> {
        self.start as usize..self.end as usize
    }

    pub fn key_span(&self) -> Option<Range<usize>> {
        (self.key_start != NONE).then_some(self.key_start as usize..self.key_end as usize)
    }
}

/// 解析した JSON。`nodes` は空にならない (根が必ずある)
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JsonDoc {
    pub nodes: Vec<Node>,
}

impl JsonDoc {
    /// ノードの書き始めの位置 (メンバーならキーの先頭、それ以外は値の先頭)。
    /// 前順に並べたノードでは、この位置は減らない
    pub fn head(&self, n: u32) -> usize {
        let x = &self.nodes[n as usize];
        if x.key_start != NONE {
            x.key_start as usize
        } else {
            x.start as usize
        }
    }

    /// バイト位置 `byte` を含む、いちばん深いノード (どれにも入らなければ `None`)。
    /// オブジェクト・配列は閉じ括弧の手前まで、それ以外は値の直後 (`1|` の位置) までを含むとみなす
    pub fn node_at(&self, byte: usize) -> Option<u32> {
        if self.nodes.is_empty() {
            return None;
        }
        // 書き始めが byte 以下の、最後のノードから親へたどる
        let mut lo = 0usize;
        let mut hi = self.nodes.len();
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.head(mid as u32) <= byte {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo == 0 {
            return None;
        }
        let mut cur = (lo - 1) as u32;
        loop {
            let x = &self.nodes[cur as usize];
            let end = x.end as usize;
            let inside = if x.kind.is_container() {
                byte < end
            } else {
                byte <= end
            };
            if inside {
                return Some(cur);
            }
            if x.parent == NONE {
                return None;
            }
            cur = x.parent;
        }
    }

    /// `n` の子を順に
    pub fn children(&self, n: u32) -> Children<'_> {
        let first = self.nodes.get(n as usize).map_or(NONE, |x| x.first_child);
        Children { doc: self, cur: first }
    }
}

pub struct Children<'a> {
    doc: &'a JsonDoc,
    cur: u32,
}

impl Iterator for Children<'_> {
    type Item = u32;
    fn next(&mut self) -> Option<u32> {
        if self.cur == NONE {
            return None;
        }
        let c = self.cur;
        self.cur = self.doc.nodes[c as usize].next;
        Some(c)
    }
}

/// 解析の誤り。`byte` は原文のバイト位置 (行・列は `line_col` で求める)
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub byte: usize,
    pub msg: String,
    /// 値の数が `Opts::max_nodes` を超えた (書き方の誤りではない)
    pub too_many: bool,
}

/// 読み飛ばして続けられる誤り (`.json` のコメントと、末尾の余分な `,`)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Soft {
    Comment,
    Comma,
}

impl Soft {
    fn msg(self) -> &'static str {
        match self {
            Soft::Comment => ".json ではコメントを書けません (.jsonc で保存してください)",
            Soft::Comma => "最後の要素の後に余分な「,」があります",
        }
    }
}

/// 覚えておく誤りの場所の数の上限 (数はすべて数える)
pub const MAX_REPORTED: usize = 1000;

/// 誤りのまとめ (`parse_report`)
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    /// 一番前の誤り
    pub first: ParseError,
    /// 誤りの場所 (バイト位置、前から順。`first` を含む。多いときは `MAX_REPORTED` 個ほどまで)
    pub at: Vec<usize>,
    /// 誤りの数
    pub total: usize,
}

/// 解析の設定
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Opts {
    /// コメント (`//`・`/* */`) と末尾の余分な `,` を受け付ける (JSONC)
    pub lenient: bool,
    /// 値の数の上限 (超えたら、表をそれ以上大きくせずに `too_many` の誤りを返す)。`None` なら無し
    pub max_nodes: Option<usize>,
}

/// バイト位置の行と列 (どちらも 1 から。列は文字の数で数える)
pub fn line_col(text: &str, byte: usize) -> (usize, usize) {
    let mut b = byte.min(text.len());
    while !text.is_char_boundary(b) {
        b -= 1;
    }
    let before = &text[..b];
    let line = before.matches('\n').count() + 1;
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    let col = before[line_start..].chars().count() + 1;
    (line, col)
}

/// 開いている括弧 1 つ
struct Frame {
    node: u32,
    last_child: u32,
    obj: bool,
}

struct P<'a> {
    s: &'a [u8],
    text: &'a str,
    i: usize,
    lenient: bool,
    max_nodes: usize,
    nodes: Vec<Node>,
    /// 読み飛ばせる誤りを覚えて続ける (しないなら、最初の誤りで止まる)
    collect: bool,
    soft: Vec<(usize, Soft)>,
    soft_n: usize,
    /// 最後の読み飛ばせる誤りの場所 (覚えておく数の上限を超えた後も)
    last_soft: Option<usize>,
}

/// 解析する。空 (空白とコメントだけ) のときも誤りを返す。誤りは最初の 1 つだけ
pub fn parse(text: &str, opts: Opts) -> Result<JsonDoc, ParseError> {
    parse_with(text, opts, false).map_err(|r| r.first)
}

/// 解析する。`.json` のコメントと末尾の余分な `,` は読み飛ばして続け、誤りの場所をすべて返す
/// (他の誤りでは、そこで止まる)。一番前の誤りは `parse` と同じ
pub fn parse_report(text: &str, opts: Opts) -> Result<JsonDoc, Report> {
    parse_with(text, opts, true)
}

fn parse_with(text: &str, opts: Opts, collect: bool) -> Result<JsonDoc, Report> {
    if text.len() >= NONE as usize {
        let first = ParseError { byte: 0, msg: "ファイルが大きすぎるため、ツリーにできません".into(), too_many: false };
        return Err(Report { first, at: vec![0], total: 1 });
    }
    let mut p = P {
        s: text.as_bytes(),
        text,
        i: 0,
        lenient: opts.lenient,
        max_nodes: opts.max_nodes.unwrap_or(usize::MAX),
        nodes: Vec::new(),
        collect,
        soft: Vec::new(),
        soft_n: 0,
        last_soft: None,
    };
    // 先頭の BOM は読み飛ばす
    if text.starts_with('\u{FEFF}') {
        p.i = 3;
    }
    let hard = p.run().err();
    if hard.is_none() && p.soft_n == 0 {
        return Ok(JsonDoc { nodes: p.nodes });
    }
    // 見つけた順は原文の順とは限らない (末尾の `,` は、後ろのコメントを読んでから分かる)。原文の順に並べる
    p.soft.sort_by_key(|s| s.0);
    let mut at: Vec<usize> = p.soft.iter().map(|s| s.0).collect();
    let mut total = p.soft_n;
    let first = match p.soft.first() {
        Some(&(byte, k)) => ParseError { byte, msg: k.msg().into(), too_many: false },
        None => hard.clone().expect("誤りがある"),
    };
    if let Some(h) = hard {
        // 閉じていない /* は、読み飛ばせる誤りと同じ場所になる (2 つに数えない)
        if p.last_soft != Some(h.byte) {
            if at.len() < MAX_REPORTED {
                at.push(h.byte);
            }
            total += 1;
        }
    }
    Err(Report { first, at, total })
}

impl P<'_> {
    fn err<T>(&self, byte: usize, msg: impl Into<String>) -> Result<T, ParseError> {
        Err(ParseError { byte, msg: msg.into(), too_many: false })
    }

    /// 読み飛ばせる誤り。覚えて続けるか、そこで止まる
    fn soft(&mut self, byte: usize, k: Soft) -> Result<(), ParseError> {
        if !self.collect {
            return self.err(byte, k.msg());
        }
        if self.soft.len() < MAX_REPORTED {
            self.soft.push((byte, k));
        }
        self.soft_n += 1;
        self.last_soft = Some(byte);
        Ok(())
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    /// 今の位置の 1 文字 (誤りの文言に使う)
    fn cur_char(&self) -> String {
        self.text[self.i..].chars().next().map_or_else(String::new, |c| c.to_string())
    }

    /// 空白 (と、許すときはコメント) を読み飛ばす
    fn ws(&mut self) -> Result<(), ParseError> {
        loop {
            match self.peek() {
                Some(b' ' | b'\t' | b'\n' | b'\r') => self.i += 1,
                Some(b'/') if self.s.get(self.i + 1) == Some(&b'/') => {
                    if !self.lenient {
                        self.soft(self.i, Soft::Comment)?;
                    }
                    while let Some(c) = self.peek() {
                        if c == b'\n' {
                            break;
                        }
                        self.i += 1;
                    }
                }
                Some(b'/') if self.s.get(self.i + 1) == Some(&b'*') => {
                    if !self.lenient {
                        self.soft(self.i, Soft::Comment)?;
                    }
                    let start = self.i;
                    self.i += 2;
                    loop {
                        match self.peek() {
                            None => return self.err(start, "コメント /* が */ で閉じていません"),
                            Some(b'*') if self.s.get(self.i + 1) == Some(&b'/') => {
                                self.i += 2;
                                break;
                            }
                            Some(_) => self.i += 1,
                        }
                    }
                }
                _ => return Ok(()),
            }
        }
    }

    /// ノードをもう 1 つ足せるか (値の数の上限。書き方を確かめた後、足す直前に呼ぶ)
    fn room(&self, start: usize) -> Result<(), ParseError> {
        if self.nodes.len() >= self.max_nodes {
            return Err(ParseError { byte: start, msg: "値が多すぎます".into(), too_many: true });
        }
        Ok(())
    }

    /// 新しいノードを足して、親につなぐ
    fn add(&mut self, stack: &mut [Frame], kind: Kind, start: usize, key: Option<(usize, usize)>) -> u32 {
        let idx = self.nodes.len() as u32;
        let (parent, index, depth) = match stack.last() {
            Some(f) => (f.node, self.nodes[f.node as usize].len, stack.len() as u32),
            None => (NONE, 0, 0),
        };
        let (ks, ke) = key.map_or((NONE, NONE), |(a, b)| (a as u32, b as u32));
        self.nodes.push(Node {
            kind,
            start: start as u32,
            end: start as u32,
            key_start: ks,
            key_end: ke,
            parent,
            first_child: NONE,
            next: NONE,
            len: 0,
            index,
            depth,
        });
        if let Some(f) = stack.last_mut() {
            if f.last_child == NONE {
                self.nodes[f.node as usize].first_child = idx;
            } else {
                self.nodes[f.last_child as usize].next = idx;
            }
            f.last_child = idx;
            self.nodes[f.node as usize].len += 1;
        }
        idx
    }

    fn run(&mut self) -> Result<(), ParseError> {
        let mut stack: Vec<Frame> = Vec::new();
        let mut key: Option<(usize, usize)> = None;
        self.ws()?;
        if self.peek().is_none() {
            return self.err(self.i, "空です (値がありません)");
        }
        'value: loop {
            // ここでは値が 1 つ来るはず
            let start = self.i;
            let open = match self.peek() {
                Some(b'{') => Some(true),
                Some(b'[') => Some(false),
                _ => None,
            };
            if let Some(obj) = open {
                let kind = if obj { Kind::Object } else { Kind::Array };
                self.room(start)?;
                let n = self.add(&mut stack, kind, start, key.take());
                self.i += 1;
                stack.push(Frame { node: n, last_child: NONE, obj });
                self.ws()?;
                let close = if obj { b'}' } else { b']' };
                if self.peek() == Some(close) {
                    // 空のオブジェクト・配列
                    self.i += 1;
                    self.close(&mut stack);
                } else if obj {
                    key = Some(self.member_key()?);
                    continue 'value;
                } else {
                    continue 'value;
                }
            } else {
                let kind = self.scalar()?;
                self.room(start)?;
                let n = self.add(&mut stack, kind, start, key.take());
                self.nodes[n as usize].end = self.i as u32;
            }
            // 値の後: `,` か閉じ括弧 (一番外なら終わり)
            loop {
                self.ws()?;
                let Some(f) = stack.last() else {
                    if self.peek().is_some() {
                        return self.err(self.i, format!("値の後に余分な「{}」があります", self.cur_char()));
                    }
                    return Ok(());
                };
                let (obj, open_at) = (f.obj, self.nodes[f.node as usize].start as usize);
                let close = if obj { b'}' } else { b']' };
                match self.peek() {
                    Some(b',') => {
                        let comma = self.i;
                        self.i += 1;
                        self.ws()?;
                        if self.peek() == Some(close) {
                            if !self.lenient {
                                self.soft(comma, Soft::Comma)?;
                            }
                            self.i += 1;
                            self.close(&mut stack);
                            continue;
                        }
                        if obj {
                            key = Some(self.member_key()?);
                        }
                        continue 'value;
                    }
                    Some(c) if c == close => {
                        self.i += 1;
                        self.close(&mut stack);
                    }
                    None => {
                        let (l, c) = line_col(self.text, open_at);
                        let (o, cl) = if obj { ('{', '}') } else { ('[', ']') };
                        return self.err(self.i, format!("{l} 行 {c} 列の「{o}」が「{cl}」で閉じていません"));
                    }
                    Some(_) => {
                        let want = if obj { "「,」か「}」" } else { "「,」か「]」" };
                        return self.err(self.i, format!("{want}が必要です (「{}」があります)", self.cur_char()));
                    }
                }
            }
        }
    }

    /// 開いている括弧を閉じる (今の位置は閉じ括弧の直後)
    fn close(&mut self, stack: &mut Vec<Frame>) {
        if let Some(f) = stack.pop() {
            self.nodes[f.node as usize].end = self.i as u32;
        }
    }

    /// オブジェクトのメンバーのキーと `:` を読む。キーの範囲を返す (後ろの空白も読み飛ばす)
    fn member_key(&mut self) -> Result<(usize, usize), ParseError> {
        let ks = self.i;
        match self.peek() {
            Some(b'"') => {}
            None => return self.err(self.i, "キーが必要です (ファイルの終わりです)"),
            Some(_) => return self.err(self.i, format!("キーは \"...\" で書きます (「{}」があります)", self.cur_char())),
        }
        self.string()?;
        let ke = self.i;
        self.ws()?;
        if self.peek() != Some(b':') {
            return self.err(self.i, "キーの後に「:」が必要です");
        }
        self.i += 1;
        self.ws()?;
        Ok((ks, ke))
    }

    /// 文字列・数値・true・false・null を読む
    fn scalar(&mut self) -> Result<Kind, ParseError> {
        match self.peek() {
            Some(b'"') => {
                self.string()?;
                Ok(Kind::String)
            }
            Some(b'-' | b'0'..=b'9') => {
                self.number()?;
                Ok(Kind::Number)
            }
            Some(b't') => self.word("true", Kind::True),
            Some(b'f') => self.word("false", Kind::False),
            Some(b'n') => self.word("null", Kind::Null),
            None => self.err(self.i, "値が必要です (ファイルの終わりです)"),
            Some(b'}' | b']' | b',') => self.err(self.i, format!("値が必要です (「{}」があります)", self.cur_char())),
            Some(b'\'') => self.err(self.i, "文字列は '...' ではなく \"...\" で書きます"),
            Some(c) if c.is_ascii_alphabetic() => {
                self.err(self.i, "値として読めない語があります (true・false・null は小文字で書きます)")
            }
            Some(_) => self.err(self.i, format!("値として読めない「{}」があります", self.cur_char())),
        }
    }

    fn word(&mut self, w: &str, kind: Kind) -> Result<Kind, ParseError> {
        let end = self.i + w.len();
        let follows_ident = self.s.get(end).is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_');
        if self.s.get(self.i..end) == Some(w.as_bytes()) && !follows_ident {
            self.i = end;
            Ok(kind)
        } else {
            self.err(self.i, "値として読めない語があります (true・false・null は小文字で書きます)")
        }
    }

    fn number(&mut self) -> Result<(), ParseError> {
        let start = self.i;
        let digits = |p: &mut Self| {
            let s = p.i;
            while p.peek().is_some_and(|c| c.is_ascii_digit()) {
                p.i += 1;
            }
            p.i - s
        };
        if self.peek() == Some(b'-') {
            self.i += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.i += 1;
                if self.peek().is_some_and(|c| c.is_ascii_digit()) {
                    return self.err(start, "数値の先頭に 0 を付けられません");
                }
            }
            Some(b'1'..=b'9') => {
                digits(self);
            }
            _ => return self.err(start, "数値が正しくありません"),
        }
        if self.peek() == Some(b'.') {
            self.i += 1;
            if digits(self) == 0 {
                return self.err(start, "数値の小数点の後に数字が必要です");
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.i += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.i += 1;
            }
            if digits(self) == 0 {
                return self.err(start, "数値の指数の後に数字が必要です");
            }
        }
        Ok(())
    }

    /// `"` で始まる文字列を読む (今の位置は閉じる `"` の直後になる)
    fn string(&mut self) -> Result<(), ParseError> {
        let start = self.i;
        self.i += 1;
        loop {
            match self.peek() {
                None => return self.err(start, "文字列が「\"」で閉じていません"),
                Some(b'"') => {
                    self.i += 1;
                    return Ok(());
                }
                Some(b'\\') => {
                    let esc = self.i;
                    self.i += 1;
                    match self.peek() {
                        Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => self.i += 1,
                        Some(b'u') => {
                            self.i += 1;
                            for _ in 0..4 {
                                if !self.peek().is_some_and(|c| c.is_ascii_hexdigit()) {
                                    return self.err(esc, "\\u の後には 16 進数の 4 桁が必要です");
                                }
                                self.i += 1;
                            }
                        }
                        _ => return self.err(esc, "文字列の中の「\\」の使い方が正しくありません"),
                    }
                }
                Some(c) if c < 0x20 => {
                    return self.err(self.i, "文字列の中に改行・タブなどの制御文字があります (\\n・\\t で書きます)");
                }
                Some(_) => self.i += 1,
            }
        }
    }

}

/// 文字列を戻したときの 1 つ分
enum Piece {
    Ch(char),
    /// 対になっていないサロゲート (`\uD800` だけなど)
    Lone(u16),
}

/// 文字列の中身 (両端の `"` を除いたもの) のエスケープを戻しながら、1 文字ずつ `f` に渡す。
/// `f` が `false` を返したら止める
fn walk(inner: &str, mut f: impl FnMut(Piece) -> bool) {
    walk_at(inner, |p, _| f(p));
}

/// `walk` の、1 文字ずつの原文の範囲 (`inner` の中のバイト範囲) も渡す版
fn walk_at(inner: &str, mut f: impl FnMut(Piece, Range<usize>) -> bool) {
    let hex4 = |it: &mut std::str::Chars| -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..4 {
            v = v * 16 + it.next()?.to_digit(16)?;
        }
        Some(v)
    };
    let mut it = inner.chars();
    loop {
        let from = inner.len() - it.as_str().len();
        let Some(c) = it.next() else { break };
        let p = if c != '\\' {
            Piece::Ch(c)
        } else {
            match it.next() {
                Some('n') => Piece::Ch('\n'),
                Some('t') => Piece::Ch('\t'),
                Some('r') => Piece::Ch('\r'),
                Some('b') => Piece::Ch('\u{8}'),
                Some('f') => Piece::Ch('\u{c}'),
                Some('u') => match hex4(&mut it) {
                    None => Piece::Ch('\u{FFFD}'),
                    Some(hi) if (0xD800..0xDC00).contains(&hi) => {
                        // 後ろに下位のサロゲートが続けば 1 文字にする
                        let mut look = it.clone();
                        let lo = if look.next() == Some('\\') && look.next() == Some('u') {
                            hex4(&mut look).filter(|lo| (0xDC00..0xE000).contains(lo))
                        } else {
                            None
                        };
                        match lo {
                            Some(lo) => {
                                it = look;
                                let cp = 0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00);
                                Piece::Ch(char::from_u32(cp).unwrap_or('\u{FFFD}'))
                            }
                            None => Piece::Lone(hi as u16),
                        }
                    }
                    Some(u) if (0xDC00..0xE000).contains(&u) => Piece::Lone(u as u16),
                    Some(u) => Piece::Ch(char::from_u32(u).unwrap_or('\u{FFFD}')),
                },
                Some(o) => Piece::Ch(o),
                None => break,
            }
        };
        let to = inner.len() - it.as_str().len();
        if !f(p, from..to) {
            return;
        }
    }
}

/// 文字列の原文 (両端の `"` を含む) の文字を、前から 1 つずつ読む: 戻した文字と、原文の範囲
/// (`raw` の中のバイト範囲)。対になっていないサロゲートは U+FFFD (`decode_str` と同じ文字)。
/// 一覧を作らないので、長い文字列でも使う記憶は増えない
pub struct StrPieces<'a> {
    inner: &'a str,
    pos: usize,
    off: usize,
}

pub fn str_pieces(raw: &str) -> StrPieces<'_> {
    StrPieces { inner: inner_of(raw), pos: 0, off: usize::from(raw.starts_with('"')) }
}

impl Iterator for StrPieces<'_> {
    type Item = (char, Range<usize>);
    fn next(&mut self) -> Option<Self::Item> {
        let mut got = None;
        // 文字の切れ目から読めば、そこからの 1 文字は全体を読んだときと同じ
        walk_at(&self.inner[self.pos..], |p, r| {
            got = Some((p, r));
            false
        });
        let (p, r) = got?;
        let c = match p {
            Piece::Ch(c) => c,
            Piece::Lone(_) => '\u{FFFD}',
        };
        let (a, b) = (self.pos + r.start, self.pos + r.end);
        self.pos = b;
        Some((c, a + self.off..b + self.off))
    }
}


/// 文字列の原文から、両端の `"` を除く
fn inner_of(raw: &str) -> &str {
    let inner = raw.strip_prefix('"').unwrap_or(raw);
    inner.strip_suffix('"').unwrap_or(inner)
}

/// 文字列の原文 (両端の `"` を含む) を、エスケープを戻した文字にする。
/// 対になっていないサロゲートは U+FFFD にする
pub fn decode_str(raw: &str) -> String {
    decode_str_limit(raw, usize::MAX).0
}

/// `decode_str` の、先頭から `max` 文字までの版。続きがあれば `true` も返す
/// (長い文字列を、表示のために毎回すべて戻さない。エスケープの途中では切らない)
pub fn decode_str_limit(raw: &str, max: usize) -> (String, bool) {
    let mut out = String::new();
    let (mut n, mut cut) = (0usize, false);
    walk(inner_of(raw), |p| {
        if n >= max {
            cut = true;
            return false;
        }
        out.push(match p {
            Piece::Ch(c) => c,
            Piece::Lone(_) => '\u{FFFD}',
        });
        n += 1;
        true
    });
    (out, cut)
}

/// キーを比べるための形 (戻した文字の UTF-16 の並び)。`"a"` と `"\u0061"` は同じになり、
/// 対になっていないサロゲートどうし (`"\uD800"` と `"\uD801"`) は別になる
pub fn key_units(raw: &str) -> Vec<u16> {
    let mut v = Vec::new();
    walk(inner_of(raw), |p| {
        match p {
            Piece::Ch(c) => {
                let mut b = [0u16; 2];
                v.extend_from_slice(c.encode_utf16(&mut b));
            }
            Piece::Lone(u) => v.push(u),
        }
        true
    });
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(s: &str) -> JsonDoc {
        parse(s, Opts::default()).unwrap_or_else(|e| panic!("{s:?}: {e:?}"))
    }

    /// 値の数の上限: ちょうどなら通り、超えれば too_many、書き方の誤りは誤りのまま
    #[test]
    fn max_nodes_is_checked_just_before_adding() {
        let o = Opts { lenient: false, max_nodes: Some(2) };
        assert!(parse("[0]", o).is_ok());
        assert!(parse("[0,1]", o).unwrap_err().too_many);
        let e = parse("[0,", o).unwrap_err();
        assert!(!e.too_many, "{e:?}");
        assert!(!parse("[0,x]", o).unwrap_err().too_many);
    }

    fn bad(s: &str) -> ParseError {
        parse(s, Opts::default()).expect_err(s)
    }

    #[test]
    fn scalars() {
        for (s, k) in [
            ("1", Kind::Number),
            ("-0.5e+10", Kind::Number),
            ("\"a\"", Kind::String),
            ("true", Kind::True),
            ("false", Kind::False),
            (" null ", Kind::Null),
        ] {
            let d = ok(s);
            assert_eq!(d.nodes.len(), 1);
            assert_eq!(d.nodes[0].kind, k);
            assert_eq!(&s[d.nodes[0].span()], s.trim());
        }
    }

    #[test]
    fn structure_and_spans() {
        let s = r#"{"a": [1, {"b": null}], "a": "x", "c": {}}"#;
        let d = ok(s);
        let root = &d.nodes[0];
        assert_eq!(root.kind, Kind::Object);
        assert_eq!(root.span(), 0..s.len());
        assert_eq!(root.len, 3);
        let kids: Vec<u32> = d.children(0).collect();
        let keys: Vec<&str> = kids.iter().map(|&k| &s[d.nodes[k as usize].key_span().unwrap()]).collect();
        assert_eq!(keys, ["\"a\"", "\"a\"", "\"c\""], "書いた順・同じ名前のキーも残す");
        let arr = &d.nodes[kids[0] as usize];
        assert_eq!(arr.kind, Kind::Array);
        assert_eq!(&s[arr.span()], r#"[1, {"b": null}]"#);
        assert_eq!(arr.len, 2);
        let inner: Vec<u32> = d.children(kids[0]).collect();
        assert_eq!(d.nodes[inner[1] as usize].index, 1);
        assert_eq!(d.nodes[inner[1] as usize].depth, 2);
        assert_eq!(d.nodes[inner[1] as usize].parent, kids[0]);
        let c = &d.nodes[kids[2] as usize];
        assert_eq!((c.kind, c.len, &s[c.span()]), (Kind::Object, 0, "{}"));
    }

    #[test]
    fn deep_nesting_does_not_overflow() {
        let n = 200_000;
        let s = "[".repeat(n) + &"]".repeat(n);
        let d = ok(&s);
        assert_eq!(d.nodes.len(), n);
        assert_eq!(d.nodes[n - 1].depth as usize, n - 1);
    }

    #[test]
    fn errors_point_at_the_place() {
        let e = bad("{\"a\": 1,\n \"b\" 2}");
        assert_eq!(line_col("{\"a\": 1,\n \"b\" 2}", e.byte), (2, 6));
        assert!(e.msg.contains(':'));
        assert!(bad("").msg.contains("空"));
        assert!(bad("[1, 2").msg.contains("閉じていません"));
        assert!(bad("[1,]").msg.contains(","));
        assert!(bad("{\"a\":1,}").msg.contains(","));
        assert!(bad("01").msg.contains("0"));
        assert!(bad("1.").msg.contains("小数点"));
        assert!(bad("\"a\nb\"").msg.contains("制御文字"));
        assert!(bad("\"\\x\"").msg.contains("\\"));
        assert!(bad("\"\\u12\"").msg.contains("4 桁"));
        assert!(bad("True").msg.contains("小文字"));
        assert!(bad("nulls").msg.contains("小文字"));
        assert!(bad("{a:1}").msg.contains("キー"));
        assert!(bad("['a']").msg.contains("'"));
        assert!(bad("1 2").msg.contains("余分"));
        assert!(bad("\"abc").msg.contains("閉じて"));
        assert!(bad("// x\n1").msg.contains("コメント"));
        assert!(bad("[1 2]").msg.contains("「,」か「]」"));
    }

    #[test]
    fn lenient_accepts_comments_and_trailing_commas() {
        let o = Opts { lenient: true, ..Opts::default() };
        let s = "// head\n{ /* a */ \"a\": [1, 2,], // c\n \"b\": 3, }";
        let d = parse(s, o).unwrap();
        assert_eq!(d.nodes[0].len, 2);
        assert!(parse("/* open", o).unwrap_err().msg.contains("*/"));
        assert!(parse("[,]", o).is_err(), "値の無い , は受け付けない");
        assert!(parse("// only", o).unwrap_err().msg.contains("空"));
    }

    /// `.json` のコメントと末尾の余分な `,` は、すべての場所を返す。他の誤りではそこで止まる
    #[test]
    fn report_lists_comments_and_trailing_commas() {
        let s = "// a\n{\"x\": [1,], /* b */ \"y\": 2,}";
        let r = parse_report(s, Opts::default()).unwrap_err();
        assert_eq!(r.first, parse(s, Opts::default()).unwrap_err(), "一番前の誤りは parse と同じ");
        assert!(r.first.msg.contains(".jsonc で保存"), "{}", r.first.msg);
        let at: Vec<&str> = r.at.iter().map(|&b| &s[b..b + 1]).collect();
        assert_eq!(at, ["/", ",", "/", ","]);
        assert_eq!(r.total, 4);
        // 読み飛ばした後の他の誤りで止まる
        let s = "[1,] // c\n[2 3] // d";
        let r = parse_report(s, Opts::default()).unwrap_err();
        assert_eq!(r.at.len(), 3, "{r:?}");
        assert!(r.first.msg.contains(","));
        assert_eq!(&s[r.at[2]..r.at[2] + 1], "[");
        // 閉じていない /* は 1 つに数える
        let r = parse_report("[1] /* open", Opts::default()).unwrap_err();
        assert_eq!((r.at.len(), r.total), (1, 1));
        // .jsonc では誤りではない。誤りの無い本文はそのまま読める
        assert!(parse_report("[1,] // c", Opts { lenient: true, ..Opts::default() }).is_ok());
        assert!(parse_report("[1]", Opts::default()).is_ok());
        // 多くても覚えるのは上限まで、数はすべて数える
        let many = "[1,]".to_string() + &"//\n".repeat(MAX_REPORTED + 5);
        let r = parse_report(&many, Opts::default()).unwrap_err();
        assert_eq!((r.at.len(), r.total), (MAX_REPORTED, MAX_REPORTED + 6));
        // 上限を超えた後の、閉じていない /* も 1 つに数える
        let many = "/*x*/".repeat(MAX_REPORTED) + "/*";
        let r = parse_report(&many, Opts::default()).unwrap_err();
        assert_eq!((r.at.len(), r.total), (MAX_REPORTED, MAX_REPORTED + 1));
        // 末尾の `,` の後ろにコメントがあっても、場所は原文の順
        let r = parse_report("[1, /*c*/]", Opts::default()).unwrap_err();
        assert_eq!((r.at.clone(), r.total, r.first.byte), (vec![2, 4], 2, 2));
        assert!(r.first.msg.contains(","));
    }

    #[test]
    fn node_at_finds_the_deepest_value() {
        let s = r#"{"a": [1, {"b": "xy"}], "c": 2}"#;
        let d = ok(s);
        let at = |b: usize| {
            d.node_at(b)
                .map(|n| &s[d.head(n)..d.nodes[n as usize].end as usize])
        };
        assert_eq!(at(0), Some(s), "根の {{");
        assert_eq!(
            at(1),
            Some(r#""a": [1, {"b": "xy"}]"#),
            "キーの上はメンバー"
        );
        assert_eq!(at(s.find('1').unwrap()), Some("1"));
        assert_eq!(
            at(s.find('1').unwrap() + 1),
            Some("1"),
            "値の直後も、その値"
        );
        assert_eq!(
            at(s.find("xy").unwrap()),
            Some(r#""b": "xy""#),
            "文字列の中は、そのメンバー"
        );
        assert_eq!(
            at(s.find(", \"c\"").unwrap() + 1),
            Some(s),
            "メンバーの間の空白は親"
        );
        assert_eq!(at(s.len()), None, "外");
        let d2 = ok("  [1]");
        assert_eq!(d2.node_at(0), None);
    }

    #[test]
    fn bom_is_skipped() {
        let s = "\u{FEFF}{\"a\":1}";
        let d = ok(s);
        assert_eq!(&s[d.nodes[0].span()], "{\"a\":1}");
    }

    #[test]
    fn line_col_counts_chars() {
        let s = "あい\nうえお";
        assert_eq!(line_col(s, 0), (1, 1));
        assert_eq!(line_col(s, 3), (1, 2));
        assert_eq!(line_col(s, "あい\nう".len()), (2, 2));
        assert_eq!(line_col(s, 1), (1, 1), "文字の途中は前の文字の境目に丸める");
    }

    #[test]
    fn decode_strings() {
        assert_eq!(decode_str(r#""a\nb\"c\\d\/""#), "a\nb\"c\\d/");
        assert_eq!(decode_str(r#""\u3042\ud83d\ude00""#), "あ😀");
        assert_eq!(decode_str(r#""\ud83dx""#), "\u{FFFD}x");
        assert_eq!(decode_str(r#""plain""#), "plain");
        assert_eq!(decode_str(r#""\udc00a""#), "\u{FFFD}a");
    }

    #[test]
    fn decode_with_limit_stops_between_escapes() {
        let raw = r#""\u3042\u3044\ud83d\ude00""#;
        assert_eq!(decode_str_limit(raw, 2), ("あい".to_string(), true));
        assert_eq!(decode_str_limit(raw, 3), ("あい😀".to_string(), false));
        assert_eq!(decode_str_limit(raw, 9), ("あい😀".to_string(), false));
        assert_eq!(decode_str_limit(r#""""#, 0), (String::new(), false));
    }

    #[test]
    fn key_units_keep_lone_surrogates_apart() {
        assert_eq!(key_units(r#""a""#), key_units(r#""\u0061""#));
        assert_ne!(key_units(r#""\ud800""#), key_units(r#""\ud801""#));
        assert_eq!(key_units(r#""\ud83d\ude00""#), key_units("\"😀\""));
        assert_eq!(decode_str(r#""\ud800""#), decode_str(r#""\ud801""#), "表示ではどちらも U+FFFD");
    }
}
