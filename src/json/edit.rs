//! ツリーでの編集 (値・キーの書き換え)。
//!
//! 編集は原文の一部の置き換え (`Splice`) として作る。置き換えるのはその値・キーの所だけで、
//! 周りの書式やコメントはそのまま残す。本文への反映 (と Ctrl+Z の履歴) は呼ぶ側で行う。

use std::ops::Range;

use super::parse::{self, decode_str, key_units, JsonDoc, Kind, Opts};

/// 原文の `range` を `text` に置き換える。`caret` は置き換えた後の本文のバイト位置 (カーソルを置く所)
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Splice {
    pub range: Range<usize>,
    pub text: String,
    pub caret: usize,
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

/// 入力欄の最初の中身と、エスケープのまま編集するか
/// (改行などの制御文字や、対になっていないサロゲートを含む文字列は、1 行の欄で崩さないよう `\n` の形のまま出す)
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
            Kind::String => Some(start_of_str(&src[node.span()])),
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
/// - キー・文字列の値: 打った文字をそのまま文字列にする (`raw` ならエスケープの形のまま読む)
/// - 数値・true/false/null の値: JSON の値として読めるものだけ受け付ける (`"abc"` と打てば文字列になる)
pub fn rewrite(doc: &JsonDoc, src: &str, n: u32, f: Field, input: &str, raw: bool) -> Result<Option<Splice>, String> {
    let node = &doc.nodes[n as usize];
    let (range, text) = match f {
        Field::Key => {
            let k = node.key_span().ok_or("キーがありません")?;
            (k, str_from_input(input, raw)?)
        }
        Field::Value => match node.kind {
            Kind::Object | Kind::Array => return Err("オブジェクト・配列はまとめて書き換えられません".into()),
            Kind::String => (node.span(), str_from_input(input, raw)?),
            _ => (node.span(), scalar_from_input(input)?),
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
    Ok(Some(Splice { range, text, caret }))
}

/// 数値・true/false/null の欄に打った文字を、JSON の値の原文にする
fn scalar_from_input(input: &str) -> Result<String, String> {
    let t = input.trim();
    if t.is_empty() {
        return Err("値を入れてください (null・true・false・数値、または \"文字\")".into());
    }
    match parse::parse(t, Opts::default()) {
        Ok(_) => Ok(t.to_string()),
        Err(e) => Err(format!("JSON の値として読めません: {}", e.msg)),
    }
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
        assert_eq!(start(&d, s, kids[0], Field::Value).unwrap(), Start { text: "x\\ty".into(), raw: true }, "タブは制御文字");
        assert_eq!(start(&d, s, kids[1], Field::Value).unwrap(), Start { text: "1.50".into(), raw: false });
        assert_eq!(start(&d, s, kids[2], Field::Value).unwrap(), Start { text: "改行\\n".into(), raw: true });
        assert_eq!(start(&d, s, kids[3], Field::Value).unwrap(), Start { text: "\\uD800".into(), raw: true });
        assert!(start(&d, s, kids[4], Field::Value).is_none(), "オブジェクトは書き換えない");
        assert!(start(&d, s, 0, Field::Key).is_none(), "根にキーは無い");
    }

    #[test]
    fn rewrite_values_and_keys() {
        let s = "{\n  \"a\": \"x\", // c\n  \"b\": 1\n}";
        assert_eq!(run(s, 1, Field::Value, "y \"q\" \\").unwrap(), "{\n  \"a\": \"y \\\"q\\\" \\\\\", // c\n  \"b\": 1\n}");
        assert_eq!(run(s, 1, Field::Key, "あ").unwrap(), "{\n  \"あ\": \"x\", // c\n  \"b\": 1\n}");
        assert_eq!(run(s, 2, Field::Value, " true ").unwrap(), "{\n  \"a\": \"x\", // c\n  \"b\": true\n}");
        assert_eq!(run(s, 2, Field::Value, "\"1\"").unwrap(), "{\n  \"a\": \"x\", // c\n  \"b\": \"1\"\n}", "引用符付きは文字列");
        assert_eq!(run(s, 2, Field::Value, "[]").unwrap(), "{\n  \"a\": \"x\", // c\n  \"b\": []\n}");
        assert!(run(s, 2, Field::Value, "True").unwrap_err().contains("読めません"));
        assert!(run(s, 2, Field::Value, "  ").unwrap_err().contains("値を入れて"));
        // 変わらなければ何もしない
        let d = doc(s);
        assert_eq!(rewrite(&d, s, 1, Field::Value, "x", false), Ok(None));
        // 置いたカーソルはメンバーのキーの先頭
        let sp = rewrite(&d, s, 2, Field::Value, "2", false).unwrap().unwrap();
        assert_eq!(&sp.apply_to(s)[sp.caret..sp.caret + 3], "\"b\"");
    }

    #[test]
    fn raw_strings_are_checked() {
        let s = "[\"a\\nb\"]";
        assert_eq!(run(s, 1, Field::Value, "a\\nc").unwrap(), "[\"a\\nc\"]");
        assert!(run(s, 1, Field::Value, "a\"b").unwrap_err().contains("エスケープ"));
        assert!(run(s, 1, Field::Value, "a\\").unwrap_err().contains("エスケープ"));
    }

    #[test]
    fn encode_controls() {
        assert_eq!(encode_str("a\u{1}\u{7f}é"), "\"a\\u0001\u{7f}é\"");
        assert_eq!(encode_str("\r\n\t\u{8}\u{c}"), "\"\\r\\n\\t\\b\\f\"");
    }
}
