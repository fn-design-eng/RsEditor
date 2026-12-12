//! JSON のビュー (v2.0.0-dev101〜)。
//!
//! - `parse`: 自前の小さなパーサ。値ごとに原文のバイト範囲を持つ
//! - `view`: 解析結果を折りたためるツリーとして描く
//! - `edit`: ツリーでの編集 (原文の一部の置き換えとして作る)
//!
//! 表示モード (ソース・分割・ツリー) は Markdown と同じ `ViewMode` を使う。

use std::path::Path;

pub mod edit;
pub mod format;
pub mod parse;
pub mod source_hl;
pub mod view;

pub use view::JsonView;

use crate::markdown::ViewMode;
use parse::{key_units, JsonDoc, NONE};

/// JSON として扱うファイルか (拡張子 `.json`・`.jsonc`・`.geojson`、大文字小文字を区別しない)
pub fn is_json(path: Option<&Path>) -> bool {
    ext(path).is_some_and(|e| ["json", "jsonc", "geojson"].iter().any(|x| e.eq_ignore_ascii_case(x)))
}

/// コメントと末尾の余分な `,` を受け付けるファイルか (`.jsonc`)
pub fn is_lenient(path: Option<&Path>) -> bool {
    ext(path).is_some_and(|e| e.eq_ignore_ascii_case("jsonc"))
}

fn ext(path: Option<&Path>) -> Option<&str> {
    path.and_then(|p| p.extension()).and_then(|e| e.to_str())
}

/// JSON のタブでの、表示モードの名前 (プレビューは「ツリー」と呼ぶ)
pub fn mode_label(m: ViewMode) -> &'static str {
    match m {
        ViewMode::Preview => "ツリー",
        _ => m.label(),
    }
}

/// パスの 1 段。キーは戻した文字の UTF-16 の並び (対になっていないサロゲートも区別するため)
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Seg {
    Key(Vec<u16>),
    Index(u32),
}

/// 根から `n` までの段
pub fn segs_of(doc: &JsonDoc, src: &str, n: u32) -> Vec<Seg> {
    let mut v = Vec::new();
    let mut cur = n;
    while cur != NONE {
        let node = &doc.nodes[cur as usize];
        if node.parent == NONE {
            break;
        }
        v.push(seg_of(doc, src, cur));
        cur = node.parent;
    }
    v.reverse();
    v
}

/// 親から見た `n` の段 (根では使わない)
pub fn seg_of(doc: &JsonDoc, src: &str, n: u32) -> Seg {
    let node = &doc.nodes[n as usize];
    match node.key_span() {
        Some(k) => Seg::Key(key_units(&src[k])),
        None => Seg::Index(node.index),
    }
}

/// パスの 1 段を `$.a.b[3]["x y"]` の形で足す
pub fn push_seg(out: &mut String, s: &Seg) {
    match s {
        Seg::Index(i) => {
            out.push('[');
            out.push_str(&i.to_string());
            out.push(']');
        }
        Seg::Key(k) => {
            // `.名前` で書けるか (英字・_・$ で始まり、英数字・_・$ だけ)。ASCII だけなので、
            // UTF-16 のコード単位のまま調べる (長いキーでも、文字の一覧を別に作らない)
            let ident_unit = |i: usize, u: u16| {
                u < 0x80 && {
                    let c = u as u8 as char;
                    c == '_' || c == '$' || if i == 0 { c.is_ascii_alphabetic() } else { c.is_ascii_alphanumeric() }
                }
            };
            if !k.is_empty() && k.iter().enumerate().all(|(i, &u)| ident_unit(i, u)) {
                out.push('.');
                out.extend(k.iter().map(|&u| u as u8 as char));
            } else {
                out.push('[');
                push_json_string(out, k);
                out.push(']');
            }
        }
    }
}

/// `$.a.b[3]` の形のパス
pub fn path_string(segs: &[Seg]) -> String {
    let mut s = String::from("$");
    for x in segs {
        push_seg(&mut s, x);
    }
    s
}

/// UTF-16 の並びを JSON の文字列 (両端の `"` を含む) として、先頭から順に書く。
/// 対になっていないサロゲートは `\uD800` の形
fn push_json_string(out: &mut String, units: &[u16]) {
    out.push('"');
    for r in char::decode_utf16(units.iter().copied()) {
        let c = match r {
            Ok(c) => c,
            Err(e) => {
                out.push_str(&format!("\\u{:04X}", e.unpaired_surrogate()));
                continue;
            }
        };
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn json_extensions() {
        let j = |s: &str| is_json(Some(&PathBuf::from(s)));
        assert!(j(r"D:\x\a.json"));
        assert!(j(r"D:\x\a.JSON"));
        assert!(j(r"D:\x\a.jsonc"));
        assert!(j(r"D:\x\a.geojson"));
        assert!(!j(r"D:\x\a.json.txt"));
        assert!(!j(r"D:\x\json"));
        assert!(!j(r"D:\x\a.jsonl"));
        assert!(!is_json(None));
        assert!(is_lenient(Some(&PathBuf::from(r"D:\x\a.JsonC"))));
        assert!(!is_lenient(Some(&PathBuf::from(r"D:\x\a.json"))));
    }

    #[test]
    fn paths_round_trip() {
        let s = r#"{"a": [1, {"b c": true, "d": 2}], "\u0041": 0}"#;
        let doc = parse::parse(s, Default::default()).unwrap();
        // "a" の中の 2 番目の要素の "b c"
        let a = doc.children(0).next().unwrap();
        let obj = doc.children(a).nth(1).unwrap();
        let bc = doc.children(obj).next().unwrap();
        let segs = segs_of(&doc, s, bc);
        assert_eq!(segs, vec![key("a"), Seg::Index(1), key("b c")]);
        assert_eq!(path_string(&segs), r#"$.a[1]["b c"]"#);
        assert_eq!(path_string(&[key("x\"y")]), r#"$["x\"y"]"#);
        assert_eq!(path_string(&[key("改行\nあ")]), r#"$["改行\nあ"]"#);
    }

    fn key(s: &str) -> Seg {
        Seg::Key(s.encode_utf16().collect())
    }

    /// 対になっていないサロゲートのキーと「�」のキーは、別のパスになる
    #[test]
    fn lone_surrogate_keys_have_distinct_paths() {
        let s = r#"{"\uD800": 1, "�": 2, "😀": 3}"#;
        let doc = parse::parse(s, Default::default()).unwrap();
        let p: Vec<String> = doc.children(0).map(|c| path_string(&segs_of(&doc, s, c))).collect();
        assert_eq!(p, [r#"$["\uD800"]"#, "$[\"\u{FFFD}\"]", "$[\"😀\"]"]);
    }

    #[test]
    fn mode_labels() {
        assert_eq!(mode_label(ViewMode::Preview), "ツリー");
        assert_eq!(mode_label(ViewMode::Split), "分割");
        assert_eq!(mode_label(ViewMode::Source), "ソース");
    }
}
