//! ソースの編集欄 (見えている行だけを扱う)。
//!
//! egui の `TextEdit` は本文全体を 1 つの galley にレイアウトするので、数 MB を超える文書では
//! 入力のたびに数秒止まる。ここでは本文 (`String`) とは別に「各行の先頭の位置」の表
//! ([`LineIndex`]) を持ち、画面に見えている行だけを 1 行ずつレイアウトして描く。
//!
//! 選択範囲は、egui の `TextEditState` (編集欄の id の記憶) をそのまま使う。
//! 取り消しの履歴は、本文の写しではなく書き換えた所だけを持つ [`History`] (編集欄の id の記憶)。
//! 本文を外から書き換える処理 (置換・プレビューの編集など) は、[`enabled`] のとき [`History`] に記録する。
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
    /// 改行・空白を除いた文字数 (状態表示の「○ 文字」)。表を作ったときは数えず (`None`)、
    /// 状態表示が全体を数えたときに `set_non_blank` で受け取る。以降は編集に合わせて足し引きする。
    /// カーソルの位置に使う `total_chars` とは別のもの
    non_blank: Option<usize>,
    /// いちばん長い行のバイト数 (横の大きさの見積もり)
    max_line_bytes: usize,
    /// 長い行を初めて縮めたときに作る、バイト数ごとの行数。
    /// 以降は連続した削除でも全行を調べず、書き換えた行の分だけ直す。
    lengths: Option<std::collections::BTreeMap<usize, usize>>,
    /// 折り返さず描いた行のうち最も広かった行と実測幅 (タブなどは見積もりを超える)
    widest: Option<(usize, f32)>,
    /// 最大幅を測ったときのフォント (文字サイズを含む)
    width_font: Option<FontId>,
    /// 折り返すときの、各行の表示の行数 (`EXACT` の印が付いていれば描いて測った数、無ければ見積もり)。
    /// 折り返さないときは空
    rows: Vec<u32>,
    /// `rows` の `ROW_BLOCK` 行ごとの合計 (位置から行を引くため)
    row_blocks: Vec<u64>,
    /// `rows` を見積もったときの (折り返す幅, 数字 1 文字の幅) のビット
    row_key: Option<(u32, u32)>,
    /// 折り返すとき、前に描いてから書き換えた行の範囲 (描く前に測り直す)
    dirty: Option<(usize, usize)>,
}

/// 書き換えの後、描く前に測り直す行の数の上限
const DIRTY_MEASURE_MAX: usize = 256;

/// 続けての Backspace を前に付け足してまとめる、書き換えの大きさの上限 (バイト)
const MERGE_FRONT_MAX: usize = 4096;

/// 行の表示の行数の合計を持つ行の数
const ROW_BLOCK: usize = 1024;
/// 行の表示の行数を、描いて測った印
const EXACT: u32 = 1 << 31;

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
        LineIndex { rev: None, len: b.len(), bytes, chars, total_chars: n, max_line_bytes: max, ..Default::default() }
    }

    /// 行 `line` の表示の行数の見積もり (全角などの多バイトの文字は、およそ 2 文字分の幅とみる)
    fn estimate_rows(&self, line: usize, wrap_w: f32, char_w: f32) -> u32 {
        let chars = self.line_chars(line);
        let bytes = match self.bytes.get(line + 1) {
            Some(e) => e - 1 - self.bytes[line],
            None => self.len - self.bytes[line],
        };
        let units = chars + bytes.saturating_sub(chars) / 2;
        let w = units as f32 * char_w;
        ((w / wrap_w.max(1.0)).ceil() as u32).max(1)
    }

    /// 折り返しの設定 (`None` なら折り返さない)。設定が変わったか、行の数が表と合わなければ、
    /// 各行の表示の行数を見積もり直す
    pub fn set_wrap(&mut self, wrap: Option<(f32, f32)>) {
        let Some((wrap_w, char_w)) = wrap else {
            if self.row_key.is_some() {
                self.rows = Vec::new();
                self.row_blocks = Vec::new();
                self.row_key = None;
            }
            return;
        };
        let key = (wrap_w.to_bits(), char_w.to_bits());
        if self.row_key == Some(key) && self.rows.len() == self.lines() {
            return;
        }
        self.row_key = Some(key);
        self.rows = (0..self.lines()).map(|l| self.estimate_rows(l, wrap_w, char_w)).collect();
        self.rebuild_blocks(0);
    }

    /// `rows` の合計を、行 `from` を含む塊から作り直す
    fn rebuild_blocks(&mut self, from: usize) {
        let b0 = from / ROW_BLOCK;
        self.row_blocks.truncate(b0);
        for chunk in self.rows[b0 * ROW_BLOCK..].chunks(ROW_BLOCK) {
            self.row_blocks.push(chunk.iter().map(|&r| (r & !EXACT) as u64).sum());
        }
    }

    pub fn wraps(&self) -> bool {
        self.row_key.is_some()
    }

    /// 行 `line` の表示の行数
    pub fn rows_of(&self, line: usize) -> u32 {
        self.rows.get(line).map_or(1, |&r| r & !EXACT)
    }

    /// 行 `line` の表示の行数を描いて測ってある
    pub fn is_exact(&self, line: usize) -> bool {
        self.rows.get(line).is_none_or(|&r| r & EXACT != 0)
    }

    /// 行 `line` を描いて測った表示の行数を記す
    pub fn set_rows(&mut self, line: usize, n: u32) {
        let Some(r) = self.rows.get_mut(line) else { return };
        let old = *r & !EXACT;
        *r = n | EXACT;
        if old != n {
            let b = &mut self.row_blocks[line / ROW_BLOCK];
            *b = *b + n as u64 - old as u64;
        }
    }

    /// 行 `line` より前の表示の行数の合計
    pub fn row_of_line(&self, line: usize) -> u64 {
        if !self.wraps() {
            return line as u64;
        }
        let b = line / ROW_BLOCK;
        let before: u64 = self.row_blocks[..b].iter().sum();
        before + self.rows[b * ROW_BLOCK..line].iter().map(|&r| (r & !EXACT) as u64).sum::<u64>()
    }

    /// 表示の行 `row` (0 から) を含む行と、その行の中の何行目か
    pub fn line_at_row(&self, row: u64) -> (usize, u32) {
        if !self.wraps() {
            let l = (row as usize).min(self.lines() - 1);
            return (l, 0);
        }
        let mut acc = 0u64;
        for (b, &sum) in self.row_blocks.iter().enumerate() {
            if acc + sum > row {
                let start = b * ROW_BLOCK;
                for (i, &r) in self.rows[start..].iter().enumerate() {
                    let r = (r & !EXACT) as u64;
                    if acc + r > row {
                        return (start + i, (row - acc) as u32);
                    }
                    acc += r;
                }
            }
            acc += sum;
        }
        let last = self.lines() - 1;
        (last, self.rows_of(last).saturating_sub(1))
    }

    /// 表示の行の合計
    pub fn total_rows(&self) -> u64 {
        if self.wraps() { self.row_blocks.iter().sum() } else { self.lines() as u64 }
    }

    /// 本文の版 `rev` に合っていなければ作り直す
    pub fn ensure(&mut self, text: &str, rev: u64) {
        if self.rev != Some(rev) || self.len != text.len() {
            *self = LineIndex::build(text);
            self.rev = Some(rev);
        }
    }

    /// この表が本文の版 `rev` に合っていると記す (自分で編集に合わせて直した後)
    /// 版 `rev` の本文 `text` に合っているか
    pub fn fits(&self, text: &str, rev: u64) -> bool {
        self.rev == Some(rev) && self.len == text.len()
    }

    pub fn mark(&mut self, rev: u64) {
        self.rev = Some(rev);
    }

    pub fn lines(&self) -> usize {
        self.bytes.len()
    }

    pub fn total_chars(&self) -> usize {
        self.total_chars
    }

    /// 改行・空白を除いた文字数 (まだ受け取っていなければ `None`)
    pub fn non_blank(&self) -> Option<usize> {
        self.non_blank
    }

    /// 改行・空白を除いた文字数を受け取る (この表が合っている本文を全体で数えた値)
    pub fn set_non_blank(&mut self, n: usize) {
        self.non_blank = Some(n);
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

    fn byte_len(&self, line: usize) -> usize {
        self.bytes.get(line + 1).map_or(self.len, |e| e - 1) - self.bytes[line]
    }

    fn note_width(&mut self, line: usize, width: f32) {
        if self.widest.is_none_or(|(_, w)| width > w) {
            self.widest = Some((line, width));
        }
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
        let mut ins_non_blank = 0usize;
        for (i, ch) in ins.char_indices() {
            nc += 1;
            ins_non_blank += usize::from(!ch.is_whitespace());
            if ch == '\n' {
                new_b.push(a + i + 1);
                new_c.push(at_char + nc);
            }
        }
        let ins_chars = nc;
        let removed_chars = removed.chars().count();
        let added = new_b.len();
        // 変更前の行を集計から外す。まだ集計が無ければ最長の行に触れたかだけ調べる。
        let mut touched_max = false;
        for line in la..=la + k {
            let n = self.byte_len(line);
            if let Some(counts) = &mut self.lengths {
                let count = counts.get_mut(&n).unwrap();
                *count -= 1;
                if *count == 0 {
                    counts.remove(&n);
                }
            } else if n == self.max_line_bytes {
                touched_max = true;
                break;
            }
        }
        // 実測した最大幅は、その行を書き換えたときだけ忘れる。前の行の増減には追従する。
        if let Some((line, w)) = self.widest {
            if line > la + k {
                self.widest = Some((line - k + added, w));
            } else if line >= la {
                self.widest = None;
            }
        }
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
        if let Some(n) = &mut self.non_blank {
            // 空白かどうかは 1 文字ずつ決まるので、取り除いた分と入れた分だけで足し引きできる
            *n = (*n + ins_non_blank).saturating_sub(removed.chars().filter(|c| !c.is_whitespace()).count());
        }
        self.len = text.len();
        let mut new_max = 0;
        for line in la..=la + added {
            let n = self.byte_len(line);
            new_max = new_max.max(n);
            if let Some(counts) = &mut self.lengths {
                *counts.entry(n).or_default() += 1;
            }
        }
        if touched_max && new_max < self.max_line_bytes {
            let mut counts = std::collections::BTreeMap::new();
            for line in 0..self.lines() {
                *counts.entry(self.byte_len(line)).or_insert(0) += 1;
            }
            self.lengths = Some(counts);
        }
        self.max_line_bytes = match &self.lengths {
            Some(counts) => *counts.last_key_value().unwrap().0,
            None => self.max_line_bytes.max(new_max),
        };
        // 折り返すときの表示の行数: 変わった行を見積もり直す
        if let Some((w, cw)) = self.row_key {
            let (w, cw) = (f32::from_bits(w), f32::from_bits(cw));
            let new: Vec<u32> = (la..=la + added).map(|l| self.estimate_rows(l, w, cw)).collect();
            // 書き換えた行の範囲を覚える (前の範囲は、行の増減の分ずらして合わせる)
            let shift = |x: usize| if x > la + k { (x + added).saturating_sub(k) } else { x.min(la + added) };
            self.dirty = Some(match self.dirty {
                Some((d0, d1)) => (d0.min(la), shift(d1).max(la + added)),
                None => (la, la + added),
            });
            self.rows.splice(la..la + 1 + k, new);
            if added == k {
                let (b0, b1) = (la / ROW_BLOCK, (la + added) / ROW_BLOCK);
                for b in b0..=b1 {
                    let end = ((b + 1) * ROW_BLOCK).min(self.rows.len());
                    self.row_blocks[b] = self.rows[b * ROW_BLOCK..end].iter().map(|&r| (r & !EXACT) as u64).sum();
                }
            } else {
                self.rebuild_blocks(la);
            }
        }
    }
}

/// 編集欄の id に結び付けて egui の記憶に置く、選択範囲以外の小さな状態
#[derive(Clone, Default)]
struct Mem {
    /// 上下の移動で保つ横の位置
    pref_x: Option<f32>,
    /// 前の描画で支援技術に伝えた表示の行 (節の番号, その表示の行の先頭の文字位置, 文字数)。支援技術から
    /// 選択の要求が来たとき、位置を本文の文字位置に戻すため
    a11y_rows: Vec<(u64, usize, usize)>,
    /// `a11y_rows` を作ったときの本文の版 (版が違う要求は、位置が合わないので捨てる)
    a11y_rev: u64,
    /// 最後に操作した時刻 (キャレットの点滅を戻す)
    last_activity: f64,
    /// IME の変換中の文字の先頭 (文字位置。変換中でなければ `None`)
    ime: Option<usize>,
    /// 変換中の文字を本文に入れてある (空の変換中の文字が来たら外す)
    ime_preedit: bool,
    /// 変換中の文字が置き換えた元の文字と選択 (変換中の書き換えは履歴に入れない一時的な編集で、
    /// 確定したときに 1 段として記録し、取り消したときは元に戻す)
    ime_orig: Option<ImeOrig>,
    /// 検索などの飛び先の文字位置の確かめ直し (文字位置, 前に見た画面上の y, 残りの回数)。
    /// 折り返しの行数の見積もりが実測で直ったら、見える位置へ置き直す
    jump: Option<(usize, f32, u8)>,
    /// 前の描画の、本文の左上 (画面上) と見えている範囲。同じ描画にクリックと入力が届いたとき、
    /// 届いた順に、クリックした所へキャレットを動かしてから入力を処理するため
    /// (本文の左上, 見えている範囲, 縦・横のスクロールバーが出ているか)
    last_area: Option<(egui::Pos2, Rect, [bool; 2])>,
    /// 前に本文を左ボタンで押した (時刻, 位置, 続けて押した回数)。ダブル・トリプルクリックを数える
    last_press: Option<(f64, egui::Pos2, u8)>,
    /// 本文を左ボタンで押している (押している間に離れたら、続けて押した回数の数えを切る)
    pressing: bool,
    /// 押している間に、押した所から離れた (ドラッグ中)
    dragging: bool,
    /// この描画の入力の列の中で、押したのを処理した (欄の方では処理しない)
    pressed_in_stream: bool,
    /// 前の描画の見えている高さ (PageUp / PageDown の量)
    view_h: f32,
    /// ダブルクリック・トリプルクリックで選んだ範囲 (ドラッグでは、その単位で広げる)
    drag_unit: Option<(CCursorRange, DragUnit)>,
}

/// 変換中の文字が本文に入る前の状態
#[derive(Clone)]
struct ImeOrig {
    /// 変換中の文字を入れた後の本文の版とバイト位置
    rev: u64,
    at: usize,
    /// 変換中の文字の先頭 (文字位置)
    start: usize,
    /// 変換中の文字が置き換えた (選んであった) 文字
    removed: String,
    /// 変換を始める前の選択範囲
    range: CCursorRange,
    /// 今、本文に入っている変換中の文字
    pre: String,
}

impl ImeOrig {
    fn record(self, hist: &mut History, after: CCursorRange, now: f64) {
        if self.removed != self.pre {
            hist.break_group();
            hist.record(Edit { at: self.at, removed: self.removed, inserted: self.pre }, self.range, after, EditKind::Ime, now);
            hist.break_group();
        }
    }
}

/// ソースの本文にまだ確定していない変換中の文字があるか。
pub fn has_preedit(ctx: &egui::Context, id: Id) -> bool {
    ctx.data(|d| d.get_temp::<Mem>(id.with("srcedit")).is_some_and(|m| m.ime_orig.is_some()))
}

/// 編集欄を離れる前・外から本文や履歴を変える前に、本文に残る変換中文字を確定する。
pub fn flush_ime(ctx: &egui::Context, id: Id, rev: u64) -> bool {
    let orig = ctx.data_mut(|d| {
        let key = id.with("srcedit");
        let mem = d.get_temp_mut_or_default::<Mem>(key);
        let o = mem.ime_orig.take()?;
        mem.ime = None;
        mem.ime_preedit = false;
        Some(o)
    });
    let Some(o) = orig else { return false };
    if o.rev == rev {
        let mut state = TextEditState::load(ctx, id).unwrap_or_default();
        let end = o.start + o.pre.chars().count();
        let after = CCursorRange::one(CCursor::new(end));
        if let Some([a, b]) = state.cursor.char_range().map(|r| r.sorted()) {
            if a.index == o.start && b.index == end {
                state.cursor.set_char_range(Some(after));
                state.store(ctx, id);
            }
        }
        let now = ctx.input(|i| i.time);
        o.record(&mut history(ctx, id).lock(), after, now);
    }
    true
}

// ---- 取り消しの履歴 (差分で持つ) ----

/// 履歴が持つ差分の合計の上限 (バイト)。超えたら古い方から捨てる
const HISTORY_BUDGET: usize = 256 * 1024 * 1024;
/// 履歴の段の数の上限
const HISTORY_MAX_GROUPS: usize = 10_000;

/// 1 つの書き換え: バイト位置 `at` の `removed` を `inserted` に置き換えた
#[derive(Debug, Clone)]
struct Edit {
    at: usize,
    removed: String,
    inserted: String,
}

/// 取り消し 1 回分 (続けて打った文字などをまとめたもの)
#[derive(Debug, Clone)]
struct Group {
    edits: Vec<Edit>,
    /// 書き換える前・後の選択範囲
    before: CCursorRange,
    after: CCursorRange,
}

impl Group {
    /// まとめた段の途中で食い違ったら、そこまでの変更も逆順で戻す。
    fn apply(&self, text: &mut String, redo: bool, mut f: impl FnMut(&str, usize, &str, &str)) -> bool {
        let step = |i: usize| {
            let e = &self.edits[if redo { i } else { self.edits.len() - 1 - i }];
            if redo { (e.at, &e.removed, &e.inserted) } else { (e.at, &e.inserted, &e.removed) }
        };
        for i in 0..self.edits.len() {
            let (at, from, to) = step(i);
            let range = at..at.saturating_add(from.len());
            if text.get(range.clone()) != Some(from.as_str()) {
                for j in (0..i).rev() {
                    let (at, from, to) = step(j);
                    text.replace_range(at..at + to.len(), from);
                    f(text, at, to, from);
                }
                return false;
            }
            text.replace_range(range, to);
            f(text, at, from, to);
        }
        true
    }

    fn bytes(&self) -> usize {
        self.edits.iter().map(|e| e.removed.len() + e.inserted.len()).sum()
    }
}

/// 文書ごとの取り消しの履歴。本文の写しではなく、書き換えた所だけを持つ
#[derive(Debug, Default)]
pub struct History {
    mismatch: bool,
    undo: std::collections::VecDeque<Group>,
    redo: Vec<Group>,
    bytes: usize,
    /// 続けてまとめられる最後の段 (時刻, 種類)
    open: Option<(f64, EditKind)>,
}

/// 編集欄の id の履歴 (egui の記憶に置く。中身は写さずに共有する)
pub fn history(ctx: &egui::Context, id: Id) -> Arc<egui::mutex::Mutex<History>> {
    ctx.data_mut(|d| d.get_temp_mut_or_default::<Arc<egui::mutex::Mutex<History>>>(id.with("srcedit_hist")).clone())
}

impl History {
    pub fn take_mismatch(&mut self) -> bool {
        std::mem::take(&mut self.mismatch)
    }

    /// 最後の段の、やり直した後の選択範囲を直す (記録した後でキャレットを動かしたとき)
    pub fn set_last_after(&mut self, after: CCursorRange) {
        if let Some(g) = self.undo.back_mut() {
            g.after = after;
        }
    }

    /// 次の書き換えを、前の段にまとめない
    pub fn break_group(&mut self) {
        self.open = None;
    }

    pub fn clear(&mut self) {
        *self = History::default();
    }

    #[cfg(test)]
    pub fn bytes_for_test(&self) -> usize {
        self.bytes
    }

    /// 書き換えを記録する。`kind` が前と同じで続けて (`TYPING_MERGE_SECS` 以内に) 来たら、前の段に足す
    fn record(&mut self, edit: Edit, before: CCursorRange, after: CCursorRange, kind: EditKind, now: f64) {
        // IME の 1 回の変換 (変換中の書き換えから確定まで) は、時間がかかっても 1 段にまとめる
        // (打ち続けるときは、前の書き換えの後の選択と、今回の書き換えの前の選択が同じときだけ。
        // 検索などで選択が動いていたら、別の段にする)
        let merge = kind != EditKind::Other
            && matches!(self.open, Some((t, k)) if k == kind && (kind == EditKind::Ime || now - t < TYPING_MERGE_SECS))
            && self.undo.back().is_some_and(|g| {
                kind == EditKind::Ime
                    || (g.after.primary.index == before.primary.index && g.after.secondary.index == before.secondary.index)
            });
        self.redo.clear();
        self.bytes += edit.removed.len() + edit.inserted.len();
        if merge {
            let g = self.undo.back_mut().unwrap();
            // 続けて打った文字・続けての削除は、1 つの書き換えにまとめる (取り消しで行の表を直す回数を減らす)
            let last = g.edits.last_mut().unwrap();
            if edit.removed.is_empty() && last.at + last.inserted.len() == edit.at {
                last.inserted.push_str(&edit.inserted);
            } else if edit.inserted.is_empty()
                && last.inserted.is_empty()
                && edit.at + edit.removed.len() == last.at
                && last.removed.len() < MERGE_FRONT_MAX
            {
                // Backspace を続けた (前に付け足すので、大きな削除の後は別の書き換えにして、写す量を抑える)
                last.at = edit.at;
                last.removed.insert_str(0, &edit.removed);
            } else if edit.inserted.is_empty() && last.inserted.is_empty() && edit.at == last.at {
                // Delete を続けた
                last.removed.push_str(&edit.removed);
            } else {
                g.edits.push(edit);
            }
            g.after = after;
        } else {
            self.undo.push_back(Group { edits: vec![edit], before, after });
        }
        self.open = (kind != EditKind::Other).then_some((now, kind));
        while (self.bytes > HISTORY_BUDGET && self.undo.len() > 1) || self.undo.len() > HISTORY_MAX_GROUPS {
            let g = self.undo.pop_front().unwrap();
            self.bytes -= g.bytes();
        }
    }

    /// 本文を `old` から `new` へ丸ごと書き換えたことを、変わった所だけの 1 段として記録する
    /// (置換・プレビューの編集など、編集欄の外の書き換え)。`typing` なら文字の入力として、
    /// 続けて (前の入力から 1 秒以内に) 来たら前の段に足す (区切るときは先に [`History::break_group`])
    #[cfg(test)]
    pub fn record_replace(&mut self, old: &str, new: &str, before: CCursorRange, after: CCursorRange, typing: bool, now: f64) {
        if let Some(p) = PendingEdit::diff(old, new) {
            self.push(p, before, after, typing, now);
        }
    }

    /// 用意した書き換え ([`PendingEdit::diff`]) を記録する。確保をしないので失敗しない
    pub fn push(&mut self, p: PendingEdit, before: CCursorRange, after: CCursorRange, typing: bool, now: f64) {
        let Some(edit) = p.0 else { return };
        self.record(edit, before, after, if typing { EditKind::Typing } else { EditKind::Other }, now);
    }

    /// 1 段戻す。戻した後の選択範囲を返す (戻せなければ `None`)
    pub fn undo(&mut self, text: &mut String) -> Option<CCursorRange> {
        self.undo_with(text, |_, _, _, _| {})
    }

    /// 1 段戻す。書き換えるたびに `f(書き換えた後の本文, 位置, 取り除いた文字列, 入れた文字列)` を呼ぶ
    /// (行の表を書き換えた所だけ直すため)
    pub fn undo_with(&mut self, text: &mut String, f: impl FnMut(&str, usize, &str, &str)) -> Option<CCursorRange> {
        if !self.undo.back()?.apply(text, false, f) {
            self.mismatch = true;
            return None;
        }
        let g = self.undo.pop_back()?;
        self.bytes -= g.bytes();
        let sel = g.before;
        self.redo.push(g);
        self.open = None;
        Some(sel)
    }

    /// 1 段やり直す
    pub fn redo(&mut self, text: &mut String) -> Option<CCursorRange> {
        self.redo_with(text, |_, _, _, _| {})
    }

    /// 1 段やり直す (`f` は [`History::undo_with`] と同じ)
    pub fn redo_with(&mut self, text: &mut String, f: impl FnMut(&str, usize, &str, &str)) -> Option<CCursorRange> {
        if !self.redo.last()?.apply(text, true, f) {
            self.mismatch = true;
            return None;
        }
        let g = self.redo.pop()?;
        let sel = g.after;
        self.bytes += g.bytes();
        self.undo.push_back(g);
        self.open = None;
        Some(sel)
    }
}

/// 記録する前の書き換え。本文を書き換える前に (確保に失敗しうる所を) 用意しておき、
/// 書き換えた後で確保なしに記録する (`None` の中身は「変わった所が無い」)
pub struct PendingEdit(Option<Edit>);

impl PendingEdit {
    /// `old` → `new` の変わった所。確保に失敗したら `None` (メモリが足りない)
    pub fn diff(old: &str, new: &str) -> Option<PendingEdit> {
        if old == new {
            return Some(PendingEdit(None));
        }
        let (a, b_old, b_new) = diff_span(old, new);
        let copy = |s: &str| {
            let mut v = String::new();
            v.try_reserve_exact(s.len()).ok()?;
            v.push_str(s);
            Some(v)
        };
        Some(PendingEdit(Some(Edit { at: a, removed: copy(&old[a..b_old])?, inserted: copy(&new[a..b_new])? })))
    }
}

/// `old` と `new` の違う所: (共通の前の長さ, `old` の違う所の終わり, `new` の違う所の終わり)。
/// どれも文字の境目のバイト位置
fn diff_span(old: &str, new: &str) -> (usize, usize, usize) {
    let (ob, nb) = (old.as_bytes(), new.as_bytes());
    let mut a = ob.iter().zip(nb).take_while(|(x, y)| x == y).count();
    while !old.is_char_boundary(a) || !new.is_char_boundary(a) {
        a -= 1;
    }
    let max_suffix = (ob.len() - a).min(nb.len() - a);
    let mut s = ob.iter().rev().zip(nb.iter().rev()).take(max_suffix).take_while(|(x, y)| x == y).count();
    while !old.is_char_boundary(ob.len() - s) || !new.is_char_boundary(nb.len() - s) {
        s -= 1;
    }
    (a, ob.len() - s, nb.len() - s)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EditKind {
    /// 文字の入力・変換 (続けて打つ間は 1 回の取り消しにまとめる)
    Typing,
    /// 削除 (Backspace / Delete を続けて押す間はまとめる)
    Delete,
    /// IME の変換 (変換中の文字の書き換えと確定。確定までを 1 段にまとめる)
    Ime,
    /// 貼り付け・切り取り・改行・Tab など (毎回区切る)
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DragUnit {
    Word,
    Line,
}

/// 書き換えを履歴にどう入れるか
enum Rec {
    /// 普通に 1 つの書き換えとして
    Normal,
    /// 入れない (変換中の文字の出し入れ)
    Skip,
    /// 変換を始める前の (文字, 選択) からの書き換えとして
    Orig(String, CCursorRange),
}

/// 検索などで飛んだ先の位置を、折り返しの行数が直った後に確かめ直す回数の上限
const JUMP_RECHECKS: u8 = 90;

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
    /// (一致, 今の一致) の背景色。透けない色にして、一致の文字は黒で描き直す
    /// (選択と重なる所は元の文字色、変換中の文字と重なる所は背景も付けない)
    pub colors: (Color32, Color32),
    /// IME の変換中 (選択範囲の背景を描かず、未確定の文字に下線などを描く)
    pub composing: bool,
    /// IME から得た文節 (未確定の文字の先頭からの文字位置。空なら全体を 1 つとして描く)
    pub segs: &'a [crate::ime::Segment],
    /// この文字位置を画面の真ん中に見せる
    pub scroll_to_char: Option<usize>,
    /// 縦のスクロール位置をこの値にする
    pub set_offset_y: Option<f32>,
    /// 右端で折り返す (続きの行は、行頭の空白や Markdown の箇条書きの印の分だけ下げる)
    pub wrap: bool,
    /// Markdown の文書 (折り返しの続きを、箇条書きの印の後ろにそろえる)
    pub markdown: bool,
    /// 文字の色 (本文全体のバイト位置の範囲と色。始まりの昇順で、重ならない)。このフレームの始めの
    /// 本文に合うものだけを渡す (このフレームで書き換えたときは使わない)。空なら `text_color` だけ
    pub fg: &'a [(std::ops::Range<usize>, Color32)],
    /// 赤い波線を引く文字位置 (JSON の書き方の誤りの場所。昇順)。このフレームの始めの本文に合うものだけ
    /// (このフレームで書き換えたときは引かない)
    pub marks: &'a [usize],
}

/// この描画で本文に加えた書き換え (バイト位置, 消したバイト数, 入れたバイト数) の順の列で、
/// 書き換える前の位置 `p` を書き換えた後の位置に移す (消した所の中は、その始めに寄せる)
fn shift_fwd(edits: &[(usize, usize, usize)], mut p: usize) -> usize {
    for &(at, rem, ins) in edits {
        if p >= at + rem {
            p = p - rem + ins;
        } else if p > at {
            p = at;
        }
    }
    p
}

/// `shift_fwd` の、範囲の終わり用。終わりちょうどに入れた文字は範囲に含めない
/// (一致や色の範囲のすぐ後ろに打った文字まで、色を付けない)
fn shift_fwd_end(edits: &[(usize, usize, usize)], mut p: usize) -> usize {
    for &(at, rem, ins) in edits {
        if p > at + rem {
            p = p - rem + ins;
        } else if p > at {
            p = at;
        }
    }
    p
}

/// 文字の色の範囲の終わり用の `shift_fwd_end`。IME の変換の書き換え (`ext` が真) のうち、消した文字のある
/// もの (変換中の文字の打ち替え・確定) の終わりちょうどで終わる範囲は、入れた文字の終わりまで伸ばす
/// (変換中の文字の色が 1 回の描画だけ消えてちらつかないように)。それ以外は `shift_fwd_end` と同じ
/// (貼り付けや選択の置き換えでは、置き換える前の色を新しい文字に付けない)
fn shift_fwd_color_end(edits: &[(usize, usize, usize)], ext: &[bool], mut p: usize) -> usize {
    for (i, &(at, rem, ins)) in edits.iter().enumerate() {
        if p > at + rem || (ext.get(i).copied().unwrap_or(false) && rem > 0 && p == at + rem) {
            p = p - rem + ins;
        } else if p > at {
            p = at;
        }
    }
    p
}

/// 同じ描画の中で続けて行った IME の変換の書き換え (`ime` が真) のうち、前の書き換えで入れた所の中に
/// 収まるものを 1 つにまとめる (確定の「変換中の文字を消す → 確定の文字を入れる」を、1 つの置き換えとして
/// 色をずらすため)。返すのは、まとめた書き換えと、それぞれが IME の変換の書き換えか
fn merge_edits(edits: &[(usize, usize, usize)], ime: &[bool]) -> (Vec<(usize, usize, usize)>, Vec<bool>) {
    let mut out: Vec<(usize, usize, usize)> = Vec::with_capacity(edits.len());
    let mut ext: Vec<bool> = Vec::with_capacity(edits.len());
    for (i, &(at, rem, ins)) in edits.iter().enumerate() {
        let is_ime = ime.get(i).copied().unwrap_or(false);
        if let (Some(last), Some(true)) = (out.last_mut(), ext.last()) {
            let (la, lr, li) = *last;
            if is_ime && at >= la && at + rem <= la + li {
                *last = (la, lr, li - rem + ins);
                continue;
            }
        }
        out.push((at, rem, ins));
        ext.push(is_ime);
    }
    (out, ext)
}

/// `shift_fwd` の逆 (書き換えた後の位置を、書き換える前の位置に戻す。入れた所の中は、その始めに寄せる)
fn shift_back(edits: &[(usize, usize, usize)], mut p: usize) -> usize {
    for &(at, rem, ins) in edits.iter().rev() {
        if p >= at + ins {
            p = p - ins + rem;
        } else if p > at {
            p = at;
        }
    }
    p
}

/// 行 (本文の `lb..lb + s.len()`) の文字の色の区切り。色の無い所は `text_color`
/// 文字位置の範囲 `r` から `cut` (あれば) を除いた残り (0〜2 個、空のものは返さない)
pub(crate) fn minus(r: (usize, usize), cut: Option<(usize, usize)>) -> Vec<(usize, usize)> {
    let Some((s, e)) = cut.filter(|&(s, e)| s < e && s < r.1 && e > r.0) else {
        return vec![r];
    };
    [(r.0, s.min(r.1)), (e.max(r.0), r.1)].into_iter().filter(|&(a, b)| a < b).collect()
}

fn color_sections(s: &str, lb: usize, fg: &[(std::ops::Range<usize>, Color32)], font: &FontId, text_color: Color32) -> Vec<egui::text::LayoutSection> {
    let le = lb + s.len();
    let sec = |a: usize, b: usize, color: Color32| egui::text::LayoutSection {
        leading_space: 0.0,
        byte_range: a - lb..b - lb,
        format: egui::TextFormat::simple(font.clone(), color),
    };
    let mut out = Vec::new();
    let mut at = lb;
    let mut k = fg.partition_point(|(r, _)| r.end <= lb);
    while let Some((r, c)) = fg.get(k) {
        if r.start >= le {
            break;
        }
        // 文字の途中で切らない (念のため)
        let a = r.start.max(at);
        let b = r.end.min(le);
        if a < b && s.is_char_boundary(a - lb) && s.is_char_boundary(b - lb) {
            if at < a {
                out.push(sec(at, a, text_color));
            }
            out.push(sec(a, b, *c));
            at = b;
        }
        k += 1;
    }
    if at < le || out.is_empty() {
        out.push(sec(at, le, text_color));
    }
    out
}

/// 画面上の位置 `pos` の文字位置。`origin` は本文の左上
fn cursor_at(ui: &Ui, text: &str, index: &LineIndex, layout: &dyn Fn(&Ui, &str) -> Arc<egui::Galley>, origin: egui::Pos2, row_h: f32, pos: egui::Pos2) -> CCursor {
    let row = ((pos.y - origin.y) / row_h).floor().max(0.0) as u64;
    let (line, _) = index.line_at_row(row);
    let g = layout(ui, index.line_text(text, line));
    // 行の外 (最終行より下など) の y は、行の中に詰める (横の位置で文字を選ぶ)
    let y_in = (pos.y - origin.y - index.row_of_line(line) as f32 * row_h).clamp(0.0, (g.rows.len().max(1) as f32 * row_h - 1.0).max(0.0));
    let cur = g.cursor_from_pos(egui::vec2(pos.x - origin.x, y_in)).ccursor;
    CCursor { index: index.line_start_char(line) + cur.index.min(index.line_chars(line)), prefer_next_row: cur.prefer_next_row }
}

/// 行の中の文字の範囲 `a..b` の、表示の行ごとの矩形 (行の左上からの位置)。`eol` なら、最後の表示の行の
/// 終わりに改行の分の幅を足す (選択が次の行へ続くとき)
fn line_rects(g: &egui::Galley, a: usize, b: usize, eol: Option<f32>) -> Vec<Rect> {
    let mut v = if a < b { crate::preedit_rects(g, (a, b)) } else { Vec::new() };
    if let (Some(w), Some(row)) = (eol, g.rows.last()) {
        let x = row.rect.max.x;
        v.push(Rect::from_min_max(egui::pos2(x, row.rect.min.y), egui::pos2(x + w, row.rect.max.y)));
    }
    v
}

/// 支援技術 (スクリーンリーダーなど) に、複数行の入力欄として、見えている表示の行の文字と選択範囲を
/// 伝える (egui の TextEdit と同じ形。本文全体は大きすぎることがあるので、画面に見えている表示の行だけ)。
/// `rows` は描いた行 (先頭の文字位置, 文字数, 配置, 左上)、`clip` は見えている範囲、`total` は本文の文字数、
/// `rev` は描いた本文の版。
/// 伝えた表示の行 (節の番号, 先頭の文字位置, 文字数) を返す
fn accesskit_rows(
    ctx: &egui::Context,
    id: Id,
    rows: &[(usize, usize, Arc<egui::Galley>, egui::Pos2)],
    clip: Rect,
    total: usize,
    range: CCursorRange,
    rev: u64,
) -> Vec<(u64, usize, usize)> {
    use egui::accesskit;
    // (本文の版も含める。書き換えた後に届いた、前の版の行への要求を見分けるため)
    let row_id = |lc: usize, row: usize| id.with(("srcedit_row", rev, lc, row));
    // 見えている表示の行 (行の番号, 表示の行の番号, 表示の行の先頭の文字位置)
    let mut vis: Vec<(usize, usize, usize)> = Vec::new();
    for (k, (lc, _, g, pos)) in rows.iter().enumerate() {
        let mut off = *lc;
        for (ri, row) in g.rows.iter().enumerate() {
            // 縦の位置だけで見る (横にスクロールしていても、間の短い行を抜かない)
            let r = row.rect.translate(pos.to_vec2());
            if r.max.y >= clip.min.y && r.min.y <= clip.max.y {
                vis.push((k, ri, off));
            }
            off += row.char_count_including_newline();
        }
    }
    // 文字位置の、見えている表示の行の中の位置 (見えていなければ `None`)
    let at = |c: CCursor| -> Option<accesskit::TextPosition> {
        let (lc, n, g, _) = rows.iter().find(|(lc, n, _, _)| c.index >= *lc && c.index <= lc + n)?;
        let r = g.from_ccursor(CCursor { index: c.index - lc, prefer_next_row: c.prefer_next_row }).rcursor;
        let k = rows.iter().position(|(l, ..)| l == lc)?;
        let _ = n;
        vis.iter().any(|&(vk, ri, _)| vk == k && ri == r.row).then(|| accesskit::TextPosition {
            node: accesskit::NodeId(row_id(*lc, r.row).value()),
            character_index: r.column,
        })
    };
    let built = ctx.accesskit_node_builder(id, |b| {
        b.set_role(accesskit::Role::MultilineTextInput);
        b.set_default_action_verb(accesskit::DefaultActionVerb::Focus);
        // 片方の端しか見えていなければ、見えている端だけを伝える
        let (focus, anchor) = (at(range.primary), at(range.secondary));
        if let Some(f) = focus.or(anchor) {
            b.set_text_selection(accesskit::TextSelection { anchor: anchor.unwrap_or(f), focus: focus.unwrap_or(f) });
        }
    });
    if built.is_none() {
        return Vec::new(); // 支援技術が使われていない
    }
    let mut out = Vec::with_capacity(vis.len());
    ctx.with_accessibility_parent(id, || {
        for &(k, ri, start) in &vis {
            let (lc, n, g, pos) = &rows[k];
            let row = &g.rows[ri];
            let nid = row_id(*lc, ri);
            // (伝える文字数。行の終わりの改行も選べるよう、改行を付ける行は 1 つ多い)
            let eol = ri + 1 == g.rows.len() && lc + n < total;
            out.push((nid.value(), start, row.char_count_excluding_newline() + eol as usize));
            ctx.accesskit_node_builder(nid, |b| {
                b.set_role(accesskit::Role::InlineTextBox);
                let rect = row.rect.translate(pos.to_vec2());
                b.set_bounds(accesskit::Rect { x0: rect.min.x.into(), y0: rect.min.y.into(), x1: rect.max.x.into(), y1: rect.max.y.into() });
                b.set_text_direction(accesskit::TextDirection::LeftToRight);
                let mut value = String::with_capacity(row.glyphs.len());
                let (mut lens, mut xs, mut ws, mut words) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
                let (mut was_end, mut word_start) = (false, 0usize);
                // 単語の長さは 1 バイトで持つので、長い単語は 255 文字ずつに分ける
                let push_word = |words: &mut Vec<u8>, mut len: usize| {
                    while len > 255 {
                        words.push(255);
                        len -= 255;
                    }
                    words.push(len as u8);
                };
                for gl in &row.glyphs {
                    let w = gl.chr.is_alphanumeric() || gl.chr == '_';
                    if w && was_end {
                        push_word(&mut words, lens.len() - word_start);
                        word_start = lens.len();
                    }
                    was_end = !w;
                    let old = value.len();
                    value.push(gl.chr);
                    lens.push((value.len() - old) as u8);
                    xs.push(gl.pos.x - row.rect.min.x);
                    ws.push(gl.advance_width);
                }
                // 行の終わりの改行 (本文の最後の行には無い)
                if ri + 1 == g.rows.len() && lc + n < total {
                    value.push('\n');
                    lens.push(1);
                    xs.push(row.rect.width());
                    ws.push(0.0);
                }
                push_word(&mut words, lens.len() - word_start);
                b.set_value(value);
                b.set_character_lengths(lens);
                b.set_character_positions(xs);
                b.set_character_widths(ws);
                b.set_word_lengths(words);
            });
        }
    });
    out
}

/// 描いた結果
pub struct Output {
    pub history_mismatch: bool,
    /// 本文を変えた
    pub changed: bool,
    /// 選択範囲 (文字位置)
    pub cursor: Option<CCursorRange>,
    /// 見えている行 (行番号, 画面上の y)
    pub visible: Vec<(usize, f32)>,
    /// 縦のスクロール量・見える高さ・内容の高さ (分割のスクロール連動のため)
    pub off: f32,
    pub view_h: f32,
    pub content_h: f32,
    /// 表示の行の高さと、内容の上端から最初の行までの距離
    pub row_h: f32,
    pub top: f32,
}

/// 編集欄を描き、入力を処理する。`rev` は本文の版。本文を変えたら (`changed`)、呼び出し側は
/// 版を 1 つ上げること (表はその版に合っていると記してある)
pub fn show(ui: &mut Ui, text: &mut String, index: &mut LineIndex, rev: u64, p: &Params) -> Output {
    let ctx = ui.ctx().clone();
    let id = p.id;
    index.ensure(text, rev);
    let now = ui.input(|i| i.time);
    let mut mem: Mem = ctx.data(|d| d.get_temp(id.with("srcedit"))).unwrap_or_default();
    if mem.ime_orig.as_ref().is_some_and(|o| o.rev != rev) {
        mem.ime_orig = None;
        mem.ime = None;
        mem.ime_preedit = false;
    }
    let mut state = TextEditState::load(&ctx, id).unwrap_or_default();
    let clamp = |r: CCursorRange, n: usize| {
        let c = |c: CCursor| CCursor { index: c.index.min(n), prefer_next_row: c.prefer_next_row };
        CCursorRange::two(c(r.secondary), c(r.primary))
    };
    let mut range = clamp(state.cursor.char_range().unwrap_or_else(|| CCursorRange::one(CCursor::new(0))), index.total_chars());
    let range_before = range;
    // 表示の行の高さ (配置した行の間隔。フォントの `row_height` とは丸めの分ずれることがある)
    let row_h = ui.fonts(|f| f.layout_no_wrap("0".into(), p.font.clone(), p.text_color)).rows.first().map_or(1.0, |r| r.rect.height()).max(1.0);
    let char_w = ui.fonts(|f| f.glyph_width(&p.font, '0'));
    // 折り返す幅 (縦のスクロールバーの分を除く)
    // (今までの編集欄と同じ幅。浮かぶスクロールバーは本文に重ねて描くので、場所を取る分 (既定は 0) だけ引く)
    let wrap_w = p.wrap.then(|| (ui.available_width() - 2.0 * PAD.x - ui.spacing().scroll.allocated_width()).max(char_w * 8.0));
    index.set_wrap(wrap_w.map(|w| (w, char_w)));
    let focused = ctx.memory(|m| m.has_focus(id));
    let mut changed = false;
    let mut edits: Vec<(usize, usize, usize)> = Vec::new();
    let mut edit_ime: Vec<bool> = Vec::new();
    // キーでキャレットを動かした・編集した (キャレットが見えるようにスクロールする)
    let mut follow = false;
    let mut history_mismatch = false;

    let layout = |ui: &Ui, s: &str| -> Arc<egui::Galley> {
        match wrap_w {
            Some(w) => ui.fonts(|f| crate::hang_wrapped_lines(f, LayoutJob::simple(s.to_owned(), p.font.clone(), p.text_color, w), p.markdown)),
            None => ui.fonts(|f| f.layout_job(LayoutJob::simple_singleline(s.to_owned(), p.font.clone(), p.text_color))),
        }
    };

    // 変換中のまま、ほかの文書へ移るなどして変換が終わった (ウィンドウの IME の見張りが、もう
    // 変換中でないと言う) ときは、この欄の変換中の印を消し、選んである変換中の文字を確定扱いにする
    if mem.ime_preedit && !p.composing && !ui.input(|i| i.events.iter().any(|e| matches!(e, Event::Ime(_)))) {
        mem.ime = None;
        mem.ime_preedit = false;
        if range.primary != range.secondary {
            range = CCursorRange::one(range.sorted()[1]);
        }
        let hist = history(&ctx, id);
        let mut hist = hist.lock();
        hist.break_group();
        // 本文に入ったままの変換中の文字は、確定した書き換えとして履歴へ入れる
        if let Some(o) = mem.ime_orig.take() {
            o.record(&mut hist, range, now);
        }
    }

    mem.pressed_in_stream = false;
    // 押している印が残っているのに、ボタンが放されていて、放す通知も来ていない (ほかのタブで
    // 放したときなど): ドラッグを終わりにする
    if mem.pressing
        && !ui.input(|i| {
            i.pointer.primary_down()
                || i.events.iter().any(|e| matches!(e, Event::PointerButton { button: egui::PointerButton::Primary, pressed: false, .. }))
        })
    {
        mem.pressing = false;
        mem.dragging = false;
    }
    let line_before = ctx.data_mut(|d| d.remove_temp::<CCursorRange>(line_before_key(id)));
    // 確認の画面などで欄が使えないときは、入力を受け付けない
    if focused && ui.is_enabled() {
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
        let hist = history(&ctx, id);
        let mut hist = hist.lock();
        let mut ed = Editor { id, rev, text, index, hist: &mut hist, mem: &mut mem, range: &mut range, now, changed: false, follow: false, edits: Vec::new(), edit_ime: Vec::new(), line_before };
        for e in &events {
            ed.event(ui, e, &layout, row_h);
        }
        changed = ed.changed;
        follow = ed.follow;
        edits = std::mem::take(&mut ed.edits);
        edit_ime = std::mem::take(&mut ed.edit_ime);
        history_mismatch = hist.take_mismatch();
        if changed {
            index.mark(rev + 1);
        }
    }

    // 編集で測った数が見積もりに戻ったキャレットの行は、描く前に測り直す (長く折り返す行の見積もりが
    // 少なすぎると、描き始めの行の位置がずれて、その行自体が描かれなくなるため)
    // 改行で分けた長い行の前半なども同じなので、書き換えた行の範囲も測る (多すぎるときはキャレットの近くだけ)
    if index.wraps() {
        let cl = index.line_of_char(range.primary.index);
        let (d0, d1) = index.dirty.take().unwrap_or((cl, cl));
        let last = index.lines() - 1;
        let (d0, d1) = (d0.min(last), d1.min(last));
        let (d0, d1) = if d1 - d0 > DIRTY_MEASURE_MAX { (cl.saturating_sub(DIRTY_MEASURE_MAX / 2).max(d0), (cl + DIRTY_MEASURE_MAX / 2).min(d1)) } else { (d0, d1) };
        for l in std::iter::once(cl).chain(d0..=d1) {
            if !index.is_exact(l) {
                let g = layout(ui, index.line_text(text, l));
                index.set_rows(l, g.rows.len().max(1) as u32);
            }
        }
    }
    // 折り返さないときは、キャレットの行の幅も横のスクロールの大きさに入れる (End で行の終わりへ動いたとき、
    // その位置までスクロールできるように)
    if wrap_w.is_none() {
        if index.width_font.as_ref() != Some(&p.font) {
            index.widest = None;
            index.width_font = Some(p.font.clone());
        }
        let line = index.line_of_char(range.primary.index);
        let g = layout(ui, index.line_text(text, line));
        index.note_width(line, g.rect.width());
    }
    let n_lines = index.lines();
    let mut scroll = if wrap_w.is_some() { egui::ScrollArea::vertical() } else { egui::ScrollArea::both() };
    scroll = scroll.id_salt(p.scroll_id).auto_shrink([false, false]);
    if let Some(y) = p.set_offset_y {
        scroll = scroll.vertical_scroll_offset(y);
    }
    let mut visible = Vec::new();
    let mut caret_rect: Option<Rect> = None;
    let mut ime_at: Option<Rect> = None;
    let mut view_rect = Rect::NOTHING;
    let out = scroll.show_viewport(ui, |ui, vp| {
        let content_w = if wrap_w.is_some() {
            ui.available_width()
        } else {
            let measured = index.widest.map_or(0.0, |(_, w)| w);
            ((index.max_line_bytes as f32 * char_w).max(measured) + 2.0 * PAD.x + char_w).max(ui.available_width())
        };
        let content_h = (index.total_rows() as f32 * row_h + 2.0 * PAD.y).max(ui.available_height());
        let (rect, _) = ui.allocate_exact_size(egui::vec2(content_w, content_h), Sense::hover());
        let resp = ui.interact(rect, id, Sense::click_and_drag());
        view_rect = ui.clip_rect();
        if resp.hovered() || resp.dragged() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Text);
        }
        let origin = rect.min + PAD;
        let vr = ui.clip_rect();
        mem.last_area = Some((origin, vr, [content_h > vr.height() + 0.5, content_w > vr.width() + 0.5]));
        // 位置 → 文字位置
        let char_at = |ui: &Ui, pos: egui::Pos2| -> CCursor { cursor_at(ui, text, index, &layout, origin, row_h, pos) };

        // マウス。押した所の処理 (キャレット・ダブルクリックの単語・トリプルクリックの行) は、
        // フォーカスがあれば入力の列の中で済ませてある (`pressed_in_stream`)。ここでは、
        // フォーカスの無い欄を押したときと、ドラッグを扱う
        let (pressed, shift) = ui.input(|i| (i.pointer.primary_pressed(), i.modifiers.shift));
        if let Some(pos) = resp.interact_pointer_pos() {
            if pressed && (resp.is_pointer_button_down_on() || resp.clicked()) {
                // 押して放すのが同じ描画に届いたとき (`is_pointer_button_down_on` は偽) も、押したとして扱う
                ui.memory_mut(|m| m.request_focus(id));
                if !mem.pressed_in_stream {
                    // 始点は押した位置 (同じ描画に届いた動きの後の位置ではなく)
                    let origin = ui.input(|i| i.pointer.press_origin()).unwrap_or(pos);
                    let c = char_at(ui, origin);
                    press_at(text, index, &mut range, &mut mem, c, origin, shift, now);
                    // 次の描画からは (フォーカスがあるので) 押している間の動きを入力の列で扱う
                    mem.pressing = ui.input(|i| i.pointer.primary_down());
                    mem.dragging = false;
                    // 同じ描画のうちに押した所から離れていたら、そこまで選ぶ
                    if origin.distance(pos) >= 6.0 {
                        mem.dragging = mem.pressing;
                        mem.last_press = None;
                        drag_to(text, index, &mut range, &mem, char_at(ui, pos));
                    }
                }
            } else if mem.pressing && resp.dragged() && ui.input(|i| i.pointer.primary_down()) {
                // ドラッグになったら、続けて押した回数の数えを切る (次の押下をダブルクリックにしない)。
                // 押している間の動きと放すのは、フォーカスがあれば入力の列の中で届いた順に処理してある。
                // ここでは、止まったまま欄の外にいるときの広げとスクロールを扱う
                mem.last_press = None;
                let c = char_at(ui, pos);
                drag_to(text, index, &mut range, &mem, c);
                // 欄の外までドラッグしたら、その方向へスクロールする
                let clip = ui.clip_rect();
                if !clip.contains(pos) {
                    let target = Rect::from_center_size(pos.clamp(rect.min, rect.max), egui::vec2(1.0, row_h));
                    ui.scroll_to_rect(target, None);
                    ui.ctx().request_repaint();
                }
            }
            if range != range_before {
                history(&ctx, id).lock().break_group();
                mem.last_activity = now;
            }
        }

        // 見えている行
        let first = index.line_at_row(((vp.min.y - PAD.y) / row_h).floor().max(0.0) as u64).0;
        let last = (index.line_at_row(((vp.max.y - PAD.y) / row_h).ceil().max(0.0) as u64).0 + 1).min(n_lines);
        let painter = ui.painter_at(ui.clip_rect());
        // 変換中の文字の背景 (本文より下に描くため、先に場所を取っておく)
        let preedit_slot = painter.add(egui::Shape::Noop);
        // 文字の色をずらすための書き換え (同じ所の続けての書き換えは 1 つにまとめる)
        let (color_edits, color_ext) = merge_edits(&edits, &edit_ime);
        let mut geo: Vec<(usize, usize, Arc<egui::Galley>, egui::Pos2)> = Vec::new();
        // 支援技術 (スクリーンリーダーなど) に伝える、見えている行 (先頭の文字位置, 配置, 左上)
        let mut a11y: Vec<(usize, usize, Arc<egui::Galley>, egui::Pos2)> = Vec::new();
        let [s0, s1] = range.sorted();
        let (s0, s1) = (s0.index, s1.index);
        let sel_color = ui.visuals().selection.bg_fill;
        let space_w = char_w * 0.5;
        let caret_char = range.primary.index;
        let caret_line = index.line_of_char(caret_char);
        let mut y = origin.y + index.row_of_line(first) as f32 * row_h;
        for line in first..last {
            let (lb, le) = index.line_bytes(text, line);
            let s = &text[lb..le];
            // 色分けは描く行だけ (位置の計算は色の無い配置で行う。色で文字の幅は変わらない)
            // (この描画で書き換えたときは、書き換える前の本文の位置の色を、書き換えた分だけずらして使う)
            let moved: Vec<(std::ops::Range<usize>, Color32)>;
            let fg: &[(std::ops::Range<usize>, Color32)] = if edits.is_empty() {
                p.fg
            } else {
                let (ob, oe) = (shift_back(&color_edits, lb), shift_back(&color_edits, le));
                let k = p.fg.partition_point(|(r, _)| r.end <= ob);
                moved = p.fg[k..]
                    .iter()
                    .take_while(|(r, _)| r.start <= oe)
                    .map(|(r, c)| (shift_fwd(&color_edits, r.start)..shift_fwd_color_end(&color_edits, &color_ext, r.end), *c))
                    .filter(|(r, _)| r.start < r.end)
                    .collect();
                &moved
            };
            let g = if !fg.is_empty() && fg.partition_point(|(r, _)| r.end <= lb) < fg.len() {
                let mut job = match wrap_w {
                    Some(w) => LayoutJob::simple(s.to_owned(), p.font.clone(), p.text_color, w),
                    None => LayoutJob::simple_singleline(s.to_owned(), p.font.clone(), p.text_color),
                };
                job.sections = color_sections(s, lb, fg, &p.font, p.text_color);
                match wrap_w {
                    Some(_) => ui.fonts(|f| crate::hang_wrapped_lines(f, job, p.markdown)),
                    None => ui.fonts(|f| f.layout_job(job)),
                }
            } else {
                layout(ui, s)
            };
            if index.wraps() {
                index.set_rows(line, g.rows.len().max(1) as u32);
            }
            let lc = index.line_start_char(line);
            let lchars = index.line_chars(line);
            let at = egui::vec2(origin.x, y);
            // 検索の一致
            // この描画で本文を変えたときは、検索の一致 (変える前の本文の位置) を描かない
            // (長い行に一致が多くても重くならないよう、見えている表示の行の範囲の一致だけを扱う)
            // (この描画で書き換えたときは、一致の位置を書き換えた分だけずらす)
            let hl = |k: usize| p.highlights.get(k).map(|&(a, b)| (shift_fwd(&edits, a), shift_fwd_end(&edits, b)));
            // 文字を描いた後に上から重ねる一致の強調 (画面上の範囲, 背景色)
            let mut over: Vec<(Rect, Color32)> = Vec::new();
            if !p.highlights.is_empty() && p.highlights.partition_point(|&(_, e)| e <= shift_back(&edits, lb)) < p.highlights.len() {
                let clip = ui.clip_rect();
                // 見えている表示の行 (行の中の番号, 先頭の文字位置)
                let mut vis: Vec<(usize, usize)> = Vec::new();
                let mut off = 0;
                for (i, row) in g.rows.iter().enumerate() {
                    if y + row.rect.max.y >= clip.min.y && y + row.rect.min.y <= clip.max.y {
                        vis.push((i, off));
                    }
                    off += row.char_count_including_newline();
                }
                if let (Some(&(_, vc0)), Some(&(rl, ol))) = (vis.first(), vis.last()) {
                    let vc1 = ol + g.rows[rl].char_count_excluding_newline();
                    // 見えている文字の範囲のバイト位置
                    let byte_at = |c: usize| s.char_indices().nth(c).map_or(s.len(), |(i, _)| i);
                    let (vb0, vb1) = (lb + byte_at(vc0), lb + byte_at(vc1));
                    let rects = |a: usize, b: usize| -> Vec<Rect> {
                        vis.iter()
                            .filter_map(|&(ri, o)| {
                                let row = &g.rows[ri];
                                let n = row.char_count_excluding_newline();
                                let (x0, x1) = (a.max(o), b.min(o + n));
                                (x0 < x1).then(|| Rect::from_min_max(egui::pos2(row.x_offset(x0 - o), row.rect.min.y), egui::pos2(row.x_offset(x1 - o), row.rect.max.y)))
                            })
                            .collect()
                    };
                    // 文字位置は、見えている範囲の始めから順に数える
                    let (mut cur_b, mut cur_c) = (vb0, vc0);
                    let mut char_of = |b: usize| -> usize {
                        let b = b.clamp(vb0, vb1);
                        if b > cur_b {
                            cur_c += text[cur_b..b].chars().count();
                            cur_b = b;
                        }
                        cur_c
                    };
                    let mut k = p.highlights.partition_point(|&(_, e)| e <= shift_back(&edits, vb0.max(lb)));
                    while let Some((a, b)) = hl(k) {
                        if a > vb1 || a > le {
                            break;
                        }
                        if a >= b {
                            // 書き換えで消えた一致は、まとめて飛ばす (ずらした終わりが `a` までのものは、どれも消えている)
                            k += 1 + p.highlights[k + 1..].partition_point(|&(_, e)| shift_fwd_end(&edits, e) <= a);
                            continue;
                        }
                        let (ca, cb) = (char_of(a), char_of(b));
                        let color = if Some(k) == p.current { p.colors.1 } else { p.colors.0 };
                        // 選択 (変換中なら未確定の文字) の行の中の文字位置
                        let sel = (s0 < s1).then(|| (s0.saturating_sub(lc), s1.saturating_sub(lc)));
                        // 文字の下の背景: 変換中の文字と重なる所には付けない (変換の文節の背景を見せる)
                        let under = if p.composing { minus((ca, cb), sel) } else { vec![(ca, cb)] };
                        let mut rs: Vec<Rect> = under.iter().flat_map(|&(x, y)| rects(x, y)).collect();
                        if b > le && vis.last().is_some_and(|&(ri, _)| ri + 1 == g.rows.len()) {
                            rs.extend(line_rects(&g, 0, 0, Some(space_w)));
                        }
                        for r in rs {
                            let r = r.translate(at);
                            // 横に見えている範囲の外 (折り返さない長い行) は塗らない
                            if r.intersects(clip) {
                                painter.rect_filled(r, 0.0, color);
                            }
                        }
                        // 文字の上から重ねる所: 選択・未確定の文字と重なる所は除く (選択の色の上は元の文字色のまま)
                        for (x, y) in minus((ca, cb), sel) {
                            over.extend(rects(x, y).into_iter().map(|r| (r.translate(at), color)).filter(|(r, _)| r.intersects(clip)));
                        }
                        k += 1;
                    }
                }
            }
            // 選択範囲
            if !p.composing && s0 < s1 && s0 <= lc + lchars && s1 > lc {
                let ca = s0.saturating_sub(lc).min(lchars);
                let cb = (s1 - lc).min(lchars);
                for r in line_rects(&g, ca, cb, (s1 > lc + lchars).then_some(space_w)) {
                    painter.rect_filled(r.translate(at), 0.0, sel_color);
                }
            }
            painter.galley(egui::pos2(origin.x, y), g.clone(), p.text_color);
            crate::paint_matches(&painter, &g, egui::pos2(origin.x, y), &over);
            // 誤りの場所の赤い波線 (行の終わりの改行の位置も、その行のもの)
            if edits.is_empty() && !p.marks.is_empty() {
                let k = p.marks.partition_point(|&c| c < lc);
                for &c in p.marks[k..].iter().take_while(|&&c| c <= lc + lchars) {
                    crate::paint_error_wave(ui, &g, egui::pos2(origin.x, y), c - lc, &p.font);
                }
            }
            if wrap_w.is_none() {
                index.note_width(line, g.rect.width());
            }
            a11y.push((lc, lchars, g.clone(), egui::pos2(origin.x, y)));
            if p.composing {
                geo.push((lc, lchars, g.clone(), egui::pos2(origin.x, y)));
            }
            if line == caret_line {
                let c = CCursor { index: caret_char - lc, prefer_next_row: range.primary.prefer_next_row };
                let r = g.pos_from_ccursor(c);
                caret_rect = Some(Rect::from_min_size(egui::pos2(origin.x + r.min.x, y + r.min.y), egui::vec2(0.0, row_h)));
            }
            visible.push((line, y));
            y += g.rows.len().max(1) as f32 * row_h;
        }
        // (このフレームで書き換えたら、呼び出し側が版を 1 つ上げる。描いたのは書き換えた後の本文)
        mem.a11y_rev = rev + changed as u64;
        mem.a11y_rows = accesskit_rows(ui.ctx(), id, &a11y, ui.clip_rect(), index.total_chars(), range, mem.a11y_rev);
        // 文字位置 `c` の、画面上の 1 文字分の高さの細い矩形 (見えていない行でも求める)
        let char_rect = |ui: &Ui, c: CCursor| -> Rect {
            let line = index.line_of_char(c.index);
            let g = layout(ui, index.line_text(text, line));
            let r = g.pos_from_ccursor(CCursor { index: c.index - index.line_start_char(line), prefer_next_row: c.prefer_next_row });
            let y = origin.y + index.row_of_line(line) as f32 * row_h + r.min.y;
            Rect::from_min_size(egui::pos2(origin.x + r.min.x, y), egui::vec2(0.0, row_h))
        };
        // キャレット (見えていない行にあるときも、スクロールのために位置を求める)
        if caret_rect.is_none() {
            caret_rect = Some(char_rect(ui, range.primary));
        }
        let cr = caret_rect.unwrap();
        let has_focus = ui.memory(|m| m.has_focus(id));
        // 変換中の文字 (egui の TextEdit と同じく、本文に入れて選んだ状態になっている)
        if has_focus && p.composing && s0 < s1 {
            let rects = |(a, b): (usize, usize)| -> Vec<Rect> {
                geo.iter()
                    .filter_map(|(lc, lchars, g, pos)| {
                        let (ca, cb) = (a.max(*lc), b.min(lc + lchars));
                        (ca < cb).then(|| line_rects(g, ca - lc, cb - lc, None).into_iter().map(|r| r.translate(pos.to_vec2())).collect::<Vec<_>>())
                    })
                    .flatten()
                    .collect()
            };
            crate::paint_preedit(ui, &rects, (s0, s1), p.segs, sel_color, preedit_slot, &painter);
            // 候補窓は、変換の対象の文節の先頭に出す
            let start = p
                .segs
                .iter()
                .find(|s| s.kind == crate::ime::Kind::Target)
                .map_or(s0, |s| (s0 + s.range.start).min(s1));
            // 折り返しの境目では、その文字を描く次の表示の行の位置
            ime_at = Some(char_rect(ui, CCursor { index: start, prefer_next_row: true }).expand2(egui::vec2(0.5, 0.0)));
        }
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
        // 検索の直後に編集・移動したときは、一致の先頭より今のキャレットを優先する。
        if let Some(c) = p.scroll_to_char.filter(|_| !changed && !follow) {
            let r = char_rect(ui, CCursor { index: c.min(index.total_chars()), prefer_next_row: true }).expand2(egui::vec2(0.5, 0.0));
            ui.scroll_to_rect(r, Some(egui::Align::Center));
            // 折り返しの行数の見積もりが、飛んだ先の付近を描いて直ると位置がずれるので、
            // 後の描画で位置を確かめ直す (この描画で求めた画面上の y を覚えておく)
            mem.jump = (wrap_w.is_some()).then_some((c, r.min.y - rect.min.y, JUMP_RECHECKS));
            ui.ctx().request_repaint();
        } else if follow || changed {
            mem.jump = None;
            if follow {
                ui.scroll_to_rect(cr.expand2(egui::vec2(char_w, 0.0)), None);
            }
        } else if let Some((c, y0, left)) = mem.jump {
            let r = char_rect(ui, CCursor { index: c.min(index.total_chars()), prefer_next_row: true }).expand2(egui::vec2(0.5, 0.0));
            let y = r.min.y - rect.min.y;
            // 利用者がスクロールした・見積もりが直って位置が定まり、目的の行が見えている: 終わり
            let user_scrolled = ui.input(|i| i.raw_scroll_delta != egui::Vec2::ZERO);
            let moved = (y - y0).abs() > 0.5;
            let shown = y >= vp.min.y && y + row_h <= vp.max.y;
            if user_scrolled || left == 0 || (!moved && shown) {
                mem.jump = None;
            } else {
                if moved {
                    // 見積もりが実測で直った: 置き直して、もう一度確かめる
                    ui.scroll_to_rect(r, Some(egui::Align::Center));
                }
                ui.ctx().request_repaint();
                mem.jump = Some((c, y, left - 1));
            }
        }
        resp
    });
    let has_focus = ctx.memory(|m| m.has_focus(id));
    if has_focus {
        if let Some(cr) = caret_rect {
            // IME の候補窓の位置 (IME を使えるようにするためにも出す)。egui-winit は `rect` の左上を
            // 候補窓の位置、`rect` 全体を避ける範囲にするので、欄全体ではなく文字の所の細い矩形にする
            // (欄全体を渡すと、候補窓が欄の外に出る)。横に隠れているときは、見えている端に寄せる
            let transform = ctx.memory(|m| m.layer_transforms.get(&ui.layer_id()).copied()).unwrap_or_default();
            let caret = Rect::from_min_size(cr.min, egui::vec2(1.0, cr.height()));
            let at = ime_at.unwrap_or(caret);
            // 縦・横にスクロールして隠れているときは、欄の見えている端に寄せる
            let (x, y) = if view_rect.is_positive() {
                (
                    at.min.x.clamp(view_rect.min.x, view_rect.max.x),
                    at.min.y.clamp(view_rect.min.y, (view_rect.max.y - at.height()).max(view_rect.min.y)),
                )
            } else {
                (at.min.x, at.min.y)
            };
            let at = Rect::from_min_size(egui::pos2(x, y), at.size());
            ctx.output_mut(|o| {
                o.ime = Some(egui::output::IMEOutput {
                    rect: transform * at.expand2(egui::vec2(0.0, crate::IME_AREA_GAP)),
                    cursor_rect: transform * caret,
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
    Output {
        history_mismatch,
        changed,
        cursor: Some(range),
        visible,
        off: out.state.offset.y,
        view_h: out.inner_rect.height(),
        content_h: out.content_size.y,
        row_h,
        top: PAD.y,
    }
}

/// ドラッグで文字位置 `c` まで選択を広げる (ダブル・トリプルクリックから始めたら、単語・行の単位で)
fn drag_to(text: &str, index: &LineIndex, range: &mut CCursorRange, mem: &Mem, cur: CCursor) {
    let c = cur.index;
    *range = match mem.drag_unit {
        Some((base, unit)) => {
            // 外から本文を変えられていても、本文の長さを超えないように
            let n = index.total_chars();
            let [ba, bb] = base.sorted();
            let (ba, bb) = (CCursor::new(ba.index.min(n)), CCursor::new(bb.index.min(n)));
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
        None => CCursorRange::two(range.secondary, cur),
    };
}

/// ダブルクリックとみなす、押す間の長さ (秒。egui と同じ)
const MULTI_CLICK_SECS: f64 = 0.3;

/// 本文の文字位置 `c` を左ボタンで押した: 続けて押した回数で、キャレット・単語・行を選ぶ
#[allow(clippy::too_many_arguments)]
fn press_at(text: &str, index: &LineIndex, range: &mut CCursorRange, mem: &mut Mem, cur: CCursor, pos: egui::Pos2, shift: bool, now: f64) {
    let c = cur.index;
    let count = match mem.last_press {
        Some((t, p, n)) if !shift && n < 3 && now - t <= MULTI_CLICK_SECS && p.distance(pos) < 6.0 => n + 1,
        _ => 1,
    };
    mem.last_press = Some((now, pos, count));
    mem.pref_x = None;
    match count {
        1 => {
            *range = if shift { CCursorRange::two(range.secondary, cur) } else { CCursorRange::one(cur) };
            mem.drag_unit = None;
        }
        2 => {
            let (a, b) = word_at(text, index, c);
            *range = CCursorRange::two(CCursor::new(a), CCursor::new(b));
            mem.drag_unit = Some((*range, DragUnit::Word));
        }
        _ => {
            let line = index.line_of_char(c);
            let a = index.line_start_char(line);
            let b = (a + index.line_chars(line) + 1).min(index.total_chars());
            *range = CCursorRange::two(CCursor::new(a), CCursor::new(b));
            mem.drag_unit = Some((*range, DragUnit::Line));
        }
    }
}

fn line_before_key(id: Id) -> Id {
    id.with("line_before")
}

/// この描画の最初の書き換えは、行を選んで置き換えるもの (リストの階層の変更など)。取り消したときに、
/// 選んだ行ではなく、元のキャレット `before` へ戻す
pub fn set_line_before(ctx: &egui::Context, id: Id, before: CCursorRange) {
    ctx.data_mut(|d| d.insert_temp(line_before_key(id), before));
}

/// 閉じた文書の編集欄の状態を、egui の記憶から取り除く
pub fn forget(ctx: &egui::Context, id: Id) {
    ctx.data_mut(|d| {
        d.remove::<Mem>(id.with("srcedit"));
        d.remove::<Arc<egui::mutex::Mutex<History>>>(id.with("srcedit_hist"));
    });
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
    /// 編集欄の id (支援技術からの要求の宛先を見分ける)
    id: Id,
    /// このフレームの始めの本文の版
    rev: u64,
    text: &'a mut String,
    index: &'a mut LineIndex,
    hist: &'a mut History,
    mem: &'a mut Mem,
    range: &'a mut CCursorRange,
    now: f64,
    changed: bool,
    follow: bool,
    /// この描画で本文に加えた書き換え (バイト位置, 消したバイト数, 入れたバイト数)。色分けや検索の一致は
    /// 書き換える前の本文の位置なので、描くときにこれで位置をずらす (色が 1 描画だけ消えてちらつかないよう)
    edits: Vec<(usize, usize, usize)>,
    /// `edits` のそれぞれが IME の変換 (変換中の文字の出し入れ・確定) の書き換えか
    edit_ime: Vec<bool>,
    /// 次の置き換えが行の置き換え (`set_line_before`) なら、その前のキャレット
    line_before: Option<CCursorRange>,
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
        // 変換中の文字が本文に入ったままなら、先に履歴へ入れる
        self.flush_ime();
        if let Some(before) = self.line_before.take() {
            // 行の置き換え: 選んである行ではなく、元のキャレットへ戻る 1 段にする (前後の入力とまとめない)
            let (ba, bb) = (self.index.char_to_byte(self.text, a), self.index.char_to_byte(self.text, b));
            let removed = self.text[ba..bb].to_owned();
            self.replace_ex(a, b, ins, EditKind::Other, Rec::Orig(removed, before));
            self.hist.break_group();
            return;
        }
        self.replace_ex(a, b, ins, kind, Rec::Normal);
    }

    /// 本文に入ったままの変換中の文字を、確定した書き換えとして履歴へ入れる (置き換えた元の文字 → 変換中の文字)
    fn flush_ime(&mut self) {
        if let Some(o) = self.mem.ime_orig.take() {
            o.record(self.hist, *self.range, self.now);
            self.mem.ime = None;
            self.mem.ime_preedit = false;
        }
    }

    /// `replace` の本体。`rec` で履歴への入れ方を選ぶ
    fn replace_ex(&mut self, a: usize, b: usize, ins: &str, kind: EditKind, rec: Rec) {
        if a == b && ins.is_empty() {
            return;
        }
        let (ba, bb) = (self.index.char_to_byte(self.text, a), self.index.char_to_byte(self.text, b));
        let removed = self.text[ba..bb].to_owned();
        self.text.replace_range(ba..bb, ins);
        self.index.apply_edit(self.text, ba, &removed, ins);
        self.edits.push((ba, removed.len(), ins.len()));
        self.edit_ime.push(kind == EditKind::Ime);
        let caret = a + ins.chars().count();
        // 前の描画で支援技術に伝えた行の位置は、もう本文と合わない (同じ描画の後ろの選択の要求は捨てる)
        self.mem.a11y_rows.clear();
        // 本文が変わったら、ドラッグを終わりにする (ダブル・トリプルクリックの基準も、変える前の範囲なので捨てる)
        self.mem.drag_unit = None;
        self.mem.pressing = false;
        self.mem.dragging = false;
        let before = *self.range;
        *self.range = CCursorRange::one(CCursor::new(caret));
        match rec {
            Rec::Normal => self.hist.record(Edit { at: ba, removed, inserted: ins.to_owned() }, before, *self.range, kind, self.now),
            // 変換中の文字の出し入れは、履歴に入れない
            Rec::Skip => {}
            // 確定: 変換を始める前の文字 → 確定の文字、を 1 段に
            Rec::Orig(orig_removed, orig_before) => {
                self.hist.break_group();
                self.hist.record(Edit { at: ba, removed: orig_removed, inserted: ins.to_owned() }, orig_before, *self.range, kind, self.now);
            }
        }
        self.changed = true;
        self.follow = true;
        self.mem.pref_x = None;
        self.mem.last_activity = self.now;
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
        self.move_to_cursor(CCursor::new(c), extend);
    }

    /// キャレットを動かす (折り返しの境目で、どちらの表示の行に置くかも指定する)
    fn move_to_cursor(&mut self, c: CCursor, extend: bool) {
        let c = CCursor { index: c.index.min(self.total()), prefer_next_row: c.prefer_next_row };
        *self.range = if extend { CCursorRange::two(self.range.secondary, c) } else { CCursorRange::one(c) };
        self.follow = true;
        self.hist.break_group();
        self.mem.last_activity = self.now;
    }

    /// 行 `line` を配置する (折り返すときは、測った表示の行数を表に記す)
    fn galley(&mut self, ui: &Ui, layout: &dyn Fn(&Ui, &str) -> Arc<egui::Galley>, line: usize) -> Arc<egui::Galley> {
        let g = layout(ui, self.index.line_text(self.text, line));
        if self.index.wraps() {
            self.index.set_rows(line, g.rows.len().max(1) as u32);
        }
        g
    }

    /// キャレットのある行・その配置・行の中のキャレット
    fn caret_in_line(&mut self, ui: &Ui, layout: &dyn Fn(&Ui, &str) -> Arc<egui::Galley>) -> (usize, Arc<egui::Galley>, CCursor) {
        let cur = self.range.primary;
        let line = self.index.line_of_char(cur.index);
        let g = self.galley(ui, layout, line);
        (line, g, CCursor { index: cur.index - self.index.line_start_char(line), prefer_next_row: cur.prefer_next_row })
    }

    /// 上下に `delta` 表示の行動く (横の位置を保つ)。折り返すときは、折り返した行も 1 行と数える。
    /// 通る行は配置して測った行数で数える (見積もりの行数で行き先を決めない)
    fn vertical(&mut self, ui: &Ui, layout: &dyn Fn(&Ui, &str) -> Arc<egui::Galley>, delta: isize, extend: bool) {
        let (start, mut g, c) = self.caret_in_line(ui, layout);
        let x = self.mem.pref_x.unwrap_or_else(|| g.pos_from_ccursor(c).min.x);
        let mut line = start;
        let mut r = g.from_ccursor(c).rcursor.row as i64 + delta as i64;
        let last = self.index.lines() - 1;
        loop {
            let n = g.rows.len().max(1) as i64;
            if r < 0 {
                if line == 0 {
                    // 上の端: 動き始めた行が端なら文頭へ。ほかの行からなら、端の行で横の位置を保つ
                    if line == start {
                        self.move_to(0, extend);
                        self.mem.pref_x = Some(x);
                        return;
                    }
                    r = 0;
                    break;
                }
                line -= 1;
                g = self.galley(ui, layout, line);
                r += g.rows.len().max(1) as i64;
            } else if r >= n {
                if line == last {
                    if line == start {
                        self.move_to(self.total(), extend);
                        self.mem.pref_x = Some(x);
                        return;
                    }
                    r = n - 1;
                    break;
                }
                r -= n;
                line += 1;
                g = self.galley(ui, layout, line);
            } else {
                break;
            }
        }
        let y = g.rows.get(r as usize).map_or(0.0, |row| row.rect.center().y);
        let cur = g.cursor_from_pos(egui::vec2(x, y)).ccursor;
        let lc = self.index.line_start_char(line);
        let index = lc + cur.index.min(self.index.line_chars(line));
        self.move_to_cursor(CCursor { index, prefer_next_row: cur.prefer_next_row }, extend);
        self.mem.pref_x = Some(x);
    }

    fn event(&mut self, ui: &Ui, e: &Event, layout: &dyn Fn(&Ui, &str) -> Arc<egui::Galley>, row_h: f32) {
        let [sa, sb] = self.range.sorted();
        let (sa, sb) = (sa.index, sb.index);
        match e {
            // 支援技術から選択を動かす要求 (前の描画で伝えた表示の行の中の位置を、本文の文字位置に戻す)
            Event::AccessKitActionRequest(egui::accesskit::ActionRequest {
                action: egui::accesskit::Action::SetTextSelection,
                target,
                data: Some(egui::accesskit::ActionData::SetTextSelection(sel)),
            }) if target.0 == self.id.value() => {
                // 表示の行の終わりを指したら、その表示の行の終わりに置く (次の表示の行の始めではなく)
                // (伝えたときと本文の版が違うか、表示の行の長さを超える位置なら捨てる)
                let pos = |p: &egui::accesskit::TextPosition| {
                    if self.mem.a11y_rev != self.rev {
                        return None;
                    }
                    let &(_, start, n) = self.mem.a11y_rows.iter().find(|(id, ..)| *id == p.node.0)?;
                    if p.character_index > n {
                        return None;
                    }
                    Some(CCursor { index: (start + p.character_index).min(self.total()), prefer_next_row: p.character_index == 0 })
                };
                if let (Some(f), Some(a)) = (pos(&sel.focus), pos(&sel.anchor)) {
                    *self.range = CCursorRange::two(a, f);
                    self.mem.pref_x = None;
                    self.follow = true;
                    self.hist.break_group();
                    self.mem.last_activity = self.now;
                }
            }
            // 押した所から離れて放した (ドラッグ): 続けて押した回数の数えを切る
            // (移動と放すのが同じ描画に届いて、欄の方でドラッグと分からないときのため)
            // 押している間の動きと放す: 押した所から離れたらドラッグとして、届いた順に選択を広げる
            // (放した後の動きや、放した後に届いた入力より先に、放した位置まで選んでおく)
            Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: false, .. } if self.mem.pressing => {
                self.drag_event(ui, *pos, layout, row_h);
                self.mem.pressing = false;
                self.mem.dragging = false;
            }
            Event::PointerMoved(pos) if self.mem.pressing => {
                self.drag_event(ui, *pos, layout, row_h);
            }
            // 本文を左ボタンで押した: 同じ描画の後ろの入力が押した所へ入るよう、ここでキャレットを動かす
            // (位置は前の描画の配置で求める。クリックの細かい処理 (ダブルクリックなど) は、後で欄が行う)
            Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: true, modifiers } => {
                // 上に重なったメニューなど、ほかの層を押したときは動かさない。スクロールバーの所も除く
                // (浮かぶスクロールバーは場所を取らないので、太さと余白の分を除く)
                let sc = ui.spacing().scroll;
                let bar = sc.bar_width.max(sc.floating_width) + sc.bar_inner_margin + sc.bar_outer_margin;
                let on_text = |v: &Rect, bars: [bool; 2]| {
                    let cut = egui::vec2(if bars[0] { bar } else { 0.0 }, if bars[1] { bar } else { 0.0 });
                    Rect::from_min_max(v.min, v.max - cut).contains(*pos) && ui.ctx().layer_id_at(*pos) == Some(ui.layer_id())
                };
                if let Some(c) = self.mem.last_area.filter(|(_, v, bars)| on_text(v, *bars)).and_then(|_| self.char_at_prev(ui, *pos, layout, row_h)) {
                    press_at(self.text, self.index, self.range, self.mem, c, *pos, modifiers.shift, self.now);
                    self.mem.pressed_in_stream = true;
                    self.mem.pressing = true;
                    self.mem.dragging = false;
                    self.hist.break_group();
                }
            }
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
                        self.hist.break_group();
                    }
                    // 行の終わりまで消す・行の始めまで消す (egui の TextEdit と同じ。選択があれば選択の端から。
                    // 行の終わり・始めにいれば、改行を 1 つ消す)
                    Key::K | Key::U if m.ctrl && !m.shift && !m.alt => {
                        let [a, b] = self.range.sorted();
                        let (a, b) = (a.index, b.index);
                        let (from, to) = if *key == Key::K {
                            let l = self.index.line_of_char(b);
                            (a, self.index.line_start_char(l) + self.index.line_chars(l))
                        } else {
                            (self.index.line_start_char(self.index.line_of_char(a)), b)
                        };
                        if from < to {
                            self.replace(from, to, "", EditKind::Other);
                        } else if *key == Key::K {
                            self.delete_selection_or(|s, c| (c, s.next_char(c)), EditKind::Other);
                        } else {
                            self.delete_selection_or(|s, c| (s.prev_char(c), c), EditKind::Other);
                        }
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
                        if !extend && sa != sb {
                            // 選択を畳む: 端の位置 (表示の行も) をそのまま使う
                            self.move_to_cursor(self.range.sorted()[0], false);
                        } else {
                            let c = if word { self.prev_word(self.range.primary.index) } else { self.prev_char(self.range.primary.index) };
                            // 折り返しの境目に着いたら、次の表示の行の始めに置く
                            self.move_to_cursor(CCursor { index: c, prefer_next_row: true }, extend);
                        }
                    }
                    Key::ArrowRight => {
                        self.mem.pref_x = None;
                        if !extend && sa != sb {
                            self.move_to_cursor(self.range.sorted()[1], false);
                        } else {
                            let c = if word { self.next_word(self.range.primary.index) } else { self.next_char(self.range.primary.index) };
                            self.move_to_cursor(CCursor { index: c, prefer_next_row: true }, extend);
                        }
                    }
                    Key::ArrowUp => self.vertical(ui, layout, -1, extend),
                    Key::ArrowDown => self.vertical(ui, layout, 1, extend),
                    Key::PageUp | Key::PageDown => {
                        let rows = ((self.mem.view_h / row_h).floor() as isize - 1).max(1);
                        self.vertical(ui, layout, if *key == Key::PageUp { -rows } else { rows }, extend);
                    }
                    Key::Home | Key::End if m.command => {
                        self.mem.pref_x = None;
                        self.move_to(if *key == Key::Home { 0 } else { self.total() }, extend);
                    }
                    // 表示の行の始め・終わり (折り返さないときは行の始め・終わり)
                    Key::Home | Key::End => {
                        self.mem.pref_x = None;
                        let (line, g, c) = self.caret_in_line(ui, layout);
                        let cur = g.from_ccursor(c);
                        let to = if *key == Key::Home { g.cursor_begin_of_row(&cur) } else { g.cursor_end_of_row(&cur) }.ccursor;
                        let lc = self.index.line_start_char(line);
                        let index = lc + to.index.min(self.index.line_chars(line));
                        self.move_to_cursor(CCursor { index, prefer_next_row: to.prefer_next_row }, extend);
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
            // やり直したときも、同じ位置に戻す
            self.hist.set_last_after(*self.range);
        }
    }

    /// 前の描画の配置で、画面上の位置の文字位置を求める (配置が無ければ `None`)
    fn char_at_prev(&self, ui: &Ui, pos: egui::Pos2, layout: &dyn Fn(&Ui, &str) -> Arc<egui::Galley>, row_h: f32) -> Option<CCursor> {
        let (origin, _, _) = self.mem.last_area?;
        Some(cursor_at(ui, self.text, self.index, layout, origin, row_h, pos))
    }

    /// 左ボタンを押している間の動き・放した位置。押した所から離れたらドラッグとして選択を広げる
    fn drag_event(&mut self, ui: &Ui, pos: egui::Pos2, layout: &dyn Fn(&Ui, &str) -> Arc<egui::Galley>, row_h: f32) {
        if !self.mem.dragging {
            if !self.mem.last_press.is_some_and(|(_, p, _)| p.distance(pos) < 6.0) {
                self.mem.dragging = true;
                // 続けて押した回数の数えを切る (行って戻ってから放しても、次の押下をダブルクリックにしない)
                self.mem.last_press = None;
            } else {
                return;
            }
        }
        if let Some(c) = self.char_at_prev(ui, pos, layout, row_h) {
            drag_to(self.text, self.index, self.range, self.mem, c);
            self.follow = true;
        }
    }

    /// 取り消し (`redo` ならやり直し)
    fn undo(&mut self, redo: bool) {
        self.flush_ime();
        // 行の表は、書き換えた所だけ直す (ほかの行の、描いて測った表示の行数を保つ)
        let index = &mut *self.index;
        let edits = &mut self.edits;
        let edit_ime = &mut self.edit_ime;
        let apply = |t: &str, at: usize, removed: &str, ins: &str| {
            edits.push((at, removed.len(), ins.len()));
            edit_ime.push(false);
            index.apply_edit(t, at, removed, ins)
        };
        let res = if redo { self.hist.redo_with(self.text, apply) } else { self.hist.undo_with(self.text, apply) };
        if let Some(r) = res {
            self.mem.a11y_rows.clear();
            self.mem.drag_unit = None;
            self.mem.pressing = false;
            self.mem.dragging = false;
            let n = self.index.total_chars();
            let c = |c: CCursor| CCursor { index: c.index.min(n), prefer_next_row: c.prefer_next_row };
            *self.range = CCursorRange::two(c(r.secondary), c(r.primary));
            self.changed = true;
            self.follow = true;
        }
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
                // 選択が変換中の文字から動いていたら、その変換は終えて本文に残す
                let [a, b] = self.range.sorted();
                if self.mem.ime_orig.as_ref().is_some_and(|o| a.index != o.start || b.index != o.start + o.pre.chars().count()) {
                    self.flush_ime();
                }
                let [a, b] = self.range.sorted();
                let start = a.index;
                if s.is_empty() {
                    // 空の変換中の文字は、取り消しか確定の直前: 変換前の文字と選択に戻す。
                    // 確定なら、続く Commit が (戻した選択を) 確定の文字に置き換え、変換前からの 1 段になる。
                    // 取り消しなら、本文も履歴 (取り消し・やり直し) も変換の前のまま
                    if let Some(o) = self.mem.ime_orig.take() {
                        self.replace_ex(a.index, b.index, &o.removed, EditKind::Ime, Rec::Skip);
                        let n = self.total();
                        let c = |c: CCursor| CCursor { index: c.index.min(n), prefer_next_row: c.prefer_next_row };
                        *self.range = CCursorRange::two(c(o.range.secondary), c(o.range.primary));
                    }
                    // 変換中の印を外す (矢印などを編集に使えるように)
                    self.mem.ime = None;
                    self.mem.ime_preedit = false;
                    return;
                }
                let mut o = self.mem.ime_orig.take().unwrap_or_else(|| {
                    let (ba, bb) = (self.index.char_to_byte(self.text, a.index), self.index.char_to_byte(self.text, b.index));
                    ImeOrig { rev: self.rev, at: ba, start, removed: self.text[ba..bb].to_owned(), range: *self.range, pre: String::new() }
                });
                // 変換中の文字の出し入れは履歴に入れない (確定したときに、変換前からの 1 段として入れる)
                self.replace_ex(a.index, b.index, s, EditKind::Ime, Rec::Skip);
                let end = start + s.chars().count();
                *self.range = CCursorRange::two(CCursor::new(start), CCursor::new(end));
                o.pre = s.clone();
                o.rev = self.rev + 1;
                self.mem.ime_orig = Some(o);
                self.mem.ime = Some(start);
                self.mem.ime_preedit = true;
            }
            ImeEvent::Commit(s) => {
                if s == "\n" || s == "\r" {
                    return;
                }
                // 変換の途中で選択が動いていなければ、変換中の文字 (選んである) を確定の文字に置き換える
                let started = self.mem.ime.take();
                self.mem.ime_preedit = false;
                let orig = self.mem.ime_orig.take();
                let start = self.range.sorted()[0].index;
                if !s.is_empty() && started.is_none_or(|a| a == start) {
                    match orig {
                        // 変換中の文字が本文に入ったまま: 変換前の文字 → 確定の文字、を 1 段に
                        Some(o) => {
                            let [a, b] = self.range.sorted();
                            self.replace_ex(a.index, b.index, s, EditKind::Ime, Rec::Orig(o.removed, o.range));
                        }
                        None => self.insert(s, EditKind::Ime),
                    }
                    self.hist.break_group();
                } else {
                    if let Some(o) = orig {
                        o.record(self.hist, *self.range, self.now);
                    }
                    let c = self.range.primary.index;
                    *self.range = CCursorRange::one(CCursor::new(c));
                }
            }
            ImeEvent::Disabled => {
                // 変換中の文字が本文に入ったまま (固まった状態を戻すときなど): 文字は残し、
                // 選択を末尾へ畳んで履歴を区切る (続く入力が、未確定の文字を置き換えないように)
                if self.mem.ime_orig.is_some() {
                    let [_, end] = self.range.sorted();
                    *self.range = CCursorRange::one(end);
                    self.flush_ime();
                    self.hist.break_group();
                }
                self.mem.ime = None;
                self.mem.ime_preedit = false;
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
        assert_eq!(idx.max_line_bytes, fresh.max_line_bytes);
        // 改行・空白を除いた文字数は、足し引きした値が全体を数えた値と同じ
        let non_blank = text.chars().filter(|c| !c.is_whitespace()).count();
        assert_eq!(idx.non_blank, Some(non_blank), "non_blank for {text:?}");
    }

    /// 全体を数えた文字数を渡した表 (足し引きを始める表)
    fn counted(text: &str) -> LineIndex {
        let mut idx = LineIndex::build(text);
        idx.set_non_blank(text.chars().filter(|c| !c.is_whitespace()).count());
        idx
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
            // 空白・全角の空白・タブを入れる・消す・空白でない文字と入れ替える
            ("a b\tc", 1, 2, "\u{3000}"),
            ("a\u{3000}b", 1, 4, "x y"),
            ("東京\u{3000}都\n", 0, 12, "大阪"),
            ("  \n\t", 0, 4, ""),
            ("abc", 1, 2, " \r\n "),
        ];
        for &(t, a, b, ins) in cases {
            let mut text = t.to_owned();
            let mut idx = counted(&text);
            let removed = text[a..b].to_owned();
            text.replace_range(a..b, ins);
            idx.apply_edit(&text, a, &removed, ins);
            check(&text, &idx);
        }
    }

    fn r(a: usize) -> CCursorRange {
        CCursorRange::one(CCursor::new(a))
    }

    #[test]
    fn diff_span_respects_char_boundaries() {
        assert_eq!(diff_span("abc", "abc"), (3, 3, 3));
        assert_eq!(diff_span("abc", "aXc"), (1, 2, 2));
        assert_eq!(diff_span("aaa", "aaaa"), (3, 3, 4));
        assert_eq!(diff_span("あい", "あう"), (3, 6, 6), "共通の先頭のバイトがあっても文字の途中で切らない");
        assert_eq!(diff_span("いあ", "うあ"), (0, 3, 3));
        assert_eq!(diff_span("", "x"), (0, 0, 1));
    }

    #[test]
    fn regression_history_rejects_mismatched_group() {
        let mut h = History::default();
        for (at, a, b) in [(0, "a", "A"), (1, "b", "B")] {
            h.record(Edit { at, removed: a.into(), inserted: b.into() }, r(at), r(at + 1), EditKind::Typing, 0.0);
        }
        for bad in ["あ", "XB"] {
            let mut t = bad.to_owned();
            assert!(h.undo(&mut t).is_none());
            assert_eq!(t, bad);
        }
        let mut t = "AB".to_owned();
        assert!(h.undo(&mut t).is_some());
        for bad in ["あ", "ax"] {
            let mut t = bad.to_owned();
            assert!(h.redo(&mut t).is_none());
            assert_eq!(t, bad);
        }
        assert!(h.redo(&mut t).is_some());
        assert_eq!(t, "AB");
    }

    #[test]
    fn history_merges_typing_and_undoes() {
        let mut h = History::default();
        let mut t = String::from("ab");
        // 打つ 2 文字 (続けて) → 1 段
        t.insert(1, 'X');
        h.record(Edit { at: 1, removed: String::new(), inserted: "X".into() }, r(1), r(2), EditKind::Typing, 0.0);
        t.insert(2, 'Y');
        h.record(Edit { at: 2, removed: String::new(), inserted: "Y".into() }, r(2), r(3), EditKind::Typing, 0.5);
        // 貼り付けは別の段
        t.push_str("ZZ");
        h.record(Edit { at: 4, removed: String::new(), inserted: "ZZ".into() }, r(4), r(6), EditKind::Other, 0.6);
        assert_eq!(t, "aXYbZZ");
        assert_eq!(h.undo(&mut t).map(|r| r.primary.index), Some(4));
        assert_eq!(t, "aXYb");
        assert_eq!(h.undo(&mut t).map(|r| r.primary.index), Some(1));
        assert_eq!(t, "ab");
        assert!(h.undo(&mut t).is_none());
        assert_eq!(h.redo(&mut t).map(|r| r.primary.index), Some(3));
        assert_eq!(t, "aXYb");
        // 新しい編集でやり直しは消える
        h.record_replace("aXYb", "aXYbQ", r(4), r(5), false, 5.0);
        t.push('Q');
        assert!(h.redo(&mut t).is_none());
        assert_eq!(h.undo(&mut t).map(|r| r.primary.index), Some(4));
        assert_eq!(t, "aXYb");
    }

    /// 取り消し・やり直しで行の表を差分で直しても、作り直した表と同じ。描いて測った数はほかの行で残る
    #[test]
    fn undo_keeps_index_in_sync() {
        let mut h = History::default();
        let mut t = String::from("aa\nbb\ncc");
        let mut idx = counted(&t);
        idx.set_wrap(Some((50.0, 10.0)));
        idx.set_rows(0, 7);
        for (i, (at, rem, ins)) in [(4usize, "", "X\nY"), (0, "aa\n", ""), (2, "", "あ\u{3000}い\n"), (0, "b", " \t")].into_iter().enumerate() {
            t.replace_range(at..at + rem.len(), ins);
            idx.apply_edit(&t, at, rem, ins);
            h.record(Edit { at, removed: rem.into(), inserted: ins.into() }, r(0), r(0), EditKind::Other, i as f64);
        }
        let apply = |idx: &mut LineIndex, t: &str, at: usize, rem: &str, ins: &str| idx.apply_edit(t, at, rem, ins);
        while h.undo_with(&mut t, |tt, at, rem, ins| apply(&mut idx, tt, at, rem, ins)).is_some() {
            check(&t, &idx);
        }
        assert_eq!(t, "aa\nbb\ncc");
        while h.redo_with(&mut t, |tt, at, rem, ins| apply(&mut idx, tt, at, rem, ins)).is_some() {
            check(&t, &idx);
        }
        assert_eq!(idx.total_rows() as usize, (0..idx.lines()).map(|l| idx.rows_of(l) as usize).sum::<usize>());
    }

    /// 続けて打った文字・Backspace・Delete は 1 つの書き換えにまとまり、取り消しで元に戻る
    #[test]
    fn history_merges_runs_into_one_edit() {
        let mut h = History::default();
        let mut t = String::from("0123456789");
        let mut step = |h: &mut History, t: &mut String, at: usize, rem: usize, ins: &str, kind: EditKind, now: f64| {
            let removed = t[at..at + rem].to_owned();
            t.replace_range(at..at + rem, ins);
            h.record(Edit { at, removed, inserted: ins.into() }, r(0), r(0), kind, now);
        };
        for (i, c) in ["a", "b", "c"].iter().enumerate() {
            step(&mut h, &mut t, 2 + i, 0, c, EditKind::Typing, i as f64 * 0.1);
        }
        assert_eq!(h.undo.back().unwrap().edits.len(), 1);
        h.break_group();
        for i in 0..3 {
            step(&mut h, &mut t, 9 - i, 1, "", EditKind::Delete, 1.0 + i as f64 * 0.1); // Backspace
        }
        assert_eq!(h.undo.back().unwrap().edits.len(), 1);
        h.break_group();
        for i in 0..2 {
            step(&mut h, &mut t, 0, 1, "", EditKind::Delete, 2.0 + i as f64 * 0.1); // Delete
        }
        assert_eq!(h.undo.back().unwrap().edits.len(), 1);
        assert_eq!(t, "abc23789");
        let last = t.clone();
        while h.undo(&mut t).is_some() {}
        assert_eq!(t, "0123456789");
        while h.redo(&mut t).is_some() {}
        assert_eq!(t, last);
    }

    #[test]
    fn history_drops_oldest_over_budget() {
        let mut h = History::default();
        let big = "x".repeat(HISTORY_BUDGET / 2 + 1);
        let mut t = String::new();
        for i in 0..3 {
            let at = t.len();
            t.push_str(&big);
            h.record(Edit { at, removed: String::new(), inserted: big.clone() }, r(0), r(0), EditKind::Other, i as f64);
        }
        assert_eq!(h.undo.len(), 1, "上限を超えた古い段は捨てる");
        assert!(h.undo(&mut t).is_some());
        assert_eq!(t.len(), big.len() * 2);
        assert!(h.undo(&mut t).is_none());
    }

    /// 折り返しの表示の行数の表: 編集に合わせて直した表が、作り直した表と同じ。位置と行の行き来が合う
    #[test]
    fn row_table_follows_edits() {
        let wrap = Some((50.0, 10.0)); // 1 行に 5 文字分
        let mut text = String::from("abc\nabcdefghijkl\n\nあいうえおかき\nx");
        let mut idx = LineIndex::build(&text);
        idx.set_wrap(wrap);
        let edits: &[(usize, usize, &str)] = &[(0, 0, "0123456789"), (5, 20, "\n\nzz"), (3, 3, "あいうえお\nかきくけこさしすせそ"), (0, 4, ""), (2, 2, "\n")];
        for &(a, b, ins) in edits {
            let (a, b) = (a.min(text.len()), b.min(text.len()));
            let (a, b) = (
                (0..=a).rev().find(|&i| text.is_char_boundary(i)).unwrap(),
                (b..=text.len()).find(|&i| text.is_char_boundary(i)).unwrap(),
            );
            let removed = text[a..b].to_owned();
            text.replace_range(a..b, ins);
            idx.apply_edit(&text, a, &removed, ins);
            let mut fresh = LineIndex::build(&text);
            fresh.set_wrap(wrap);
            let rows: Vec<u32> = (0..idx.lines()).map(|l| idx.rows_of(l)).collect();
            let want: Vec<u32> = (0..fresh.lines()).map(|l| fresh.rows_of(l)).collect();
            assert_eq!(rows, want, "{text:?}");
            assert_eq!(idx.total_rows(), fresh.total_rows());
            for l in 0..idx.lines() {
                let r0 = idx.row_of_line(l);
                assert_eq!(idx.line_at_row(r0), (l, 0));
                assert_eq!(idx.line_at_row(r0 + idx.rows_of(l) as u64 - 1).0, l);
            }
        }
        // 測った数を記すと、合計と位置が変わる
        let before = idx.total_rows();
        idx.set_rows(0, idx.rows_of(0) + 2);
        assert_eq!(idx.total_rows(), before + 2);
        assert_eq!(idx.row_of_line(1), idx.rows_of(0) as u64);
        // 折り返さないなら 1 行 1 行
        idx.set_wrap(None);
        assert_eq!(idx.total_rows(), idx.lines() as u64);
        assert_eq!(idx.line_at_row(1), (1, 0));
    }

    /// 書き換えた行の範囲 (改行で分けた前後の両方) を覚え、続けた書き換えでは範囲を広げる
    #[test]
    fn row_table_dirty_range() {
        let mut t = String::from("aaaa\nbbbb\ncccc\ndddd");
        let mut idx = LineIndex::build(&t);
        idx.set_wrap(Some((50.0, 10.0)));
        let mut edit = |idx: &mut LineIndex, t: &mut String, at: usize, rem: usize, ins: &str| {
            let removed = t[at..at + rem].to_owned();
            t.replace_range(at..at + rem, ins);
            idx.apply_edit(t, at, &removed, ins);
        };
        edit(&mut idx, &mut t, 7, 0, "\n"); // 行 1 を分ける
        assert_eq!(idx.dirty, Some((1, 2)));
        edit(&mut idx, &mut t, 0, 5, ""); // 行 0 を消す (行が 1 つ減る)
        assert_eq!(idx.dirty, Some((0, 1)));
        let end = t.len();
        edit(&mut idx, &mut t, end, 0, "\nx"); // 最後に足す
        assert_eq!(idx.dirty, Some((0, 4)));
    }

    /// 行の色の区切り: 行の外の範囲は切り詰め、色の無い所は文字の色で埋め、行全体を覆う
    #[test]
    fn minus_cuts_out_the_range() {
        assert_eq!(minus((2, 8), None), [(2, 8)]);
        assert_eq!(minus((2, 8), Some((4, 6))), [(2, 4), (6, 8)]);
        assert_eq!(minus((2, 8), Some((0, 5))), [(5, 8)]);
        assert_eq!(minus((2, 8), Some((5, 9))), [(2, 5)]);
        assert!(minus((2, 8), Some((1, 9))).is_empty());
        assert_eq!(minus((2, 8), Some((8, 9))), [(2, 8)], "重ならない");
        assert_eq!(minus((2, 8), Some((5, 5))), [(2, 8)], "空の範囲");
    }

    /// 変換中の文字を打ち替えた描画でも、文字の色の範囲がその文字を覆ったままになる (色がちらつかない)
    #[test]
    fn color_range_follows_preedit_replacement() {
        // 見出しの行の末尾で変換する: 色の範囲は行全体 (0..t.len())
        let t = "# 見出しあ";
        let at = t.find('あ').unwrap();
        let (pre1, pre2) = ("あ".len(), "あい".len());
        let shift = |edits: &[(usize, usize, usize)], ime: &[bool], r: std::ops::Range<usize>| {
            let (e, x) = merge_edits(edits, ime);
            shift_fwd(&e, r.start)..shift_fwd_color_end(&e, &x, r.end)
        };
        // 変換中の「あ」を「あい」に打ち替える: 打ち替えた文字も色の範囲に残す
        assert_eq!(shift(&[(at, pre1, pre2)], &[true], 0..t.len()), 0..at + pre2);
        // 確定: 変換中の文字を消して (選択を戻し) から、確定の文字「亜衣」を入れる
        let fix = "亜衣".len();
        assert_eq!(shift(&[(at, pre2, 0), (at, 0, fix)], &[true, true], 0..at + pre2), 0..at + fix);
        // 選択した文字を置き換えて変換を始める (選択の「出し」を変換中の文字で置き換える)
        let t2 = "# 見出し";
        let sel = t2.find('出').unwrap();
        assert_eq!(shift(&[(sel, t2.len() - sel, pre1)], &[true], 0..t2.len()), 0..sel + pre1);
        // 何も消さずに入れただけ (範囲のすぐ後ろに打った文字) は、今までどおり色を付けない
        assert_eq!(shift(&[(t.len(), 0, pre1)], &[true], 0..t.len()), 0..t.len());
        // 貼り付け・選択の置き換え (IME でない) は、置き換える前の色を新しい文字に付けない
        // (JSON の [123] の 123 を true に置き換える: 数の色 1..4 は 1..1 に縮み、描かない)
        assert_eq!(shift(&[(1, 3, 4)], &[false], 1..4), 1..1);
        // IME でない書き換えはまとめない (Backspace で消して、同じ描画で別の文字を打つ)
        assert_eq!(merge_edits(&[(1, 3, 0), (1, 0, 1)], &[false, false]).0, vec![(1, 3, 0), (1, 0, 1)]);
        assert!(shift(&[(1, 3, 0), (1, 0, 1)], &[false, false], 1..4).is_empty(), "空の範囲は描かない");
        // IME の書き換えの後の、IME でない書き換えもまとめない
        assert_eq!(merge_edits(&[(1, 3, 3), (1, 3, 0)], &[true, false]).0, vec![(1, 3, 3), (1, 3, 0)]);
        // 範囲の後ろの書き換えは範囲を動かさない。前の書き換えは、その分ずらす
        assert_eq!(shift(&[(t.len() + 1, pre1, pre2)], &[true], 0..t.len()), 0..t.len());
        assert_eq!(shift(&[(0, 0, 2)], &[false], 5..t.len()), 7..t.len() + 2);
        // 離れた書き換えはまとめない
        assert_eq!(merge_edits(&[(0, 1, 1), (10, 3, 6)], &[true, true]).0, vec![(0, 1, 1), (10, 3, 6)]);
    }

    /// 検索の一致の強調: 透けない背景の上に、一致の文字を描き直す (色の無い文字は黒)。選択と重なる所は描き直さない
    /// (選択の色の上は元の文字色)。変換中の文字と重なる所は、背景も付けない
    #[test]
    fn match_highlight_repaints_text_black() {
        let ctx = egui::Context::default();
        let (bg, cur) = (Color32::from_rgb(0xFF, 0xE1, 0x4D), Color32::from_rgb(0xFF, 0x96, 0x32));
        let run = |sel: Option<(usize, usize)>, composing: bool| -> Vec<egui::Shape> {
            let id = Id::new("ed");
            if let Some((a, b)) = sel {
                let mut st = egui::text_edit::TextEditState::default();
                st.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(a), CCursor::new(b))));
                st.store(&ctx, id);
            }
            let mut text = "abc xyz abc".to_owned();
            let mut index = LineIndex::build(&text);
            let full = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let p = Params {
                        id,
                        scroll_id: Id::new("sc"),
                        font: FontId::monospace(14.0),
                        text_color: Color32::WHITE,
                        highlights: &[(0, 3), (8, 11)],
                        current: Some(1),
                        colors: (bg, cur),
                        composing,
                        segs: &[],
                        wrap: false,
                        markdown: false,
                        fg: &[],
                        marks: &[],
                        scroll_to_char: None,
                        set_offset_y: None,
                    };
                    show(ui, &mut text, &mut index, 0, &p);
                });
            });
            fn go(s: &egui::Shape, out: &mut Vec<egui::Shape>) {
                match s {
                    egui::Shape::Vec(v) => v.iter().for_each(|x| go(x, out)),
                    other => out.push(other.clone()),
                }
            }
            let mut out = Vec::new();
            full.shapes.iter().for_each(|c| go(&c.shape, &mut out));
            out
        };
        // 重ねて描いた文字の数 (重ねる塊は一致の文字だけを持つ。文字ごとに頂点 4 つ)
        let black = |v: &[egui::Shape]| -> usize {
            let over: Vec<&egui::epaint::TextShape> = v
                .iter()
                .filter_map(|s| match s {
                    egui::Shape::Text(t) if t.fallback_color == Color32::BLACK => Some(t),
                    _ => None,
                })
                .collect();
            assert!(over.len() <= 1, "1 行の一致はまとめて 1 回で描く");
            over.iter().flat_map(|t| t.galley.rows.iter()).map(|r| r.visuals.mesh.vertices.len() / 4).sum()
        };
        let fills = |v: &[egui::Shape], c: Color32| v.iter().filter(|s| matches!(s, egui::Shape::Rect(r) if r.fill == c)).count();
        // 選択なし: 2 件とも、下に背景 + 上に背景と黒い文字
        let v = run(None, false);
        assert_eq!(black(&v), 6);
        assert_eq!((fills(&v, bg), fills(&v, cur)), (2, 2));
        // 黒い文字は、元の文字より後 (上) に描く
        let first_text = v.iter().position(|s| matches!(s, egui::Shape::Text(t) if t.fallback_color != Color32::BLACK)).unwrap();
        let first_black = v.iter().position(|s| matches!(s, egui::Shape::Text(t) if t.fallback_color == Color32::BLACK)).unwrap();
        assert!(first_text < first_black);
        // 1 件目を選択で覆う: 1 件目は描き直さない (下の背景だけ)
        let v = run(Some((0, 3)), false);
        assert_eq!(black(&v), 3);
        assert_eq!(fills(&v, bg), 1);
        // 変換中 (1 件目が未確定の文字): 1 件目は背景も付けない
        let v = run(Some((0, 3)), true);
        assert_eq!(black(&v), 3);
        assert_eq!(fills(&v, bg), 0);
    }

    /// 折り返さない長い行に一致が多くても、重ねて描くのは見えている一致の文字だけ
    #[test]
    fn match_highlight_on_long_line_draws_only_visible() {
        let ctx = egui::Context::default();
        let mut text = "a".repeat(10000);
        let mut index = LineIndex::build(&text);
        let hl: Vec<(usize, usize)> = (0..10000).map(|i| (i, i + 1)).collect();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
            ..Default::default()
        };
        let full = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let p = Params {
                    id: Id::new("ed"),
                    scroll_id: Id::new("sc"),
                    font: FontId::monospace(14.0),
                    text_color: Color32::WHITE,
                    highlights: &hl,
                    current: Some(0),
                    colors: (Color32::YELLOW, Color32::RED),
                    composing: false,
                    segs: &[],
                    wrap: false,
                    markdown: false,
                    fg: &[],
                    marks: &[],
                    scroll_to_char: None,
                    set_offset_y: None,
                };
                show(ui, &mut text, &mut index, 0, &p);
            });
        });
        let (mut glyphs, mut rects) = (0usize, 0usize);
        fn go(s: &egui::Shape, g: &mut usize, r: &mut usize) {
            match s {
                egui::Shape::Vec(v) => v.iter().for_each(|x| go(x, g, r)),
                egui::Shape::Text(t) if t.fallback_color == Color32::BLACK => {
                    *g += t.galley.rows.iter().map(|r| r.visuals.mesh.vertices.len() / 4).sum::<usize>()
                }
                egui::Shape::Rect(x) if x.fill == Color32::YELLOW || x.fill == Color32::RED => *r += 1,
                _ => {}
            }
        }
        full.shapes.iter().for_each(|c| go(&c.shape, &mut glyphs, &mut rects));
        assert!(glyphs > 0 && glyphs < 200, "重ねた文字 {glyphs}");
        assert!(rects < 400, "背景 {rects}");
    }

    #[test]
    fn color_sections_cover_line() {
        let font = FontId::monospace(12.0);
        let (red, base) = (Color32::RED, Color32::WHITE);
        let text = "# 見出し\nabc `x` def\n";
        let fg = vec![(0..2, red), (2..text.find('\n').unwrap(), Color32::BLUE), (17..20, red)];
        let lb = text.find('\n').unwrap() + 1;
        let line = &text[lb..text.len() - 1];
        let secs = color_sections(line, lb, &fg, &font, base);
        let covered: Vec<(std::ops::Range<usize>, Color32)> = secs.iter().map(|s| (s.byte_range.clone(), s.format.color)).collect();
        assert_eq!(covered.first().unwrap().0.start, 0);
        assert_eq!(covered.last().unwrap().0.end, line.len());
        assert!(covered.windows(2).all(|w| w[0].0.end == w[1].0.start));
        assert!(covered.iter().any(|(r, c)| *c == red && r.start == 17 - lb));
        // 色の無い行は 1 つの区切り
        let secs = color_sections("zz", 100, &fg, &font, base);
        assert_eq!(secs.len(), 1);
        assert_eq!(secs[0].format.color, base);
    }

    /// 書き換えの前後の位置の移し合い: 書き換えより前はそのまま、後ろはずれる、中は始めに寄せる
    #[test]
    fn shift_positions_through_edits() {
        // 5 の位置で 2 バイト消して 3 バイト入れ、続けて 0 に 1 バイト入れる
        let e = [(5, 2, 3), (0, 0, 1)];
        assert_eq!(shift_fwd(&e, 3), 4);
        assert_eq!(shift_fwd(&e, 6), 6); // 消した所の中 → 5 → 頭に 1 入って 6
        assert_eq!(shift_fwd(&e, 10), 12);
        assert_eq!(shift_back(&e, 4), 3);
        assert_eq!(shift_back(&e, 12), 10);
        assert_eq!(shift_back(&e, 7), 5); // 入れた所の中 → 始め
        assert_eq!(shift_fwd(&[], 9), 9);
        // 範囲の終わり: 終わりちょうどに入れた文字は含めない。始めちょうどに入れた文字も含めない
        let ins = [(3, 0, 2)];
        assert_eq!((shift_fwd(&ins, 0), shift_fwd_end(&ins, 3)), (0, 3));
        assert_eq!((shift_fwd(&ins, 3), shift_fwd_end(&ins, 6)), (5, 8));
        // 範囲の中に入れた文字は含める
        assert_eq!((shift_fwd(&ins, 1), shift_fwd_end(&ins, 5)), (1, 7));
        // 範囲ごと消したら空になる
        let del = [(2, 5, 1)];
        assert_eq!((shift_fwd(&del, 3), shift_fwd_end(&del, 7)), (2, 2));
    }

    #[test]
    fn row_table_many_lines_blocks() {
        let text = "ab\n".repeat(5000) + &"x".repeat(100);
        let mut idx = LineIndex::build(&text);
        idx.set_wrap(Some((50.0, 10.0)));
        assert_eq!(idx.total_rows(), 5000 + 20);
        assert_eq!(idx.line_at_row(4999), (4999, 0));
        assert_eq!(idx.line_at_row(5005), (5000, 5));
        assert_eq!(idx.line_at_row(10_000), (5000, 19), "終わりより後は最後の行の最後の表示の行");
        assert_eq!(idx.row_of_line(3000), 3000);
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

    /// `show` を何フレームか動かす試験用の枠
    struct Hn {
        ctx: egui::Context,
        text: String,
        index: LineIndex,
        rev: u64,
        t: f64,
        id: Id,
        wrap: bool,
        composing: bool,
    }

    impl Hn {
        fn new(text: &str) -> Self {
            let mut h = Hn { ctx: egui::Context::default(), text: text.to_owned(), index: LineIndex::build(text), rev: 0, t: 1.0, id: Id::new("ed"), wrap: false, composing: false };
            h.ctx.memory_mut(|m| m.request_focus(h.id));
            h.frame(vec![], None);
            h.frame(vec![], None);
            h
        }

        fn frame(&mut self, events: Vec<Event>, scroll_to_char: Option<usize>) -> Output {
            self.frame_at_size(events, scroll_to_char, 14.0)
        }

        fn frame_at_size(&mut self, events: Vec<Event>, scroll_to_char: Option<usize>, size: f32) -> Output {
            self.t += 0.05;
            let raw = egui::RawInput {
                time: Some(self.t),
                events,
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 300.0))),
                ..Default::default()
            };
            let mut res = None;
            let (text, index, rev, id, wrap, composing) = (&mut self.text, &mut self.index, &mut self.rev, self.id, self.wrap, self.composing);
            let _ = self.ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let p = Params {
                        id,
                        scroll_id: Id::new("sc"),
                        font: FontId::monospace(size),
                        text_color: Color32::WHITE,
                        highlights: &[],
                        current: None,
                        colors: (Color32::YELLOW, Color32::RED),
                        composing,
                        segs: &[],
                        wrap,
                        markdown: false,
                        fg: &[],
                        marks: &[],
                        scroll_to_char,
                        set_offset_y: None,
                    };
                    let o = show(ui, text, index, *rev, &p);
                    if o.changed {
                        *rev += 1;
                    }
                    res = Some(o);
                });
            });
            res.unwrap()
        }

        fn set_sel(&mut self, a: usize, b: usize) {
            let mut st = egui::text_edit::TextEditState::load(&self.ctx, self.id).unwrap_or_default();
            st.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(a), CCursor::new(b))));
            st.store(&self.ctx, self.id);
        }

        fn sel(&self) -> (usize, usize) {
            let r = egui::text_edit::TextEditState::load(&self.ctx, self.id).unwrap().cursor.char_range().unwrap();
            let [a, b] = r.sorted();
            (a.index, b.index)
        }

        fn key(&mut self, key: Key, modifiers: egui::Modifiers) {
            self.frame(vec![Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers }], None);
        }

        /// ImeGuard を通した IME の入力を、1 フレームで届ける
        fn feed(&mut self, g: &mut crate::ImeGuard, mut events: Vec<Event>) {
            g.filter(self.t + 0.05, &mut events);
            self.composing = g.composing;
            self.frame(events, None);
        }

        fn undo_redo_len(&self) -> (usize, usize) {
            let h = history(&self.ctx, self.id);
            let h = h.lock();
            (h.undo.len(), h.redo.len())
        }
    }

    fn ime(e: ImeEvent) -> Event {
        Event::Ime(e)
    }

    #[test]
    fn width_cache_tracks_lines_without_rescanning_short_edits() {
        let mut text = format!("{}0123456789\nabcdef", "x\n".repeat(5000));
        let mut idx = counted(&text);
        idx.note_width(5000, 95.0);
        let edit = |idx: &mut LineIndex, text: &mut String, a: usize, b: usize, ins: &str| {
            let old = text[a..b].to_owned();
            text.replace_range(a..b, ins);
            idx.apply_edit(text, a, &old, ins);
            check(text, idx);
        };
        edit(&mut idx, &mut text, 0, 1, "ab\nc");
        assert!(idx.lengths.is_none());
        assert_eq!(idx.widest, Some((5001, 95.0)));
        edit(&mut idx, &mut text, 0, 4, "x");
        assert!(idx.lengths.is_none());
        assert_eq!(idx.widest, Some((5000, 95.0)));
        edit(&mut idx, &mut text, 10004, 10010, "");
        assert_eq!(idx.widest, None);
        assert_eq!(idx.max_line_bytes, 6);
        assert_eq!(idx.lengths.as_ref().unwrap()[&1], 5000);
        edit(&mut idx, &mut text, 10004, 10005, "");
        assert_eq!(idx.max_line_bytes, 10);
        edit(&mut idx, &mut text, 10002, 10010, "\nxx");
        assert_eq!(idx.lengths.as_ref().unwrap()[&2], 2);
        edit(&mut idx, &mut text, 10000, 10003, "");
        assert_eq!(idx.max_line_bytes, 2);
    }

    #[test]
    fn horizontal_range_shrinks_after_undo_or_delete() {
        let mut h = Hn::new("abc\n");
        let horizontal = |h: &Hn| {
            h.ctx.data(|d| d.get_temp::<Mem>(h.id.with("srcedit"))).unwrap().last_area.unwrap().2[1]
        };
        assert!(!horizontal(&h));
        h.set_sel(4, 4);
        h.frame(vec![Event::Paste("x".repeat(1024))], None);
        assert!(horizontal(&h));
        h.key(Key::Z, egui::Modifiers::COMMAND);
        assert_eq!(h.text, "abc\n");
        assert!(!horizontal(&h), "取り消した行の横幅が残った");
        h.key(Key::Y, egui::Modifiers::COMMAND);
        assert!(horizontal(&h));
        h.set_sel(3, 1028);
        h.key(Key::Delete, egui::Modifiers::NONE);
        assert_eq!(h.text, "abc");
        assert!(!horizontal(&h), "削除した行の横幅が残った");
    }

    #[test]
    fn regression_stale_preedit_is_not_recorded() {
        let mut h = Hn::new("A");
        h.set_sel(0, 1);
        h.frame(vec![ime(ImeEvent::Preedit("あ".into()))], None);
        h.rev += 1;
        h.text = "い".into();
        h.frame(vec![], None);
        assert_eq!(h.undo_redo_len(), (0, 0));
        assert_eq!(h.text, "い");
    }

    #[test]
    fn dev222_smaller_font_shrinks_horizontal_range() {
        let mut h = Hn::new(&"a".repeat(30));
        for (size, expected) in [(40.0, true), (8.0, false)] {
            h.frame_at_size(vec![], None, size);
            let mem = h.ctx.data(|d| d.get_temp::<Mem>(h.id.with("srcedit"))).unwrap();
            assert_eq!(mem.last_area.unwrap().2[1], expected, "文字サイズ {size}");
        }
    }

    #[test]
    fn dev222_find_jump_then_move_shows_caret() {
        let text = "x\n".repeat(1000);
        for (key, start, modifiers) in [
            (Key::End, 2, egui::Modifiers::COMMAND),
            (Key::Home, 1800, egui::Modifiers::COMMAND),
            (Key::PageDown, 400, egui::Modifiers::NONE),
        ] {
            let mut h = Hn::new(&text);
            h.wrap = true;
            h.set_sel(start, start + 1);
            // F3 の一致を選んだ次の描画で、持ち越したキーと検索先へのスクロール要求が重なる。
            let e = Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers };
            h.frame(vec![e], Some(start));
            let line = h.index.line_of_char(h.sel().1);
            match key {
                Key::End => assert_eq!(line, 1000),
                Key::Home => assert_eq!(line, 0),
                _ => assert!(line > start / 2),
            }
            for _ in 0..20 {
                h.frame(vec![], None);
            }
            let out = h.frame(vec![], None);
            assert!(out.visible.iter().any(|&(l, y)| l == line && (0.0..300.0).contains(&y)), "{key:?} の移動先 {line}");
        }
    }

    #[test]
    fn regression_jump_then_long_paste_shows_caret() {
        let mut h = Hn::new("abc abc");
        h.wrap = true;
        h.set_sel(4, 7);
        h.frame(vec![Event::Paste("x\n".repeat(80))], Some(4));
        for _ in 0..20 {
            h.frame(vec![], None);
        }
        let o = h.frame(vec![], None);
        assert!(o.visible.iter().any(|&(l, y)| l == 80 && (0.0..300.0).contains(&y)));
    }

    /// 文字を選んだまま変換を始めて取り消すと、選んでいた文字と選択が戻る (履歴も変わらない)
    #[test]
    fn ime_cancel_restores_selected_text_and_keeps_history() {
        let mut h = Hn::new("東京都に住んでいます");
        let mut g = crate::ImeGuard::default();
        h.set_sel(0, 3);
        h.frame(vec![], None);
        h.feed(&mut g, vec![ime(ImeEvent::Enabled), ime(ImeEvent::Preedit("お".into()))]);
        assert_eq!(h.text, "おに住んでいます");
        h.feed(&mut g, vec![ime(ImeEvent::Preedit("おおさか".into()))]);
        assert_eq!(h.text, "おおさかに住んでいます");
        // 取り消し (ImeGuard が Disabled の前に空の Preedit を足す)
        h.feed(&mut g, vec![ime(ImeEvent::Disabled)]);
        assert_eq!(h.text, "東京都に住んでいます");
        assert_eq!(h.sel(), (0, 3));
        assert_eq!(h.undo_redo_len(), (0, 0), "取り消しは履歴を変えない");
        // 取り消しの後の確定は、選んでいた文字を置き換え、変換前からの 1 段になる
        h.feed(&mut g, vec![ime(ImeEvent::Enabled), ime(ImeEvent::Preedit("おおさか".into()))]);
        h.feed(&mut g, vec![ime(ImeEvent::Disabled), ime(ImeEvent::Commit("大阪".into()))]);
        assert_eq!(h.text, "大阪に住んでいます");
        assert_eq!(h.undo_redo_len(), (1, 0));
        h.key(Key::Z, egui::Modifiers::COMMAND);
        assert_eq!(h.text, "東京都に住んでいます");
        assert_eq!(h.sel(), (0, 3));
        h.key(Key::Y, egui::Modifiers::COMMAND);
        assert_eq!(h.text, "大阪に住んでいます");
    }

    /// 変換を取り消しただけでは、やり直し (Ctrl+Y) の履歴が消えない
    #[test]
    fn ime_cancel_keeps_redo_history() {
        let mut h = Hn::new("");
        let mut g = crate::ImeGuard::default();
        h.frame(vec![Event::Text("ab".into())], None);
        h.key(Key::Z, egui::Modifiers::COMMAND);
        assert_eq!(h.text, "");
        assert_eq!(h.undo_redo_len(), (0, 1));
        h.feed(&mut g, vec![ime(ImeEvent::Enabled), ime(ImeEvent::Preedit("あ".into()))]);
        assert_eq!(h.text, "あ");
        h.feed(&mut g, vec![ime(ImeEvent::Disabled)]);
        assert_eq!(h.text, "");
        assert_eq!(h.undo_redo_len(), (0, 1), "取り消し・やり直しの履歴の両方が変わらない");
        h.key(Key::Y, egui::Modifiers::COMMAND);
        assert_eq!(h.text, "ab");
    }

    /// Windows の確定: 確定の直前に空の Preedit が届いても、取り消しにしない
    #[test]
    fn ime_empty_preedit_before_commit_is_not_a_cancel() {
        let mut h = Hn::new("xyz");
        let mut g = crate::ImeGuard::default();
        h.set_sel(1, 2);
        h.frame(vec![], None);
        h.feed(&mut g, vec![ime(ImeEvent::Enabled), ime(ImeEvent::Preedit("あ".into()))]);
        h.feed(&mut g, vec![ime(ImeEvent::Preedit(String::new())), ime(ImeEvent::Commit("亜".into())), ime(ImeEvent::Disabled)]);
        assert_eq!(h.text, "x亜z");
        assert_eq!(h.undo_redo_len(), (1, 0));
        h.key(Key::Z, egui::Modifiers::COMMAND);
        assert_eq!(h.text, "xyz");
    }

    /// 変換の状態が固まった後の Tab: 未確定の文字は残り、Tab はその後ろに入る (履歴も区切る)
    #[test]
    fn ime_stuck_release_keeps_preedit_before_tab() {
        let mut h = Hn::new("abc");
        let mut g = crate::ImeGuard::default();
        h.set_sel(3, 3);
        h.frame(vec![], None);
        h.feed(&mut g, vec![ime(ImeEvent::Enabled), ime(ImeEvent::Preedit("あい".into()))]);
        assert_eq!(h.text, "abcあい");
        h.t += 5.0;
        g.os_composing = Some(false);
        let tab = Event::Key { key: Key::Tab, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::NONE };
        h.feed(&mut g, vec![tab]);
        assert_eq!(h.text, "abcあい\t");
        assert_eq!(h.sel(), (6, 6));
        h.key(Key::Z, egui::Modifiers::COMMAND);
        assert_eq!(h.text, "abcあい", "Tab だけが戻る");
        h.key(Key::Z, egui::Modifiers::COMMAND);
        assert_eq!(h.text, "abc");
    }

    /// 候補を長く見てからの Enter でも、確定の文字は 1 回だけ入る (確定の通知が次の描画に遅れても同じ)
    #[test]
    fn ime_commit_after_long_wait_is_not_doubled() {
        use ImeEvent::*;
        let ent = || Event::Key { key: Key::Enter, physical_key: Some(Key::Enter), pressed: true, repeat: false, modifiers: egui::Modifiers::NONE };
        let end = || vec![ime(Disabled), ime(Commit("感じ".into())), ime(Disabled)];
        for wait in [1.0, 3.5] {
            for split in [false, true] {
                let mut g = crate::ImeGuard::default();
                let mut h = Hn::new("abc");
                h.set_sel(3, 3);
                h.frame(vec![], None);
                h.feed(&mut g, vec![ime(Enabled), ime(Preedit("感じ".into()))]);
                h.t += wait;
                g.os_composing = Some(false);
                if split {
                    h.feed(&mut g, vec![ent()]);
                    h.feed(&mut g, end());
                } else {
                    h.feed(&mut g, [vec![ent()], end()].concat());
                }
                assert_eq!(h.text, "abc感じ", "wait={wait} split={split}");
                assert_eq!(h.sel(), (5, 5));
                assert_eq!(h.undo_redo_len(), (1, 0));
                // 続けて同じ語を打っても、捨てない
                h.feed(&mut g, vec![ime(Enabled), ime(Preedit("感じ".into()))]);
                h.feed(&mut g, end());
                assert_eq!(h.text, "abc感じ感じ", "wait={wait} split={split}");
            }
        }
    }

    /// 検索などで選択が外から動いたら、続けて打った文字を前の入力にまとめない
    #[test]
    fn typing_is_not_merged_after_selection_moved() {
        for use_break in [true, false] {
            let mut h = Hn::new("abc xyz abc");
            h.set_sel(0, 0);
            h.frame(vec![Event::Text("q".into())], None);
            assert_eq!(h.text, "qabc xyz abc");
            // 検索で別の一致を選ぶ
            if use_break {
                history(&h.ctx, h.id).lock().break_group();
            }
            h.set_sel(9, 12);
            h.frame(vec![], None);
            h.frame(vec![Event::Text("r".into())], None);
            assert_eq!(h.text, "qabc xyz r");
            h.key(Key::Z, egui::Modifiers::COMMAND);
            assert_eq!(h.text, "qabc xyz abc", "{use_break}: 移った先の入力だけが戻る");
        }
    }

    /// 折り返しで、飛んだ先の位置を見積もりが直った後に確かめ直す (画面の外に出ない)
    #[test]
    fn wrapped_jump_is_rechecked_after_rows_are_measured() {
        let mut lines: Vec<String> = (0..40).map(|_| "\t".repeat(300)).collect();
        lines.push("target".into());
        let text = lines.join("\n");
        let target_line = lines.len() - 1;
        let target = text.chars().count() - 6;
        let mut h = Hn::new(&text);
        h.wrap = true;
        h.frame(vec![], None);
        h.frame(vec![], Some(target));
        let mut seen = false;
        for _ in 0..30 {
            let o = h.frame(vec![], None);
            seen = o.visible.iter().any(|&(l, y)| l == target_line && y >= 0.0 && y < 300.0);        }
        assert!(seen, "飛んだ先の行が見えている");
    }
}
