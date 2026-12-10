//! ソースの編集欄 (見えている行だけを扱う)。
//!
//! egui の `TextEdit` は本文全体を 1 つの galley にレイアウトするので、数 MB を超える文書では
//! 入力のたびに数秒止まる。ここでは本文 (`String`) とは別に「各行の先頭の位置」の表
//! ([`LineIndex`]) を持ち、画面に見えている行だけを 1 行ずつレイアウトして描く。
//!
//! 選択範囲と取り消しの履歴は、egui の `TextEditState` (編集欄の id の記憶) をそのまま使う。
//! 本文を外から書き換える処理 (置換・自動インデント・プレビューの編集・取り消し) は、
//! 今までどおり `TextEditState` を読み書きすればよい。
//!
//! 位置の単位: 外とやり取りする位置 (選択範囲) は文字の位置 (egui の `CCursor` と同じ)。
//! 中では行の表を使ってバイト位置へ直す。
//!
//! まだ無いもの (後の段で足す): 折り返し、変換中の文字の飾り、Markdown の色分け、
//! 分割表示のスクロールの連動。

use eframe::egui;
use egui::text::{CCursor, CCursorRange, LayoutJob};
use egui::widgets::text_edit::TextEditState;
use egui::{Color32, Event, EventFilter, FontId, Id, ImeEvent, Key, Rect, Sense, Ui};
use std::sync::Arc;

/// 本文の各行の先頭の位置 (バイト・文字)。本文が変わったら作り直すか、編集に合わせて直す
#[derive(Default)]
pub struct LineIndex {
    /// この表が合っている本文の版 (`None` は作っていない)
    rev: Option<u64>,
    /// この表が合っている本文の長さ (バイト。版の照合の念のため)
    len: usize,
    /// 各行の先頭のバイト位置 (最初は 0)
    bytes: Vec<usize>,
    /// 各行の先頭の文字位置 (最初は 0)
    chars: Vec<usize>,
    total_chars: usize,
    /// いちばん長い行のバイト数 (横の大きさの見積もり。編集では減らさない)
    max_line_bytes: usize,
}

impl LineIndex {
    pub fn build(text: &str) -> Self {
        let b = text.as_bytes();
        let mut bytes = vec![0];
        let mut chars = vec![0];
        let mut n = 0usize;
        let mut line_start = 0usize;
        let mut max = 0usize;
        for (i, &c) in b.iter().enumerate() {
            if c & 0xC0 != 0x80 {
                n += 1;
            }
            if c == b'\n' {
                max = max.max(i - line_start);
                line_start = i + 1;
                bytes.push(line_start);
                chars.push(n);
            }
        }
        max = max.max(b.len() - line_start);
        LineIndex { rev: None, len: b.len(), bytes, chars, total_chars: n, max_line_bytes: max }
    }

    /// 本文の版 `rev` に合っていなければ作り直す
    pub fn ensure(&mut self, text: &str, rev: u64) {
        if self.rev != Some(rev) || self.len != text.len() {
            *self = LineIndex::build(text);
            self.rev = Some(rev);
        }
    }

    /// この表が本文の版 `rev` に合っていると記す (自分で編集に合わせて直した後)
    pub fn mark(&mut self, rev: u64) {
        self.rev = Some(rev);
    }

    pub fn lines(&self) -> usize {
        self.bytes.len()
    }

    pub fn total_chars(&self) -> usize {
        self.total_chars
    }

    /// バイト位置 `b` を含む行
    pub fn line_of_byte(&self, b: usize) -> usize {
        self.bytes.partition_point(|&s| s <= b) - 1
    }

    /// 文字位置 `c` を含む行
    pub fn line_of_char(&self, c: usize) -> usize {
        self.chars.partition_point(|&s| s <= c) - 1
    }

    pub fn line_start_char(&self, line: usize) -> usize {
        self.chars[line]
    }

    /// 行 `line` の範囲 (バイト。行末の改行を含まない)
    pub fn line_bytes(&self, text: &str, line: usize) -> (usize, usize) {
        let a = self.bytes[line];
        let b = self.bytes.get(line + 1).map_or(text.len(), |e| e - 1);
        (a, b)
    }

    /// 行 `line` の文字数 (改行を含まない)
    pub fn line_chars(&self, line: usize) -> usize {
        match self.chars.get(line + 1) {
            Some(e) => e - 1 - self.chars[line],
            None => self.total_chars - self.chars[line],
        }
    }

    pub fn line_text<'a>(&self, text: &'a str, line: usize) -> &'a str {
        let (a, b) = self.line_bytes(text, line);
        &text[a..b]
    }

    /// 文字位置 → バイト位置 (本文の終わりより後は本文の終わり)
    pub fn char_to_byte(&self, text: &str, c: usize) -> usize {
        if c >= self.total_chars {
            return text.len();
        }
        let line = self.line_of_char(c);
        let off = c - self.chars[line];
        let start = self.bytes[line];
        text[start..].char_indices().nth(off).map_or(text.len(), |(i, _)| start + i)
    }

    /// バイト位置 → 文字位置 (`b` は文字の境目)
    #[cfg(test)]
    pub fn byte_to_char(&self, text: &str, b: usize) -> usize {
        let b = b.min(text.len());
        let line = self.line_of_byte(b);
        self.chars[line] + text[self.bytes[line]..b].chars().count()
    }

    /// 本文のバイト範囲 `a..a + removed.len()` を `ins` に置き換えた後の表に直す。
    /// `text` は置き換えた後の本文、`removed` は取り除いた文字列
    pub fn apply_edit(&mut self, text: &str, a: usize, removed: &str, ins: &str) {
        let la = self.line_of_byte(a);
        let k = removed.bytes().filter(|&c| c == b'\n').count();
        let at_char = self.chars[la] + text[self.bytes[la]..a].chars().count();
        let mut new_b = Vec::new();
        let mut new_c = Vec::new();
        let mut nc = 0usize;
        for (i, ch) in ins.char_indices() {
            nc += 1;
            if ch == '\n' {
                new_b.push(a + i + 1);
                new_c.push(at_char + nc);
            }
        }
        let ins_chars = nc;
        let removed_chars = removed.chars().count();
        let added = new_b.len();
        self.bytes.splice(la + 1..la + 1 + k, new_b);
        self.chars.splice(la + 1..la + 1 + k, new_c);
        let (db, dc) = (ins.len() as isize - removed.len() as isize, ins_chars as isize - removed_chars as isize);
        for v in &mut self.bytes[la + 1 + added..] {
            *v = (*v as isize + db) as usize;
        }
        for v in &mut self.chars[la + 1 + added..] {
            *v = (*v as isize + dc) as usize;
        }
        self.total_chars = (self.total_chars as isize + dc) as usize;
        self.len = text.len();
        for l in la..=la + added {
            let (s, e) = self.line_bytes(text, l);
            self.max_line_bytes = self.max_line_bytes.max(e - s);
        }
    }
}

/// 編集欄の id に結び付けて egui の記憶に置く、選択範囲以外の小さな状態
#[derive(Clone, Default)]
struct Mem {
    /// 上下の移動で保つ横の位置
    pref_x: Option<f32>,
    /// 最後の編集 (時刻, 種類)。続けて打った文字を 1 回の取り消しにまとめるため
    last_edit: Option<(f64, EditKind)>,
    /// 最後に操作した時刻 (キャレットの点滅を戻す)
    last_activity: f64,
    /// IME の変換中の文字の先頭 (文字位置。変換中でなければ `None`)
    ime: Option<usize>,
    /// 前の描画の見えている高さ (PageUp / PageDown の量)
    view_h: f32,
    /// ダブルクリック・トリプルクリックで選んだ範囲 (ドラッグでは、その単位で広げる)
    drag_unit: Option<(CCursorRange, DragUnit)>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EditKind {
    /// 文字の入力・変換 (続けて打つ間は 1 回の取り消しにまとめる)
    Typing,
    /// 削除 (Backspace / Delete を続けて押す間はまとめる)
    Delete,
    /// 貼り付け・切り取り・改行・Tab など (毎回区切る)
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DragUnit {
    Word,
    Line,
}

/// 続けて打った文字を 1 回の取り消しにまとめる時間 (秒)
const TYPING_MERGE_SECS: f64 = 1.0;
/// 文字の左右の余白 (TextEdit の既定の余白と同じ)
const PAD: egui::Vec2 = egui::vec2(4.0, 2.0);

/// 呼び出し側が決める表示の条件
pub struct Params<'a> {
    pub id: Id,
    /// スクロール位置の記憶の名前
    pub scroll_id: Id,
    pub font: FontId,
    pub text_color: Color32,
    /// 強調する範囲 (検索の一致。バイト位置、昇順)
    pub highlights: &'a [(usize, usize)],
    /// 濃く強調する範囲の番号 (今の一致)
    pub current: Option<usize>,
    /// (一致, 今の一致) の背景色
    pub colors: (Color32, Color32),
    /// IME の変換中 (選択範囲の背景を描かない)
    pub composing: bool,
    /// この文字位置を画面の真ん中に見せる
    pub scroll_to_char: Option<usize>,
    /// 縦のスクロール位置をこの値にする
    pub set_offset_y: Option<f32>,
}

/// 描いた結果
pub struct Output {
    /// 本文を変えた
    pub changed: bool,
    /// 選択範囲 (文字位置)
    pub cursor: Option<CCursorRange>,
    /// 見えている行 (行番号, 画面上の y)
    pub visible: Vec<(usize, f32)>,
}

/// 編集欄を描き、入力を処理する。`rev` は本文の版。本文を変えたら (`changed`)、呼び出し側は
/// 版を 1 つ上げること (表はその版に合っていると記してある)
pub fn show(ui: &mut Ui, text: &mut String, index: &mut LineIndex, rev: u64, p: &Params) -> Output {
    let ctx = ui.ctx().clone();
    let id = p.id;
    index.ensure(text, rev);
    let now = ui.input(|i| i.time);
    let mut mem: Mem = ctx.data(|d| d.get_temp(id.with("srcedit"))).unwrap_or_default();
    let mut state = TextEditState::load(&ctx, id).unwrap_or_default();
    let clamp = |r: CCursorRange, n: usize| {
        CCursorRange::two(CCursor::new(r.secondary.index.min(n)), CCursor::new(r.primary.index.min(n)))
    };
    let mut range = clamp(state.cursor.char_range().unwrap_or_else(|| CCursorRange::one(CCursor::new(0))), index.total_chars());
    let range_before = range;
    let row_h = ui.fonts(|f| f.row_height(&p.font));
    let focused = ctx.memory(|m| m.has_focus(id));
    let mut changed = false;
    // キーでキャレットを動かした・編集した (キャレットが見えるようにスクロールする)
    let mut follow = false;

    let layout = |ui: &Ui, s: &str| -> Arc<egui::Galley> {
        ui.fonts(|f| f.layout_job(LayoutJob::simple_singleline(s.to_owned(), p.font.clone(), p.text_color)))
    };

    if focused {
        let filter = EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: false };
        ctx.memory_mut(|m| m.set_focus_lock_filter(id, filter));
        let mut events = ui.input(|i| i.filtered_events(&filter));
        if mem.ime.is_some() {
            // 変換中は、IME が使うキー (矢印・Backspace・押しっぱなし) を編集に使わない
            events.retain(|e| {
                !matches!(
                    e,
                    Event::Key { repeat: true, .. }
                        | Event::Key { key: Key::Backspace | Key::ArrowUp | Key::ArrowDown | Key::ArrowLeft | Key::ArrowRight, .. }
                )
            });
            events.sort_by_key(|e| !matches!(e, Event::Ime(_)));
        }
        let mut ed = Editor { text, index, state: &mut state, mem: &mut mem, range: &mut range, now, changed: false, follow: false };
        for e in &events {
            ed.event(ui, e, &layout, row_h);
        }
        changed = ed.changed;
        follow = ed.follow;
        if changed {
            index.mark(rev + 1);
        }
    }

    let n_lines = index.lines();
    let char_w = ui.fonts(|f| f.glyph_width(&p.font, '0'));
    let mut scroll = egui::ScrollArea::both().id_salt(p.scroll_id).auto_shrink([false, false]);
    if let Some(y) = p.set_offset_y {
        scroll = scroll.vertical_scroll_offset(y);
    }
    let mut visible = Vec::new();
    let mut caret_rect: Option<Rect> = None;
    let mut view_rect = Rect::NOTHING;
    let out = scroll.show_viewport(ui, |ui, vp| {
        let content_w = (index.max_line_bytes as f32 * char_w + 2.0 * PAD.x + char_w).max(ui.available_width());
        let content_h = (n_lines as f32 * row_h + 2.0 * PAD.y).max(ui.available_height());
        let (rect, _) = ui.allocate_exact_size(egui::vec2(content_w, content_h), Sense::hover());
        let resp = ui.interact(rect, id, Sense::click_and_drag());
        view_rect = ui.clip_rect();
        if resp.hovered() || resp.dragged() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Text);
        }
        let origin = rect.min + PAD;
        // 位置 → 文字位置
        let char_at = |ui: &Ui, pos: egui::Pos2| -> usize {
            let line = (((pos.y - origin.y) / row_h).floor().max(0.0) as usize).min(n_lines - 1);
            let g = layout(ui, index.line_text(text, line));
            let c = g.cursor_from_pos(egui::vec2(pos.x - origin.x, row_h / 2.0)).ccursor.index;
            index.line_start_char(line) + c.min(index.line_chars(line))
        };

        // マウス
        let (pressed, shift) = ui.input(|i| (i.pointer.primary_pressed(), i.modifiers.shift));
        if let Some(pos) = resp.interact_pointer_pos() {
            if resp.triple_clicked() {
                let c = char_at(ui, pos);
                let line = index.line_of_char(c);
                let a = index.line_start_char(line);
                let b = (a + index.line_chars(line) + 1).min(index.total_chars());
                range = CCursorRange::two(CCursor::new(a), CCursor::new(b));
                mem.drag_unit = Some((range, DragUnit::Line));
            } else if resp.double_clicked() {
                let c = char_at(ui, pos);
                let (a, b) = word_at(text, index, c);
                range = CCursorRange::two(CCursor::new(a), CCursor::new(b));
                mem.drag_unit = Some((range, DragUnit::Word));
            } else if pressed && resp.is_pointer_button_down_on() {
                ui.memory_mut(|m| m.request_focus(id));
                let c = char_at(ui, pos);
                range = if shift {
                    CCursorRange::two(range.secondary, CCursor::new(c))
                } else {
                    CCursorRange::one(CCursor::new(c))
                };
                mem.drag_unit = None;
                mem.pref_x = None;
            } else if resp.dragged() && ui.input(|i| i.pointer.primary_down()) {
                let c = char_at(ui, pos);
                range = match mem.drag_unit {
                    Some((base, unit)) => {
                        let [ba, bb] = base.sorted();
                        let (a, b) = match unit {
                            DragUnit::Word => word_at(text, index, c),
                            DragUnit::Line => {
                                let line = index.line_of_char(c);
                                let a = index.line_start_char(line);
                                (a, (a + index.line_chars(line) + 1).min(index.total_chars()))
                            }
                        };
                        if a < ba.index {
                            CCursorRange::two(bb, CCursor::new(a))
                        } else {
                            CCursorRange::two(ba, CCursor::new(b.max(bb.index)))
                        }
                    }
                    None => CCursorRange::two(range.secondary, CCursor::new(c)),
                };
                // 欄の外までドラッグしたら、その方向へスクロールする
                let clip = ui.clip_rect();
                if !clip.contains(pos) {
                    let target = Rect::from_center_size(pos.clamp(rect.min, rect.max), egui::vec2(1.0, row_h));
                    ui.scroll_to_rect(target, None);
                    ui.ctx().request_repaint();
                }
            }
            if range != range_before {
                mem.last_edit = None;
                mem.last_activity = now;
            }
        }

        // 見えている行
        let first = (((vp.min.y - PAD.y) / row_h).floor().max(0.0) as usize).min(n_lines - 1);
        let last = ((((vp.max.y - PAD.y) / row_h).ceil().max(0.0) as usize) + 1).min(n_lines);
        let painter = ui.painter_at(ui.clip_rect());
        let [s0, s1] = range.sorted();
        let (s0, s1) = (s0.index, s1.index);
        let sel_color = ui.visuals().selection.bg_fill;
        let space_w = char_w * 0.5;
        let caret_char = range.primary.index;
        let caret_line = index.line_of_char(caret_char);
        for line in first..last {
            let y = origin.y + line as f32 * row_h;
            let (lb, le) = index.line_bytes(text, line);
            let s = &text[lb..le];
            let g = layout(ui, s);
            let lc = index.line_start_char(line);
            let lchars = index.line_chars(line);
            let x_of = |col: usize| g.pos_from_ccursor(CCursor::new(col)).min.x;
            // 検索の一致
            if !p.highlights.is_empty() {
                let mut k = p.highlights.partition_point(|&(_, e)| e <= lb);
                while let Some(&(a, b)) = p.highlights.get(k) {
                    if a > le {
                        break;
                    }
                    let ca = s[..a.max(lb) - lb].chars().count();
                    let cb = s[..b.min(le) - lb].chars().count();
                    let x1 = if b > le { g.size().x + space_w } else { x_of(cb) };
                    let r = Rect::from_min_max(egui::pos2(origin.x + x_of(ca), y), egui::pos2(origin.x + x1, y + row_h));
                    painter.rect_filled(r, 0.0, if Some(k) == p.current { p.colors.1 } else { p.colors.0 });
                    k += 1;
                }
            }
            // 選択範囲
            if !p.composing && s0 < s1 && s0 <= lc + lchars && s1 > lc {
                let ca = s0.saturating_sub(lc).min(lchars);
                let x0 = x_of(ca);
                let x1 = if s1 > lc + lchars { g.size().x + space_w } else { x_of(s1 - lc) };
                let r = Rect::from_min_max(egui::pos2(origin.x + x0, y), egui::pos2(origin.x + x1, y + row_h));
                painter.rect_filled(r, 0.0, sel_color);
            }
            painter.galley(egui::pos2(origin.x, y), g.clone(), p.text_color);
            if line == caret_line {
                let x = x_of(caret_char - lc);
                caret_rect = Some(Rect::from_min_size(egui::pos2(origin.x + x, y), egui::vec2(0.0, row_h)));
            }
            visible.push((line, y));
        }
        // キャレット (見えていない行にあるときも、スクロールのために位置を求める)
        if caret_rect.is_none() {
            let y = origin.y + caret_line as f32 * row_h;
            let g = layout(ui, index.line_text(text, caret_line));
            let x = g.pos_from_ccursor(CCursor::new(caret_char - index.line_start_char(caret_line))).min.x;
            caret_rect = Some(Rect::from_min_size(egui::pos2(origin.x + x, y), egui::vec2(0.0, row_h)));
        }
        let cr = caret_rect.unwrap();
        let has_focus = ui.memory(|m| m.has_focus(id));
        if has_focus {
            let style = ui.visuals().text_cursor.clone();
            let period = (style.on_duration + style.off_duration) as f64;
            let since = now - mem.last_activity;
            let on = !style.blink || period <= 0.0 || (since % period) < style.on_duration as f64;
            if on {
                painter.line_segment([cr.center_top(), cr.center_bottom()], style.stroke);
            }
            if style.blink && period > 0.0 {
                let phase = since % period;
                let wait = if on { style.on_duration as f64 - phase } else { period - phase };
                ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(wait.max(0.01)));
            }
        }
        if let Some(c) = p.scroll_to_char {
            let line = index.line_of_char(c.min(index.total_chars()));
            let g = layout(ui, index.line_text(text, line));
            let x = g.pos_from_ccursor(CCursor::new(c.min(index.total_chars()) - index.line_start_char(line))).min.x;
            let r = Rect::from_min_size(egui::pos2(origin.x + x, origin.y + line as f32 * row_h), egui::vec2(1.0, row_h));
            ui.scroll_to_rect(r, Some(egui::Align::Center));
        } else if follow {
            ui.scroll_to_rect(cr.expand2(egui::vec2(char_w, 0.0)), None);
        }
        resp
    });
    let has_focus = ctx.memory(|m| m.has_focus(id));
    if has_focus {
        if let Some(cr) = caret_rect {
            // IME の候補窓の位置 (IME を使えるようにするためにも出す)
            let transform = ctx.memory(|m| m.layer_transforms.get(&ui.layer_id()).copied()).unwrap_or_default();
            ctx.output_mut(|o| {
                o.ime = Some(egui::output::IMEOutput {
                    rect: transform * view_rect,
                    cursor_rect: transform * Rect::from_min_size(cr.min, egui::vec2(1.0, cr.height())),
                })
            });
        }
    }
    mem.view_h = out.inner_rect.height();
    if range != range_before {
        mem.last_activity = now;
    }
    state.cursor.set_char_range(Some(range));
    state.store(&ctx, id);
    ctx.data_mut(|d| d.insert_temp(id.with("srcedit"), mem));
    Output { changed, cursor: Some(range), visible }
}

/// 閉じた文書の編集欄の状態を、egui の記憶から取り除く
pub fn forget(ctx: &egui::Context, id: Id) {
    ctx.data_mut(|d| d.remove::<Mem>(id.with("srcedit")));
}

/// 文字の種類 (単語の区切りを決める)
#[derive(PartialEq, Eq, Clone, Copy)]
enum CharClass {
    Space,
    Word,
    Punct,
    Newline,
}

fn class(c: char) -> CharClass {
    if c == '\n' {
        CharClass::Newline
    } else if c.is_whitespace() {
        CharClass::Space
    } else if c.is_alphanumeric() || c == '_' {
        CharClass::Word
    } else {
        CharClass::Punct
    }
}

/// 文字位置 `c` を含む単語の範囲 (文字位置)
fn word_at(text: &str, index: &LineIndex, c: usize) -> (usize, usize) {
    let line = index.line_of_char(c);
    let s = index.line_text(text, line);
    let lc = index.line_start_char(line);
    let chars: Vec<char> = s.chars().collect();
    if chars.is_empty() {
        return (c, c);
    }
    let col = (c - lc).min(chars.len() - 1);
    let k = class(chars[col]);
    let mut a = col;
    while a > 0 && class(chars[a - 1]) == k {
        a -= 1;
    }
    let mut b = col;
    while b < chars.len() && class(chars[b]) == k {
        b += 1;
    }
    (lc + a, lc + b)
}

/// 入力の処理の間の状態
struct Editor<'a> {
    text: &'a mut String,
    index: &'a mut LineIndex,
    state: &'a mut TextEditState,
    mem: &'a mut Mem,
    range: &'a mut CCursorRange,
    now: f64,
    changed: bool,
    follow: bool,
}

impl Editor<'_> {
    fn total(&self) -> usize {
        self.index.total_chars()
    }

    /// 文字位置 `c` の 1 つ前の文字の位置
    fn prev_char(&self, c: usize) -> usize {
        c.saturating_sub(1)
    }

    fn next_char(&self, c: usize) -> usize {
        (c + 1).min(self.total())
    }

    /// 1 つ前の単語の先頭
    fn prev_word(&self, c: usize) -> usize {
        let line = self.index.line_of_char(c);
        let lc = self.index.line_start_char(line);
        if c == lc {
            return c.saturating_sub(1);
        }
        let chars: Vec<char> = self.index.line_text(self.text, line).chars().collect();
        let mut i = c - lc;
        while i > 0 && class(chars[i - 1]) == CharClass::Space {
            i -= 1;
        }
        if i > 0 {
            let k = class(chars[i - 1]);
            while i > 0 && class(chars[i - 1]) == k {
                i -= 1;
            }
        }
        lc + i
    }

    /// 次の単語の先頭 (Ctrl+→)
    fn next_word(&self, c: usize) -> usize {
        let line = self.index.line_of_char(c);
        let lc = self.index.line_start_char(line);
        let chars: Vec<char> = self.index.line_text(self.text, line).chars().collect();
        let mut i = c - lc;
        if i >= chars.len() {
            return (c + 1).min(self.total());
        }
        let k = class(chars[i]);
        while i < chars.len() && class(chars[i]) == k {
            i += 1;
        }
        while i < chars.len() && class(chars[i]) == CharClass::Space {
            i += 1;
        }
        lc + i
    }

    /// 文字範囲 `a..b` を `ins` に置き換え、キャレットを入れた文字の後ろへ
    fn replace(&mut self, a: usize, b: usize, ins: &str, kind: EditKind) {
        if a == b && ins.is_empty() {
            return;
        }
        self.begin_edit(kind);
        let (ba, bb) = (self.index.char_to_byte(self.text, a), self.index.char_to_byte(self.text, b));
        let removed = self.text[ba..bb].to_owned();
        self.text.replace_range(ba..bb, ins);
        self.index.apply_edit(self.text, ba, &removed, ins);
        let caret = a + ins.chars().count();
        *self.range = CCursorRange::one(CCursor::new(caret));
        self.changed = true;
        self.follow = true;
        self.mem.pref_x = None;
        self.mem.last_activity = self.now;
    }

    /// 編集の前に、取り消しの区切りを (必要なら) 履歴へ積む
    fn begin_edit(&mut self, kind: EditKind) {
        let continuing = kind != EditKind::Other
            && matches!(self.mem.last_edit, Some((t, k)) if k == kind && self.now - t < TYPING_MERGE_SECS);
        if !continuing {
            let mut undoer = self.state.undoer();
            undoer.add_undo(&(*self.range, self.text.clone()));
            // 新しい編集なので、取り消しの後に残っているやり直しを捨てる (最新の履歴と違う状態で
            // redo を呼ぶと捨てられる)
            let _ = undoer.redo(&(*self.range, String::new()));
            self.state.set_undoer(undoer);
        }
        self.mem.last_edit = Some((self.now, kind));
    }

    fn delete_selection_or(&mut self, f: impl FnOnce(&Self, usize) -> (usize, usize), kind: EditKind) {
        let [a, b] = self.range.sorted();
        let (a, b) = if a.index != b.index { (a.index, b.index) } else { f(self, a.index) };
        self.replace(a, b, "", kind);
    }

    fn insert(&mut self, s: &str, kind: EditKind) {
        let [a, b] = self.range.sorted();
        self.replace(a.index, b.index, s, kind);
    }

    /// キャレットを動かす。`extend` なら選択を広げる
    fn move_to(&mut self, c: usize, extend: bool) {
        let c = c.min(self.total());
        *self.range = if extend {
            CCursorRange::two(self.range.secondary, CCursor::new(c))
        } else {
            CCursorRange::one(CCursor::new(c))
        };
        self.follow = true;
        self.mem.last_edit = None;
        self.mem.last_activity = self.now;
    }

    /// 上下に `delta` 行動く (横の位置を保つ)
    fn vertical(&mut self, ui: &Ui, layout: &dyn Fn(&Ui, &str) -> Arc<egui::Galley>, delta: isize, extend: bool) {
        let c = self.range.primary.index;
        let line = self.index.line_of_char(c);
        let lc = self.index.line_start_char(line);
        let x = match self.mem.pref_x {
            Some(x) => x,
            None => layout(ui, self.index.line_text(self.text, line)).pos_from_ccursor(CCursor::new(c - lc)).min.x,
        };
        let last = self.index.lines() as isize - 1;
        let to = (line as isize + delta).clamp(0, last) as usize;
        let target = if to == line && delta < 0 {
            0
        } else if to == line && delta > 0 {
            self.total()
        } else {
            let g = layout(ui, self.index.line_text(self.text, to));
            let col = g.cursor_from_pos(egui::vec2(x, 0.0)).ccursor.index.min(self.index.line_chars(to));
            self.index.line_start_char(to) + col
        };
        self.move_to(target, extend);
        self.mem.pref_x = Some(x);
    }

    fn event(&mut self, ui: &Ui, e: &Event, layout: &dyn Fn(&Ui, &str) -> Arc<egui::Galley>, row_h: f32) {
        let [sa, sb] = self.range.sorted();
        let (sa, sb) = (sa.index, sb.index);
        match e {
            Event::Copy => {
                if sa != sb {
                    let (a, b) = (self.index.char_to_byte(self.text, sa), self.index.char_to_byte(self.text, sb));
                    ui.ctx().copy_text(self.text[a..b].to_owned());
                }
            }
            Event::Cut => {
                if sa != sb {
                    let (a, b) = (self.index.char_to_byte(self.text, sa), self.index.char_to_byte(self.text, sb));
                    ui.ctx().copy_text(self.text[a..b].to_owned());
                    self.replace(sa, sb, "", EditKind::Other);
                }
            }
            Event::Paste(s) => {
                if !s.is_empty() {
                    self.insert(s, EditKind::Other);
                }
            }
            Event::Text(s) => {
                // 改行は Enter のキーで処理する
                if !s.is_empty() && s != "\n" && s != "\r" {
                    let kind = if s.contains('\n') { EditKind::Other } else { EditKind::Typing };
                    self.insert(s, kind);
                }
            }
            Event::Ime(ime) => self.ime(ime),
            Event::Key { key, pressed: true, modifiers, .. } => {
                let m = *modifiers;
                let word = m.ctrl || m.command || m.alt;
                let extend = m.shift;
                match key {
                    Key::Enter if !m.command && !m.ctrl => self.insert("\n", EditKind::Other),
                    Key::Tab if !m.command && !m.ctrl => {
                        if m.shift {
                            self.unindent();
                        } else {
                            self.insert("\t", EditKind::Other);
                        }
                    }
                    Key::Z if m.command && !m.shift => self.undo(false),
                    Key::Y if m.command => self.undo(true),
                    Key::Z if m.command && m.shift => self.undo(true),
                    Key::A if m.command => {
                        *self.range = CCursorRange::two(CCursor::new(0), CCursor::new(self.total()));
                        self.mem.last_edit = None;
                    }
                    Key::Backspace => {
                        if word {
                            self.delete_selection_or(|s, c| (s.prev_word(c), c), EditKind::Other)
                        } else {
                            self.delete_selection_or(|s, c| (s.prev_char(c), c), EditKind::Delete)
                        }
                    }
                    Key::Delete => {
                        if word {
                            self.delete_selection_or(|s, c| (c, s.next_word(c)), EditKind::Other)
                        } else {
                            self.delete_selection_or(|s, c| (c, s.next_char(c)), EditKind::Delete)
                        }
                    }
                    Key::ArrowLeft => {
                        self.mem.pref_x = None;
                        let c = if !extend && sa != sb {
                            sa
                        } else if word {
                            self.prev_word(self.range.primary.index)
                        } else {
                            self.prev_char(self.range.primary.index)
                        };
                        self.move_to(c, extend);
                    }
                    Key::ArrowRight => {
                        self.mem.pref_x = None;
                        let c = if !extend && sa != sb {
                            sb
                        } else if word {
                            self.next_word(self.range.primary.index)
                        } else {
                            self.next_char(self.range.primary.index)
                        };
                        self.move_to(c, extend);
                    }
                    Key::ArrowUp => self.vertical(ui, layout, -1, extend),
                    Key::ArrowDown => self.vertical(ui, layout, 1, extend),
                    Key::PageUp | Key::PageDown => {
                        let rows = ((self.mem.view_h / row_h).floor() as isize - 1).max(1);
                        self.vertical(ui, layout, if *key == Key::PageUp { -rows } else { rows }, extend);
                    }
                    Key::Home => {
                        self.mem.pref_x = None;
                        let c = if m.command {
                            0
                        } else {
                            self.index.line_start_char(self.index.line_of_char(self.range.primary.index))
                        };
                        self.move_to(c, extend);
                    }
                    Key::End => {
                        self.mem.pref_x = None;
                        let c = if m.command {
                            self.total()
                        } else {
                            let line = self.index.line_of_char(self.range.primary.index);
                            self.index.line_start_char(line) + self.index.line_chars(line)
                        };
                        self.move_to(c, extend);
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// Shift+Tab: キャレットの行の行頭のタブ 1 つ (または空白 4 つまで) を取り除く
    fn unindent(&mut self) {
        let c = self.range.primary.index;
        let line = self.index.line_of_char(c);
        let s = self.index.line_text(self.text, line);
        let n = if s.starts_with('\t') { 1 } else { s.chars().take(4).take_while(|&ch| ch == ' ').count() };
        if n > 0 {
            let lc = self.index.line_start_char(line);
            let keep = *self.range;
            self.replace(lc, lc + n, "", EditKind::Other);
            let back = |x: usize| if x >= lc + n { x - n } else { x.min(lc) };
            *self.range = CCursorRange::two(CCursor::new(back(keep.secondary.index)), CCursor::new(back(keep.primary.index)));
        }
    }

    /// 取り消し (`redo` ならやり直し)。履歴は egui の `TextEditState` のもの
    fn undo(&mut self, redo: bool) {
        let mut undoer = self.state.undoer();
        let cur = (*self.range, self.text.clone());
        let res = if redo { undoer.redo(&cur).cloned() } else { undoer.undo(&cur).cloned() };
        self.state.set_undoer(undoer);
        if let Some((r, t)) = res {
            *self.text = t;
            *self.index = LineIndex::build(self.text);
            *self.range = r;
            self.changed = true;
            self.follow = true;
        }
        self.mem.last_edit = None;
        self.mem.last_activity = self.now;
    }

    /// IME の変換 (egui の TextEdit と同じく、変換中の文字を本文に入れて選んだ状態にする)
    fn ime(&mut self, ime: &ImeEvent) {
        match ime {
            ImeEvent::Enabled => {
                self.mem.ime = Some(self.range.sorted()[0].index);
            }
            ImeEvent::Preedit(s) => {
                if s == "\n" || s == "\r" {
                    return;
                }
                let [a, b] = self.range.sorted();
                let start = a.index;
                if a != b || !s.is_empty() {
                    self.replace(a.index, b.index, s, EditKind::Typing);
                }
                let end = start + s.chars().count();
                *self.range = CCursorRange::two(CCursor::new(start), CCursor::new(end));
                self.mem.ime = Some(start);
            }
            ImeEvent::Commit(s) => {
                if s == "\n" || s == "\r" {
                    return;
                }
                // 変換の途中で選択が動いていなければ、変換中の文字 (選んである) を確定の文字に置き換える
                let started = self.mem.ime.take();
                let start = self.range.sorted()[0].index;
                if !s.is_empty() && started.is_none_or(|a| a == start) {
                    self.insert(s, EditKind::Typing);
                } else {
                    let c = self.range.primary.index;
                    *self.range = CCursorRange::one(CCursor::new(c));
                }
            }
            ImeEvent::Disabled => {
                self.mem.ime = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(text: &str, idx: &LineIndex) {
        let fresh = LineIndex::build(text);
        assert_eq!(idx.bytes, fresh.bytes, "bytes for {text:?}");
        assert_eq!(idx.chars, fresh.chars, "chars for {text:?}");
        assert_eq!(idx.total_chars, fresh.total_chars);
        assert_eq!(idx.len, fresh.len);
    }

    #[test]
    fn index_basics() {
        let t = "ab\nあい\n\nx";
        let i = LineIndex::build(t);
        assert_eq!(i.lines(), 4);
        assert_eq!(i.line_text(t, 1), "あい");
        assert_eq!(i.line_text(t, 2), "");
        assert_eq!(i.line_text(t, 3), "x");
        assert_eq!(i.total_chars(), 8);
        assert_eq!(i.line_chars(1), 2);
        assert_eq!(i.line_chars(3), 1);
        assert_eq!(i.char_to_byte(t, 4), 6); // い
        assert_eq!(i.byte_to_char(t, 6), 4);
        assert_eq!(i.char_to_byte(t, 8), t.len());
        assert_eq!(i.char_to_byte(t, 7), t.len() - 1);
        assert_eq!(i.line_of_char(5), 1); // 「い」の後ろの改行は行 1
        assert_eq!(i.line_of_char(6), 2);
    }

    #[test]
    fn index_edits_match_rebuild() {
        let cases: &[(&str, usize, usize, &str)] = &[
            ("ab\ncd\nef", 1, 1, "X"),
            ("ab\ncd\nef", 1, 4, ""),
            ("ab\ncd\nef", 2, 3, "\n\n"),
            ("ab\ncd\nef", 0, 8, "あ\nい"),
            ("", 0, 0, "a\nb\n"),
            ("あ\nい\nう", 4, 8, "えお"),
            ("x\n", 2, 2, "y"),
        ];
        for &(t, a, b, ins) in cases {
            let mut text = t.to_owned();
            let mut idx = LineIndex::build(&text);
            let removed = text[a..b].to_owned();
            text.replace_range(a..b, ins);
            idx.apply_edit(&text, a, &removed, ins);
            check(&text, &idx);
        }
    }

    #[test]
    fn word_ranges() {
        let t = "foo_bar  baz.qux\nあいう";
        let i = LineIndex::build(t);
        assert_eq!(word_at(t, &i, 2), (0, 7));
        assert_eq!(word_at(t, &i, 8), (7, 9));
        assert_eq!(word_at(t, &i, 12), (12, 13));
        assert_eq!(word_at(t, &i, 18), (17, 20));
    }
}
