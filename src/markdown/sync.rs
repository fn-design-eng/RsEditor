//! 分割表示のスクロール位置の同期 (原文のバイト位置 ↔ プレビューの縦位置の対応づけ)。
//!
//! プレビューが描いた各ブロックの (原文の範囲, 上端, 下端) から、折れ線の対応表を作り、
//! 間は線形に補間する。ブロックの間 (空行・リストの記号など) も、前のブロックの下端と
//! 次のブロックの上端を結んで補間する。端より外は端に丸める。
//! 縦位置はどちらも「スクロールの内容の上端からの距離」(スクロール量と同じ座標)。

use std::ops::Range;

/// 描いたブロック: (原文のバイト範囲, 上端, 下端)
pub type BlockPos = (Range<usize>, f32, f32);

/// 補間に使う点 (バイト位置, 縦位置)。どちらも前の点以上になるようにそろえる
fn anchors(blocks: &[BlockPos]) -> Vec<(usize, f32)> {
    let mut pts: Vec<(usize, f32)> = Vec::with_capacity(blocks.len() * 2 + 1);
    let mut push = |b: usize, y: f32| {
        let (pb, py) = pts.last().copied().unwrap_or((0, 0.0));
        let y = if y.is_finite() { y } else { py };
        pts.push((b.max(pb), y.max(py)));
    };
    for (r, top, bottom) in blocks {
        push(r.start, *top);
        push(r.end.max(r.start), (*bottom).max(*top));
    }
    pts
}

/// 原文のバイト位置に対応するプレビューの縦位置。ブロックが無ければ 0
pub fn src_to_preview_y(blocks: &[BlockPos], byte: usize) -> f32 {
    let pts = anchors(blocks);
    let (Some(first), Some(last)) = (pts.first(), pts.last()) else { return 0.0 };
    if byte <= first.0 {
        return first.1;
    }
    if byte >= last.0 {
        return last.1;
    }
    // byte を含む最初の区間 (pts[k].0 < byte <= pts[k+1].0)
    let k = pts.partition_point(|p| p.0 < byte).saturating_sub(1);
    let (b0, y0) = pts[k];
    let (b1, y1) = pts[k + 1];
    if b1 == b0 {
        return y1;
    }
    y0 + (y1 - y0) * ((byte - b0) as f32 / (b1 - b0) as f32)
}

/// プレビューの縦位置に対応する原文のバイト位置 (`src_to_preview_y` の逆)。ブロックが無ければ 0
pub fn preview_y_to_src(blocks: &[BlockPos], y: f32) -> usize {
    let pts = anchors(blocks);
    let (Some(first), Some(last)) = (pts.first(), pts.last()) else { return 0 };
    if y <= first.1 {
        return first.0;
    }
    if y >= last.1 {
        return last.0;
    }
    // y を含む最初の区間 (pts[k].1 < y <= pts[k+1].1)
    let k = pts.partition_point(|p| p.1 < y).saturating_sub(1);
    let (b0, y0) = pts[k];
    let (b1, y1) = pts[k + 1];
    if y1 <= y0 {
        return b0;
    }
    let t = (y - y0) / (y1 - y0);
    b0 + ((b1 - b0) as f32 * t).round() as usize
}

/// 同期の主 (最後にユーザーがスクロールした側)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Source,
    Preview,
}

/// 「自分で動かしていないのにスクロール量が変わった」とみなす差 (ピクセル)
pub const USER_SCROLL_EPS: f32 = 0.5;
/// 追従側を動かすのに必要な差 (ピクセル)。これ以下なら動かさない (ゆれの防止)
pub const APPLY_EPS: f32 = 1.0;

/// 追従側のスクロール量の目標。`leader_off`・`leader_max` は主の現在位置と最大値、
/// `target` は対応づけで求めた値、`follower_max` は追従側の最大値。
/// 主が先頭・末尾なら追従側も先頭・末尾に合わせ、それ以外は `target` を最大値までに丸める
pub fn follower_target(leader_off: f32, leader_max: f32, target: f32, follower_max: f32) -> f32 {
    let follower_max = follower_max.max(0.0);
    if leader_off <= 0.5 {
        0.0
    } else if leader_max > 0.0 && leader_off >= leader_max - 0.5 {
        follower_max
    } else {
        target.clamp(0.0, follower_max)
    }
}

/// 追従側を動かすか (現在位置との差が `APPLY_EPS` を超えるときだけ)
pub fn should_apply(current: f32, target: f32) -> bool {
    (current - target).abs() > APPLY_EPS
}

// ---- 同期の状態と 1 回分の計算 ----

use eframe::egui::Galley;
use std::sync::Arc;

/// ソースの編集欄の、最後に描いたときの様子
pub struct SrcSnap {
    pub galley: Arc<Galley>,
    /// galley の上端の、スクロールの内容の上端からの距離
    pub gy0: f32,
    /// 縦のスクロール量・見える高さ・内容の高さ
    pub off: f32,
    pub view_h: f32,
    pub content_h: f32,
    /// カーソルの文字位置
    pub caret: usize,
    /// 新しい編集欄 (行ごとに描く): 表示の行の高さと、内容の上端から最初の行までの距離。
    /// このときは `galley` を使わず、文書の行の表 ([`crate::srcedit::LineIndex`]) で位置を求める
    pub lines: Option<(f32, f32)>,
}

/// ソースの欄の、文字位置と内容の中の縦位置の対応
enum SrcMap<'a> {
    /// 1 つの galley の表示行 (今の編集欄)
    Rows(Vec<BlockPos>, f32),
    /// 行の表 (新しい編集欄): 行の高さ, 上端
    Lines(&'a crate::srcedit::LineIndex, f32, f32),
}

impl SrcMap<'_> {
    /// 文字位置 `c` の縦位置 (内容の上端から)
    fn y_of(&self, c: usize) -> f32 {
        match self {
            SrcMap::Rows(rows, gy0) => src_to_preview_y(rows, c) + gy0,
            SrcMap::Lines(ix, row_h, top) => {
                let l = ix.line_of_char(c);
                let n = ix.line_chars(l).max(1);
                // 折り返した長い行の中は、文字の割合で見積もる
                let frac = (c - ix.line_start_char(l)).min(n) as f64 / n as f64;
                top + ((ix.row_of_line(l) as f64 + ix.rows_of(l) as f64 * frac) as f32) * row_h
            }
        }
    }

    /// 縦位置 `y` (内容の上端から) にある文字位置
    fn char_at(&self, y: f32) -> usize {
        match self {
            SrcMap::Rows(rows, gy0) => preview_y_to_src(rows, y - gy0),
            SrcMap::Lines(ix, row_h, top) => {
                let (l, r) = ix.line_at_row(((y - top) / row_h).max(0.0) as u64);
                let n = ix.line_chars(l);
                ix.line_start_char(l) + (n as u64 * r as u64 / ix.rows_of(l).max(1) as u64) as usize
            }
        }
    }
}

/// プレビューの、最後に描いたときの様子
pub struct PrevSnap {
    pub blocks: Vec<BlockPos>,
    pub off: f32,
    pub view_h: f32,
    pub content_h: f32,
    /// 描いた解析結果の元にした本文の版
    pub rev: u64,
}

#[derive(Clone, Copy, PartialEq)]
struct Sig {
    leader: Side,
    vals: [f32; 6],
    rev: u64,
    caret: usize,
    galley: usize,
}

/// 分割表示のスクロール同期の状態 (ウィンドウごと)
#[derive(Default)]
pub struct MdSync {
    doc_id: u64,
    /// 主 (最後にユーザーがスクロールした側)。未定ならソース
    leader: Option<Side>,
    src: Option<SrcSnap>,
    prev: Option<PrevSnap>,
    /// 次のフレームでそれぞれのスクロール量にする値 (欄が `take_*` で受け取る)
    src_set: Option<f32>,
    prev_set: Option<f32>,
    last_src_off: Option<f32>,
    last_prev_off: Option<f32>,
    sig: Option<Sig>,
    /// 分割でなくても 1 回だけ合わせる (表示モードを切り替えた直後)
    align_once: bool,
}

/// ソースの欄の各表示行を (文字位置の範囲, 上端, 下端) にしたもの (縦位置は galley の中)
fn src_rows(g: &Galley) -> Vec<BlockPos> {
    let mut start = 0usize;
    g.rows
        .iter()
        .map(|r| {
            let n = r.char_count_including_newline();
            let out = (start..start + n, r.rect.min.y, r.rect.max.y);
            start += n;
            out
        })
        .collect()
}

impl MdSync {
    fn ensure_doc(&mut self, doc_id: u64) {
        if self.doc_id != doc_id {
            *self = Self { doc_id, ..Default::default() };
        }
    }

    /// 最後に記した (ソース, プレビュー) のスクロール量 (テスト用)
    #[cfg(test)]
    pub fn offsets(&self) -> (Option<f32>, Option<f32>) {
        (self.last_src_off, self.last_prev_off)
    }

    /// ソースの欄が受け取るスクロール量の要求
    pub fn take_src_set(&mut self, doc_id: u64) -> Option<f32> {
        self.ensure_doc(doc_id);
        self.src_set.take()
    }

    /// プレビューが受け取るスクロール量の要求
    pub fn take_prev_set(&mut self, doc_id: u64) -> Option<f32> {
        self.ensure_doc(doc_id);
        self.prev_set.take()
    }

    /// ソースを描いた結果を記録する。`applied`: このフレームで要求を渡した。
    /// `caret_moved`: ユーザーの操作 (入力・カーソルの移動) でカーソルが動いた。
    /// 要求によらずスクロール量が変わったら、ソースを主にする
    pub fn note_src(&mut self, doc_id: u64, snap: SrcSnap, applied: bool, caret_moved: bool) {
        self.ensure_doc(doc_id);
        let changed = self.last_src_off.is_some_and(|l| (l - snap.off).abs() > USER_SCROLL_EPS);
        if (changed && !applied) || caret_moved {
            self.leader = Some(Side::Source);
        }
        self.last_src_off = Some(snap.off);
        self.src = Some(snap);
    }

    /// プレビューを描いた結果を記録する (`note_src` と同じ)
    /// 内容の高さが変わったフレームのスクロール量の変化 (内容が縮んで egui が切り詰めたなど) は、
    /// ユーザーの操作とみなさない (ソースの編集の後、解析し直す前の古い表示で高さが変わるとき、
    /// 主がプレビューに替わって、ソースに合わせなくなるのを防ぐ)
    pub fn note_prev(&mut self, doc_id: u64, snap: PrevSnap, applied: bool) {
        self.ensure_doc(doc_id);
        let changed = self.last_prev_off.is_some_and(|l| (l - snap.off).abs() > USER_SCROLL_EPS);
        let resized = self.prev.as_ref().is_some_and(|p| (p.content_h - snap.content_h).abs() > 0.5 || (p.view_h - snap.view_h).abs() > 0.5);
        if changed && !applied && !resized {
            self.leader = Some(Side::Preview);
        }
        self.last_prev_off = Some(snap.off);
        self.prev = Some(snap);
    }

    /// 表示モードを切り替えた。ソースだけ・プレビューだけだった側を主にして、1 回合わせる
    pub fn mode_changed(&mut self, old_src: bool, old_prev: bool, new_src: bool, new_prev: bool) {
        self.src_set = None;
        self.prev_set = None;
        self.sig = None;
        if old_src && !old_prev && new_prev {
            self.leader = Some(Side::Source);
            self.align_once = true;
        } else if old_prev && !old_src && new_src {
            self.leader = Some(Side::Preview);
            self.align_once = true;
        }
    }

    /// 主に合わせて、もう一方のスクロール量の要求を作る。要求を作ったら `true` (再描画が要る)。
    /// `split`: 分割で表示中。そうでなければ、モードの切り替えの直後の 1 回だけ合わせる
    pub fn step(&mut self, text: &str, rev: u64, split: bool) -> bool {
        self.step_with(text, rev, split, None)
    }

    /// [`MdSync::step`] と同じ。新しい編集欄のときは、文書の行の表 `index` を渡す
    pub fn step_with(&mut self, text: &str, rev: u64, split: bool, index: Option<&crate::srcedit::LineIndex>) -> bool {
        let once = std::mem::take(&mut self.align_once);
        if !split && !once {
            return false;
        }
        let (Some(src), Some(prev)) = (&self.src, &self.prev) else { return false };
        if prev.rev != rev {
            // 解析のやり直しを待っている。ブロックの原文の位置が今の本文と合わない
            self.align_once |= once;
            return false;
        }
        let leader = self.leader.unwrap_or(Side::Source);
        let sig = Sig {
            leader,
            vals: [src.off, prev.off, src.content_h, prev.content_h, src.view_h, prev.view_h],
            rev,
            caret: src.caret,
            galley: match (src.lines, index) {
                (Some(_), Some(ix)) => ix.total_rows() as usize ^ (ix.lines() << 32),
                _ => Arc::as_ptr(&src.galley) as usize,
            },
        };
        if self.sig == Some(sig) {
            return false;
        }
        self.sig = Some(sig);
        let map = match (src.lines, index) {
            (Some((row_h, top)), Some(ix)) => SrcMap::Lines(ix, row_h, top),
            _ => SrcMap::Rows(src_rows(&src.galley), src.gy0),
        };
        let src_max = (src.content_h - src.view_h).max(0.0);
        let prev_max = (prev.content_h - prev.view_h).max(0.0);
        match leader {
            Side::Source => {
                let top = map.char_at(src.off);
                let byte = char_to_byte(text, top);
                let t = src_to_preview_y(&prev.blocks, byte);
                let mut tt = follower_target(src.off, src_max, t, prev_max);
                // ソースで見えているカーソルは、プレビューでも見えるようにする
                // (ソースが先頭・末尾にある (スクロールできない場合も) ときも、先頭・末尾に合わせるより優先する)
                let cy = map.y_of(src.caret);
                if cy >= src.off && cy <= src.off + src.view_h {
                    let cp = src_to_preview_y(&prev.blocks, char_to_byte(text, src.caret));
                    if cp < tt || cp > tt + prev.view_h * 0.9 {
                        tt = (cp - prev.view_h * 0.3).clamp(0.0, prev_max);
                    }
                }
                if should_apply(prev.off, tt) {
                    self.prev_set = Some(tt);
                    return true;
                }
            }
            Side::Preview => {
                let byte = preview_y_to_src(&prev.blocks, prev.off);
                let ch = byte_to_char(text, byte);
                let y = map.y_of(ch);
                let tt = follower_target(prev.off, prev_max, y, src_max);
                if should_apply(src.off, tt) {
                    self.src_set = Some(tt);
                    return true;
                }
            }
        }
        false
    }
}

fn char_to_byte(text: &str, c: usize) -> usize {
    text.char_indices().nth(c).map_or(text.len(), |(b, _)| b)
}

fn byte_to_char(text: &str, b: usize) -> usize {
    let mut b = b.min(text.len());
    while !text.is_char_boundary(b) {
        b -= 1;
    }
    text[..b].chars().count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocks() -> Vec<BlockPos> {
        // 0..10 → 12..40, 12..30 → 50..90 (間: 10..12 ↔ 40..50), 30..31 → 100..110
        vec![(0..10, 12.0, 40.0), (12..30, 50.0, 90.0), (30..31, 100.0, 110.0)]
    }

    /// 行の表で位置を求める: 文字位置 → 縦位置 → 文字位置が行の頭で戻る。折り返した行の中は割合で
    #[test]
    fn line_map_round_trips() {
        let text = format!("{}\nab\n{}\nend", "x".repeat(100), "y".repeat(30));
        let mut ix = crate::srcedit::LineIndex::build(&text);
        ix.set_wrap(Some((100.0, 10.0))); // 1 行に 10 文字
        let map = SrcMap::Lines(&ix, 20.0, 2.0);
        assert_eq!(map.y_of(0), 2.0);
        assert_eq!(map.y_of(50), 2.0 + 5.0 * 20.0, "長い行の真ん中");
        let ab = 101;
        assert_eq!(map.y_of(ab), 2.0 + 10.0 * 20.0);
        assert_eq!(map.char_at(map.y_of(ab) + 1.0), ab);
        assert_eq!(map.char_at(2.0 + 5.0 * 20.0 + 1.0), 50);
        assert_eq!(map.char_at(1e9), text.chars().count() - 3, "終わりより下は最後の行");
    }

    #[test]
    fn empty_doc() {
        assert_eq!(src_to_preview_y(&[], 5), 0.0);
        assert_eq!(preview_y_to_src(&[], 5.0), 0);
    }

    #[test]
    fn clamps_at_ends() {
        let b = blocks();
        assert_eq!(src_to_preview_y(&b, 0), 12.0);
        assert_eq!(src_to_preview_y(&b, 1000), 110.0);
        assert_eq!(preview_y_to_src(&b, -5.0), 0);
        assert_eq!(preview_y_to_src(&b, 0.0), 0);
        assert_eq!(preview_y_to_src(&b, 5000.0), 31);
    }

    #[test]
    fn interpolates_within_block_and_gap() {
        let b = blocks();
        assert!((src_to_preview_y(&b, 5) - 26.0).abs() < 1e-3);
        assert!((src_to_preview_y(&b, 21) - 70.0).abs() < 1e-3);
        // ブロックの間
        assert!((src_to_preview_y(&b, 11) - 45.0).abs() < 1e-3);
        assert_eq!(preview_y_to_src(&b, 26.0), 5);
        assert_eq!(preview_y_to_src(&b, 70.0), 21);
    }

    #[test]
    fn monotonic() {
        let b = blocks();
        let mut prev = f32::MIN;
        for byte in 0..40 {
            let y = src_to_preview_y(&b, byte);
            assert!(y >= prev, "byte {byte}");
            prev = y;
        }
        let mut prev = 0usize;
        for i in 0..130 {
            let s = preview_y_to_src(&b, i as f32);
            assert!(s >= prev, "y {i}");
            prev = s;
        }
    }

    #[test]
    fn round_trip_within_block() {
        let b = blocks();
        for byte in 12..30 {
            let y = src_to_preview_y(&b, byte);
            let back = preview_y_to_src(&b, y);
            assert!(back.abs_diff(byte) <= 1, "byte {byte} -> {y} -> {back}");
        }
        for byte in 1..10 {
            let back = preview_y_to_src(&b, src_to_preview_y(&b, byte));
            assert!(back.abs_diff(byte) <= 1);
        }
    }

    #[test]
    fn degenerate_blocks_do_not_panic() {
        // 高さ 0・範囲 0・順序の乱れ・NaN
        let b: Vec<BlockPos> = vec![(5..5, 10.0, 10.0), (3..8, 5.0, 20.0), (9..9, f32::NAN, 30.0)];
        for byte in 0..15 {
            let y = src_to_preview_y(&b, byte);
            assert!(y.is_finite());
        }
        for y in [-1.0, 0.0, 10.0, 15.0, 100.0] {
            let _ = preview_y_to_src(&b, y);
        }
    }

    #[test]
    fn follower_target_rules() {
        assert_eq!(follower_target(0.0, 500.0, 77.0, 300.0), 0.0);
        assert_eq!(follower_target(500.0, 500.0, 77.0, 300.0), 300.0);
        assert_eq!(follower_target(200.0, 500.0, 77.0, 300.0), 77.0);
        assert_eq!(follower_target(200.0, 500.0, 900.0, 300.0), 300.0);
        // 動かせない (主も追従側も最大値 0)
        assert_eq!(follower_target(0.0, 0.0, 10.0, 0.0), 0.0);
        assert!(!should_apply(100.0, 100.8));
        assert!(should_apply(100.0, 101.5));
    }

    fn galley_of(text: &str) -> Arc<Galley> {
        let ctx = eframe::egui::Context::default();
        let mut g = None;
        let _ = ctx.run(Default::default(), |ctx| {
            g = Some(ctx.fonts(|f| {
                f.layout(text.to_owned(), eframe::egui::FontId::monospace(14.0), eframe::egui::Color32::WHITE, f32::INFINITY)
            }));
        });
        g.unwrap()
    }

    #[test]
    fn driver_follows_leader_without_feedback() {
        let text: String = (0..60).map(|i| format!("line {i}
")).collect();
        let galley = galley_of(&text);
        let gh = galley.size().y;
        // プレビュー: 1 行が 1 ブロックで、高さは 2 倍
        let blocks: Vec<BlockPos> = (0..60).map(|i| (i * 8..i * 8 + 7, 24.0 * i as f32 + 2.0, 24.0 * i as f32 + 2.0 + 20.0)).collect();
        let (prev_h, prev_view) = (60.0 * 24.0, 200.0);
        let src = |off: f32| SrcSnap { galley: galley.clone(), gy0: 0.0, off, view_h: 100.0, content_h: gh, caret: 0, lines: None };
        let prev = |off: f32| PrevSnap { blocks: blocks.clone(), off, view_h: prev_view, content_h: prev_h, rev: 7 };
        let mut s = MdSync::default();
        s.note_src(1, src(0.0), false, false);
        s.note_prev(1, prev(0.0), false);
        assert!(!s.step(&text, 7, true), "先頭同士なら動かさない");
        // ソースを動かす (自分で動かした扱い) → プレビューが追従する
        s.note_src(1, src(200.0), false, false);
        s.note_prev(1, prev(0.0), false);
        assert!(s.step(&text, 7, true));
        let y = s.take_prev_set(1).unwrap();
        let row_h = gh / 60.0;
        assert!((y - 200.0 / row_h * 24.0).abs() < 30.0, "y = {y}");
        // 反映後は、同じ状態では何も要求しない (ゆれない)
        s.note_src(1, src(200.0), false, false);
        s.note_prev(1, prev(y), true);
        assert!(!s.step(&text, 7, true));
        assert_eq!(s.leader, Some(Side::Source), "追従側の移動では主が変わらない");
        // 分割でないとき・版が違うときは何もしない
        s.note_src(1, src(300.0), false, false);
        assert!(!s.step(&text, 7, false));
        assert!(!s.step(&text, 8, true));
        // プレビューを動かす → 主が変わり、ソースが追従する
        s.note_prev(1, prev(480.0), false);
        assert_eq!(s.leader, Some(Side::Preview));
        assert!(s.step(&text, 7, true));
        let ys = s.take_src_set(1).unwrap();
        assert!((ys - 480.0 / 24.0 * row_h).abs() < 2.0 * row_h, "ys = {ys}");
        // 末尾では末尾に合わせる
        s.note_prev(1, prev(prev_h - prev_view), false);
        assert!(s.step(&text, 7, true));
        assert!((s.take_src_set(1).unwrap() - (gh - 100.0)).abs() < 0.01);
    }

    /// ソースがスクロールできない (全部見えている) ときも、下の方のカーソルがプレビューで見えるようにする
    #[test]
    fn caret_visible_when_source_fits() {
        let text: String = (0..60).map(|i| format!("line {i}\n")).collect();
        let galley = galley_of(&text);
        let gh = galley.size().y;
        let blocks: Vec<BlockPos> = {
            let mut b = 0;
            text.lines()
                .enumerate()
                .map(|(i, l)| {
                    let r = (b..b + l.len(), 24.0 * i as f32 + 2.0, 24.0 * i as f32 + 22.0);
                    b += l.len() + 1;
                    r
                })
                .collect()
        };
        let (prev_h, prev_view) = (60.0 * 24.0, 200.0);
        let caret = text.find("line 50").unwrap(); // ASCII なので文字位置 = バイト位置
        let src = SrcSnap { galley: galley.clone(), gy0: 0.0, off: 0.0, view_h: gh + 10.0, content_h: gh, caret, lines: None };
        let prev = PrevSnap { blocks, off: 0.0, view_h: prev_view, content_h: prev_h, rev: 7 };
        let mut s = MdSync::default();
        s.note_src(1, src, false, true);
        s.note_prev(1, prev, false);
        assert!(s.step(&text, 7, true));
        let y = s.take_prev_set(1).unwrap();
        let cp = 24.0 * 50.0 + 2.0;
        assert!(y <= cp && cp <= y + prev_view * 0.9, "y = {y}");
        // 先頭の近くのカーソルなら先頭のまま
        let mut s = MdSync::default();
        let src = SrcSnap { galley, gy0: 0.0, off: 0.0, view_h: gh + 10.0, content_h: gh, caret: 3, lines: None };
        s.note_src(1, src, false, true);
        s.note_prev(1, PrevSnap { blocks: vec![(0..6, 2.0, 22.0)], off: 0.0, view_h: prev_view, content_h: prev_h, rev: 7 }, false);
        assert!(!s.step(&text, 7, true));
    }

    #[test]
    fn doc_switch_resets_state() {
        let galley = galley_of("a
");
        let mut s = MdSync::default();
        let src = || SrcSnap { galley: galley.clone(), gy0: 0.0, off: 5.0, view_h: 50.0, content_h: 100.0, caret: 0, lines: None };
        s.note_src(1, src(), false, false);
        s.prev_set = Some(3.0);
        assert_eq!(s.take_prev_set(2), None);
        assert!(s.src.is_none());
    }

    /// ソースが主のとき、内容が縮んでプレビューのスクロール量が切り詰められても、主はソースのまま
    #[test]
    fn clamped_preview_keeps_source_the_leader() {
        let text: String = (0..60).map(|i| format!("line {i}\n")).collect();
        let galley = galley_of(&text);
        let gh = galley.size().y;
        let blocks: Vec<BlockPos> = (0..60).map(|i| (i * 8..i * 8 + 7, 24.0 * i as f32 + 2.0, 24.0 * i as f32 + 2.0 + 20.0)).collect();
        let prev = |off: f32, content_h: f32| PrevSnap { blocks: blocks.clone(), off, view_h: 200.0, content_h, rev: 7 };
        let mut s = MdSync::default();
        s.note_src(1, SrcSnap { galley: galley.clone(), gy0: 0.0, off: gh - 100.0, view_h: 100.0, content_h: gh, caret: 0, lines: None }, false, true);
        s.note_prev(1, prev(1270.0, 1470.0), true);
        assert_eq!(s.leader, Some(Side::Source));
        // 古い表示で内容が 22 縮み、egui がスクロール量を切り詰めた
        s.note_prev(1, prev(1248.0, 1448.0), false);
        assert_eq!(s.leader, Some(Side::Source), "切り詰めはユーザーの操作ではない");
        // 内容が元に戻れば、ソースの末尾に合わせて、プレビューも末尾へ
        s.note_prev(1, prev(1248.0, 1471.0), false);
        assert!(s.step(&text, 7, true));
        assert_eq!(s.take_prev_set(1), Some(1271.0));
        // 高さが変わらないフレームでの変化は、今までどおりユーザーの操作
        s.note_prev(1, prev(1000.0, 1471.0), false);
        assert_eq!(s.leader, Some(Side::Preview));
    }
}
