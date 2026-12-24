//! `MdDoc` を egui で描く (dev1 は読み取り専用)

use super::link::{image_uri, resolve_image, AnchorSlugger};
use super::highlight::Highlighter;
use super::sync::BlockPos;
use super::{Align, Block, BlockKind, Inline, Item, MdDoc};
use crate::math::{self, MathBox, MathCache, MathMode};
use eframe::egui::{
    self, text::LayoutJob, Color32, FontFamily, FontId, Galley, Label, RichText, Stroke, TextFormat, TextWrapMode,
};
use std::path::PathBuf;

mod edit;
mod replace;
pub use replace::{count_all as count_all_hits, find_all as find_all_hits, replace_hits, Replaced, HIT_BYTES, LEAF_BYTES};
pub use edit::{table_menu_items, table_size_picker, BlocksCopy, CommitKind, EditCommit, EditIn, EditInfo, FormatCmd, TableCopy, UndoReq};
use egui::text_edit::TextEditState;

/// 太字に使うフォントの家族名。`setup_fonts` が Windows の太字フォント (meiryob.ttc など) を
/// 見つけたときだけ登録する (日本語のフォントもあれば、英字は同梱の Ubuntu Bold)。
/// 登録されていなければ、太字は強調色で代用する
pub const BOLD_FAMILY: &str = "md_bold";

/// プレビューの本文に使うフォントの家族名。`setup_fonts` が日本語のフォント (meiryo.ttc など) を
/// 見つけたときだけ登録する (英字は Ubuntu、日本語と全角の記号はメイリオ。画面の部品の文字とは別に整える)。
/// 登録されていなければ、本文は `FontFamily::Proportional` で描く
pub const TEXT_FAMILY: &str = "md_text";

/// プレビューの本文の家族 (`TEXT_FAMILY` が無ければ `Proportional`)
fn text_family(ctx: &egui::Context) -> FontFamily {
    let f = FontFamily::Name(TEXT_FAMILY.into());
    if ctx.fonts(|fs| fs.families().contains(&f)) {
        f
    } else {
        FontFamily::Proportional
    }
}

/// 描画の設定
#[derive(Clone, Debug)]
pub struct ViewOpts {
    /// 本文の文字の大きさ (「表示」メニューの文字サイズ)
    pub font_size: f32,
    /// Markdown ファイルのあるフォルダー (ローカル画像の相対パスの基準。無題なら `None`)
    pub base_dir: Option<PathBuf>,
    /// このフレームでスクロールして見せる見出しの名前 (`#名前` のリンク。`AnchorSlugger` の規則)
    pub scroll_to: Option<String>,
    /// このフレームで縦のスクロール量をこの値にする (分割のスクロール位置の同期)。
    /// `scroll_to` があるときは無視する
    pub set_scroll_y: Option<f32>,
    /// 検索 (Ctrl+F) の一致の色付け・今の一致へのスクロール。検索バーが閉じている・検索語が空なら `None`
    pub find: Option<PreviewFind>,
}

/// 描いた文字の塊 (galley) を見分けるもの。ビューの種類に依らない (置換・JSON のツリーの編集にも使う)
/// - `start`: 塊を描いたブロック (葉・表のセルのブロック) の原文の開始バイト位置
/// - `idx`: ふだんは 0。表のセルのブロックが無いときだけ、セルの番号 (ブロックの中の複数の塊は、
///   通算した本文の位置 `PreviewHit::pos` で見分ける)
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct HitKey {
    pub start: usize,
    /// ブロックの中で同じ `start` を分けるための番号。ふだんは 0 (表のセルのブロックが無いときだけ、セルの番号)。
    /// 1 つのブロックの中の複数の塊は、通算した本文の位置 `PreviewHit::pos` で見分ける (読み取りの表示で
    /// 画像の前後に分かれていても、編集できる描画で 1 つの塊でも、同じ一致が同じ値になる)
    pub idx: usize,
}

/// プレビューの検索の一致 1 件
#[derive(Clone, Debug, PartialEq)]
pub struct PreviewHit {
    pub key: HitKey,
    /// 塊 (galley) の中の文字位置 (char。色付け・置換用。組んだ文字列の位置で、場所取りの文字も数える)
    pub range: std::ops::Range<usize>,
    /// ブロックの中で、塊をまたいで通算した「本文だけの」文字位置 (数式・画像・脚注の場所取りを 0 文字として数える)。
    /// 読み取りと編集できる描画で同じ一致が同じ値になるので、今の一致 (`PreviewFind::current`) の照合はこちらで行う
    pub pos: std::ops::Range<usize>,
    /// 一致の上端・下端 (スクロールの内容の上端からの距離。スクロール量と同じ座標)
    pub top: f32,
    pub bottom: f32,
}

/// 連続した F3 と文書の端での折り返し用に、先頭と末尾も保存する。
/// 中央の保存範囲は、今の一致 (未選択なら表示位置) に追従する。
#[derive(Clone, Debug, Default)]
pub struct FindPage {
    pub total: usize,
    /// 一覧から外れる場合も、表示上端からの初回移動先は両方向とも残す。
    pub view_top: f32,
    next: Option<(usize, HitKey, std::ops::Range<usize>)>,
    prev: Option<(usize, HitKey, std::ops::Range<usize>)>,
    skipped: usize,
    anchor: Option<usize>,
}

impl FindPage {
    const EDGE: usize = 128;
    const MID: usize = crate::search::MAX_STORED_MATCHES - 2 * Self::EDGE;

    pub fn initial_hit(&self, forward: bool) -> Option<(usize, HitKey, std::ops::Range<usize>)> {
        if forward { self.next.clone() } else { self.prev.clone() }
    }

    fn push(&mut self, hits: &mut Vec<PreviewHit>, hit: PreviewHit, anchor: bool) {
        let i = self.total;
        // 選択が編集で消えたかは全文を走査するまで分からない。選択中も候補を更新する。
        if self.next.is_none() && hit.bottom > self.view_top {
            self.next = Some((i, hit.key, hit.pos.clone()));
        }
        if hit.top < self.view_top {
            self.prev = Some((i, hit.key, hit.pos.clone()));
        }
        self.total += 1;
        if anchor && self.anchor.is_none() {
            self.anchor = Some(i);
        }
        // 中央と末尾はそれぞれ循環バッファとして使い、最後に一度だけ表示順に戻す。
        let cap = crate::search::MAX_STORED_MATCHES;
        if i < cap {
            hits.push(hit);
            return;
        }
        let oldest = cap - Self::EDGE + (i - cap) % Self::EDGE;
        let displaced = std::mem::replace(&mut hits[oldest], hit);
        if self.anchor.is_none_or(|a| i - Self::EDGE < a + Self::MID / 2) {
            hits[Self::EDGE + self.skipped % Self::MID] = displaced;
            self.skipped += 1;
        }
    }

    fn finish(&self, hits: &mut [PreviewHit]) {
        let mid_end = Self::EDGE + Self::MID;
        if self.skipped != 0 {
            hits[Self::EDGE..mid_end].rotate_left(self.skipped % Self::MID);
        }
        if self.total > hits.len() {
            let offset = (self.total - hits.len()) % Self::EDGE;
            hits[mid_end..].rotate_left(offset);
        }
    }

    /// 保存した一覧での番号を、全文での番号 (0 始まり) に戻す。
    pub fn ordinal(&self, i: usize) -> usize {
        if i < Self::EDGE {
            i
        } else if i < Self::EDGE + Self::MID {
            i + self.skipped
        } else {
            i + self.total.saturating_sub(crate::search::MAX_STORED_MATCHES)
        }
    }
}

/// プレビューの検索の入力
#[derive(Clone, Debug, Default)]
pub struct PreviewFind {
    pub query: String,
    pub case_sensitive: bool,
    /// 今選んでいる一致 (濃い色にする)。塊の識別と、塊の中の本文だけの文字位置 (`PreviewHit::pos`)
    pub current: Option<(HitKey, std::ops::Range<usize>)>,
    /// このフレームで、今の一致が見えるようにスクロールする
    pub scroll_to_current: bool,
    /// 一致に色を付ける (検索バーが開いているとき。閉じていても、F3 で続けられるよう一覧は作る)
    pub paint: bool,
    /// 色を付けるのは今の一致だけ (検索バーを閉じた後に F3 で移ったとき、移った先を示す)
    pub only_current: bool,
}

/// 描画の結果
#[derive(Clone, Debug, Default)]
pub struct PreviewOutput {
    /// ブロックがダブルクリックされたとき、その原文の位置 (バイト位置。ブロックの `src.start`)
    pub dblclick_src: Option<usize>,
    /// リンクが Ctrl+クリックされたとき、その行き先 (Markdown に書かれたまま)
    pub open_link: Option<String>,
    /// `ViewOpts::scroll_to` の見出しが見つかり、スクロールを頼んだ
    pub scrolled: bool,
    /// 描いた葉のブロックの (原文のバイト範囲, 上端, 下端)。縦位置はスクロールの内容の上端からの距離
    /// (スクロール量と同じ座標)。原文の順
    pub block_pos: Vec<BlockPos>,
    /// 描いた脚注の本文の (原文のバイト範囲, 上端, 下端)。脚注は文書の最後にまとめて描くので、lock_pos とは別にする
    pub footnote_pos: Vec<BlockPos>,
    /// リンクで移動した脚注の定義の先頭。同じスクロール位置になる脚注を区別する
    pub footnote_target: Option<usize>,
    /// 編集で書き換えた全文 (`EditIn::editable` のとき)
    pub edit: Option<EditCommit>,
    /// 利用者に知らせること (編集の書き戻しを断った理由など)。ビュー自身も、しばらくの間ポインターの近くに出す
    pub notice: Option<String>,
    /// Ctrl+Z / Ctrl+Y が押された (ソース側の履歴で戻す・進める)
    pub undo_req: Option<UndoReq>,
    /// 編集中のブロックの書式の状態 (ツールバーの表示用)。編集中でなければ `None`
    pub edit_info: Option<EditInfo>,
    /// 編集中のブロックの原文の行番号 (1 始まり)
    pub active_src_line: Option<usize>,
    /// 縦のスクロール量 (このフレームの描画の後)
    pub scroll_y: f32,
    /// スクロールの内容の高さ
    pub content_h: f32,
    /// 見えている範囲の高さ
    pub view_h: f32,
    /// 編集中のカーソルが見えるように、このフレームでスクロールした
    pub caret_scrolled: bool,
    /// 表のセルの範囲のコピー (クリップボードに入れる)
    pub table_copy: Option<TableCopy>,
    /// 段落 (の一部・複数) のコピー (クリップボードに入れる)
    pub blocks_copy: Option<BlocksCopy>,
    /// 検索の一致 (`ViewOpts::find` があるとき)。描いた順 (= 表示の上から下)
    pub find_hits: Vec<PreviewHit>,
    /// 保存範囲と、保存しなかった一致を含む件数
    pub find_page: FindPage,
    /// 描いた画像の範囲 (テスト用)
    #[cfg(test)]
    pub image_rects: Vec<egui::Rect>,
}

/// 描画中に持ち回る色・設定
struct Theme {
    /// 太字用のフォントが登録されているか
    bold_font: bool,
    /// 本文の文字の家族 (`text_family`)
    family: FontFamily,
    size: f32,
    text: Color32,
    strong: Color32,
    weak: Color32,
    link: Color32,
    code_bg: Color32,
    /// 解析できない数式を出す色
    err: Color32,
    /// 行内の等幅の文字 (コード・HTML) を本文の文字のベースラインに合わせるための、下への移動量
    /// (本文の文字の大きさに対する割合。`mono_baseline_k`)
    mono_k: f32,
    /// 1 あたりの画素の数 (`whole_size` に使う)
    ppp: f32,
}

/// 行内の要素を並べるときの基準
#[derive(Clone, Copy)]
struct Base {
    size: f32,
    color: Color32,
    /// 全体を太字にする (見出し・表の見出し)
    bold: bool,
}

struct Cx<'a> {
    th: Theme,
    out: &'a mut PreviewOutput,
    opts: &'a ViewOpts,
    /// 見出しの名前の重複の数え上げ (描いた順)
    slugger: AnchorSlugger,
    /// スクロールの内容の上端の画面上の y (ブロックの位置を内容の座標にするため)
    content_top: f32,
    /// `scroll_to` の見出しの、内容の上端からの距離 (描き終えてからスクロール量にする)
    scroll_target_y: Option<f32>,
    /// リストの項目の最初の行の文字の「見た目の中心」の y (画面上)。項目の最初のブロックが文章のとき、
    /// その最初のラベルを置いたときに記録する (`capture_first_line` が真の間だけ)
    first_line_center: Option<f32>,
    capture_first_line: bool,
    /// 数式の組版・画像のキャッシュ (フレームをまたいで持つ。`math_cache` を見ること)
    math: &'a mut MathCache,
    /// 入れ子の深さ (`render_blocks` の中。最上位のブロックを描いているときは 1)
    depth: usize,
    /// 最上位のブロックのうち、いま描いているものの番号
    top_idx: usize,
    /// 段落・見出しの編集の状態 (編集できるときだけ)
    ed: Option<edit::EdRt<'a>>,
    /// 検索の一致を記録するときの、いま描いているブロックの原文の開始位置 (`HitKey::start`)。
    /// 原文のないもの (まだ原文にない空の段落など) は `None`
    find_start: Option<usize>,
    /// 検索語の畳み込みと KMP 表は段落やセルごとに作り直さない。
    matcher: Option<crate::search::Matcher>,
    /// `HitKey::idx`: ふだんは 0。表のセルのブロックが無いときだけ、セルの番号
    find_seq: usize,
    /// 同じブロックの中で、これまでに記録した塊の本文の長さの合計 (`PreviewHit::pos` の通算のずらし)
    find_body: usize,
    /// 描き終えてから文字の上に重ねる一致の強調 (範囲, 背景色, 文字の塊, その左上, 描いたときの見える範囲)
    find_over: Vec<(egui::Rect, egui::Color32, std::sync::Arc<Galley>, egui::Pos2, egui::Rect)>,
    /// 次の `find_galley` の塊で、強調から除く範囲 (選択の文字の位置) と、下の背景も除くか。
    /// 選択の文字は上から重ねない (選択の色を残す)。編集欄の変換中・複数の段落の選択 (選択の色が強調の
    /// 背景より下にある) は、下の背景も塗らない (ソースの編集欄と同じ)
    find_cut: Option<((usize, usize), bool)>,
}

type GalleyHit = (std::ops::Range<usize>, std::ops::Range<usize>);

/// 組んだ塊の中の、検索語の一致 (組んだ文字列の文字位置の範囲, 本文だけの文字位置の範囲。昇順)。
/// 数式・画像・脚注の場所取りの文字 (透明) と `ATOM_CHAR`、`atoms` (読み取りの表示で、画像・脚注・数式の代わりに
/// 文字で出している範囲。文字位置) は検索の対象にしない: そこで文字列を区切り、各区間の中で探す
/// (区間をまたいで探すと、場所取りの文字と連なった本文の一致が、重ならない一致の列挙に食われる)。
/// 本文だけの文字位置は、その区切った部分を 0 文字として数えた位置
fn visit_galley_matches(
    galley: &Galley,
    matcher: &crate::search::Matcher,
    atoms: impl IntoIterator<Item = (usize, usize)>,
    mut visit: impl FnMut(GalleyHit) -> bool,
) -> usize {
    #[cfg(test)]
    FIND_SEARCHES.with(|c| c.set(c.get() + 1));
    let text = galley.job.text.as_str();
    // 数式・画像などの位置はどれも昇順。重複を除きながら読み、一致の一覧だけを持つ。
    let mut ph = galley.job.sections.iter()
        .filter(|s| is_math_ph(&s.format) && !s.byte_range.is_empty())
        .map(|s| (s.byte_range.start, s.byte_range.end)).peekable();
    let mut marks = char_ranges_to_bytes(text, atoms).peekable();
    let mut special = text.match_indices(super::rich::ATOM_CHAR).map(|(i, c)| (i, i + c.len())).peekable();
    let mut scanning = true;
    let (mut from, mut skipped) = (0, 0);
    let (mut prev_byte, mut prev_char) = (0, 0);
    loop {
        let &(to, next) = [ph.peek(), marks.peek(), special.peek()].into_iter().flatten().min()
            .unwrap_or(&(text.len(), text.len()));
        if scanning && from < to {
            matcher.for_each(&text[from..to], |s, e| {
                let (a, b) = (from + s, from + e);
                let start = prev_char + text[prev_byte..a].chars().count();
                let end = start + text[a..b].chars().count();
                scanning = visit((start..end, start - skipped..end - skipped));
                (prev_byte, prev_char) = (b, end);
                scanning
            });
        }
        if to == text.len() {
            break;
        }
        if next > from {
            skipped += text[to.max(from)..next].chars().count();
            from = next;
        }
        ph.next_if(|p| *p == (to, next));
        marks.next_if(|p| *p == (to, next));
        special.next_if(|p| *p == (to, next));
    }
    text.chars().count() - skipped
}

#[cfg(test)]
fn galley_matches(
    galley: &Galley, matcher: &crate::search::Matcher,
    atoms: impl IntoIterator<Item = (usize, usize)>, limit: usize,
) -> (Vec<GalleyHit>, usize, bool) {
    let mut hits = Vec::new();
    let mut capped = false;
    let body = visit_galley_matches(galley, matcher, atoms, |hit| {
        capped = hits.len() >= limit;
        if !capped {
            hits.push(hit);
        }
        !capped
    });
    (hits, body, capped)
}

/// 文字位置の範囲 (昇順・重ならない) をバイト位置の範囲に直す。文字列を 1 回だけ走査する
fn char_ranges_to_bytes<'a>(text: &'a str, ranges: impl IntoIterator<Item = (usize, usize)> + 'a)
    -> impl Iterator<Item = (usize, usize)> + 'a
{
    let mut it = text.char_indices().map(|(b, _)| b).chain(std::iter::once(text.len()));
    let mut ci = 0usize;
    let mut last = 0usize;
    let mut at = move |target: usize| -> usize {
        while ci <= target {
            match it.next() {
                Some(b) => last = b,
                None => return text.len(),
            }
            ci += 1;
        }
        last
    };
    ranges.into_iter().map(move |(a, b)| (at(a), at(b)))
}

/// 塊の中を検索した回数 (テスト用)
#[cfg(test)]
pub fn find_searches() -> usize {
    FIND_SEARCHES.with(|c| c.get())
}

/// 描いた一致の色の数 (テスト用。このスレッドで数えた累計)
#[cfg(test)]
pub fn find_shapes() -> usize {
    FIND_SHAPES.with(|c| c.get())
}

#[cfg(test)]
thread_local! {
    /// 表のセルの文字の位置を計算した回数 (テスト用。見えていないセルを飛ばすことの確認)
    static INK_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// 検索の背景として作った図形の数 (テスト用。見えない行の図形を作らないことの確認)
    static FIND_SHAPES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// 一致の強調の、下の背景と上から重ねる強調の、文字の数 (テスト用。編集中の選択・変換中の文字を除くことの確認)
    pub(super) static FIND_UNDER_OVER: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
    /// 塊の中を検索した回数 (テスト用。検索バーが閉じている間は描画で検索しないことの確認)
    static FIND_SEARCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// 最後に求めた今の一致の矩形と、そのときの見えている範囲 (テスト用)
    static FIND_CUR: std::cell::Cell<Option<(egui::Rect, egui::Rect)>> = const { std::cell::Cell::new(None) };
}

impl Cx<'_> {
    /// 検索の一致の一覧を作るか (検索語があるとき。バーが閉じていても作る: F3 で続けられるように)
    fn find_on(&self) -> bool {
        self.matcher.is_some()
    }

    /// 検索の一致を記録するブロックを切り替える (`idx` は 0、本文の通算位置も 0 から)
    fn find_scope(&mut self, start: Option<usize>) {
        self.find_start = start;
        self.find_seq = 0;
        self.find_body = 0;
    }

    /// 検索の色付けの場所を、本文の下に取っておく (検索中でなければ `None`)
    fn find_slot(&self, painter: &egui::Painter) -> Option<egui::layers::ShapeIdx> {
        self.find_on().then(|| painter.add(egui::Shape::Noop))
    }

    /// 組んだ塊 (`origin` はその左上の画面上の位置) の中の一致を `find_hits` に記録し、背景を描く。
    /// `slot` があればそこへ (本文の下に)、なければ今の位置に描く。
    /// 行の走査は 1 回だけ (一致と行を順に対応づける)。背景の図形は、見えている範囲 (`ui.clip_rect()`) に
    /// かかるものだけ作る。今の一致が横スクロールの枠からはみ出していれば、枠を動かして見せる
    fn find_galley(
        &mut self,
        ui: &egui::Ui,
        slot: Option<egui::layers::ShapeIdx>,
        galley: &std::sync::Arc<Galley>,
        origin: egui::Pos2,
        marks: &[Mark],
    ) {
        let opts = self.opts;
        let cut = self.find_cut.take();
        let Some(f) = opts.find.as_ref() else { return };
        let Some(start) = self.find_start else { return };
        let idx = self.find_seq;
        let key = HitKey { start, idx };
        let atoms = marks.iter().filter(|m| m.kind == MarkKind::Atom).map(|m| (m.start, m.end));
        let Some(matcher) = &self.matcher else { return };
        let body_off = self.find_body;
        let painter = ui.painter();
        let (normal, current) = (crate::MATCH_BG, crate::MATCH_BG_CURRENT);
        let origin = snap_pos(origin, ui.ctx().pixels_per_point());
        let clip = ui.clip_rect();
        let rows = &galley.rows;
        // 一致を順に読むので、行の先頭位置も前から一度だけ進める。
        let mut row_start = 0;
        let mut shapes = Vec::new();
        let mut cur_rect: Option<egui::Rect> = None;
        let mut ri = 0usize;
        self.find_body += visit_galley_matches(galley, matcher, atoms, |(r, p)| {
            let pos = p.start + body_off..p.end + body_off;
            let is_cur = f.current.as_ref().is_some_and(|(k, cr)| *k == key && *cr == pos);
            while ri + 1 < rows.len() && row_start + rows[ri].char_count_including_newline() <= r.start {
                row_start += rows[ri].char_count_including_newline();
                ri += 1;
            }
            let mut next_row = row_start;
            let (mut top, mut bottom) = (origin.y, origin.y);
            for (j, row) in rows.iter().enumerate().skip(ri) {
                let off = next_row;
                if off >= r.end && j > ri {
                    break;
                }
                if j == ri {
                    top = origin.y + row.rect.min.y;
                }
                bottom = origin.y + row.rect.max.y;
                next_row += row.char_count_including_newline();
                let (a, b) = (r.start.max(off), r.end.min(off + row.char_count_excluding_newline()));
                if a >= b || (!is_cur && (!f.paint || f.only_current || bottom < clip.top() || origin.y + row.rect.min.y > clip.bottom())) {
                    continue;
                }
                // `x_offset` は galley の中の x (行をずらした分を含む)。行の左端は足さない
                let rect_of = |a: usize, b: usize| {
                    egui::Rect::from_min_max(
                        egui::pos2(origin.x + row.x_offset(a - off), origin.y + row.rect.min.y),
                        egui::pos2(origin.x + row.x_offset(b - off), origin.y + row.rect.max.y),
                    )
                };
                let rc = rect_of(a, b);
                if is_cur {
                    cur_rect = Some(cur_rect.map_or(rc, |c| c.union(rc)));
                }
                if f.paint && (is_cur || !f.only_current) && rc.intersects(clip) {
                    #[cfg(test)]
                    FIND_SHAPES.with(|c| c.set(c.get() + 1));
                    let bg = if is_cur { current } else { normal };
                    let sel = cut.map(|(r, _)| r);
                    // 下の背景 (変換中は、変換中の文字の所を除く)
                    for (x, y) in crate::srcedit::minus((a, b), sel.filter(|_| cut.is_some_and(|(_, comp)| comp))) {
                        #[cfg(test)]
                        FIND_UNDER_OVER.with(|c| c.set((c.get().0 + y - x, c.get().1)));
                        shapes.push(egui::Shape::rect_filled(rect_of(x, y), 0.0, bg));
                    }
                    // 上から重ねる強調 (選択の文字の所を除く)
                    for (x, y) in crate::srcedit::minus((a, b), sel) {
                        #[cfg(test)]
                        FIND_UNDER_OVER.with(|c| c.set((c.get().0, c.get().1 + y - x)));
                        self.find_over.push((rect_of(x, y), bg, galley.clone(), origin, clip));
                    }
                }
            }
            let hit = PreviewHit { key, range: r, pos, top: top - self.content_top, bottom: bottom - self.content_top };
            let anchor = is_cur || (f.current.is_none() && hit.bottom > self.out.find_page.view_top);
            self.out.find_page.push(&mut self.out.find_hits, hit, anchor);
            true
        });
        match slot {
            Some(i) => painter.set(i, egui::Shape::Vec(shapes)),
            None => {
                painter.extend(shapes);
            }
        }
        #[cfg(test)]
        if let Some(rc) = cur_rect {
            FIND_CUR.with(|c| c.set(Some((rc, clip))));
        }
        // 横にはみ出した今の一致を見せる (縦の目標は今見えている範囲にして、縦は動かさない)
        if let Some(rc) = cur_rect.filter(|_| f.scroll_to_current) {
            if rc.left() < clip.left() || rc.right() > clip.right() {
                ui.scroll_to_rect(egui::Rect::from_x_y_ranges(rc.x_range(), clip.y_range()), None);
            }
        }
    }
}

/// 数式の場所を取る文字 (幅の細い英字。透明で描く)。同じ文字を `MATH_PH_COUNT` 個並べ、
/// 文字の間隔 (`extra_letter_spacing`) で、数式の幅にそろえる
const MATH_PH_CHAR: char = 'i';
const MATH_PH_COUNT: usize = 2;

/// 行の高さ (文字の大きさに対する倍率)。数式の入った行は、これを基準に高さを広げる
fn text_line_h(size: f32) -> f32 {
    size * 1.45
}

/// 数式の場所取りの文字か (文字を透明にしてあるので、それで見分ける)
fn is_math_ph(fmt: &TextFormat) -> bool {
    fmt.color == Color32::TRANSPARENT
}

/// 行内の数式 1 つぶん。`job` の文字 (文字数) の位置 `idx` から `MATH_PH_COUNT` 文字が、数式の場所取り
#[derive(Clone)]
struct MathPh {
    idx: usize,
    /// 場所取りの文字数 (行内の数式の解析結果では `MATH_PH_COUNT`、リッチテキストでは 1)
    count: usize,
    tex: String,
    display: bool,
    /// 場所取りの文字の大きさ (行の高さの基準を求める)
    size: f32,
    mbox: MathBox,
}

impl MathPh {
    fn mode(&self) -> MathMode {
        if self.display {
            MathMode::Display
        } else {
            MathMode::Inline
        }
    }
}

/// 数式を組むための道具 (文字の組みに使う `Context` とキャッシュ)
struct MathEnv<'a> {
    ctx: &'a egui::Context,
    cache: &'a mut MathCache,
}

/// 数式のキャッシュの入れ物。`egui::Context` の一時データに持たせ、フレームをまたいで使う
struct MathHolder {
    cache: MathCache,
    /// `begin_frame` を呼んだ最後の (ビューポート, パスの番号)。同じフレームで 2 回呼ばないため
    last: Option<(egui::ViewportId, u64)>,
}

type SharedMath = std::sync::Arc<std::sync::Mutex<MathHolder>>;

/// 数式の組版の待ち件数 (別のスレッドで組んでいる最中の数)。ヘルプが、結果が出そろって見本の高さが
/// 落ち着くまで、検索の移動をやり直すのに使う (読むだけ)
pub fn math_pending(ctx: &egui::Context) -> usize {
    math_cache(ctx).lock().unwrap_or_else(|e| e.into_inner()).cache.pending()
}

fn math_cache(ctx: &egui::Context) -> SharedMath {
    // `ctx.data_mut` のロックの中で別のロックを取らないよう、先に取り出す
    ctx.data_mut(|d| {
        d.get_temp_mut_or_insert_with::<SharedMath>(egui::Id::new("md_math_cache"), || {
            std::sync::Arc::new(std::sync::Mutex::new(MathHolder { cache: MathCache::default(), last: None }))
        })
        .clone()
    })
}

/// 行内の文字 (`LayoutJob` の文字の位置。文字数) の範囲とリンクの行き先
#[derive(Clone, Debug, PartialEq)]
struct LinkSpan {
    start: usize,
    end: usize,
    url: std::sync::Arc<str>,
}

/// 行き先が空のリンク (`[D:\x\a.txt]()` など) は、リンクの文字を行き先にする
/// (パスや URL をリンクの文字にだけ書いたときも開けるように)
fn fill_empty_link_urls(text: &str, links: &mut [LinkSpan]) {
    let mut chars = text.chars();
    let mut pos = 0;
    for l in links.iter_mut().filter(|l| l.url.trim().is_empty()) {
        let t: String = chars.by_ref().skip(l.start - pos).take(l.end - l.start).collect();
        l.url = t.trim().into();
        pos = l.end;
    }
}

/// 文字の範囲に自分で引く装飾の種類
#[derive(Clone, Copy, Debug, PartialEq)]
enum MarkKind {
    /// 下線 (リンク)
    Underline,
    /// 取り消し線
    Strike,
    /// インラインコードの背景
    Code,
    /// 描かない印: 画像・脚注・数式の代わりに文字で出している範囲 (検索の対象にしない)
    Atom,
}

/// 行内の文字 (文字数) の範囲と、その装飾。フォントごとに線の高さがずれないよう、
/// `TextFormat` の下線・取り消し線・背景は使わず、ガリーを作ったあとで自分で描く
#[derive(Clone, Debug, PartialEq)]
struct Mark {
    start: usize,
    end: usize,
    kind: MarkKind,
    color: Color32,
}

/// 1 文字ぶんの位置 (ガリーの左上からの距離)
#[derive(Clone, Copy, Debug, PartialEq)]
struct GlyphBox {
    x0: f32,
    x1: f32,
    /// ベースラインの y
    base: f32,
    ascent: f32,
    height: f32,
}

/// 1 行のうちの装飾の範囲 (行の中の文字をまとめたもの。線の高さは行で 1 つ)
#[derive(Clone, Copy, Debug, PartialEq)]
struct Seg {
    x0: f32,
    x1: f32,
    /// 範囲内の文字のベースラインのうち一番下
    base: f32,
    ascent: f32,
    height: f32,
}

/// 場所取りの文字の基準線を、同じ行の周りの文字 (上下の中央に置いてある) に合わせるための下への移動量。
/// 場所取りの文字の行の高さは、行を広げるために高くしてあるので、その分だけ上に置かれてしまう。
/// 場所取りでない文字は 0
fn math_ph_shift(g: &Galley, gl: &egui::epaint::text::Glyph, row: &egui::epaint::text::Row) -> f32 {
    match g.job.sections.get(gl.section_index as usize) {
        Some(sec) if is_math_ph(&sec.format) => (row.rect.height() - text_line_h(sec.format.font_id.size)) / 2.0,
        _ => 0.0,
    }
}

/// ガリーの各行の (行の先頭の文字の位置, 文字ごとの位置)。改行の文字も 1 文字として数える
fn galley_glyph_rows(g: &Galley) -> Vec<(usize, Vec<GlyphBox>)> {
    let mut idx = 0;
    let mut out = Vec::with_capacity(g.rows.len());
    for row in &g.rows {
        let boxes = row
            .glyphs
            .iter()
            .map(|gl| GlyphBox {
                x0: gl.pos.x,
                x1: gl.pos.x + gl.advance_width,
                base: gl.pos.y + math_ph_shift(g, gl, row),
                ascent: gl.font_ascent,
                height: gl.font_height,
            })
            .collect();
        out.push((idx, boxes));
        idx += row.glyphs.len() + usize::from(row.ends_with_newline);
    }
    out
}

/// 文字の範囲 `start..end` を、行ごとの区間にする
fn mark_segments(rows: &[(usize, Vec<GlyphBox>)], start: usize, end: usize) -> Vec<Seg> {
    let mut out = Vec::new();
    let row = rows.partition_point(|(first, boxes)| first + boxes.len() <= start);
    for (first, boxes) in rows[row..].iter().take_while(|(first, _)| *first < end) {
        let lo = start.max(*first);
        let hi = end.min(first + boxes.len());
        if lo >= hi {
            continue;
        }
        let sl = &boxes[lo - first..hi - first];
        out.push(Seg {
            x0: sl.iter().map(|b| b.x0).fold(f32::MAX, f32::min),
            x1: sl.iter().map(|b| b.x1).fold(f32::MIN, f32::max),
            base: sl.iter().map(|b| b.base).fold(f32::MIN, f32::max),
            ascent: sl.iter().map(|b| b.ascent).fold(0.0, f32::max),
            height: sl.iter().map(|b| b.height).fold(0.0, f32::max),
        });
    }
    out
}

/// 下線の y (ベースラインの少し下)
fn underline_y(s: &Seg) -> f32 {
    s.base + (s.ascent * 0.15).max(1.5)
}

/// 取り消し線の y (小文字の高さの中ほど)
fn strike_y(s: &Seg) -> f32 {
    s.base - s.ascent * 0.3
}

/// 装飾の図形を作る: (文字の下に敷く背景, 文字の上に引く線)。`origin` はガリーの左上の画面上の位置
fn mark_shapes(origin: egui::Pos2, g: &Galley, marks: &[Mark]) -> (Vec<egui::Shape>, Vec<egui::Shape>) {
    let (mut bg, mut lines) = (Vec::new(), Vec::new());
    if marks.is_empty() {
        return (bg, lines);
    }
    let rows = galley_glyph_rows(g);
    for m in marks.iter().filter(|m| m.kind != MarkKind::Atom) {
        for s in mark_segments(&rows, m.start, m.end) {
            let p = |x: f32, y: f32| origin + egui::vec2(x, y);
            match m.kind {
                MarkKind::Code => {
                    let top = s.base - s.ascent;
                    let r = egui::Rect::from_min_max(p(s.x0, top), p(s.x1, top + s.height)).expand2(egui::vec2(1.0, 1.0));
                    bg.push(egui::Shape::rect_filled(r, 3.0, m.color));
                }
                MarkKind::Underline => {
                    let y = underline_y(&s);
                    lines.push(egui::Shape::line_segment([p(s.x0, y), p(s.x1, y)], Stroke::new(1.0, m.color)));
                }
                MarkKind::Strike => {
                    let y = strike_y(&s);
                    lines.push(egui::Shape::line_segment([p(s.x0, y), p(s.x1, y)], Stroke::new(1.0, m.color)));
                }
                MarkKind::Atom => {}
            }
        }
    }
    (bg, lines)
}

/// 色 `fg` を、背景 `bg` の上に割合 `a` で重ねた色
fn mix(bg: Color32, fg: Color32, a: f32) -> Color32 {
    let m = |b: u8, f: u8| (b as f32 * (1.0 - a) + f as f32 * a).round().clamp(0.0, 255.0) as u8;
    Color32::from_rgb(m(bg.r(), fg.r()), m(bg.g(), fg.g()), m(bg.b(), fg.b()))
}

/// 見出しなどの、行内の要素の文字だけ (アンカーの名前を作る材料)
fn plain_text(inlines: &[Inline]) -> String {
    let mut s = String::new();
    for i in inlines {
        match i {
            Inline::Text { text, .. } => s.push_str(text),
            Inline::Image { alt, .. } => s.push_str(alt),
            Inline::SoftBreak | Inline::HardBreak => s.push(' '),
            Inline::Math { tex, .. } => s.push_str(tex),
            Inline::Html(_) | Inline::FootnoteRef(_) => {}
        }
    }
    s
}

thread_local! {
    /// 描いている文書の脚注の番号 (名前 (小文字) → 番号。最初に参照した順)
    static FOOTNOTE_NUMS: std::cell::RefCell<std::collections::HashMap<String, usize>> = std::cell::RefCell::new(std::collections::HashMap::new());
}

/// 文書の脚注に番号を付ける (参照した順。参照のない脚注は、その後ろに本文の順)
fn number_footnotes(blocks: &[Block]) -> std::collections::HashMap<String, usize> {
    fn refs(inl: &[Inline], out: &mut Vec<String>) {
        for i in inl {
            if let Inline::FootnoteRef(l) = i {
                out.push(l.to_lowercase());
            }
        }
    }
    fn walk(blocks: &[Block], r: &mut Vec<String>, defs: &mut Vec<String>) {
        for b in blocks {
            match &b.kind {
                BlockKind::Paragraph { inlines } | BlockKind::Heading { inlines, .. } => refs(inlines, r),
                BlockKind::Quote { blocks } => walk(blocks, r, defs),
                BlockKind::List { items, .. } => items.iter().for_each(|it| walk(&it.blocks, r, defs)),
                BlockKind::Table { head, rows, .. } => {
                    head.iter().chain(rows.iter().flatten()).for_each(|c| refs(c, r));
                }
                BlockKind::Footnote { label, blocks } => {
                    defs.push(label.to_lowercase());
                    walk(blocks, r, defs);
                }
                _ => {}
            }
        }
    }
    let (mut r, mut defs) = (Vec::new(), Vec::new());
    walk(blocks, &mut r, &mut defs);
    let mut map = std::collections::HashMap::new();
    for l in r.into_iter().chain(defs) {
        let n = map.len() + 1;
        map.entry(l).or_insert(n);
    }
    map
}

/// 脚注の番号を、描く前に決めておく
fn set_footnote_numbers(blocks: &[Block]) {
    let m = number_footnotes(blocks);
    FOOTNOTE_NUMS.with(|v| *v.borrow_mut() = m);
}

/// 脚注の番号 (分からなければ名前)
fn footnote_number(label: &str) -> String {
    FOOTNOTE_NUMS.with(|v| v.borrow().get(&label.to_lowercase()).map_or_else(|| label.to_string(), |n| n.to_string()))
}

/// 脚注の番号 (並べ替え用。分からなければ大きな値)
fn footnote_order(label: &str) -> usize {
    FOOTNOTE_NUMS.with(|v| v.borrow().get(&label.to_lowercase()).copied().unwrap_or(usize::MAX))
}

/// 脚注へのリンク (`#fn-名前`) と、脚注から参照へ戻るリンク (`#fnref-名前`)
fn footnote_url(label: &str) -> String {
    format!("#fn-{}", label.to_lowercase())
}

fn footnote_back_url(label: &str) -> String {
    format!("#fnref-{}", label.to_lowercase())
}

/// プレビューの文字の大きさ (整数にそろえる)。egui は、画素に丸めた大きさが同じ字形を使い回す。
/// ごく近い大きさ (24.7 と 25 など) が混ざると、先に使ったほうの基準線が使われて、半角と全角が 1 画素ずれるため。
/// 縮小して 1 が 1 画素より小さいとき (`ppp` が 1 未満) は、画素の数を整数にする
pub(crate) fn whole_size(size: f32, ppp: f32) -> f32 {
    let k = ppp.min(1.0);
    (size * k).round().max(1.0) / k
}

/// 見出しの文字の大きさ
pub(crate) fn heading_size(size: f32, level: u8, ppp: f32) -> f32 {
    whole_size(size * heading_scale(level), ppp)
}

/// 見出しの倍率
fn heading_scale(level: u8) -> f32 {
    match level {
        1 => 2.0,
        2 => 1.6,
        3 => 1.3,
        4 => 1.15,
        5 => 1.0,
        _ => 0.9,
    }
}

/// 日本語・中国語・全角の文字か (改行の詰めの判定用)
fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x2E80..=0x2FDF   // 部首
        | 0x3000..=0x30FF // 句読点・かな
        | 0x31F0..=0x31FF
        | 0x3400..=0x4DBF // 漢字 (拡張 A)
        | 0x4E00..=0x9FFF // 漢字
        | 0xF900..=0xFAFF
        | 0xFF00..=0xFFEF // 全角・半角形
        | 0x20000..=0x2FFFF)
}

/// 段落内の改行 (SoftBreak) を、前後の文字から詰める (空) か空白にするかを決める。
/// 両側とも日本語などの全角の文字なら空、それ以外は空白
fn softbreak_joiner(prev: Option<char>, next: Option<char>) -> &'static str {
    match (prev, next) {
        (Some(a), Some(b)) if is_cjk(a) && is_cjk(b) => "",
        _ => " ",
    }
}

/// 行内の要素の端の文字 (`last` が true なら末尾、false なら先頭)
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

/// 等幅の文字 (大きさは本文の 0.92 倍) と本文の文字を、同じ行 (同じ行の高さ) に置いたときの、
/// 基準線の差 (本文 − 等幅) を、本文の文字の大きさで割った値。
/// フォントごとに ascent が違うので、等幅の文字は本文の文字より上に置かれる。実際に組んで測る
fn mono_baseline_k(ctx: &egui::Context, family: &FontFamily) -> f32 {
    const S: f32 = 100.0;
    let raw = |family: FontFamily, size: f32| {
        let mut job = LayoutJob::default();
        job.append(
            "H",
            0.0,
            TextFormat { font_id: FontId::new(size, family), line_height: Some(text_line_h(S)), ..Default::default() },
        );
        let g = ctx.fonts(|f| f.layout_job(job));
        g.rows.first().and_then(|r| r.glyphs.first()).map(|gl| gl.font_impl_ascent + 0.5 * (gl.font_height - gl.font_impl_height))
    };
    match (raw(family.clone(), S), raw(FontFamily::Monospace, S * MONO_SCALE)) {
        (Some(b), Some(m)) => (b - m) / S,
        _ => 0.0,
    }
}

/// 行内の等幅の文字の、本文に対する大きさの割合
const MONO_SCALE: f32 = 0.92;

/// 行内の等幅の文字の書式。ベースラインを本文の文字に合わせるため、行の高さを縮めて
/// 上下の中央に置く (中央に置くと、縮めたぶんの半分だけ下がる)
fn mono_format(base_size: f32, color: Color32, th: &Theme) -> TextFormat {
    let lh = text_line_h(base_size);
    let dy = th.mono_k * base_size;
    TextFormat {
        font_id: FontId::new(base_size * MONO_SCALE, FontFamily::Monospace),
        color,
        line_height: Some((lh - 2.0 * dy).clamp(base_size, lh * 1.5)),
        valign: egui::Align::Center,
        ..Default::default()
    }
}

/// 数式の場所取りを作る: (場所取りの文字列, 書式)。
/// 場所取りは同じ文字を並べ、文字の間隔で数式の幅にそろえる。行は、数式が収まるまで広げる
/// (文字を行の上下の中央に置く `valign` を使い、数式の上下に必要なだけ両側へ広げる)。
/// 数式のベースラインは、組んだあとに場所取りの文字の位置から求める (`math_anchors`)
fn math_placeholder(ctx: &egui::Context, m: &MathBox, font_id: FontId) -> (String, TextFormat) {
    math_placeholder_n(ctx, m, font_id, MATH_PH_COUNT)
}

/// `math_placeholder` の、場所取りの文字数を決められる版 (リッチテキストでは 1 文字)
fn math_placeholder_n(ctx: &egui::Context, m: &MathBox, font_id: FontId, count: usize) -> (String, TextFormat) {
    let size = font_id.size;
    let (adv, ascent) = ctx.fonts(|f| {
        let adv = f.glyph_width(&font_id, MATH_PH_CHAR);
        let g = f.layout_no_wrap("x".to_string(), font_id.clone(), Color32::WHITE);
        let a = g.rows.first().and_then(|r| r.glyphs.first()).map_or(size * 0.8, |gl| gl.pos.y);
        (adv, a)
    });
    let lt = text_line_h(size);
    let descent = lt - ascent;
    let grow = (m.ascent - ascent).max(m.descent - descent).max(0.0);
    let text: String = std::iter::repeat(MATH_PH_CHAR).take(count).collect();
    let fmt = TextFormat {
        font_id,
        color: Color32::TRANSPARENT,
        line_height: Some((lt + 2.0 * grow).ceil()),
        extra_letter_spacing: m.width - adv * count as f32,
        // 行の上端に寄せる (既定は下端。同じ行に高さの違う数式が複数あっても、基準線の位置を同じ式で求めるため)
        valign: egui::Align::Min,
        ..Default::default()
    };
    (text, fmt)
}

/// 文字の書式 (太字・斜体・コード・リンク・取り消し線) から、`TextFormat` と、自分で引く装飾を決める
fn inline_format(
    base: Base,
    th: &Theme,
    strong: bool,
    emph: bool,
    code: bool,
    link: bool,
    strike: bool,
) -> (TextFormat, Vec<(MarkKind, Color32)>) {
    let strong = strong || base.bold;
    let mut fmt = TextFormat {
        font_id: FontId::new(base.size, th.family.clone()),
        color: base.color,
        line_height: Some(base.size * 1.45),
        italics: emph,
        ..Default::default()
    };
    let mut decos: Vec<(MarkKind, Color32)> = Vec::new();
    if code {
        fmt = TextFormat { italics: emph, ..mono_format(base.size, base.color, th) };
        decos.push((MarkKind::Code, th.code_bg));
    } else if strong && th.bold_font {
        fmt.font_id = FontId::new(base.size, FontFamily::Name(BOLD_FAMILY.into()));
    }
    if strong && !th.bold_font && !code {
        fmt.color = th.strong;
    }
    if link {
        fmt.color = th.link;
        decos.push((MarkKind::Underline, th.link));
    }
    if strike {
        decos.push((MarkKind::Strike, fmt.color));
    }
    (fmt, decos)
}

/// 行内の要素を 1 つの `LayoutJob` にする (数式は文字のまま)
#[cfg(test)]
fn build_job(inlines: &[Inline], base: Base, th: &Theme) -> (LayoutJob, Vec<LinkSpan>, Vec<Mark>) {
    let (job, links, marks, _) = build_job_math(inlines, base, th, None);
    (job, links, marks)
}

/// 行内の要素を 1 つの `LayoutJob` にする。`env` があれば数式を組み、数式の場所に場所取りの文字を置く
/// (その位置を返す)。`env` がなければ (または数式を解析できなければ) 元の書き方を文字で出す
fn build_job_math(
    inlines: &[Inline],
    base: Base,
    th: &Theme,
    mut env: Option<&mut MathEnv>,
) -> (LayoutJob, Vec<LinkSpan>, Vec<Mark>, Vec<MathPh>) {
    let mut job = LayoutJob::default();
    let mut links: Vec<LinkSpan> = Vec::new();
    let mut marks: Vec<Mark> = Vec::new();
    let mut maths: Vec<MathPh> = Vec::new();
    // 場所取りの区間 (`job.sections` の番号)
    let mut ph_sections: Vec<usize> = Vec::new();
    // リンクと装飾の範囲を、追加した文字の範囲で記録する
    let n = std::cell::Cell::new(0usize);
    let mut add = |job: &mut LayoutJob, text: &str, fmt: TextFormat, link: Option<&std::sync::Arc<str>>, decos: &[(MarkKind, Color32)]| {
        let start = n.get();
        job.append(text, 0.0, fmt);
        let end = start + text.chars().count();
        n.set(end);
        if let Some(url) = link {
            match links.last_mut() {
                Some(l) if l.end == start && &l.url == url => l.end = end,
                _ => links.push(LinkSpan { start, end, url: url.clone() }),
            }
        }
        if start == end {
            return;
        }
        for &(kind, color) in decos {
            match marks.iter_mut().rev().find(|m| m.kind == kind) {
                Some(m) if m.end == start && m.color == color => m.end = end,
                _ => marks.push(Mark { start, end, kind, color }),
            }
        }
    };
    let line_h = Some(base.size * 1.45);
    let bold_family = FontFamily::Name(BOLD_FAMILY.into());
    for (i, inl) in inlines.iter().enumerate() {
        match inl {
            Inline::Text { text, style } => {
                let (fmt, decos) = inline_format(base, th, style.strong, style.emph, style.code, style.link.is_some(), style.strike);
                add(&mut job, text, fmt, style.link.as_ref(), &decos);
            }
            Inline::SoftBreak => {
                let j = softbreak_joiner(
                    edge_char(i.checked_sub(1).and_then(|p| inlines.get(p)), true),
                    edge_char(inlines.get(i + 1), false),
                );
                if !j.is_empty() {
                    let fmt = TextFormat {
                        font_id: FontId::new(base.size, th.family.clone()),
                        color: base.color,
                        line_height: line_h,
                        ..Default::default()
                    };
                    add(&mut job, j, fmt, None, &[]);
                }
            }
            Inline::HardBreak => {
                let fmt = TextFormat {
                    font_id: FontId::new(base.size, th.family.clone()),
                    color: base.color,
                    line_height: line_h,
                    ..Default::default()
                };
                add(&mut job, "\n", fmt, None, &[]);
            }
            Inline::Image { alt, style, .. } => {
                let fmt = TextFormat {
                    font_id: FontId::new(base.size, th.family.clone()),
                    color: th.weak,
                    line_height: line_h,
                    ..Default::default()
                };
                let decos: &[(MarkKind, Color32)] = if style.link.is_some() {
                    &[(MarkKind::Underline, th.weak), (MarkKind::Atom, Color32::TRANSPARENT)]
                } else {
                    &[(MarkKind::Atom, Color32::TRANSPARENT)]
                };
                add(&mut job, &format!("[画像: {alt}]"), fmt, style.link.as_ref(), decos);
            }
            Inline::Html(raw) => {
                let fmt = mono_format(base.size, th.weak, th);
                add(&mut job, raw, fmt, None, &[]);
            }
            Inline::FootnoteRef(label) => {
                // 小さい番号を上に寄せて (Ctrl+クリックで脚注へ)
                let fmt = TextFormat {
                    font_id: FontId::new(whole_size(base.size * 0.7, th.ppp), th.family.clone()),
                    color: th.link,
                    line_height: line_h,
                    valign: egui::Align::TOP,
                    ..Default::default()
                };
                add(&mut job, &footnote_number(label), fmt, Some(&footnote_url(label).into()), &[(MarkKind::Atom, Color32::TRANSPARENT)]);
            }
            Inline::Math { tex, display, style } => {
                let mode = if *display { MathMode::Display } else { MathMode::Inline };
                // 行内には、`$$` の書き方でも行内の形で組む
                let built = env
                    .as_deref_mut()
                    .map(|e| e.cache.get(e.ctx, tex, MathMode::Inline, base.size, base.color).map(|m| (e.ctx, m)));
                match built {
                    Some(Ok((ctx, m))) => {
                        let family = if base.bold && th.bold_font { bold_family.clone() } else { th.family.clone() };
                        let (text, fmt) = math_placeholder(ctx, &m, FontId::new(base.size, family));
                        let idx = n.get();
                        ph_sections.push(job.sections.len());
                        add(&mut job, &text, fmt, style.link.as_ref(), &[]);
                        maths.push(MathPh { idx, count: MATH_PH_COUNT, tex: tex.clone(), display: *display, size: base.size, mbox: m });
                    }
                    other => {
                        // 数式を使わないとき・解析できないときは、元の書き方を (解析できないなら赤で) 出す
                        let color = if matches!(other, Some(Err(_))) { th.err } else { base.color };
                        let fmt = TextFormat {
                            font_id: FontId::new(base.size, th.family.clone()),
                            color,
                            line_height: line_h,
                            ..Default::default()
                        };
                        add(&mut job, &math::markdown_source(tex, mode), fmt, style.link.as_ref(), &[(MarkKind::Atom, Color32::TRANSPARENT)]);
                    }
                }
            }
        }
    }
    // 数式の入った行を広げるため、場所取り以外の文字は行の上下の中央に置く
    // (行が広がっていないときは、置く位置は変わらない)
    if !ph_sections.is_empty() {
        for (i, sec) in job.sections.iter_mut().enumerate() {
            if ph_sections.binary_search(&i).is_err() {
                sec.format.valign = egui::Align::Center;
            }
        }
    }
    fill_empty_link_urls(&job.text, &mut links);
    (job, links, marks, maths)
}

/// プレビューを描く。縦スクロールは呼び出し側ではなく、ここで持つ (`id_salt` でスクロール位置を分ける)
#[cfg(test)]
pub fn show(ui: &mut egui::Ui, doc: &MdDoc, opts: &ViewOpts, id_salt: egui::Id) -> PreviewOutput {
    show_edit(ui, doc, opts, &EditIn::default(), id_salt)
}

/// `show` の、段落・見出しの直接編集つきの版
pub fn show_edit(ui: &mut egui::Ui, doc: &MdDoc, opts: &ViewOpts, edit: &EditIn, id_salt: egui::Id) -> PreviewOutput {
    let mut out = PreviewOutput::default();
    let bold_font = ui.fonts(|f| f.families().contains(&FontFamily::Name(BOLD_FAMILY.into())));
    let family = text_family(ui.ctx());
    let mono_k = mono_baseline_k(ui.ctx(), &family);
    let v = ui.visuals();
    let th = Theme {
        bold_font,
        family,
        size: whole_size(opts.font_size, ui.ctx().pixels_per_point()),
        text: v.text_color(),
        strong: v.strong_text_color(),
        weak: v.weak_text_color(),
        link: v.hyperlink_color,
        code_bg: v.code_bg_color,
        err: v.error_fg_color,
        mono_k,
        ppp: ui.ctx().pixels_per_point(),
    };
    // 数式のキャッシュは、フレームをまたいで持つ。フレームの初めの処理 (別スレッドの結果の受け取りなど) は
    // 同じフレームで 1 回だけ行う
    let shared = math_cache(ui.ctx());
    let mut holder = shared.lock().unwrap_or_else(|e| e.into_inner());
    let frame = (ui.ctx().viewport_id(), ui.ctx().cumulative_pass_nr());
    if holder.last != Some(frame) {
        holder.last = Some(frame);
        holder.cache.begin_frame(ui.ctx());
    }
    let mut cx = Cx {
        th,
        out: &mut out,
        opts,
        slugger: AnchorSlugger::default(),
        content_top: 0.0,
        scroll_target_y: None,
        first_line_center: None,
        capture_first_line: false,
        math: &mut holder.cache,
        depth: 0,
        top_idx: 0,
        ed: edit.editable.then(|| edit::EdRt::begin(ui.ctx(), doc, opts, edit, id_salt)),
        find_start: None,
        matcher: opts.find.as_ref().map(|f| crate::search::Matcher::new(&f.query, f.case_sensitive)),
        find_seq: 0,
        find_body: 0,
        find_cut: None,
        find_over: Vec::new(),
    };
    // ドラッグは文字の選択に使うので、ドラッグでスクロールしない (ホイール・スクロールバーで動かす)
    let mut area = egui::ScrollArea::vertical().id_salt(id_salt).auto_shrink([false, false]).drag_to_scroll(false);
    if let (Some(y), None) = (opts.set_scroll_y, opts.scroll_to.as_ref()) {
        area = area.vertical_scroll_offset(y.max(0.0));
    }
    let mut shown = area.show_viewport(ui, |ui, viewport| {
            cx.content_top = ui.cursor().top();
            cx.out.find_page.view_top = viewport.top();
            egui::Frame::none().inner_margin(12.0).show(ui, |ui| {
                // 間隔は自分で決める
                ui.spacing_mut().item_spacing.y = 0.0;
                set_footnote_numbers(&doc.blocks);
                render_blocks(&mut cx, ui, &doc.blocks, id_salt, false);
                // 一致の強調は、文字を描き終えてから上に重ねる (文字を先に描く所と後に描く所があるので、まとめて最後に)
                // 同じ塊の一致はまとめて 1 回で描く
                let over = std::mem::take(&mut cx.find_over);
                let mut i = 0;
                while i < over.len() {
                    let (_, _, g, pos, clip) = &over[i];
                    let mut j = i + 1;
                    while j < over.len() && std::sync::Arc::ptr_eq(&over[j].2, g) && over[j].3 == *pos && over[j].4 == *clip {
                        j += 1;
                    }
                    let rects: Vec<(egui::Rect, Color32)> = over[i..j].iter().map(|(r, bg, ..)| (*r, *bg)).collect();
                    crate::paint_matches(&ui.painter().with_clip_rect(*clip), g, *pos, &rects);
                    i = j;
                }
            });
        });
    cx.out.find_page.finish(&mut cx.out.find_hits);
    let target_y = cx.scroll_target_y.take();
    // 見出しへのスクロール。`scroll_to_rect` は入れ子の ScrollArea (表の横スクロールなど) に
    // 縦の目標を取られてしまうので、スクロール量を直接決める
    if let Some(y) = target_y {
        let max = (shown.content_size.y - shown.inner_rect.height()).max(0.0);
        shown.state.offset.y = (y - 8.0).clamp(0.0, max);
        shown.state.store(ui.ctx(), shown.id);
        ui.ctx().request_repaint();
    }
    // 検索の今の一致が見えるようにする (見えていれば動かさない)。見出しへのスクロールと同じく、スクロール量を直接決める
    let mut find_scrolled = false;
    if let (Some(f), None) = (opts.find.as_ref().filter(|f| f.scroll_to_current), target_y) {
        if let Some(h) = f.current.as_ref().and_then(|(k, r)| cx.out.find_hits.iter().find(|h| h.key == *k && h.pos == *r)) {
            find_scrolled = true;
            let view_h = shown.inner_rect.height();
            let y0 = shown.state.offset.y;
            const M: f32 = 8.0;
            if h.top - y0 < M || h.bottom - y0 > view_h - M {
                // 画面の中ほどに置く
                let max = (shown.content_size.y - view_h).max(0.0);
                let y = ((h.top + h.bottom) / 2.0 - view_h / 2.0).clamp(0.0, max);
                if (y - y0).abs() > 0.5 {
                    shown.state.offset.y = y;
                    shown.state.store(ui.ctx(), shown.id);
                    ui.ctx().request_repaint();
                }
            }
        }
    }
    // 編集中のカーソルが見えるようにする (編集に入った・打った・カーソルを動かしたとき)。
    // 見出しへのスクロールと同じく、スクロール量を直接決める
    if let Some(r) = cx.ed.as_ref().and_then(|e| e.caret_to_show()).filter(|_| target_y.is_none() && !find_scrolled) {
        // カーソルの位置 (内容の上端から)。描いたときのスクロール量で求める (egui の編集欄が
        // このフレームで自分でスクロールしていても、二重に動かさないように)
        let drawn_off = shown.inner_rect.top() - cx.content_top;
        let (top, bottom) = (r.top() - cx.content_top, r.bottom() - cx.content_top);
        let view_h = shown.inner_rect.height();
        const M: f32 = 6.0;
        let mut y = shown.state.offset.y;
        if bottom - y > view_h - M {
            y = bottom - view_h + M;
        }
        if top - y < M {
            y = top - M;
        }
        let max = (shown.content_size.y - view_h).max(0.0);
        let y = y.clamp(0.0, max);
        if (y - shown.state.offset.y).abs() > 0.5 {
            shown.state.offset.y = y;
            shown.state.store(ui.ctx(), shown.id);
            ui.ctx().request_repaint();
        }
        // 編集欄・ここでカーソルのためにスクロールした: 分割の表示では、プレビューを主にする
        if (y - drawn_off).abs() > 0.5 {
            cx.out.caret_scrolled = true;
        }
    }
    if let Some(ed) = cx.ed.take() {
        ed.msel_focus_widget(ui);
        ed.finish(ui.ctx(), cx.out, shown.inner_rect);
    }
    out.scroll_y = shown.state.offset.y;
    out.content_h = shown.content_size.y;
    out.view_h = shown.inner_rect.height();
    out
}

/// 葉のブロックの範囲がダブルクリックされていたら記録する
fn check_dblclick(cx: &mut Cx, ui: &egui::Ui, rect: egui::Rect, src_start: usize) {
    if cx.out.dblclick_src.is_none()
        && ui.input(|i| i.pointer.button_double_clicked(egui::PointerButton::Primary))
        && ui.rect_contains_pointer(rect)
    {
        cx.out.dblclick_src = Some(src_start);
    }
}

/// ポインター (`p`。ガリーの左上からの位置) の下の文字の位置 (文字数)。文字のない所なら `None`
fn char_at(galley: &Galley, off: egui::Vec2) -> Option<usize> {
    let p = off.to_pos2();
    let c = galley.cursor_from_pos(off);
    let row = galley.rows.get(c.rcursor.row)?;
    if !row.rect.expand2(egui::vec2(0.0, 1.0)).contains(p) {
        return None;
    }
    // 位置は文字と文字の間。ポインターが左側なら、手前の文字の上
    let x = galley.pos_from_cursor(&c).min.x;
    Some(if p.x < x { c.ccursor.index.saturating_sub(1) } else { c.ccursor.index })
}

/// リンクの上にポインターがあるときの表示 (ホバーの行き先・Ctrl を押している間の指の形) と、
/// Ctrl+クリックの記録
fn link_response(cx: &mut Cx, ui: &egui::Ui, r: &egui::Response, url: &str) {
    let ctrl = ui.input(|i| i.modifiers.command);
    if ctrl {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let _ = r.clone().on_hover_text_at_pointer(format!("Ctrl+クリックで開く: {url}"));
    if ctrl && r.clicked() && cx.out.open_link.is_none() {
        cx.out.open_link = Some(url.to_string());
    }
}

/// 文字の塊 (`LayoutJob`) を 1 つのラベルとして置く。リンクの範囲があれば、ポインターの位置から
/// リンクを判定する。折り返しは呼び出し側が `job.wrap` で決める
fn add_job(
    cx: &mut Cx,
    ui: &mut egui::Ui,
    job: LayoutJob,
    links: &[LinkSpan],
    marks: &[Mark],
    maths: &[MathPh],
) -> egui::Response {
    let galley = ui.fonts(|f| f.layout_job(job));
    // インラインコードの背景は文字の下に敷く (場所だけ先に取っておく)
    let bg_idx = marks.iter().any(|m| m.kind == MarkKind::Code).then(|| ui.painter().add(egui::Shape::Noop));
    let find_slot = cx.find_slot(ui.painter());
    let r = ui.add(Label::new(galley.clone()).selectable(true));
    cx.find_galley(ui, find_slot, &galley, r.rect.min, marks);
    if !marks.is_empty() && ui.is_rect_visible(r.rect) {
        let (bg, lines) = mark_shapes(snap_pos(r.rect.min, ui.ctx().pixels_per_point()), &galley, marks);
        if let Some(i) = bg_idx {
            ui.painter().set(i, egui::Shape::Vec(bg));
        }
        ui.painter().extend(lines);
    }
    paint_maths(&mut *cx.math, ui, r.id, &galley, r.rect.min, maths);
    if cx.capture_first_line {
        cx.capture_first_line = false;
        // 数式は含めず、文字だけの中心にする。最初の行だけを見る
        if let Some(c) = ref_ink_center(ui.ctx(), &galley, &[], 1) {
            cx.first_line_center = Some(snap_pos(r.rect.min, ui.ctx().pixels_per_point()).y + c);
        }
    }
    if !links.is_empty() && r.hovered() {
        if let Some(p) = ui.input(|i| i.pointer.hover_pos()) {
            if let Some(i) = char_at(&galley, p - r.rect.min) {
                if let Some(l) = links.iter().find(|l| l.start <= i && i < l.end) {
                    link_response(cx, ui, &r, &l.url);
                }
            }
        }
    }
    r
}

/// 行内の要素を、欄の幅で折り返すラベルとして置く
fn text_label(cx: &mut Cx, ui: &mut egui::Ui, inlines: &[Inline], base: Base) -> egui::Response {
    let ctx = ui.ctx().clone();
    let (mut job, links, marks, maths) = {
        let mut env = MathEnv { ctx: &ctx, cache: &mut *cx.math };
        build_job_math(inlines, base, &cx.th, Some(&mut env))
    };
    job.wrap.max_width = ui.available_width();
    add_job(cx, ui, job, &links, &marks, &maths)
}

/// 位置を物理ピクセルの境目に丸める (文字を描くときの丸めと同じ)
fn snap_pos(p: egui::Pos2, ppp: f32) -> egui::Pos2 {
    egui::pos2((p.x * ppp).round() / ppp, (p.y * ppp).round() / ppp)
}

/// 組んだガリーの中の、各数式の場所取りの位置 (数式の左端・ベースライン。ガリーの左上からの距離)。
/// `maths` は文字の位置 (`idx`) の昇順。場所取りの文字そのものは行の上端に寄せて置かれているので、
/// 同じ行の周りの文字のベースラインに合わせて、行が広がったぶんの半分だけ下げる
fn math_anchors(galley: &Galley, maths: &[MathPh], ppp: f32) -> Vec<Option<egui::Pos2>> {
    let mut out = vec![None; maths.len()];
    let (mut k, mut idx) = (0, 0);
    for row in &galley.rows {
        while k < maths.len() {
            let i = maths[k].idx;
            if i < idx {
                k += 1; // 行の外 (起こらないはず)
                continue;
            }
            let Some(gl) = row.glyphs.get(i - idx) else { break };
            // 同じ行のいちばん近い半角の文字 (直前を優先、なければ直後。空白と場所取りは除く) のベースラインに合わせる。
            // 日本語のフォントの文字は、ベースラインの値が半角英字と少し違う (字形は補正で英字にそろえてある) ので使わない。
            // 半角の文字がなければ、周りの文字 (上下の中央に置いた文字) と同じ式で求める。
            // 丸めたあとの位置に足してから丸めると物理ピクセル 1 つぶんずれることがあるので、丸める前の値から求める
            let pos = i - idx;
            let is_text = |g: &egui::epaint::text::Glyph| {
                !g.chr.is_whitespace()
                    && !g.chr.is_control()
                    && !is_wide_char(g.chr)
                    && !galley.job.sections.get(g.section_index as usize).is_some_and(|s| is_math_ph(&s.format))
            };
            let neighbour = row.glyphs[..pos]
                .iter()
                .rev()
                .find(|g| is_text(g))
                .or_else(|| row.glyphs.iter().skip(pos + maths[k].count).find(|g| is_text(g)));
            let y = match neighbour {
                Some(n) => n.pos.y,
                None => {
                    let shift = (row.rect.height() - text_line_h(maths[k].size)) / 2.0;
                    let raw = row.rect.min.y + gl.font_impl_ascent + 0.5 * (gl.font_height - gl.font_impl_height) + shift;
                    (raw * ppp).round() / ppp
                }
            };
            out[k] = Some(egui::pos2(gl.pos.x, y));
            k += 1;
        }
        idx += row.glyphs.len() + usize::from(row.ends_with_newline);
    }
    out
}

#[cfg(test)]
thread_local! {
    /// 描いた数式の (箱の左端・ベースライン, 実際に描かれるベースラインの y) (テスト用)
    static MATH_PAINTS: std::cell::RefCell<Vec<(egui::Pos2, f32)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// ガリーの中の数式を描く。マウスを重ねると元の LaTeX、クリックで選択 (Ctrl+C でコピー)、
/// 右クリックでコピーのメニュー (ブロックの数式と同じ動き)。`origin` はガリーの左上の画面上の位置
fn paint_maths(cache: &mut MathCache, ui: &egui::Ui, id: egui::Id, galley: &Galley, origin: egui::Pos2, maths: &[MathPh]) {
    paint_maths_mode(cache, ui, id, galley, origin, maths, false);
}

/// `paint_maths` の、編集中の段落用の版。`passive` なら数式にマウスの反応をつけず、描くだけにする
/// (クリックは編集欄・ラベルが受け取り、カーソルの位置になる)
fn paint_maths_mode(cache: &mut MathCache, ui: &egui::Ui, id: egui::Id, galley: &Galley, origin: egui::Pos2, maths: &[MathPh], passive: bool) {
    if maths.is_empty() {
        return;
    }
    let ppp = ui.ctx().pixels_per_point();
    // 文字は、ガリーの左上を物理ピクセルの境目に丸めて描かれる。数式も同じ位置を基準にする
    let origin = snap_pos(origin, ppp);
    let anchors = math_anchors(galley, maths, ppp);
    for (ph, anchor) in maths.iter().zip(anchors) {
        let Some(a) = anchor else { continue };
        let left_baseline = origin + a.to_vec2();
        #[cfg(test)]
        MATH_PAINTS.with(|v| v.borrow_mut().push((left_baseline, ph.mbox.painted_baseline_y(left_baseline.y, ui.ctx().pixels_per_point()))));
        let hit = ph.mbox.hit_rect(left_baseline);
        if !ui.is_rect_visible(hit) {
            continue;
        }
        if passive {
            cache.paint(ui.painter(), &ph.mbox, left_baseline);
            continue;
        }
        let md = math::markdown_source(&ph.tex, ph.mode());
        let resp = ui.interact(hit, id.with(("md_math", ph.idx)), egui::Sense::click());
        if resp.clicked() {
            cache.select(resp.id, md.clone());
        }
        if cache.is_selected(resp.id, &md) {
            math::paint_selection(ui, hit);
        }
        cache.paint(ui.painter(), &ph.mbox, left_baseline);
        if resp.secondary_clicked() {
            math::set_menu_source(ui, resp.id, Some((ph.tex.clone(), md.clone())));
        }
        math::copy_menu(ui, &resp);
        let _ = resp.on_hover_text(md);
    }
}

/// SVG か (拡張子で判定)
fn is_svg(path: &std::path::Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("svg"))
}

/// 画像の縦横 (ピクセル) が GPU のテクスチャの上限 (`max_side`) を超えるか。大きさが分からなければ `false`
fn image_too_large(dims: Option<(u32, u32)>, max_side: usize) -> bool {
    dims.is_some_and(|(w, h)| w as usize > max_side || h as usize > max_side)
}

/// ファイルの縦横の大きさのキャッシュ: パス → (更新日時, 最後に確かめた時刻, 大きさ)。
/// 毎フレーム読み直さない。更新日時の確認は 1 秒に 1 回まで
type DimsEntry = (Option<std::time::SystemTime>, std::time::Instant, Option<(u32, u32)>);
type DimsMap = std::collections::HashMap<PathBuf, DimsEntry>;
static IMAGE_DIMS: std::sync::Mutex<Option<DimsMap>> = std::sync::Mutex::new(None);

/// 画像の大きさを読む。ラスターはヘッダーだけ、SVG は `<svg>` の `width`・`height` (無ければ `viewBox`)
fn read_image_dims(path: &std::path::Path) -> Option<(u32, u32)> {
    if is_svg(path) {
        let head = std::fs::read(path).ok()?;
        let head = String::from_utf8_lossy(&head[..head.len().min(8192)]).into_owned();
        svg_intrinsic_size(&head).map(|(w, h)| (w.round().max(1.0) as u32, h.round().max(1.0) as u32))
    } else {
        image::image_dimensions(path).ok()
    }
}

/// SVG の本来の大きさ (`<svg>` の `width`・`height`。単位なし・px だけ扱う。無ければ `viewBox` の幅・高さ)
fn svg_intrinsic_size(src: &str) -> Option<(f32, f32)> {
    let start = src.find("<svg")?;
    let tag = &src[start..start + src[start..].find('>')?];
    let attr = |name: &str| -> Option<&str> {
        let mut rest = tag;
        while let Some(i) = rest.find(name) {
            let before = rest[..i].chars().last();
            let after = &rest[i + name.len()..];
            let after_trim = after.trim_start();
            if before.is_some_and(|c| c.is_whitespace()) && after_trim.starts_with('=') {
                let v = after_trim[1..].trim_start();
                let q = v.chars().next()?;
                if q == '"' || q == '\'' {
                    let v = &v[1..];
                    return Some(&v[..v.find(q)?]);
                }
            }
            rest = after;
        }
        None
    };
    let len = |v: &str| -> Option<f32> {
        let v = v.trim();
        let v = v.strip_suffix("px").unwrap_or(v);
        v.parse::<f32>().ok().filter(|x| x.is_finite() && *x > 0.0)
    };
    if let (Some(w), Some(h)) = (attr("width").and_then(len), attr("height").and_then(len)) {
        return Some((w, h));
    }
    let vb: Vec<f32> = attr("viewBox")?
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|t| !t.is_empty())
        .filter_map(|t| t.parse().ok())
        .collect();
    match vb.as_slice() {
        [_, _, w, h] if *w > 0.0 && *h > 0.0 => Some((*w, *h)),
        _ => None,
    }
}

/// 画像の縦横 (ピクセル。SVG は本来の大きさ)。読めなければ `None`。更新日時が変わったときだけ読み直す
fn cached_image_dims(path: &std::path::Path) -> Option<(u32, u32)> {
    use std::time::{Duration, Instant};
    let now = Instant::now();
    let mut guard = IMAGE_DIMS.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(Default::default);
    if let Some((mtime, checked, dims)) = map.get_mut(path) {
        if now.duration_since(*checked) < Duration::from_secs(1) {
            return *dims;
        }
        *checked = now;
        let cur = std::fs::metadata(path).and_then(|m| m.modified()).ok();
        if cur == *mtime {
            return *dims;
        }
        *mtime = cur;
        *dims = read_image_dims(path);
        return *dims;
    }
    let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    let dims = read_image_dims(path);
    if map.len() > 256 {
        map.clear();
    }
    map.insert(path.to_path_buf(), (mtime, now, dims));
    dims
}

/// 画像: 元の大きさで、幅が欄 (`avail`) より大きければ縮める (拡大はしない)。
/// SVG は本来の大きさ (`svg_size`) から表示の大きさを決めて、その画素数で描く (高解像度の画面でもぼやけない)。
/// 本来の大きさが分からない SVG は欄の幅に合わせる (描く大きさはテクスチャの上限 `max_side` 以内にする)。
/// 大きさは欄の幅と画像自身の大きさだけで決める (`ui.available_size()` に頼らない。
/// スクロールの内容の下の方では、残りの高さが 0 になるため)
fn local_image(uri: String, avail: f32, svg: bool, svg_size: Option<(u32, u32)>, max_side: f32) -> egui::Image<'static> {
    if let (true, Some((w, h))) = (svg, svg_size) {
        let (w, h) = (w as f32, h as f32);
        let s = 1.0f32.min(avail.max(1.0) / w).min(max_side / w).min(max_side / h);
        egui::Image::from_uri(uri).fit_to_exact_size(egui::vec2((w * s).max(1.0), (h * s).max(1.0)))
    } else if svg {
        egui::Image::from_uri(uri)
            .fit_to_exact_size(egui::vec2(avail.min(max_side).max(1.0), max_side))
            .maintain_aspect_ratio(true)
    } else {
        egui::Image::from_uri(uri).fit_to_original_size(1.0).max_width(avail)
    }
}

/// テクスチャの上限をポイントにした値
fn max_side_points(ui: &egui::Ui) -> f32 {
    let ppp = ui.ctx().pixels_per_point().max(0.1);
    ui.ctx().input(|i| i.max_texture_side) as f32 / ppp
}

/// 画像を egui の読み込みで扱えるか (読み込み中は扱える。未対応・失敗は `false`)
fn image_loadable(ui: &egui::Ui, uri: &str, svg: bool, svg_size: Option<(u32, u32)>) -> bool {
    let max_side = max_side_points(ui);
    let avail = ui.available_width();
    local_image(uri.to_owned(), avail, svg, svg_size, max_side)
        .load_for_size(ui.ctx(), egui::vec2(avail.min(max_side), max_side))
        .is_ok()
}

/// 行内の要素を並べる。読み込めるローカル画像は画像として、それ以外は文字として描く。
/// 画像は元の大きさ (欄の幅より大きければ縮める。拡大はしない)。使った範囲を返す
fn render_inlines(cx: &mut Cx, ui: &mut egui::Ui, inlines: &[Inline], base: Base) -> egui::Rect {
    let mut rect = egui::Rect::NOTHING;
    let mut start = 0;
    for (i, inl) in inlines.iter().enumerate() {
        let Inline::Image { url, alt, style, .. } = inl else { continue };
        let Some(path) = resolve_image(url, cx.opts.base_dir.as_deref()) else { continue };
        let svg = is_svg(&path);
        if !svg && image_too_large(cached_image_dims(&path), ui.ctx().input(|i| i.max_texture_side)) {
            // 大きすぎる画像は、読み込まずに文字で知らせる
            if start < i {
                rect = rect.union(text_label(cx, ui, &inlines[start..i], base).rect);
            }
            start = i + 1;
            let note = Inline::Image {
                url: url.clone(),
                alt: format!("{alt}（大きすぎるため表示しません）"),
                title: String::new(),
                style: style.clone(),
            };
            rect = rect.union(text_label(cx, ui, std::slice::from_ref(&note), base).rect);
            continue;
        }
        let uri = image_uri(&path);
        let svg_size = if svg { cached_image_dims(&path) } else { None };
        if !image_loadable(ui, &uri, svg, svg_size) {
            continue; // 代替の文字のまま、文字の塊に含める
        }
        if start < i {
            rect = rect.union(text_label(cx, ui, &inlines[start..i], base).rect);
        }
        start = i + 1;
        let img = local_image(uri, ui.available_width(), svg, svg_size, max_side_points(ui)).sense(egui::Sense::click());
        let r = ui.add(img);
        match &style.link {
            Some(l) if r.hovered() => link_response(cx, ui, &r, l),
            None if !alt.is_empty() => {
                let _ = r.clone().on_hover_text(alt.as_str());
            }
            _ => {}
        }
        #[cfg(test)]
        cx.out.image_rects.push(r.rect);
        rect = rect.union(r.rect);
    }
    if start < inlines.len() {
        rect = rect.union(text_label(cx, ui, &inlines[start..], base).rect);
    }
    rect
}

/// 区切り線 (幅いっぱい)
fn hline(ui: &mut egui::Ui) {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, 1.0), egui::Sense::hover());
    let stroke = ui.visuals().widgets.noninteractive.bg_stroke;
    ui.painter().hline(rect.x_range(), rect.center().y, stroke);
}

fn render_blocks(cx: &mut Cx, ui: &mut egui::Ui, blocks: &[Block], id: egui::Id, tight: bool) {
    cx.depth += 1;
    let top = cx.depth == 1;
    let mut drawn = false;
    // まだ原文にない空の段落 (編集中) を、この番号のブロックの前に描く
    let phantom = if top { cx.ed.as_ref().and_then(|e| e.phantom_idx()) } else { None };
    for (i, b) in blocks.iter().enumerate() {
        if phantom == Some(i) {
            if drawn {
                ui.add_space(cx.th.size * 0.7);
            }
            edit::render_phantom(cx, ui);
            drawn = true;
        }
        // 最上位の脚注の本文は、文書の最後にまとめて描く
        if top && matches!(b.kind, BlockKind::Footnote { .. }) {
            continue;
        }
        if drawn {
            let s = cx.th.size;
            let gap = match &b.kind {
                BlockKind::Heading { level, .. } => s * (0.6 + 0.4 * heading_scale(*level)),
                _ if tight => s * 0.25,
                _ => s * 0.7,
            };
            ui.add_space(gap);
        }
        drawn = true;
        let leaf = !matches!(b.kind, BlockKind::Quote { .. } | BlockKind::List { .. });
        let top_y = ui.cursor().top();
        if top {
            cx.top_idx = i;
        }
        render_block(cx, ui, b, id.with(i));
        // 入れ物の中の、まだ原文にない空の段落 (このブロックの直後)
        if !top && cx.ed.as_ref().and_then(|e| e.phantom_in()) == Some(b.src.start) {
            ui.add_space(cx.th.size * 0.7);
            edit::render_phantom(cx, ui);
        }
        if leaf {
            let bottom = ui.min_rect().bottom().max(top_y);
            edit::paint_msel_block(cx, ui, b, egui::Rect::from_x_y_ranges(ui.max_rect().x_range(), top_y..=bottom));
            cx.out.block_pos.push((b.src.clone(), top_y - cx.content_top, bottom - cx.content_top));
        }
        if top {
            let bottom = ui.min_rect().bottom();
            if let Some(ed) = cx.ed.as_mut() {
                ed.note_bottom(bottom);
                ed.note_top(i, top_y, bottom.max(top_y));
            }
        }
    }
    if top && phantom == Some(blocks.len()) {
        if drawn {
            ui.add_space(cx.th.size * 0.7);
        }
        edit::render_phantom(cx, ui);
        if let Some(ed) = cx.ed.as_mut() {
            ed.note_bottom(ui.min_rect().bottom());
        }
    }
    if top {
        // 脚注の本文は、原文の位置にかかわらず文書の最後に描く。本文の補間の点 (原文の位置が増えていく並び) には
        // 混ぜず、別に持つ (混ぜると、分割表示のスクロールの連動が、脚注より後ろでずれる)
        let n0 = cx.out.block_pos.len();
        render_footnotes(cx, ui, blocks, id);
        cx.out.block_pos.truncate(n0);
    }
    cx.depth -= 1;
}

/// 段落・見出し (入れ物の中も) が、脚注 `label` (小文字) を参照しているか
fn block_refers(b: &Block, label: &str) -> bool {
    let has = |inl: &[Inline]| inl.iter().any(|i| matches!(i, Inline::FootnoteRef(l) if l.to_lowercase() == label));
    match &b.kind {
        BlockKind::Paragraph { inlines } | BlockKind::Heading { inlines, .. } => has(inlines),
        BlockKind::Table { head, rows, .. } => head.iter().chain(rows.iter().flatten()).any(|c| has(c)),
        _ => false,
    }
}

/// 脚注の本文を、文書の最後に番号の順にまとめて描く (GitHub と同じ)。番号の横の ↩ で参照へ戻る
fn render_footnotes(cx: &mut Cx, ui: &mut egui::Ui, blocks: &[Block], id: egui::Id) {
    let mut defs: Vec<(usize, &Block, &String, &Vec<Block>)> = blocks
        .iter()
        .enumerate()
        .filter_map(|(i, b)| match &b.kind {
            BlockKind::Footnote { label, blocks } => Some((i, b, label, blocks)),
            _ => None,
        })
        .collect();
    if defs.is_empty() {
        return;
    }
    defs.sort_by_key(|d| footnote_order(d.2));
    let size = cx.th.size;
    ui.add_space(size * 1.5);
    hline(ui);
    ui.add_space(size * 0.6);
    let margin = size * 3.0;
    for (n, (i, b, label, inner)) in defs.into_iter().enumerate() {
        if n > 0 {
            ui.add_space(size * 0.4);
        }
        let top_y = ui.cursor().top();
        if !cx.out.scrolled && cx.opts.scroll_to.as_deref() == Some(footnote_url(label).trim_start_matches('#')) {
            cx.out.footnote_target = Some(b.src.start);
            cx.scroll_target_y = Some(top_y - cx.content_top);
            cx.out.scrolled = true;
        }
        cx.top_idx = i;
        let fr = egui::Frame::none().inner_margin(egui::Margin { left: margin, ..Default::default() }).show(ui, |ui| {
            if inner.is_empty() {
                if cx.ed.is_some() {
                    edit::render_empty_item(cx, ui, b.src.start);
                } else {
                    ui.label(egui::RichText::new("（空の脚注）").font(FontId::new(size, cx.th.family.clone())).color(cx.th.weak));
                }
            } else {
                render_blocks(cx, ui, inner, id.with(("md_fn", i)), false);
            }
        });
        // 行頭の [^番号]: と空の脚注も含め、定義全体を表示位置に対応させる
        cx.out.footnote_pos.push((b.src.clone(), top_y - cx.content_top, fr.response.rect.bottom() - cx.content_top));
        let left = fr.response.rect.left();
        let font = FontId::new(whole_size(size * 0.85, cx.th.ppp), cx.th.family.clone());
        let num = ui.fonts(|f| f.layout_no_wrap(format!("{}.", footnote_number(label)), font.clone(), cx.th.weak));
        let num_w = num.size().x;
        ui.painter().galley(egui::pos2(left, top_y + size * 0.15), num, cx.th.weak);
        let back = egui::Rect::from_min_size(egui::pos2(left + num_w + size * 0.3, top_y), egui::vec2(size * 1.2, size * 1.4));
        let r = ui.interact(back, id.with(("md_fn_back", i)), egui::Sense::click());
        let col = if r.hovered() { cx.th.strong } else { cx.th.link };
        ui.painter().text(back.left_top(), egui::Align2::LEFT_TOP, "↩", FontId::new(size, cx.th.family.clone()), col);
        if r.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        if r.clicked() {
            cx.out.open_link = Some(footnote_back_url(label));
        }
        let _ = r.on_hover_text("本文の参照へ戻る");
        cx.out.block_pos.push((b.src.clone(), top_y - cx.content_top, fr.response.rect.bottom() - cx.content_top));
        if let Some(ed) = cx.ed.as_mut() {
            ed.note_bottom(fr.response.rect.bottom());
        }
    }
}

/// 見出しの後ろ: `#名前` のリンクの行き先の記録と、下線・余白
fn heading_tail(cx: &mut Cx, ui: &mut egui::Ui, level: u8, inlines: &[Inline], top: f32) {
    let size = cx.th.size;
    let slug = cx.slugger.next(&plain_text(inlines));
    if !cx.out.scrolled && cx.opts.scroll_to.as_deref() == Some(slug.as_str()) {
        cx.scroll_target_y = Some(top - cx.content_top);
        cx.out.scrolled = true;
    }
    if level <= 2 {
        ui.add_space(size * 0.3);
        hline(ui);
    }
    ui.add_space(size * 0.2);
}

fn render_block(cx: &mut Cx, ui: &mut egui::Ui, b: &Block, id: egui::Id) {
    cx.find_scope(Some(b.src.start));
    // 脚注から戻るリンク (`#fnref-名前`) の行き先: その脚注を参照している段落
    if let Some(back) = cx.opts.scroll_to.as_deref().and_then(|s| s.strip_prefix("fnref-")) {
        if !cx.out.scrolled && block_refers(b, back) {
            cx.scroll_target_y = Some(ui.cursor().top() - cx.content_top);
            cx.out.scrolled = true;
        }
    }
    // 編集できる葉 (段落・見出し・コードブロック。入れ物の中も) は、編集できる形で描く
    if cx.ed.is_some() && edit::render_editable(cx, ui, b, id) {
        return;
    }
    let size = cx.th.size;
    match &b.kind {
        BlockKind::Heading { level, inlines } => {
            let color = if *level >= 6 { cx.th.weak } else { cx.th.strong };
            let top = ui.cursor().top();
            let rect = render_inlines(cx, ui, inlines, Base { size: heading_size(size, *level, cx.th.ppp), color, bold: true });
            check_dblclick(cx, ui, rect, b.src.start);
            // `#名前` のリンクの行き先
            let slug = cx.slugger.next(&plain_text(inlines));
            if !cx.out.scrolled && cx.opts.scroll_to.as_deref() == Some(slug.as_str()) {
                cx.scroll_target_y = Some(top - cx.content_top);
                cx.out.scrolled = true;
            }
            if *level <= 2 {
                ui.add_space(size * 0.3);
                hline(ui);
            }
            ui.add_space(size * 0.2);
        }
        BlockKind::Paragraph { inlines } => {
            let rect = render_inlines(cx, ui, inlines, Base { size, color: cx.th.text, bold: false });
            check_dblclick(cx, ui, rect, b.src.start);
        }
        BlockKind::Code { lang, text } => {
            let fr = egui::Frame::none()
                .fill(cx.th.code_bg)
                .rounding(4.0)
                .inner_margin(8.0)
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    if !lang.is_empty() {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                            ui.label(RichText::new(lang).size(size * 0.75).color(cx.th.weak));
                        });
                    }
                    egui::ScrollArea::horizontal().id_salt(id.with("code")).auto_shrink([false, true]).drag_to_scroll(false).show(
                        ui,
                        |ui| {
                            let t = text.strip_suffix('\n').unwrap_or(text);
                            let t = t.strip_suffix('\r').unwrap_or(t);
                            let font = FontId::new(size * 0.92, FontFamily::Monospace);
                            // 色分け (文法の読み込み中・言語が不明・大きすぎるときは色なし)
                            let dark = ui.visuals().dark_mode;
                            let job = Highlighter::global(ui.ctx())
                                .and_then(|h| h.highlight(t, lang, dark, font.clone(), cx.th.text));
                            if cx.find_on() {
                                // 検索中: 組んだ塊を自分で持ち、一致を探す
                                let mut job = match job {
                                    Some(j) => (*j).clone(),
                                    None => LayoutJob::simple(t.to_owned(), font, cx.th.text, f32::INFINITY),
                                };
                                job.wrap.max_width = f32::INFINITY;
                                let galley = ui.fonts(|f| f.layout_job(job));
                                let slot = cx.find_slot(ui.painter());
                                let r = ui.add(Label::new(galley.clone()).wrap_mode(TextWrapMode::Extend).selectable(true));
                                cx.find_galley(ui, slot, &galley, r.rect.min, &[]);
                                return;
                            }
                            let label = match job {
                                Some(job) => Label::new((*job).clone()),
                                None => Label::new(RichText::new(t).font(font).color(cx.th.text)),
                            };
                            ui.add(label.wrap_mode(TextWrapMode::Extend).selectable(true));
                        },
                    );
                });
            check_dblclick(cx, ui, fr.response.rect, b.src.start);
        }
        BlockKind::Quote { blocks } => {
            let fr = egui::Frame::none().inner_margin(egui::Margin { left: 14.0, ..Default::default() }).show(ui, |ui| {
                render_blocks(cx, ui, blocks, id, false);
            });
            let r = fr.response.rect;
            let bar = Stroke::new(3.0, cx.th.weak);
            ui.painter().line_segment([egui::pos2(r.left() + 3.0, r.top()), egui::pos2(r.left() + 3.0, r.bottom())], bar);
        }
        BlockKind::List { ordered, start, items } => {
            render_list(cx, ui, *ordered, *start, items, id);
        }
        BlockKind::Table { aligns, head, rows, cells } => {
            render_table(cx, ui, aligns, head, rows, cells, id, b.src.start);
        }
        BlockKind::Math { tex } => {
            let r = math::display_math(ui, &mut *cx.math, tex, size);
            check_dblclick(cx, ui, r.rect, b.src.start);
            let rect = egui::Rect::from_x_y_ranges(ui.max_rect().x_range(), r.rect.y_range());
            edit::obj_block(cx, ui, b, rect);
        }
        BlockKind::Rule => {
            ui.add_space(size * 0.4);
            let top = ui.cursor().top();
            hline(ui);
            let rect = egui::Rect::from_min_max(
                egui::pos2(ui.min_rect().left(), top - size * 0.4),
                egui::pos2(ui.min_rect().right(), top + size * 0.4),
            );
            check_dblclick(cx, ui, rect, b.src.start);
            edit::obj_block(cx, ui, b, rect);
            ui.add_space(size * 0.4);
        }
        BlockKind::Footnote { label, blocks } => {
            // 入れ物の中に書いた脚注の本文 (最上位のものは文書の最後にまとめて描く): その場所に描く
            let num = footnote_number(label);
            ui.label(egui::RichText::new(format!("{num}.")).font(FontId::new(whole_size(size * 0.85, cx.th.ppp), cx.th.family.clone())).color(cx.th.weak));
            egui::Frame::none().inner_margin(egui::Margin { left: size * 1.5, ..Default::default() }).show(ui, |ui| {
                render_blocks(cx, ui, blocks, id, false);
            });
        }
        BlockKind::Html { raw } => {
            let t = raw.strip_suffix('\n').unwrap_or(raw);
            // 編集できるときは、クリックで選んで消せるように、文字の選択はしない
            let editing = cx.ed.as_ref().is_some_and(|e| e.can_edit());
            let r = ui.add(
                Label::new(RichText::new(t).font(FontId::new(size * 0.92, FontFamily::Monospace)).color(cx.th.weak))
                    .selectable(!editing),
            );
            check_dblclick(cx, ui, r.rect, b.src.start);
            let rect = egui::Rect::from_x_y_ranges(ui.max_rect().x_range(), r.rect.y_range());
            edit::obj_block(cx, ui, b, rect);
        }
    }
}

/// タスクリストのチェックボックス (read-only、文字に頼らず描く)
fn paint_checkbox(ui: &egui::Ui, rect: egui::Rect, checked: bool, th: &Theme) {
    let p = ui.painter();
    let stroke = Stroke::new(1.3, th.weak);
    if checked {
        p.rect(rect, 2.0, ui.visuals().selection.bg_fill, stroke);
        let c = Stroke::new(1.8, ui.visuals().selection.stroke.color);
        let w = rect.width();
        let pts = vec![
            rect.min + egui::vec2(w * 0.22, w * 0.52),
            rect.min + egui::vec2(w * 0.42, w * 0.74),
            rect.min + egui::vec2(w * 0.78, w * 0.28),
        ];
        p.add(egui::Shape::line(pts, c));
    } else {
        p.rect_stroke(rect, 2.0, stroke);
    }
}

/// 文章が普通の行 (行の高さ `size * 1.45`) で置かれたときの、最初の行の文字の見た目の中心
/// (ラベルの上端からの距離)。項目の最初が文章でないときの、印の位置に使う
fn default_first_line_center(ctx: &egui::Context, size: f32, family: &FontFamily) -> f32 {
    let mut job = LayoutJob::default();
    job.append(
        "項Item",
        0.0,
        TextFormat { font_id: FontId::new(size, family.clone()), line_height: Some(text_line_h(size)), ..Default::default() },
    );
    let galley = ctx.fonts(|f| f.layout_job(job));
    ref_ink_center(ctx, &galley, &[], 1).unwrap_or(text_line_h(size) / 2.0)
}

/// 行頭の印の種類
#[derive(Clone, Copy, PartialEq, Debug)]
enum MarkerShape {
    /// 塗りの丸
    Disc,
    /// 輪
    Ring,
    /// 塗りの四角
    Square,
}

/// 印の形の図形。`center` は印の中心。大きさは文字の大きさ `size` で決める
fn marker_shape(shape: MarkerShape, center: egui::Pos2, size: f32, color: Color32) -> egui::Shape {
    match shape {
        MarkerShape::Disc => egui::Shape::circle_filled(center, size * 0.15, color),
        MarkerShape::Ring => egui::Shape::circle_stroke(center, size * 0.15, Stroke::new((size * 0.09).max(1.0), color)),
        MarkerShape::Square => egui::Shape::rect_filled(egui::Rect::from_center_size(center, egui::Vec2::splat(size * 0.27)), 0.0, color),
    }
}

/// タスクのチェックボックスの四角 (文字の見た目の中心 `center_y` に、四角の中心を合わせる)
fn checkbox_rect(right: f32, center_y: f32, size: f32, ppp: f32) -> egui::Rect {
    let s = size * 0.8;
    let top = ((center_y - s / 2.0) * ppp).round() / ppp;
    egui::Rect::from_min_size(egui::pos2(right - s, top), egui::vec2(s, s))
}

fn render_list(cx: &mut Cx, ui: &mut egui::Ui, ordered: bool, start: u64, items: &[Item], id: egui::Id) {
    let size = cx.th.size;
    // 入れ子の深さは、親の項目が一時データに入れた値から決める
    let depth_id = egui::Id::new("md_list_depth");
    let depth: usize = ui.data(|d| d.get_temp(depth_id)).unwrap_or(0);
    let shape = [MarkerShape::Disc, MarkerShape::Ring, MarkerShape::Square][depth % 3];
    let font = FontId::new(size, cx.th.family.clone());
    let markers: Vec<String> = (0..items.len()).map(|i| format!("{}.", start + i as u64)).collect();
    let marker_w = if ordered {
        ui.fonts(|f| markers.iter().map(|m| f.layout_no_wrap(m.clone(), font.clone(), Color32::WHITE).size().x).fold(0.0, f32::max))
    } else {
        0.0
    };
    let margin = (size * 1.5).max(marker_w + size * 0.7);
    let ppp = ui.ctx().pixels_per_point();
    let default_center = default_first_line_center(ui.ctx(), size, &cx.th.family);
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            ui.add_space(size * 0.2);
        }
        // 最上位のリストの途中にある空の段落 (編集中) は、この項目の前に描く
        if cx.depth == 1 && cx.ed.as_ref().and_then(|e| e.phantom_split()) == Some((cx.top_idx, i)) {
            edit::render_phantom(cx, ui);
            ui.add_space(size * 0.7);
        }
        let top = ui.cursor().top();
        let left = ui.cursor().left();
        let right = left + margin - size * 0.4;
        // 印は、最初の行の文字の見た目の中心に合わせる。文字を置いたあとに描く
        // 入れ子のリストが外側の項目の記録を壊さないよう、外側の値は取っておいて最後に戻す
        let outer = (cx.first_line_center.take(), cx.capture_first_line);
        cx.capture_first_line = matches!(item.blocks.first().map(|b| &b.kind), Some(BlockKind::Paragraph { .. }));
        egui::Frame::none().inner_margin(egui::Margin { left: margin, ..Default::default() }).show(ui, |ui| {
            ui.data_mut(|d| d.insert_temp(depth_id, depth + 1));
            if item.blocks.is_empty() {
                if cx.ed.is_some() {
                    edit::render_empty_item(cx, ui, item.src.start);
                } else {
                    // 編集できない表示 (ソースの編集の直後など) でも、空の項目は 1 行分の高さを取る
                    // (編集できる表示と高さが変わり、スクロールが動かないように)
                    ui.allocate_exact_size(egui::vec2(ui.available_width(), text_line_h(size)), egui::Sense::hover());
                }
            }
            render_blocks(cx, ui, &item.blocks, id.with(i), true);
            ui.data_mut(|d| d.insert_temp(depth_id, depth));
        });
        let center_y = cx.first_line_center.take().unwrap_or(snap_pos(egui::pos2(0.0, top), ppp).y + default_center);
        (cx.first_line_center, cx.capture_first_line) = outer;
        match item.task {
            Some(checked) => {
                let r = checkbox_rect(right, center_y, size, ppp);
                paint_checkbox(ui, r, checked, &cx.th);
                if cx.ed.is_some() {
                    edit::checkbox_click(cx, ui, r, item.src.start);
                }
            }
            None if ordered => {
                let galley = ui.fonts(|f| f.layout_no_wrap(markers[i].clone(), font.clone(), cx.th.text));
                // 番号は、実際の字形の上下の中心で合わせる (数字は英字の H より少し背が高い)
                let c = glyph_ink_center(&galley).unwrap_or(galley.size().y / 2.0);
                let pos = snap_pos(egui::pos2(right - galley.size().x, center_y - c), ppp);
                ui.painter().galley(pos, galley, cx.th.text);
            }
            None => {
                let center = egui::pos2(right - size * 0.2, center_y);
                ui.painter().add(marker_shape(shape, center, size, cx.th.text));
            }
        }
    }
}

/// 1 行目の字形 (空白を除く) の、実際の上端・下端の中心 (ガリー上端からの距離)。字形が無ければ `None`
fn glyph_ink_center(galley: &Galley) -> Option<f32> {
    let row = galley.rows.first()?;
    let (t, b) = row
        .glyphs
        .iter()
        .filter(|g| !g.chr.is_whitespace() && g.uv_rect.size.y > 0.0)
        .map(|g| {
            let top = g.pos.y + g.uv_rect.offset.y;
            (top, top + g.uv_rect.size.y)
        })
        .reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)))?;
    Some((t + b) / 2.0)
}

/// 表のセルの余白 (左右・上下)
const TABLE_PAD: egui::Vec2 = egui::vec2(10.0, 6.0);

/// 表の各セルの文字の大きさ `sizes[行][列]` から、列の境の x と行の境の y を決める
/// (どちらも先頭は 0 で、`列数 + 1`・`行数 + 1` 個)。列の幅は一番広いセル、行の高さは一番高いセルに
/// 余白を足し、整数にそろえる。背景・罫線・文字は、すべてこの座標から決める
fn table_grid(sizes: &[Vec<egui::Vec2>], pad: egui::Vec2, min_h: f32) -> (Vec<f32>, Vec<f32>) {
    let ncol = sizes.iter().map(|r| r.len()).max().unwrap_or(0);
    let mut xs = vec![0.0f32];
    for c in 0..ncol {
        let w = sizes.iter().filter_map(|r| r.get(c)).map(|s| s.x).fold(0.0, f32::max);
        xs.push(xs[c] + (w + 2.0 * pad.x).ceil());
    }
    let mut ys = vec![0.0f32];
    for r in sizes {
        let h = r.iter().map(|s| s.y).fold(min_h, f32::max);
        ys.push(ys[ys.len() - 1] + (h + 2.0 * pad.y).ceil());
    }
    (xs, ys)
}

/// 全角の文字 (日本語・全角記号など)。見た目の高さの基準に「国」を使う文字
fn is_wide_char(c: char) -> bool {
    let u = c as u32;
    u >= 0x2E80 && !(0xFF61..=0xFF9F).contains(&u)
}

/// 基準の文字 (全角は「国」、それ以外は「H」) の、字の上端・下端の位置 (グリフの基準位置 `pos.y` からの差)
fn measure_ref_ink(fonts: &egui::epaint::text::Fonts, font_id: &FontId, wide: bool) -> (f32, f32) {
    let ch = if wide { "国" } else { "H" };
    let g = fonts.layout_no_wrap(ch.to_string(), font_id.clone(), Color32::WHITE);
    match g.rows.first().and_then(|r| r.glyphs.first()) {
        Some(gl) => (gl.uv_rect.offset.y, gl.uv_rect.offset.y + gl.uv_rect.size.y),
        None => (0.0, 0.0),
    }
}

/// セルの文字の「見た目の中心」の y (ガリー上端からの距離)。
/// 文字ごとの実際の字形ではなく、フォントごとの基準文字の高さで決めるので、内容によって揺れない。
/// `measure(フォント, 全角か)` は基準文字の (上端, 下端)。文字がなければ `None`
#[cfg(test)]
fn ink_center_y(galley: &Galley, extra: &[(f32, f32)], measure: impl Fn(&FontId, bool) -> (f32, f32)) -> Option<f32> {
    ink_center_rows(galley, extra, measure, usize::MAX)
}

/// `ink_center_y` の、先頭から `max_rows` 行だけを見るもの
fn ink_center_rows(
    galley: &Galley,
    extra: &[(f32, f32)],
    measure: impl Fn(&FontId, bool) -> (f32, f32),
    max_rows: usize,
) -> Option<f32> {
    // 数式の上端・下端 (ガリー上端からの距離) も範囲に入れる
    let mut range: Option<(f32, f32)> = extra.iter().copied().reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)));
    for row in galley.rows.iter().take(max_rows) {
        for gl in &row.glyphs {
            if gl.chr.is_whitespace() || gl.chr.is_control() {
                continue;
            }
            let Some(sec) = galley.job.sections.get(gl.section_index as usize) else { continue };
            if is_math_ph(&sec.format) {
                continue;
            }
            let (top, bottom) = measure(&sec.format.font_id, is_wide_char(gl.chr));
            let (t, b) = (gl.pos.y + top, gl.pos.y + bottom);
            range = Some(match range {
                Some((lo, hi)) => (lo.min(t), hi.max(b)),
                None => (t, b),
            });
        }
    }
    range.map(|(t, b)| (t + b) / 2.0)
}

/// セルの中の文字の左上の位置。左右は列の寄せ、上下は見た目の中心 (`ink_center`) をセルの中央に合わせる。
/// `ink_center` が `None` のときは、ガリーの箱の中央。セルからはみ出さないようにする
fn cell_text_pos(cell: egui::Rect, size: egui::Vec2, ink_center: Option<f32>, align: Align, pad_x: f32) -> egui::Pos2 {
    let x = match align {
        Align::Center => cell.center().x - size.x / 2.0,
        Align::Right => cell.right() - pad_x - size.x,
        _ => cell.left() + pad_x,
    };
    let mut y = cell.center().y - ink_center.unwrap_or(size.y / 2.0);
    if size.y <= cell.height() {
        y = y.clamp(cell.top(), cell.bottom() - size.y);
    }
    egui::pos2(x, y)
}

/// `ink_center_y` を、基準文字の測定結果をキャッシュして求める
fn cell_ink_center(ctx: &egui::Context, galley: &Galley, maths: &[MathPh]) -> Option<f32> {
    #[cfg(test)]
    INK_CALLS.with(|c| c.set(c.get() + 1));
    let extra: Vec<(f32, f32)> = math_anchors(galley, maths, ctx.pixels_per_point())
        .into_iter()
        .zip(maths)
        .filter_map(|(a, ph)| a.map(|a| (a.y - ph.mbox.ascent, a.y + ph.mbox.descent)))
        .collect();
    ref_ink_center(ctx, galley, &extra, usize::MAX)
}

/// `ink_center_y` を、基準文字の測定結果をキャッシュして求める (先頭から `max_rows` 行だけ)
fn ref_ink_center(ctx: &egui::Context, galley: &Galley, extra: &[(f32, f32)], max_rows: usize) -> Option<f32> {
    type Cache = std::sync::Arc<std::sync::Mutex<std::collections::HashMap<egui::Id, (f32, f32)>>>;
    let ppp = ctx.pixels_per_point().to_bits();
    // ctx のロックの中から別のロックを取ると固まるので、キャッシュは先に取り出しておく
    let cache: Cache = ctx.data_mut(|d| d.get_temp_mut_or_default::<Cache>(egui::Id::new("md_ref_ink_cache")).clone());
    ctx.fonts(|fonts| {
        ink_center_rows(galley, extra, |font_id, wide| {
            let key = egui::Id::new((font_id, wide, ppp));
            let mut map = cache.lock().unwrap();
            *map.entry(key).or_insert_with(|| measure_ref_ink(fonts, font_id, wide))
        }, max_rows)
    })
}

type Cell = (std::sync::Arc<Galley>, Vec<LinkSpan>, Vec<Mark>, Vec<MathPh>);

/// 表を描く。`egui::Grid` は行の背景を前のフレームの高さで描き、罫線とずれるため使わない。
/// セルの文字を先に配置して列の幅・行の高さを決め、背景・罫線・文字を同じ座標から描く
fn render_table(
    cx: &mut Cx,
    ui: &mut egui::Ui,
    aligns: &[Align],
    head: &[Vec<Inline>],
    rows: &[Vec<Vec<Inline>>],
    cells: &[Vec<Block>],
    id: egui::Id,
    src_start: usize,
) {
    // 編集できるときは、セルを編集できる形で描く
    if cx.ed.is_some() && !cells.is_empty() {
        edit::render_table_edit(cx, ui, aligns, cells, id);
        return;
    }
    let size = cx.th.size;
    let ncol = rows.iter().map(|r| r.len()).chain([head.len(), aligns.len()]).max().unwrap_or(0);
    if ncol == 0 {
        return;
    }
    let ctx = ui.ctx().clone();
    let mk = |cells: &[Vec<Inline>], bold: bool, th: &Theme, cache: &mut MathCache| -> Vec<Cell> {
        (0..ncol)
            .map(|c| {
                let inl: &[Inline] = cells.get(c).map(|v| v.as_slice()).unwrap_or(&[]);
                let mut env = MathEnv { ctx: &ctx, cache: &mut *cache };
                let (mut j, links, marks, maths) =
                    build_job_math(inl, Base { size, color: th.text, bold }, th, Some(&mut env));
                j.wrap.max_width = f32::INFINITY;
                (ctx.fonts(|f| f.layout_job(j)), links, marks, maths)
            })
            .collect()
    };
    let mut table: Vec<Vec<Cell>> = vec![mk(head, true, &cx.th, &mut *cx.math)];
    table.extend(rows.iter().map(|r| mk(r, false, &cx.th, &mut *cx.math)));
    let sizes: Vec<Vec<egui::Vec2>> = table.iter().map(|r| r.iter().map(|c| c.0.size()).collect()).collect();
    let (xs, ys) = table_grid(&sizes, TABLE_PAD, size * 1.45);
    let total = egui::vec2(xs[xs.len() - 1], ys[ys.len() - 1]);
    // 色は、本文の色を背景 (パネル) に重ねて決める (ダーク・ライトで同じ考え方)
    let (panel, text) = (ui.visuals().panel_fill, cx.th.text);
    let head_bg = mix(panel, text, 0.12);
    let stripe_bg = mix(panel, text, 0.055);
    let border = Stroke::new(1.0, mix(panel, text, 0.35));
    let shown = egui::ScrollArea::horizontal().id_salt(id.with("table_scroll")).auto_shrink([true, true]).drag_to_scroll(false).show(ui, |ui| {
        // 外枠の線が切れないよう、1px の余白を取る
        let (alloc, _) = ui.allocate_exact_size(total + egui::vec2(2.0, 2.0), egui::Sense::hover());
        let rect = alloc.shrink(1.0);
        let p = ui.painter().clone();
        let at = |x: f32, y: f32| rect.min + egui::vec2(x, y);
        // 見出しの背景・1 行おきの縞
        for r in 0..table.len() {
            let bg = match r {
                0 => Some(head_bg),
                r if r % 2 == 0 => Some(stripe_bg),
                _ => None,
            };
            if let Some(col) = bg {
                p.rect_filled(egui::Rect::from_min_max(at(0.0, ys[r]), at(total.x, ys[r + 1])), 0.0, col);
            }
        }
        // 罫線 (行の間・列の間・外枠)
        for &y in &ys[1..ys.len() - 1] {
            p.hline(rect.x_range(), rect.top() + y, border);
        }
        for &x in &xs[1..xs.len() - 1] {
            p.vline(rect.left() + x, rect.y_range(), border);
        }
        p.rect_stroke(rect, 0.0, border);
        // セルの文字
        let hover = ui.input(|i| i.pointer.hover_pos());
        for (r, line) in table.iter().enumerate() {
            for (c, (galley, links, marks, maths)) in line.iter().enumerate() {
                let cell = egui::Rect::from_min_max(at(xs[c], ys[r]), at(xs[c + 1], ys[r + 1]));
                let a = aligns.get(c).copied().unwrap_or(Align::None);
                // 検索していないとき、見えていないセルは位置を計算せずに飛ばす (検索中は全件記録する)
                if !cx.find_on() && !ui.is_rect_visible(cell) {
                    continue;
                }
                let pos = cell_text_pos(cell, galley.size(), cell_ink_center(ui.ctx(), galley, maths), a, TABLE_PAD.x);
                if cx.find_on() {
                    // 一致のキーは、編集できる表と同じ (セルのブロックの開始位置・番号 0)
                    match cells.get(r).and_then(|row| row.get(c)) {
                        Some(b) => cx.find_scope(Some(b.src.start)),
                        None => {
                            cx.find_scope(Some(src_start));
                            cx.find_seq = r * ncol + c;
                        }
                    }
                }
                if !ui.is_rect_visible(cell) {
                    // 見えていないセルも一致を記録する (次・前の移動のため)
                    cx.find_galley(ui, None, galley, pos, marks);
                    continue;
                }
                let (bg, lines) = mark_shapes(pos, galley, marks);
                p.extend(bg);
                // コードの背景 → 検索の背景 → 文字の順
                cx.find_galley(ui, None, galley, pos, marks);
                p.galley(pos, galley.clone(), text);
                p.extend(lines);
                paint_maths(&mut *cx.math, ui, id.with(("table_math", r, c)), galley, pos, maths);
                if !links.is_empty() {
                    let resp = ui.interact(cell, id.with(("table_cell", r, c)), egui::Sense::click());
                    if resp.hovered() {
                        if let Some(i) = hover.and_then(|h| char_at(galley, h - pos)) {
                            if let Some(l) = links.iter().find(|l| l.start <= i && i < l.end) {
                                link_response(cx, ui, &resp, &l.url);
                            }
                        }
                    }
                }
            }
        }
    });
    check_dblclick(cx, ui, shown.inner_rect, src_start);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 行き先が空のリンクは、リンクの文字を行き先にする (行き先があるものは変えない)
    #[test]
    fn empty_link_destination_uses_link_text() {
        let th = test_theme();
        let doc = crate::markdown::parse::parse("見る [D:\\x\\folder]() と [a](b.txt) と [ D:\\y ]()");
        let BlockKind::Paragraph { inlines } = &doc.blocks[0].kind else { panic!() };
        let (_, links, _, _) = build_job_math(inlines, Base { size: 16.0, color: Color32::WHITE, bold: false }, &th, None);
        let urls: Vec<&str> = links.iter().map(|l| l.url.as_ref()).collect();
        assert_eq!(urls, vec!["D:\\x\\folder", "b.txt", "D:\\y"]);
    }
    use crate::markdown::Style;

    fn t(s: &str) -> Inline {
        Inline::Text { text: s.into(), style: Style::default() }
    }
    fn st(s: &str, f: impl Fn(&mut Style)) -> Inline {
        let mut style = Style::default();
        f(&mut style);
        Inline::Text { text: s.into(), style }
    }
    fn blk(kind: BlockKind) -> Block {
        Block { src: 0..1, kind }
    }
    fn para(inl: Vec<Inline>) -> Block {
        blk(BlockKind::Paragraph { inlines: inl })
    }

    fn sample_doc() -> MdDoc {
        let inlines = vec![
            t("通常 "),
            st("太字", |s| s.strong = true),
            st("斜体", |s| s.emph = true),
            st("取消", |s| s.strike = true),
            st("code", |s| s.code = true),
            st("link", |s| s.link = Some("https://example.com".into())),
            st("強リンク", |s| {
                s.strong = true;
                s.link = Some("https://example.com".into())
            }),
            Inline::SoftBreak,
            t("次の行"),
            Inline::HardBreak,
            Inline::Image { url: "a.png".into(), alt: "代替".into(), title: String::new(), style: Style::default() },
            Inline::Html("<br>".into()),
        ];
        let item = |task: Option<bool>, blocks: Vec<Block>| Item { src: 0..1, task, blocks };
        let nested = blk(BlockKind::List {
            ordered: false,
            start: 1,
            items: vec![item(None, vec![para(vec![t("子")]), blk(BlockKind::List {
                ordered: true,
                start: 3,
                items: vec![item(None, vec![para(vec![t("孫")])])],
            })])],
        });
        let mut blocks: Vec<Block> = (1..=6)
            .map(|l| blk(BlockKind::Heading { level: l, inlines: vec![t("見出し"), st("太", |s| s.strong = true)] }))
            .collect();
        blocks.extend([
            para(inlines),
            blk(BlockKind::Code { lang: "rust".into(), text: "fn main() {}\n".into() }),
            blk(BlockKind::Code { lang: String::new(), text: "plain\n".into() }),
            blk(BlockKind::Quote { blocks: vec![para(vec![t("引用")]), nested.clone()] }),
            blk(BlockKind::List {
                ordered: true,
                start: 9,
                items: vec![
                    item(None, vec![para(vec![t("一")]), nested]),
                    item(Some(true), vec![para(vec![t("済")])]),
                    item(Some(false), vec![para(vec![t("未")])]),
                ],
            }),
            blk(BlockKind::Table {
                aligns: vec![Align::Left, Align::Center, Align::Right, Align::None],
                head: vec![vec![t("a")], vec![t("b")], vec![t("c")], vec![t("d")]],
                rows: vec![
                    vec![vec![t("1")], vec![t("2")], vec![t("3")], vec![t("4")]],
                    vec![vec![t("短")]],
                ],
                cells: vec![],
            }),
            blk(BlockKind::Rule),
            blk(BlockKind::Html { raw: "<div>x</div>\n".into() }),
        ]);
        MdDoc { blocks }
    }

    fn run(ctx: &egui::Context, doc: &MdDoc, frames: usize) -> Vec<PreviewOutput> {
        run_with(ctx, doc, frames, &ViewOpts { font_size: 14.0, base_dir: None, scroll_to: None, set_scroll_y: None, find: None })
    }

    fn run_with(ctx: &egui::Context, doc: &MdDoc, frames: usize, opts: &ViewOpts) -> Vec<PreviewOutput> {
        (0..frames)
            .map(|_| {
                let mut out = None;
                let _ = ctx.run(egui::RawInput::default(), |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        out = Some(show(ui, doc, opts, egui::Id::new("t")));
                    });
                });
                out.unwrap()
            })
            .collect()
    }

    #[test]
    fn renders_all_kinds_dark_and_light() {
        let doc = sample_doc();
        for dark in [true, false] {
            let ctx = egui::Context::default();
            ctx.set_visuals(if dark { egui::Visuals::dark() } else { egui::Visuals::light() });
            for o in run(&ctx, &doc, 4) {
                assert!(o.dblclick_src.is_none());
            }
        }
    }

    #[test]
    fn renders_with_bold_family() {
        let ctx = egui::Context::default();
        let mut fonts = egui::FontDefinitions::default();
        let base = fonts.families[&FontFamily::Proportional].clone();
        fonts.families.insert(FontFamily::Name(BOLD_FAMILY.into()), base);
        ctx.set_fonts(fonts);
        for o in run(&ctx, &sample_doc(), 4) {
            assert!(o.dblclick_src.is_none());
        }
    }

    #[test]
    fn empty_doc_ok() {
        let ctx = egui::Context::default();
        run(&ctx, &MdDoc::default(), 2);
    }

    #[test]
    fn softbreak_joining() {
        assert_eq!(softbreak_joiner(Some('あ'), Some('い')), "");
        assert_eq!(softbreak_joiner(Some('漢'), Some('。')), "");
        assert_eq!(softbreak_joiner(Some('a'), Some('b')), " ");
        assert_eq!(softbreak_joiner(Some('あ'), Some('b')), " ");
        assert_eq!(softbreak_joiner(Some('a'), Some('い')), " ");
        assert_eq!(softbreak_joiner(None, Some('い')), " ");
        assert_eq!(softbreak_joiner(Some('あ'), None), " ");
    }

    #[test]
    fn softbreak_in_job() {
        let th = Theme {
            bold_font: false,
            family: FontFamily::Proportional,
            size: 14.0,
            text: Color32::WHITE,
            strong: Color32::WHITE,
            weak: Color32::GRAY,
            link: Color32::BLUE,
            code_bg: Color32::BLACK,
            err: Color32::RED,
            mono_k: 0.0,
            ppp: 1.0,
        };
        let base = Base { size: 14.0, color: Color32::WHITE, bold: false };
        let (j, _, _) = build_job(&[t("こんにちは"), Inline::SoftBreak, t("世界")], base, &th);
        assert_eq!(j.text, "こんにちは世界");
        let (j, _, _) = build_job(&[t("hello"), Inline::SoftBreak, t("world")], base, &th);
        assert_eq!(j.text, "hello world");
        let (j, _, _) = build_job(&[t("a"), Inline::HardBreak, t("b")], base, &th);
        assert_eq!(j.text, "a\nb");
    }

    fn test_theme() -> Theme {
        Theme {
            bold_font: false,
            family: FontFamily::Proportional,
            size: 14.0,
            text: Color32::WHITE,
            strong: Color32::WHITE,
            weak: Color32::GRAY,
            link: Color32::BLUE,
            code_bg: Color32::BLACK,
            err: Color32::RED,
            mono_k: 0.0,
            ppp: 1.0,
        }
    }

    fn link_style(url: &str) -> Style {
        Style { link: Some(url.into()), ..Style::default() }
    }

    #[test]
    fn link_spans_use_char_positions() {
        let base = Base { size: 14.0, color: Color32::WHITE, bold: false };
        let inl = vec![
            t("あ"),
            Inline::Text { text: "リンク".into(), style: link_style("u1") },
            Inline::Text { text: "続き".into(), style: link_style("u1") },
            Inline::Text { text: "別".into(), style: link_style("u2") },
            Inline::Image { url: "a.png".into(), alt: "図".into(), title: String::new(), style: link_style("u3") },
        ];
        let (job, links, _) = build_job(&inl, base, &test_theme());
        assert_eq!(job.text, "あリンク続き別[画像: 図]");
        assert_eq!(
            links,
            vec![
                LinkSpan { start: 1, end: 6, url: "u1".into() },
                LinkSpan { start: 6, end: 7, url: "u2".into() },
                LinkSpan { start: 7, end: 14, url: "u3".into() },
            ]
        );
    }

    #[test]
    fn plain_text_of_heading() {
        let inl = vec![t("A "), st("b", |s| s.code = true), Inline::SoftBreak, Inline::Html("<i>".into()), t("c")];
        assert_eq!(plain_text(&inl), "A b c");
    }

    #[test]
    fn mix_blends_toward_text_color() {
        let bg = Color32::from_rgb(27, 27, 27);
        let fg = Color32::from_rgb(255, 255, 255);
        assert_eq!(mix(bg, fg, 0.0), bg);
        assert_eq!(mix(bg, fg, 1.0), fg);
        let h = mix(bg, fg, 0.12);
        assert!(h.r() > bg.r() + 20 && h.r() < 80);
        // ライト (背景が明るく文字が暗い) でも、背景より暗くなる
        let lh = mix(Color32::from_rgb(248, 248, 248), Color32::from_rgb(0, 0, 0), 0.12);
        assert!(lh.r() < 230);
    }

    fn link_doc() -> MdDoc {
        let inlines = vec![
            Inline::Text { text: "リンク".into(), style: link_style("https://example.com") },
            t(" 本文"),
            Inline::Image { url: "images/a.svg".into(), alt: "図".into(), title: String::new(), style: Style::default() },
            Inline::Image { url: "https://example.com/a.png".into(), alt: "外部".into(), title: String::new(), style: link_style("#x") },
        ];
        MdDoc {
            blocks: vec![
                blk(BlockKind::Heading { level: 1, inlines: vec![t("見出し")] }),
                para(inlines),
                blk(BlockKind::Table {
                    aligns: vec![Align::None],
                    head: vec![vec![Inline::Text { text: "表".into(), style: link_style("b.md") }]],
                    rows: vec![vec![vec![t("1")]]],
                    cells: vec![],
                }),
            ],
        }
    }

    #[test]
    fn links_images_tables_render_without_input() {
        // 画像の読み込みを入れた文脈 (実ファイルは無い → 読み込み失敗で代替の文字になる)
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);
        let opts = ViewOpts { font_size: 14.0, base_dir: Some(std::path::PathBuf::from(r"D:\x\none")), scroll_to: None, set_scroll_y: None, find: None };
        for _ in 0..3 {
            for o in run_with(&ctx, &link_doc(), 2, &opts) {
                assert!(o.open_link.is_none());
                assert!(o.dblclick_src.is_none());
                assert!(!o.scrolled);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn svg_intrinsic_size_from_attributes_or_viewbox() {
        assert_eq!(svg_intrinsic_size(r#"<?xml version="1.0"?><svg xmlns="http://www.w3.org/2000/svg" width="240" height="120px">"#), Some((240.0, 120.0)));
        assert_eq!(svg_intrinsic_size(r#"<svg viewBox="0 0 48 24" stroke-width="2">"#), Some((48.0, 24.0)));
        assert_eq!(svg_intrinsic_size("<svg width='10' height='5'>"), Some((10.0, 5.0)));
        // 割合の指定は扱わず viewBox を使う
        assert_eq!(svg_intrinsic_size(r#"<svg width="100%" height="100%" viewBox="0,0,30,20">"#), Some((30.0, 20.0)));
        // stroke-width などに惑わされない
        assert_eq!(svg_intrinsic_size(r#"<svg stroke-width="3" xmlns="x">"#), None);
        assert_eq!(svg_intrinsic_size("not svg"), None);
    }

    #[test]
    fn local_image_renders_from_file() {
        let dir = std::env::temp_dir().join(format!("rs_editor_md_img_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("images")).unwrap();
        std::fs::write(
            dir.join("images").join("a.svg"),
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="20"><rect width="40" height="20" fill="red"/></svg>"#,
        )
        .unwrap();
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);
        let opts = ViewOpts { font_size: 14.0, base_dir: Some(dir.clone()), scroll_to: None, set_scroll_y: None, find: None };
        for _ in 0..5 {
            run_with(&ctx, &link_doc(), 2, &opts);
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn anchor_scroll_finds_heading_with_duplicates() {
        let h = |s: &str| blk(BlockKind::Heading { level: 2, inlines: vec![t(s)] });
        let doc = MdDoc { blocks: vec![h("表"), para(vec![t("x")]), h("表"), h("Other Name")] };
        let ctx = egui::Context::default();
        let go = |name: &str| {
            let opts = ViewOpts { font_size: 14.0, base_dir: None, scroll_to: Some(name.into()), set_scroll_y: None, find: None };
            run_with(&ctx, &doc, 1, &opts)[0].scrolled
        };
        assert!(go("表"));
        assert!(go("表-1"));
        assert!(go("other-name"));
        assert!(!go("表-2"));
        assert!(!go("missing"));
    }

    #[test]
    fn ctrl_click_on_link_reports_destination() {
        let doc = MdDoc {
            blocks: vec![para(vec![Inline::Text { text: "リンクの文字".into(), style: link_style("https://example.com") }])],
        };
        let opts = ViewOpts { font_size: 14.0, base_dir: None, scroll_to: None, set_scroll_y: None, find: None };
        let click = |ctrl: bool| -> Vec<PreviewOutput> {
            let ctx = egui::Context::default();
            let mods = if ctrl { egui::Modifiers::COMMAND | egui::Modifiers::CTRL } else { egui::Modifiers::NONE };
            let pos = egui::pos2(40.0, 28.0);
            let mut outs = Vec::new();
            // 描画だけの 2 フレームのあと、移動 → 押す → 離す
            let evs = [
                vec![],
                vec![],
                vec![egui::Event::PointerMoved(pos)],
                vec![egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: true, modifiers: mods }],
                vec![egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: false, modifiers: mods }],
            ];
            for events in evs {
                let raw = egui::RawInput { events, modifiers: mods, ..Default::default() };
                let mut out = None;
                let _ = ctx.run(raw, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        out = Some(show(ui, &doc, &opts, egui::Id::new("t")));
                    });
                });
                outs.push(out.unwrap());
            }
            outs
        };
        // Ctrl なしのクリックは何もしない
        assert!(click(false).iter().all(|o| o.open_link.is_none()));
        let with = click(true);
        assert_eq!(with.iter().filter_map(|o| o.open_link.as_deref()).collect::<Vec<_>>(), vec!["https://example.com"]);
    }

    #[test]
    fn image_size_guard_decision() {
        assert!(!image_too_large(None, 2048));
        assert!(!image_too_large(Some((2048, 2048)), 2048));
        assert!(image_too_large(Some((2049, 10)), 2048));
        assert!(image_too_large(Some((10, 5000)), 2048));
        assert!(is_svg(std::path::Path::new("a/b.SVG")));
        assert!(!is_svg(std::path::Path::new("a/b.png")));
    }

    #[test]
    fn block_positions_are_reported_and_scroll_can_be_set() {
        let mut blocks: Vec<Block> = (0..40).map(|i| para(vec![t(&format!("段落 {i}"))])).collect();
        for (i, b) in blocks.iter_mut().enumerate() {
            b.src = i * 10..i * 10 + 8;
        }
        let doc = MdDoc { blocks };
        let ctx = egui::Context::default();
        let frame = |opts: &ViewOpts| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600.0, 300.0))),
                ..Default::default()
            };
            let mut out = None;
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| out = Some(show(ui, &doc, opts, egui::Id::new("t"))));
            });
            out.unwrap()
        };
        let plain = ViewOpts { font_size: 14.0, base_dir: None, scroll_to: None, set_scroll_y: None, find: None };
        frame(&plain);
        let o = frame(&plain);
        assert_eq!(o.block_pos.len(), 40);
        assert!(o.block_pos.windows(2).all(|w| w[0].2 <= w[1].1 + 0.01 && w[0].1 < w[1].1));
        assert!(o.content_h > o.view_h && o.view_h > 0.0, "{} {}", o.content_h, o.view_h);
        let set = ViewOpts { set_scroll_y: Some(120.0), ..plain.clone() };
        frame(&set);
        let o = frame(&plain);
        assert!((o.scroll_y - 120.0).abs() < 1.0, "scroll_y = {}", o.scroll_y);
    }

    /// 文書の途中の脚注の定義は、本文の補間の点に混ぜない (脚注はプレビューの最後に描く)
    #[test]
    fn footnote_positions_are_kept_apart_from_body_positions() {
        let src = "最初の文章[^1]\n\n[^1]: ここに脚注の説明があります。\n\n## 第2章\n\n以降、本文が続く。\n";
        let doc = crate::markdown::parse(src);
        let ctx = egui::Context::default();
        let plain = ViewOpts { font_size: 14.0, base_dir: None, scroll_to: None, set_scroll_y: None, find: None };
        let mut out = None;
        for _ in 0..2 {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600.0, 300.0))),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| out = Some(show(ui, &doc, &plain, egui::Id::new("t"))));
            });
        }
        let o = out.unwrap();
        let def = src.find("[^1]:").unwrap();
        let h2_start = src.find("## 第2章").unwrap();
        assert!(o.block_pos.iter().all(|p| !(def..def + 5).contains(&p.0.start)), "{:?}", o.block_pos);
        assert!(o.block_pos.windows(2).all(|w| w[0].0.start <= w[1].0.start && w[0].1 <= w[1].1), "{:?}", o.block_pos);
        assert!(!o.footnote_pos.is_empty() && o.footnote_pos.iter().all(|p| p.0.start >= def && p.0.end <= h2_start), "{:?}", o.footnote_pos);
        // 見出しの原文の位置が、本文の見出しの縦位置に対応する (脚注の定義に引きずられない)
        let h2 = src.find("## 第2章").unwrap();
        let y = crate::markdown::sync::src_to_preview_y(&o.block_pos, h2);
        let head = o.block_pos.iter().find(|p| p.0.start == h2).unwrap();
        assert!((y - head.1).abs() < 0.5, "{y} {head:?}");
        assert!(y < o.footnote_pos[0].1, "脚注より上");
    }

    #[test]
    fn highlight_wiring_renders_with_or_without_loaded_grammar() {
        let doc = sample_doc();
        let ctx = egui::Context::default();
        run(&ctx, &doc, 2); // 読み込み中でも崩れない
        for _ in 0..200 {
            if Highlighter::global(&ctx).is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        for dark in [true, false] {
            ctx.set_visuals(if dark { egui::Visuals::dark() } else { egui::Visuals::light() });
            run(&ctx, &doc, 2);
        }
    }

    #[test]
    fn table_grid_lines_up_exactly() {
        let v = egui::vec2;
        let sizes = vec![vec![v(30.2, 17.0), v(10.0, 17.0)], vec![v(50.0, 40.5), v(12.0, 17.0)], vec![v(5.0, 8.0)]];
        let pad = v(10.0, 6.0);
        let (xs, ys) = table_grid(&sizes, pad, 20.0);
        // 列は 2 つ (行によって足りないセルがあっても列数は最大)、行は 3 つ
        assert_eq!(xs, vec![0.0, 70.0, 102.0]);
        assert_eq!(ys.len(), 4);
        assert_eq!(ys[1], (20.0f32 + 12.0).ceil());
        assert_eq!(ys[2] - ys[1], (40.5f32 + 12.0).ceil());
        assert_eq!(ys[3] - ys[2], (20.0f32 + 12.0).ceil());
        // 隣り合うセルの境は、同じ値
        assert!(xs.windows(2).all(|w| w[0] < w[1]) && ys.windows(2).all(|w| w[0] < w[1]));
        assert!(xs.iter().chain(ys.iter()).all(|x| x.fract() == 0.0));
        // 空の表
        assert_eq!(table_grid(&[], pad, 20.0), (vec![0.0], vec![0.0]));
    }

    #[test]
    fn cell_text_is_aligned_and_vertically_centered() {
        let cell = egui::Rect::from_min_max(egui::pos2(100.0, 50.0), egui::pos2(200.0, 90.0));
        let sz = egui::vec2(30.0, 16.0);
        let l = cell_text_pos(cell, sz, None, Align::Left, 10.0);
        let n = cell_text_pos(cell, sz, None, Align::None, 10.0);
        let c = cell_text_pos(cell, sz, None, Align::Center, 10.0);
        let r = cell_text_pos(cell, sz, None, Align::Right, 10.0);
        assert_eq!((l.x, n.x, c.x, r.x), (110.0, 110.0, 135.0, 160.0));
        for p in [l, n, c, r] {
            assert_eq!(p.y, 62.0);
        }
        // 見た目の中心がガリーの中央より 1.5 上なら、その分だけ下へずらす。はみ出す場合はセルの中に収める
        assert_eq!(cell_text_pos(cell, sz, Some(6.5), Align::Left, 10.0).y, 63.5);
        assert_eq!(cell_text_pos(cell, sz, Some(-30.0), Align::Left, 10.0).y, 74.0);
        assert_eq!(cell_text_pos(cell, sz, Some(40.0), Align::Left, 10.0).y, 50.0);
    }

    #[test]
    fn wide_char_predicate() {
        assert!(is_wide_char('東') && is_wide_char('あ') && is_wide_char('ア') && is_wide_char('，'));
        assert!(!is_wide_char('A') && !is_wide_char('1') && !is_wide_char('ｱ'));
    }

    #[test]
    fn ink_center_uses_reference_glyph_per_class() {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::build_font_definitions());
        let _ = ctx.run(Default::default(), |_| {});
        let g = ctx.fonts(|f| f.layout_no_wrap("a国".into(), FontId::new(14.0, FontFamily::Proportional), Color32::WHITE));
        // 基準は半角が (1, 3)、全角が (0, 10) の疑似測定。文字の中身には依存しない
        let c = ink_center_y(&g, &[], |_, wide| if wide { (0.0, 10.0) } else { (1.0, 3.0) }).unwrap();
        let y = g.rows[0].glyphs[0].pos.y;
        let y2 = g.rows[0].glyphs[1].pos.y;
        let (lo, hi) = ((y + 1.0).min(y2), (y + 3.0).max(y2 + 10.0));
        assert!((c - (lo + hi) / 2.0).abs() < 1e-4);
        // 文字のないガリーは None
        let e = ctx.fonts(|f| f.layout_no_wrap(" ".into(), FontId::new(14.0, FontFamily::Proportional), Color32::WHITE));
        assert!(ink_center_y(&e, &[], |_, _| (0.0, 1.0)).is_none());
    }

    /// 実際のフォントで、日本語・英字・混在・見出し (太字) の文字がセルの上下中央に来る
    #[test]
    fn real_fonts_center_cell_text_vertically() {
        let ctx = egui::Context::default();
        for ppp in [1.0f32, 1.5] {
            ctx.set_pixels_per_point(ppp);
            ctx.set_fonts(crate::build_font_definitions());
            let _ = ctx.run(Default::default(), |_| {});
            let _ = ctx.run(Default::default(), |_| {});
            let tol = 1.0 / ppp + 0.01;
            let cases = [("東京都", false), ("ABC", false), ("項目 Item", false), ("項目", true), ("Name", true)];
            let mut centers: Vec<(&str, f32)> = Vec::new();
            for (text, bold) in cases {
                let mut th = test_theme();
                th.bold_font = true;
                let (mut job, _, _) = build_job(&[t(text)], Base { size: 14.0, color: Color32::WHITE, bold }, &th);
                job.wrap.max_width = f32::INFINITY;
                let galley = ctx.fonts(|f| f.layout_job(job));
                let cell = egui::Rect::from_min_max(egui::pos2(0.0, 100.0), egui::pos2(80.0, 100.0 + galley.size().y + 12.0));
                let ic = cell_ink_center(&ctx, &galley, &[]);
                let pos = cell_text_pos(cell, galley.size(), ic, Align::Left, 6.0);
                // 実際の字形の上端・下端 (全文字の和)
                let (mut lo, mut hi) = (f32::MAX, f32::MIN);
                for gl in galley.rows.iter().flat_map(|r| r.glyphs.iter()).filter(|g| !g.chr.is_whitespace()) {
                    lo = lo.min(pos.y + gl.pos.y + gl.uv_rect.offset.y);
                    hi = hi.max(pos.y + gl.pos.y + gl.uv_rect.offset.y + gl.uv_rect.size.y);
                }
                let center = (lo + hi) / 2.0;
                assert!((center - cell.center().y).abs() <= tol, "ppp {ppp} {text}: ink {center} vs cell {}", cell.center().y);
                assert!(pos.y >= cell.top() && pos.y + galley.size().y <= cell.bottom() + 1e-3);
                if !bold {
                    centers.push((text, center - cell.center().y));
                }
            }
            // 同じ行の日本語と英字の中心の差は 1 物理ピクセル以内
            let d = |a: &str| centers.iter().find(|c| c.0 == a).unwrap().1;
            assert!((d("東京都") - d("ABC")).abs() <= tol);
        }
    }

    fn gb(x0: f32, x1: f32, base: f32) -> GlyphBox {
        GlyphBox { x0, x1, base, ascent: 10.0, height: 14.0 }
    }

    #[test]
    fn mark_segments_map_chars_to_rows_with_one_height() {
        // 1 行目: 4 文字 + 改行、2 行目: 3 文字。ベースラインは文字ごとに少しずれている (日本語と英字)
        let rows = vec![
            (0, vec![gb(0.0, 8.0, 12.0), gb(8.0, 16.0, 13.0), gb(16.0, 24.0, 12.0), gb(24.0, 32.0, 13.0)]),
            (5, vec![gb(0.0, 8.0, 32.0), gb(8.0, 16.0, 32.0), gb(16.0, 24.0, 33.0)]),
        ];
        // 1 行目の途中から 2 行目の途中まで
        let segs = mark_segments(&rows, 1, 7);
        assert_eq!(segs.len(), 2);
        assert_eq!((segs[0].x0, segs[0].x1, segs[0].base), (8.0, 32.0, 13.0));
        assert_eq!((segs[1].x0, segs[1].x1, segs[1].base), (0.0, 16.0, 32.0));
        // 改行の文字 (4) だけの範囲は、どの行にも出ない
        assert!(mark_segments(&rows, 4, 5).is_empty());
        assert!(mark_segments(&rows, 3, 3).is_empty());
        // 線の高さは行の区間で 1 つ (文字ごとにずれない)
        let (u, s) = (underline_y(&segs[0]), strike_y(&segs[0]));
        assert!(u > segs[0].base && s < segs[0].base);
    }

    #[test]
    fn mark_ranges_follow_galley_rows() {
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let inl = vec![t("ab"), Inline::HardBreak, st("あいabc", |s| s.strike = true), t("末")];
            let (job, _, marks) = build_job(&inl, Base { size: 14.0, color: Color32::WHITE, bold: false }, &test_theme());
            assert_eq!(marks.len(), 1);
            assert_eq!((marks[0].start, marks[0].end, marks[0].kind), (3, 8, MarkKind::Strike));
            let g = ctx.fonts(|f| f.layout_job(job));
            let rows = galley_glyph_rows(&g);
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[1].0, 3);
            let segs = mark_segments(&rows, marks[0].start, marks[0].end);
            // 日本語と英字が混ざっても、1 行に区間は 1 つ
            assert_eq!(segs.len(), 1);
            assert!(segs[0].x1 > segs[0].x0);
        });
    }

    #[test]
    fn marks_merge_adjacent_ranges() {
        let base = Base { size: 14.0, color: Color32::WHITE, bold: false };
        let inl = vec![
            t("あ"),
            Inline::Text { text: "リンク".into(), style: link_style("u1") },
            Inline::Text { text: "続き".into(), style: Style { link: Some("u1".into()), strong: true, ..Style::default() } },
            st("code", |s| s.code = true),
        ];
        let (_, _, marks) = build_job(&inl, base, &test_theme());
        let ul: Vec<_> = marks.iter().filter(|m| m.kind == MarkKind::Underline).map(|m| (m.start, m.end)).collect();
        assert_eq!(ul, vec![(1, 6)]);
        let code: Vec<_> = marks.iter().filter(|m| m.kind == MarkKind::Code).map(|m| (m.start, m.end)).collect();
        assert_eq!(code, vec![(6, 10)]);
    }

    fn tall_frame(ctx: &egui::Context, doc: &MdDoc, opts: &ViewOpts, h: f32) -> PreviewOutput {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(500.0, h))),
            ..Default::default()
        };
        let mut out = None;
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| out = Some(show(ui, doc, opts, egui::Id::new("t"))));
        });
        out.unwrap()
    }

    #[test]
    fn anchor_scroll_sets_offset_even_with_tables() {
        let table = || {
            blk(BlockKind::Table {
                aligns: vec![Align::Left, Align::Right],
                head: vec![vec![t("a")], vec![t("b")]],
                rows: vec![vec![vec![t("1")], vec![t("2")]], vec![vec![t("3")], vec![t("4")]]],
                cells: vec![],
            })
        };
        let mut blocks: Vec<Block> = (0..30).map(|i| para(vec![t(&format!("段落 {i}"))])).collect();
        blocks.push(table());
        blocks.extend((0..30).map(|i| para(vec![t(&format!("続き {i}"))])));
        blocks.push(table());
        blocks.push(blk(BlockKind::Heading { level: 2, inlines: vec![t("行き先")] }));
        blocks.extend((0..40).map(|i| para(vec![t(&format!("末尾 {i}"))])));
        let doc = MdDoc { blocks };
        let ctx = egui::Context::default();
        let plain = ViewOpts { font_size: 14.0, base_dir: None, scroll_to: None, set_scroll_y: None, find: None };
        tall_frame(&ctx, &doc, &plain, 300.0);
        let o = tall_frame(&ctx, &doc, &plain, 300.0);
        assert_eq!(o.scroll_y, 0.0);
        let go = ViewOpts { scroll_to: Some("行き先".into()), ..plain.clone() };
        let o = tall_frame(&ctx, &doc, &go, 300.0);
        assert!(o.scrolled);
        assert!(o.scroll_y > 500.0, "scroll_y = {}", o.scroll_y);
        // 次のフレームでも保たれ、見出しが見えている範囲の上端付近にある
        let o2 = tall_frame(&ctx, &doc, &plain, 300.0);
        assert!((o2.scroll_y - o.scroll_y).abs() < 1.0, "{} {}", o.scroll_y, o2.scroll_y);
    }

    #[test]
    fn image_far_below_viewport_has_size() {
        let dir = std::env::temp_dir().join(format!("rs_editor_md_img_far_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("a.svg"),
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="20"><rect width="40" height="20" fill="red"/></svg>"#,
        )
        .unwrap();
        let mut blocks: Vec<Block> = (0..60).map(|i| para(vec![t(&format!("段落 {i}"))])).collect();
        blocks.push(para(vec![Inline::Image { url: "a.svg".into(), alt: "図".into(), title: String::new(), style: Style::default() }]));
        let doc = MdDoc { blocks };
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);
        let opts = ViewOpts { font_size: 14.0, base_dir: Some(dir.clone()), scroll_to: None, set_scroll_y: None, find: None };
        let mut last = None;
        for _ in 0..8 {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(500.0, 800.0))),
                max_texture_side: Some(16384),
                ..Default::default()
            };
            let mut out = None;
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| out = Some(show(ui, &doc, &opts, egui::Id::new("t"))));
            });
            last = out;
            std::thread::sleep(std::time::Duration::from_millis(40));
        }
        std::fs::remove_dir_all(&dir).ok();
        let o = last.unwrap();
        assert_eq!(o.image_rects.len(), 1, "画像として描かれていない");
        let r = o.image_rects[0];
        assert!(r.width() > 10.0 && r.height() > 5.0, "image rect = {r:?}");
        assert!(r.top() > 800.0, "画像はビューの下にあるはず: {r:?}");
    }

    // ---- 行内の数式 (場所取りの文字) ----

    fn math_inl(tex: &str) -> Inline {
        Inline::Math { tex: tex.into(), display: false, style: Style::default() }
    }

    /// プレビューのキャッシュは各フレームの描画が終わってから調べる。
    fn settled_preview<T>(ctx: &egui::Context, frames: usize, mut render: impl FnMut() -> T) -> T {
        math::settled_frames(frames, || (render(), math_pending(ctx) == 0))
    }

    /// 数式つきの行内の要素を組む: (ガリー, 数式の場所取り)
    fn math_galley(
        ctx: &egui::Context,
        cache: &mut MathCache,
        inl: &[Inline],
        size: f32,
        bold: bool,
        max_w: f32,
    ) -> (std::sync::Arc<Galley>, Vec<MathPh>, LayoutJob) {
        let mut th = test_theme();
        let (mut job, _, _, maths) = cache.settled_frame(ctx, |cache| {
            cache.exhaust_budgets();
            th.bold_font = ctx.fonts(|f| f.families().contains(&FontFamily::Name(BOLD_FAMILY.into())));
            let mut env = MathEnv { ctx, cache };
            build_job_math(inl, Base { size, color: Color32::WHITE, bold }, &th, Some(&mut env))
        });
        job.wrap.max_width = max_w;
        let galley = ctx.fonts(|f| f.layout_job(job.clone()));
        (galley, maths, job)
    }



    // ---- 実測 (描いた図形から、字の上下・ベースラインを求める) ----

    fn flatten(shape: egui::Shape, out: &mut Vec<egui::Shape>) {
        match shape {
            egui::Shape::Vec(v) => v.into_iter().for_each(|s| flatten(s, out)),
            s => out.push(s),
        }
    }

    /// 文字の図形 1 つの実測値 (画面上の y)
    #[derive(Debug, Clone)]
    struct Ink {
        text: String,
        /// 空白でない字の、字形の上端・下端 (全文字)
        top: f32,
        bottom: f32,
        /// 最初の字のベースライン
        base: f32,
        x0: f32,
        /// 最初の半角英字のベースライン
        lat_base: Option<f32>,
        /// 最初の全角文字の字形の (上端, 下端)
        wide_ink: Option<(f32, f32)>,
        /// 空白でない字ごとの (字, 字形の上端, 下端, ベースライン)
        glyphs: Vec<(char, f32, f32, f32)>,
    }

    struct Measured {
        inks: Vec<Ink>,
        rects: Vec<egui::Rect>,
        /// 円の (中心, 半径)
        circles: Vec<(egui::Pos2, f32)>,
        maths: Vec<(egui::Pos2, f32)>,
    }

    fn measure_frame(ctx: &egui::Context, doc: &MdDoc, size: f32) -> Measured {
        let opts = ViewOpts { font_size: size, base_dir: None, scroll_to: None, set_scroll_y: None, find: None };
        let last = settled_preview(ctx, 4, || {
            MATH_PAINTS.with(|v| v.borrow_mut().clear());
            ctx.run(egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 3000.0))), ..Default::default() }, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let _ = show(ui, doc, &opts, egui::Id::new("t"));
                });
            })
        });
        let ppp = ctx.pixels_per_point();
        let rnd = |v: f32| (v * ppp).round() / ppp;
        let mut shapes = Vec::new();
        for cs in last.shapes {
            flatten(cs.shape, &mut shapes);
        }
        let (mut inks, mut rects, mut circles) = (Vec::new(), Vec::new(), Vec::new());
        for s in shapes {
            match s {
                egui::Shape::Text(ts) => {
                    let (mut lo, mut hi) = (f32::MAX, f32::MIN);
                    let mut base = None;
                    let mut x0 = f32::MAX;
                    let (mut lat_base, mut wide_ink) = (None, None);
                    let mut glyphs = Vec::new();
                    for gl in ts.galley.rows.iter().flat_map(|r| r.glyphs.iter()) {
                        if gl.chr.is_whitespace() || gl.uv_rect.is_nothing() {
                            continue;
                        }
                        let y = rnd(ts.pos.y) + gl.pos.y + gl.uv_rect.offset.y;
                        glyphs.push((gl.chr, y, y + gl.uv_rect.size.y, rnd(ts.pos.y) + gl.pos.y));
                        lo = lo.min(y);
                        hi = hi.max(y + gl.uv_rect.size.y);
                        base.get_or_insert(rnd(ts.pos.y) + gl.pos.y);
                        if gl.chr.is_ascii_alphabetic() && gl.uv_rect.size.y > 0.0 {
                            lat_base.get_or_insert(rnd(ts.pos.y) + gl.pos.y);
                        }
                        if is_wide_char(gl.chr) {
                            wide_ink.get_or_insert((y, y + gl.uv_rect.size.y));
                        }
                        x0 = x0.min(rnd(ts.pos.x) + gl.pos.x);
                    }
                    if let Some(base) = base {
                        inks.push(Ink { text: ts.galley.text().to_string(), top: lo, bottom: hi, base, x0, lat_base, wide_ink, glyphs });
                    }
                }
                egui::Shape::Rect(r) => rects.push(r.rect),
                egui::Shape::Circle(c) => circles.push((c.center, c.radius)),
                _ => {}
            }
        }
        Measured { inks, rects, circles, maths: MATH_PAINTS.with(|v| v.borrow().clone()) }
    }

    fn real_ctx(ppp: f32) -> egui::Context {
        let ctx = egui::Context::default();
        ctx.set_pixels_per_point(ppp);
        ctx.set_fonts(crate::build_font_definitions());
        let _ = ctx.run(Default::default(), |_| {});
        let _ = ctx.run(Default::default(), |_| {});
        ctx
    }

    // ---- 縦の位置合わせ (実際に描いた図形から測る) ----

    /// 実測のときの拡大率 (1.76 は実機でよく使う値)
    const PPPS: [f32; 4] = [1.0, 1.5, 1.75, 1.76];

    fn ink<'a>(m: &'a Measured, text: &str) -> &'a Ink {
        m.inks.iter().find(|i| i.text == text).unwrap_or_else(|| panic!("{text:?} がない: {:?}", m.inks.iter().map(|i| &i.text).collect::<Vec<_>>()))
    }

    fn center(i: &Ink) -> f32 {
        (i.top + i.bottom) / 2.0
    }

    /// 見出し・本文・太字・リストの中の数式は、隣の文字 (半角英字でも日本語でも。直前を優先、なければ直後)
    /// のベースラインに、物理ピクセル 1 つ以内でそろう
    #[test]
    fn math_shares_baseline_with_neighbour_text() {
        // 見出し・段落・リスト・太字のそれぞれで、英字だけ・日本語だけ・両方の行を作る
        let mut src = String::new();
        let kinds = ["#", "##", "###", "####", "#####", "", "- ", "**"];
        for h in kinds {
            for pre in ["Hx", "見出し", "見出しHx"] {
                let line = format!("{pre} $E = mc^2$ 見出し");
                if h == "**" {
                    src.push_str(&format!("**{line}**

"));
                } else {
                    src.push_str(&format!("{h}{}{line}

", if h.is_empty() || h == "- " { "" } else { " " }));
                }
            }
        }
        // 行頭の数式 (日本語だけの行・英字のある行)
        src.push_str("$E = mc^2$ 見出し

$E = mc^2$ 見出しHx
");
        let doc = crate::markdown::parse::parse(&src);
        let wide_base = |r: &Ink| r.glyphs.iter().find(|g| is_wide_char(g.0)).map(|g| g.3).expect("全角がある");
        let lat_base = |r: &Ink| r.glyphs.iter().find(|g| !is_wide_char(g.0) && g.0 != 'i').map(|g| g.3);
        for ppp in [1.0f32, 1.5, 1.75] {
            for size in [14.0f32, 20.0] {
                let ctx = real_ctx(ppp);
                let m = measure_frame(&ctx, &doc, size);
                let rows: Vec<&Ink> = m.inks.iter().filter(|i| i.text.contains("ii")).collect();
                assert_eq!(rows.len(), m.maths.len());
                assert_eq!(rows.len(), kinds.len() * 3 + 2, "{:?}", rows.iter().map(|r| &r.text).collect::<Vec<_>>());
                let tol = 1.0 / ppp + 0.01;
                for (n, (row, (lb, painted))) in rows.iter().zip(&m.maths).enumerate() {
                    let msg = format!("ppp {ppp} size {size} {:?}", row.text);
                    // 英字のある行は、英字のベースラインに一致する
                    // 日本語だけの行は、同じ種類の「両方」の行の英字と日本語のベースラインの差から求めた、英字のベースライン
                    let expect = match lat_base(row) {
                        Some(b) => b,
                        None => {
                            let mix = rows[n + 1];
                            wide_base(row) + (lat_base(mix).unwrap() - wide_base(mix))
                        }
                    };
                    let exact = lat_base(row).is_some();
                    let d = (lb.y - expect).abs();
                    assert!(if exact { d <= 0.01 } else { d <= tol }, "{msg}: 数式 {} 英字 {expect}", lb.y);
                    // 実際に描かれる位置 (画像の上端の丸め) も、物理ピクセル 1 つ以内
                    assert!((painted - expect).abs() <= tol, "{msg}: 描画 {painted} 英字 {expect}");
                }
            }
        }
    }

    /// リストの印 (番号・丸・四角・チェックボックス) は、項目の最初の行の文字の中心に 1 物理ピクセル以内でそろう
    #[test]
    fn list_markers_are_centered_on_item_text() {
        let doc = crate::markdown::parse::parse(
            "- Item\n  - Item\n    - Item\n- 項目\n\n間\n\n- [ ] Item\n- [x] 項目\n\n間\n\n1. Item\n2. 項目\n3. Item\n",
        );
        for ppp in PPPS {
            for size in [14.0f32, 20.0] {
                let ctx = real_ctx(ppp);
                let m = measure_frame(&ctx, &doc, size);
                let tol = 1.0 / ppp + 0.01;
                let ctx_msg = format!("ppp {ppp} size {size}");
                // 項目の文字 (上から順)
                let texts: Vec<&Ink> = m.inks.iter().filter(|i| i.text == "Item" || i.text == "項目").collect();
                assert_eq!(texts.len(), 9, "{ctx_msg}");
                // 丸・輪 (入れ子の 1・2 段目) と、四角 (3 段目)
                let squares: Vec<egui::Rect> = m.rects.iter().copied().filter(|r| (r.width() - size * 0.27).abs() < 0.01).collect();
                assert_eq!(m.circles.len(), 3, "{ctx_msg}: 丸の数 {:?}", m.circles);
                assert_eq!(squares.len(), 1, "{ctx_msg}: 四角の数");
                let mut bullets: Vec<f32> = m.circles.iter().map(|c| c.0.y).collect();
                bullets.push(squares[0].center().y);
                bullets.sort_by(f32::total_cmp);
                for (k, b) in bullets.iter().enumerate() {
                    let c = center(texts[k]);
                    assert!((b - c).abs() <= tol, "{ctx_msg}: 丸{k} {b} 文字 {c}");
                }
                // チェックボックス
                let boxes: Vec<egui::Rect> = m.rects.iter().copied().filter(|r| (r.width() - size * 0.8).abs() < 0.01).collect();
                assert_eq!(boxes.len(), 2, "{ctx_msg}");
                for (b, t) in boxes.iter().zip(&texts[4..6]) {
                    assert!((b.center().y - center(t)).abs() <= tol, "{ctx_msg}: チェック {} 文字 {}", b.center().y, center(t));
                }
                // 番号
                for (k, n) in ["1.", "2.", "3."].iter().enumerate() {
                    let num = ink(&m, n);
                    let t = texts[6 + k];
                    assert!((center(num) - center(t)).abs() <= tol, "{ctx_msg}: {n} {} 文字 {}", center(num), center(t));
                }
            }
        }
    }

    /// 行内のコード・HTML の文字のベースラインは本文と同じ。コードの背景の箱は文字の上下にほぼ対称
    #[test]
    fn inline_code_shares_baseline_and_box_is_balanced() {
        let doc = crate::markdown::parse::parse("Hxd `Hxd` Hxd <b>Hxd\n");
        for ppp in PPPS {
            for size in [14.0f32, 20.0] {
                let ctx = real_ctx(ppp);
                let m = measure_frame(&ctx, &doc, size);
                let tol = 1.0 / ppp + 0.01;
                let row = &m.inks[0];
                let hs: Vec<&(char, f32, f32, f32)> = row.glyphs.iter().filter(|g| g.0 == 'H').collect();
                assert_eq!(hs.len(), 4);
                // 本文の H (1・3・4 つ目) とコードの H (2 つ目)
                for k in [0, 2, 3] {
                    assert!((hs[1].3 - hs[k].3).abs() <= tol, "ppp {ppp} size {size}: コード {} 本文 {}", hs[1].3, hs[k].3);
                    assert!((hs[1].1 - hs[0].1).abs() <= tol + 1.0 / ppp, "字の上端");
                }
                // 背景の箱 (コードの字を含む小さい箱)
                let bx = m
                    .rects
                    .iter()
                    .copied()
                    .find(|r| r.height() < size * 1.6 && r.center().x > 30.0 && r.contains(egui::pos2(r.center().x, hs[1].3 - 1.0)))
                    .expect("コードの背景");
                let c = (hs[1].1 + hs[1].2) / 2.0;
                assert!((bx.center().y - c).abs() <= 1.0 + tol, "ppp {ppp} size {size}: 箱 {} 字 {c}", bx.center().y);
            }
        }
    }

    #[test]
    fn marker_helpers_are_centered() {
        for ppp in [1.0f32, 1.75] {
            let r = checkbox_rect(100.0, 50.3, 14.0, ppp);
            assert!((r.center().y - 50.3).abs() <= 0.5 / ppp + 1e-3);
            assert!((r.width() - 11.2).abs() < 1e-4 && (r.height() - 11.2).abs() < 1e-4);
        }
        for shape in [MarkerShape::Disc, MarkerShape::Ring, MarkerShape::Square] {
            let sh = marker_shape(shape, egui::pos2(10.0, 20.0), 14.0, Color32::WHITE);
            assert!((sh.visual_bounding_rect().center() - egui::pos2(10.0, 20.0)).length() < 0.5, "{shape:?}");
        }
    }

    /// 場所取りは、数式の幅を取り、行の高さは数式が収まるまで広がり、
    /// ベースラインは周りの文字 (半角・全角・太字) とそろう
    #[test]
    fn math_placeholder_width_height_and_baseline() {
        let ctx = egui::Context::default();
        let mut cache = MathCache::default();
        let formulas = [
            "x",
            r"x^2",
            r"\frac{a}{b}",
            r"\sum_{i=1}^n i",
            r"\int_0^1 \frac{x^2}{\sqrt{1+x}}\,dx",
            r"\begin{pmatrix} a & b \ c & d \end{pmatrix}",
            r"\ce{H2O}",
        ];
        for ppp in [1.0f32, 1.5] {
            ctx.set_pixels_per_point(ppp);
            ctx.set_fonts(crate::build_font_definitions());
            let _ = ctx.run(Default::default(), |_| {});
            let tol = 1.0 / ppp + 0.01;
            for (size, bold) in [(14.0f32, false), (14.0, true), (28.0, true)] {
                let normal_h = text_line_h(size);
                for tex in formulas {
                    // 前後が半角・全角の文字
                    for (pre, post) in [("x", "x"), ("あ", "い")] {
                        let inl = vec![t(pre), math_inl(tex), t(post)];
                        let (g, maths, _) = math_galley(&ctx, &mut cache, &inl, size, bold, f32::INFINITY);
                        assert_eq!(maths.len(), 1, "{tex}");
                        let ph = &maths[0];
                        assert_eq!(ph.idx, 1);
                        let row = &g.rows[0];
                        let a = math_anchors(&g, &maths, ppp)[0].expect("位置が見つかる");
                        // 幅: 次の文字の位置までが数式の幅
                        let next = row.glyphs[1 + MATH_PH_COUNT].pos.x;
                        assert!((next - a.x - ph.mbox.width).abs() <= 1.5, "{tex} 幅 {} vs {}", next - a.x, ph.mbox.width);
                        // 高さ: 数式 (ベースラインの上下) が行の中に収まる
                        assert!(a.y - ph.mbox.ascent >= row.rect.min.y - tol, "{tex} 上 {}", a.y - ph.mbox.ascent);
                        assert!(a.y + ph.mbox.descent <= row.rect.max.y + tol, "{tex} 下");
                        // 数式がなければ広がらない・ある程度高いなら広がる
                        assert!(row.rect.height() >= normal_h - tol);
                        if ph.mbox.ascent + ph.mbox.descent > normal_h * 1.2 {
                            assert!(row.rect.height() > normal_h, "{tex}: 高い数式で行が広がらない");
                        }
                        // ベースライン: 前の文字 (半角なら 'x'、全角なら 'あ' が同じ行の基準線) とそろう
                        let text_base = row.glyphs[0].pos.y;
                        let diff = (a.y - text_base).abs();
                        let lim = if pre == "x" { tol } else { tol + 1.5 };
                        assert!(diff <= lim, "{tex} size {size} bold {bold} ppp {ppp} pre {pre}: 数式 {} vs 文字 {}", a.y, text_base);
                    }
                }
            }
        }
    }

    /// 折り返しても、場所取りの文字は落ちず、途中で分かれない (数式が行より広いときを除く)。数式が行の幅を超えても壊れない
    #[test]
    fn math_placeholder_survives_wrapping() {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::build_font_definitions());
        let _ = ctx.run(Default::default(), |_| {});
        let mut cache = MathCache::default();
        let inl = vec![
            t("これは長い文章の途中に数式 "),
            math_inl(r"\frac{a+b}{c}"),
            t(" を入れる例で、続けて English words and "),
            math_inl(r"\sum_{k=1}^{n} k^2"),
            t(" と、さらに "),
            math_inl(r"x_i"),
            t("、"),
            math_inl(r"\int_0^\infty e^{-x^2}\,dx = \frac{\sqrt{\pi}}{2}"),
            t("で終わる。"),
        ];
        for max_w in [400.0f32, 200.0, 120.0, 60.0, 20.0] {
            let (g, maths, job) = math_galley(&ctx, &mut cache, &inl, 14.0, false, max_w);
            assert_eq!(cache.pending(), 0, "仮の寸法で折り返しを比較しない");
            assert_eq!(maths.len(), 4);
            // 文字は 1 つも落ちない
            let n: usize = g.rows.iter().map(|r| r.glyphs.len()).sum();
            assert_eq!(n, job.text.chars().count(), "max_w {max_w}");
            // 場所取りの文字は同じ行に並ぶ
            let mut starts = vec![0usize];
            for r in &g.rows {
                starts.push(starts.last().unwrap() + r.glyphs.len());
            }
            for ph in &maths {
                let row = starts.iter().rposition(|&s| s <= ph.idx).unwrap();
                // 行をまたぐのは、数式が行より広いときだけ (egui は、これ以上詰められない行を文字の間で折る)
                assert!(
                    ph.idx + MATH_PH_COUNT <= starts[row + 1] || ph.mbox.width > max_w,
                    "max_w {max_w}: 場所取りが行をまたぐ idx {}",
                    ph.idx
                );
            }
            // どの数式の場所も見つかり、行の高さに収まる
            let anchors = math_anchors(&g, &maths, 1.0);
            assert!(anchors.iter().all(|a| a.is_some()), "max_w {max_w}");
            // 幅が十分なら、行は幅に収まる (数式 1 つが行より広いときは、はみ出す)
            if max_w >= 400.0 {
                for r in &g.rows {
                    assert!(r.rect.width() <= max_w + 1.0, "max_w {max_w}: 行の幅 {}", r.rect.width());
                }
            }
        }
    }

    /// 数式のない行内は、これまでどおり (文字を上下の中央にそろえる指定も入れない)
    #[test]
    fn job_without_math_is_unchanged() {
        let inl = vec![t("abc")];
        let (job, _, _, maths) = build_job_math(&inl, Base { size: 14.0, color: Color32::WHITE, bold: false }, &test_theme(), None);
        assert!(maths.is_empty());
        assert!(job.sections.iter().all(|s| s.format.valign == TextFormat::default().valign));
        // 数式を組まないとき (env なし) は、元の書き方のまま文字で出す
        let inl = vec![t("a "), math_inl("x^2"), t(" "), Inline::Math { tex: "y".into(), display: true, style: Style::default() }];
        let (job, _, _, maths) = build_job_math(&inl, Base { size: 14.0, color: Color32::WHITE, bold: false }, &test_theme(), None);
        assert!(maths.is_empty());
        assert_eq!(job.text, "a $x^2$ $$y$$");
    }

    /// 解析できない数式は、元の書き方を赤い文字で出す。正しい数式の前後の文字のリンクの範囲はずれない
    #[test]
    fn regression_math_links_cover_rendered_and_invalid_formulas() {
        let ctx = egui::Context::default();
        let mut cache = MathCache::default();
        let base = Base { size: 14.0, color: Color32::WHITE, bold: false };
        for tex in ["E=mc^2", r"\frac{a}"] {
            let inl = [Inline::Math { tex: tex.into(), display: false, style: link_style("https://example.com") }];
            let rich = crate::markdown::rich::RichText::from_inlines(&inl);
            let (rj, (job, links, _, maths)) = cache.settled_frame(&ctx, |cache| {
                cache.exhaust_budgets();
                let rj = edit::rich_job(&ctx, Some(cache), &rich, base, &test_theme(), None);
                let mut env = MathEnv { ctx: &ctx, cache };
                (rj, build_job_math(&inl, base, &test_theme(), Some(&mut env)))
            });
            assert_eq!(maths.len(), usize::from(tex == "E=mc^2"));
            for (job, links) in [(rj.job, rj.links), (job, links)] {
                assert_eq!(links, vec![LinkSpan { start: 0, end: job.text.chars().count(), url: "https://example.com".into() }]);
            }
        }
    }

    #[test]
    fn invalid_math_is_red_text_and_links_keep_positions() {
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::build_font_definitions());
        let _ = ctx.run(Default::default(), |_| {});
        let mut cache = MathCache::default();
        let inl = vec![
            t("あ"),
            math_inl("x^2"),
            Inline::Text { text: "リンク".into(), style: link_style("u1") },
            math_inl(r"\frac{a}"),
            t("い"),
        ];
        let mut th = test_theme();
        th.err = Color32::RED;
        let (job, links, _, maths) = cache.settled_frame(&ctx, |cache| {
            cache.exhaust_budgets();
            let mut env = MathEnv { ctx: &ctx, cache };
            build_job_math(&inl, Base { size: 14.0, color: Color32::WHITE, bold: false }, &th, Some(&mut env))
        });
        // 場所取り (2 文字) + リンク + 赤い文字
        assert_eq!(maths.len(), 1);
        assert_eq!(job.text, format!("あ{}リンク{}い", "i".repeat(MATH_PH_COUNT), r"$\frac{a}$"));
        assert_eq!(links, vec![LinkSpan { start: 1 + MATH_PH_COUNT, end: 4 + MATH_PH_COUNT, url: "u1".into() }]);
        let err_sec = job.sections.iter().find(|s| s.format.color == Color32::RED).expect("赤い文字");
        assert_eq!(&job.text[err_sec.byte_range.clone()], r"$\frac{a}$");
    }

    fn math_doc_text() -> &'static str {
        "# 式 $a$\n\n文 $x^2$ と $\\frac{a}{b}$ と $\\frac{a}$ です。\n\n$$\\int_0^1 x\\,dx$$\n\n\
         | a | $b$ |\n|---|---|\n| $c$ | d |\n\n- 項 $e$\n\n$$\\frac{a}$$\n\n$$\\ce{H2O}$$\n"
    }

    fn math_frame(ctx: &egui::Context, doc: &MdDoc, events: Vec<egui::Event>) -> PreviewOutput {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600.0, 800.0))),
            events,
            ..Default::default()
        };
        let opts = ViewOpts { font_size: 14.0, base_dir: None, scroll_to: None, set_scroll_y: None, find: None };
        let mut out = None;
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| out = Some(show(ui, doc, &opts, egui::Id::new("t"))));
        });
        out.unwrap()
    }

    /// 見出し・段落・表・リスト・ブロックの数式 (解析できないものも) が描け、
    /// ブロックの数式は他のブロックと同じく位置が報告される
    #[test]
    fn math_blocks_and_inlines_render_and_report_positions() {
        let text = math_doc_text();
        let doc = crate::markdown::parse(text);
        let maths: Vec<&Block> = doc.blocks.iter().filter(|b| matches!(b.kind, BlockKind::Math { .. })).collect();
        assert_eq!(maths.len(), 3);
        for dark in [true, false] {
            let ctx = egui::Context::default();
            ctx.set_visuals(if dark { egui::Visuals::dark() } else { egui::Visuals::light() });
            ctx.set_fonts(crate::build_font_definitions());
            let o = settled_preview(&ctx, 4, || math_frame(&ctx, &doc, vec![]));
            for m in &maths {
                let p = o.block_pos.iter().find(|p| p.0 == m.src).unwrap_or_else(|| panic!("位置がない: {:?}", m.src));
                assert!(p.2 > p.1, "高さがある: {p:?}");
            }
            assert_eq!(o.block_pos.len(), doc.blocks.iter().filter(|b| !matches!(b.kind, BlockKind::List { .. })).count() + 1);
            // 数式はキャッシュに入り、フレームをまたいで持つ
            let shared = math_cache(&ctx);
            let n = shared.lock().unwrap().cache.len();
            assert!(n >= 8, "キャッシュの数 {n}");
            let again = math_frame(&ctx, &doc, vec![]);
            assert_eq!(again.block_pos.len(), o.block_pos.len());
            assert_eq!(shared.lock().unwrap().cache.len(), n, "同じ数式を毎フレーム組み直さない");
        }
    }

    /// ブロックの数式をダブルクリックすると、その原文の位置が報告される
    #[test]
    fn double_click_on_math_block_reports_source() {
        let text = "前の段落\n\n$$\\frac{a}{b}$$\n\n後の段落\n";
        let doc = crate::markdown::parse(text);
        let math_block = doc.blocks.iter().find(|b| matches!(b.kind, BlockKind::Math { .. })).unwrap().clone();
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::build_font_definitions());
        let o = settled_preview(&ctx, 4, || math_frame(&ctx, &doc, vec![]));
        let (_, top, bottom) = o.block_pos.iter().find(|p| p.0 == math_block.src).unwrap().clone();
        // スクロールの内容の上端は、パネルの余白のあと (画面の上端から 8 点)
        let pos = egui::pos2(300.0, 8.0 + (top + bottom) / 2.0);
        let btn = |pressed| egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() };
        let mut found = None;
        for events in [vec![egui::Event::PointerMoved(pos)], vec![btn(true)], vec![btn(false)], vec![btn(true)], vec![btn(false)], vec![]] {
            let o = math_frame(&ctx, &doc, events);
            if o.dblclick_src.is_some() {
                found = o.dblclick_src;
            }
        }
        assert_eq!(found, Some(math_block.src.start));
    }

    /// 見本の「数式」の節: ブロック・行内・表・見出し・リストの数式がそろい、
    /// 解析できないのは、わざと書いた 1 つだけ
    #[test]
    fn markdown_sample_math_section() {
        let sample = include_str!("../../samples/markdown_sample.md");
        let doc = crate::markdown::parse(sample);
        // 数式を集める: (tex, ブロックの数式か)
        fn walk_inl(inl: &[Inline], out: &mut Vec<(String, bool)>) {
            for i in inl {
                if let Inline::Math { tex, .. } = i {
                    out.push((tex.clone(), false));
                }
            }
        }
        fn walk(blocks: &[Block], out: &mut Vec<(String, bool)>, kinds: &mut Vec<&'static str>) {
            for b in blocks {
                match &b.kind {
                    BlockKind::Math { tex } => out.push((tex.clone(), true)),
                    BlockKind::Paragraph { inlines } => walk_inl(inlines, out),
                    BlockKind::Heading { inlines, .. } => {
                        if inlines.iter().any(|i| matches!(i, Inline::Math { .. })) {
                            kinds.push("heading");
                        }
                        walk_inl(inlines, out)
                    }
                    BlockKind::Table { head, rows, .. } => {
                        let cells = head.iter().chain(rows.iter().flatten());
                        for c in cells {
                            if c.iter().any(|i| matches!(i, Inline::Math { .. })) {
                                kinds.push("table");
                            }
                            walk_inl(c, out);
                        }
                    }
                    BlockKind::List { items, .. } => {
                        for it in items {
                            let before = out.len();
                            walk(&it.blocks, out, kinds);
                            if out.len() > before {
                                kinds.push("list");
                            }
                        }
                    }
                    BlockKind::Quote { blocks } => walk(blocks, out, kinds),
                    _ => {}
                }
            }
        }
        let (mut maths, mut kinds) = (Vec::new(), Vec::new());
        walk(&doc.blocks, &mut maths, &mut kinds);
        assert!(maths.iter().filter(|m| m.1).count() >= 7, "ブロックの数式が足りない");
        assert!(maths.iter().filter(|m| !m.1).count() >= 15, "行内の数式が足りない");
        for k in ["heading", "table", "list"] {
            assert!(kinds.contains(&k), "{k} の中の数式がない");
        }
        // 金額は数式にならない
        assert!(!maths.iter().any(|m| m.0.contains("10")), "金額が数式になっている");
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::build_font_definitions());
        let _ = ctx.run(Default::default(), |_| {});
        let bad: Vec<&str> = maths
            .iter()
            .filter(|(tex, block)| {
                let mode = if *block { MathMode::Display } else { MathMode::Inline };
                math::layout_math(tex, mode, Color32::WHITE).is_err()
            })
            .map(|m| m.0.as_str())
            .collect();
        assert_eq!(bad, vec![r"\frac{a}"], "解析できないのは、わざと書いた式だけのはず");
        // 数式の節の見出しがあり、リンク (#数式) から飛べる
        assert!(sample.contains("## 数式") && sample.contains("](#数式)"));
    }

    /// 編集できる段落・見出し (書式つきテキストから組む。数式の場所取りは 1 文字) の数式は、
    /// 読み取りだけの描き方 (場所取り 2 文字) と、同じ位置 (隣の文字と同じベースライン) に描かれる
    #[test]
    fn rich_paragraph_math_matches_read_only() {
        let src = ["Hx $E = mc^2$ 見出し", r"見出し $\frac{a}{b}$ Hx **太 $x^2$ 字**", "## 見出し $a$ Hx", "$y$ だけ"].join("\n\n") + "\n";
        let src = src.as_str();
        let doc = crate::markdown::parse(src);
        for ppp in PPPS {
            let paints = |editable: bool| {
                let ctx = real_ctx(ppp);
                let opts = ViewOpts { font_size: 14.0, base_dir: None, scroll_to: None, set_scroll_y: None, find: None };
                let ein = EditIn { text: src, editable, ..Default::default() };
                settled_preview(&ctx, 4, || {
                    MATH_PAINTS.with(|v| v.borrow_mut().clear());
                    let _ = ctx.run(
                        egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 3000.0))), ..Default::default() },
                        |ctx| {
                            egui::CentralPanel::default().show(ctx, |ui| {
                                let _ = show_edit(ui, &doc, &opts, &ein, egui::Id::new("t"));
                            });
                        },
                    );
                });
                assert_eq!(math_pending(&ctx), 0, "仮の寸法で比較しない");
                MATH_PAINTS.with(|v| v.borrow().clone())
            };
            let (old, new) = (paints(false), paints(true));
            assert_eq!(old.len(), 5, "数式の数 (ppp {ppp})");
            assert_eq!(old.len(), new.len(), "ppp {ppp}");
            for (o, n) in old.iter().zip(&new) {
                assert!((o.0.x - n.0.x).abs() < 0.01 && (o.0.y - n.0.y).abs() < 0.01, "ppp {ppp}: {o:?} と {n:?}");
                assert!((o.1 - n.1).abs() < 0.01, "ppp {ppp}: 描くベースライン {o:?} と {n:?}");
            }
        }
    }

    #[test]
    fn passive_empty_item_takes_a_line() {
        let ctx = egui::Context::default();
        let h = |src: &str| run(&ctx, &crate::markdown::parse(src), 2).pop().unwrap().content_h;
        let one = h("P\n\n- a\n");
        let empty = h("P\n\n- a\n- \n");
        let two = h("P\n\n- a\n- b\n");
        assert!((empty - two).abs() < 2.0, "空の項目も文字のある項目と同じ高さ: {one} {empty} {two}");
    }

    /// 読み取りの表示でも、段落・見出し・表のセル・コードブロックの一致が上から順に出る
    #[test]
    fn find_hits_read_only() {
        let doc = crate::markdown::parse("# 見出し abc\n\nAlpha abc Abc\n\n| h | abc |\n|---|---|\n| abc | x |\n\n```\nabc code\n```\n");
        let ctx = egui::Context::default();
        let f = |q: &str, cs: bool| ViewOpts {
            find: Some(PreviewFind { query: q.into(), case_sensitive: cs, current: None, scroll_to_current: false, paint: true, only_current: false }),
            ..ViewOpts { font_size: 14.0, base_dir: None, scroll_to: None, set_scroll_y: None, find: None }
        };
        let out = run_with(&ctx, &doc, 3, &f("abc", false)).pop().unwrap();
        assert_eq!(out.find_hits.len(), 6, "{:?}", out.find_hits);
        let tops: Vec<f32> = out.find_hits.iter().map(|x| x.top).collect();
        assert!(tops.windows(2).all(|w| w[0] <= w[1]), "{tops:?}");
        let out = run_with(&ctx, &doc, 3, &f("abc", true)).pop().unwrap();
        assert_eq!(out.find_hits.len(), 5);
        let out = run_with(&ctx, &doc, 3, &f("", false)).pop().unwrap();
        assert!(out.find_hits.is_empty());
    }

    fn flat(shapes: &[egui::epaint::ClippedShape]) -> Vec<egui::Shape> {
        fn go(s: &egui::Shape, out: &mut Vec<egui::Shape>) {
            match s {
                egui::Shape::Vec(v) => v.iter().for_each(|x| go(x, out)),
                other => out.push(other.clone()),
            }
        }
        let mut out = Vec::new();
        shapes.iter().for_each(|c| go(&c.shape, &mut out));
        out
    }

    /// 画面の大きさを決めて動かす。(出力, 最後のフレームの図形)
    fn run_screen(ctx: &egui::Context, doc: &MdDoc, frames: usize, opts: &ViewOpts, w: f32, h: f32) -> (PreviewOutput, Vec<egui::Shape>) {
        settled_preview(ctx, frames, || {
            let mut out = None;
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h))),
                ..Default::default()
            };
            let full = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    out = Some(show(ui, doc, opts, egui::Id::new("t")));
                });
            });
            (out.unwrap(), flat(&full.shapes))
        })
    }

    fn find_opts(q: &str, current: Option<(HitKey, std::ops::Range<usize>)>, scroll: bool) -> ViewOpts {
        ViewOpts {
            font_size: 14.0,
            base_dir: None,
            scroll_to: None,
            set_scroll_y: None,
            find: Some(PreviewFind { query: q.into(), case_sensitive: false, current, scroll_to_current: scroll, paint: true, only_current: false }),
        }
    }

    /// 保存件数を超えても、現在位置の前後と両端は連続している。
    #[test]
    fn find_page_keeps_neighbors_and_wraps_at_both_ends() {
        let cap = crate::search::MAX_STORED_MATCHES;
        let total = 3 * cap + 17;
        let anchor = 2 * cap + 9;
        let mut page = FindPage::default();
        let mut hits = Vec::new();
        for i in 0..total {
            let key = HitKey { start: i, idx: 0 };
            page.push(&mut hits, PreviewHit { key, range: 0..1, pos: 0..1, top: 0.0, bottom: 1.0 }, i == anchor);
        }
        page.finish(&mut hits);
        assert_eq!(hits.len(), cap);
        for (i, h) in hits.iter().enumerate() {
            assert_eq!(page.ordinal(i), h.key.start);
        }
        for i in [0, 1, anchor - 1, anchor, anchor + 1, total - 2, total - 1] {
            assert!(hits.binary_search_by_key(&i, |h| h.key.start).is_ok());
        }
    }

    #[test]
    fn find_page_long_row_has_distinct_initial_jumps() {
        let src = format!("~~~\n{}\n{}\n{}~~~\n", "a".repeat(120_000), "a".repeat(10_000), "x\n".repeat(40));
        let doc = crate::markdown::parse(&src);
        let ctx = egui::Context::default();
        let mut opts = find_opts("a", None, false);
        let (first, _) = run_screen(&ctx, &doc, 1, &opts, 480.0, 300.0);
        let row = &first.find_hits[0];
        opts.set_scroll_y = Some((row.top + row.bottom) * 0.5);
        let (out, _) = run_screen(&ctx, &doc, 2, &opts, 480.0, 300.0);
        let mut st = crate::PvFind { page: Some(out.find_page), hits: out.find_hits, scroll_y: out.scroll_y, ..Default::default() };
        assert!(row.top < st.scroll_y && st.scroll_y < row.bottom);
        assert!(!st.hits.iter().any(|h| h.pos.start == 119_999));
        assert_eq!(st.step(false), Some((130_000, 119_999)));
        assert_eq!(st.current.as_ref().unwrap().1, 119_999..120_000);
        assert!(st.needs_page(false));
        st.current = None;
        assert_eq!(st.step(true), Some((130_000, 0)));
    }

    #[test]
    fn find_page_follows_scroll_before_first_jump() {
        let line = "a".repeat(100) + "\n";
        let doc = crate::markdown::parse(&format!("~~~\n{}~~~\n", line.repeat(1300)));
        let ctx = egui::Context::default();
        let mut opts = find_opts("a", None, false);
        let (first, _) = run_screen(&ctx, &doc, 1, &opts, 480.0, 300.0);
        opts.set_scroll_y = Some(first.content_h * 0.85);
        let (out, _) = run_screen(&ctx, &doc, 2, &opts, 480.0, 300.0);
        let mut st = crate::PvFind { page: Some(out.find_page), hits: out.find_hits, scroll_y: out.scroll_y, ..Default::default() };
        let (total, i) = st.step(true).unwrap();
        assert_eq!(total, 130000);
        assert!(i > crate::search::MAX_STORED_MATCHES && i < total - 1000);
        assert_eq!(st.current.as_ref().unwrap().1.start, i + i / 100);
        assert_eq!(st.step(false), Some((total, i - 1)));
        let gap = st.hits.windows(2).position(|w| w[1].pos.start - w[0].pos.start > 2).unwrap();
        let before = &st.hits[gap];
        st.current = Some((before.key, before.pos.clone()));
        assert!(st.needs_page(true));
        assert!(!st.needs_page(false));
    }

    /// 一致が何万件あっても、背景の図形は見えている範囲の行だけ作る (一覧は全件)
    #[test]
    fn find_makes_shapes_only_for_visible_rows() {
        let mut src = String::from("```\n");
        for _ in 0..3000 {
            src.push_str("x line\n");
        }
        src.push_str("```\n");
        let doc = crate::markdown::parse(&src);
        let ctx = egui::Context::default();
        FIND_SHAPES.with(|c| c.set(0));
        let (out, _) = run_screen(&ctx, &doc, 1, &find_opts("x", None, false), 800.0, 600.0);
        assert_eq!(out.find_hits.len(), 3000);
        let n = FIND_SHAPES.with(|c| c.get());
        assert!(n > 0 && n < 100, "見えている行だけ: {n}");
        let tops: Vec<f32> = out.find_hits.iter().map(|h| h.top).collect();
        assert!(tops.windows(2).all(|w| w[0] < w[1]), "行ごとに下へ進む");
    }

    /// 場所取りの文字と連なった本文の一致が、場所取りの区間に食われない
    #[test]
    fn find_not_eaten_by_math_placeholder() {
        let doc = crate::markdown::parse("$x$iii\n");
        let ctx = egui::Context::default();
        let (out, _) = run_screen(&ctx, &doc, 3, &find_opts("iii", None, false), 800.0, 600.0);
        assert_eq!(out.find_hits.len(), 1, "{:?}", out.find_hits);
        assert_eq!(out.find_hits[0].range, 2..5);
    }

    /// コードの背景 → 検索の背景 → 文字の順 (表のセルのインラインコード)
    #[test]
    fn find_background_over_inline_code_background_in_table() {
        let doc = crate::markdown::parse("| h |\n|---|\n| `abc` |\n");
        let ctx = egui::Context::default();
        let (out, shapes) = run_screen(&ctx, &doc, 3, &find_opts("abc", None, false), 800.0, 600.0);
        assert_eq!(out.find_hits.len(), 1);
        let normal = crate::MATCH_BG;
        let code_bg = egui::Visuals::dark().code_bg_color;
        let fill = |c: egui::Color32| shapes.iter().position(|s| matches!(s, egui::Shape::Rect(r) if r.fill == c));
        let (Some(ic), Some(if_)) = (fill(code_bg), fill(normal)) else { panic!("図形が無い") };
        assert!(ic < if_, "コード背景 {ic} が検索の背景 {if_} より先");
    }

    /// 検索の一致は、文字を描いた後に透けない背景と、読める濃さの文字を上から重ねる (段落・表のセル)
    #[test]
    fn find_repaints_match_text_black() {
        let doc = crate::markdown::parse("x abc y\n\n| h |\n|---|\n| abc |\n");
        let ctx = egui::Context::default();
        let (out, shapes) = run_screen(&ctx, &doc, 3, &find_opts("abc", None, false), 800.0, 600.0);
        assert_eq!(out.find_hits.len(), 2);
        let black: Vec<usize> = shapes
            .iter()
            .enumerate()
            .filter(|(_, s)| matches!(s, egui::Shape::Text(t) if t.fallback_color == crate::MATCH_TEXT))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(black.len(), 2, "一致ごとに黒い文字");
        let last_plain = shapes.iter().rposition(|s| matches!(s, egui::Shape::Text(t) if t.fallback_color != crate::MATCH_TEXT)).unwrap();
        assert!(black.iter().all(|&i| i > last_plain), "本文を描いた後に重ねる");
        // 黒い文字の直前に、透けない背景
        assert!(black.iter().all(|&i| matches!(&shapes[i - 1], egui::Shape::Rect(r) if r.fill == crate::MATCH_BG)));
    }

    /// 斜体の細い文字 (四角の上側が右へずれる) も、一致なら上から描き直す
    #[test]
    fn find_repaints_italic_thin_glyphs() {
        let doc = crate::markdown::parse("*label* *l*\n");
        let ctx = egui::Context::default();
        let (out, shapes) = run_screen(&ctx, &doc, 3, &find_opts("l", None, false), 800.0, 600.0);
        assert_eq!(out.find_hits.len(), 3);
        let glyphs: usize = shapes
            .iter()
            .filter_map(|s| match s {
                egui::Shape::Text(t) if t.fallback_color == crate::MATCH_TEXT => Some(t),
                _ => None,
            })
            .flat_map(|t| t.galley.rows.iter())
            .map(|r| r.visuals.mesh.vertices.len() / 4)
            .sum();
        assert_eq!(glyphs, 3);
    }

    /// 読み取りの表と編集できる表で、同じセルの HitKey が同じになる
    #[test]
    fn find_key_same_in_read_and_edit_tables() {
        let src = "| h | abc |\n|---|---|\n| abc | x |\n";
        let doc = crate::markdown::parse(src);
        let ctx = egui::Context::default();
        let (out, _) = run_screen(&ctx, &doc, 3, &find_opts("abc", None, false), 800.0, 600.0);
        let read: Vec<HitKey> = out.find_hits.iter().map(|h| h.key).collect();
        assert_eq!(read.len(), 2);
        assert_ne!(read[0], read[1]);
        let mut keys = Vec::new();
        let ctx = egui::Context::default();
        let opts = find_opts("abc", None, false);
        for _ in 0..3 {
            let ein = EditIn { text: src, editable: true, autoformat: true, ..Default::default() };
            let full_out = {
                let mut o = None;
                let _ = ctx.run(egui::RawInput::default(), |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        o = Some(show_edit(ui, &doc, &opts, &ein, egui::Id::new("t")));
                    });
                });
                o.unwrap()
            };
            keys = full_out.find_hits.iter().map(|h| h.key).collect();
        }
        assert_eq!(keys, read);
    }

    /// 横スクロールで隠れたコードブロックの一致を、今の一致にすると見える
    #[test]
    fn find_scrolls_horizontally_to_current() {
        let long = "x".repeat(400);
        let doc = crate::markdown::parse(&format!("```\n{long} needle\n```\n"));
        let ctx = egui::Context::default();
        let (out, _) = run_screen(&ctx, &doc, 2, &find_opts("needle", None, false), 400.0, 300.0);
        let h = out.find_hits[0].clone();
        let opts = find_opts("needle", Some((h.key, h.pos.clone())), true);
        // 要求つきで動かす
        run_screen(&ctx, &doc, 1, &opts, 400.0, 300.0);
        for _ in 0..40 {
            run_screen(&ctx, &doc, 1, &ViewOpts { find: opts.find.clone().map(|f| PreviewFind { scroll_to_current: false, ..f }), ..opts.clone() }, 400.0, 300.0);
        }
        let (r, c) = FIND_CUR.with(|c| c.get()).unwrap();
        assert!(r.left() >= c.left() - 1.0 && r.right() <= c.right() + 1.0, "横に見える: {r:?} {c:?}");
    }

    /// 検索していないとき、見えていないセルの文字の位置は計算しない。検索中は全セルの一致を記録する
    #[test]
    fn table_skips_offscreen_cells_unless_finding() {
        let mut src = String::from("| h |\n|---|\n");
        for i in 0..200 {
            src.push_str(&format!("| c{i} |\n"));
        }
        let doc = crate::markdown::parse(&src);
        let ctx = egui::Context::default();
        let plain = ViewOpts { font_size: 14.0, base_dir: None, scroll_to: None, set_scroll_y: None, find: None };
        INK_CALLS.with(|c| c.set(0));
        run_screen(&ctx, &doc, 1, &plain, 800.0, 300.0);
        let n = INK_CALLS.with(|c| c.get());
        assert!(n < 60, "見えているセルだけ: {n}");
        INK_CALLS.with(|c| c.set(0));
        let (out, _) = run_screen(&ctx, &doc, 1, &find_opts("c", None, false), 800.0, 300.0);
        assert!(INK_CALLS.with(|c| c.get()) >= 201, "検索中は全セル");
        assert_eq!(out.find_hits.len(), 200);
    }

    /// 画像の後ろの一致は、読み取りと編集できる描画で同じ位置 (`pos`) になる
    #[test]
    fn find_pos_same_after_image_in_read_and_edit() {
        let src = "| ![alt](none.png) needle |\n|---|\n| x |\n\n![a](none.png) needle [^1]\n\n[^1]: n\n";
        let doc = crate::markdown::parse(src);
        let opts = find_opts("needle", None, false);
        let ctx = egui::Context::default();
        let (read, _) = run_screen(&ctx, &doc, 3, &opts, 800.0, 600.0);
        let ctx2 = egui::Context::default();
        let mut edit_hits = Vec::new();
        for _ in 0..3 {
            let ein = EditIn { text: src, editable: true, autoformat: true, ..Default::default() };
            let mut o = None;
            let _ = ctx2.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    o = Some(show_edit(ui, &doc, &opts, &ein, egui::Id::new("t")));
                });
            });
            edit_hits = o.unwrap().find_hits;
        }
        assert_eq!(read.find_hits.len(), 2, "{:?}", read.find_hits);
        let k = |v: &[PreviewHit]| v.iter().map(|h| (h.key, h.pos.clone())).collect::<Vec<_>>();
        assert_eq!(k(&read.find_hits), k(&edit_hits));
        // 組んだ文字列の位置 (range) は、描き方で違ってよい
        assert_eq!(read.find_hits[0].pos, 1..7, "画像を数えない");
    }

    /// 文字位置の範囲 → バイト位置の範囲 (1 回の走査) は、`char_to_byte` と同じ結果になる
    #[test]
    fn char_ranges_to_bytes_matches_char_to_byte() {
        let text = "aあbい𝒳c漢dd";
        let n = text.chars().count();
        let ranges = vec![(0, 1), (1, 3), (3, 4), (5, 7), (7, n)];
        let want: Vec<(usize, usize)> =
            ranges.iter().map(|&(a, b)| (crate::search::char_to_byte(text, a), crate::search::char_to_byte(text, b))).collect();
        assert_eq!(char_ranges_to_bytes(text, ranges).collect::<Vec<_>>(), want);
        assert_eq!(char_ranges_to_bytes(text, [(n, n)]).collect::<Vec<_>>(), vec![(text.len(), text.len())]);
        assert!(char_ranges_to_bytes(text, []).next().is_none());
    }

    /// 数式と本文を交互に並べた長い段落でも一致を出せる
    #[test]
    fn find_in_long_paragraph_with_many_maths() {
        let mut src = String::new();
        for _ in 0..300 {
            src.push_str("$x$ ab ");
        }
        let doc = crate::markdown::parse(&src);
        let ctx = egui::Context::default();
        let (out, _) = run_screen(&ctx, &doc, 3, &find_opts("ab", None, false), 800.0, 600.0);
        assert_eq!(out.find_hits.len(), 300);
        assert_eq!(out.find_hits[1].pos.start - out.find_hits[0].pos.start, 4, "本文だけの位置: 数式は数えない");
    }

    /// 読み込める画像が段落の途中にあっても、読み取りと編集できる描画で一致の (key, pos) が同じになる
    #[test]
    fn find_key_same_around_loaded_image() {
        let dir = std::env::temp_dir().join(format!("rs_editor_find_img_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("a.svg"),
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="20"><rect width="40" height="20" fill="red"/></svg>"#,
        )
        .unwrap();
        let src = "前 needle ![図](a.svg) needle 後\n";
        let doc = crate::markdown::parse(src);
        let mut opts = find_opts("needle", None, false);
        opts.base_dir = Some(dir.clone());
        let run = |editable: bool| {
            let ctx = egui::Context::default();
            egui_extras::install_image_loaders(&ctx);
            let mut last = None;
            for _ in 0..8 {
                let raw = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(500.0, 600.0))),
                    max_texture_side: Some(16384),
                    ..Default::default()
                };
                let ein = EditIn { text: src, editable, autoformat: true, ..Default::default() };
                let mut out = None;
                let _ = ctx.run(raw, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| out = Some(show_edit(ui, &doc, &opts, &ein, egui::Id::new("t"))));
                });
                last = out;
                std::thread::sleep(std::time::Duration::from_millis(40));
            }
            last.unwrap()
        };
        let read = run(false);
        let edit = run(true);
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(read.image_rects.len(), 1, "画像として描かれていない");
        let k = |v: &[PreviewHit]| v.iter().map(|h| (h.key, h.pos.clone())).collect::<Vec<_>>();
        assert_eq!(read.find_hits.len(), 2, "{:?}", read.find_hits);
        assert_eq!(k(&read.find_hits), k(&edit.find_hits));
    }

    /// `ATOM_CHAR` は検索の対象にならず、本文の位置にも数えない
    #[test]
    fn atom_char_is_not_counted_in_body_pos() {
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |_| {});
        let galley = ctx.fonts(|f| {
            f.layout("A\u{FFFC}B".into(), FontId::new(14.0, FontFamily::Proportional), Color32::WHITE, f32::INFINITY)
        });
        let (hits, body, capped) = galley_matches(&galley, &crate::search::Matcher::new("B", false), [], 10);
        assert_eq!(body, 2);
        assert!(!capped);
        assert_eq!(hits, vec![(2..3, 1..2)]);
        let overlapping = galley_matches(&galley, &crate::search::Matcher::new("B", false), [(0, 2)], 10);
        assert_eq!(overlapping, (vec![(2..3, 0..1)], 1, false));
    }

    /// `galley_matches` は上限を超える一致を保存せず、続きがあることを返す
    #[test]
    fn galley_matches_counts_skipped_multibyte_ranges() {
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |_| {});
        let g = ctx.fonts(|f| f.layout("あxいxうx".into(), FontId::proportional(14.0), Color32::WHITE, f32::INFINITY));
        let m = crate::search::Matcher::new("X", false);
        let (hits, body, capped) = galley_matches(&g, &m, [(0, 1), (2, 3), (4, 5)], 2);
        assert_eq!(hits, vec![(1..2, 0..1), (3..4, 1..2)]);
        assert_eq!(body, 3);
        assert!(capped);
        assert!(galley_matches(&g, &m, [], 0).2);
    }

    #[test]
    fn galley_matches_stops_at_limit() {
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |_| {});
        let galley = ctx.fonts(|f| {
            f.layout("aaaaaaaaaa".into(), FontId::new(14.0, FontFamily::Proportional), Color32::WHITE, f32::INFINITY)
        });
        let (hits, body, capped) = galley_matches(&galley, &crate::search::Matcher::new("a", false), [], 3);
        assert_eq!(hits.len(), 3);
        assert_eq!(hits.iter().map(|(r, _)| r.clone()).collect::<Vec<_>>(), vec![0..1, 1..2, 2..3]);
        assert_eq!(body, 10);
        assert!(capped);
        let (hits, _, capped) = galley_matches(&galley, &crate::search::Matcher::new("a", false), [], 10);
        assert_eq!(hits.len(), 10);
        assert!(!capped);
    }
}
