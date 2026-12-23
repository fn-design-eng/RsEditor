//! ウィンドウの大きさの見張り。ディスプレイの抜き差しや拡大率の変化のときに、ウィンドウが
//! 使えないほど小さくなったり、画面の外に出たりしたら、使える大きさと位置へ戻す。
//!
//! winit は、OS やプログラムがウィンドウの大きさを変えるときに最小の大きさを守らない
//! (`WM_WINDOWPOSCHANGING` を既定の処理に渡さない)。拡大率が変わったときも、その時点の内側の
//! 大きさに比率を掛けるだけなので、途中の小さい大きさがそのまま残ることがある。
//! ここでは、どう縮んだかに関係なく、最後の普通の大きさ (96 dpi での大きさ) と比べて直す。
//!
//! OS には触れない (観察した値を受け取り、直す外枠を返すだけ)

use eframe::egui::{Pos2, Rect, Vec2};

/// ディスプレイの構成・拡大率が変わってから、大きさを確かめるまでの待ち (秒)
const SETTLE_SECS: f64 = 1.0;
/// 小さすぎると分かってから直すまで・直してから確かめ直すまでの待ち (秒)
const RETRY_SECS: f64 = 0.4;
/// 直しても変わらないときに諦めるまでの回数
const MAX_TRIES: u8 = 3;
/// 同じ大きさとみなす差
const EPS: f32 = 2.0;

/// ウィンドウの状態
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// ふつうの大きさで表示している
    Normal,
    /// 画面の端などに並べている (スナップ)
    Snapped,
    /// 最大化・全画面・最小化している
    Fixed,
    /// 利用者が動かしている・大きさを変えている、またはタブの運搬で大きさを変えている途中
    Busy,
    /// 別のウィンドウを動かしている途中。予約と記憶はそのままにして、直すのだけを待つ
    Hold,
}

/// 1 フレームで観察した値
#[derive(Clone, Copy, Debug)]
pub struct Obs {
    pub now: f64,
    /// ディスプレイの構成 (並び・解像度) の印。変わったら構成が変わった
    pub displays: u64,
    /// OS の拡大率 (96 dpi = 1.0)
    pub scale: f32,
    /// 外枠 (画面の物理ピクセル)
    pub outer: Rect,
    /// タイトル行と枠の分 (幅の合計・高さの合計。物理ピクセル)
    pub frame: Vec2,
    pub mode: Mode,
}

/// このフレームですること
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Action {
    /// 外枠をこれにする
    pub rect: Option<Rect>,
    /// 最小の大きさを、今の拡大率で設定し直す
    pub reset_min: bool,
    /// この秒数の後に、もう一度確かめる
    pub wait: Option<f64>,
}

#[derive(Clone, Debug, Default)]
pub struct SizeGuard {
    /// 前に見たディスプレイの構成と拡大率
    seen: Option<(u64, f32)>,
    /// 最後の普通の大きさ (内側。96 dpi での大きさ)
    good: Option<Vec2>,
    /// 複数の画面にまたがって使っていたときの、ディスプレイの構成・拡大率と外枠。同じ構成に戻ったら
    /// この場所へ戻す (1 つの画面に収める直し方では、元の幅に戻らないため)
    wide: Option<(u64, f32, Rect)>,
    /// `wide` を調べたとき・確かめ終わったときの外枠 (変わったときだけ調べ直す)
    wide_seen: Option<Rect>,
    /// 確かめ終わったときの大きさ。狭い画面に合わせて縮めたときに、それを普通の大きさとして
    /// 覚えない (広い画面に戻ったら、元の大きさに戻す)
    accepted: Option<Vec2>,
    /// この時刻になったら確かめる
    due: Option<f64>,
    /// 前のフレームが最大化・最小化などだった
    was_fixed: bool,
    tries: u8,
    /// 最小の大きさを設定したときの拡大率
    min_scale: Option<f32>,
}

fn smaller(a: Vec2, b: Vec2, eps: f32) -> bool {
    a.x < b.x - eps || a.y < b.y - eps
}

impl SizeGuard {
    /// `min`・`default` は内側の最小・既定の大きさ (96 dpi での大きさ)。`work` は、画面の点に
    /// いちばん近いモニターの作業領域
    pub fn step(&mut self, o: Obs, min: Vec2, default: Vec2, work: &dyn Fn(Pos2) -> Option<Rect>) -> Action {
        let none = Action::default();
        if o.scale <= 0.0 {
            return none;
        }
        let prev = self.seen.replace((o.displays, o.scale));
        if o.mode == Mode::Busy {
            // 利用者が決めた大きさを、終わった後に覚える
            self.due = None;
            self.tries = 0;
            self.accepted = None;
            self.was_fixed = false;
            return none;
        }
        if let Some((d, s)) = prev {
            if d != o.displays {
                self.tries = 0;
            }
            if d != o.displays || s != o.scale {
                self.due = Some(o.now + SETTLE_SECS);
            }
        }
        if o.mode == Mode::Hold {
            let Some(due) = &mut self.due else { return none };
            *due = due.max(o.now + RETRY_SECS);
            return Action { wait: Some(RETRY_SECS), ..none };
        }
        let size = (o.outer.size() - o.frame) / o.scale;
        // 並べているウィンドウの大きさは OS が決める。使えないほど小さいときだけ直す
        if o.mode == Mode::Fixed || (o.mode == Mode::Snapped && !smaller(size, min / 2.0, 0.0)) {
            self.was_fixed = true;
            return none;
        }
        if std::mem::take(&mut self.was_fixed) && self.due.is_some() {
            // 最小化などの間に構成が変わっていた: 戻る途中の大きさで決めない
            self.due = Some(o.now + RETRY_SECS);
        }
        let small = smaller(size, min, EPS);
        let accepted = self.accepted.is_some_and(|a| (a - size).abs().max_elem() <= EPS);
        let Some(due) = self.due else {
            // 確かめ終わった大きさなら、小さくてもそれ以上は直せない (画面が狭いなど)
            if small && !accepted {
                if self.tries < MAX_TRIES {
                    self.due = Some(o.now + RETRY_SECS);
                    return Action { wait: Some(RETRY_SECS), ..none };
                }
                return none;
            }
            if !accepted {
                self.tries = 0;
                self.accepted = None;
                self.good = Some(size);
                if self.wide_seen != Some(o.outer) {
                    self.wide_seen = Some(o.outer);
                    self.wide = is_wide(o.outer, o.frame.x / 2.0, work).then_some((o.displays, o.scale, o.outer));
                }
            } else if self.wide_seen != Some(o.outer) {
                // 確かめ終わった後に、大きさはそのままで場所だけ変えられた: 前の場所へは戻さない
                // (またがったままなら、新しい場所を覚える)
                self.wide_seen = Some(o.outer);
                self.wide = is_wide(o.outer, o.frame.x / 2.0, work).then_some((o.displays, o.scale, o.outer));
            }
            let reset_min = self.min_scale != Some(o.scale);
            self.min_scale = Some(o.scale);
            return Action { reset_min, ..none };
        };
        if o.now < due {
            return Action { wait: Some(due - o.now), ..none };
        }
        let want = match self.good {
            Some(g) => g,
            None if small => default,
            None => size,
        };
        let target = size.max(want).max(min) * o.scale + o.frame;
        let border = o.frame.x / 2.0;
        let wide = self.wide.filter(|(d, s, r)| {
            (*d, *s) == (o.displays, o.scale) && smaller(o.outer.size(), r.size(), EPS) && is_wide(*r, border, work)
        });
        let fixed = match wide {
            Some((_, _, r)) => Some(r),
            None => fix_rect(o.outer, target, border, o.scale, work),
        };
        if let Some(rect) = fixed {
            if self.tries < MAX_TRIES {
                self.tries += 1;
                self.due = Some(o.now + RETRY_SECS);
                return Action { rect: Some(rect), wait: Some(RETRY_SECS), ..none };
            }
        } else {
            // 直った (直すまでもない): 次に構成や拡大率が変わったら、また直せるように数え直す
            self.tries = 0;
        }
        self.due = None;
        self.accepted = Some(size);
        self.wide_seen = Some(o.outer);
        if let Some((d, s, r)) = &mut self.wide {
            // 構成が変わっても、またがったままの場所で使えているなら、今の構成で覚え直す
            if *r == o.outer && is_wide(*r, border, work) {
                (*d, *s) = (o.displays, o.scale);
            }
        }
        Action { wait: Some(0.0), ..none }
    }
}

/// 四隅がどれかの画面の作業領域にあるか。`border` は、見えない枠の太さ
fn corners_visible(outer: Rect, border: f32, work: &dyn Fn(Pos2) -> Option<Rect>) -> bool {
    let inner = outer.shrink(border + EPS);
    [inner.left_top(), inner.right_top(), inner.left_bottom(), inner.right_bottom()]
        .iter()
        .all(|c| work(*c).is_some_and(|w| w.contains(*c)))
}

/// 1 つの画面には収まらない大きさで、複数の画面にまたがっているか
fn is_wide(outer: Rect, border: f32, work: &dyn Fn(Pos2) -> Option<Rect>) -> bool {
    work(outer.center()).is_some_and(|w| smaller(w.size() + Vec2::new(2.0 * border, border), outer.size(), EPS))
        && corners_visible(outer, border, work)
}

/// 外枠 `outer` を直した外枠。大きさ `target` より小さい、作業領域に収まらない、閉じるボタンの所が
/// 見えない、のどれかなら直す。直さなくてよければ `None`。
/// `border` は、見えない枠の太さ (作業領域からその分だけはみ出してよい)
fn fix_rect(outer: Rect, target: Vec2, border: f32, scale: f32, work: &dyn Fn(Pos2) -> Option<Rect>) -> Option<Rect> {
    let Some(area) = work(outer.center()) else {
        return smaller(outer.size(), target, EPS).then(|| Rect::from_min_size(outer.min, outer.size().max(target)));
    };
    let area = Rect::from_min_max(area.min - Vec2::new(border, 0.0), area.max + Vec2::splat(border));
    let size = target.min(area.size());
    let close = Pos2::new(outer.right() - 24.0 * scale, outer.top() + 12.0 * scale);
    let reachable = work(close).is_some_and(|w| w.contains(close));
    // 1 つの画面に収まらなくても、四隅がどれかの画面にあるなら、またがって使っている
    let spans = corners_visible(outer, border, work);
    let too_big = !spans && smaller(area.size(), outer.size(), EPS);
    if reachable && !too_big && !smaller(outer.size(), size, EPS) {
        return None;
    }
    // またがって使っているときは、足りている向き (幅・高さ) はそのまま残す
    let keep = spans && reachable;
    let axis = |lo: f32, len: f32, want: f32, a: f32, b: f32| {
        if keep && len >= want - EPS {
            (lo, len)
        } else {
            (lo.min(b - want).max(a), want)
        }
    };
    let (x, w) = axis(outer.left(), outer.width(), size.x, area.left(), area.right());
    let (y, h) = axis(outer.top(), outer.height(), size.y, area.top(), area.bottom());
    Some(Rect::from_min_size(Pos2::new(x, y), Vec2::new(w, h)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: Vec2 = Vec2::new(560.0, 300.0);
    const DEF: Vec2 = Vec2::new(1000.0, 700.0);
    const FRAME: Vec2 = Vec2::new(16.0, 39.0);

    /// 観察する値と、1 枚の画面。`run` は、返された外枠を反映しながら時間を進める
    struct W {
        g: SizeGuard,
        o: Obs,
        work: Rect,
        /// 直す指示を無視する (OS が大きさを変えさせない)
        stuck: bool,
        fixes: Vec<Rect>,
    }

    impl W {
        fn new(inner: Vec2, scale: f32, work: Rect) -> Self {
            let outer = Rect::from_min_size(Pos2::new(100.0, 100.0), inner * scale + FRAME);
            let o = Obs { now: 10.0, displays: 1, scale, outer, frame: FRAME, mode: Mode::Normal };
            W { g: SizeGuard::default(), o, work, stuck: false, fixes: Vec::new() }
        }
        fn step(&mut self) -> Action {
            let w = self.work;
            let a = self.g.step(self.o, MIN, DEF, &|_| Some(w));
            if let Some(r) = a.rect {
                self.fixes.push(r);
                if !self.stuck {
                    self.o.outer = r;
                }
            }
            a
        }
        fn run(&mut self, secs: f64) {
            let end = self.o.now + secs;
            while self.o.now < end {
                self.step();
                self.o.now += 0.05;
            }
        }
        fn inner(&self) -> Vec2 {
            (self.o.outer.size() - FRAME) / self.o.scale
        }
        fn resize(&mut self, outer: Vec2) {
            self.o.outer = Rect::from_min_size(self.o.outer.min, outer);
        }
        /// 150% の 4K から 100% の FHD へ
        fn unplug(&mut self) {
            self.o.displays = 2;
            self.o.scale = 1.0;
            self.work = fhd();
        }
    }

    fn uhd() -> Rect {
        Rect::from_min_size(Pos2::ZERO, Vec2::new(3840.0, 2088.0))
    }
    fn fhd() -> Rect {
        Rect::from_min_size(Pos2::ZERO, Vec2::new(1920.0, 1032.0))
    }
    fn close(a: Vec2, b: Vec2) -> bool {
        (a - b).abs().max_elem() < 1.0
    }

    #[test]
    fn collapsed_on_unplug_returns_to_the_last_size() {
        let mut w = W::new(Vec2::new(900.0, 600.0), 1.5, uhd());
        w.run(0.5);
        w.unplug();
        w.resize(Vec2::new(75.0, 74.0));
        w.run(0.5);
        assert!(w.fixes.is_empty(), "構成が落ち着くまで待つ");
        w.run(2.0);
        assert!(close(w.inner(), Vec2::new(900.0, 600.0)), "{:?}", w.inner());
        assert_eq!(w.fixes.len(), 1);
        assert!(fhd().contains_rect(w.o.outer));
    }

    #[test]
    fn collapse_without_a_display_change_is_fixed_too() {
        let mut w = W::new(Vec2::new(900.0, 600.0), 1.5, uhd());
        w.run(0.5);
        w.resize(Vec2::new(200.0, 40.0));
        w.run(1.0);
        assert!(close(w.inner(), Vec2::new(900.0, 600.0)));
        // 初めから小さいウィンドウは既定の大きさへ
        let mut w = W::new(Vec2::new(50.0, 10.0), 1.0, fhd());
        w.run(1.0);
        assert!(close(w.inner(), DEF));
    }

    #[test]
    fn partial_shrink_is_fixed_only_after_a_display_change() {
        let mut w = W::new(Vec2::new(900.0, 600.0), 1.5, uhd());
        w.run(0.5);
        w.unplug();
        w.resize(Vec2::new(600.0, 400.0) + FRAME);
        w.run(2.0);
        assert!(close(w.inner(), Vec2::new(900.0, 600.0)));
        // 構成が変わらない変更 (キーボードや他のツール) は、そのまま覚える
        w.resize(Vec2::new(600.0, 400.0) + FRAME);
        w.run(2.0);
        assert!(close(w.inner(), Vec2::new(600.0, 400.0)));
        assert_eq!(w.fixes.len(), 1);
    }

    #[test]
    fn minimized_during_unplug_is_checked_after_restore() {
        let mut w = W::new(Vec2::new(900.0, 600.0), 1.5, uhd());
        w.run(0.5);
        w.o.mode = Mode::Fixed;
        let normal = w.o.outer;
        w.resize(Vec2::new(160.0, 28.0));
        w.unplug();
        w.run(3.0);
        assert!(w.fixes.is_empty(), "最小化の間は触らない");
        w.o.mode = Mode::Normal;
        w.o.outer = Rect::from_min_size(normal.min, FRAME);
        w.run(1.5);
        assert!(close(w.inner(), Vec2::new(900.0, 600.0)));
    }

    #[test]
    fn snapped_and_maximized_windows_are_left_alone() {
        for mode in [Mode::Snapped, Mode::Fixed] {
            let mut w = W::new(Vec2::new(1200.0, 1300.0), 1.5, uhd());
            w.run(0.5);
            w.o.mode = mode;
            w.unplug();
            w.resize(Vec2::new(960.0, 1032.0));
            w.run(3.0);
            assert!(w.fixes.is_empty(), "{mode:?}");
        }
        // 並べたまま使えないほど小さくなったら直す
        let mut w = W::new(Vec2::new(900.0, 600.0), 1.5, uhd());
        w.run(0.5);
        w.o.mode = Mode::Snapped;
        w.unplug();
        w.resize(Vec2::new(80.0, 60.0));
        w.run(3.0);
        assert!(close(w.inner(), Vec2::new(900.0, 600.0)));
    }

    #[test]
    fn user_resize_wins_over_the_remembered_size() {
        let mut w = W::new(Vec2::new(900.0, 600.0), 1.5, uhd());
        w.run(0.5);
        // 拡大率の違うモニターへ運んで、大きさも変えた
        w.o.mode = Mode::Busy;
        w.o.scale = 1.0;
        w.resize(Vec2::new(600.0, 400.0) + FRAME);
        w.run(0.5);
        w.o.mode = Mode::Normal;
        w.run(3.0);
        assert!(w.fixes.is_empty());
        assert!(close(w.g.good.unwrap(), Vec2::new(600.0, 400.0)));
    }

    #[test]
    fn capped_size_is_not_remembered() {
        let big = Vec2::new(2200.0, 1200.0);
        let mut w = W::new(big, 1.0, uhd());
        w.run(0.5);
        w.o.displays = 2;
        w.work = fhd();
        w.run(3.0);
        assert!(w.o.outer.width() <= 1920.0 + FRAME.x && w.o.outer.top() >= 0.0);
        assert!(w.o.outer.height() <= 1032.0 + FRAME.x);
        w.o.displays = 1;
        w.work = uhd();
        w.run(3.0);
        assert!(close(w.inner(), big), "広い画面に戻ったら元の大きさ: {:?}", w.inner());
    }

    #[test]
    fn off_screen_window_moves_into_view_only_after_a_display_change() {
        let mut w = W::new(Vec2::new(900.0, 600.0), 1.0, fhd());
        w.o.outer = w.o.outer.translate(Vec2::new(1500.0, 0.0));
        w.run(2.0);
        assert!(w.fixes.is_empty(), "利用者が画面の外へはみ出させた位置は変えない");
        w.o.displays = 2;
        w.run(2.0);
        assert!(w.o.outer.right() <= 1920.0 + FRAME.x);
        assert!(close(w.inner(), Vec2::new(900.0, 600.0)));
    }

    #[test]
    fn gives_up_when_the_size_does_not_change() {
        let mut w = W::new(Vec2::new(900.0, 600.0), 1.5, uhd());
        w.run(0.5);
        w.stuck = true;
        w.unplug();
        w.resize(Vec2::new(75.0, 74.0));
        w.run(20.0);
        assert_eq!(w.fixes.len(), MAX_TRIES as usize);
        assert_eq!(w.step(), Action::default(), "待ちを入れ続けない");
    }

    #[test]
    fn screen_smaller_than_the_minimum_does_not_loop() {
        let mut w = W::new(Vec2::new(900.0, 600.0), 1.0, fhd());
        w.run(0.5);
        w.o.displays = 2;
        w.o.scale = 2.0;
        w.work = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 600.0));
        w.run(5.0);
        assert!(w.inner().y < MIN.y);
        let n = w.fixes.len();
        for _ in 0..50 {
            let a = w.step();
            assert_eq!((a.rect, a.wait), (None, None));
            w.o.now += 0.1;
        }
        assert_eq!(w.fixes.len(), n);
        // 元の画面に戻れば、元の大きさ (winit は点での大きさを保つ)
        let kept = w.inner();
        w.resize(kept + FRAME);
        w.o.displays = 1;
        w.o.scale = 1.0;
        w.work = fhd();
        w.run(3.0);
        assert!(close(w.inner(), Vec2::new(900.0, 600.0)), "{:?}", w.inner());
    }

    #[test]
    fn repeated_changes_are_fixed_every_time() {
        let mut w = W::new(Vec2::new(900.0, 600.0), 1.5, uhd());
        w.run(0.5);
        for i in 0..8 {
            // 構成の印は同じまま、拡大率だけが変わって縮む
            w.o.scale = if i % 2 == 0 { 1.0 } else { 1.5 };
            w.resize(Vec2::new(75.0, 74.0));
            w.run(3.0);
            assert!(close(w.inner(), Vec2::new(900.0, 600.0)), "{i}: {:?}", w.inner());
        }
    }

    #[test]
    fn moving_another_window_keeps_the_pending_fix() {
        let mut w = W::new(Vec2::new(900.0, 600.0), 1.5, uhd());
        w.run(0.5);
        w.unplug();
        w.resize(Vec2::new(600.0, 400.0) + FRAME);
        w.run(0.3);
        w.o.mode = Mode::Hold;
        w.run(3.0);
        assert!(w.fixes.is_empty(), "動かしている間は待つ");
        w.o.mode = Mode::Normal;
        w.run(1.0);
        assert!(close(w.inner(), Vec2::new(900.0, 600.0)));
    }

    #[test]
    fn window_across_two_screens_returns_after_replug() {
        let right = fhd().translate(Vec2::new(1920.0, 0.0));
        let two = move |p: Pos2| Some(if p.x < 1920.0 { fhd() } else { right });
        let one = |_: Pos2| Some(fhd());
        let outer = Rect::from_min_size(Pos2::new(300.0, 100.0), Vec2::new(2500.0, 700.0));
        let run = |g: &mut SizeGuard, o: &mut Obs, work: &dyn Fn(Pos2) -> Option<Rect>| {
            for _ in 0..40 {
                o.now += 0.1;
                if let Some(r) = g.step(*o, MIN, DEF, work).rect {
                    o.outer = r;
                }
            }
        };
        let start = || {
            let o = Obs { now: 1.0, displays: 1, scale: 1.0, outer, frame: FRAME, mode: Mode::Normal };
            (SizeGuard::default(), o)
        };
        // 片方を抜いて縮んでも、つなぎ直したら元の場所と幅に戻る (2 回続けても同じ)
        let (mut g, mut o) = start();
        run(&mut g, &mut o, &two);
        for _ in 0..2 {
            o.displays = 2;
            run(&mut g, &mut o, &one);
            assert!(o.outer.width() <= 1920.0 + FRAME.x, "{:?}", o.outer);
            o.displays = 1;
            run(&mut g, &mut o, &two);
            assert_eq!(o.outer, outer);
        }
        // 別の画面が無くなって構成が変わっても、またがったままなら、その構成で覚え直す
        let (mut g, mut o) = start();
        o.displays = 3;
        run(&mut g, &mut o, &two);
        o.displays = 1;
        run(&mut g, &mut o, &two);
        o.displays = 2;
        run(&mut g, &mut o, &one);
        assert_ne!(o.outer, outer);
        o.displays = 1;
        run(&mut g, &mut o, &two);
        assert_eq!(o.outer, outer);
        // 戻った後に、またがったまま場所だけ変えられたら、次は新しい場所へ戻す
        let moved = outer.translate(Vec2::new(40.0, 60.0));
        o.outer = moved;
        run(&mut g, &mut o, &two);
        o.displays = 2;
        run(&mut g, &mut o, &one);
        assert_ne!(o.outer, moved);
        o.displays = 1;
        run(&mut g, &mut o, &two);
        assert_eq!(o.outer, moved);
        // 抜いている間に、ほかのツールで場所だけ変えられたら、つなぎ直しても戻さない
        let (mut g, mut o) = start();
        run(&mut g, &mut o, &two);
        o.displays = 2;
        run(&mut g, &mut o, &one);
        let moved = o.outer.translate(Vec2::new(0.0, 60.0));
        o.outer = moved;
        run(&mut g, &mut o, &one);
        o.displays = 1;
        run(&mut g, &mut o, &two);
        assert_eq!(o.outer.min, moved.min);
        // 抜いている間に自分で大きさを変えたら、つなぎ直しても戻さない
        let (mut g, mut o) = start();
        run(&mut g, &mut o, &two);
        o.displays = 2;
        run(&mut g, &mut o, &one);
        let own = Rect::from_min_size(Pos2::new(50.0, 50.0), Vec2::new(800.0, 600.0));
        o.mode = Mode::Busy;
        o.outer = own;
        run(&mut g, &mut o, &one);
        o.mode = Mode::Normal;
        run(&mut g, &mut o, &one);
        o.displays = 1;
        run(&mut g, &mut o, &two);
        assert_eq!(o.outer, own);
    }

    #[test]
    fn window_across_two_screens_is_kept_when_a_third_changes() {
        let right = fhd().translate(Vec2::new(1920.0, 0.0));
        let work = |p: Pos2| Some(if p.x < 1920.0 { fhd() } else { right });
        let outer = Rect::from_min_size(Pos2::new(300.0, 100.0), Vec2::new(2500.0, 700.0));
        let mut g = SizeGuard::default();
        let mut o = Obs { now: 1.0, displays: 1, scale: 1.0, outer, frame: FRAME, mode: Mode::Normal };
        g.step(o, MIN, DEF, &work);
        o.displays = 2;
        for _ in 0..40 {
            o.now += 0.1;
            assert_eq!(g.step(o, MIN, DEF, &work).rect, None);
        }
        // 高さだけ縮んだら、高さだけを戻す
        o.displays = 4;
        o.outer = Rect::from_min_size(outer.min, Vec2::new(2500.0, 400.0));
        let mut fixed = None;
        for _ in 0..40 {
            o.now += 0.1;
            if let Some(r) = g.step(o, MIN, DEF, &work).rect {
                o.outer = r;
                fixed = Some(r);
            }
        }
        assert_eq!(fixed, Some(outer));
        // 右の画面が無くなったら、残った画面に収める
        o.displays = 3;
        let mut got = None;
        for _ in 0..40 {
            o.now += 0.1;
            got = got.or(g.step(o, MIN, DEF, &|_| Some(fhd())).rect);
        }
        assert!(got.is_some_and(|r| r.right() <= 1920.0 + FRAME.x));
    }

    #[test]
    fn minimum_size_follows_the_scale() {
        let mut w = W::new(Vec2::new(900.0, 600.0), 1.5, uhd());
        assert!(w.step().reset_min);
        assert!(!w.step().reset_min);
        w.o.scale = 1.0;
        let mut n = 0;
        for _ in 0..60 {
            n += w.step().reset_min as i32;
            w.o.now += 0.05;
        }
        assert_eq!(n, 1);
    }
}
