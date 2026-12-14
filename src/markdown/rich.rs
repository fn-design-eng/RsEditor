//! プレビューでの Word 風の編集 (段落・見出し) のための、書式つきテキストのモデルと Markdown との変換。
//!
//! - `RichText`: 画面に出す・編集する文字列 (`text`) と、書式 (`runs`)、数式・画像 (`atoms`) を別々に持つ。
//!   `egui::TextEdit` には `text` だけを渡し、変更後に `apply_edit` で書式を追従させる
//! - `from_inlines`: 解析した行内要素 (`Inline`) から作る
//! - `to_markdown`: 書式つきテキストを Markdown に戻す。出力を再解析して元と同じになるか確かめ、
//!   ならない場合は別の書き方を試す (日本語の句読点の隣の `**` など)
//! - `heading_markdown`・`replace_block_source`: ブロックの原文の差し替え
//!
//! 位置はすべて **文字** の番号 (`TextEdit` の `CCursor` と同じ)。バイトの番号ではない。
//!
//! 制限: 段落の先頭と末尾の空白、強制改行の次の行の先頭の空白は Markdown では保存されない。
//! 段落内の原文の改行 (SoftBreak) は 1 行にまとめて書き戻す。リンクのタイトルは失われる。

// エディタ側 (次の段階) から使う項目が多いので、未使用の警告を出さない
#![allow(dead_code)]

use std::ops::Range;

use pulldown_cmark::{Event, Options, Parser, Tag};

use super::{BlockKind, Inline, Style};

/// 数式・画像を表す 1 文字 (OBJECT REPLACEMENT CHARACTER)
pub const ATOM_CHAR: char = '\u{FFFC}';

/// 1 文字ぶんの書式
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct RichStyle {
    pub strong: bool,
    pub emph: bool,
    pub strike: bool,
    pub code: bool,
    /// リンクの行き先 (文字ごとの書式に広げても複製しないよう、共有する)
    pub link: Option<std::sync::Arc<str>>,
    /// リンクの題 (なければ None)
    pub link_title: Option<std::sync::Arc<str>>,
    /// 行内の HTML の文字。そのまま書き戻し、エスケープしない
    pub raw_html: bool,
}

/// 書式の種類 (ツールバーの切り替え用)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attr {
    Strong,
    Emph,
    Strike,
    Code,
}

impl RichStyle {
    pub fn has(&self, attr: Attr) -> bool {
        match attr {
            Attr::Strong => self.strong,
            Attr::Emph => self.emph,
            Attr::Strike => self.strike,
            Attr::Code => self.code,
        }
    }

    pub fn set(&mut self, attr: Attr, on: bool) {
        match attr {
            Attr::Strong => self.strong = on,
            Attr::Emph => self.emph = on,
            Attr::Strike => self.strike = on,
            Attr::Code => self.code = on,
        }
    }
}

impl From<&Style> for RichStyle {
    fn from(s: &Style) -> Self {
        RichStyle {
            strong: s.strong,
            emph: s.emph,
            strike: s.strike,
            code: s.code,
            link: s.link.clone(),
            link_title: s.link.as_ref().and(s.link_title.clone()),
            raw_html: false,
        }
    }
}

/// 同じ書式が続く範囲 (`range` は文字の番号)
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    pub range: Range<usize>,
    pub style: RichStyle,
}

/// 文字 1 つぶんの数式・画像 (`text` の中では `ATOM_CHAR` 1 文字)
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Atom {
    Math { tex: String, display: bool },
    Image { url: String, alt: String, title: String },
    /// 脚注の参照 (`[^label]`)
    Footnote { label: String },
}

/// 書式つきテキスト。
/// - `text` は表示・編集する文字列そのもの。強制改行は `'\n'`
/// - `atoms[k]` は、`text` の中の k 番目の `ATOM_CHAR` に対応する
/// - `runs` は `text` のすべての文字をちょうど 1 回ずつ、順に覆い、隣り合う同じ書式は 1 つにまとめる
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RichText {
    pub text: String,
    pub runs: Vec<Run>,
    pub atoms: Vec<Atom>,
}

/// `apply_edit` の結果: 置き換えた範囲
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EditInfo {
    /// 変更の開始位置 (文字)
    pub start: usize,
    /// 消した文字数 (変更前の文字列での数)
    pub removed: usize,
    /// 入れた文字数 (`ATOM_CHAR` を取り除いた後の数)
    pub inserted: usize,
}

// ---------------------------------------------------------------------------
// 文字の分類 (CommonMark の flanking の判定用)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cls {
    Space,
    Punct,
    Word,
}

/// 句読点・記号か (ASCII の記号と、全角の句読点・括弧など)
fn is_punct(c: char) -> bool {
    if c.is_ascii() {
        return c.is_ascii_punctuation();
    }
    matches!(c as u32,
        0xA1 | 0xA7 | 0xAB | 0xB6 | 0xB7 | 0xBB | 0xBF
        | 0x2010..=0x2027
        | 0x2030..=0x205E
        | 0x3001..=0x3003
        | 0x3008..=0x3011
        | 0x3014..=0x301F
        | 0x3030 | 0x303D | 0x30A0 | 0x30FB
        | 0xFF01..=0xFF0F
        | 0xFF1A..=0xFF20
        | 0xFF3B..=0xFF40
        | 0xFF5B..=0xFF65)
}

fn cls_char(c: char) -> Cls {
    if c == ATOM_CHAR {
        Cls::Punct
    } else if c.is_whitespace() {
        Cls::Space
    } else if is_punct(c) {
        Cls::Punct
    } else {
        Cls::Word
    }
}

/// 日本語・中国語・全角の文字か (改行の詰めの判定用。view.rs と同じ)
fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x2E80..=0x2FDF
        | 0x3000..=0x30FF
        | 0x31F0..=0x31FF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xF900..=0xFAFF
        | 0xFF00..=0xFFEF
        | 0x20000..=0x2FFFF)
}

/// 段落内の改行を詰める (空) か空白にするか (view.rs の `softbreak_joiner` と同じ)
fn softbreak_joiner(prev: Option<char>, next: Option<char>) -> &'static str {
    match (prev, next) {
        (Some(a), Some(b)) if is_cjk(a) && is_cjk(b) => "",
        _ => " ",
    }
}

/// 行内の要素の端の文字 (view.rs の `edge_char` と同じ)
fn edge_char(inl: Option<&Inline>, last: bool) -> Option<char> {
    let s: &str = match inl? {
        Inline::Text { text, .. } => text,
        Inline::Image { .. } => return Some(if last { ']' } else { '[' }),
        Inline::Html(s) => s,
        _ => return None,
    };
    if last {
        s.chars().last()
    } else {
        s.chars().next()
    }
}

/// 改行の前後の要素の書式から、改行の文字の書式を決める (両側に共通する書式)
fn joint_style(prev: Option<&Inline>, next: Option<&Inline>) -> RichStyle {
    let st = |i: Option<&Inline>| match i {
        Some(Inline::Text { style, .. }) | Some(Inline::Image { style, .. }) => Some(RichStyle::from(style)),
        _ => None,
    };
    match (st(prev), st(next)) {
        (Some(a), Some(b)) => {
            let same = (&a.link, &a.link_title) == (&b.link, &b.link_title);
            RichStyle {
                strong: a.strong && b.strong,
                emph: a.emph && b.emph,
                strike: a.strike && b.strike,
                code: false,
                link: if same { a.link } else { None },
                link_title: if same { a.link_title } else { None },
                raw_html: false,
            }
        }
        _ => RichStyle::default(),
    }
}

/// `runs` (いま `*n` 文字ぶん) の後ろに、書式 `s` の文字を `k` 個足す (直前と同じ書式ならまとめる)
pub(crate) fn push_style(runs: &mut Vec<Run>, n: &mut usize, s: &RichStyle, k: usize) {
    if k == 0 {
        return;
    }
    match runs.last_mut() {
        Some(r) if r.range.end == *n && r.style == *s => r.range.end += k,
        _ => runs.push(Run { range: *n..*n + k, style: s.clone() }),
    }
    *n += k;
}

/// 文字ごとの書式から、まとめた `runs` を作る
pub(crate) fn build_runs(styles: &[RichStyle]) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    for (i, s) in styles.iter().enumerate() {
        match runs.last_mut() {
            Some(r) if r.style == *s => r.range.end = i + 1,
            _ => runs.push(Run { range: i..i + 1, style: s.clone() }),
        }
    }
    runs
}

/// 文字を入れる位置 `pos` での、書式の引き継ぎ。
/// - 強さ・斜体・取り消し線は `base` の文字から
/// - リンク・コードは、前後の文字が同じものを持つとき (その途中に入れるとき) だけ
/// - HTML は引き継がない
fn inherit(base: Option<&RichStyle>, prev: Option<&RichStyle>, next: Option<&RichStyle>) -> RichStyle {
    let Some(b) = base else { return RichStyle::default() };
    let (code, link, link_title) = match (prev, next) {
        (Some(p), Some(n)) if p.link.is_some() && (&p.link, &p.link_title) == (&n.link, &n.link_title) => {
            (p.code && n.code, p.link.clone(), p.link_title.clone())
        }
        (Some(p), Some(n)) => (p.code && n.code, None, None),
        _ => (false, None, None),
    };
    RichStyle { strong: b.strong, emph: b.emph, strike: b.strike, code, link, link_title, raw_html: false }
}

impl RichText {
    /// 書式なしの文字列から作る (`ATOM_CHAR` は取り除く)
    pub fn plain(text: &str) -> RichText {
        let t: String = text.chars().filter(|&c| c != ATOM_CHAR).collect();
        let n = t.chars().count();
        RichText { text: t, runs: build_runs(&vec![RichStyle::default(); n]), atoms: Vec::new() }
    }

    /// 行内要素から作る。改行 (SoftBreak) は、前後が日本語なら詰め、そうでなければ空白 1 つにする
    pub fn from_inlines(inlines: &[Inline]) -> RichText {
        let mut text = String::new();
        // 書式は塊ごとに持つ (文字ごとに書式を複製しない。長いリンクの行き先の文字が多くても記憶は増えない)
        let mut runs: Vec<Run> = Vec::new();
        let mut n = 0usize;
        let mut atoms: Vec<Atom> = Vec::new();
        for (i, inl) in inlines.iter().enumerate() {
            let prev = i.checked_sub(1).and_then(|p| inlines.get(p));
            let next = inlines.get(i + 1);
            match inl {
                Inline::Text { text: t, style } => {
                    let rs = RichStyle::from(style);
                    text.push_str(t);
                    push_style(&mut runs, &mut n, &rs, t.chars().count());
                }
                Inline::SoftBreak => {
                    let j = softbreak_joiner(edge_char(prev, true), edge_char(next, false));
                    if !j.is_empty() {
                        text.push_str(j);
                        push_style(&mut runs, &mut n, &joint_style(prev, next), 1);
                    }
                }
                Inline::HardBreak => {
                    text.push('\n');
                    push_style(&mut runs, &mut n, &joint_style(prev, next), 1);
                }
                Inline::Image { url, alt, title, style } => {
                    text.push(ATOM_CHAR);
                    push_style(&mut runs, &mut n, &RichStyle::from(style), 1);
                    atoms.push(Atom::Image { url: url.clone(), alt: alt.clone(), title: title.clone() });
                }
                Inline::Math { tex, display, style } => {
                    text.push(ATOM_CHAR);
                    push_style(&mut runs, &mut n, &RichStyle::from(style), 1);
                    atoms.push(Atom::Math { tex: tex.clone(), display: *display });
                }
                Inline::FootnoteRef(label) => {
                    text.push(ATOM_CHAR);
                    push_style(&mut runs, &mut n, &RichStyle::default(), 1);
                    atoms.push(Atom::Footnote { label: label.clone() });
                }
                Inline::Html(s) => {
                    let rs = RichStyle { raw_html: true, ..Default::default() };
                    text.push_str(s);
                    push_style(&mut runs, &mut n, &rs, s.chars().count());
                }
            }
        }
        RichText { text, runs, atoms }
    }

    /// 文字数
    pub fn char_len(&self) -> usize {
        self.text.chars().count()
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// 文字の番号をバイトの位置にする (範囲外なら末尾)
    pub fn char_to_byte(&self, idx: usize) -> usize {
        self.text.char_indices().nth(idx).map_or(self.text.len(), |(b, _)| b)
    }

    /// 文字ごとの書式 (長さは `char_len()`)。`runs` が覆っていない文字は既定の書式
    pub fn styles(&self) -> Vec<RichStyle> {
        let n = self.char_len();
        let mut v = vec![RichStyle::default(); n];
        for r in &self.runs {
            for i in r.range.start..r.range.end.min(n) {
                v[i] = r.style.clone();
            }
        }
        v
    }

    /// `runs` を整える (すべての文字を覆い、空の範囲を除き、隣り合う同じ書式をまとめる)
    pub fn normalize(&mut self) {
        let styles = self.styles();
        self.runs = build_runs(&styles);
    }

    fn rebuild(chars: &[char], styles: &[RichStyle], atoms: Vec<Atom>) -> RichText {
        RichText { text: chars.iter().collect(), runs: build_runs(styles), atoms }
    }

    // -----------------------------------------------------------------------
    // 編集
    // -----------------------------------------------------------------------

    /// `TextEdit` が `self.text` を `new_text` に変えたあとの、書式・数式・画像の追従。
    /// `apply_edit_with_cursor` でカーソルを渡さない版
    pub fn apply_edit(&mut self, new_text: &str, typing_style: Option<&RichStyle>) -> EditInfo {
        self.apply_edit_with_cursor(new_text, typing_style, None)
    }

    /// 前後の共通の部分から、置き換えた 1 か所 (消した文字・入れた文字) を求めて追従する。
    /// - 消した `ATOM_CHAR` の数式・画像は取り除く
    /// - 入れた文字の中の `ATOM_CHAR` (貼り付けなど) は **取り除く**。そのため、呼んだあとの `self.text` は
    ///   `new_text` と違うことがある (呼び出し側は `self.text` を `TextEdit` に戻すこと)
    /// - 入れた文字の書式は `typing_style` があればそれ、無ければ引き継ぎ:
    ///   強さ・斜体・取り消し線は挿入位置の前の文字 (先頭なら後ろの文字、置き換えなら消した最初の文字)、
    ///   リンク・コードは前後の文字が同じものを持つとき (その途中) だけ。HTML は引き継がない
    /// - `cursor_after` (編集後のカーソルの文字位置) を渡すと、同じ文字が続くときの曖昧さをなくせる
    pub fn apply_edit_with_cursor(
        &mut self,
        new_text: &str,
        typing_style: Option<&RichStyle>,
        cursor_after: Option<usize>,
    ) -> EditInfo {
        let old: Vec<char> = self.text.chars().collect();
        let new: Vec<char> = new_text.chars().collect();
        let max_common = old.len().min(new.len());
        let prefix = |limit: usize| old.iter().zip(new.iter()).take(limit).take_while(|(a, b)| a == b).count();
        let suffix = |limit: usize| {
            old.iter().rev().zip(new.iter().rev()).take(limit).take_while(|(a, b)| a == b).count()
        };
        let (p, s) = match cursor_after {
            Some(c) if c <= new.len() && new.len() - c <= max_common && old[old.len() - (new.len() - c)..] == new[c..] => {
                let s = new.len() - c;
                (prefix(max_common - s), s)
            }
            _ => {
                let p = prefix(max_common);
                (p, suffix(max_common - p))
            }
        };
        let del_end = old.len() - s;
        let ins_end = new.len() - s;

        let mut styles = self.styles();
        // 数式・画像: 消した分を取り除く
        let k0 = old[..p].iter().filter(|&&c| c == ATOM_CHAR).count();
        let kdel = old[p..del_end].iter().filter(|&&c| c == ATOM_CHAR).count();
        let a0 = k0.min(self.atoms.len());
        let a1 = (k0 + kdel).min(self.atoms.len());
        self.atoms.drain(a0..a1);

        let inserted: Vec<char> = new[p..ins_end].iter().copied().filter(|&c| c != ATOM_CHAR).collect();
        let style = match typing_style {
            Some(t) => t.clone(),
            None => {
                let prev = p.checked_sub(1).and_then(|i| styles.get(i));
                let next = styles.get(del_end);
                let base = if del_end > p { styles.get(p) } else { prev.or(next) };
                inherit(base, prev, next)
            }
        };
        let n_ins = inserted.len();
        styles.splice(p..del_end, std::iter::repeat(style).take(n_ins));
        let mut chars: Vec<char> = Vec::with_capacity(old.len() - (del_end - p) + n_ins);
        chars.extend_from_slice(&old[..p]);
        chars.extend_from_slice(&inserted);
        chars.extend_from_slice(&old[del_end..]);
        self.text = chars.iter().collect();
        self.runs = build_runs(&styles);
        EditInfo { start: p, removed: del_end - p, inserted: n_ins }
    }

    /// 書式を入れる・外す。範囲のすべての文字がもうその書式なら外し、そうでなければ全部に付ける。
    /// HTML の文字は対象にしない。`Code` は数式・画像にも付けない
    pub fn toggle(&mut self, range: Range<usize>, attr: Attr) {
        let mut styles = self.styles();
        let chars: Vec<char> = self.text.chars().collect();
        let (s, e) = (range.start.min(styles.len()), range.end.min(styles.len()));
        if s >= e {
            return;
        }
        let eligible = |i: usize| !styles[i].raw_html && !(attr == Attr::Code && chars[i] == ATOM_CHAR);
        let idx: Vec<usize> = (s..e).filter(|&i| eligible(i)).collect();
        if idx.is_empty() {
            return;
        }
        let all = idx.iter().all(|&i| styles[i].has(attr));
        for i in idx {
            styles[i].set(attr, !all);
        }
        self.runs = build_runs(&styles);
    }

    /// 範囲のリンクを付ける・外す (`None`)。HTML の文字は対象にしない。
    /// 行き先を変えるだけなら、リンクの題はそのまま残す
    /// 書式が変わったら `true`
    pub fn set_link(&mut self, range: Range<usize>, link: Option<String>) -> bool {
        let link: Option<std::sync::Arc<str>> = link.map(Into::into);
        let mut styles = self.styles();
        let (s, e) = (range.start.min(styles.len()), range.end.min(styles.len()));
        let mut changed = false;
        for st in styles[s.min(e)..e].iter_mut().filter(|x| !x.raw_html) {
            let title = if link.is_none() || st.link.is_none() { None } else { st.link_title.clone() };
            if st.link != link || st.link_title != title {
                changed = true;
                st.link = link.clone();
                st.link_title = title;
            }
        }
        if changed {
            self.runs = build_runs(&styles);
        }
        changed
    }

    /// 範囲のすべての (対象の) 文字が、その書式を持っているか。
    /// 範囲が空なら、その位置に入力したときに付く書式で答える (ツールバーの表示用)
    pub fn has(&self, range: Range<usize>, attr: Attr) -> bool {
        let styles = self.styles();
        let chars: Vec<char> = self.text.chars().collect();
        let (s, e) = (range.start.min(styles.len()), range.end.min(styles.len()));
        if s >= e {
            return self.typing_style_at(s).has(attr);
        }
        let mut any = false;
        for i in s..e {
            if styles[i].raw_html || (attr == Attr::Code && chars[i] == ATOM_CHAR) {
                continue;
            }
            any = true;
            if !styles[i].has(attr) {
                return false;
            }
        }
        any
    }

    /// 位置 `pos` に文字を入力したときに付く書式
    pub fn typing_style_at(&self, pos: usize) -> RichStyle {
        let styles = self.styles();
        let pos = pos.min(styles.len());
        let prev = pos.checked_sub(1).and_then(|i| styles.get(i));
        let next = styles.get(pos);
        inherit(prev.or(next), prev, next)
    }

    /// 範囲の共通の書式 (真偽は全部が持つときだけ true、リンクは全部同じときだけ)。
    /// 範囲が空なら `typing_style_at`
    pub fn style_at(&self, range: Range<usize>) -> RichStyle {
        let styles = self.styles();
        let (s, e) = (range.start.min(styles.len()), range.end.min(styles.len()));
        if s >= e {
            return self.typing_style_at(s);
        }
        let mut it = styles[s..e].iter().filter(|x| !x.raw_html);
        let Some(first) = it.next() else { return RichStyle::default() };
        let mut acc = first.clone();
        for x in it {
            acc.strong &= x.strong;
            acc.emph &= x.emph;
            acc.strike &= x.strike;
            acc.code &= x.code;
            if (&acc.link, &acc.link_title) != (&x.link, &x.link_title) {
                acc.link = None;
                acc.link_title = None;
            }
        }
        acc
    }

    /// 文字の位置で 2 つに分ける (Enter で段落を分けるとき)
    pub fn split_at(&self, idx: usize) -> (RichText, RichText) {
        let chars: Vec<char> = self.text.chars().collect();
        let styles = self.styles();
        let idx = idx.min(chars.len());
        let k = chars[..idx].iter().filter(|&&c| c == ATOM_CHAR).count().min(self.atoms.len());
        let (a1, a2) = self.atoms.split_at(k);
        (
            RichText::rebuild(&chars[..idx], &styles[..idx], a1.to_vec()),
            RichText::rebuild(&chars[idx..], &styles[idx..], a2.to_vec()),
        )
    }

    /// 2 つをつなぐ (Backspace で段落を合わせるとき)
    pub fn concat(a: &RichText, b: &RichText) -> RichText {
        let mut chars: Vec<char> = a.text.chars().collect();
        chars.extend(b.text.chars());
        let mut styles = a.styles();
        styles.extend(b.styles());
        let mut atoms = a.atoms.clone();
        atoms.extend(b.atoms.iter().cloned());
        RichText::rebuild(&chars, &styles, atoms)
    }
}

// ---------------------------------------------------------------------------
// Markdown への書き出し
// ---------------------------------------------------------------------------

/// 強制改行の書き方
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HardBreak {
    /// 行末の `\`
    Backslash,
    /// 行末の 2 つの空白
    Spaces,
}

/// 書き出しの流儀 (元の原文に合わせる)
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conventions {
    /// 斜体の記号 (`'*'` か `'_'`)
    pub emph_char: char,
    /// 強調の記号 (`"**"` か `"__"`)
    pub strong: &'static str,
    pub hard_break: HardBreak,
}

impl Default for Conventions {
    fn default() -> Self {
        Conventions { emph_char: '*', strong: "**", hard_break: HardBreak::Backslash }
    }
}

fn md_options() -> Options {
    Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS | Options::ENABLE_MATH
}

impl Conventions {
    /// ブロックの元の原文から、使われている書き方を調べる。見つからないものは既定
    /// (`*`・`**`・バックスラッシュ)
    pub fn detect(source: &str) -> Conventions {
        let mut c = Conventions::default();
        let (mut emph_seen, mut strong_seen, mut hb_seen) = (false, false, false);
        for (ev, range) in Parser::new_ext(source, md_options()).into_offset_iter() {
            match ev {
                Event::Start(Tag::Emphasis) if !emph_seen => {
                    emph_seen = true;
                    if source[range.start..].starts_with('_') {
                        c.emph_char = '_';
                    }
                }
                Event::Start(Tag::Strong) if !strong_seen => {
                    strong_seen = true;
                    if source[range.start..].starts_with("__") {
                        c.strong = "__";
                    }
                }
                Event::HardBreak if !hb_seen => {
                    hb_seen = true;
                    let s = source[range].trim_end_matches(['\r', '\n']);
                    c.hard_break = if s.ends_with('\\') { HardBreak::Backslash } else { HardBreak::Spaces };
                }
                _ => {}
            }
        }
        c
    }
}

/// 書き出しの途中の状態 (行の先頭か、行の先頭からの数字の数)
struct St {
    /// 今の行に、まだ空白以外の文字を書いていない
    at_start: bool,
    /// 行の先頭から、数字だけが続いている数 (`1.` の判定用)
    digits: usize,
}

/// 閉じる側の記号の右隣の情報
#[derive(Clone, Copy)]
struct Right {
    cls: Cls,
    /// すぐ右に、この記号の閉じる記号の列が続く (つながって 1 つの列になる)
    merge: Option<char>,
}

impl Right {
    fn eff(&self, c: char) -> Cls {
        match self.merge {
            Some(m) if m != c => Cls::Punct,
            _ => self.cls,
        }
    }
}

/// 記号 `c` の列が、開く側として使えるか (CommonMark の left-flanking)。
/// `left` は列の左隣、`first` は列の右隣 (中身の最初の文字)
fn can_open(c: char, left: Cls, first: Cls) -> bool {
    let lf = first != Cls::Space && (first != Cls::Punct || left != Cls::Word);
    if c == '_' {
        let rf = left != Cls::Space && (left != Cls::Punct || first != Cls::Word);
        lf && (!rf || left == Cls::Punct)
    } else {
        lf
    }
}

/// 記号 `c` の列が、閉じる側として使えるか (right-flanking)。
/// `last` は列の左隣 (中身の最後の文字)、`right` は列の右隣
fn can_close(c: char, last: Cls, right: Cls) -> bool {
    let rf = last != Cls::Space && (last != Cls::Punct || right != Cls::Word);
    if c == '_' {
        let lf = right != Cls::Space && (right != Cls::Punct || last != Cls::Word);
        rf && (!lf || right == Cls::Punct)
    } else {
        rf
    }
}

/// これまでの出力の末尾の、記号 `c` の列の左隣の文字の種類
fn left_from_out(out: &str, c: char) -> Cls {
    out.chars().rev().skip_while(|&x| x == c).next().map_or(Cls::Space, cls_char)
}

/// 文字の並びの `&...;` が、文字参照に見えるか
fn entity_ahead(rest: &[char]) -> bool {
    let mut m = 0;
    if rest.first() == Some(&'#') {
        m = 1;
    }
    let start = m;
    while m < rest.len() && m < 33 && rest[m].is_ascii_alphanumeric() {
        m += 1;
    }
    m > start && rest.get(m) == Some(&';')
}

/// 普通の文字を、そのまま表示される形で書く (記号は必要なところだけ `\` で打ち消す)
fn escape_plain(chars: &[char], st: &mut St, multi_line: bool, out: &mut String) {
    let n = chars.len();
    for k in 0..n {
        let c = chars[k];
        let prev = if k > 0 { Some(chars[k - 1]) } else { None };
        let next = chars.get(k + 1).copied();
        let ws_next = next.map_or(true, |x| x.is_whitespace());
        let esc = match c {
            '\\' => next.map_or(true, |x| x.is_ascii_punctuation()),
            '*' | '~' => st.at_start || !(prev.is_some_and(|x| x.is_whitespace()) && next.is_some_and(|x| x.is_whitespace())),
            '_' => {
                st.at_start
                    || !match (prev, next) {
                        (Some(a), Some(b)) => {
                            (a.is_alphanumeric() && b.is_alphanumeric()) || (a.is_whitespace() && b.is_whitespace())
                        }
                        _ => false,
                    }
            }
            '`' | '[' | ']' | '$' => true,
            '<' => next.is_some_and(|x| x.is_ascii_alphabetic() || matches!(x, '/' | '!' | '?')),
            '>' => st.at_start,
            '|' => multi_line,
            '#' => {
                st.at_start && {
                    let mut m = k;
                    while m < n && chars[m] == '#' {
                        m += 1;
                    }
                    m >= n || chars[m].is_whitespace()
                }
            }
            '-' | '+' | '=' => st.at_start && (ws_next || next == Some(c)),
            '.' | ')' => (1..=9).contains(&st.digits) && ws_next,
            '&' => entity_ahead(&chars[k + 1..]),
            _ => false,
        };
        if esc {
            out.push('\\');
        }
        out.push(c);
        if c == ' ' || c == '\t' {
            st.digits = 0;
        } else if c.is_ascii_digit() {
            if st.at_start || st.digits > 0 {
                st.digits += 1;
            }
            st.at_start = false;
        } else {
            st.at_start = false;
            st.digits = 0;
        }
    }
}

/// 画像・リンクの行き先を `(...)` の中に書く形にする
pub(crate) fn dest(url: &str) -> String {
    if url.is_empty() {
        return "<>".to_string();
    }
    let mut depth: i32 = 0;
    let mut max_depth: i32 = 0;
    let mut balanced = true;
    for c in url.chars() {
        match c {
            '(' => {
                depth += 1;
                max_depth = max_depth.max(depth);
            }
            ')' => {
                depth -= 1;
                if depth < 0 {
                    balanced = false;
                }
            }
            _ => {}
        }
    }
    // 括弧の入れ子が深いと、`<>` で囲まない書き方では読めない (読む側の深さの上限)
    let angle = url.chars().any(|c| c.is_whitespace() || c.is_control())
        || !balanced
        || depth != 0
        || max_depth > 8
        || url.starts_with('<');
    let mut s = String::new();
    if angle {
        s.push('<');
    }
    let mut it = url.char_indices().peekable();
    while let Some((b, c)) = it.next() {
        let next = it.peek().map(|&(_, x)| x);
        match c {
            '<' | '>' if angle => {
                s.push('\\');
                s.push(c);
            }
            // 句読点の前・最後の `\` は、続く文字や閉じ括弧をエスケープしないように重ねる
            // (改行は `&#10;` と書くので、その前の `\` も重ねる)
            '\\' if next.is_none_or(|x| x.is_ascii_punctuation() || x == '\n' || x == '\r') => s.push_str("\\\\"),
            // 文字参照に見える `&` (`&amp;` など) は、読み直したときに変わらないようにエスケープする
            '&' if entity_like(&url[b + 1..]) => s.push_str("\\&"),
            // 改行は文字参照にする (表のセルの中でも行が分かれないように)
            '\n' => s.push_str("&#10;"),
            '\r' => s.push_str("&#13;"),
            _ => s.push(c),
        }
    }
    if angle {
        s.push('>');
    }
    s
}

/// コードの範囲を書く (中のバッククォートの列より長い囲みにする)
fn write_code_span(content: &str, out: &mut String) {
    // 異なる長さが 1..k まで揃う場合も、囲みの候補ごとに全文の列を探し直さない。
    let mut runs = std::collections::HashSet::new();
    let mut cur = 0;
    for c in content.chars() {
        if c == '`' {
            cur += 1;
        } else if cur > 0 {
            runs.insert(cur);
            cur = 0;
        }
    }
    if cur > 0 {
        runs.insert(cur);
    }
    let mut k = 1;
    while runs.contains(&k) {
        k += 1;
    }
    let fence = "`".repeat(k);
    let pad = content.starts_with('`')
        || content.ends_with('`')
        || (content.starts_with(' ') && content.ends_with(' ') && content.chars().any(|c| c != ' '));
    out.push_str(&fence);
    if pad {
        out.push(' ');
    }
    out.push_str(content);
    if pad {
        out.push(' ');
    }
    out.push_str(&fence);
}

/// 書き出しの作業用の入れ物
struct Gen<'a> {
    chars: Vec<char>,
    sty: Vec<RichStyle>,
    /// `ATOM_CHAR` の文字ごとの、`atoms` の番号
    atom_of: Vec<usize>,
    atoms: &'a [Atom],
    emph: char,
    strong: char,
    hard_break: HardBreak,
    /// 開く・閉じる記号が使えない端の句読点を、記号の外に出す
    shrink: bool,
    /// 取り消し線・太字・斜体を HTML のタグ (`<s>`・`<b>`・`<i>`) で書く
    /// (記号では書けない、日本語の約物の前後の太字などのため)
    html: bool,
    multi_line: bool,
}

impl<'a> Gen<'a> {
    fn new(r: &'a RichText, conv: &Conventions, shrink: bool, html: bool) -> Gen<'a> {
        let chars: Vec<char> = r.text.chars().collect();
        let sty = r.styles();
        let mut atom_of = vec![usize::MAX; chars.len()];
        let mut k = 0;
        for (i, &c) in chars.iter().enumerate() {
            if c == ATOM_CHAR && !sty[i].raw_html {
                atom_of[i] = k;
                k += 1;
            }
        }
        let multi_line = chars.iter().enumerate().any(|(i, &c)| c == '\n' && !sty[i].raw_html);
        Gen {
            chars,
            sty,
            atom_of,
            atoms: &r.atoms,
            emph: conv.emph_char,
            strong: conv.strong.chars().next().unwrap_or('*'),
            hard_break: conv.hard_break,
            shrink,
            html,
            multi_line,
        }
    }

    fn is_ws(&self, i: usize) -> bool {
        !self.sty[i].raw_html && self.chars[i].is_whitespace()
    }

    fn code_flag(&self, i: usize) -> bool {
        self.sty[i].code && self.chars[i] != ATOM_CHAR && !self.sty[i].raw_html
    }

    /// 入れ子の段 (0: リンク, 1: 取り消し線, 2: 強調, 3: 斜体, 4: コード) の書式が、i 文字目で付いているか
    fn on(&self, level: usize, i: usize) -> bool {
        match level {
            0 => self.sty[i].link.is_some(),
            1 => self.sty[i].strike,
            2 => self.sty[i].strong,
            3 => self.sty[i].emph,
            _ => self.code_flag(i),
        }
    }

    fn same_key(&self, level: usize, a: usize, b: usize) -> bool {
        match level {
            0 => (&self.sty[a].link, &self.sty[a].link_title) == (&self.sty[b].link, &self.sty[b].link_title),
            _ => self.on(level, a) == self.on(level, b),
        }
    }

    fn delim_char(&self, level: usize) -> char {
        match level {
            1 => '~',
            2 => self.strong,
            3 => self.emph,
            _ => '`',
        }
    }

    /// i 文字目が、記号 `c` の内側の最初の文字として見える種類 (さらに内側の記号があればそれ)
    fn inner_cls(&self, level: usize, i: usize, c: char) -> Cls {
        for lv in (level + 1)..=4 {
            if self.on(lv, i) {
                let d = self.delim_char(lv);
                if lv == 4 || d != c {
                    return Cls::Punct;
                }
            }
        }
        cls_char(self.chars[i])
    }

    /// j 文字目から別のまとまりが始まるときの、その最初の出力の種類
    fn follow_cls(&self, j: usize, level: usize) -> Cls {
        if (level..=4).any(|lv| self.on(lv, j)) {
            Cls::Punct
        } else {
            cls_char(self.chars[j])
        }
    }

    fn hard_break(&self, st: &mut St, out: &mut String) {
        match self.hard_break {
            HardBreak::Backslash => out.push_str("\\\n"),
            HardBreak::Spaces => out.push_str("  \n"),
        }
        st.at_start = true;
        st.digits = 0;
    }

    fn emit(&self, st: &mut St, lo: usize, hi: usize, level: usize, right: Right, out: &mut String) {
        if lo >= hi {
            return;
        }
        if level >= 5 {
            self.leaf(st, lo, hi, out);
            return;
        }
        let mut i = lo;
        while i < hi {
            let mut j = i + 1;
            while j < hi && self.same_key(level, i, j) {
                j += 1;
            }
            let r = if j == hi { right } else { Right { cls: self.follow_cls(j, level), merge: None } };
            self.group(st, i, j, level, r, out);
            i = j;
        }
    }

    fn group(&self, st: &mut St, lo: usize, hi: usize, level: usize, right: Right, out: &mut String) {
        match level {
            0 => match &self.sty[lo].link {
                None => self.emit(st, lo, hi, 1, right, out),
                Some(url) => {
                    // `!` の直後の `[` は画像になるので、`!` を打ち消す
                    if out.ends_with('!') && !out.ends_with("\\!") {
                        out.pop();
                        out.push_str("\\!");
                    }
                    out.push('[');
                    st.at_start = false;
                    self.emit(st, lo, hi, 1, Right { cls: Cls::Punct, merge: None }, out);
                    out.push_str("](");
                    out.push_str(&dest(url));
                    if let Some(t) = self.sty[lo].link_title.as_deref().filter(|t| !t.is_empty()) {
                        out.push_str(" \"");
                        out.push_str(&escape_title(t));
                        out.push('"');
                    }
                    out.push(')');
                    st.at_start = false;
                }
            },
            1..=3 => {
                if self.on(level, lo) {
                    self.wrap(st, lo, hi, level, right, out);
                } else {
                    self.emit(st, lo, hi, level + 1, right, out);
                }
            }
            _ => {
                if self.code_flag(lo) {
                    self.code_span(st, lo, hi, out);
                } else {
                    self.emit(st, lo, hi, 5, right, out);
                }
            }
        }
    }

    /// 取り消し線・強調・斜体の記号で囲む。端の空白は記号の外に出す
    fn wrap(&self, st: &mut St, lo: usize, hi: usize, level: usize, right: Right, out: &mut String) {
        if self.html {
            let tag = match level {
                1 => "s",
                2 => "b",
                _ => "i",
            };
            out.push_str(&format!("<{tag}>"));
            st.at_start = false;
            self.emit(st, lo, hi, level + 1, Right { cls: Cls::Punct, merge: None }, out);
            out.push_str(&format!("</{tag}>"));
            st.at_start = false;
            return;
        }
        let pref = self.delim_char(level);
        let dlen = if level == 3 { 1 } else { 2 };
        let cands: Vec<char> = if pref == '_' { vec!['_', '*'] } else { vec![pref] };
        let (mut a, mut b) = (lo, hi);
        let trim = |a: &mut usize, b: &mut usize| {
            while *a < *b && self.is_ws(*a) {
                *a += 1;
            }
            while *b > *a && self.is_ws(*b - 1) {
                *b -= 1;
            }
        };
        trim(&mut a, &mut b);
        let mut chosen: Option<char> = None;
        let mut rg_eff = Cls::Space;
        while a < b {
            let (mut open_any, mut close_any) = (false, false);
            let mut found = None;
            for &ch in &cands {
                let left = if a > lo { cls_char(self.chars[a - 1]) } else { left_from_out(out, ch) };
                let rg = if b < hi { cls_char(self.chars[b]) } else { right.eff(ch) };
                let o = can_open(ch, left, self.inner_cls(level, a, ch));
                let cl = can_close(ch, self.inner_cls(level, b - 1, ch), rg);
                open_any |= o;
                close_any |= cl;
                if o && cl {
                    found = Some((ch, rg));
                    break;
                }
            }
            if let Some((ch, rg)) = found {
                chosen = Some(ch);
                rg_eff = rg;
                break;
            }
            if !self.shrink {
                // 使えなくても、好みの記号で書く (再解析の確認で見つかる)
                let rg = if b < hi { cls_char(self.chars[b]) } else { right.eff(pref) };
                chosen = Some(pref);
                rg_eff = rg;
                break;
            }
            if !open_any && cls_char(self.chars[a]) == Cls::Punct {
                a += 1;
            } else if !close_any && cls_char(self.chars[b - 1]) == Cls::Punct {
                b -= 1;
            } else if open_any && close_any {
                let rg = if b < hi { cls_char(self.chars[b]) } else { right.eff(pref) };
                chosen = Some(pref);
                rg_eff = rg;
                break;
            } else {
                break;
            }
            trim(&mut a, &mut b);
        }
        let Some(ch) = chosen else {
            // 囲めない (中身が空白・句読点だけ): 書式なしで書く
            self.emit(st, lo, hi, level + 1, right, out);
            return;
        };
        let d: String = std::iter::repeat(ch).take(dlen).collect();
        self.emit(st, lo, a, level + 1, Right { cls: Cls::Punct, merge: None }, out);
        out.push_str(&d);
        st.at_start = false;
        self.emit(st, a, b, level + 1, Right { cls: rg_eff, merge: Some(ch) }, out);
        out.push_str(&d);
        st.at_start = false;
        self.emit(st, b, hi, level + 1, right, out);
    }

    fn code_span(&self, st: &mut St, lo: usize, hi: usize, out: &mut String) {
        let mut start = lo;
        for i in lo..=hi {
            if i == hi || self.chars[i] == '\n' {
                if i > start {
                    let s: String = self.chars[start..i].iter().collect();
                    write_code_span(&s, out);
                    st.at_start = false;
                }
                if i < hi {
                    self.hard_break(st, out);
                }
                start = i + 1;
            }
        }
    }

    fn atom(&self, i: usize, out: &mut String) {
        match self.atoms.get(self.atom_of[i]) {
            Some(Atom::Math { tex, display }) => {
                let d = if *display { "$$" } else { "$" };
                out.push_str(d);
                out.push_str(tex);
                out.push_str(d);
            }
            Some(Atom::Image { url, alt, title }) => {
                let a: Vec<char> = alt.chars().collect();
                let mut esc = String::new();
                escape_plain(&a, &mut St { at_start: false, digits: 0 }, false, &mut esc);
                out.push_str("![");
                out.push_str(&esc);
                out.push_str("](");
                out.push_str(&dest(url));
                if !title.is_empty() {
                    out.push_str(" \"");
                    out.push_str(&escape_title(title));
                    out.push('"');
                }
                out.push(')');
            }
            Some(Atom::Footnote { label }) => {
                out.push_str("[^");
                out.push_str(label);
                out.push(']');
            }
            None => {}
        }
    }

    /// 書式の記号の内側の、普通の文字・数式・画像・HTML・強制改行
    fn leaf(&self, st: &mut St, lo: usize, hi: usize, out: &mut String) {
        let special = |i: usize| self.sty[i].raw_html || self.chars[i] == '\n' || self.atom_of[i] != usize::MAX;
        let mut i = lo;
        while i < hi {
            if self.sty[i].raw_html {
                out.push(self.chars[i]);
                st.at_start = false;
                st.digits = 0;
                i += 1;
            } else if self.chars[i] == '\n' {
                self.hard_break(st, out);
                i += 1;
            } else if self.atom_of[i] != usize::MAX {
                self.atom(i, out);
                st.at_start = false;
                st.digits = 0;
                i += 1;
            } else {
                let mut j = i;
                while j < hi && !special(j) {
                    j += 1;
                }
                escape_plain(&self.chars[i..j], st, self.multi_line, out);
                i = j;
            }
        }
    }

    fn generate(&self) -> String {
        let n = self.chars.len();
        let (mut a, mut b) = (0, n);
        while a < b && self.is_ws(a) {
            a += 1;
        }
        while b > a && self.is_ws(b - 1) {
            b -= 1;
        }
        let mut out = String::new();
        let mut st = St { at_start: true, digits: 0 };
        self.emit(&mut st, a, b, 0, Right { cls: Cls::Space, merge: None }, &mut out);
        out
    }
}

/// Markdown を再解析して、最初のブロックの書式つきテキストにする (段落・見出し・数式の段落以外は `None`)
fn reparse(md: &str) -> Option<RichText> {
    let doc = super::parse::parse(md);
    match doc.blocks.as_slice() {
        [] => Some(RichText::default()),
        [b] => match &b.kind {
            BlockKind::Paragraph { inlines } | BlockKind::Heading { inlines, .. } => Some(RichText::from_inlines(inlines)),
            BlockKind::Math { tex } => Some(RichText::from_inlines(&[Inline::Math { tex: tex.clone(), display: true, style: Style::default() }])),
            _ => None,
        },
        _ => None,
    }
}

/// 再解析したリンクの行き先は元と同じ文字列でも別の Arc になる。
/// 文字ごとに長い URL 全体を比べないよう、リンクは範囲ごとに照合する。
type LinkRange<'a> = (Range<usize>, &'a str, Option<&'a str>);

#[derive(Debug, PartialEq)]
struct Canon<'a> {
    text: &'a str,
    atoms: &'a [Atom],
    links: Vec<LinkRange<'a>>,
    flags: Vec<[bool; 5]>,
}

fn canon(r: &RichText) -> Canon<'_> {
    let mut flags = Vec::with_capacity(r.char_len());
    let mut runs = r.runs.iter().peekable();
    for (i, c) in r.text.chars().enumerate() {
        while runs.peek().is_some_and(|run| run.range.end <= i) {
            runs.next();
        }
        let Some(run) = runs.peek().filter(|run| run.range.start <= i) else {
            flags.push([false; 5]);
            continue;
        };
        let s = &run.style;
        // 空白の強調・斜体・取り消し線は Markdown で表せないので無視する。
        let keep = s.raw_html || !c.is_whitespace();
        flags.push([keep && s.strong, keep && s.emph, keep && s.strike, s.code, s.raw_html]);
    }
    Canon { text: &r.text, atoms: &r.atoms, links: r.link_ranges().collect(), flags }
}

impl RichText {
    fn link_ranges(&self) -> impl Iterator<Item = LinkRange<'_>> {
        let mut runs = self.runs.iter().filter(|r| !r.range.is_empty() && r.style.link.is_some()).peekable();
        std::iter::from_fn(move || {
            let first = runs.next()?;
            let mut range = first.range.clone();
            while let Some(next) = runs.next_if(|r| {
                r.range.start == range.end && r.style.link == first.style.link && r.style.link_title == first.style.link_title
            }) {
                range.end = next.range.end;
            }
            Some((range, first.style.link.as_deref()?, first.style.link_title.as_deref()))
        })
    }

    /// 共有している行き先も、数式などで分かれたリンクごとに原文へ書き出される。
    /// エスケープ (改行は最大 5 バイト) と書き出し・再解析中の写しを作る前に確かめる。
    pub(crate) fn link_output_fits(&self, limit: usize) -> bool {
        let mut left = limit;
        for (_, url, title) in self.link_ranges() {
            let bytes = url.len().saturating_add(title.map_or(0, str::len));
            let Some(rest) = left.checked_sub(bytes.saturating_mul(5 * 4)) else { return false };
            left = rest;
        }
        true
    }

    /// Markdown に書き出す (`to_markdown_checked` の文字列)
    pub fn to_markdown(&self, conv: &Conventions) -> String {
        self.to_markdown_checked(conv).0
    }

    /// Markdown に書き出し、再解析して元と同じ (文字・書式・数式・画像) になるかも返す。
    /// 同じにならないときは、斜体の記号を替える、記号の外に句読点を出す、の順に試し、
    /// それでもだめなら最後のもの (句読点を出した書き方) を返す。
    /// 段落の先頭と末尾の空白は書かない
    pub fn to_markdown_checked(&self, conv: &Conventions) -> (String, bool) {
        let target = canon(self);
        let other = if conv.emph_char == '_' { ('*', "**") } else { ('_', "__") };
        let alt = Conventions { emph_char: other.0, strong: other.1, hard_break: conv.hard_break };
        let star = Conventions { emph_char: '*', strong: "**", hard_break: conv.hard_break };
        // 記号で書けないときは、最後に HTML のタグで書く (解析では書式として読む)
        let attempts: [(&Conventions, bool, bool); 4] =
            [(conv, false, false), (&alt, false, false), (conv, false, true), (&star, true, false)];
        let mut last = String::new();
        for (c, shrink, html) in attempts {
            let md = Gen::new(self, c, shrink, html).generate();
            if reparse(&md).is_some_and(|r| canon(&r) == target) {
                return (md, true);
            }
            last = md;
        }
        (last, false)
    }
}

// ---------------------------------------------------------------------------
// ブロックの原文
// ---------------------------------------------------------------------------

/// 見出しの原文 (`## 本文`)。本文が空なら `##`
pub fn heading_markdown(level: u8, body: &str) -> String {
    let level = level.clamp(1, 6) as usize;
    let hashes = "#".repeat(level);
    let body = body.replace(['\r', '\n'], " ");
    let body = body.trim();
    if body.is_empty() {
        return hashes;
    }
    // 末尾の `#` の列は閉じる記号と読まれるので、最初の 1 つを打ち消す
    let mut body = body.to_string();
    let trailing = body.chars().rev().take_while(|&c| c == '#').count();
    if trailing > 0 {
        let at = body.len() - trailing;
        let before = body[..at].chars().last();
        if before.is_none() || before == Some(' ') {
            body.insert(at, '\\');
        }
    }
    format!("{hashes} {body}")
}

/// ブロックの原文の範囲 `src` を `new_body` に置き換える。範囲の末尾の改行・空白はそのまま残す。
/// 本文の `'\n'` は、原文が CRLF なら CRLF にする。
/// 返すのは、新しい全文と、置き換えたあとのブロックの範囲 (残した末尾を含む。再解析した範囲と同じ)
pub fn replace_block_source(text: &str, src: Range<usize>, new_body: &str) -> (String, Range<usize>) {
    let end = src.end.min(text.len());
    let start = src.start.min(end);
    let slice = &text[start..end];
    let body_end = slice.trim_end_matches([' ', '\t', '\r', '\n']).len();
    let trailing = &slice[body_end..];
    let crlf = if slice.contains("\r\n") {
        true
    } else if slice.contains('\n') {
        false
    } else {
        text.contains("\r\n")
    };
    let mut body = new_body.replace("\r\n", "\n");
    if crlf {
        body = body.replace('\n', "\r\n");
    }
    let mut out = String::with_capacity(text.len() + body.len());
    out.push_str(&text[..start]);
    out.push_str(&body);
    out.push_str(trailing);
    let new_end = out.len();
    out.push_str(&text[end..]);
    (out, start..new_end)
}

/// 原文の範囲 `src` を書き直すとき、改行を CRLF にするか (`replace_block_source` と同じ判定)
pub fn block_is_crlf(text: &str, src: &Range<usize>) -> bool {
    let end = src.end.min(text.len());
    let start = src.start.min(end);
    let slice = &text[start..end];
    if slice.contains("\r\n") {
        true
    } else if slice.contains('\n') {
        false
    } else {
        text.contains("\r\n")
    }
}

/// 文字列の末尾に連なる改行 (LF) の数 (CR は数えない)
fn trailing_newlines(s: &str) -> usize {
    s.chars().rev().take_while(|&c| c == '\n' || c == '\r').filter(|&c| c == '\n').count()
}

/// 文字列の先頭に連なる改行 (LF) の数
fn leading_newlines(s: &str) -> usize {
    s.chars().take_while(|&c| c == '\n' || c == '\r').filter(|&c| c == '\n').count()
}

/// 位置 `at` (バイト) にブロックの原文 `body` を挿入する。前後が空行 1 つ (改行 2 つ) になるよう、
/// 足りない改行だけを足す (すでにある空白は変えない)。文書の末尾なら、最後に改行を 1 つ付ける。
/// 返すのは、新しい全文と、挿入したブロックの範囲 (後ろの改行 1 つを含む)
pub fn insert_block_source(text: &str, at: usize, body: &str) -> (String, Range<usize>) {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    let crlf = text.contains("\r\n");
    let eol = if crlf { "\r\n" } else { "\n" };
    let body = body.replace("\r\n", "\n");
    let body = if crlf { body.replace('\n', "\r\n") } else { body };
    let (before, after) = text.split_at(at);
    let need_before = if before.is_empty() { 0 } else { 2usize.saturating_sub(trailing_newlines(before)) };
    let need_after = if after.is_empty() { 1 } else { 2usize.saturating_sub(leading_newlines(after)) };
    let mut out = String::with_capacity(text.len() + body.len() + 4 * eol.len());
    out.push_str(before);
    for _ in 0..need_before {
        out.push_str(eol);
    }
    let start = out.len();
    out.push_str(&body);
    let body_end = out.len();
    for _ in 0..need_after {
        out.push_str(eol);
    }
    out.push_str(after);
    let end = (body_end + eol.len()).min(out.len());
    (out, start..end)
}

/// ブロックの原文の範囲 `src` を取り除く。取り除いたあとに空行が 2 つ以上続かないよう、
/// 後ろの空行も一緒に取り除く (文書の末尾なら、前の部分の末尾の改行を 1 つにする)。
/// 返すのは、新しい全文と、取り除いた位置 (バイト。そこが新しいブロックの挿入位置になる)
/// 画像の題 (`"..."` の中) の書き方: `\\`・`"`・文字参照に見える `&` をエスケープする
/// `&` の後ろが文字参照の形 (`amp;`・`#38;`・`#x26;`) か
fn entity_like(rest: &str) -> bool {
    let name = rest.trim_start_matches('#');
    let n = name.find(|c: char| !c.is_ascii_alphanumeric()).unwrap_or(name.len());
    n > 0 && name[n..].starts_with(';')
}

pub(crate) fn escape_title(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    for (i, c) in title.char_indices() {
        match c {
            '\\' | '"' => {
                out.push('\\');
                out.push(c);
            }
            // 改行は文字参照にする (表のセルの中でも行が分かれないように。読み直すと同じ題になる)
            '\n' => out.push_str("&#10;"),
            '\r' => out.push_str("&#13;"),
            '&' => {
                let rest = &title[i + 1..];
                let name = rest.trim_start_matches('#');
                let n = name.find(|c: char| !c.is_ascii_alphanumeric()).unwrap_or(name.len());
                if n > 0 && name[n..].starts_with(';') {
                    out.push('\\');
                }
                out.push('&');
            }
            _ => out.push(c),
        }
    }
    out
}

pub fn remove_block_source(text: &str, src: Range<usize>) -> (String, usize) {
    let end = src.end.min(text.len());
    let start = src.start.min(end);
    let crlf = block_is_crlf(text, &(start..end));
    let eol = if crlf { "\r\n" } else { "\n" };
    let before = &text[..start];
    let after = text[end..].trim_start_matches(['\r', '\n']);
    if after.is_empty() {
        let b = before.trim_end_matches(['\r', '\n']);
        if b.is_empty() {
            return (String::new(), 0);
        }
        let mut out = String::from(b);
        out.push_str(eol);
        let pos = out.len();
        return (out, pos);
    }
    let mut out = String::with_capacity(text.len());
    out.push_str(before);
    let pos = out.len();
    out.push_str(after);
    (out, pos)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown::parse::parse;

    /// Markdown の最初のブロックの書式つきテキスト
    fn rt(md: &str) -> RichText {
        reparse(md).unwrap_or_else(|| panic!("段落ではない: {md:?}"))
    }

    /// 解析 → 書き出し → 解析 で同じになることを確かめ、書き出した文字列を返す
    fn roundtrip(md: &str) -> String {
        let r = rt(md);
        let conv = Conventions::detect(md);
        let (out, ok) = r.to_markdown_checked(&conv);
        assert!(ok, "往復で変わった: {md:?} -> {out:?}");
        assert_eq!(canon(&rt(&out)), canon(&r), "{md:?} -> {out:?}");
        out
    }

    fn style_of(r: &RichText, idx: usize) -> RichStyle {
        r.styles()[idx].clone()
    }

    fn bold() -> RichStyle {
        RichStyle { strong: true, ..Default::default() }
    }

    fn inl(text: &str, style: Style) -> Inline {
        Inline::Text { text: text.into(), style }
    }

    fn check_invariants(r: &RichText) {
        let n = r.char_len();
        let mut pos = 0;
        for run in &r.runs {
            assert_eq!(run.range.start, pos);
            assert!(run.range.end > run.range.start);
            pos = run.range.end;
        }
        assert_eq!(pos, n);
        for w in r.runs.windows(2) {
            assert_ne!(w[0].style, w[1].style);
        }
        assert_eq!(r.text.chars().filter(|&c| c == ATOM_CHAR).count(), r.atoms.len());
    }

    #[test]
    fn plain_japanese() {
        assert_eq!(roundtrip("こんにちは、世界。"), "こんにちは、世界。");
    }

    #[test]
    fn bold_italic_strike_code() {
        assert_eq!(roundtrip("a **b** c"), "a **b** c");
        assert_eq!(roundtrip("a *b* c"), "a *b* c");
        assert_eq!(roundtrip("a ~~b~~ c"), "a ~~b~~ c");
        assert_eq!(roundtrip("a `b` c"), "a `b` c");
        assert_eq!(roundtrip("これは**強調**です"), "これは**強調**です");
    }

    #[test]
    fn nested_combos() {
        roundtrip("***a*** b");
        roundtrip("**a *b* c**");
        roundtrip("*a **b** c*");
        roundtrip("**~~a~~ b**");
        roundtrip("~~**a**~~");
        roundtrip("**`code`** x");
        roundtrip("a **b *c* d** e *f*");
        roundtrip("[**a** b](http://example.com/x) c");
        roundtrip("**[a](http://example.com/x)**");
        roundtrip("**a** *b*");
    }

    #[test]
    fn repeated_link_output_and_comparison_are_bounded() {
        let joined = rt("[a**b**c](/url)");
        assert_eq!(canon(&joined).links.len(), 1);
        assert!(joined.link_output_fits(80));
        let split = rt("[a](/url) [b](/url)");
        assert!(!split.link_output_fits(80));
        assert_eq!(canon(&split).links.len(), 2);
        assert_ne!(canon(&split), canon(&rt("[a](/url) [b](/other)")));
        assert_eq!(canon(&joined), canon(&rt("[a**b**c](/url)")));
    }

    #[test]
    fn code_fence_uses_first_unused_run_length() {
        let mut out = String::new();
        write_code_span("a`b``c````d`e", &mut out);
        assert_eq!(out, "```a`b``c````d`e```");
    }

    #[test]
    fn links() {
        assert_eq!(roundtrip("[a](http://example.com/x)"), "[a](http://example.com/x)");
        roundtrip("see [a b](<http://example.com/a b>) now");
        roundtrip("[a](http://example.com/a_(b))");
        roundtrip("x <http://example.com/> y");
        roundtrip("http://example.com/ です");
    }

    #[test]
    fn bold_next_to_japanese_punctuation() {
        // 後ろが空白なら、そのまま書ける
        assert_eq!(roundtrip("**「強調」** の"), "**「強調」** の");
        assert_eq!(roundtrip("前 **「強調」** の"), "前 **「強調」** の");
    }

    #[test]
    fn bold_punctuation_directly_before_japanese_uses_html() {
        // `**「強調」**の` は太字にならないので、HTML のタグで書く (解析では太字として読む)
        let r = RichText::from_inlines(&[inl("「強調」", Style { strong: true, ..Default::default() }), inl("の", Style::default())]);
        let (out, ok) = r.to_markdown_checked(&Conventions::default());
        assert_eq!(out, "<b>「強調」</b>の");
        assert!(ok);
        // 両側が文字のとき
        let r = RichText::from_inlines(&[
            inl("の", Style::default()),
            inl("「強調」", Style { strong: true, ..Default::default() }),
            inl("の", Style::default()),
        ]);
        assert_eq!(r.to_markdown(&Conventions::default()), "の<b>「強調」</b>の");
    }

    #[test]
    fn intraword_english() {
        assert_eq!(roundtrip("foo**bar**baz"), "foo**bar**baz");
        assert_eq!(roundtrip("foo*bar*baz"), "foo*bar*baz");
        // `_` の流儀でも、単語の途中は `*` にする
        let r = rt("foo*bar*baz");
        let conv = Conventions { emph_char: '_', strong: "__", hard_break: HardBreak::Backslash };
        let (out, ok) = r.to_markdown_checked(&conv);
        assert!(ok, "{out:?}");
        assert_eq!(out, "foo*bar*baz");
    }

    #[test]
    fn underscore_convention() {
        let md = "a _b_ c __d__ e";
        let conv = Conventions::detect(md);
        assert_eq!(conv.emph_char, '_');
        assert_eq!(conv.strong, "__");
        assert_eq!(roundtrip(md), md);
        let d = Conventions::detect("a *b* **c**");
        assert_eq!((d.emph_char, d.strong), ('*', "**"));
        let d = Conventions::detect("plain");
        assert_eq!(d, Conventions::default());
    }

    #[test]
    fn underscore_convention_falls_back_inside_japanese() {
        // 日本語の文字の間では `_` の強調は効かないので、その部分だけ `*` にする
        let r = rt("これは**強調**です。 _x_ y");
        let conv = Conventions { emph_char: '_', strong: "__", hard_break: HardBreak::Backslash };
        let (out, ok) = r.to_markdown_checked(&conv);
        assert!(ok, "{out:?}");
        assert_eq!(out, "これは**強調**です。 _x_ y");
    }

    #[test]
    fn whitespace_moves_outside_delimiters() {
        // 端が空白の書式つきの文字: 記号の外に出す
        let r = RichText::from_inlines(&[
            inl("a", Style::default()),
            inl(" b ", Style { strong: true, ..Default::default() }),
            inl("c", Style::default()),
        ]);
        let (out, ok) = r.to_markdown_checked(&Conventions::default());
        assert_eq!(out, "a **b** c");
        assert!(ok);
    }

    #[test]
    fn code_with_backticks() {
        assert_eq!(roundtrip("a ``x`y`` b"), "a ``x`y`` b");
        assert_eq!(roundtrip("a `` `x` `` b"), "a `` `x` `` b");
        roundtrip("**``a`b``**");
    }

    #[test]
    fn special_characters_in_text() {
        let r = RichText::plain("a * b _ c # d [ e ] f ` g $ h < i > j | k");
        let (out, ok) = r.to_markdown_checked(&Conventions::default());
        assert!(ok, "{out:?}");
        assert_eq!(rt(&out), r);
        assert_eq!(out, "a * b _ c # d \\[ e \\] f \\` g \\$ h < i > j | k");
        // 記号が文字として書かれた原文
        roundtrip(r"1 \* 2 \_ 3 \# 4 \[x\] \`y\` \$z\$ \<b\> \| \\ \~ \&amp;");
    }

    #[test]
    fn block_starts_are_escaped() {
        for s in ["# title", "## x", "- item", "+ item", "* item", "1. item", "12) item", "> quote", "=== x", "--- x", "___", "***"] {
            let r = RichText::plain(s);
            let (out, ok) = r.to_markdown_checked(&Conventions::default());
            assert!(ok, "{s:?} -> {out:?}");
            assert_eq!(rt(&out).text, s);
        }
        assert_eq!(RichText::plain("# a").to_markdown(&Conventions::default()), "\\# a");
        assert_eq!(RichText::plain("1. a").to_markdown(&Conventions::default()), "1\\. a");
        // 読み違えない文字は、そのまま
        assert_eq!(RichText::plain("#tag -1 1.5 a-b").to_markdown(&Conventions::default()), "#tag -1 1.5 a-b");
        assert_eq!(RichText::plain("価格は 10 円 - 税込").to_markdown(&Conventions::default()), "価格は 10 円 - 税込");
    }

    #[test]
    fn windows_path_and_entities() {
        let r = RichText::plain(r"D:\x\a.png と &amp; と &copy; と a&b");
        let (out, ok) = r.to_markdown_checked(&Conventions::default());
        assert!(ok, "{out:?}");
        assert_eq!(out, r"D:\x\a.png と \&amp; と \&copy; と a&b");
    }

    #[test]
    fn hard_breaks_both_styles() {
        let md = "a\\\nb";
        assert_eq!(roundtrip(md), md);
        let md = "a  \nb";
        assert_eq!(Conventions::detect(md).hard_break, HardBreak::Spaces);
        assert_eq!(roundtrip(md), md);
        // 強制改行の次の行の先頭の記号
        let r = RichText::plain("a\n# b\n- c");
        let (out, ok) = r.to_markdown_checked(&Conventions::default());
        assert!(ok, "{out:?}");
        assert_eq!(out, "a\\\n\\# b\\\n\\- c");
        // 太字の中の強制改行
        roundtrip("**a\\\nb**");
    }

    #[test]
    fn soft_break_joining() {
        let r = rt("日本語\nです");
        assert_eq!(r.text, "日本語です");
        let r = rt("hello\nworld");
        assert_eq!(r.text, "hello world");
        let r = rt("日本語\nabc");
        assert_eq!(r.text, "日本語 abc");
        assert_eq!(roundtrip("hello\nworld"), "hello world");
        let r = rt("**a\nb**");
        assert_eq!(r.text, "a b");
        assert!(r.styles().iter().all(|s| s.strong));
        assert_eq!(roundtrip("**a\nb**"), "**a b**");
    }

    #[test]
    fn inline_math() {
        let r = rt("式 $x^2$ です");
        assert_eq!(r.atoms, vec![Atom::Math { tex: "x^2".into(), display: false }]);
        assert_eq!(r.text, "式 \u{FFFC} です");
        assert_eq!(roundtrip("式 $x^2$ です"), "式 $x^2$ です");
        roundtrip("a $$x$$ b");
        roundtrip("**$x$**");
    }

    #[test]
    fn math_inside_link_keeps_the_link() {
        let s = "説明は [$E=mc^2$](https://example.com) を参照";
        let r = rt(s);
        assert_eq!(r.atoms, vec![Atom::Math { tex: "E=mc^2".into(), display: false }]);
        let at = r.text.chars().position(|c| c == ATOM_CHAR).unwrap();
        assert_eq!(style_of(&r, at).link.as_deref(), Some("https://example.com"));
        assert_eq!(roundtrip(s), s);
        // 「説明」を書き換えても、数式のリンクは残る
        let mut r = rt(s);
        r.apply_edit("詳細は \u{FFFC} を参照", None);
        let md = r.to_markdown(&Conventions::default());
        assert!(md.contains("[$E=mc^2$](https://example.com)"), "{md}");
        // 数式だけの段落のリンクは、ブロックの数式にしない
        let doc = crate::markdown::parse("[$$x$$](https://example.com)\n");
        assert!(matches!(doc.blocks[0].kind, BlockKind::Paragraph { .. }), "{:?}", doc.blocks[0].kind);
    }

    #[test]
    fn images() {
        let r = rt("a ![alt text](img/a.png) b");
        assert_eq!(r.atoms, vec![Atom::Image { url: "img/a.png".into(), alt: "alt text".into(), title: String::new() }]);
        assert_eq!(roundtrip("a ![alt text](img/a.png) b"), "a ![alt text](img/a.png) b");
        let linked = roundtrip("[![alt](a.png)](http://example.com/)");
        assert_eq!(linked, "[![alt](a.png)](http://example.com/)");
        let r = rt(&linked);
        assert_eq!(style_of(&r, 0).link.as_deref(), Some("http://example.com/"));
        assert_eq!(roundtrip("![x](<a b.png>)"), "![x](<a b.png>)");
        roundtrip("![a\\]b](a.png)");
        roundtrip(r"![\*x\*](D:\x\a.png)");
    }

    #[test]
    fn inline_html() {
        let r = rt("a<br>b");
        assert!(style_of(&r, 1).raw_html);
        assert_eq!(roundtrip("a<br>b"), "a<br>b");
        assert_eq!(roundtrip("a <span>x</span> b"), "a <span>x</span> b");
        roundtrip("**a <b>x</b> c**");
        roundtrip("a <br/> b \\* c");
    }

    #[test]
    fn empty_and_whitespace() {
        let r = RichText::default();
        assert_eq!(r.to_markdown(&Conventions::default()), "");
        assert_eq!(RichText::plain("  a b  ").to_markdown(&Conventions::default()), "a b");
        assert_eq!(heading_markdown(2, ""), "##");
    }

    #[test]
    fn heading_helpers() {
        assert_eq!(heading_markdown(2, "本文"), "## 本文");
        assert_eq!(heading_markdown(1, "a"), "# a");
        assert_eq!(heading_markdown(9, "a"), "###### a");
        assert_eq!(heading_markdown(3, "a #"), "### a \\#");
        assert_eq!(heading_markdown(3, "#"), "### \\#");
        for body in ["a #", "#", "a ##", "C#", "# x"] {
            let md = heading_markdown(2, &RichText::plain(body).to_markdown(&Conventions::default()));
            let doc = parse(&md);
            match &doc.blocks[0].kind {
                BlockKind::Heading { level: 2, inlines } => assert_eq!(RichText::from_inlines(inlines).text, body, "{md:?}"),
                k => panic!("{k:?}"),
            }
        }
    }

    // --- 編集 ---

    #[test]
    fn edit_typing_in_middle_and_end_of_bold() {
        let mut r = rt("a **bcd** e");
        // 太字の途中に入力
        let info = r.apply_edit("a **bXcd** e".replace("**", "").as_str(), None);
        assert_eq!(info, EditInfo { start: 3, removed: 0, inserted: 1 });
        assert_eq!(r.text, "a bXcd e");
        assert!(style_of(&r, 3).strong);
        check_invariants(&r);
        assert_eq!(r.runs.len(), 3);
        // 太字の末尾に入力: 引き継ぐ
        let mut r = rt("a **bcd** e");
        r.apply_edit("a bcdZ e", None);
        assert!(style_of(&r, 5).strong);
        // 太字の直前 (通常の文字の後ろ) では引き継がない
        let mut r = rt("a **bcd** e");
        r.apply_edit("aZ bcd e", None);
        assert!(!style_of(&r, 1).strong);
        // 先頭への入力は、後ろの文字から
        let mut r = rt("**bcd** e");
        r.apply_edit("Zbcd e", None);
        assert!(style_of(&r, 0).strong);
        // 書式の指定が優先
        let mut r = rt("a **bcd** e");
        r.apply_edit("a bcdZ e", Some(&RichStyle::default()));
        assert!(!style_of(&r, 5).strong);
        check_invariants(&r);
    }

    #[test]
    fn edit_link_and_code_inherit_only_inside() {
        let mut r = rt("[abc](http://example.com/) x");
        r.apply_edit("aXbc x", None);
        assert_eq!(style_of(&r, 1).link.as_deref(), Some("http://example.com/"));
        let mut r = rt("[abc](http://example.com/) x");
        r.apply_edit("abcX x", None);
        assert_eq!(style_of(&r, 3).link, None);
        let mut r = rt("`abc` x");
        r.apply_edit("aXbc x", None);
        assert!(style_of(&r, 1).code);
        let mut r = rt("`abc` x");
        r.apply_edit("abcX x", None);
        assert!(!style_of(&r, 3).code);
        // HTML は引き継がない
        let mut r = rt("a<br>b");
        r.apply_edit("a<bXr>b", None);
        assert!(!style_of(&r, 3).raw_html);
        assert!(style_of(&r, 2).raw_html);
    }

    #[test]
    fn edit_delete_across_style_boundary() {
        let mut r = rt("ab **cd** *ef* gh");
        assert_eq!(r.text, "ab cd ef gh");
        // "cd ef" の途中 "d e" を消す
        let info = r.apply_edit("ab cf gh", None);
        assert_eq!(info.removed, 3);
        assert_eq!(r.text, "ab cf gh");
        assert!(style_of(&r, 3).strong);
        assert!(!style_of(&r, 4).strong && style_of(&r, 4).emph);
        check_invariants(&r);
        // 置き換えは、消した最初の文字の書式
        let mut r = rt("ab **cd** ef");
        r.apply_edit("ab Xd ef", None);
        assert!(style_of(&r, 3).strong);
        // 全部消す
        let mut r = rt("**ab**");
        r.apply_edit("", None);
        assert!(r.runs.is_empty() && r.text.is_empty());
        r.apply_edit("x", None);
        assert_eq!(r.text, "x");
        check_invariants(&r);
    }

    #[test]
    fn edit_deleting_atoms() {
        let mut r = rt("a $x$ b ![i](u.png) c");
        assert_eq!(r.atoms.len(), 2);
        // 数式を消す
        r.apply_edit("a  b \u{FFFC} c", None);
        assert_eq!(r.atoms, vec![Atom::Image { url: "u.png".into(), alt: "i".into(), title: String::new() }]);
        check_invariants(&r);
        // 画像を消す
        r.apply_edit("a  b  c", None);
        assert!(r.atoms.is_empty());
        check_invariants(&r);
        // 同じ文字が続くとき、カーソルで曖昧さをなくす
        let mut r = rt("$x$$y$");
        assert_eq!(r.text, "\u{FFFC}\u{FFFC}");
        r.apply_edit_with_cursor("\u{FFFC}", None, Some(0));
        assert_eq!(r.atoms, vec![Atom::Math { tex: "y".into(), display: false }]);
        let mut r = rt("$x$$y$");
        r.apply_edit_with_cursor("\u{FFFC}", None, Some(1));
        assert_eq!(r.atoms, vec![Atom::Math { tex: "x".into(), display: false }]);
    }

    #[test]
    fn edit_pasting_object_replacement_char_is_removed() {
        let mut r = rt("a **b** c");
        let info = r.apply_edit("a b\u{FFFC}\u{FFFC}X c", None);
        assert_eq!(r.text, "a bX c");
        assert_eq!(info.inserted, 1);
        assert!(r.atoms.is_empty());
        check_invariants(&r);
        // 数式のある文に貼り付けても、数式の対応は崩れない
        let mut r = rt("$x$ a");
        r.apply_edit("\u{FFFC} a\u{FFFC}", None);
        assert_eq!(r.text, "\u{FFFC} a");
        assert_eq!(r.atoms.len(), 1);
    }

    #[test]
    fn toggle_on_off_partial() {
        let mut r = rt("abcdef");
        r.toggle(1..4, Attr::Strong);
        assert_eq!(r.runs.len(), 3);
        assert!(r.has(1..4, Attr::Strong));
        assert!(!r.has(0..4, Attr::Strong));
        // 一部だけなら、全部に付ける
        r.toggle(0..5, Attr::Strong);
        assert!(r.has(0..5, Attr::Strong));
        assert_eq!(r.runs.len(), 2);
        // 全部あれば外す
        r.toggle(0..5, Attr::Strong);
        assert!(!r.has(0..6, Attr::Strong));
        assert_eq!(r.runs.len(), 1);
        check_invariants(&r);
        // 範囲が空なら、入力したときの書式
        let mut r = rt("a **b** c");
        assert!(r.has(3..3, Attr::Strong));
        assert!(!r.has(0..0, Attr::Strong));
        assert!(!r.has(5..5, Attr::Strong));
        r.toggle(2..2, Attr::Strong);
        assert_eq!(rt("a **b** c"), r);
        // 書き出し
        let mut r = RichText::plain("abc def");
        r.toggle(0..3, Attr::Strong);
        r.toggle(4..7, Attr::Emph);
        r.toggle(4..7, Attr::Code);
        assert_eq!(r.to_markdown(&Conventions::default()), "**abc** *`def`*");
    }

    #[test]
    fn toggle_skips_atoms_for_code_and_html() {
        let mut r = rt("a $x$ b<br>c");
        r.toggle(0..r.char_len(), Attr::Code);
        let s = r.styles();
        assert!(s[0].code && !s[2].code);
        assert!(!s[5].code && !s[6].code);
        assert!(r.has(0..1, Attr::Code));
        check_invariants(&r);
    }

    #[test]
    fn set_link_and_style_at() {
        let mut r = RichText::plain("abcdef");
        r.set_link(1..3, Some("http://example.com/".into()));
        assert_eq!(r.style_at(1..3).link.as_deref(), Some("http://example.com/"));
        assert_eq!(r.style_at(0..3).link, None);
        assert_eq!(r.to_markdown(&Conventions::default()), "a[bc](http://example.com/)def");
        r.set_link(1..3, None);
        assert_eq!(r.runs.len(), 1);
        r.toggle(0..2, Attr::Strong);
        assert!(r.style_at(0..2).strong);
        assert!(!r.style_at(0..3).strong);
    }

    #[test]
    fn split_and_concat() {
        let r = rt("ab **c$x$d** e ![i](u.png)");
        let n = r.char_len();
        for idx in 0..=n {
            let (a, b) = r.split_at(idx);
            check_invariants(&a);
            check_invariants(&b);
            assert_eq!(a.char_len(), idx);
            assert_eq!(RichText::concat(&a, &b), r, "idx {idx}");
        }
        let (a, b) = r.split_at(5);
        assert_eq!(a.atoms.len(), 1);
        assert_eq!(b.atoms.len(), 1);
        assert_eq!(a.to_markdown(&Conventions::default()), "ab **c$x$**", "数式も周りの書式を保つ");
        // 端
        let (a, b) = r.split_at(999);
        assert_eq!(a, r);
        assert!(b.is_empty() && b.runs.is_empty());
    }

    // --- 原文の置き換え ---

    #[test]
    fn replace_block_lf() {
        let text = "# t\n\nold line\n\nnext\n";
        let src = 5..14; // "old line\n"
        assert_eq!(&text[src.clone()], "old line\n");
        let (t, r) = replace_block_source(text, src, "new **body**");
        assert_eq!(t, "# t\n\nnew **body**\n\nnext\n");
        assert_eq!(&t[r], "new **body**\n");
    }

    #[test]
    fn replace_block_crlf_and_split() {
        let text = "# t\r\n\r\nold\r\n\r\nnext\r\n";
        let start = text.find("old").unwrap();
        let src = start..start + 5; // "old\r\n"
        let (t, r) = replace_block_source(text, src, "A\\\nB\n\nC");
        assert_eq!(t, "# t\r\n\r\nA\\\r\nB\r\n\r\nC\r\n\r\nnext\r\n");
        assert_eq!(&t[r.clone()], "A\\\r\nB\r\n\r\nC\r\n");
        // 再解析した範囲と同じ
        let doc = parse(&t);
        assert_eq!(doc.blocks[1].src, r.start..r.start + "A\\\r\nB\r\n".len());
    }

    #[test]
    fn replace_block_without_trailing_newline_and_crlf_in_doc() {
        let text = "a\r\n\r\nlast";
        let (t, r) = replace_block_source(text, 5..9, "x\ny");
        assert_eq!(t, "a\r\n\r\nx\r\ny");
        assert_eq!(&t[r], "x\r\ny");
        let (t, _) = replace_block_source("a\n\nlast", 3..7, "x\ny");
        assert_eq!(t, "a\n\nx\ny");
        // 行の途中の範囲の指定が文字列を超えても落ちない
        let (t, _) = replace_block_source("ab", 1..99, "X");
        assert_eq!(t, "aX");
    }

    #[test]
    fn full_flow_edit_and_write_back() {
        let md = "前の文\n\nこれは**強調**と *斜体* です。\n\n後ろ\n";
        let doc = parse(md);
        let b = &doc.blocks[1];
        let BlockKind::Paragraph { inlines } = &b.kind else { panic!() };
        let mut r = RichText::from_inlines(inlines);
        r.apply_edit("これは強調とXY斜体 です。", None);
        r.toggle(0..3, Attr::Strike);
        let conv = Conventions::detect(&md[b.src.clone()]);
        let body = r.to_markdown(&conv);
        let (t, _) = replace_block_source(md, b.src.clone(), &body);
        let doc2 = parse(&t);
        let BlockKind::Paragraph { inlines } = &doc2.blocks[1].kind else { panic!() };
        assert_eq!(RichText::from_inlines(inlines), r);
        assert!(t.starts_with("前の文\n\n") && t.ends_with("\n\n後ろ\n"));
    }

    // ---- ブロックの挿入・削除 (プレビューでの編集) ----

    #[test]
    fn insert_block_adds_only_missing_newlines() {
        // 前後が空行 1 つになるよう、足りない分だけ足す
        let (t, r) = insert_block_source("A\n\nB\n", 3, "new");
        assert_eq!(t, "A\n\nnew\n\nB\n");
        assert_eq!(&t[r], "new\n");
        // 位置が前のブロックの末尾 (改行 1 つのあと) でも、同じ
        let (t, _) = insert_block_source("A\n\nB\n", 2, "new");
        assert_eq!(t, "A\n\nnew\n\nB\n");
        // すでにある空白は変えない (空行が 2 つ以上ある所)
        let (t, _) = insert_block_source("A\n\n\n\nB\n", 3, "new");
        assert_eq!(t, "A\n\nnew\n\nB\n");
        // 文書の先頭・末尾・空の文書
        assert_eq!(insert_block_source("A\n", 0, "new").0, "new\n\nA\n");
        assert_eq!(insert_block_source("A\n", 2, "new").0, "A\n\nnew\n");
        assert_eq!(insert_block_source("A", 1, "new").0, "A\n\nnew\n");
        assert_eq!(insert_block_source("", 0, "new").0, "new\n");
        // CRLF の文書は CRLF で挿入する
        let (t, r) = insert_block_source("A\r\n\r\nB\r\n", 5, "x\ny");
        assert_eq!(t, "A\r\n\r\nx\r\ny\r\n\r\nB\r\n");
        assert_eq!(&t[r], "x\r\ny\r\n");
        // 日本語の途中のバイト位置でも壊さない
        let (t, _) = insert_block_source("あ\n\nい\n", 1, "n");
        assert!(t.contains('n') && t.is_char_boundary(0));
    }

    #[test]
    fn remove_block_keeps_one_blank_line() {
        // 真ん中・先頭・末尾のブロックを取り除く
        let (t, pos) = remove_block_source("A\n\nB\n\nC\n", 3..5);
        assert_eq!(t, "A\n\nC\n");
        assert_eq!(pos, 3);
        assert_eq!(remove_block_source("A\n\nB\n", 0..2).0, "B\n");
        let (t, pos) = remove_block_source("A\n\nB\n", 3..5);
        assert_eq!(t, "A\n");
        assert_eq!(pos, 2, "続けて空の段落を挿入しても、前後が空行 1 つになる");
        assert_eq!(remove_block_source("A\n", 0..2).0, "");
        // CRLF
        let (t, _) = remove_block_source("A\r\n\r\nB\r\n\r\nC\r\n", 5..8);
        assert_eq!(t, "A\r\n\r\nC\r\n");
        let (t, _) = remove_block_source("A\r\n\r\nB\r\n", 5..8);
        assert_eq!(t, "A\r\n");
        // 取り除いてから挿入すると、元の形に戻る
        let src = "A\n\nB\n\nC\n";
        let (t, pos) = remove_block_source(src, 3..5);
        assert_eq!(insert_block_source(&t, pos, "B").0, src);
    }

    #[test]
    fn block_crlf_detection() {
        assert!(block_is_crlf("a\r\nb\r\n", &(0..3)));
        assert!(!block_is_crlf("a\nb\n", &(0..2)));
        // ブロックに改行がなければ、文書全体で見る
        assert!(block_is_crlf("a\r\nb", &(3..4)));
        assert!(!block_is_crlf("a\nb", &(2..3)));
    }

    #[test]
    fn bold_around_japanese_brackets_uses_html_tags() {
        // 「の「文字」です」の「「文字」です」だけを太字: 記号では書けないので <b> で書く
        for (txt, r) in [("の「文字」です", 1..7), ("の「文字」です", 1..5), ("「強調」の", 0..4)] {
            let mut rt = RichText::plain(txt);
            rt.toggle(r.clone(), Attr::Strong);
            let (md, ok) = rt.to_markdown_checked(&Conventions::default());
            assert!(ok, "{txt:?} {r:?} => {md:?}");
            let back = reparse(&md).expect("段落");
            assert_eq!(canon(&back), canon(&rt), "{md:?}");
        }
        // 記号で書けるときは記号のまま
        let mut rt = RichText::plain("の文字です");
        rt.toggle(1..3, Attr::Strong);
        assert_eq!(rt.to_markdown(&Conventions::default()), "の**文字**です");
    }
}

