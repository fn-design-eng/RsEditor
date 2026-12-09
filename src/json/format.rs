//! JSON の整形・圧縮。
//!
//! 原文の字句 (括弧・`,`・`:`・文字列・数値・true/false/null・コメント) をそのまま並べ直すだけなので、
//! 数値の書き方 (`1.0`・`1e10`)、キーの順、文字列のエスケープ、コメントは変わらない。
//! 先に解析して、誤りがあれば何もしない。
//! 字句は 1 つずつ取り出して書き (全部を並べた表は作らない)、結果の大きさは書く前に確かめる。

use super::parse::{self, line_col, Opts, ParseError};

/// 整形・圧縮する本文の大きさの上限 (バイト)。解析で値ごとに表を作るので、これより大きいとメモリが足りなくなる
pub const MAX_INPUT_BYTES: usize = 32 * 1024 * 1024;

/// 整形・圧縮する本文の値の数の上限。解析の表は値 1 つにつき数十バイトなので、値の詰まった本文
/// (`[0,0,…]` など) は、バイト数の上限より先にこれで止める (ツリーの表と重なっても数百 MB に収める)
pub const MAX_VALUES: usize = 4_000_000;

/// 整形の結果の大きさの上限 (バイト)。Undo のためにさらに複製するので、メモリを使い切らないように
pub const MAX_OUTPUT_BYTES: usize = 256 * 1024 * 1024;

/// 整形のしかた
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    /// 空白 2 つで字下げ
    Spaces2,
    /// 空白 4 つで字下げ
    Spaces4,
    /// タブで字下げ
    Tab,
    /// 空白・改行を取り除いて 1 行にする
    Minify,
}

impl Style {
    fn indent(self) -> &'static str {
        match self {
            Style::Spaces2 => "  ",
            Style::Spaces4 => "    ",
            Style::Tab => "\t",
            Style::Minify => "",
        }
    }
}

/// 字句
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tok {
    Open(u8),
    Close(u8),
    Comma,
    Colon,
    /// 文字列・数値・true・false・null (原文の範囲)
    Atom(usize, usize),
    /// コメント (原文の範囲)。`own_line` は前の字句と同じ行に無い (前に改行がある・最初の字句)
    LineComment { s: usize, e: usize, own_line: bool },
    BlockComment { s: usize, e: usize, own_line: bool },
}

impl Tok {
    fn is_comment(self) -> bool {
        matches!(self, Tok::LineComment { .. } | Tok::BlockComment { .. })
    }
}

/// 字句を 1 つずつ取り出す (解析が通った本文だけを渡す)。(原文での書き始め, 字句) を返す
struct Tokens<'a> {
    b: &'a [u8],
    i: usize,
    /// 前の字句の後に改行があったか (最初は「ある」とみなす)
    newline: bool,
}

fn tokens(text: &str) -> Tokens<'_> {
    Tokens { b: text.as_bytes(), i: if text.starts_with('\u{FEFF}') { 3 } else { 0 }, newline: true }
}

impl Iterator for Tokens<'_> {
    type Item = (usize, Tok);

    fn next(&mut self) -> Option<(usize, Tok)> {
        let b = self.b;
        loop {
            let c = *b.get(self.i)?;
            match c {
                b'\n' => self.newline = true,
                b' ' | b'\t' | b'\r' => {}
                _ => break,
            }
            self.i += 1;
        }
        let s = self.i;
        let c = b[s];
        let t = match c {
            b'{' | b'[' => {
                self.i += 1;
                Tok::Open(c)
            }
            b'}' | b']' => {
                self.i += 1;
                Tok::Close(c)
            }
            b',' => {
                self.i += 1;
                Tok::Comma
            }
            b':' => {
                self.i += 1;
                Tok::Colon
            }
            b'/' if b.get(s + 1) == Some(&b'/') => {
                while self.i < b.len() && b[self.i] != b'\n' {
                    self.i += 1;
                }
                // 行末の \r はコメントに含めない
                let mut e = self.i;
                if e > s && b[e - 1] == b'\r' {
                    e -= 1;
                }
                Tok::LineComment { s, e, own_line: self.newline }
            }
            b'/' if b.get(s + 1) == Some(&b'*') => {
                self.i += 2;
                while self.i + 1 < b.len() && !(b[self.i] == b'*' && b[self.i + 1] == b'/') {
                    self.i += 1;
                }
                self.i = (self.i + 2).min(b.len());
                Tok::BlockComment { s, e: self.i, own_line: self.newline }
            }
            b'"' => {
                self.i += 1;
                while self.i < b.len() && b[self.i] != b'"' {
                    self.i += if b[self.i] == b'\\' { 2 } else { 1 };
                }
                self.i = (self.i + 1).min(b.len());
                Tok::Atom(s, self.i)
            }
            _ => {
                while self.i < b.len()
                    && !matches!(b[self.i], b' ' | b'\t' | b'\r' | b'\n' | b',' | b':' | b'{' | b'}' | b'[' | b']' | b'/')
                {
                    self.i += 1;
                }
                // 1 つだけの `/` など (解析が通った本文には無い) でも、必ず先へ進む
                if self.i == s {
                    self.i += self.b[s..].iter().skip(1).position(|&c| c & 0xC0 != 0x80).map_or(self.b.len() - s, |k| k + 1);
                }
                Tok::Atom(s, self.i)
            }
        };
        self.newline = false;
        Some((s, t))
    }
}

/// 整形・圧縮できなかった理由
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// 書き方の誤り (行・列は 1 から)
    Syntax { line: usize, col: usize, msg: String },
    /// コメントがあるので圧縮できない (1 行にするとコメントの後ろが消えてしまう)
    HasComments,
    /// 本文が大きすぎる
    InputTooLarge,
    /// 整形すると大きくなりすぎる (深い入れ子の字下げなど)
    TooLarge,
}

impl Error {
    /// 画面に出す文言
    pub fn message(&self) -> String {
        const MB: usize = 1024 * 1024;
        match self {
            Error::Syntax { line, col, msg } => format!("{line} 行 {col} 列: {msg}"),
            Error::HasComments => "コメントがあるため、圧縮できません (1 行にするとコメントの後ろが消えるため)".into(),
            Error::InputTooLarge => format!(
                "{} MB を超える本文や、値が {} 万個を超える本文は、整形・圧縮できません",
                MAX_INPUT_BYTES / MB,
                MAX_VALUES / 10_000
            ),
            Error::TooLarge => format!(
                "結果が {} MB を超えるため、整形できません (入れ子が深いと、字下げだけで大きくなります)",
                MAX_OUTPUT_BYTES / MB
            ),
        }
    }
}

/// 整形・圧縮の結果
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Formatted {
    pub text: String,
    /// カーソルの移り先 (整形前にカーソルがあった値の、整形後の書き始めのバイト位置)
    pub cursor: usize,
}

/// 大きさの上限を確かめながら書く
struct Sink {
    s: String,
    max: usize,
}

impl Sink {
    #[must_use]
    fn push_str(&mut self, x: &str) -> Option<()> {
        if self.s.len().checked_add(x.len())? > self.max {
            return None;
        }
        self.s.push_str(x);
        Some(())
    }

    #[must_use]
    fn push(&mut self, c: char) -> Option<()> {
        self.push_str(c.encode_utf8(&mut [0; 4]))
    }

    fn ends_with(&self, c: char) -> bool {
        self.s.ends_with(c)
    }

    fn len(&self) -> usize {
        self.s.len()
    }
}

/// 本文を整形・圧縮する。`cursor` は整形前のカーソルの文字位置 (大きさを確かめた後でバイト位置にする)
pub fn reformat(text: &str, lenient: bool, style: Style, cursor: usize) -> Result<Formatted, Error> {
    reformat_max(text, lenient, style, cursor, MAX_OUTPUT_BYTES)
}

fn reformat_max(text: &str, lenient: bool, style: Style, cursor: usize, max: usize) -> Result<Formatted, Error> {
    if text.len() > MAX_INPUT_BYTES {
        return Err(Error::InputTooLarge);
    }
    // カーソルの移り先: カーソルがあった値の書き始め (原文の位置)。整形では字句を並べ直すだけなので、
    // その位置から始まる字句を書いた所が、整形後の同じ値の書き始め
    let target = {
        // 値の数の上限は、解析が表に足す前に確かめる (値の詰まった本文で、表がメモリを使い切らないように)
        let opts = Opts { lenient, max_nodes: Some(MAX_VALUES) };
        let before = parse::parse(text, opts).map_err(|e| if e.too_many { Error::InputTooLarge } else { syntax(text, e) })?;
        // カーソルの文字位置をバイト位置にするのは、解析が通った後 (大きすぎる・誤りなら、本文をたどらない)
        let cursor = crate::search::char_to_byte(text, cursor);
        before.node_at(cursor).map(|k| before.head(k))
        // 解析の結果は、ここで手放す (書く間に持たない)
    };
    let mut out = Sink { s: String::with_capacity(text.len().min(max)), max };
    let too_large = Error::TooLarge;
    if text.starts_with('\u{FEFF}') {
        out.push('\u{FEFF}').ok_or(too_large.clone())?;
    }
    let mut at = None;
    if style == Style::Minify {
        if tokens(text).any(|(_, t)| t.is_comment()) {
            return Err(Error::HasComments);
        }
        for (s, t) in tokens(text) {
            if Some(s) == target {
                at = Some(out.len());
            }
            push_plain(&mut out, text, t).ok_or(too_large.clone())?;
        }
    } else {
        at = pretty(&mut out, text, style.indent(), target).ok_or(too_large.clone())?;
    }
    // 終わりの改行は、元にあれば 1 つ付ける
    if text.ends_with('\n') {
        out.push('\n').ok_or(too_large)?;
    }
    Ok(Formatted { text: out.s, cursor: at.unwrap_or(0) })
}

fn syntax(text: &str, e: ParseError) -> Error {
    let (line, col) = line_col(text, e.byte);
    Error::Syntax { line, col, msg: e.msg }
}

/// 括弧・`,`・`:`・値を、空白なしで書く
#[must_use]
fn push_plain(out: &mut Sink, text: &str, t: Tok) -> Option<()> {
    match t {
        Tok::Open(c) | Tok::Close(c) => out.push(c as char),
        Tok::Comma => out.push(','),
        Tok::Colon => out.push(':'),
        Tok::Atom(s, e) => out.push_str(&text[s..e]),
        Tok::LineComment { s, e, .. } | Tok::BlockComment { s, e, .. } => out.push_str(&text[s..e]),
    }
}

/// 字下げして書く。大きさの上限を超えるなら、途中でやめて `None`。
/// 原文の位置 `target` から始まる字句を書いた位置を返す
fn pretty(out: &mut Sink, text: &str, indent: &str, target: Option<usize>) -> Option<Option<usize>> {
    let base = out.len();
    let mut at = None;
    let mut level = 0usize;
    // 次の字句の前に改行して字下げするか
    let mut need_nl = false;
    // 行のコメントの後: 次に何を書く前でも (`,`・`:` の前でも) 改行が要る
    let mut must_nl = false;
    // 直前に書いたのが行の途中のブロックのコメントか (次の値の前に空白を入れる)
    let mut after_inline_comment = false;
    // 改行して字下げする。大きさの上限を超えるなら None
    let newline = |out: &mut Sink, level: usize| -> Option<()> {
        let total = level.checked_mul(indent.len())?.checked_add(1)?.checked_add(out.len())?;
        if total > out.max {
            return None;
        }
        out.s.push('\n');
        for _ in 0..level {
            out.s.push_str(indent);
        }
        Some(())
    };
    let mut toks = tokens(text).peekable();
    while let Some((start, t)) = toks.next() {
        let started = out.len() > base;
        // 行のコメントの後は、閉じ括弧 (いつも改行する) 以外の字句の前で改行する
        let mut fresh_line = false;
        if must_nl && !matches!(t, Tok::Close(_)) {
            newline(out, level)?;
            must_nl = false;
            need_nl = false;
            fresh_line = true;
        }
        let mark = |out: &Sink, at: &mut Option<usize>| {
            if Some(start) == target {
                *at = Some(out.len());
            }
        };
        match t {
            Tok::Open(c) => {
                if need_nl {
                    newline(out, level)?;
                    need_nl = false;
                } else if after_inline_comment {
                    out.push(' ')?;
                }
                mark(out, &mut at);
                out.push(c as char)?;
                // 空のオブジェクト・配列は {} / [] のまま
                if matches!(toks.peek(), Some((_, Tok::Close(_)))) {
                    out.push(if c == b'{' { '}' } else { ']' })?;
                    toks.next();
                } else {
                    level += 1;
                    need_nl = true;
                }
            }
            Tok::Close(c) => {
                level = level.saturating_sub(1);
                newline(out, level)?;
                need_nl = false;
                must_nl = false;
                out.push(c as char)?;
            }
            Tok::Comma => {
                out.push(',')?;
                need_nl = true;
            }
            Tok::Colon => out.push_str(": ")?,
            Tok::Atom(s, e) => {
                if need_nl {
                    newline(out, level)?;
                    need_nl = false;
                } else if after_inline_comment {
                    out.push(' ')?;
                }
                mark(out, &mut at);
                out.push_str(&text[s..e])?;
            }
            Tok::LineComment { s, e, own_line } | Tok::BlockComment { s, e, own_line } => {
                let line_comment = matches!(t, Tok::LineComment { .. });
                if fresh_line {
                    // 行のコメントの後で改行したばかり
                } else if own_line && started {
                    // 前の字句と別の行にあったコメントは、その字下げの行に置く
                    // (閉じ括弧の直前のコメントは、中身と同じ深さ)
                    newline(out, level)?;
                } else if started && !out.ends_with(' ') {
                    out.push(' ')?;
                }
                out.push_str(&text[s..e])?;
                if line_comment {
                    must_nl = true;
                } else if own_line {
                    need_nl = true;
                }
            }
        }
        after_inline_comment = matches!(t, Tok::BlockComment { own_line: false, .. }) && !need_nl;
    }
    Some(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt(s: &str, style: Style) -> String {
        reformat(s, false, style, 0).unwrap().text
    }

    fn fmtc(s: &str, style: Style) -> String {
        reformat(s, true, style, 0).unwrap().text
    }

    #[test]
    fn pretty_keeps_tokens_as_written() {
        let s = r#"{"a":1.50,"b":[1e10,true,null,{}],"c":{"\u0041":"x\"y"},"d":[]}"#;
        assert_eq!(
            fmt(s, Style::Spaces2),
            "{\n  \"a\": 1.50,\n  \"b\": [\n    1e10,\n    true,\n    null,\n    {}\n  ],\n  \"c\": {\n    \"\\u0041\": \"x\\\"y\"\n  },\n  \"d\": []\n}"
        );
        assert_eq!(fmt("[1,[2]]", Style::Tab), "[\n\t1,\n\t[\n\t\t2\n\t]\n]");
        assert_eq!(fmt("[1]", Style::Spaces4), "[\n    1\n]");
        assert_eq!(fmt(" 1 ", Style::Spaces2), "1");
    }

    #[test]
    fn minify_and_round_trip() {
        let s = "{\n  \"a\" : [ 1 , 2 ],\n  \"b\": \"x y\"\n}\n";
        let m = fmt(s, Style::Minify);
        assert_eq!(m, "{\"a\":[1,2],\"b\":\"x y\"}\n", "終わりの改行は残す");
        // 整形して圧縮すると元の圧縮に戻る
        assert_eq!(fmt(&fmt(&m, Style::Spaces4), Style::Minify), m);
        // 同じものを整形しても変わらない
        let p = fmt(s, Style::Spaces2);
        assert_eq!(fmt(&p, Style::Spaces2), p);
    }

    #[test]
    fn errors_and_comments() {
        let e = reformat("{\"a\" 1}", false, Style::Spaces2, 0).unwrap_err();
        assert!(
            matches!(
                e,
                Error::Syntax {
                    line: 1,
                    col: 6,
                    ..
                }
            ),
            "{e:?}"
        );
        assert!(e.message().starts_with("1 行 6 列"));
        let e = reformat("// c\n[1]", true, Style::Minify, 0).unwrap_err();
        assert_eq!(e, Error::HasComments);
        assert!(
            reformat("// c\n[1]", false, Style::Spaces2, 0).is_err(),
            ".json のコメントは誤り"
        );
    }

    #[test]
    fn comments_are_kept_in_place() {
        let s = "// head\n{ /* a */ \"a\": [1, 2,], // tail\n  // own\n  \"b\": 3, }";
        let out = fmtc(s, Style::Spaces2);
        assert_eq!(
            out,
            "// head\n{ /* a */\n  \"a\": [\n    1,\n    2,\n  ], // tail\n  // own\n  \"b\": 3,\n}"
        );
        // 整形の結果をもう一度整形しても変わらず、解析も通る
        assert_eq!(fmtc(&out, Style::Spaces2), out);
        assert!(parse::parse(&out, Opts { lenient: true, ..Opts::default() }).is_ok());
        // 値の前の行の途中のコメント
        assert_eq!(
            fmtc("{\"a\": /* x */ 1}", Style::Spaces2),
            "{\n  \"a\": /* x */ 1\n}"
        );
        // CRLF の行のコメントに \r を含めない
        assert_eq!(
            fmtc("[1, // c\r\n2]", Style::Spaces2),
            "[\n  1, // c\n  2\n]"
        );
    }

    /// 行のコメントの後の `,`・`:` の前でも改行する (コメントに取り込まない)
    #[test]
    fn line_comment_before_comma_or_colon() {
        assert_eq!(
            fmtc("[1 // c\n,2]", Style::Spaces2),
            "[\n  1 // c\n  ,\n  2\n]"
        );
        assert_eq!(
            fmtc("{\"a\" // c\n:1}", Style::Spaces2),
            "{\n  \"a\" // c\n  : 1\n}"
        );
        assert_eq!(fmtc("[1 // c\n,]", Style::Spaces2), "[\n  1 // c\n  ,\n]");
        // 行のコメントが続いても、空行を挟まない
        assert_eq!(
            fmtc("[1, // a\n// b\n2]", Style::Spaces2),
            "[\n  1, // a\n  // b\n  2\n]"
        );
        for s in ["[1 // c\n,2]", "{\"a\" // c\n:1}", "[1 // c\n,]"] {
            let f = fmtc(s, Style::Tab);
            assert_eq!(fmtc(&f, Style::Tab), f, "整形を繰り返しても変わらない");
        }
    }

    /// 大きくなりすぎるなら、途中でやめる (字下げ・字句・終わりの改行のどれでも、上限を 1 バイトも超えない)
    #[test]
    fn too_large_is_refused() {
        let s = "[[[[1]]]]";
        let full = reformat(s, false, Style::Spaces4, 0).unwrap().text;
        assert!(reformat_max(s, false, Style::Spaces4, 0, full.len()).is_ok(), "ちょうどなら通る");
        assert_eq!(reformat_max(s, false, Style::Spaces4, 0, full.len() - 1), Err(Error::TooLarge));
        // 終わりの改行で超える
        let s2 = "[[[[1]]]]\n";
        assert_eq!(reformat_max(s2, false, Style::Spaces4, 0, full.len()), Err(Error::TooLarge));
        assert!(reformat_max(s2, false, Style::Spaces4, 0, full.len() + 1).is_ok());
        // 長い文字列・圧縮でも
        let long = format!("[\"{}\"]", "x".repeat(100));
        assert_eq!(reformat_max(&long, false, Style::Minify, 0, 50), Err(Error::TooLarge));
        assert_eq!(reformat_max(&long, false, Style::Spaces2, 0, 50), Err(Error::TooLarge));
        // 深い入れ子
        let n = 50_000;
        let deep = "[".repeat(n) + &"]".repeat(n);
        assert_eq!(reformat_max(&deep, false, Style::Spaces4, 0, 1 << 20), Err(Error::TooLarge));
        // 本文が大きすぎる・値が多すぎる
        let big = " ".repeat(MAX_INPUT_BYTES + 1);
        assert_eq!(reformat(&big, false, Style::Spaces2, 0), Err(Error::InputTooLarge));
        let many = format!("[{}0]", "0,".repeat(MAX_VALUES));
        assert!(many.len() <= MAX_INPUT_BYTES);
        assert_eq!(reformat(&many, false, Style::Minify, 0), Err(Error::InputTooLarge));
        // キーは数えない (メンバーが上限の半分を超えても、値の数が上限以下なら通す)
        let obj = format!("{{{}\"z\":0}}", (0..MAX_VALUES / 2 + 10).map(|i| format!("\"{i}\":0,")).collect::<String>());
        assert!(reformat_max(&obj, false, Style::Minify, 0, MAX_OUTPUT_BYTES).is_ok());
        // 書き方の誤りは、多すぎるとは言わない
        assert!(matches!(reformat("/", false, Style::Spaces2, 0), Err(Error::Syntax { .. })));
        assert_eq!(tokens("/ /").count(), 2, "1 つだけの / でも先へ進む");
    }

    #[test]
    fn bom_is_kept() {
        assert_eq!(fmt("\u{FEFF}[ 1 ]", Style::Minify), "\u{FEFF}[1]");
    }

    #[test]
    fn cursor_follows_the_same_value() {
        let s = r#"{"a":1,"b":[true,"x"]}"#;
        // "x" の中にカーソル
        let at = s.find("\"x\"").unwrap() + 1;
        let f = reformat(s, false, Style::Spaces2, at).unwrap();
        assert_eq!(&f.text[f.cursor..f.cursor + 3], "\"x\"");
        // メンバー "b" のキーの上 → 整形後も "b" のキーの先頭
        let f = reformat(s, false, Style::Spaces2, s.find("\"b\"").unwrap()).unwrap();
        assert_eq!(&f.text[f.cursor..f.cursor + 3], "\"b\"");
        // 外 (値の無い所) は先頭
        let f = reformat("  [1]", false, Style::Spaces2, 0).unwrap();
        assert_eq!(f.cursor, 0);        // カーソルは文字位置で受ける (前に全角の文字があっても、同じ値へ)
        let s = r#"{"あいう":1,"b":2}"#;
        let at = s.chars().position(|c| c == '2').unwrap();
        let f = reformat(s, false, Style::Spaces2, at).unwrap();
        assert!(f.text[f.cursor..].starts_with("\"b\": 2"), "{:?}", &f.text[f.cursor..]);
    }
}
