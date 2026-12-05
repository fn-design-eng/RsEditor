//! プレビューでの段落・見出しの Word 風の直接編集 (dev8)。
//!
//! - 段落・見出しは `RichText` から `LayoutJob` を作って描く (`rich_job`)。読み取りの表示と編集欄 (`TextEdit`) で
//!   同じ関数を使うので、編集に切り替えても文字の位置は動かない
//! - 編集中のブロックは `Active` (ctx の一時データ) に持つ。ブロックは原文の開始位置で覚える
//! - 編集した結果は、そのブロックの原文だけを書き直した全文 (`EditCommit`) として返す。反映・Undo は呼び出し側 (main.rs)
//! - Markdown では空の段落を持てないので、まだ原文にない空の段落は `Anchor::New` (挿入位置) で覚える

use super::*;
use crate::markdown::rich::{
    self, Atom, Attr, Conventions, RichStyle, RichText, ATOM_CHAR,
};
use egui::text::CCursor;
use egui::text_selection::CCursorRange;
use std::ops::Range;
use std::sync::Arc;

/// 書式の指示 (ツールバー・書式メニュー・ショートカット)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormatCmd {
    Bold,
    Italic,
    Strike,
    Code,
    /// リンクの URL を入力する小窓を開く
    Link,
    /// 見出しの段階 (1〜6)。0 は本文 (段落)
    Heading(u8),
}

/// 本文を書き換える操作の種類 (Undo の履歴のまとめ方)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitKind {
    /// 続けて打った文字 (履歴では 1 つにまとめる)
    Typing,
    /// 区切りとして履歴に残す (分割・結合・書式・見出しの段階の変更など)
    Point,
}

/// 書き換えた全文
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditCommit {
    /// 新しい全文
    pub text: String,
    pub kind: CommitKind,
    /// 書き換えたブロックの原文の開始位置 (バイト)
    pub at: usize,
}

/// 元に戻す・やり直す (ソース側の履歴で行う)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UndoReq {
    Undo,
    Redo,
}

/// ツールバーの表示のための、編集中のブロックの状態
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EditInfo {
    /// 見出しの段階 (段落なら `None`)
    pub level: Option<u8>,
    pub strong: bool,
    pub emph: bool,
    pub strike: bool,
    pub code: bool,
    pub link: bool,
}

/// `show_edit` への入力 (編集のための情報)
#[derive(Clone, Copy, Default)]
pub struct EditIn<'a> {
    /// 全文 (`MdDoc` を解析した元の文字列)
    pub text: &'a str,
    /// 編集できるか。false なら読み取りだけ (本文と解析結果が食い違っている間など)
    pub editable: bool,
    /// IME の変換中か (変換中は原文へ書き戻さない)
    pub composing: bool,
    pub segs: &'a [crate::ime::Segment],
    pub format_cmd: Option<FormatCmd>,
}

/// 編集中のブロックの場所
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Anchor {
    /// 原文にあるブロック (開始位置。バイト)
    Block(usize),
    /// まだ原文にない空の段落 (挿入する位置。バイト)
    New(usize),
}

/// リンクの URL を入れる小窓の状態
#[derive(Clone, Debug)]
struct LinkPopup {
    url: String,
    /// 対象の範囲 (文字)
    range: (usize, usize),
    first: bool,
}

/// 編集中の状態 (`Context` の一時データに持つ)
#[derive(Clone)]
struct Active {
    anchor: Anchor,
    /// 見出しの段階 (段落なら `None`)
    level: Option<u8>,
    rich: RichText,
    /// `TextEdit` の中身。変換中は `rich.text` と食い違う (未確定文字列が入る)
    buf: String,
    conv: Conventions,
    /// 次に打つ文字の書式 (選択がないときの書式ボタン)。`typing_at` の位置でだけ有効
    typing_style: Option<RichStyle>,
    typing_at: usize,
    focus_req: bool,
    /// 次の描画でカーソルをここへ置く (文字)
    caret: Option<usize>,
    /// 次の描画で選択をここへ戻す (文字)
    sel_restore: Option<(usize, usize)>,
    /// 最後に原文へ書いた (読み込んだ) ブロックの原文。他から変わったかの判定用
    last_src: String,
    /// 前のフレームの組版 (上下の矢印キーで先頭・末尾の行かを調べる)
    galley: Option<Arc<Galley>>,
    /// 前のフレームで編集欄にフォーカスがあったか (Esc は egui がフォーカスを外すので、その前の状態を見る)
    had_focus: bool,
    link_popup: Option<LinkPopup>,
    /// 読み取りの表示の上でボタンを押して編集に入ったとき、押した位置 (文字)。
    /// ボタンを離すまで、押した位置からポインターの位置までを選択する (押したままのドラッグで選べるように)
    drag_anchor: Option<usize>,
}

/// カーソルの置き場所
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Caret {
    Index(usize),
    Start,
    End,
}

/// フレームの最後に行う状態の切り替え
enum Trans {
    Activate { idx: usize, caret: Caret },
    /// 読み取りの表示の上でボタンを押した: その位置で編集に入り、離すまでドラッグで選択する
    Press { idx: usize, at: usize },
    Deactivate,
    /// 文書の最後 (バイト位置) に空の段落を作って編集する
    Phantom(usize),
}

/// 最上位のブロックの情報
pub(super) struct TopInfo {
    pub src: Range<usize>,
    pub editable: bool,
}

/// 描画中の編集の状態 (`Cx` が持つ)
pub(super) struct EdRt<'a> {
    input: &'a EditIn<'a>,
    blocks: &'a [Block],
    infos: Vec<TopInfo>,
    key: egui::Id,
    te_id: egui::Id,
    st: Option<Active>,
    active_idx: Option<usize>,
    phantom_idx: Option<usize>,
    /// このフレームで書き換えた全文 (複数回書き換えても、続きから)
    work_text: Option<String>,
    commit_kind: Option<CommitKind>,
    commit_at: usize,
    /// 編集できるブロックの画面上の範囲 (これ以外のクリックで編集をやめる)
    rects: Vec<egui::Rect>,
    trans: Option<Trans>,
    undo_req: Option<UndoReq>,
    info: Option<EditInfo>,
    /// 最後のブロックの下端 (画面上)
    content_bottom: f32,
}

// ---------------------------------------------------------------------------
// ブロック ⇔ 書式つきテキスト
// ---------------------------------------------------------------------------

/// 段落・見出しで、プレビューの編集の対象にできるか。
/// 読み込める画像を含む段落は、画像を表示するため dev8 では編集の対象にしない (dev11 で対応する)
fn eligible(b: &Block, base_dir: Option<&std::path::Path>) -> bool {
    match &b.kind {
        BlockKind::Paragraph { inlines } | BlockKind::Heading { inlines, .. } => !inlines
            .iter()
            .any(|i| matches!(i, Inline::Image { url, .. } if resolve_image(url, base_dir).is_some())),
        _ => false,
    }
}

/// ブロックの (見出しの段階, 書式つきテキスト)
fn block_rich(b: &Block) -> Option<(Option<u8>, RichText)> {
    match &b.kind {
        BlockKind::Paragraph { inlines } => Some((None, RichText::from_inlines(inlines))),
        BlockKind::Heading { level, inlines } => Some((Some(*level), RichText::from_inlines(inlines))),
        _ => None,
    }
}

fn slice<'t>(text: &'t str, r: &Range<usize>) -> &'t str {
    let end = r.end.min(text.len());
    let start = r.start.min(end);
    text.get(start..end).unwrap_or("")
}

impl Active {
    fn from_block(b: &Block, text: &str, caret: Caret) -> Option<Active> {
        let (level, rich) = block_rich(b)?;
        let src = slice(text, &b.src).to_string();
        let n = rich.char_len();
        Some(Active {
            anchor: Anchor::Block(b.src.start),
            level,
            buf: to_buf(&rich),
            conv: Conventions::detect(&src),
            rich,
            typing_style: None,
            typing_at: 0,
            focus_req: true,
            caret: Some(match caret {
                Caret::Index(i) => i.min(n),
                Caret::Start => 0,
                Caret::End => n,
            }),
            sel_restore: None,
            last_src: src,
            galley: None,
            had_focus: false,
            link_popup: None,
            drag_anchor: None,
        })
    }

    fn phantom(pos: usize, level: Option<u8>) -> Active {
        Active {
            anchor: Anchor::New(pos),
            level,
            rich: RichText::default(),
            buf: String::new(),
            conv: Conventions::default(),
            typing_style: None,
            typing_at: 0,
            focus_req: true,
            caret: Some(0),
            sel_restore: None,
            last_src: String::new(),
            galley: None,
            had_focus: false,
            link_popup: None,
            drag_anchor: None,
        }
    }

    /// ブロックの原文 (本文が空なら `None`)
    fn body(&self) -> Option<String> {
        if self.rich.text.trim().is_empty() && self.rich.atoms.is_empty() {
            return None;
        }
        Some(body_of(self.level, &self.rich, &self.conv))
    }
}

/// `TextEdit` に渡す文字列。数式・画像の 1 文字を 2 文字にする
/// (組版の場所取りが 2 文字なので、編集欄の文字数をそろえる。間にカーソルは置かせない)
fn to_buf(r: &RichText) -> String {
    let mut s = String::with_capacity(r.text.len() + r.atoms.len() * 3);
    for c in r.text.chars() {
        s.push(c);
        if c == ATOM_CHAR {
            s.push(c);
        }
    }
    s
}

/// 書式つきテキストの文字の位置を、`to_buf` の文字列での位置にする
fn rich_to_buf_idx(text: &str, idx: usize) -> usize {
    idx + text.chars().take(idx).filter(|&c| c == ATOM_CHAR).count()
}

/// `to_buf` の文字列 (編集のあとで、2 文字がそろっていないこともある) での位置を、書式つきテキストでの位置にする。
/// 数式の 2 文字の間は、数式の前になる
fn buf_to_rich_idx(buf: &str, idx: usize) -> usize {
    let (mut rich, mut run) = (0, 0);
    for c in buf.chars().take(idx) {
        if c == ATOM_CHAR {
            run += 1;
            if run % 2 == 0 {
                rich += 1;
            }
        } else {
            run = 0;
            rich += 1;
        }
    }
    rich
}

/// `TextEdit` の文字列を、書式つきテキストの文字列に戻す。数式の 2 文字を 1 文字にし、
/// そろっていない 1 文字 (片方だけ消された数式) は取り除く
fn collapse(buf: &str) -> String {
    let mut out = String::with_capacity(buf.len());
    let mut run = 0usize;
    let flush = |out: &mut String, run: usize| {
        for _ in 0..run / 2 {
            out.push(ATOM_CHAR);
        }
    };
    for c in buf.chars() {
        if c == ATOM_CHAR {
            run += 1;
        } else {
            flush(&mut out, run);
            run = 0;
            out.push(c);
        }
    }
    flush(&mut out, run);
    out
}

/// カーソルが数式の 2 文字の間 (そろった文字列で) にあれば、数式の前後のどちらかへずらす。
/// `right` は、右へ動いてきたか
fn snap_mid(buf: &str, idx: usize, right: bool) -> usize {
    let chars: Vec<char> = buf.chars().collect();
    let mut k = 0;
    while k < chars.len() {
        if chars[k] != ATOM_CHAR {
            k += 1;
            continue;
        }
        let start = k;
        while k < chars.len() && chars[k] == ATOM_CHAR {
            k += 1;
        }
        if idx > start && idx < k && (idx - start) % 2 == 1 {
            return if right { idx + 1 } else { idx - 1 };
        }
    }
    idx
}

/// 書式つきテキストを、段落・見出しの原文にする
fn body_of(level: Option<u8>, rich: &RichText, conv: &Conventions) -> String {
    let md = rich.to_markdown(conv);
    match level {
        Some(l) => rich::heading_markdown(l, &md),
        None => md,
    }
}

// ---------------------------------------------------------------------------
// 書式つきテキストの組版
// ---------------------------------------------------------------------------

/// 数式を組めなかった・画像など、文字 1 つぶんの場所に「文字」を重ねて描くもの
#[derive(Clone, Debug)]
pub(super) struct LabelPh {
    idx: usize,
    label: String,
    color: Color32,
    size: f32,
}

/// 書式つきテキストの組版の結果
pub(super) struct RichJob {
    pub job: LayoutJob,
    pub links: Vec<LinkSpan>,
    pub marks: Vec<Mark>,
    pub maths: Vec<MathPh>,
    pub labels: Vec<LabelPh>,
}

/// `LayoutJob` に文字を足し、リンクと装飾の範囲 (文字数) を記録する
#[derive(Default)]
struct JobAcc {
    job: LayoutJob,
    links: Vec<LinkSpan>,
    marks: Vec<Mark>,
    n: usize,
}

impl JobAcc {
    fn add(&mut self, text: &str, fmt: TextFormat, link: Option<&String>, decos: &[(MarkKind, Color32)]) {
        let start = self.n;
        self.job.append(text, 0.0, fmt);
        self.n += text.chars().count();
        let end = self.n;
        if let Some(url) = link {
            match self.links.last_mut() {
                Some(l) if l.end == start && &l.url == url => l.end = end,
                _ => self.links.push(LinkSpan { start, end, url: url.clone() }),
            }
        }
        if start == end {
            return;
        }
        for &(kind, color) in decos {
            match self.marks.iter_mut().rev().find(|m| m.kind == kind) {
                Some(m) if m.end == start && m.color == color => m.end = end,
                _ => self.marks.push(Mark { start, end, kind, color }),
            }
        }
    }
}

/// 書式つきテキストを 1 つの `LayoutJob` にする。`job` の文字数は `r.text` の文字数と同じ
/// (数式・画像の 1 文字は、場所取りの 1 文字になる)。`cache` があれば数式を組む
pub(super) fn rich_job(
    ctx: &egui::Context,
    mut cache: Option<&mut MathCache>,
    r: &RichText,
    base: Base,
    th: &Theme,
) -> RichJob {
    let chars: Vec<char> = r.text.chars().collect();
    let styles = r.styles();
    let mut acc = JobAcc::default();
    let mut ph_sections: Vec<usize> = Vec::new();
    let mut maths: Vec<MathPh> = Vec::new();
    let mut labels: Vec<LabelPh> = Vec::new();
    let mut atom_k = 0;
    let mut i = 0;
    while i < chars.len() {
        let st = &styles[i];
        if chars[i] == ATOM_CHAR {
            let atom = r.atoms.get(atom_k);
            atom_k += 1;
            let family = if base.bold && th.bold_font { FontFamily::Name(BOLD_FAMILY.into()) } else { FontFamily::Proportional };
            let font_id = FontId::new(base.size, family);
            // (文字で示すもの, 色, 下線を引くか)
            let mut label: Option<(String, Color32)> = None;
            match atom {
                Some(Atom::Math { tex, display }) => {
                    let built = cache
                        .as_deref_mut()
                        .map(|c| c.get(ctx, tex, MathMode::Inline, base.size, base.color));
                    match built {
                        Some(Ok(m)) => {
                            let (text, fmt) = math_placeholder(ctx, &m, font_id.clone());
                            let idx = acc.n;
                            ph_sections.push(acc.job.sections.len());
                            acc.add(&text, fmt, None, &[]);
                            maths.push(MathPh { idx, count: MATH_PH_COUNT, tex: tex.clone(), display: *display, size: base.size, mbox: m });
                        }
                        other => {
                            let mode = if *display { MathMode::Display } else { MathMode::Inline };
                            let color = if matches!(other, Some(Err(_))) { th.err } else { base.color };
                            label = Some((math::markdown_source(tex, mode), color));
                        }
                    }
                }
                Some(Atom::Image { alt, .. }) => label = Some((format!("[画像: {alt}]"), th.weak)),
                None => label = Some(("?".to_string(), th.err)),
            }
            if let Some((text, color)) = label {
                let plain = FontId::new(base.size, FontFamily::Proportional);
                let (w, adv) = ctx.fonts(|f| {
                    let g = f.layout_no_wrap(text.clone(), plain.clone(), Color32::WHITE);
                    (g.size().x, f.glyph_width(&plain, MATH_PH_CHAR))
                });
                let fmt = TextFormat {
                    font_id: plain,
                    color: Color32::TRANSPARENT,
                    line_height: Some(text_line_h(base.size)),
                    extra_letter_spacing: w - adv * MATH_PH_COUNT as f32,
                    valign: egui::Align::Min,
                    ..Default::default()
                };
                let idx = acc.n;
                ph_sections.push(acc.job.sections.len());
                let decos: &[(MarkKind, Color32)] = if st.link.is_some() { &[(MarkKind::Underline, color)] } else { &[] };
                let ph: String = std::iter::repeat(MATH_PH_CHAR).take(MATH_PH_COUNT).collect();
                acc.add(&ph, fmt, st.link.as_ref(), decos);
                labels.push(LabelPh { idx, label: text, color, size: base.size });
            }
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < chars.len() && chars[j] != ATOM_CHAR && styles[j] == *st {
            j += 1;
        }
        let text: String = chars[i..j].iter().collect();
        if st.raw_html {
            acc.add(&text, mono_format(base.size, th.weak, th), None, &[]);
        } else {
            let (fmt, decos) = inline_format(base, th, st.strong, st.emph, st.code, st.link.is_some(), st.strike);
            acc.add(&text, fmt, st.link.as_ref(), &decos);
        }
        i = j;
    }
    if chars.is_empty() {
        // 空でも、行の高さが決まるよう、書式を持つ区間を 1 つ置く
        let (fmt, _) = inline_format(base, th, false, false, false, false, false);
        acc.add("", fmt, None, &[]);
    }
    // 数式の入った行を広げるため、場所取り以外の文字は行の上下の中央に置く
    if !ph_sections.is_empty() {
        for (i, sec) in acc.job.sections.iter_mut().enumerate() {
            if !ph_sections.contains(&i) {
                sec.format.valign = egui::Align::Center;
            }
        }
    }
    RichJob { job: acc.job, links: acc.links, marks: acc.marks, maths, labels }
}

/// 数式を組めなかった所・画像の場所取りの文字に、文字を重ねて描く
fn paint_labels(ui: &egui::Ui, galley: &Galley, origin: egui::Pos2, labels: &[LabelPh]) {
    if labels.is_empty() {
        return;
    }
    let origin = snap_pos(origin, ui.ctx().pixels_per_point());
    let rows = galley_glyph_rows(galley);
    for l in labels {
        let Some((first, boxes)) = rows.iter().find(|(first, b)| *first <= l.idx && l.idx < first + b.len()) else {
            continue;
        };
        let b = boxes[l.idx - first];
        let g = ui.fonts(|f| f.layout_no_wrap(l.label.clone(), FontId::new(l.size, FontFamily::Proportional), l.color));
        let Some(base_off) = g.rows.first().and_then(|r| r.glyphs.first()).map(|gl| gl.pos.y) else {
            continue;
        };
        ui.painter().galley(origin + egui::vec2(b.x0, b.base - base_off), g, l.color);
    }
}

// ---------------------------------------------------------------------------
// 開始・終了
// ---------------------------------------------------------------------------

impl<'a> EdRt<'a> {
    pub(super) fn begin(
        ctx: &egui::Context,
        doc: &'a MdDoc,
        opts: &ViewOpts,
        input: &'a EditIn<'a>,
        id_salt: egui::Id,
    ) -> EdRt<'a> {
        let key = id_salt.with("md_edit_state");
        let te_id = id_salt.with("md_edit_te");
        let mut st: Option<Active> = ctx.data(|d| d.get_temp::<Option<Active>>(key)).flatten();
        let base_dir = opts.base_dir.as_deref();
        let infos: Vec<TopInfo> = doc
            .blocks
            .iter()
            .map(|b| TopInfo { src: b.src.clone(), editable: eligible(b, base_dir) })
            .collect();
        let text = input.text;
        let (mut active_idx, mut phantom_idx) = (None, None);
        if let Some(a) = st.as_mut() {
            match a.anchor {
                Anchor::Block(start) => match infos.iter().position(|t| t.src.start == start && t.editable) {
                    Some(i) => {
                        active_idx = Some(i);
                        let b = &doc.blocks[i];
                        let now = slice(text, &b.src);
                        if now.trim_end() != a.last_src.trim_end() {
                            // 別の所 (ソースの編集・Undo) で書き換わった: 作り直す
                            let old_caret = TextEditState::load(ctx, te_id)
                                .and_then(|s| s.cursor.char_range())
                                .map_or(0, |c| c.primary.index);
                            if let Some((level, rich)) = block_rich(b) {
                                a.caret = Some(old_caret.min(rich.char_len()));
                                a.buf = to_buf(&rich);
                                a.rich = rich;
                                a.level = level;
                                a.conv = Conventions::detect(now);
                                a.last_src = now.to_string();
                                a.typing_style = None;
                                a.link_popup = None;
                            }
                        }
                    }
                    None => st = None,
                },
                Anchor::New(pos) => {
                    let mut pos = pos.min(text.len());
                    while !text.is_char_boundary(pos) {
                        pos -= 1;
                    }
                    a.anchor = Anchor::New(pos);
                    phantom_idx = Some(infos.iter().filter(|t| t.src.end <= pos).count());
                }
            }
        }
        EdRt {
            input,
            blocks: &doc.blocks,
            infos,
            key,
            te_id,
            st,
            active_idx,
            phantom_idx,
            work_text: None,
            commit_kind: None,
            commit_at: 0,
            rects: Vec::new(),
            trans: None,
            undo_req: None,
            info: None,
            content_bottom: f32::MIN,
        }
    }

    pub(super) fn phantom_idx(&self) -> Option<usize> {
        self.phantom_idx
    }

    pub(super) fn note_bottom(&mut self, y: f32) {
        self.content_bottom = self.content_bottom.max(y);
    }

    fn cur_text(&self) -> &str {
        self.work_text.as_deref().unwrap_or(self.input.text)
    }

    fn set_text(&mut self, text: String, kind: CommitKind, at: usize) {
        self.work_text = Some(text);
        self.commit_kind = Some(match (self.commit_kind, kind) {
            (Some(CommitKind::Point), _) | (_, CommitKind::Point) => CommitKind::Point,
            _ => CommitKind::Typing,
        });
        self.commit_at = at;
    }

    /// 編集できるブロックを、`from` から前 (`step` が負) か後ろ (正) へ探す
    fn find_editable(&self, from: Option<usize>, step: i32) -> Option<usize> {
        let mut i = from? as i64;
        while i >= 0 && (i as usize) < self.infos.len() {
            if self.infos[i as usize].editable {
                return Some(i as usize);
            }
            i += step as i64;
        }
        None
    }

    /// フレームの最後: クリックによる切り替えを行い、結果を `out` に入れ、状態を保存する。
    /// `pane` はスクロール領域の見える範囲
    pub(super) fn finish(mut self, ctx: &egui::Context, out: &mut PreviewOutput, pane: egui::Rect) {
        let (pressed, pos) = ctx.input(|i| (i.pointer.primary_pressed(), i.pointer.interact_pos()));
        let popup_open = self.st.as_ref().is_some_and(|a| a.link_popup.is_some());
        if self.trans.is_none() && pressed && !popup_open {
            if let Some(p) = pos.filter(|p| pane.contains(*p)) {
                if !self.rects.iter().any(|r| r.contains(p)) {
                    if p.y > self.content_bottom + 4.0 {
                        // 内容より下の空きをクリック: 最後の編集できるブロックの末尾 (なければ最後に空の段落)
                        let last = self.infos.len().checked_sub(1);
                        self.trans = Some(match last {
                            Some(l) if self.infos[l].editable => Trans::Activate { idx: l, caret: Caret::End },
                            _ => Trans::Phantom(self.input.text.len()),
                        });
                    } else {
                        self.trans = Some(Trans::Deactivate);
                    }
                }
            }
        }
        match self.trans.take() {
            Some(Trans::Activate { idx, caret }) => {
                self.st = self.blocks.get(idx).and_then(|b| Active::from_block(b, self.input.text, caret));
                ctx.request_repaint();
            }
            Some(Trans::Press { idx, at }) => {
                self.st = self.blocks.get(idx).and_then(|b| Active::from_block(b, self.input.text, Caret::Index(at)));
                if let Some(a) = self.st.as_mut() {
                    a.drag_anchor = Some(at.min(a.rich.char_len()));
                }
                ctx.request_repaint();
            }
            Some(Trans::Deactivate) => {
                self.st = None;
                ctx.request_repaint();
            }
            Some(Trans::Phantom(pos)) => {
                let mut a = Active::phantom(pos, None);
                a.focus_req = true;
                self.st = Some(a);
                ctx.request_repaint();
            }
            None => {}
        }
        if let Some(text) = self.work_text.take() {
            out.edit = Some(EditCommit { text, kind: self.commit_kind.unwrap_or(CommitKind::Typing), at: self.commit_at });
            ctx.request_repaint();
        }
        out.undo_req = self.undo_req;
        out.edit_info = self.info;
        out.active_src_line = self.st.as_ref().and_then(|a| match a.anchor {
            Anchor::Block(p) | Anchor::New(p) => {
                // 書き換えた後の全文で数える (このフレームの描画の結果)
                let t = out.edit.as_ref().map_or(self.input.text, |e| e.text.as_str());
                let p = p.min(t.len());
                Some(t.as_bytes()[..p].iter().filter(|&&b| b == b'\n').count() + 1)
            }
        });
        let st = self.st.take();
        ctx.data_mut(|d| d.insert_temp::<Option<Active>>(self.key, st));
    }
}

// ---------------------------------------------------------------------------
// キー操作
// ---------------------------------------------------------------------------

/// このフレームの前のカーソルの状態
#[derive(Clone, Copy)]
struct Ctl {
    sel: (usize, usize),
    caret: usize,
    len: usize,
    first_row: bool,
    last_row: bool,
}

impl Ctl {
    fn sel_empty(&self) -> bool {
        self.sel.0 == self.sel.1
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Act {
    Enter,
    BackspaceAtStart,
    DeleteAtEnd,
    Up,
    Down,
    Left,
    Right,
    Escape,
    Undo,
    Redo,
    Format(FormatCmd),
}

fn classify(key: egui::Key, m: egui::Modifiers, c: &Ctl) -> Option<Act> {
    use egui::Key;
    let plain = !m.alt && !m.command && !m.shift;
    let ctrl = m.command && !m.alt && !m.shift;
    let ctrl_shift = m.command && !m.alt && m.shift;
    Some(match key {
        Key::Enter if plain => Act::Enter,
        Key::Backspace if plain && c.sel_empty() && c.caret == 0 => Act::BackspaceAtStart,
        Key::Delete if plain && c.sel_empty() && c.caret == c.len => Act::DeleteAtEnd,
        Key::ArrowUp if plain && c.first_row => Act::Up,
        Key::ArrowDown if plain && c.last_row => Act::Down,
        Key::ArrowLeft if plain && c.sel_empty() && c.caret == 0 => Act::Left,
        Key::ArrowRight if plain && c.sel_empty() && c.caret == c.len => Act::Right,
        Key::Escape if plain => Act::Escape,
        Key::Z if ctrl => Act::Undo,
        Key::Z if ctrl_shift => Act::Redo,
        Key::Y if ctrl => Act::Redo,
        Key::B if ctrl => Act::Format(FormatCmd::Bold),
        Key::I if ctrl => Act::Format(FormatCmd::Italic),
        Key::K if ctrl => Act::Format(FormatCmd::Link),
        Key::X if ctrl_shift => Act::Format(FormatCmd::Strike),
        Key::C if ctrl_shift => Act::Format(FormatCmd::Code),
        Key::Num0 if ctrl => Act::Format(FormatCmd::Heading(0)),
        Key::Num1 if ctrl => Act::Format(FormatCmd::Heading(1)),
        Key::Num2 if ctrl => Act::Format(FormatCmd::Heading(2)),
        Key::Num3 if ctrl => Act::Format(FormatCmd::Heading(3)),
        Key::Num4 if ctrl => Act::Format(FormatCmd::Heading(4)),
        Key::Num5 if ctrl => Act::Format(FormatCmd::Heading(5)),
        Key::Num6 if ctrl => Act::Format(FormatCmd::Heading(6)),
        _ => return None,
    })
}

/// 編集欄が処理する前に、このフレームの最初の対象のキーを取り除いて返す
fn take_act(i: &mut egui::InputState, c: &Ctl, escape_only: bool) -> Option<Act> {
    let mut found = None;
    for (n, e) in i.events.iter().enumerate() {
        if let egui::Event::Key { key, pressed: true, modifiers, .. } = e {
            if let Some(a) = classify(*key, *modifiers, c).filter(|a| !escape_only || *a == Act::Escape) {
                found = Some((n, a));
                break;
            }
        }
    }
    let (n, a) = found?;
    i.events.remove(n);
    Some(a)
}

fn cursor_ctl(ctx: &egui::Context, te_id: egui::Id, st: &Active) -> Ctl {
    let len = st.rich.char_len();
    let range = TextEditState::load(ctx, te_id).and_then(|s| s.cursor.char_range());
    let (sel, caret) = match range {
        Some(r) => {
            let [a, b] = r.sorted();
            let f = |i: usize| buf_to_rich_idx(&st.buf, i).min(len);
            ((f(a.index), f(b.index)), f(r.primary.index))
        }
        None => ((0, 0), 0),
    };
    let caret_buf = range.map_or(0, |r| r.primary.index);
    let (mut first_row, mut last_row) = (false, false);
    if let Some(g) = &st.galley {
        let row = g.from_ccursor(CCursor::new(caret_buf)).rcursor.row;
        first_row = row == 0;
        last_row = row + 1 >= g.rows.len();
    }
    Ctl { sel, caret, len, first_row, last_row }
}

fn set_cursor(ctx: &egui::Context, te_id: egui::Id, range: CCursorRange) {
    let mut state = TextEditState::load(ctx, te_id).unwrap_or_default();
    state.cursor.set_char_range(Some(range));
    state.store(ctx, te_id);
}

// ---------------------------------------------------------------------------
// 原文への書き戻し
// ---------------------------------------------------------------------------

/// 編集中のブロックの内容を原文へ書き戻す。空なら原文のブロックを取り除いて `Anchor::New` にする。
/// `range` は原文でのブロックの範囲 (まだ原文にない段落なら `None`)。書き換えた後の範囲に更新する
fn sync_to_source(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, kind: CommitKind) {
    let body = st.body();
    match (body, range.clone()) {
        (None, Some(rg)) => {
            let (new, pos) = rich::remove_block_source(ed.cur_text(), rg);
            ed.set_text(new, CommitKind::Point, pos);
            st.anchor = Anchor::New(pos);
            st.last_src.clear();
            *range = None;
        }
        (None, None) => {}
        (Some(body), Some(rg)) => {
            let (new, r) = rich::replace_block_source(ed.cur_text(), rg, &body);
            if new != ed.cur_text() {
                ed.set_text(new, kind, r.start);
            }
            st.last_src = slice(ed.cur_text(), &r).to_string();
            *range = Some(r);
        }
        (Some(body), None) => {
            let Anchor::New(pos) = st.anchor else { return };
            let (new, r) = rich::insert_block_source(ed.cur_text(), pos, &body);
            ed.set_text(new, CommitKind::Point, r.start);
            st.anchor = Anchor::Block(r.start);
            st.last_src = slice(ed.cur_text(), &r).to_string();
            *range = Some(r);
        }
    }
}

/// 段落・見出しの隣のブロックを、結合のために読む: (見出しの段階, 書式つきテキスト, 流儀)
fn neighbour(ed: &EdRt, idx: usize) -> Option<(Option<u8>, RichText, Conventions)> {
    if !ed.infos.get(idx)?.editable {
        return None;
    }
    let b = &ed.blocks[idx];
    let (level, rich) = block_rich(b)?;
    Some((level, rich, Conventions::detect(slice(ed.input.text, &b.src))))
}

/// 書式の指示を適用する。原文を書き換えるなら true
fn apply_format(st: &mut Active, cmd: FormatCmd, ctl: &Ctl) -> bool {
    let (a, b) = ctl.sel;
    let attr = match cmd {
        FormatCmd::Bold => Some(Attr::Strong),
        FormatCmd::Italic => Some(Attr::Emph),
        FormatCmd::Strike => Some(Attr::Strike),
        FormatCmd::Code => Some(Attr::Code),
        _ => None,
    };
    if let Some(attr) = attr {
        if a < b {
            st.rich.toggle(a..b, attr);
            return true;
        }
        // 選択がないときは、次に打つ文字の書式を切り替える
        let mut s = match &st.typing_style {
            Some(s) if st.typing_at == ctl.caret => s.clone(),
            _ => st.rich.typing_style_at(ctl.caret),
        };
        let on = !s.has(attr);
        s.set(attr, on);
        st.typing_style = Some(s);
        st.typing_at = ctl.caret;
        return false;
    }
    match cmd {
        FormatCmd::Heading(n) => {
            let new = if n == 0 { None } else { Some(n.min(6)) };
            if st.level != new {
                st.level = new;
                return true;
            }
            false
        }
        FormatCmd::Link => {
            // 選択か、カーソルのある所のリンクの範囲
            let range = if a < b {
                Some((a, b))
            } else {
                link_run_at(&st.rich, ctl.caret)
            };
            if let Some((s, e)) = range {
                let cur = st.rich.style_at(s..e).link.unwrap_or_default();
                st.link_popup = Some(LinkPopup { url: cur, range: (s, e), first: true });
            }
            false
        }
        _ => false,
    }
}

/// 文字の位置 `pos` (の前後) にあるリンクの範囲
fn link_run_at(r: &RichText, pos: usize) -> Option<(usize, usize)> {
    let styles = r.styles();
    let at = |i: usize| styles.get(i).and_then(|s| s.link.clone());
    let link = at(pos).or_else(|| pos.checked_sub(1).and_then(at))?;
    let mut s = pos.min(styles.len());
    while s > 0 && styles[s - 1].link.as_ref() == Some(&link) {
        s -= 1;
    }
    let mut e = pos.min(styles.len());
    while e < styles.len() && styles[e].link.as_ref() == Some(&link) {
        e += 1;
    }
    (s < e).then_some((s, e))
}

fn edit_info(st: &Active, ctl: &Ctl) -> EditInfo {
    let (a, b) = ctl.sel;
    let style = match &st.typing_style {
        Some(t) if a == b && st.typing_at == ctl.caret => t.clone(),
        _ => st.rich.style_at(a..b),
    };
    EditInfo { level: st.level, strong: style.strong, emph: style.emph, strike: style.strike, code: style.code, link: style.link.is_some() }
}

/// リンクの URL の入力の小窓。確定したら `Some(Some(url))`、取り消しなら `Some(None)`
fn link_window(ctx: &egui::Context, id: egui::Id, p: &mut LinkPopup) -> Option<Option<String>> {
    let mut result = None;
    egui::Window::new("リンク")
        .id(id.with("md_link_win"))
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ctx, |ui| {
            ui.label("リンク先 (空にするとリンクを外します)");
            let r = ui.add(egui::TextEdit::singleline(&mut p.url).desired_width(320.0));
            if p.first {
                r.request_focus();
                p.first = false;
            }
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.horizontal(|ui| {
                if ui.button("OK").clicked() || enter {
                    result = Some(Some(p.url.trim().to_string()));
                }
                if ui.button("キャンセル").clicked() {
                    result = Some(None);
                }
            });
            if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                result = Some(None);
            }
        });
    result
}

// ---------------------------------------------------------------------------
// 描画
// ---------------------------------------------------------------------------

/// 最上位の段落・見出しを編集できる形で描く。編集の対象でなければ false (呼び出し側が通常どおり描く)
pub(super) fn render_editable(cx: &mut Cx, ui: &mut egui::Ui, b: &Block) -> bool {
    let idx = cx.top_idx;
    let Some(ed) = cx.ed.as_ref() else { return false };
    if !ed.infos.get(idx).is_some_and(|t| t.editable) {
        return false;
    }
    let size = cx.th.size;
    let (level, inlines) = match &b.kind {
        BlockKind::Heading { level, inlines } => (Some(*level), inlines),
        BlockKind::Paragraph { inlines } => (None, inlines),
        _ => return false,
    };
    let base = match level {
        Some(l) => Base {
            size: size * heading_scale(l),
            color: if l >= 6 { cx.th.weak } else { cx.th.strong },
            bold: true,
        },
        None => Base { size, color: cx.th.text, bold: false },
    };
    let top = ui.cursor().top();
    if ed.active_idx == Some(idx) {
        active_block(cx, ui, Some(b), idx, base, level);
    } else {
        passive_block(cx, ui, b, idx, base);
    }
    if let Some(l) = level {
        heading_tail(cx, ui, l, inlines, top);
    }
    true
}

/// 空の段落 (まだ原文にない) を、挿入位置に描く
pub(super) fn render_phantom(cx: &mut Cx, ui: &mut egui::Ui) {
    let size = cx.th.size;
    let Some(ed) = cx.ed.as_ref() else { return };
    let level = ed.st.as_ref().and_then(|a| a.level);
    let base = match level {
        Some(l) => Base {
            size: size * heading_scale(l),
            color: if l >= 6 { cx.th.weak } else { cx.th.strong },
            bold: true,
        },
        None => Base { size, color: cx.th.text, bold: false },
    };
    let idx = ed.phantom_idx.unwrap_or(0);
    active_block(cx, ui, None, idx, base, level);
    if let Some(l) = level {
        if l <= 2 {
            ui.add_space(size * 0.3);
            hline(ui);
        }
        ui.add_space(size * 0.2);
    }
}

/// 読み取りの表示 (クリックで編集に入る)
fn passive_block(cx: &mut Cx, ui: &mut egui::Ui, b: &Block, idx: usize, base: Base) {
    let Some((_, rich)) = block_rich(b) else { return };
    let ctx = ui.ctx().clone();
    let mut rj = rich_job(&ctx, Some(&mut *cx.math), &rich, base, &cx.th);
    rj.job.wrap.max_width = ui.available_width();
    let galley = ui.fonts(|f| f.layout_job(rj.job.clone()));
    let bg_idx = rj.marks.iter().any(|m| m.kind == MarkKind::Code).then(|| ui.painter().add(egui::Shape::Noop));
    let width = ui.available_width();
    let label = ui.add(Label::new(galley.clone()).selectable(false));
    // 文字のない右側のクリックも受け取る (行の末尾にカーソルを置く)
    let full = egui::Rect::from_min_size(label.rect.min, egui::vec2(width.max(label.rect.width()), label.rect.height()));
    let r = ui.interact(full, ui.id().with(("md_passive", idx)), egui::Sense::click());
    if r.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Text);
    }
    paint_decorations(cx, ui, &galley, label.rect.min, &rj, bg_idx);
    let ctrl = ui.input(|i| i.modifiers.command);
    if !rj.links.is_empty() && r.hovered() {
        if let Some(p) = ui.input(|i| i.pointer.hover_pos()) {
            if let Some(i) = char_at(&galley, p - label.rect.min) {
                if let Some(l) = rj.links.iter().find(|l| l.start <= i && i < l.end) {
                    link_response(cx, ui, &r, &l.url);
                }
            }
        }
    }
    // ボタンを押した時点で編集に入る (押したままドラッグすれば、そのまま選択できる)
    let pressed = ui.input(|i| i.pointer.primary_pressed());
    if pressed && !ctrl && r.contains_pointer() {
        if let Some(p) = ui.input(|i| i.pointer.interact_pos()) {
            let i = buf_to_rich_idx(&to_buf(&rich), galley.cursor_from_pos(p - label.rect.min).ccursor.index);
            if let Some(ed) = cx.ed.as_mut() {
                ed.trans = Some(Trans::Press { idx, at: i });
            }
        }
    }
    if let Some(ed) = cx.ed.as_mut() {
        ed.rects.push(r.rect);
        ed.content_bottom = ed.content_bottom.max(r.rect.bottom());
    }
}

/// 装飾 (インラインコードの背景・下線・取り消し線・数式・場所取りの文字) を描く
fn paint_decorations(cx: &mut Cx, ui: &egui::Ui, galley: &Galley, origin: egui::Pos2, rj: &RichJob, bg_idx: Option<egui::layers::ShapeIdx>) {
    let ppp = ui.ctx().pixels_per_point();
    if !rj.marks.is_empty() && ui.is_rect_visible(egui::Rect::from_min_size(origin, galley.size())) {
        let (bg, lines) = mark_shapes(snap_pos(origin, ppp), galley, &rj.marks);
        if let Some(i) = bg_idx {
            ui.painter().set(i, egui::Shape::Vec(bg));
        }
        ui.painter().extend(lines);
    }
    paint_maths_mode(&mut *cx.math, ui, egui::Id::new("md_rich_math"), galley, origin, &rj.maths, true);
    paint_labels(ui, galley, origin, &rj.labels);
}

/// 編集中のブロック (`b` が `None` なら、まだ原文にない空の段落)
fn active_block(cx: &mut Cx, ui: &mut egui::Ui, b: Option<&Block>, idx: usize, base: Base, level: Option<u8>) {
    let ctx = ui.ctx().clone();
    let Some(mut st) = cx.ed.as_mut().and_then(|e| e.st.take()) else { return };
    let (te_id, input) = {
        let ed = cx.ed.as_ref().expect("ed");
        (ed.te_id, ed.input)
    };
    if b.is_some() {
        st.level = level;
    }
    let composing = input.composing;
    let mut range: Option<Range<usize>> = b.map(|b| b.src.clone());
    let (prev_i, next_i) = if b.is_some() { (idx.checked_sub(1), Some(idx + 1)) } else { (idx.checked_sub(1), Some(idx)) };
    let has_focus = ui.memory(|m| m.has_focus(te_id));

    // 変換の途中は、書き戻しもキー操作もしない (IME に任せる)
    let mut structural = false;
    if !composing {
        let mut ctl = cursor_ctl(&ctx, te_id, &st);
        if st.typing_style.is_some() && st.typing_at != ctl.caret {
            st.typing_style = None;
        }
        // 書式の指示 (ツールバー・メニュー)
        let mut acts: Vec<Act> = Vec::new();
        if let Some(cmd) = input.format_cmd {
            acts.push(Act::Format(cmd));
            st.focus_req = true;
        }
        // 小窓が開いている間は、編集欄へのキーを奪わない
        if (has_focus || st.had_focus) && st.link_popup.is_none() {
            if let Some(a) = ctx.input_mut(|i| take_act(i, &ctl, !has_focus)) {
                acts.push(a);
            }
        }
        for act in acts {
            let ed = cx.ed.as_mut().expect("ed");
            match act {
                Act::Undo => ed.undo_req = Some(UndoReq::Undo),
                Act::Redo => ed.undo_req = Some(UndoReq::Redo),
                Act::Escape => ed.trans = Some(Trans::Deactivate),
                Act::Format(cmd) => {
                    if apply_format(&mut st, cmd, &ctl) {
                        st.sel_restore = Some(ctl.sel);
                        sync_to_source(ed, &mut st, &mut range, CommitKind::Point);
                        st.buf = to_buf(&st.rich);
                    }
                }
                Act::Enter => {
                    structural = true;
                    do_enter(ed, &mut st, &mut range, &ctl);
                }
                Act::BackspaceAtStart => {
                    structural = true;
                    do_backspace(ed, &mut st, &mut range, &ctl, idx, b.is_some());
                }
                Act::DeleteAtEnd => {
                    structural = true;
                    do_delete(ed, &mut st, &mut range, idx, b.is_some());
                }
                Act::Up | Act::Left => {
                    if let Some(j) = ed.find_editable(prev_i, -1) {
                        ed.trans = Some(Trans::Activate { idx: j, caret: Caret::End });
                    }
                }
                Act::Down | Act::Right => {
                    if let Some(j) = ed.find_editable(next_i, 1) {
                        ed.trans = Some(Trans::Activate { idx: j, caret: Caret::Start });
                    }
                }
            }
            ctl = cursor_ctl(&ctx, te_id, &st);
        }
    }

    // 小窓
    if let Some(mut p) = st.link_popup.take() {
        match link_window(&ctx, te_id, &mut p) {
            Some(Some(url)) => {
                let link = (!url.is_empty()).then_some(url);
                st.rich.set_link(p.range.0..p.range.1, link);
                st.sel_restore = Some(p.range);
                st.focus_req = true;
                let ed = cx.ed.as_mut().expect("ed");
                sync_to_source(ed, &mut st, &mut range, CommitKind::Point);
            }
            Some(None) => {
                st.sel_restore = Some(p.range);
                st.focus_req = true;
            }
            None => st.link_popup = Some(p),
        }
    }

    if std::mem::take(&mut st.focus_req) {
        ctx.memory_mut(|m| m.request_focus(te_id));
    }
    // 書式つきテキストでの位置 (文字) を、編集欄の文字列での位置にして置く
    if let Some(c) = st.caret.take() {
        let c = rich_to_buf_idx(&st.rich.text, c.min(st.rich.char_len()));
        set_cursor(&ctx, te_id, CCursorRange::one(CCursor::new(c)));
    } else if let Some((a, b)) = st.sel_restore.take() {
        let n = st.rich.char_len();
        let (a, b) = (rich_to_buf_idx(&st.rich.text, a.min(n)), rich_to_buf_idx(&st.rich.text, b.min(n)));
        set_cursor(&ctx, te_id, CCursorRange::two(CCursor::new(a), CCursor::new(b)));
    }
    let prev_caret_buf = TextEditState::load(&ctx, te_id).and_then(|s| s.cursor.char_range()).map_or(0, |r| r.primary.index);

    // 構造を変えた (分割・結合) フレームでは、残りの入力を編集欄に渡さない (古い位置への入力になるため)
    if structural {
        ctx.input_mut(|i| {
            i.events.retain(|e| {
                !matches!(e, egui::Event::Key { .. } | egui::Event::Text(_) | egui::Event::Paste(_) | egui::Event::Ime(_))
            })
        });
    }

    // 編集欄
    let typing_snapshot = st.typing_style.clone();
    let captured: std::cell::RefCell<Option<RichJob>> = std::cell::RefCell::new(None);
    let ppp = ui.ctx().pixels_per_point();
    let _ = ppp;
    let out = {
        let Active { buf, rich, .. } = &mut st;
        let th = &cx.th;
        let math = &mut *cx.math;
        let mut math_opt = Some(math);
        let rich_ref: &RichText = rich;
        let rich_buf = to_buf(rich_ref);
        let mut layouter = |ui: &egui::Ui, s: &str, wrap_width: f32| {
            let ctx = ui.ctx();
            let tmp;
            let mut exact = true;
            let r: &RichText = if s == rich_buf {
                rich_ref
            } else {
                // 入力の直後・変換中: 編集後の文字列に書式を合わせた仮のもので組む
                let mut t = rich_ref.clone();
                t.apply_edit(&collapse(s), typing_snapshot.as_ref());
                if to_buf(&t) == s {
                    tmp = t;
                    &tmp
                } else {
                    exact = false;
                    rich_ref
                }
            };
            let mut rj = rich_job(ctx, math_opt.as_deref_mut(), r, base, th);
            // 数式の 2 文字がそろわないとき (片方だけ消した直後など) は、そのまま文字で組む
            if !exact {
                rj.job = LayoutJob::simple(s.to_owned(), FontId::new(base.size, FontFamily::Proportional), base.color, wrap_width);
            }
            rj.job.wrap.max_width = wrap_width;
            let galley = ui.fonts(|f| f.layout_job(rj.job.clone()));
            *captured.borrow_mut() = Some(rj);
            galley
        };
        let old_fill = crate::hide_selection_fill(ui, composing);
        let bg_idx = ui.painter().add(egui::Shape::Noop);
        let fill_slot = crate::reserve_preedit_slot(ui);
        let out = egui::TextEdit::multiline(buf)
            .id(te_id)
            .frame(false)
            .margin(egui::Margin::ZERO)
            .font(egui::FontId::proportional(1.0))
            .desired_rows(1)
            .desired_width(ui.available_width())
            .layouter(&mut layouter)
            .show(ui);
        ui.visuals_mut().selection.bg_fill = old_fill;
        crate::paint_preedit_for(ui, &out, composing, input.segs, old_fill, fill_slot);
        (out, bg_idx)
    };
    let (out, bg_idx) = out;
    let rj = captured.into_inner();
    if let Some(rj) = &rj {
        let g = out.galley.clone();
        paint_decorations(cx, ui, &g, out.galley_pos, rj, Some(bg_idx));
        // Ctrl+クリックでリンクを開く
        let ctrl = ui.input(|i| i.modifiers.command);
        if !rj.links.is_empty() && out.response.hovered() {
            if let Some(p) = ui.input(|i| i.pointer.hover_pos()) {
                if let Some(i) = char_at(&g, p - out.galley_pos) {
                    if let Some(l) = rj.links.iter().find(|l| l.start <= i && i < l.end) {
                        if ctrl {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            if out.response.clicked() && cx.out.open_link.is_none() {
                                cx.out.open_link = Some(l.url.clone());
                            }
                        }
                    }
                }
            }
        }
    }
    st.galley = Some(out.galley.clone());
    st.had_focus = out.response.has_focus();
    // 押したまま動かしている間は、押した位置からポインターの位置までを選択する
    if let Some(anchor) = st.drag_anchor {
        let (down, pos) = ctx.input(|i| (i.pointer.primary_down(), i.pointer.interact_pos()));
        match pos.filter(|_| down) {
            Some(p) => {
                let a = rich_to_buf_idx(&st.rich.text, anchor.min(st.rich.char_len()));
                let b = snap_mid(&st.buf, out.galley.cursor_from_pos(p - out.galley_pos).ccursor.index, true);
                set_cursor(&ctx, te_id, CCursorRange::two(CCursor::new(a), CCursor::new(b)));
                // 見えている範囲の上下の外まで動かしたら、その方向へスクロールする
                let clip = ui.clip_rect();
                let dy = if p.y < clip.top() {
                    (clip.top() - p.y).min(30.0)
                } else if p.y > clip.bottom() {
                    -(p.y - clip.bottom()).min(30.0)
                } else {
                    0.0
                };
                if dy != 0.0 {
                    ui.scroll_with_delta(egui::vec2(0.0, dy));
                }
                ctx.request_repaint();
            }
            None => st.drag_anchor = None,
        }
    }

    // 入力された文字を書式つきテキストに反映し、原文へ書き戻す
    if !composing && st.buf != to_buf(&st.rich) {
        let cursor_after = out.cursor_range.map(|c| buf_to_rich_idx(&st.buf, c.primary.ccursor.index));
        let collapsed = collapse(&st.buf);
        let ts = st.typing_style.take();
        st.rich.apply_edit_with_cursor(&collapsed, ts.as_ref(), cursor_after);
        let edited = std::mem::replace(&mut st.buf, to_buf(&st.rich));
        if edited != st.buf {
            st.caret = Some(cursor_after.unwrap_or(0).min(st.rich.char_len()));
        }
        let ed = cx.ed.as_mut().expect("ed");
        sync_to_source(ed, &mut st, &mut range, CommitKind::Typing);
        ctx.request_repaint();
    } else if !composing {
        // 数式の 2 文字の間にカーソルが来たら、前後へずらす
        if let Some(cr) = out.cursor_range {
            let fix = |c: CCursor| {
                let n = snap_mid(&st.buf, c.index, c.index > prev_caret_buf);
                if n != c.index {
                    CCursor::new(n)
                } else {
                    c
                }
            };
            let (p, q) = (fix(cr.primary.ccursor), fix(cr.secondary.ccursor));
            if p != cr.primary.ccursor || q != cr.secondary.ccursor {
                set_cursor(&ctx, te_id, CCursorRange { primary: p, secondary: q });
                ctx.request_repaint();
            }
        }
    }

    // ツールバーの表示
    let ctl = cursor_ctl(&ctx, te_id, &st);
    let info = edit_info(&st, &ctl);
    let ed = cx.ed.as_mut().expect("ed");
    ed.info = Some(info);
    ed.rects.push(out.response.rect);
    ed.content_bottom = ed.content_bottom.max(out.response.rect.bottom());
    ed.st = Some(st);
}

// ---------------------------------------------------------------------------
// Enter・BackSpace・Delete
// ---------------------------------------------------------------------------

/// 「見出しの段階 (段落なら None)」で書式つきテキストを原文にする
fn md_of(level: Option<u8>, r: &RichText, conv: &Conventions) -> String {
    body_of(level, r, conv)
}

/// Enter: カーソルの所で段落を分ける (選択があれば先に消す)
fn do_enter(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, ctl: &Ctl) {
    let (a, b) = ctl.sel;
    let left = st.rich.split_at(a).0;
    let right = st.rich.split_at(b).1;
    // 前半が空 (行頭の Enter・空の段落) のときは、空の段落を作れないので何もしない
    if left.text.trim().is_empty() && left.atoms.is_empty() {
        return;
    }
    let left_md = md_of(st.level, &left, &st.conv);
    let right_empty = right.text.trim().is_empty() && right.atoms.is_empty();
    let Some(rg) = range.clone() else { return };
    if right_empty {
        let (new, r) = rich::replace_block_source(ed.cur_text(), rg, &left_md);
        ed.set_text(new, CommitKind::Point, r.start);
        // 続きの段落は、原文にはまだ作らない
        st.rich = RichText::default();
        st.buf.clear();
        st.level = None;
        st.anchor = Anchor::New(r.end);
        st.last_src.clear();
        st.typing_style = None;
        st.caret = Some(0);
        st.focus_req = true;
        *range = None;
        return;
    }
    let right_md = right.to_markdown(&st.conv);
    let crlf = rich::block_is_crlf(ed.cur_text(), &rg);
    let body = format!("{left_md}\n\n{right_md}");
    let (new, r) = rich::replace_block_source(ed.cur_text(), rg, &body);
    // 後半の段落の開始位置: 前半 (改行の書き方に合わせた長さ) と空行のあと
    let left_len = if crlf { left_md.replace('\n', "\r\n").len() } else { left_md.len() };
    let eol = if crlf { 2 } else { 1 };
    let right_start = r.start + left_len + 2 * eol;
    ed.set_text(new, CommitKind::Point, r.start);
    st.rich = right;
    st.buf = to_buf(&st.rich);
    st.level = None;
    st.anchor = Anchor::Block(right_start);
    st.last_src = slice(ed.cur_text(), &(right_start..r.end.max(right_start))).to_string();
    st.conv = Conventions::detect(&st.last_src);
    st.typing_style = None;
    st.caret = Some(0);
    st.focus_req = true;
    *range = Some(right_start..r.end.max(right_start));
}

/// 行頭の BackSpace: 見出しなら段落にし、段落なら前の段落・見出しとつなぐ
fn do_backspace(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, _ctl: &Ctl, idx: usize, real: bool) {
    if !real {
        // 空の段落: 前の編集できるブロックの末尾へ戻る (隣り合っているときだけ)
        if let Some(j) = idx.checked_sub(1).filter(|&j| ed.infos[j].editable) {
            ed.trans = Some(Trans::Activate { idx: j, caret: Caret::End });
        }
        return;
    }
    if st.level.is_some() {
        st.level = None;
        st.caret = Some(0);
        sync_to_source(ed, st, range, CommitKind::Point);
        return;
    }
    let Some(pi) = idx.checked_sub(1) else { return };
    let Some((plevel, prich, pconv)) = neighbour(ed, pi) else { return };
    let Some(rg) = range.clone() else { return };
    let join = prich.char_len();
    let merged = RichText::concat(&prich, &st.rich);
    let body = md_of(plevel, &merged, &pconv);
    let start = ed.infos[pi].src.start;
    let (new, r) = rich::replace_block_source(ed.cur_text(), start..rg.end, &body);
    ed.set_text(new, CommitKind::Point, r.start);
    st.rich = merged;
    st.buf = to_buf(&st.rich);
    st.level = plevel;
    st.conv = pconv;
    st.anchor = Anchor::Block(start);
    st.last_src = slice(ed.cur_text(), &r).to_string();
    st.typing_style = None;
    st.caret = Some(join);
    st.focus_req = true;
    *range = Some(r);
}

/// 行末の Delete: 次の段落・見出しをつなぐ
fn do_delete(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, idx: usize, real: bool) {
    if !real {
        return;
    }
    let Some((_, nrich, _)) = neighbour(ed, idx + 1) else { return };
    let Some(rg) = range.clone() else { return };
    let join = st.rich.char_len();
    let merged = RichText::concat(&st.rich, &nrich);
    let body = md_of(st.level, &merged, &st.conv);
    let nend = ed.infos[idx + 1].src.end;
    let (new, r) = rich::replace_block_source(ed.cur_text(), rg.start..nend, &body);
    ed.set_text(new, CommitKind::Point, r.start);
    st.rich = merged;
    st.buf = to_buf(&st.rich);
    st.last_src = slice(ed.cur_text(), &r).to_string();
    st.typing_style = None;
    st.caret = Some(join);
    st.focus_req = true;
    *range = Some(r);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown::parse;
    use egui::{Event, Key, Modifiers};

    const CTRL: Modifiers = Modifiers { alt: false, ctrl: true, shift: false, mac_cmd: false, command: true };
    const CTRL_SHIFT: Modifiers = Modifiers { alt: false, ctrl: true, shift: true, mac_cmd: false, command: true };
    const SHIFT: Modifiers = Modifiers { alt: false, ctrl: false, shift: true, mac_cmd: false, command: false };

    /// `show_edit` を、本文の書き換えを反映しながら動かす道具
    struct H {
        ctx: egui::Context,
        text: String,
        doc: MdDoc,
        top: f32,
        blocks: Vec<crate::markdown::sync::BlockPos>,
        commits: Vec<EditCommit>,
        undo: Vec<UndoReq>,
        info: Option<EditInfo>,
        opens: Vec<String>,
        t: f64,
        composing: bool,
    }

    impl H {
        fn new(src: &str) -> H {
            let ctx = egui::Context::default();
            ctx.set_fonts(crate::build_font_definitions());
            let mut h = H {
                ctx,
                text: src.to_string(),
                doc: parse(src),
                top: 0.0,
                blocks: Vec::new(),
                commits: Vec::new(),
                undo: Vec::new(),
                info: None,
                opens: Vec::new(),
                t: 0.0,
                composing: false,
            };
            h.frame(vec![], None);
            h.frame(vec![], None);
            h
        }

        fn frame(&mut self, events: Vec<Event>, fmt: Option<FormatCmd>) -> PreviewOutput {
            self.t += 0.05;
            let raw = egui::RawInput {
                time: Some(self.t),
                events,
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
                ..Default::default()
            };
            let opts = ViewOpts { font_size: 14.0, base_dir: None, scroll_to: None, set_scroll_y: None };
            let ein = EditIn { text: &self.text, editable: true, composing: self.composing, segs: &[], format_cmd: fmt };
            let mut out = None;
            let mut top = 0.0;
            let doc = &self.doc;
            let _ = self.ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    top = ui.cursor().top();
                    out = Some(show_edit(ui, doc, &opts, &ein, egui::Id::new("t")));
                });
            });
            let out = out.unwrap();
            self.top = top;
            self.blocks = out.block_pos.clone();
            self.info = out.edit_info;
            if let Some(u) = out.undo_req {
                self.undo.push(u);
            }
            if let Some(l) = &out.open_link {
                self.opens.push(l.clone());
            }
            if let Some(c) = out.edit.clone() {
                self.text = c.text.clone();
                self.doc = parse(&self.text);
                self.commits.push(c);
            }
            out
        }

        fn settle(&mut self) {
            for _ in 0..3 {
                self.frame(vec![], None);
            }
        }

        fn ptr(&self, x: f32, y: f32, pressed: Option<bool>) -> Vec<Event> {
            let pos = egui::pos2(x, y);
            let mut v = vec![Event::PointerMoved(pos)];
            if let Some(p) = pressed {
                v.push(Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: p, modifiers: Modifiers::NONE });
            }
            v
        }

        /// 上から `i` 番目の葉のブロックの中ほどをクリックして編集に入る
        fn click_block(&mut self, i: usize) {
            let (_, y0, y1) = self.blocks[i].clone();
            let y = self.top + (y0 + y1) / 2.0;
            let x = 70.0;
            self.frame(self.ptr(x, y, None), None);
            self.frame(self.ptr(x, y, Some(true)), None);
            self.frame(self.ptr(x, y, Some(false)), None);
            self.settle();
        }

        fn key(&mut self, key: Key, modifiers: Modifiers) -> PreviewOutput {
            let ev = Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers };
            let out = self.frame(vec![ev], None);
            self.settle();
            out
        }

        fn type_text(&mut self, s: &str) {
            self.frame(vec![Event::Text(s.to_string())], None);
            self.settle();
        }

        /// 行頭にカーソルを置き、右へ `n` 文字進む
        fn caret_at(&mut self, n: usize) {
            self.key(Key::Home, Modifiers::NONE);
            for _ in 0..n {
                self.key(Key::ArrowRight, Modifiers::NONE);
            }
        }
    }

    const DOC: &str = "# 見出し\n\nAlpha beta\n\nGamma\n";

    #[test]
    fn press_and_drag_on_other_block_selects() {
        let mut h = H::new(DOC);
        // 先に別のブロック (見出し) を編集しておく
        h.click_block(0);
        assert_eq!(h.info.unwrap().level, Some(1));
        // 段落の左端で押し、押したまま右へ動かしてから離す
        let (_, y0, y1) = h.blocks[1].clone();
        let y = h.top + (y0 + y1) / 2.0;
        h.frame(h.ptr(21.0, y, None), None);
        h.frame(h.ptr(21.0, y, Some(true)), None);
        for x in [40.0, 70.0, 200.0] {
            h.frame(h.ptr(x, y, None), None);
        }
        h.frame(h.ptr(200.0, y, Some(false)), None);
        h.settle();
        assert_eq!(h.info.unwrap().level, None, "段落の編集に入る");
        // 選んだ範囲 (全体) を太字にする
        h.key(Key::B, CTRL);
        assert_eq!(h.text, "# 見出し\n\n**Alpha beta**\n\nGamma\n");
    }

    #[test]
    fn dragging_selects_without_scrolling_the_page() {
        // 画面より長い文書
        let long: String = (0..60).map(|i| format!("段落 {i} の文字です。\n\n")).collect();
        let mut h = H::new(&long);
        let (_, y0, y1) = h.blocks[10].clone();
        let y = h.top + (y0 + y1) / 2.0;
        h.frame(h.ptr(30.0, y, None), None);
        h.frame(h.ptr(30.0, y, Some(true)), None);
        // 上へ引きずる (ドラッグでスクロールするなら、ページが下へ動く)
        let mut last = None;
        for dy in [20.0, 60.0, 120.0] {
            last = Some(h.frame(h.ptr(30.0, y - dy, None), None));
        }
        h.frame(h.ptr(30.0, y - 120.0, Some(false)), None);
        assert_eq!(last.unwrap().scroll_y, 0.0, "ドラッグでページがスクロールしない");
        assert!(h.info.is_some(), "編集に入っている");
    }

    #[test]
    fn typing_changes_only_that_block() {
        let mut h = H::new(DOC);
        h.click_block(1);
        assert!(h.info.is_some(), "編集に入る");
        h.key(Key::End, Modifiers::NONE);
        h.type_text("!");
        assert_eq!(h.text, "# 見出し\n\nAlpha beta!\n\nGamma\n");
        assert_eq!(h.commits.last().unwrap().kind, CommitKind::Typing);
        h.type_text("*");
        assert_eq!(h.text, "# 見出し\n\nAlpha beta!\\*\n\nGamma\n", "打った * は記号ではなく文字");
        // 文字を消す
        h.key(Key::Backspace, Modifiers::NONE);
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, DOC.replace("beta", "beta"));
    }

    #[test]
    fn bold_with_selection_and_typing_style() {
        let mut h = H::new(DOC);
        h.click_block(1);
        h.caret_at(0);
        for _ in 0..5 {
            h.key(Key::ArrowRight, SHIFT);
        }
        h.key(Key::B, CTRL);
        assert_eq!(h.text, "# 見出し\n\n**Alpha** beta\n\nGamma\n");
        assert_eq!(h.commits.last().unwrap().kind, CommitKind::Point);
        assert!(h.info.unwrap().strong, "選択が太字なので、ボタンは押された状態");
        // もう一度で外れる
        h.key(Key::B, CTRL);
        assert_eq!(h.text, DOC);
        // 選択がないとき: 次に打つ文字だけ太字
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::B, CTRL);
        assert_eq!(h.text, DOC, "書式の切り替えだけでは原文は変わらない");
        h.type_text("X");
        assert_eq!(h.text, "# 見出し\n\nAlpha beta**X**\n\nGamma\n");
        h.type_text("Y");
        assert_eq!(h.text, "# 見出し\n\nAlpha beta**XY**\n\nGamma\n", "続けて打つと太字のまま");
    }

    #[test]
    fn format_cmd_from_toolbar_keeps_selection() {
        let mut h = H::new(DOC);
        h.click_block(1);
        h.caret_at(0);
        for _ in 0..5 {
            h.key(Key::ArrowRight, SHIFT);
        }
        h.frame(vec![], Some(FormatCmd::Italic));
        h.settle();
        assert_eq!(h.text, "# 見出し\n\n*Alpha* beta\n\nGamma\n");
        h.frame(vec![], Some(FormatCmd::Strike));
        h.settle();
        assert_eq!(h.text, "# 見出し\n\n~~*Alpha*~~ beta\n\nGamma\n");
        h.frame(vec![], Some(FormatCmd::Code));
        h.settle();
        assert!(h.text.contains("`Alpha`"), "{:?}", h.text);
    }

    #[test]
    fn enter_splits_and_enter_at_end_makes_phantom() {
        let mut h = H::new(DOC);
        h.click_block(1);
        h.caret_at(6);
        h.key(Key::Enter, Modifiers::NONE);
        assert_eq!(h.text, "# 見出し\n\nAlpha\n\nbeta\n\nGamma\n");
        assert_eq!(h.commits.last().unwrap().kind, CommitKind::Point);
        // 後半に移っている: 文字を打つと後半に入る
        h.type_text("Z");
        assert_eq!(h.text, "# 見出し\n\nAlpha\n\nZbeta\n\nGamma\n");
        // 末尾で Enter: 空の段落 (まだ原文にない)
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::Enter, Modifiers::NONE);
        assert_eq!(h.text, "# 見出し\n\nAlpha\n\nZbeta\n\nGamma\n");
        h.type_text("N");
        assert_eq!(h.text, "# 見出し\n\nAlpha\n\nZbeta\n\nN\n\nGamma\n");
        // 空の段落の位置が、文書の末尾でも同じ
        h.click_block(h.blocks.len() - 1);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::Enter, Modifiers::NONE);
        h.type_text("E");
        assert_eq!(h.text, "# 見出し\n\nAlpha\n\nZbeta\n\nN\n\nGamma\n\nE\n");
    }

    #[test]
    fn enter_in_heading_makes_paragraph() {
        let mut h = H::new(DOC);
        h.click_block(0);
        h.caret_at(1);
        h.key(Key::Enter, Modifiers::NONE);
        assert_eq!(h.text, "# 見\n\n出し\n\nAlpha beta\n\nGamma\n");
    }

    #[test]
    fn backspace_at_start_merges_and_heading_becomes_paragraph() {
        let mut h = H::new(DOC);
        h.click_block(2);
        h.caret_at(0);
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, "# 見出し\n\nAlpha betaGamma\n");
        // つないだ点にカーソルがある: 続けて打つとそこに入る
        h.type_text("_");
        assert_eq!(h.text, "# 見出し\n\nAlpha beta_Gamma\n");
        // 見出しの行頭の BackSpace は、まず段落にする。次でつなぐ先がないので何もしない
        h.click_block(0);
        h.caret_at(0);
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, "見出し\n\nAlpha beta_Gamma\n");
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, "見出し\n\nAlpha beta_Gamma\n");
    }

    #[test]
    fn backspace_does_not_merge_into_other_kinds() {
        let mut h = H::new("```\ncode\n```\n\nText\n");
        h.click_block(1);
        h.caret_at(0);
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, "```\ncode\n```\n\nText\n");
    }

    #[test]
    fn delete_at_end_merges_next() {
        let mut h = H::new(DOC);
        h.click_block(1);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::Delete, Modifiers::NONE);
        assert_eq!(h.text, "# 見出し\n\nAlpha betaGamma\n");
    }

    #[test]
    fn arrow_keys_move_between_blocks() {
        let mut h = H::new(DOC);
        h.click_block(1);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::ArrowRight, Modifiers::NONE); // 末尾 → 次のブロックの先頭
        h.type_text("Q");
        assert_eq!(h.text, "# 見出し\n\nAlpha beta\n\nQGamma\n");
        h.key(Key::ArrowUp, Modifiers::NONE); // 1 行だけなので前のブロックへ (末尾)
        h.type_text(">");
        assert_eq!(h.text, "# 見出し\n\nAlpha beta>\n\nQGamma\n");
        h.key(Key::ArrowUp, Modifiers::NONE);
        h.type_text("?");
        assert!(h.text.starts_with("# 見出し?\n"), "{:?}", h.text);
        h.key(Key::Escape, Modifiers::NONE);
        assert!(h.info.is_none(), "Esc で編集をやめる");
    }

    #[test]
    fn arrow_skips_non_editable_blocks() {
        let mut h = H::new("First\n\n```\ncode\n```\n\nLast\n");
        h.click_block(2);
        h.caret_at(0);
        h.key(Key::ArrowLeft, Modifiers::NONE);
        h.type_text("+");
        assert_eq!(h.text, "First+\n\n```\ncode\n```\n\nLast\n");
    }

    #[test]
    fn deleting_all_removes_block_and_phantom_reinserts() {
        let mut h = H::new(DOC);
        h.click_block(1);
        h.key(Key::A, CTRL);
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, "# 見出し\n\nGamma\n");
        assert_eq!(h.commits.last().unwrap().kind, CommitKind::Point);
        h.type_text("x");
        assert_eq!(h.text, "# 見出し\n\nx\n\nGamma\n");
        // 最後のブロックを消して、また打つ
        h.click_block(2);
        h.key(Key::A, CTRL);
        h.key(Key::Delete, Modifiers::NONE);
        assert_eq!(h.text, "# 見出し\n\nx\n");
        h.type_text("y");
        assert_eq!(h.text, "# 見出し\n\nx\n\ny\n");
    }

    #[test]
    fn heading_level_by_shortcut() {
        let mut h = H::new(DOC);
        h.click_block(1);
        h.key(Key::Num2, CTRL);
        assert_eq!(h.text, "# 見出し\n\n## Alpha beta\n\nGamma\n");
        assert_eq!(h.info.unwrap().level, Some(2));
        h.key(Key::Num0, CTRL);
        assert_eq!(h.text, DOC);
        h.frame(vec![], Some(FormatCmd::Heading(3)));
        h.settle();
        assert_eq!(h.text, "# 見出し\n\n### Alpha beta\n\nGamma\n");
    }

    #[test]
    fn other_blocks_are_preserved_byte_for_byte_with_crlf() {
        let src = "# T\r\n\r\n- a\r\n- b\r\n\r\nAlpha beta\r\n\r\n| x | y |\r\n|---|---|\r\n| 1 | 2 |\r\n\r\n```\r\ncode\r\n```\r\n";
        let mut h = H::new(src);
        let i = h.doc.blocks.iter().position(|b| matches!(&b.kind, BlockKind::Paragraph { .. })).unwrap();
        // 葉のブロックの順 (リストの項目も葉)
        let leaf = h.blocks.iter().position(|b| b.0 == h.doc.blocks[i].src).unwrap();
        h.click_block(leaf);
        h.key(Key::End, Modifiers::NONE);
        h.type_text("!");
        assert_eq!(h.text, src.replace("Alpha beta", "Alpha beta!"));
        h.key(Key::Enter, Modifiers::NONE);
        h.type_text("N");
        assert_eq!(h.text, src.replace("Alpha beta", "Alpha beta!\r\n\r\nN"));
        h.key(Key::Backspace, Modifiers::NONE);
        h.key(Key::Home, Modifiers::NONE);
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, src.replace("Alpha beta", "Alpha beta!"));
    }

    #[test]
    fn undo_and_redo_are_reported() {
        let mut h = H::new(DOC);
        h.click_block(1);
        h.key(Key::Z, CTRL);
        h.key(Key::Y, CTRL);
        h.key(Key::Z, CTRL_SHIFT);
        assert_eq!(h.undo, vec![UndoReq::Undo, UndoReq::Redo, UndoReq::Redo]);
        assert_eq!(h.text, DOC);
    }

    #[test]
    fn external_change_reloads_and_missing_block_deactivates() {
        let mut h = H::new(DOC);
        h.click_block(1);
        h.key(Key::End, Modifiers::NONE);
        // ソース側の編集 (Undo など) で原文が変わった
        h.text = DOC.replace("Alpha beta", "Alpha beta gamma");
        h.doc = parse(&h.text);
        h.settle();
        h.type_text("!");
        assert_eq!(h.text, "# 見出し\n\nAlpha beta! gamma\n\nGamma\n", "カーソルの文字位置は保たれる");
        // ブロックが無くなった
        h.text = "# 見出し\n".into();
        h.doc = parse(&h.text);
        h.settle();
        assert!(h.info.is_none());
    }

    #[test]
    fn click_outside_deactivates_and_below_creates_paragraph() {
        let mut h = H::new("# T\n\nText\n\n```\nc\n```\n");
        h.click_block(1);
        assert!(h.info.is_some());
        // コードブロックをクリック: 編集をやめる
        let (_, y0, y1) = h.blocks[2].clone();
        let y = h.top + (y0 + y1) / 2.0;
        h.frame(h.ptr(70.0, y, None), None);
        h.frame(h.ptr(70.0, y, Some(true)), None);
        h.frame(h.ptr(70.0, y, Some(false)), None);
        h.settle();
        assert!(h.info.is_none());
        // 内容より下の空きをクリック: 最後がコードブロックなので、最後に空の段落を作って編集に入る
        let y = h.top + h.blocks.last().unwrap().2 + 60.0;
        h.frame(h.ptr(70.0, y, None), None);
        h.frame(h.ptr(70.0, y, Some(true)), None);
        h.frame(h.ptr(70.0, y, Some(false)), None);
        h.settle();
        assert!(h.info.is_some());
        h.type_text("end");
        assert_eq!(h.text, "# T\n\nText\n\n```\nc\n```\n\nend\n");
    }

    #[test]
    fn ime_composition_is_not_written_until_committed() {
        let mut h = H::new(DOC);
        h.click_block(1);
        h.key(Key::End, Modifiers::NONE);
        h.composing = true;
        h.frame(vec![Event::Ime(egui::ImeEvent::Enabled)], None);
        h.frame(vec![Event::Ime(egui::ImeEvent::Preedit("あ".into()))], None);
        h.settle();
        assert_eq!(h.text, DOC, "変換中は原文を変えない");
        h.composing = false;
        h.frame(vec![Event::Ime(egui::ImeEvent::Commit("あ".into()))], None);
        h.settle();
        assert_eq!(h.text, "# 見出し\n\nAlpha betaあ\n\nGamma\n");
    }

    #[test]
    fn shift_enter_inserts_hard_break() {
        let mut h = H::new(DOC);
        h.click_block(1);
        h.caret_at(5);
        h.key(Key::Enter, SHIFT);
        assert_eq!(h.text, "# 見出し\n\nAlpha\\\n beta\n\nGamma\n");
    }

    #[test]
    fn math_paragraph_is_editable_and_atoms_are_units() {
        let mut h = H::new("A $x^2$ B\n\nEnd\n");
        h.click_block(0);
        h.caret_at(2);
        // 数式の後ろへ 1 回で進み、1 回の BackSpace で数式が消える
        h.key(Key::ArrowRight, Modifiers::NONE);
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, "A  B\n\nEnd\n");
        h.type_text("z");
        assert_eq!(h.text, "A z B\n\nEnd\n");
    }

    #[test]
    fn buffer_helpers() {
        let mut r = RichText::plain("ab");
        r.text = format!("a{ATOM_CHAR}b{ATOM_CHAR}");
        r.atoms = vec![Atom::Math { tex: "x".into(), display: false }, Atom::Math { tex: "y".into(), display: false }];
        r.normalize();
        let b = to_buf(&r);
        assert_eq!(b.chars().count(), 6);
        assert_eq!(collapse(&b), r.text);
        assert_eq!(rich_to_buf_idx(&r.text, 2), 3);
        assert_eq!(rich_to_buf_idx(&r.text, 4), 6);
        // 位置の対応: 2 文字の間は、数式の前
        assert_eq!(buf_to_rich_idx(&b, 1), 1);
        assert_eq!(buf_to_rich_idx(&b, 2), 1);
        assert_eq!(buf_to_rich_idx(&b, 3), 2);
        assert_eq!(buf_to_rich_idx(&b, 6), 4);
        // 片方だけ消えた数式は取り除く
        let broken: String = b.chars().enumerate().filter(|(i, _)| *i != 2).map(|(_, c)| c).collect();
        assert_eq!(collapse(&broken), format!("ab{ATOM_CHAR}"));
        // 数式の 2 文字の間にあるカーソルは前後へ動く
        assert_eq!(snap_mid(&b, 2, true), 3);
        assert_eq!(snap_mid(&b, 2, false), 1);
        assert_eq!(snap_mid(&b, 3, true), 3);
        let two = "aAAAAb".replace('A', &ATOM_CHAR.to_string());
        assert_eq!(snap_mid(&two, 2, true), 3);
        assert_eq!(snap_mid(&two, 3, true), 3);
        assert_eq!(snap_mid(&two, 4, false), 3);
    }
}
