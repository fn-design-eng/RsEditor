//! JSON のソース (編集画面) の色分け。
//!
//! 文字の色だけを変える (字体・大きさは変えない) ので、カーソル位置や行の高さは変わらない。
//! 書きかけ・誤りのある本文でも色を付けられるよう、解析ではなく字句を 1 つずつ見る:
//! キー (後ろに `:` が続く文字列)・文字列・数値・true/false/null・コメント。括弧と `,`・`:` は色なし。

use std::ops::Range;

use eframe::egui::{Color32, Visuals};

/// これより大きい本文は色分けしない (毎フレームのレイアウトが重くなるのを避ける)
pub const MAX_BYTES: usize = 2 * 1024 * 1024;

/// 色を付ける範囲の数の上限。範囲ごとにレイアウトの区切りが増え、毎フレームの重ね合わせと
/// egui のハッシュが重くなる (2 MB の値の詰まった JSON で 36 万個・1 フレーム 150 ms ほど)。
/// 超えたら色分けしない (3 万個で 1 フレーム 10 ms ほど)
pub const MAX_SPANS: usize = 30_000;

/// ツリーとソースで共通の色
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub key: Color32,
    pub string: Color32,
    pub number: Color32,
    /// true・false・null
    pub lit: Color32,
    pub comment: Color32,
    pub weak: Color32,
}

impl Palette {
    pub fn from_visuals(v: &Visuals) -> Palette {
        let weak = v.weak_text_color();
        if v.dark_mode {
            Palette {
                key: Color32::from_rgb(0x9C, 0xDC, 0xFE),
                string: Color32::from_rgb(0xCE, 0x91, 0x78),
                number: Color32::from_rgb(0xB5, 0xCE, 0xA8),
                lit: Color32::from_rgb(0x56, 0x9C, 0xD6),
                comment: Color32::from_rgb(0x6A, 0x99, 0x55),
                weak,
            }
        } else {
            Palette {
                key: Color32::from_rgb(0x04, 0x51, 0xA5),
                string: Color32::from_rgb(0xA3, 0x15, 0x15),
                number: Color32::from_rgb(0x09, 0x86, 0x58),
                lit: Color32::from_rgb(0x00, 0x00, 0xFF),
                comment: Color32::from_rgb(0x00, 0x80, 0x00),
                weak,
            }
        }
    }
}

/// 色を付ける範囲 (昇順で重ならず、文字の境界で区切る)。`MAX_SPANS` を超えるなら `None`
pub fn colorize(text: &str, pal: &Palette) -> Option<Vec<(Range<usize>, Color32)>> {
    colorize_max(text, pal, MAX_SPANS)
}

fn colorize_max(text: &str, pal: &Palette, max: usize) -> Option<Vec<(Range<usize>, Color32)>> {
    let b = text.as_bytes();
    let mut out: Vec<(Range<usize>, Color32)> = Vec::new();
    let mut i = 0;
    // 後ろの `:` を探す (空白・改行・コメントを飛ばす)。キーかどうかの判定
    let colon_follows = |mut j: usize| -> bool {
        loop {
            match b.get(j) {
                Some(b' ' | b'\t' | b'\r' | b'\n') => j += 1,
                Some(b'/') if b.get(j + 1) == Some(&b'*') => {
                    j += 2;
                    while j < b.len() && !(b[j] == b'*' && b.get(j + 1) == Some(&b'/')) {
                        j += 1;
                    }
                    j = (j + 2).min(b.len());
                }
                Some(b'/') if b.get(j + 1) == Some(&b'/') => {
                    // 行コメントは行の終わりまで
                    while j < b.len() && b[j] != b'\n' {
                        j += 1;
                    }
                }
                Some(b':') => return true,
                _ => return false,
            }
        }
    };
    while i < b.len() {
        if out.len() > max {
            return None;
        }
        let c = b[i];
        let s = i;
        match c {
            b'"' => {
                // 閉じの `"` まで。閉じていなければ行の終わりまで (書きかけ)
                i += 1;
                while i < b.len() && b[i] != b'"' && b[i] != b'\n' {
                    i += if b[i] == b'\\' && b.get(i + 1).is_some_and(|&x| x != b'\n') { 2 } else { 1 };
                }
                if b.get(i) == Some(&b'"') {
                    i += 1;
                }
                let i2 = i.min(b.len());
                let color = if colon_follows(i2) { pal.key } else { pal.string };
                out.push((s..i2, color));
                i = i2;
            }
            b'/' if b.get(i + 1) == Some(&b'/') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                let e = if i > s && b[i - 1] == b'\r' { i - 1 } else { i };
                out.push((s..e, pal.comment));
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i < b.len() && !(b[i] == b'*' && b.get(i + 1) == Some(&b'/')) {
                    i += 1;
                }
                i = (i + 2).min(b.len());
                out.push((s..i, pal.comment));
            }
            b'-' | b'0'..=b'9' => {
                while i < b.len() && matches!(b[i], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
                    i += 1;
                }
                out.push((s..i, pal.number));
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
                if matches!(&text[s..i], "true" | "false" | "null") {
                    out.push((s..i, pal.lit));
                }
            }
            _ => {
                // 括弧・区切り・空白・そのほか (多バイト文字は文字ごと飛ばす)
                i += 1;
                while i < b.len() && !text.is_char_boundary(i) {
                    i += 1;
                }
            }
        }
    }
    (out.len() <= max).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pal() -> Palette {
        Palette::from_visuals(&Visuals::light())
    }

    fn spans(text: &str) -> Vec<(&str, Color32)> {
        colorize(text, &pal()).unwrap().into_iter().map(|(r, c)| (&text[r], c)).collect()
    }

    #[test]
    fn kinds() {
        let p = pal();
        let s = r#"{"a": "x", "n": -1.5e3, "t": [true, null, nope], "k" /* c */ : 1} // tail"#;
        assert_eq!(
            spans(s),
            vec![
                (r#""a""#, p.key),
                (r#""x""#, p.string),
                (r#""n""#, p.key),
                ("-1.5e3", p.number),
                (r#""t""#, p.key),
                ("true", p.lit),
                ("null", p.lit),
                (r#""k""#, p.key),
                ("/* c */", p.comment),
                ("1", p.number),
                ("// tail", p.comment),
            ]
        );
    }

    #[test]
    fn key_before_line_comment() {
        let p = pal();
        let s = "{\n  \"name\" // 名前\n  : \"RsEditor\"\n}";
        assert_eq!(
            spans(s),
            vec![(r#""name""#, p.key), ("// 名前", p.comment), (r#""RsEditor""#, p.string)]
        );
    }

    #[test]
    fn unfinished_and_odd_text() {
        let p = pal();
        // 閉じていない文字列は行の終わりまで。次の行は別に見る
        assert_eq!(spans("[\"ab\n1]"), vec![("\"ab", p.string), ("1", p.number)]);
        // エスケープの " は閉じとみなさない
        assert_eq!(spans(r#"["a\"b"]"#), vec![(r#""a\"b""#, p.string)]);
        // 末尾の \ でも外へ出ない・多バイト文字・閉じていないコメント
        for t in ["\"\\", "あ\"い\"う", "/* x", "\"", "/", "-", "{\"a\"\r\n:1}"] {
            for (r, _) in colorize(t, &p).unwrap() {
                assert!(r.start < r.end && r.end <= t.len() && t.is_char_boundary(r.start) && t.is_char_boundary(r.end), "{t:?}");
            }
        }
        assert_eq!(spans("{\"a\"\r\n:1}")[0], ("\"a\"", p.key));
        // 範囲は昇順で重ならない
        let s = "{\"a\":[1,\"b\",{\"c\":null}]} // x";
        let v = colorize(s, &p).unwrap();
        assert!(v.windows(2).all(|w| w[0].0.end <= w[1].0.start));
    }

    /// 範囲が多すぎるなら色分けしない
    #[test]
    fn too_many_spans() {
        let p = pal();
        assert_eq!(colorize_max("[1,2,3]", &p, 3).map(|v| v.len()), Some(3));
        assert!(colorize_max("[1,2,3,4]", &p, 3).is_none());
    }
}
