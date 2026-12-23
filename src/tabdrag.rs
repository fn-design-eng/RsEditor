//! タブをウィンドウの間で動かすドラッグ (Chrome 風) のための、画面の座標の計算と、
//! Win32 への薄い橋渡し。
//!
//! - 座標の計算 (`to_screen` `insertion_index` `topmost_bar_hit` `near_strip` `tear_placement` ...) は
//!   純粋な関数で、OS に触れない (単体テストできる)。座標はすべて「画面の物理ピクセル」
//!   (egui の点 × `pixels_per_point`)。モニターごとの DPI が違っても、物理ピクセルなら比べられる。
//! - OS に触れる部分は `Sys` に閉じ込めてある (カーソル位置・ボタンの状態・ウィンドウの移動・
//!   移動ループの取り消し)。アプリの本体は `Sys` だけを使うので、テストでは偽物 (`FakeSys`) に
//!   差し替えられる。本物の `WinSys` は薄く保ち、ロジックを持たせない。

use eframe::egui::{Pos2, Rect, Vec2};

/// タブの列の周りのこの幅 (点) の外へ出たら、ウィンドウから切り離す (元のウィンドウの列へは、
/// この幅の中まで来れば戻す)
pub const STRIP_MARGIN: f32 = 24.0;
/// 別のウィンドウの列へ入れたタブは、列の周りのこの幅 (点) の中にある間は、その列に入れたままにする
pub const KEEP_MARGIN: f32 = 4.0;

/// カーソル `p` が、タブの列 `bar` を上下左右に `margin` 広げた範囲の中にあるか (単位はどれも同じ)。
/// 範囲は左端・上端を含み、右端・下端を含まない (PDF手書きと同じ)
pub fn near_strip(p: Pos2, bar: Rect, margin: f32) -> bool {
    let r = bar.expand(margin);
    p.x >= r.min.x && p.x < r.max.x && p.y >= r.min.y && p.y < r.max.y
}

/// ウィンドウの中の矩形 (点。ウィンドウの左上が原点) を、画面の物理ピクセルへ直す。
/// `inner_pts` はウィンドウの内側 (クライアント領域) の画面上の位置 (点。egui の
/// `ViewportInfo::inner_rect`)
pub fn to_screen(inner_pts: Rect, ppp: f32, local: Rect) -> Rect {
    Rect::from_min_max(
        (inner_pts.min + local.min.to_vec2()) * ppp,
        (inner_pts.min + local.max.to_vec2()) * ppp,
    )
}

/// 挿入位置: ドラッグ中のタブを除いたタブ (`others` は各タブの左右の端) のうち、
/// 中心がカーソルの位置か、それより左にあるものの数。ドラッグ中のタブを入れた後のタブの位置は
/// 中心がカーソルの同じ側に残るので、カーソルを止めても位置が行き来しない
pub fn insertion_index(cursor_x: f32, others: &[(f32, f32)]) -> usize {
    others
        .iter()
        .filter(|(x0, x1)| (x0 + x1) / 2.0 <= cursor_x)
        .count()
}

/// タブ 1 つを並べ替えるときの行き先 (ほかのタブの間の位置)。`slots` はドラッグ中のタブも含めた
/// いまの並びの各タブの左右の端、`from` はドラッグ中のタブの位置、`left` はポインタに付けて描いている
/// ドラッグ中のタブの左端 (列の中に収めた位置)、`width` はその幅。
/// 右へは、ドラッグ中のタブの右端が隣のタブの左端からその幅の 6 割まで入ったら、左へは、左端が隣の
/// タブの右端からその幅の 6 割まで入ったら入れ替わる (半分より深く入るので、入れ替わった直後に
/// 同じ位置で元へ戻らない)
pub fn overlap_reorder_index(left: f32, width: f32, slots: &[(f32, f32)], from: usize) -> usize {
    let right = left + width;
    let others: Vec<(f32, f32)> = slots
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != from)
        .map(|(_, s)| *s)
        .collect();
    others
        .iter()
        .enumerate()
        .position(|(i, (x0, x1))| {
            let overlap = (x1 - x0) * 0.6;
            if i < from {
                left <= x1 - overlap
            } else {
                right < x0 + overlap
            }
        })
        .unwrap_or(others.len())
}

/// 重なり順 (Z オーダー) を考えた、タブの列の候補 1 つ分
#[derive(Clone, Debug)]
pub struct Cand {
    pub id: u64,
    /// ウィンドウのハンドル (まだ分からなければ 0)
    pub hwnd: isize,
    /// タブの列 (画面の物理ピクセル)
    pub bar: Rect,
    /// ウィンドウの外枠全体 (画面の物理ピクセル)。手前のウィンドウに隠れているかの判定に使う
    pub body: Rect,
}

/// カーソルの真下に見えているウィンドウのタブの列を選ぶ。`stack` は画面の上にある
/// (表示中で最小化されていない) トップレベルウィンドウのハンドルを、手前から奥へ並べたもの。
/// - `stack` に無いハンドルのウィンドウ (隠れている・最小化) は候補から外す
/// - 手前から順に、カーソルが外枠の中にある最初のウィンドウを選び、その列の上にあれば当たり
///   (手前のウィンドウに列が隠れていれば当たらない)
/// - ハンドルが分からないウィンドウは、並びが決められないので最も奥として扱う
/// - `stack` が空 (取得できなかった) なら、順序も除外も付けず、`cands` の順のまま
pub fn topmost_bar_hit(cursor: Pos2, cands: &[Cand], stack: &[isize]) -> Option<u64> {
    let mut v: Vec<(usize, &Cand)> = Vec::new();
    for c in cands {
        let rank = if stack.is_empty() {
            0
        } else if c.hwnd == 0 {
            usize::MAX
        } else if let Some(r) = stack.iter().position(|h| *h == c.hwnd) {
            r
        } else {
            continue;
        };
        v.push((rank, c));
    }
    v.sort_by_key(|(r, _)| *r); // 安定な並べ替え: 同順位は `cands` の順
    let top = v
        .iter()
        .find(|(_, c)| c.body.contains(cursor) || near_strip(cursor, c.bar, 0.0))?
        .1;
    // 列は `near_strip` と同じ範囲 (右端・下端を含まない): 戻ってきた位置と、入れた後に外れたかの
    // 判定を食い違わせない
    near_strip(cursor, top.bar, 0.0).then_some(top.id)
}

/// 運んでいるタブを、後ろに隠れたウィンドウの本文の上でこれだけ (秒) ほぼ止めると、そのウィンドウを
/// 前に出す (隠れていたタブの列へ入れられるようにする)
pub const BODY_HOVER_SECS: f64 = 0.45;
/// 「ほぼ止めている」とみなす動きの幅 (点。物理ピクセルにはウィンドウの倍率を掛ける)
pub const BODY_HOVER_TOLERANCE: f32 = 8.0;

/// カーソルの真下に見えているウィンドウ (タブの列か本文の上) を選ぶ。選び方は `topmost_bar_hit` と同じ
pub fn topmost_body_hit(cursor: Pos2, cands: &[Cand], stack: &[isize]) -> Option<u64> {
    let mut v: Vec<(usize, &Cand)> = Vec::new();
    for c in cands {
        let rank = if stack.is_empty() {
            0
        } else if c.hwnd == 0 {
            usize::MAX
        } else if let Some(r) = stack.iter().position(|h| *h == c.hwnd) {
            r
        } else {
            continue;
        };
        v.push((rank, c));
    }
    v.sort_by_key(|(r, _)| *r);
    v.iter()
        .find(|(_, c)| c.body.contains(cursor) || c.bar.contains(cursor))
        .map(|(_, c)| c.id)
}

/// 1 つのウィンドウの、画面上の位置の情報 (毎フレーム、そのウィンドウが公開する)
#[derive(Clone, Debug, PartialEq)]
pub struct WinGeom {
    /// ウィンドウの内側 (クライアント領域)。画面の物理ピクセル
    pub inner: Rect,
    /// 外枠の左上から内側の左上までの距離 (物理ピクセル。タイトルバーと枠の分)
    pub outer_offset: Vec2,
    pub ppp: f32,
    /// タブの列の範囲 (画面の物理ピクセル)
    pub bar: Rect,
    /// 各タブの (文書の id, 左端, 右端)。画面の物理ピクセルの x
    pub tabs: Vec<(u64, f32, f32)>,
}

impl WinGeom {
    /// 外枠の左上 (画面の物理ピクセル)
    pub fn outer_min(&self) -> Pos2 {
        self.inner.min - self.outer_offset
    }

    /// ドラッグ中の文書 `doc` を除いたタブの左右の端
    #[cfg(test)]
    pub fn other_tabs(&self, doc: u64) -> Vec<(f32, f32)> {
        self.tabs
            .iter()
            .filter(|(id, _, _)| *id != doc)
            .map(|(_, a, b)| (*a, *b))
            .collect()
    }
}

/// 切り離して作る新しいウィンドウの置き場所。
/// `outer_min` は外枠の左上 (画面の物理ピクセル)、`grab` は「カーソルが外枠の左上から
/// どれだけ離れているか」(以降、ウィンドウはこの距離を保ってカーソルに付いてくる)
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    pub outer_min: Pos2,
    pub grab: Vec2,
}

/// タブ `doc` を切り離すときの、新しいウィンドウの置き場所。新しいウィンドウの 1 つ目のタブが、
/// 元のウィンドウでつかんでいた位置のままカーソルの下に来るようにする
/// (縦は、タブの列の中央にカーソルが来る)
pub fn tear_placement(g: &WinGeom, cursor: Pos2, doc: u64) -> Option<Placement> {
    let (_, x0, x1) = *g.tabs.iter().find(|(id, _, _)| *id == doc)?;
    let grab_x = (cursor.x - x0).clamp(0.0, (x1 - x0).max(0.0));
    // 新しいウィンドウでは、1 つ目のタブがタブの列の左端のすぐ内側に来る
    let first_x = g.bar.left() + 4.0 * g.ppp;
    let inner_min = Pos2::new(
        cursor.x - grab_x - (first_x - g.inner.left()),
        cursor.y - (g.bar.center().y - g.inner.top()),
    );
    let outer_min = inner_min - g.outer_offset;
    Some(Placement {
        outer_min,
        grab: cursor - outer_min,
    })
}

/// ウィンドウごと動かすとき (タブが 1 つだけのとき) の、つかんだ位置
pub fn whole_window_grab(g: &WinGeom, cursor: Pos2) -> Vec2 {
    cursor - g.outer_min()
}

/// ドラッグ中にタイトル行とメニューを隠したウィンドウの、外枠 (= 内側。枠が無いので同じ)。
/// いま描かれているウィンドウ `g` から、タブの列が画面上で動かないように決める:
/// 左・右・下は内側のまま、上だけメニューの高さ `menu_px` (物理ピクセル) ぶん下げる
pub fn hidden_chrome_rect(g: &WinGeom, menu_px: f32) -> Rect {
    let top = (g.inner.top() + menu_px.max(0.0)).min(g.inner.bottom());
    Rect::from_min_max(Pos2::new(g.inner.left(), top), g.inner.max)
}

/// `tear_placement` の、タイトル行とメニューを隠す版: 新しいウィンドウは枠が無い
/// (`outer_min` は内側の左上と同じ) うえ、タブの列がウィンドウの一番上に来る。
/// 1 つ目のタブは、つかんでいた位置のままカーソルの下に来る (縦は、列の中央にカーソル)
pub fn tear_placement_hidden(g: &WinGeom, cursor: Pos2, doc: u64, menu_px: f32) -> Option<Placement> {
    let (_, x0, x1) = *g.tabs.iter().find(|(id, _, _)| *id == doc)?;
    let grab_x = (cursor.x - x0).clamp(0.0, (x1 - x0).max(0.0));
    let first_x = g.bar.left() + 4.0 * g.ppp;
    let outer_min = Pos2::new(
        cursor.x - grab_x - (first_x - g.inner.left()),
        cursor.y - (g.bar.center().y - g.inner.top() - menu_px.max(0.0)),
    );
    Some(Placement {
        outer_min,
        grab: cursor - outer_min,
    })
}

/// タイトル行と枠の太さ (物理ピクセル)。外枠の左上から内側の左上まで (`left` `top`)、
/// 内側の右下から外枠の右下まで (`right` `bottom`)
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Insets {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl Insets {
    /// 外枠の左上から内側の左上までの距離 `offset` から (右・下の枠は左の枠と同じ太さとみなす)
    pub fn from_offset(offset: Vec2) -> Self {
        Insets {
            left: offset.x,
            top: offset.y,
            right: offset.x,
            bottom: offset.x,
        }
    }

    pub fn scaled(self, k: f32) -> Self {
        Insets {
            left: self.left * k,
            top: self.top * k,
            right: self.right * k,
            bottom: self.bottom * k,
        }
    }
}

/// ウィンドウごと動かすとき (タブが 1 つだけのとき) の、タイトル行とメニューを隠した置き場所。
/// 運び始めたときにカーソルはタブの列から離れているので、そのまま付けるとタブがカーソルの下に
/// 来ない。つかんでいたタブ `doc` が、つかんだ位置のままカーソルの下に来る (横は、タブの中の
/// 位置を保つ。縦は、タブの列の中央にカーソル) ように置く。外枠 = 内側
pub fn whole_window_placement_hidden(g: &WinGeom, cursor: Pos2, doc: u64, menu_px: f32) -> Option<Placement> {
    let (_, x0, x1) = *g.tabs.iter().find(|(id, _, _)| *id == doc)?;
    let grab_x = (cursor.x - x0).clamp(0.0, (x1 - x0).max(0.0));
    let outer_min = Pos2::new(
        cursor.x - grab_x - (x0 - g.inner.left()),
        cursor.y - (g.bar.center().y - g.inner.top() - menu_px.max(0.0)),
    );
    Some(Placement {
        outer_min,
        grab: cursor - outer_min,
    })
}

/// 隠していたタイトル行とメニューを戻すときの、外枠の新しい位置と大きさ。
/// `hidden` は隠していたウィンドウの外枠 (= 内側)、`inner_size` は戻した後の内側の大きさ
/// (隠す前の大きさを、戻す先の DPI で物理ピクセルにしたもの。最小サイズで縮められなかった
/// 実測値は使わない)、`menu_px` と `insets` は戻す先の DPI のメニューの高さと枠の太さ。
/// タブの列を画面上のその場に残す: 内側の上端を、隠していた上端からメニューの高さぶん上へ置く。
/// `work` (ウィンドウのある画面の作業領域) の上端からはみ出すときは、大きさを変えずに、
/// はみ出したぶんだけ下へずらして画面内に収める
pub fn restore_rect(hidden: Rect, inner_size: Vec2, menu_px: f32, insets: Insets, work: Option<Rect>) -> Rect {
    let min = Pos2::new(
        hidden.left() - insets.left,
        hidden.top() - menu_px.max(0.0) - insets.top,
    );
    let size = Vec2::new(
        insets.left + inner_size.x + insets.right,
        insets.top + inner_size.y + insets.bottom,
    );
    let mut r = Rect::from_min_size(min, size);
    if let Some(w) = work {
        let over = w.top() - r.top();
        if over > 0.0 {
            r = r.translate(Vec2::new(0.0, over));
        }
    }
    r
}

/// カーソルに付いてくるウィンドウの、外枠の左上の目標 (画面の物理ピクセル)
pub fn follow_target(cursor: Pos2, grab: Vec2) -> (i32, i32) {
    let p = cursor - grab;
    (p.x.round() as i32, p.y.round() as i32)
}

/// ウィンドウごと運び始めたとき、つかんだタブをカーソルの下へ持ってくるのにかける秒数
pub const GLIDE_SECS: f64 = 0.1;

/// 運び始めてから `elapsed` 秒たったときの、カーソルと外枠の距離 (`grab`)。`from` (隠した瞬間の、
/// タブの列が画面上で動かない位置) から `to` (つかんだタブがカーソルの下に来る最終の位置) へ、
/// イーズアウト (初めは速く、だんだん遅く) でなめらかに近づく。戻り値の bool は、補間が終わった (`to` に着いた) か
pub fn glide_grab(from: Vec2, to: Vec2, elapsed: f64) -> (Vec2, bool) {
    let t = (elapsed / GLIDE_SECS).clamp(0.0, 1.0) as f32;
    if t >= 1.0 {
        return (to, true);
    }
    let e = 1.0 - (1.0 - t).powi(3);
    (from + (to - from) * e, false)
}

/// ドラッグの段階
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Phase {
    /// ウィンドウ `win` がタブを持ったまま、カーソルに付いてくる
    Carrying { win: u64 },
    /// 他のウィンドウ `target` のタブの列の中へ入れて動かしている
    Inserted { target: u64 },
}

/// アプリ全体で 1 つの、タブのドラッグの状態。ボタンを離すまで続く。
/// 掴んだウィンドウは OS のマウスの取り込みを失い、離したことを自分では知れないので、
/// 毎フレームカーソルとボタンを `Sys` で調べて進める
#[derive(Clone, Debug)]
pub struct DragSession {
    /// ドラッグしている文書の id
    pub doc: u64,
    pub phase: Phase,
    /// `Carrying` のときの、カーソルと外枠の左上の距離 (物理ピクセル)
    pub grab: Vec2,
    /// OS の移動ループを始めようとした回数と、最後に試した時刻 (秒)
    pub native_attempts: u32,
    pub last_attempt: f64,
    /// 最後に投函に失敗した時刻 (秒)。失敗が続いても、頼み直すのは 50ms おき
    /// (その間も、こちらでカーソルに付ける追従は続ける)
    pub last_failed: f64,
    /// ボタンを放したのに、OS の移動ループがまだ動いていると気づいた時刻 (秒)。ループが
    /// 自分で終わるのを待つ (取り消すと、OS はウィンドウをループを始めた位置へ戻してしまう)
    pub release_wait: Option<f64>,
    /// 待ち始めたときに分かっていた、放した位置 (解放の通知の位置)。待つ間に押し直されても
    /// (`real_release` は押すと消える)、この位置で判定する
    pub release_pos: Option<Pos2>,
    /// OS の移動ループが実際に動いたのを確かめたか
    pub native_seen: bool,
    /// ドラッグを始めた場所 (Esc で取り消したときに戻す先)。同じドラッグの中で切り離し直しても、
    /// 最初の場所のまま
    pub origin: Option<Origin>,
    /// タブをつかんだ位置 (タブの左端からカーソルまで。点。入れたウィンドウの倍率で物理ピクセルへ直す)。タブの列に入れている間は、
    /// タブをこの位置でカーソルに付けて描き、入れる位置はタブの中央で決める
    pub tab_grab: f32,
    /// 複数選択したタブをまとめて動かしているときの、そのタブ (並びの順。`doc` を含む)。
    /// 1 つだけなら空
    pub group: Vec<u64>,
}

impl DragSession {
    /// 動かしているタブ (並びの順)
    pub fn members(&self) -> Vec<u64> {
        if self.group.len() > 1 {
            self.group.clone()
        } else {
            vec![self.doc]
        }
    }
}

/// ドラッグしているタブを、つかんだ位置 `grab` のままカーソル `cursor_x` に付けたときの、タブの
/// 中央の x (`tab_w` はタブの幅。`grab` はタブの幅に収める)。入れる位置 (`insertion_index`) は、
/// カーソルではなくタブの中央で決める: タブが隣のタブの中央を越えたら入れ替わる
#[cfg(test)]
pub fn dragged_center(cursor_x: f32, grab: f32, tab_w: f32) -> f32 {
    cursor_x - grab.clamp(0.0, tab_w.max(0.0)) + tab_w / 2.0
}

/// ドラッグを始めた場所
#[derive(Clone, Debug, PartialEq)]
pub struct Origin {
    /// 元のウィンドウ
    pub win: u64,
    /// 始めたときの、元のウィンドウのタブの並び
    pub order: Vec<u64>,
    /// ウィンドウごと運んだ (タブを全部)
    pub whole: bool,
    /// 始めたときに選択していたタブ
    pub active: Option<u64>,
    /// 始めたときの複数選択 (無ければ空)
    pub sel: Vec<u64>,
    /// ウィンドウごと運んだときの、元の外枠 (画面の物理ピクセル)
    pub rect: Option<Rect>,
    /// ウィンドウごと運んだとき、元は最大化していた (取り消したら最大化し直す)
    pub maximized: bool,
}

/// 文書 `doc` を、始めたときの並び `order` での位置へ戻すときの挿入位置 (`cur` は、いまの元の
/// ウィンドウの、`doc` を除いたタブ)。`order` で `doc` の後ろにあったタブのうち、いま残っている
/// 最初のものの前へ。無ければ、前にあったタブのうち最後のものの後ろへ。どちらも無ければ末尾へ
pub fn restore_index(order: &[u64], doc: u64, cur: &[u64]) -> usize {
    let Some(i) = order.iter().position(|d| *d == doc) else {
        return cur.len();
    };
    let following = &order[i + 1..];
    if let Some(k) = cur.iter().position(|d| following.contains(d)) {
        return k;
    }
    let preceding = &order[..i];
    if let Some(k) = cur.iter().rposition(|d| preceding.contains(d)) {
        return k + 1;
    }
    cur.len()
}

/// OS に触れる部分。ここにはロジックを置かない
pub trait Sys: Send {
    /// 画面上のカーソルの位置 (物理ピクセル)
    fn cursor_pos(&self) -> Option<Pos2>;
    /// 主ボタン (左ボタン。左右を入れ替えていれば右) が押されているか
    fn primary_down(&self) -> bool;
    /// このスレッドが OS のウィンドウ移動ループの中か
    fn in_move_size(&self) -> bool;
    /// ウィンドウ (`hwnd`) の外枠の左上を (x, y) へ動かす (大きさ・重なり・フォーカスはそのまま)
    fn set_window_pos(&self, hwnd: isize, x: i32, y: i32);
    /// ウィンドウ (`hwnd`) の外枠の左上を (x, y) へ動かし、内側 (クライアント領域) の大きさを
    /// `cw` x `ch` (物理ピクセル) にする (重なり・フォーカスはそのまま)。隠れた予備のウィンドウを、
    /// 表示する前に元のウィンドウと同じ大きさにするのに使う
    fn set_window_rect(&self, hwnd: isize, x: i32, y: i32, cw: i32, ch: i32);
    /// ウィンドウ `hwnd` の移動ループを終わらせる (`WM_CANCELMODE`。Chromium と同じ方法)
    fn cancel_move_loop(&self, hwnd: isize);
    /// いまキーボードフォーカスのあるウィンドウのハンドル (トップレベル)。無ければ 0。
    /// eframe は ROOT 以外のウィンドウのハンドルを渡さないので、フォーカスのあるウィンドウの
    /// 描画の中で呼んで、そのウィンドウのハンドルとして使う
    fn focused_hwnd(&self) -> isize;
    /// 画面の上にある (表示中で最小化されていない) トップレベルウィンドウのハンドルを、
    /// 手前から奥の順に返す。取得できなければ空
    fn window_stack(&self) -> Vec<isize>;
    /// このスレッドのトップレベルウィンドウのうち、タイトルが `title` に等しいものの
    /// ハンドル (無ければ 0)。eframe は ROOT 以外のウィンドウのハンドルを渡さず、隠れて
    /// いるウィンドウはフォーカスも持たない (`focused_hwnd` が使えない) ので、作るときに
    /// 一意なタイトル (`title_marker`) を付けておき、最初の描画でここから見つける
    fn find_window_by_title(&self, title: &str) -> isize;
    /// 隠れているウィンドウ (`hwnd`) を、位置・大きさ・重なりはそのままで表示して前面に出す
    /// (`SetWindowPos` + `SWP_SHOWWINDOW`)。先に `set_window_pos` で置いておけば、
    /// 最初に見える位置が正しい
    fn show_window(&self, hwnd: isize);
    /// ウィンドウ (`hwnd`) を、アクティブにも前面にもせず隠す (`SetWindowPos` + `SWP_HIDEWINDOW` +
    /// `SWP_NOACTIVATE`)。`ShowWindow(SW_HIDE)` は、隠すウィンドウがアクティブだと、重なり順で次の
    /// ウィンドウ (切り離し元など) を勝手にアクティブにして前面へ出してしまうので、それを避ける。
    /// ドラッグ中に空になった運搬用のウィンドウを、壊さずに預かる (`Core::park_carried`) のに使う
    fn hide_window(&self, hwnd: isize);
    /// 閉じるウィンドウ (`hwnd`) を、すぐ画面から消す (`ShowWindow(SW_HIDE)`)。`hide_window` と違い、
    /// アクティブなウィンドウなら Windows が次のウィンドウを自然にアクティブにする (閉じるときは
    /// それが望ましい)。eframe がウィンドウを壊すまでの間に、背景色だけの黒い画面が見えないようにする
    fn hide_closing_window(&self, hwnd: isize);
    /// ウィンドウ (`hwnd`) を、アクティブにせず、重なり順でウィンドウ `above` のすぐ後ろへ出す
    /// (`above` が 0 なら一番手前へ)。運んでいるウィンドウ (`above`) の後ろに隠れた結合先を、
    /// 運んでいるウィンドウより手前には出さずに見えるようにする。アクティブにしないので、
    /// 運んでいるウィンドウの OS の移動ループは途切れない
    fn raise_behind(&self, hwnd: isize, above: isize);
    /// ウィンドウ (`hwnd`) が最小化されていれば元の大きさに戻す (`IsIconic` + `ShowWindow(SW_RESTORE)`)。
    /// winit の `focus_window` は最小化中のウィンドウには何もしないので、ユーザーの操作で
    /// ウィンドウを前面に出すときは、先にこれで戻してから `Focus` を送る (`Core::raise_window`)
    fn restore_window(&self, hwnd: isize);
    /// OS のウィンドウ移動ループを始める (`ReleaseCapture` + `WM_NCLBUTTONDOWN(HTCAPTION)` の投函。
    /// winit の `drag_window` と同じ中身だが、フォーカスを待たず、egui の命令の往復も要らない)。
    /// 投函するだけなので、ループは外側のメッセージポンプから動く。
    /// OS は、投函したときのカーソルの位置を基準にして、そこからの動きの分だけウィンドウを動かす。
    /// そのため、同じカーソルの位置で、ウィンドウの外枠の左上を (カーソル - `grab`) に置いてから
    /// 投函する (別々に読むと、その間の動きの分だけ、ウィンドウがずれたまま運ばれる)。
    /// 投函できたら true。カーソルが読めない・置けないときは、何もせず false。
    /// 置いた後で投函に失敗したときも false (ウィンドウは置いた位置のまま)
    fn start_move_loop(&self, hwnd: isize, grab: Vec2) -> bool;
    /// ウィンドウ (`hwnd`) が実在し、表示されているか (`IsWindowVisible`。最小化中も true)。
    /// 無効なハンドルは false。ホストの見張り (`Core::watchdog_tick`) が使う
    fn is_visible(&self, hwnd: isize) -> bool;
    /// ウィンドウ (`hwnd`) のタイトルバーの文字列を設定する (`SetWindowTextW`)。隠れたウィンドウを
    /// 表示する直前に、内部の識別用の印から本当のタイトルへ置き換えるのに使う
    fn set_title(&self, hwnd: isize, title: &str);
    /// 画面の点 `p` (物理ピクセル) を実際に覆っている、いちばん手前のトップレベルウィンドウの
    /// ハンドル。`exclude` (運ばれているウィンドウ) は除く。表示中・最小化でない・マウスを
    /// 通す (`WS_EX_TRANSPARENT`) でないウィンドウだけを、Z オーダーで手前から調べる。
    /// 該当が無い・取得できなければ 0
    fn window_at(&self, p: Pos2, exclude: isize) -> isize;
    /// ウィンドウ (`hwnd`) の外枠 (`GetWindowRect`。画面の物理ピクセル)。無効なハンドルなら None
    fn window_rect(&self, hwnd: isize) -> Option<Rect>;
    /// ウィンドウ (`hwnd`) の外枠を `r` (画面の物理ピクセル) にする (重なり・フォーカスはそのまま)。
    /// `set_window_rect` が内側の大きさで合わせるのと違い、外枠そのものを指定するので、枠の有無
    /// (winit の `set_decorations` が、これから反映される途中でもよい: 反映は外枠を変えない) に
    /// 左右されない。別の DPI のモニターへ移って大きさが変わったときは、読み戻して合わせ直す
    fn set_window_outer(&self, hwnd: isize, r: Rect);
    /// 画面の点 `p` があるモニターの作業領域 (タスクバーを除く。物理ピクセル)。取得できなければ None
    fn work_area(&self, p: Pos2) -> Option<Rect>;
    /// ウィンドウ (`hwnd`) の、いまの DPI の倍率 (96 dpi = 1.0)。取得できなければ None
    fn window_scale(&self, hwnd: isize) -> Option<f32>;
    /// ウィンドウ (`hwnd`) の、枠のあるときのタイトル行・枠の太さを、いまの DPI で
    /// (`AdjustWindowRectExForDpi`)。取得できなければ None
    fn frame_insets(&self, hwnd: isize) -> Option<Insets>;
    /// Esc キーがいま押されているか (`GetAsyncKeyState`)。運び始めの補間の間は、まだ OS の
    /// 移動ループが無く、OS による取り消しが届かないので、ドラッグ側で Esc を受け取るのに使う
    fn escape_down(&self) -> bool;
    /// 最大化しているウィンドウ (`hwnd`) の、元に戻したときの外枠 (`GetWindowPlacement` の
    /// `rcNormalPosition` を、画面の座標に直したもの)。取得できなければ None
    fn normal_rect(&self, hwnd: isize) -> Option<Rect>;
    /// 最大化しているウィンドウ (`hwnd`) を、元の大きさへ戻す (`ShowWindow(SW_RESTORE)`)。
    /// 最大化から運び出すときに使う (この後で `set_window_outer` で置き直す)
    fn unmaximize(&self, hwnd: isize);
    /// ウィンドウ `hwnd` をクロークする (`on`) / 解く (DWM: 表示したまま画面に映さない)。
    /// 着地先を、新しい大きさで描き終えるまで映さないために使う (白い一瞬・古い大きさの絵を見せない)
    /// 成功したら true
    fn cloak(&self, hwnd: isize, on: bool) -> bool;
    /// ウィンドウ `hwnd` の幅を 1 ピクセル変える (呼ぶたびに広げる・戻すを交互に。位置・重なり順・
    /// アクティブは変えない)。ホストの更新を先に回すために使う: winit は 1 回の巡回で描き直し
    /// (`WM_PAINT`) を 1 つしか配らず、描き直しを続ける他のウィンドウが先に選ばれ続けると、
    /// ホストの番が秒単位で来ない (`RedrawWindow` で知らせても同じ列に並ぶだけ)。大きさが
    /// 変わった知らせ (`WM_SIZE`) なら、eframe はそのウィンドウをその場で描く (`RepaintNow`)
    fn kick_paint(&self, hwnd: isize);
    /// ディスプレイの構成 (並びと解像度) の印。抜き差しや解像度の変更で変わる (拡大率は含まない)
    fn display_layout(&self) -> u64;
    /// このスレッドの OS の移動ループが動かしている (大きさを変えている) ウィンドウのハンドル。無ければ 0
    fn moving_hwnd(&self) -> isize;
    /// ウィンドウ (`hwnd`) を画面の端などに並べている (スナップ) か (`IsWindowArranged`)
    fn is_snapped(&self, hwnd: isize) -> bool;
}

/// タブの列の当たり (`topmost_bar_hit`) が決まった後の最終確認: カーソルの真上を実際に覆っている
/// ウィンドウ `top` (`Sys::window_at`) が、結合先のウィンドウ `target_hwnd` 以外 (別のアプリの
/// ウィンドウなど) なら true (結合してはいけない)。どちらかのハンドルが分からなければ確かめ
/// られないので false
pub fn covered_by_other(top: isize, target_hwnd: isize) -> bool {
    top != 0 && target_hwnd != 0 && top != target_hwnd
}

/// 新しいウィンドウ (番号 `id`) を作るときのタイトル。他のウィンドウと重ならない印で、
/// 最初の描画で本当のタイトル (文書の名前) に置き換わる。`Sys::find_window_by_title` で
/// ウィンドウのハンドルを見つけるのに使う
pub fn title_marker(app: &str, version: &str, id: u64) -> String {
    format!("{app} v{version} \u{200B}#{id}")
}

#[cfg(windows)]
pub struct WinSys;

/// DWM に隠されている (別の仮想デスクトップにある・中断中のアプリなど) ウィンドウか。
/// そのようなウィンドウは `IsWindowVisible` が真でも、画面には見えていない
#[cfg(windows)]
fn is_cloaked(hwnd: isize) -> bool {
    use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    let mut cloaked: u32 = 0;
    // SAFETY: 4 バイトの書き込み先を渡すだけ (無効なハンドルなら失敗するだけで、0 のまま)
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as _,
            &mut cloaked as *mut u32 as *mut core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        )
    };
    hr >= 0 && cloaked != 0
}

#[cfg(windows)]
impl Sys for WinSys {
    fn is_visible(&self, hwnd: isize) -> bool {
        use windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible;
        // SAFETY: ハンドルを読むだけ (無効なハンドルなら 0)
        hwnd != 0 && unsafe { IsWindowVisible(hwnd) } != 0
    }

    fn cursor_pos(&self) -> Option<Pos2> {
        use windows_sys::Win32::Foundation::POINT;
        use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let mut p = POINT { x: 0, y: 0 };
        // SAFETY: 有効な POINT へ書き込ませるだけ
        if unsafe { GetCursorPos(&mut p) } != 0 {
            Some(Pos2::new(p.x as f32, p.y as f32))
        } else {
            None
        }
    }

    fn primary_down(&self) -> bool {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_SWAPBUTTON};
        // GetAsyncKeyState は物理ボタンの状態を返すので、左右の入れ替えを考慮する
        // SAFETY: 引数を読むだけ
        unsafe {
            let vk = if GetSystemMetrics(SM_SWAPBUTTON) != 0 {
                VK_RBUTTON
            } else {
                VK_LBUTTON
            };
            (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0
        }
    }

    fn in_move_size(&self) -> bool {
        use windows_sys::Win32::System::Threading::GetCurrentThreadId;
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetGUIThreadInfo, GUITHREADINFO};
        // GUI_INMOVESIZE
        const IN_MOVE_SIZE: u32 = 0x0000_0002;
        // SAFETY: cbSize を設定した GUITHREADINFO を渡すだけ
        unsafe {
            let mut info: GUITHREADINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
            GetGUIThreadInfo(GetCurrentThreadId(), &mut info) != 0 && info.flags & IN_MOVE_SIZE != 0
        }
    }

    fn moving_hwnd(&self) -> isize {
        use windows_sys::Win32::System::Threading::GetCurrentThreadId;
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetGUIThreadInfo, GUITHREADINFO};
        // SAFETY: cbSize を設定した GUITHREADINFO を渡すだけ
        unsafe {
            let mut info: GUITHREADINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
            if GetGUIThreadInfo(GetCurrentThreadId(), &mut info) != 0 {
                info.hwndMoveSize
            } else {
                0
            }
        }
    }

    fn display_layout(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        use windows_sys::Win32::Foundation::{BOOL, LPARAM, RECT};
        use windows_sys::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR};
        // SAFETY: `lp` は、下の呼び出しが渡す Vec (列挙が終わるまで生きている)。`r` は OS が渡す有効な RECT
        unsafe extern "system" fn cb(_: HMONITOR, _: HDC, r: *mut RECT, lp: LPARAM) -> BOOL {
            let r = &*r;
            (*(lp as *mut Vec<[i32; 4]>)).push([r.left, r.top, r.right, r.bottom]);
            1
        }
        let mut v: Vec<[i32; 4]> = Vec::new();
        // SAFETY: 列挙は同期的に終わるので、`v` への書き込みは呼び出しの間だけ
        unsafe {
            EnumDisplayMonitors(0, std::ptr::null(), Some(cb), &mut v as *mut _ as LPARAM);
        }
        v.sort_unstable();
        let mut h = std::collections::hash_map::DefaultHasher::new();
        v.hash(&mut h);
        h.finish()
    }

    fn is_snapped(&self, hwnd: isize) -> bool {
        use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
        type Arranged = unsafe extern "system" fn(isize) -> i32;
        // 古い Windows 10 には無いので、名前で探す (無ければ、いつも false)
        static F: std::sync::OnceLock<Option<Arranged>> = std::sync::OnceLock::new();
        // SAFETY: user32.dll は読み込み済み。見つかった関数の型は `BOOL IsWindowArranged(HWND)`
        let f = F.get_or_init(|| unsafe {
            let p = GetProcAddress(GetModuleHandleA(c"user32.dll".as_ptr().cast()), c"IsWindowArranged".as_ptr().cast())?;
            Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, Arranged>(p))
        });
        // SAFETY: ハンドルを読むだけ (無効なハンドルなら 0)
        hwnd != 0 && f.is_some_and(|f| unsafe { f(hwnd) } != 0)
    }

    fn set_window_pos(&self, hwnd: isize, x: i32, y: i32) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SetWindowPos, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
        };
        // SAFETY: 大きさ・重なり・フォーカスを変えずに位置だけ動かす。無効なハンドルなら失敗するだけ
        unsafe {
            SetWindowPos(hwnd, 0, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }

    fn set_window_rect(&self, hwnd: isize, x: i32, y: i32, cw: i32, ch: i32) {
        use windows_sys::Win32::Foundation::RECT;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetClientRect, GetWindowRect, SetWindowPos, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
        };
        // SAFETY: 有効な RECT へ書き込ませるだけ。無効なハンドルなら失敗するので何もしない
        unsafe {
            // 先に、隠れたまま目的の位置へ動かす (大きさはそのまま)。別の DPI のモニターへ移ると、
            // その場で (同期的に) WM_DPICHANGED が処理され、枠の太さが変わるので、
            // 外枠の分は移った後で測り直してから、大きさと位置を合わせる
            SetWindowPos(hwnd, 0, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            // 大きさを変えたことで、ウィンドウの大半が別の DPI のモニターへ移り、そこで初めて
            // WM_DPICHANGED が起きることもある (モニターの境界付近)。そのため、設定した後に
            // 読み戻し、内側の大きさがずれていれば、確定した DPI の枠の太さで合わせ直す (最大 3 回)
            for _ in 0..3 {
                let mut wr: RECT = std::mem::zeroed();
                let mut cr: RECT = std::mem::zeroed();
                if GetWindowRect(hwnd, &mut wr) == 0 || GetClientRect(hwnd, &mut cr) == 0 {
                    return;
                }
                let (cur_w, cur_h) = (cr.right - cr.left, cr.bottom - cr.top);
                if cur_w == cw && cur_h == ch && wr.left == x && wr.top == y {
                    return;
                }
                // 外枠 (タイトルバー・枠) の分を足して、内側が cw x ch になる外枠の大きさにする
                let dx = (wr.right - wr.left) - cur_w;
                let dy = (wr.bottom - wr.top) - cur_h;
                SetWindowPos(hwnd, 0, x, y, cw + dx, ch + dy, SWP_NOZORDER | SWP_NOACTIVATE);
            }
        }
    }

    fn window_rect(&self, hwnd: isize) -> Option<Rect> {
        use windows_sys::Win32::Foundation::RECT;
        use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect;
        // SAFETY: 有効な RECT へ書き込ませるだけ (無効なハンドルなら失敗する)
        unsafe {
            let mut r: RECT = std::mem::zeroed();
            if hwnd == 0 || GetWindowRect(hwnd, &mut r) == 0 {
                return None;
            }
            Some(Rect::from_min_max(
                Pos2::new(r.left as f32, r.top as f32),
                Pos2::new(r.right as f32, r.bottom as f32),
            ))
        }
    }

    fn set_window_outer(&self, hwnd: isize, r: Rect) {
        use windows_sys::Win32::Foundation::RECT;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetWindowRect, SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER,
        };
        let (x, y) = (r.left().round() as i32, r.top().round() as i32);
        let (w, h) = (r.width().round() as i32, r.height().round() as i32);
        // SAFETY: 有効な RECT へ書き込ませるだけ。無効なハンドルなら失敗するので何もしない。
        // 別の DPI のモニターへ移ると WM_DPICHANGED で大きさが変わりうるので、読み戻して最大 3 回合わせる
        unsafe {
            for _ in 0..3 {
                SetWindowPos(hwnd, 0, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
                let mut cur: RECT = std::mem::zeroed();
                if GetWindowRect(hwnd, &mut cur) == 0 {
                    return;
                }
                if cur.left == x && cur.top == y && cur.right - cur.left == w && cur.bottom - cur.top == h {
                    return;
                }
            }
        }
    }

    fn window_scale(&self, hwnd: isize) -> Option<f32> {
        use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
        // SAFETY: ハンドルを読むだけ (無効なハンドルなら 0)
        let dpi = if hwnd == 0 { 0 } else { unsafe { GetDpiForWindow(hwnd) } };
        (dpi != 0).then(|| dpi as f32 / 96.0)
    }

    fn escape_down(&self) -> bool {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE};
        // SAFETY: 引数を読むだけ
        unsafe { (GetAsyncKeyState(VK_ESCAPE as i32) as u16 & 0x8000) != 0 }
    }

    fn frame_insets(&self, hwnd: isize) -> Option<Insets> {
        use windows_sys::Win32::Foundation::RECT;
        use windows_sys::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowLongW, GWL_EXSTYLE, GWL_STYLE};
        if hwnd == 0 {
            return None;
        }
        // SAFETY: ハンドルを読み、有効な RECT へ書き込ませるだけ
        unsafe {
            let dpi = GetDpiForWindow(hwnd);
            if dpi == 0 {
                return None;
            }
            let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
            let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
            if AdjustWindowRectExForDpi(&mut r, style, 0, ex, dpi) == 0 {
                return None;
            }
            Some(Insets {
                left: -r.left as f32,
                top: -r.top as f32,
                right: r.right as f32,
                bottom: r.bottom as f32,
            })
        }
    }

    fn work_area(&self, p: Pos2) -> Option<Rect> {
        use windows_sys::Win32::Foundation::POINT;
        use windows_sys::Win32::Graphics::Gdi::{
            GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
        };
        // SAFETY: cbSize を設定した MONITORINFO へ書き込ませるだけ
        unsafe {
            let pt = POINT { x: p.x.round() as i32, y: p.y.round() as i32 };
            let m = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
            if m == 0 {
                return None;
            }
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(m, &mut info) == 0 {
                return None;
            }
            let w = info.rcWork;
            Some(Rect::from_min_max(
                Pos2::new(w.left as f32, w.top as f32),
                Pos2::new(w.right as f32, w.bottom as f32),
            ))
        }
    }

    fn cancel_move_loop(&self, hwnd: isize) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CANCELMODE};
        // SAFETY: メッセージを投函するだけ (無効なハンドルなら失敗するだけ)
        unsafe {
            PostMessageW(hwnd, WM_CANCELMODE, 0, 0);
        }
    }

    fn focused_hwnd(&self) -> isize {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetFocus;
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetAncestor, GA_ROOT};
        // SAFETY: 引数なし / ハンドルを読むだけ
        unsafe {
            let h = GetFocus();
            if h == 0 {
                0
            } else {
                GetAncestor(h, GA_ROOT)
            }
        }
    }

    fn window_stack(&self) -> Vec<isize> {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetTopWindow, GetWindow, IsIconic, IsWindowVisible, GW_HWNDNEXT,
        };
        let mut out = Vec::new();
        // SAFETY: ハンドルを読むだけ。無効になったハンドルなら 0 が返って終わる
        unsafe {
            let mut h = GetTopWindow(0);
            // 万一の無限ループを避ける上限
            let mut guard = 0;
            while h != 0 && guard < 8192 {
                if IsWindowVisible(h) != 0 && IsIconic(h) == 0 && !is_cloaked(h) {
                    out.push(h);
                }
                h = GetWindow(h, GW_HWNDNEXT);
                guard += 1;
            }
        }
        out
    }

    fn set_title(&self, hwnd: isize, title: &str) {
        use windows_sys::Win32::UI::WindowsAndMessaging::SetWindowTextW;
        let mut w: Vec<u16> = title.encode_utf16().collect();
        w.push(0);
        // SAFETY: 終端付きの UTF-16 を渡すだけ (無効なハンドルなら失敗するだけ)
        unsafe {
            SetWindowTextW(hwnd, w.as_ptr());
        }
    }

    fn window_at(&self, p: Pos2, exclude: isize) -> isize {
        use windows_sys::Win32::Foundation::RECT;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetTopWindow, GetWindow, GetWindowLongW, GetWindowRect, IsIconic, IsWindowVisible,
            GWL_EXSTYLE, GW_HWNDNEXT, WS_EX_TRANSPARENT,
        };
        let (px, py) = (p.x.round() as i32, p.y.round() as i32);
        // SAFETY: ハンドルを読むだけ。無効になったハンドルなら 0 が返って終わる
        unsafe {
            let mut h = GetTopWindow(0);
            let mut guard = 0;
            while h != 0 && guard < 8192 {
                if h != exclude && IsWindowVisible(h) != 0 && IsIconic(h) == 0 && !is_cloaked(h) {
                    let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
                    let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                    if ex & WS_EX_TRANSPARENT == 0
                        && GetWindowRect(h, &mut r) != 0
                        && px >= r.left
                        && px < r.right
                        && py >= r.top
                        && py < r.bottom
                    {
                        return h;
                    }
                }
                h = GetWindow(h, GW_HWNDNEXT);
                guard += 1;
            }
        }
        0
    }

    fn find_window_by_title(&self, title: &str) -> isize {
        use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM};
        use windows_sys::Win32::System::Threading::GetCurrentThreadId;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            EnumThreadWindows, GetWindowTextLengthW, GetWindowTextW,
        };
        struct Search {
            want: Vec<u16>,
            found: isize,
        }
        unsafe extern "system" fn cb(h: HWND, lp: LPARAM) -> BOOL {
            // SAFETY: `lp` は下で渡した `Search` へのポインタ (列挙の間だけ有効)
            let s = &mut *(lp as *mut Search);
            let len = GetWindowTextLengthW(h);
            if len < 0 || len as usize != s.want.len() {
                return 1;
            }
            let mut buf = vec![0u16; len as usize + 1];
            let n = GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32);
            if n as usize == s.want.len() && buf[..n as usize] == s.want[..] {
                s.found = h;
                return 0; // 見つかった: 列挙をやめる
            }
            1
        }
        let mut s = Search {
            want: title.encode_utf16().collect(),
            found: 0,
        };
        // SAFETY: 列挙の間だけ有効な `s` を渡す。コールバックはこのスレッドの中で同期的に呼ばれる
        unsafe {
            EnumThreadWindows(GetCurrentThreadId(), Some(cb), &mut s as *mut Search as LPARAM);
        }
        s.found
    }

    fn show_window(&self, hwnd: isize) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SetWindowPos, HWND_TOP, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
        };
        // SAFETY: 位置・大きさは変えずに表示して前面に出す。無効なハンドルなら失敗するだけ
        unsafe {
            SetWindowPos(hwnd, HWND_TOP, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW);
        }
    }

    fn kick_paint(&self, hwnd: isize) {
        use windows_sys::Win32::Foundation::RECT;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetWindowRect, SetWindowPos, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER,
            SWP_NOZORDER,
        };
        let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        // SAFETY: 大きさを読んで、幅を 1 ピクセル変えるだけ。無効なハンドルなら失敗するだけ
        unsafe {
            if GetWindowRect(hwnd, &mut r) == 0 {
                return;
            }
            let w = r.right - r.left;
            let h = (r.bottom - r.top).max(1);
            let nw = if w % 2 == 0 { w + 1 } else { (w - 1).max(2) };
            SetWindowPos(
                hwnd,
                0,
                0,
                0,
                nw,
                h,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_NOACTIVATE,
            );
        }
    }

    fn cloak(&self, hwnd: isize, on: bool) -> bool {
        use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_CLOAK};
        let v: i32 = on as i32;
        // SAFETY: 4 バイトの BOOL を渡すだけ。無効なハンドルなら失敗するだけ
        let hr = unsafe {
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_CLOAK as u32,
                &v as *const i32 as *const core::ffi::c_void,
                std::mem::size_of::<i32>() as u32,
            )
        };
        hr >= 0
    }

    fn hide_window(&self, hwnd: isize) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SetWindowPos, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
        };
        // SAFETY: 位置・大きさ・重なりは変えず、アクティブにもせずに隠すだけ。無効なハンドルなら失敗するだけ
        unsafe {
            SetWindowPos(
                hwnd,
                0,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_HIDEWINDOW,
            );
        }
    }

    fn raise_behind(&self, hwnd: isize, above: isize) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SetWindowPos, HWND_TOP, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        };
        if hwnd == 0 {
            return;
        }
        let after = if above != 0 { above } else { HWND_TOP };
        // SAFETY: 位置・大きさは変えず、アクティブにもせずに重なり順だけを変える。無効なハンドルなら失敗するだけ
        unsafe {
            SetWindowPos(hwnd, after, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
    }

    fn hide_closing_window(&self, hwnd: isize) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};
        if hwnd == 0 {
            return;
        }
        // SAFETY: 隠すだけ。無効なハンドルなら失敗するだけ
        unsafe {
            ShowWindow(hwnd, SW_HIDE);
        }
    }

    fn normal_rect(&self, hwnd: isize) -> Option<Rect> {
        use windows_sys::Win32::Graphics::Gdi::{
            GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowPlacement, WINDOWPLACEMENT};
        if hwnd == 0 {
            return None;
        }
        // SAFETY: 長さを設定した WINDOWPLACEMENT へ書き込ませるだけ (無効なハンドルなら失敗する)
        unsafe {
            let mut wp: WINDOWPLACEMENT = std::mem::zeroed();
            wp.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
            if GetWindowPlacement(hwnd, &mut wp) == 0 {
                return None;
            }
            let r = wp.rcNormalPosition;
            if r.right <= r.left || r.bottom <= r.top {
                return None;
            }
            // 位置は作業領域の座標 (タスクバーが上・左にあると、その分ずれる): ウィンドウのある
            // モニターの、作業領域とモニターの左上の差を足して、画面の座標にする
            let (mut dx, mut dy) = (0, 0);
            let m = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            if m != 0 {
                let mut info: MONITORINFO = std::mem::zeroed();
                info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
                if GetMonitorInfoW(m, &mut info) != 0 {
                    dx = info.rcWork.left - info.rcMonitor.left;
                    dy = info.rcWork.top - info.rcMonitor.top;
                }
            }
            Some(Rect::from_min_max(
                Pos2::new((r.left + dx) as f32, (r.top + dy) as f32),
                Pos2::new((r.right + dx) as f32, (r.bottom + dy) as f32),
            ))
        }
    }

    fn unmaximize(&self, hwnd: isize) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{IsZoomed, ShowWindow, SW_RESTORE};
        if hwnd == 0 {
            return;
        }
        // SAFETY: 最大化しているときだけ元に戻す。無効なハンドルなら IsZoomed が 0 を返して何もしない
        unsafe {
            if IsZoomed(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            }
        }
    }

    fn restore_window(&self, hwnd: isize) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{IsIconic, ShowWindow, SW_RESTORE};
        if hwnd == 0 {
            return;
        }
        // SAFETY: 最小化されているときだけ元に戻す。無効なハンドルなら IsIconic が 0 を返して何もしない
        unsafe {
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            }
        }
    }

    fn start_move_loop(&self, hwnd: isize, grab: Vec2) -> bool {
        use windows_sys::Win32::Foundation::POINT;
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetCursorPos, PostMessageW, SetWindowPos, HTCAPTION, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
            WM_NCLBUTTONDOWN,
        };
        // SAFETY: 有効な POINT へ書き込ませ、位置を変え、メッセージを投函するだけ (無効なハンドルなら失敗するだけ)
        unsafe {
            let mut p = POINT { x: 0, y: 0 };
            if GetCursorPos(&mut p) == 0 {
                return false;
            }
            // 基準になるカーソルの位置と、ウィンドウの位置を揃える
            let (x, y) = follow_target(Pos2::new(p.x as f32, p.y as f32), grab);
            if SetWindowPos(hwnd, 0, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE) == 0 {
                return false;
            }
            // 元のウィンドウが持っているマウスの取り込みを外す (winit の drag_window と同じ)
            ReleaseCapture();
            // lparam は画面座標の (x, y) を 16 ビットずつ詰めたもの
            let lparam = ((p.x as i16 as u16 as u32) | ((p.y as i16 as u16 as u32) << 16)) as isize;
            PostMessageW(hwnd, WM_NCLBUTTONDOWN, HTCAPTION as usize, lparam) != 0
        }
    }
}

/// 何もしない `Sys` (Windows 以外)
#[cfg(not(windows))]
pub struct WinSys;

#[cfg(not(windows))]
impl Sys for WinSys {
    fn cursor_pos(&self) -> Option<Pos2> {
        None
    }
    fn primary_down(&self) -> bool {
        false
    }
    fn in_move_size(&self) -> bool {
        false
    }
    fn set_window_pos(&self, _: isize, _: i32, _: i32) {}
    fn set_window_rect(&self, _: isize, _: i32, _: i32, _: i32, _: i32) {}
    fn cancel_move_loop(&self, _: isize) {}
    fn moving_hwnd(&self) -> isize {
        0
    }
    fn display_layout(&self) -> u64 {
        0
    }
    fn is_snapped(&self, _: isize) -> bool {
        false
    }
    fn focused_hwnd(&self) -> isize {
        0
    }
    fn window_stack(&self) -> Vec<isize> {
        Vec::new()
    }
    fn find_window_by_title(&self, _: &str) -> isize {
        0
    }
    fn show_window(&self, _: isize) {}
    fn hide_window(&self, _: isize) {}
    fn raise_behind(&self, _: isize, _: isize) {}
    fn normal_rect(&self, _: isize) -> Option<Rect> {
        None
    }
    fn unmaximize(&self, _: isize) {}
    fn cloak(&self, _: isize, _: bool) -> bool {
        false
    }
    fn kick_paint(&self, _: isize) {}
    fn hide_closing_window(&self, _: isize) {}
    fn restore_window(&self, _: isize) {}
    fn start_move_loop(&self, _: isize, _: Vec2) -> bool {
        false
    }
    fn is_visible(&self, _: isize) -> bool {
        true
    }
    fn set_title(&self, _: isize, _: &str) {}
    fn window_at(&self, _: Pos2, _: isize) -> isize {
        0
    }
    fn window_rect(&self, _: isize) -> Option<Rect> {
        None
    }
    fn set_window_outer(&self, _: isize, _: Rect) {}
    fn work_area(&self, _: Pos2) -> Option<Rect> {
        None
    }
    fn window_scale(&self, _: isize) -> Option<f32> {
        None
    }
    fn frame_insets(&self, _: isize) -> Option<Insets> {
        None
    }
    fn escape_down(&self) -> bool {
        false
    }
}

/// テスト用の偽物。状態は共有されていて、テストの側から書き換えられる
#[cfg(test)]
pub mod fake {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    pub struct FakeState {
        /// `cloak` が失敗する (hwnd, on)
        pub cloak_fails: Vec<(isize, bool)>,
        /// `kick_paint` を受けたハンドル
        pub kicks: Vec<isize>,
        /// `start_move_loop` に渡されたつかんだ位置
        pub start_grabs: Vec<Vec2>,
        /// true なら `start_move_loop` が失敗する (何もせず false)
        pub start_fails: bool,
        pub cursor: Option<Pos2>,
        pub down: bool,
        pub in_move: bool,
        pub focused: isize,
        /// `set_window_pos` の呼び出しの記録 (hwnd, x, y)
        pub moves: Vec<(isize, i32, i32)>,
        /// `cancel_move_loop` の呼び出しの記録
        pub cancels: Vec<isize>,
        /// true なら `cancel_move_loop` を受けても移動ループが終わらない
        pub ignore_cancel: bool,
        /// `window_stack` の戻り値 (手前から奥)
        pub stack: Vec<isize>,
        /// このスレッドのトップレベルウィンドウ (ハンドル, タイトル)。`find_window_by_title` が探す
        pub titles: Vec<(isize, String)>,
        /// `show_window` の呼び出しの記録
        pub shows: Vec<isize>,
        /// `hide_window` の呼び出しの記録
        pub hides: Vec<isize>,
        /// `hide_closing_window` の呼び出しの記録 (`ops` には入れない)
        pub closing_hides: Vec<isize>,
        /// `restore_window` の呼び出しの記録
        pub restores: Vec<isize>,
        /// `start_move_loop` の呼び出しの記録
        pub starts: Vec<isize>,
        /// `set_window_pos` / `show_window` / `start_move_loop` を呼んだ順 (順序の確認用)
        pub ops: Vec<Op>,
        /// `is_visible` が true を返すハンドル
        pub visible: Vec<isize>,
        /// `window_at` が調べるウィンドウの外枠 (手前から奥の順)。空なら常に 0
        pub rects: Vec<(isize, Rect)>,
        /// `set_title` の呼び出しの記録
        pub titles_set: Vec<(isize, String)>,
        /// DWM に隠されている (別の仮想デスクトップにある) ウィンドウ。`window_stack` と
        /// `window_at` は、これらを除く
        pub cloaked: Vec<isize>,
        /// `set_window_outer` の呼び出しの記録 (`window_rects` も更新する)
        pub outers: Vec<(isize, Rect)>,
        /// `window_rect` が返す外枠 (`set_window_outer` で更新される。テストが直接置いてもよい)
        pub window_rects: Vec<(isize, Rect)>,
        /// `work_area` が返す作業領域 (None なら取得できない)
        pub work: Option<Rect>,
        /// `window_scale` が返す倍率 (ハンドルごと。無ければ None)
        pub scales: Vec<(isize, f32)>,
        /// `frame_insets` が返す枠の太さ (ハンドルごと。無ければ None)
        pub insets: Vec<(isize, Insets)>,
        /// `escape_down` が返す値
        pub esc: bool,
        /// `raise_behind` の呼び出しの記録 (hwnd, above)
        pub raises: Vec<(isize, isize)>,
        /// `normal_rect` が返す外枠 (ハンドルごと)
        pub normal_rects: Vec<(isize, Rect)>,
        /// `unmaximize` の呼び出しの記録
        pub unmaximized: Vec<isize>,
        /// `display_layout` が返す印
        pub displays: u64,
        /// `moving_hwnd` が返すハンドル
        pub moving: isize,
        /// `is_snapped` が true を返すハンドル
        pub snapped: Vec<isize>,
    }

    #[derive(Clone, Debug, PartialEq)]
    pub enum Op {
        Move(isize, i32, i32),
        /// `set_window_rect` (hwnd, x, y, 内側の幅, 内側の高さ)
        Rect(isize, i32, i32, i32, i32),
        /// `set_window_outer` (hwnd, 外枠の左上の x, y, 幅, 高さ)
        Outer(isize, i32, i32, i32, i32),
        Show(isize),
        Hide(isize),
        Start(isize),
        Title(isize),
        /// `restore_window`
        Restore(isize),
        /// `unmaximize`
        Unmaximize(isize),
        /// `cloak` (hwnd, on)
        Cloak(isize, bool),
    }

    #[derive(Clone, Default)]
    pub struct FakeSys(pub Arc<Mutex<FakeState>>);

    impl Sys for FakeSys {
        fn cursor_pos(&self) -> Option<Pos2> {
            self.0.lock().unwrap().cursor
        }
        fn primary_down(&self) -> bool {
            self.0.lock().unwrap().down
        }
        fn in_move_size(&self) -> bool {
            self.0.lock().unwrap().in_move
        }
        fn set_window_pos(&self, hwnd: isize, x: i32, y: i32) {
            let mut s = self.0.lock().unwrap();
            s.moves.push((hwnd, x, y));
            s.ops.push(Op::Move(hwnd, x, y));
            // 外枠が分かっているウィンドウは、大きさを変えずに動かす
            if let Some((_, r)) = s.window_rects.iter_mut().find(|(h, _)| *h == hwnd) {
                *r = Rect::from_min_size(Pos2::new(x as f32, y as f32), r.size());
            }
        }
        fn set_window_rect(&self, hwnd: isize, x: i32, y: i32, cw: i32, ch: i32) {
            let mut s = self.0.lock().unwrap();
            s.ops.push(Op::Rect(hwnd, x, y, cw, ch));
        }
        fn window_rect(&self, hwnd: isize) -> Option<Rect> {
            let s = self.0.lock().unwrap();
            s.window_rects.iter().find(|(h, _)| *h == hwnd).map(|(_, r)| *r)
        }
        fn set_window_outer(&self, hwnd: isize, r: Rect) {
            let mut s = self.0.lock().unwrap();
            s.outers.push((hwnd, r));
            s.ops.push(Op::Outer(
                hwnd,
                r.left().round() as i32,
                r.top().round() as i32,
                r.width().round() as i32,
                r.height().round() as i32,
            ));
            s.window_rects.retain(|(h, _)| *h != hwnd);
            s.window_rects.push((hwnd, r));
        }
        fn work_area(&self, _: Pos2) -> Option<Rect> {
            self.0.lock().unwrap().work
        }
        fn window_scale(&self, hwnd: isize) -> Option<f32> {
            self.0.lock().unwrap().scales.iter().find(|(h, _)| *h == hwnd).map(|(_, k)| *k)
        }
        fn escape_down(&self) -> bool {
            self.0.lock().unwrap().esc
        }
        fn frame_insets(&self, hwnd: isize) -> Option<Insets> {
            self.0.lock().unwrap().insets.iter().find(|(h, _)| *h == hwnd).map(|(_, i)| *i)
        }
        fn cancel_move_loop(&self, hwnd: isize) {
            let mut s = self.0.lock().unwrap();
            s.cancels.push(hwnd);
            if !s.ignore_cancel {
                s.in_move = false;
            }
        }
        fn focused_hwnd(&self) -> isize {
            self.0.lock().unwrap().focused
        }
        fn window_stack(&self) -> Vec<isize> {
            let s = self.0.lock().unwrap();
            s.stack.iter().copied().filter(|h| !s.cloaked.contains(h)).collect()
        }
        fn find_window_by_title(&self, title: &str) -> isize {
            let s = self.0.lock().unwrap();
            s.titles.iter().find(|(_, t)| t == title).map_or(0, |(h, _)| *h)
        }
        fn show_window(&self, hwnd: isize) {
            let mut s = self.0.lock().unwrap();
            s.shows.push(hwnd);
            s.ops.push(Op::Show(hwnd));
        }
        fn hide_window(&self, hwnd: isize) {
            let mut s = self.0.lock().unwrap();
            s.hides.push(hwnd);
            s.visible.retain(|h| *h != hwnd);
            s.ops.push(Op::Hide(hwnd));
        }
        fn kick_paint(&self, hwnd: isize) {
            self.0.lock().unwrap().kicks.push(hwnd);
        }
        fn moving_hwnd(&self) -> isize {
            self.0.lock().unwrap().moving
        }
        fn display_layout(&self) -> u64 {
            self.0.lock().unwrap().displays
        }
        fn is_snapped(&self, hwnd: isize) -> bool {
            self.0.lock().unwrap().snapped.contains(&hwnd)
        }
        fn cloak(&self, hwnd: isize, on: bool) -> bool {
            let mut s = self.0.lock().unwrap();
            s.ops.push(Op::Cloak(hwnd, on));
            !s.cloak_fails.contains(&(hwnd, on))
        }
        fn hide_closing_window(&self, hwnd: isize) {
            let mut s = self.0.lock().unwrap();
            s.closing_hides.push(hwnd);
        }
        fn normal_rect(&self, hwnd: isize) -> Option<Rect> {
            let s = self.0.lock().unwrap();
            s.normal_rects.iter().find(|(h, _)| *h == hwnd).map(|(_, r)| *r)
        }
        fn unmaximize(&self, hwnd: isize) {
            let mut s = self.0.lock().unwrap();
            s.unmaximized.push(hwnd);
            s.ops.push(Op::Unmaximize(hwnd));
        }
        fn raise_behind(&self, hwnd: isize, above: isize) {
            let mut s = self.0.lock().unwrap();
            s.raises.push((hwnd, above));
            // 重なり順も合わせる (`window_stack` と `window_at` が、前に出た後の順を返す)
            let at = |v: &Vec<isize>| v.iter().position(|h| *h == above).map_or(0, |i| i + 1);
            if s.stack.contains(&hwnd) {
                s.stack.retain(|h| *h != hwnd);
                let i = at(&s.stack);
                s.stack.insert(i, hwnd);
            }
            if let Some(k) = s.rects.iter().position(|(h, _)| *h == hwnd) {
                let e = s.rects.remove(k);
                let i = s.rects.iter().position(|(h, _)| *h == above).map_or(0, |i| i + 1);
                s.rects.insert(i, e);
            }
        }
        fn restore_window(&self, hwnd: isize) {
            let mut s = self.0.lock().unwrap();
            s.restores.push(hwnd);
            s.ops.push(Op::Restore(hwnd));
        }
        fn start_move_loop(&self, hwnd: isize, grab: Vec2) -> bool {
            let mut s = self.0.lock().unwrap();
            let Some(c) = s.cursor.filter(|_| !s.start_fails) else {
                return false;
            };
            // 本物と同じく、同じカーソルの位置で置いてから投函する
            let (x, y) = follow_target(c, grab);
            s.moves.push((hwnd, x, y));
            s.ops.push(Op::Move(hwnd, x, y));
            if let Some((_, r)) = s.window_rects.iter_mut().find(|(h, _)| *h == hwnd) {
                *r = Rect::from_min_size(Pos2::new(x as f32, y as f32), r.size());
            }
            s.starts.push(hwnd);
            s.start_grabs.push(grab);
            s.ops.push(Op::Start(hwnd));
            true
        }
        fn is_visible(&self, hwnd: isize) -> bool {
            self.0.lock().unwrap().visible.contains(&hwnd)
        }
        fn set_title(&self, hwnd: isize, title: &str) {
            let mut s = self.0.lock().unwrap();
            s.titles_set.push((hwnd, title.to_string()));
            s.ops.push(Op::Title(hwnd));
        }
        fn window_at(&self, p: Pos2, exclude: isize) -> isize {
            let s = self.0.lock().unwrap();
            s.rects
                .iter()
                .find(|(h, r)| *h != exclude && !s.cloaked.contains(h) && r.contains(p))
                .map_or(0, |(h, _)| *h)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{pos2, vec2};

    fn r(x0: f32, y0: f32, x1: f32, y1: f32) -> Rect {
        Rect::from_min_max(pos2(x0, y0), pos2(x1, y1))
    }

    /// 点 → 物理ピクセル: DPI 150% (ppp = 1.5) のウィンドウ。内側の左上が画面の (100, 50) 点にある
    #[test]
    fn to_screen_scales_by_dpi() {
        let inner = r(100.0, 50.0, 1100.0, 750.0);
        let bar = to_screen(inner, 1.5, r(0.0, 28.0, 1000.0, 56.0));
        assert_eq!(bar, r(150.0, 117.0, 1650.0, 159.0));
        // 100% なら、そのまま足すだけ
        assert_eq!(
            to_screen(inner, 1.0, r(10.0, 0.0, 20.0, 5.0)),
            r(110.0, 50.0, 120.0, 55.0)
        );
        // 別のモニター (DPI 100%) のウィンドウと、物理ピクセルのまま比べられる
        let other = to_screen(r(2560.0, 0.0, 3560.0, 700.0), 1.0, r(0.0, 28.0, 1000.0, 56.0));
        assert!(other.left() > bar.right());
    }

    #[test]
    fn dragged_center_uses_the_grab_position() {
        assert_eq!(dragged_center(150.0, 46.0, 100.0), 154.0);
        assert_eq!(dragged_center(150.0, 0.0, 100.0), 200.0);
        assert_eq!(dragged_center(150.0, 300.0, 100.0), 100.0, "つかんだ位置はタブの幅に収める");
    }

    #[test]
    fn restore_index_puts_doc_back_between_its_old_neighbours() {
        let order = [1, 2, 3, 4];
        assert_eq!(restore_index(&order, 3, &[1, 2, 4]), 2);
        assert_eq!(restore_index(&order, 1, &[2, 3, 4]), 0);
        assert_eq!(restore_index(&order, 4, &[1, 2, 3]), 3);
        // 後ろの隣が閉じられた: その次の後ろのタブの前へ
        assert_eq!(restore_index(&order, 2, &[1, 4]), 1);
        // 後ろのタブが無くなった: 前のタブの後ろへ (新しく増えたタブ 9 の前)
        assert_eq!(restore_index(&order, 4, &[1, 2, 9]), 2);
        // 並べ替えられていても、後ろにあったタブの前
        assert_eq!(restore_index(&order, 2, &[4, 1, 3]), 0);
        assert_eq!(restore_index(&order, 2, &[]), 0);
        assert_eq!(restore_index(&order, 7, &[1, 2]), 2, "知らない文書は末尾");
    }

    #[test]
    fn insertion_index_counts_other_tab_centers_left_of_cursor() {
        let others = [(0.0, 100.0), (100.0, 200.0), (200.0, 300.0)];
        assert_eq!(insertion_index(-5.0, &others), 0);
        assert_eq!(insertion_index(49.0, &others), 0);
        assert_eq!(insertion_index(51.0, &others), 1);
        assert_eq!(insertion_index(149.0, &others), 1);
        assert_eq!(insertion_index(151.0, &others), 2);
        assert_eq!(insertion_index(10_000.0, &others), 3);
        assert_eq!(insertion_index(10.0, &[]), 0, "他のタブが無ければ先頭");
        // ちょうど中央: 通過したと数える (PDF手書きと同じ)
        assert_eq!(insertion_index(50.0, &others), 1);
        assert_eq!(insertion_index(250.0, &others), 3);
    }

    /// ドラッグ中のタブを入れた後も、同じカーソルなら同じ位置になる (行き来しない)
    #[test]
    fn insertion_index_is_stable_after_the_tab_is_inserted() {
        let g = WinGeom {
            inner: r(0.0, 0.0, 800.0, 600.0),
            outer_offset: vec2(8.0, 31.0),
            ppp: 1.0,
            bar: r(0.0, 28.0, 800.0, 56.0),
            tabs: vec![(1, 0.0, 100.0), (2, 100.0, 200.0), (3, 200.0, 300.0)],
        };
        for x in [10.0, 90.0, 140.0, 160.0, 260.0, 400.0] {
            let i = insertion_index(x, &g.other_tabs(2));
            // タブ 2 を i の位置へ入れ直した後の並び (幅 100 で詰める)
            let mut order: Vec<u64> = g.tabs.iter().map(|t| t.0).filter(|id| *id != 2).collect();
            order.insert(i, 2);
            let moved: Vec<(u64, f32, f32)> = order
                .iter()
                .enumerate()
                .map(|(k, id)| (*id, k as f32 * 100.0, k as f32 * 100.0 + 100.0))
                .collect();
            let g2 = WinGeom { tabs: moved, ..g.clone() };
            assert_eq!(insertion_index(x, &g2.other_tabs(2)), i, "x = {x}");
        }
    }

    /// 重なった 2 つのタブの列: 手前のウィンドウの列に当たる。手前を入れ替えると結果も変わる。
    /// 隠れている・最小化されたウィンドウ (`stack` に無い) は選ばれず、手前のウィンドウの
    /// 本体に隠れた列にも当たらない
    #[test]
    fn topmost_bar_hit_respects_z_order() {
        let a = Cand { id: 1, hwnd: 10, bar: r(0.0, 30.0, 400.0, 60.0), body: r(0.0, 0.0, 400.0, 300.0) };
        let b = Cand { id: 2, hwnd: 20, bar: r(100.0, 40.0, 500.0, 70.0), body: r(100.0, 10.0, 500.0, 310.0) };
        let cands = [a.clone(), b.clone()];
        let p = pos2(200.0, 50.0); // どちらの列にも重なる
        assert_eq!(topmost_bar_hit(p, &cands, &[20, 10]), Some(2), "b が手前");
        assert_eq!(topmost_bar_hit(p, &cands, &[10, 20]), Some(1), "a が手前");
        // 最小化・非表示 (stack に無い) のウィンドウは外す
        assert_eq!(topmost_bar_hit(p, &cands, &[10]), Some(1));
        assert_eq!(topmost_bar_hit(p, &cands, &[20]), Some(2));
        // 手前の b の本体の下に a の列が隠れている所 (a だけの列の領域ではない)
        let q = pos2(300.0, 35.0); // a の列の中、b の本体の中 (b の列の外)
        assert_eq!(topmost_bar_hit(q, &cands, &[20, 10]), None, "b の本体に隠れている");
        assert_eq!(topmost_bar_hit(q, &cands, &[10, 20]), Some(1));
        // 取得できなければ、並びのまま
        assert_eq!(topmost_bar_hit(p, &cands, &[]), Some(1));
        // 列の右端・下端ちょうどは、列の外 (`near_strip` と同じ)
        let lone = [Cand { id: 9, hwnd: 0, bar: r(0.0, 30.0, 400.0, 60.0), body: r(0.0, 60.0, 400.0, 300.0) }];
        assert_eq!(topmost_bar_hit(pos2(200.0, 59.9), &lone, &[]), Some(9));
        assert_eq!(topmost_bar_hit(pos2(200.0, 60.0), &lone, &[]), None);
        assert_eq!(topmost_bar_hit(pos2(400.0, 40.0), &lone, &[]), None);
        // ハンドル不明は最も奥
        let c = Cand { hwnd: 0, ..a };
        assert_eq!(topmost_bar_hit(p, &[c, b], &[20]), Some(2));
    }

    #[test]
    fn covered_by_other_only_when_both_handles_known_and_different() {
        assert!(covered_by_other(99, 20));
        assert!(!covered_by_other(20, 20));
        assert!(!covered_by_other(0, 20), "取得できなければ確かめない");
        assert!(!covered_by_other(99, 0), "結合先のハンドルが不明なら確かめない");
    }

    #[test]
    fn near_strip_is_the_bar_widened_on_every_side() {
        let bar = r(0.0, 28.0, 800.0, 56.0);
        let m = STRIP_MARGIN;
        assert!(near_strip(pos2(400.0, 40.0), bar, m));
        assert!(near_strip(pos2(400.0, 56.0 + m - 1.0), bar, m));
        assert!(!near_strip(pos2(400.0, 56.0 + m + 1.0), bar, m), "下へ出た");
        assert!(!near_strip(pos2(400.0, 28.0 - m - 1.0), bar, m), "上へ出た");
        assert!(near_strip(pos2(-m + 1.0, 40.0), bar, m));
        assert!(!near_strip(pos2(-m - 1.0, 40.0), bar, m), "横へ出た");
        assert!(!near_strip(pos2(800.0 + m + 1.0, 40.0), bar, m));
        // 左端・上端は含み、右端・下端は含まない
        assert!(near_strip(pos2(-m, 40.0), bar, m));
        assert!(near_strip(pos2(400.0, 28.0 - m), bar, m));
        assert!(!near_strip(pos2(800.0 + m, 40.0), bar, m));
        assert!(!near_strip(pos2(400.0, 56.0 + m), bar, m));
    }

    #[test]
    fn overlap_reorder_index_swaps_at_sixty_percent_of_the_neighbour() {
        // 幅 100 のタブ 3 つ (0..100, 100..200, 200..300)。真ん中 (1) をドラッグ
        let slots = [(0.0, 100.0), (100.0, 200.0), (200.0, 300.0)];
        assert_eq!(overlap_reorder_index(100.0, 100.0, &slots, 1), 1, "動かしていない");
        // 右へ: 右端が右隣 (200..300) の 6 割 (260) まで入ったら入れ替わる
        assert_eq!(overlap_reorder_index(159.5, 100.0, &slots, 1), 1);
        assert_eq!(overlap_reorder_index(160.5, 100.0, &slots, 1), 2);
        // 左へ: 左端が左隣 (0..100) の右端から 6 割 (40) まで入ったら入れ替わる
        assert_eq!(overlap_reorder_index(40.5, 100.0, &slots, 1), 1);
        assert_eq!(overlap_reorder_index(39.5, 100.0, &slots, 1), 0);
        // 入れ替わった直後 (中央を少し越えただけ) は戻らない: 位置 2 にいるタブが 150 にある
        let after = [(0.0, 100.0), (100.0, 200.0), (200.0, 300.0)];
        assert_eq!(overlap_reorder_index(150.0, 100.0, &after, 2), 2);
    }

    #[test]
    fn tear_placement_keeps_grab_offset_inside_the_tab() {
        let g = WinGeom {
            inner: r(108.0, 131.0, 908.0, 731.0),
            outer_offset: vec2(8.0, 31.0),
            ppp: 1.0,
            bar: r(108.0, 159.0, 908.0, 187.0),
            tabs: vec![(1, 112.0, 212.0), (2, 212.0, 312.0)],
        };
        // タブ 2 の左端から 30px の所をつかんで、下へ引き出した
        let cursor = pos2(242.0, 260.0);
        let p = tear_placement(&g, cursor, 2).unwrap();
        // 新しいウィンドウの 1 つ目のタブ (bar.left + 4) から 30px の所にカーソルが来る
        let inner_min = p.outer_min + g.outer_offset;
        assert_eq!(cursor.x - inner_min.x, (g.bar.left() - g.inner.left()) + 4.0 + 30.0);
        // 縦は、タブの列の中央にカーソルが来る
        assert_eq!(cursor.y - inner_min.y, g.bar.center().y - g.inner.top());
        assert_eq!(p.grab, cursor - p.outer_min);
        assert_eq!(tear_placement(&g, cursor, 99), None);
        // ウィンドウごと動かすときは、外枠の左上からの距離
        assert_eq!(whole_window_grab(&g, cursor), cursor - pos2(100.0, 100.0));
        assert_eq!(follow_target(pos2(500.4, 300.6), vec2(142.0, 160.0)), (358, 141));
    }

    fn geom_with_menu() -> WinGeom {
        // 外枠の左上が (100, 100)、タイトル行 31、枠 8。メニューは内側の上から 28、
        // タブの列はその下の 28..56
        WinGeom {
            inner: r(108.0, 131.0, 908.0, 731.0),
            outer_offset: vec2(8.0, 31.0),
            ppp: 1.0,
            bar: r(108.0, 159.0, 908.0, 187.0),
            tabs: vec![(1, 112.0, 212.0), (2, 212.0, 312.0)],
        }
    }

    /// 隠したウィンドウは、タブの列の上端が、画面上で元の位置のまま (動かない)。
    /// 左・右・下は内側のまま、上だけメニューの高さぶん下がる
    #[test]
    fn hidden_chrome_rect_keeps_the_bar_on_screen() {
        let g = geom_with_menu();
        let h = hidden_chrome_rect(&g, 28.0);
        assert_eq!(h, r(108.0, 159.0, 908.0, 731.0));
        assert_eq!(h.top(), g.bar.top(), "タブの列の上端は動かない");
        // つかんだ位置: 元の外枠の左上からの距離が、枠・タイトル行・メニューのぶん減る
        let cursor = pos2(150.0, 170.0);
        assert_eq!(cursor - h.min, whole_window_grab(&g, cursor) - vec2(8.0, 31.0 + 28.0));
        // 異常な値でも壊れない (高さが負・内側より大きい)
        assert_eq!(hidden_chrome_rect(&g, -5.0), g.inner);
        assert_eq!(hidden_chrome_rect(&g, 9999.0).height(), 0.0);
    }

    /// 隠して切り離す: 1 つ目のタブが、つかんでいた位置のままカーソルの下に来て、
    /// タブの列がウィンドウの一番上 (外枠 = 内側)
    #[test]
    fn tear_placement_hidden_puts_the_bar_at_the_top() {
        let g = geom_with_menu();
        let cursor = pos2(242.0, 260.0);
        let p = tear_placement_hidden(&g, cursor, 2, 28.0).unwrap();
        // 横は、通常と同じ (外枠が無い分だけ、外枠の左上 = 内側の左上)
        let normal = tear_placement(&g, cursor, 2).unwrap();
        assert_eq!(p.outer_min.x, normal.outer_min.x + g.outer_offset.x);
        // 縦: タブの列の中央にカーソル。列の中央は、ウィンドウの上端から列の高さの半分
        assert_eq!(cursor.y - p.outer_min.y, g.bar.height() / 2.0);
        assert_eq!(p.grab, cursor - p.outer_min);
        assert_eq!(tear_placement_hidden(&g, cursor, 99, 28.0), None);
        // メニューが 0 でも、枠が無い分だけ (メニューの高さの分は動かない)
        let p0 = tear_placement_hidden(&g, cursor, 2, 0.0).unwrap();
        assert_eq!(p0.outer_min.y, p.outer_min.y - 28.0);
    }

    /// 戻す: 内側の上端がメニューのぶん上、外枠の上端はタイトル行のぶんさらに上。タブの列は元の位置
    #[test]
    fn restore_rect_expands_upward_and_keeps_the_bar() {
        let g = geom_with_menu();
        let hidden = hidden_chrome_rect(&g, 28.0);
        let ins = Insets::from_offset(g.outer_offset);
        let back = restore_rect(hidden, g.inner.size(), 28.0, ins, None);
        // 元の外枠 (100, 100)-(916, 739) に戻る (下の枠は 8)
        assert_eq!(back, r(100.0, 100.0, 916.0, 739.0));
        assert_eq!(back.top() + 31.0 + 28.0, hidden.top(), "タブの列は動かない");
    }

    /// 大きさは、隠していたときの実測ではなく、渡した内側の大きさ (最小サイズで縮められなくても、
    /// 元より大きくならない)。DPI が変われば、その枠の太さ・メニューの高さで
    #[test]
    fn restore_rect_uses_the_given_inner_size_and_insets() {
        // 最小サイズで、隠した高さ 560 が 572 に広げられていた: 内側は 600 のまま
        let hidden = r(100.0, 200.0, 900.0, 772.0);
        let ins = Insets::from_offset(vec2(8.0, 31.0));
        assert_eq!(restore_rect(hidden, vec2(800.0, 600.0), 28.0, ins, None).height(), 31.0 + 600.0 + 8.0);
        // 150% のモニターで戻す: 内側 1200x900、メニュー 42、枠 12 / タイトル行 46
        let big = Insets { left: 12.0, top: 46.0, right: 12.0, bottom: 12.0 };
        let b = restore_rect(hidden, vec2(1200.0, 900.0), 42.0, big, None);
        assert_eq!(b, r(88.0, 200.0 - 42.0 - 46.0, 88.0 + 1224.0, 200.0 - 42.0 - 46.0 + 958.0));
        assert_eq!(b.top() + 46.0 + 42.0, hidden.top());
    }

    /// 戻したとき画面の上端からはみ出すなら、大きさはそのままで下へずらして収める
    #[test]
    fn restore_rect_stays_inside_the_work_area() {
        let hidden = r(500.0, 20.0, 1300.0, 620.0);
        let work = Some(r(0.0, 0.0, 1920.0, 1040.0));
        let ins = Insets::from_offset(vec2(8.0, 31.0));
        let sz = vec2(800.0, 600.0);
        let back = restore_rect(hidden, sz, 28.0, ins, work);
        assert_eq!(back.top(), 0.0, "上端が画面の上端に収まる");
        assert_eq!(back.size(), vec2(816.0, 639.0));
        // はみ出さないなら、ずらさない
        let ok = restore_rect(r(500.0, 200.0, 1300.0, 700.0), sz, 28.0, ins, work);
        assert_eq!(ok.top(), 200.0 - 28.0 - 31.0);
        // 作業領域が分からなければ、そのまま
        assert_eq!(restore_rect(hidden, sz, 28.0, ins, None).top(), 20.0 - 28.0 - 31.0);
        // 作業領域の上端が 0 でなくても (上にタスクバー)、その上端まで
        let bar_top = Some(r(0.0, 48.0, 1920.0, 1080.0));
        assert_eq!(restore_rect(hidden, sz, 28.0, ins, bar_top).top(), 48.0);
    }

    /// ウィンドウごと動かすとき: つかんだタブが、つかんだ位置のままカーソルの下に来る
    #[test]
    fn whole_window_placement_hidden_puts_the_grabbed_tab_under_the_cursor() {
        let g = geom_with_menu();
        // タブ 2 (212..312) の左端から 30px の所をつかんだまま、下へ引き出した
        let cursor = pos2(242.0, 260.0);
        let p = whole_window_placement_hidden(&g, cursor, 2, 28.0).unwrap();
        let size = hidden_chrome_rect(&g, 28.0).size();
        let moved = Rect::from_min_size(p.outer_min, size);
        // 運んだ後のタブの矩形 (列は一番上、高さ 28、タブはもとの内側の左からの距離のまま)
        let tab = Rect::from_min_max(
            pos2(moved.left() + (212.0 - g.inner.left()), moved.top()),
            pos2(moved.left() + (312.0 - g.inner.left()), moved.top() + g.bar.height()),
        );
        assert!(tab.contains(cursor), "{tab:?} {cursor:?}");
        assert_eq!(cursor.x - tab.left(), 30.0);
        assert_eq!(cursor.y, tab.center().y);
        assert_eq!(p.grab, cursor - p.outer_min);
        assert_eq!(whole_window_placement_hidden(&g, cursor, 99, 28.0), None);
        // タブの外 (右) で引き出したら、タブの右端
        let far = whole_window_placement_hidden(&g, pos2(700.0, 260.0), 2, 28.0).unwrap();
        assert_eq!(700.0 - far.outer_min.x, (312.0 - g.inner.left()));
    }

    #[test]
    fn glide_grab_eases_out_from_start_to_final() {
        let (from, to) = (vec2(60.0, 92.0), vec2(60.0, 14.0));
        assert_eq!(glide_grab(from, to, 0.0), (from, false));
        assert_eq!(glide_grab(from, to, -1.0), (from, false));
        let (mid, done) = glide_grab(from, to, GLIDE_SECS / 2.0);
        assert!(!done);
        // イーズアウト: 半分の時間で、半分より先まで進む
        assert!(mid.y < 53.0 && mid.y > 14.0, "{mid:?}");
        assert_eq!(glide_grab(from, to, GLIDE_SECS), (to, true));
        assert_eq!(glide_grab(from, to, 5.0), (to, true));
        // 単調に近づく
        let mut prev = from.y;
        for k in 0..=20 {
            let (g, _) = glide_grab(from, to, GLIDE_SECS * k as f64 / 20.0);
            assert!(g.y <= prev);
            prev = g.y;
        }
    }
}
