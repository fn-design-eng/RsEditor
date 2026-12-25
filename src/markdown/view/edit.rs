//! プレビューでの段落・見出し・リスト・引用・コードブロックの Word 風の直接編集 (dev8〜)。
//!
//! - 段落・見出しは `RichText` から `LayoutJob` を作って描く (`rich_job`)。読み取りの表示と編集欄 (`TextEdit`) で
//!   同じ関数を使うので、編集に切り替えても文字の位置は動かない
//! - 編集中のブロックは `Active` (ctx の一時データ) に持つ。ブロックは原文の開始位置で覚える
//! - 編集した結果は、そのブロックの原文だけを書き直した全文 (`EditCommit`) として返す。反映・Undo は呼び出し側 (main.rs)
//! - Markdown では空の段落を持てないので、まだ原文にない空の段落は `Anchor::New` (挿入位置) で覚える
//! - dev11: 引用・リストの項目の中の段落、コードブロックも編集できる。編集できるブロック (葉) は、
//!   文書の順に平らに並べて持つ (`blockops::collect_leaves`)。リストの項目・引用の構造を変える操作は、
//!   その時点の原文を解析し直して `blockops` の関数で書き換え、書き換えた原文から編集の状態を作り直す

use super::*;
use crate::markdown::paste::{self, Action as PasteAction, Destination};
use crate::markdown::blockops::{self as ops, Caret, Landing, Leaf, LeafKind};
use crate::markdown::tableops::{self, TableCmd};
use crate::markdown::rich::{
    self, Atom, Attr, Conventions, RichStyle, RichText, ATOM_CHAR,
};
use egui::text::CCursor;
use egui::text_selection::CCursorRange;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

mod msel;
pub use msel::BlocksCopy;
use msel::{Dir, Hit, MPos, MReq, MSel, Pending};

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
    /// 箇条書きの項目にする (すでに箇条書きなら普通の段落に戻す。番号付き・タスクなら箇条書きに替える)
    Bullet,
    /// 番号付きリストの項目にする (同上)
    Numbered,
    /// タスク (チェックボックスつきの項目) にする・外す
    Task,
    /// 引用にする (引用の中なら普通の段落に戻す)
    Quote,
    /// コードブロックにする (コードブロックなら普通の段落に戻す)
    CodeBlock,
    /// 水平線 (`---`) を、いまのブロックの後ろに入れる
    Rule,
    /// 表の行・列の追加と削除、列の寄せ (表のセルを編集しているとき)
    Table(TableCmd),
    /// 新しい表 (`rows` は見出しの行を含む行の数) を、いまのブロックの後ろに入れる
    InsertTable { rows: usize, cols: usize },
    /// 脚注を作る (カーソルの位置に参照を入れ、文書の最後に本文を足して、本文の編集に移る)
    Footnote,
}

#[cfg(test)]
thread_local! {
    /// 次の書き戻しを断る (テスト用。断ったときに編集欄と選択が戻ることの確認)
    #[cfg(test)]
    static REJECT_NEXT_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

thread_local! {
    /// 編集できる表で、セルの文字の位置を計算した回数 (テスト用。見えていないセルを飛ばすことの確認)
    static TABLE_POS_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// 表のセルの範囲のコピー。クリップボードに 3 つの形で入れる
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableCopy {
    /// タブ区切りの文字 (書式なし。メモ帳など)
    pub tsv: String,
    /// HTML の表 (Excel・Word など)
    pub html: String,
    /// Markdown の表 (RsEditor への貼り付け。書式を保つ)
    pub md: String,
}

/// 本文を書き換える操作の種類 (Undo の履歴のまとめ方)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitKind {
    /// 続けて打った文字 (履歴では 1 つにまとめる)
    Typing,
    /// 区切りとして履歴に残す (分割・結合・書式・見出しの段階の変更など)
    Point,
    /// 履歴を 1 つ戻すのと同じ書き換え (記法の自動変換の取り消し)。履歴で戻せるなら履歴で戻す
    Revert,
    /// 履歴を 1 つ進めるのと同じ書き換え (その取り消しのやり直し)。履歴で進められるなら履歴で進める
    Redo,
}

/// 書き換えた全文
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditCommit {
    /// 新しい全文
    pub text: String,
    pub kind: CommitKind,
    /// 書き換えたブロックの原文の開始位置 (バイト)
    pub at: usize,
    /// 書き換えの前に、履歴の区切りとして残す全文 (記法の自動変換の、変える前の文字のままの段落)
    pub pre: Option<String>,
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
    /// リストの項目のとき、番号付きか (`Some(true)`)・箇条書きか (`Some(false)`)
    pub list: Option<bool>,
    /// タスク (チェックボックスつきの項目) か
    pub task: bool,
    /// 引用の中か
    pub quote: bool,
    /// コードブロックを編集中か (このとき書式の指示は使えない)
    pub code_block: bool,
    /// 表のセルを編集中か
    pub cell: bool,
    /// 表の見出しの行のセルか (行を上に入れる・行を消すは使えない)
    pub cell_head: bool,
    /// 表の列の数
    pub table_cols: usize,
    /// 表のセルの範囲を選んでいるとき、範囲の列の数 (選んでいなければ 1)
    pub sel_cols: usize,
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
    pub(crate) paste: Option<&'a paste::Content>,
    /// 行頭に打った記法 (`# `・`- `・`1. `・`> `、Enter での ``` と `---`) をすぐブロックに変える
    pub autoformat: bool,
    /// 編集欄へのフォーカスの指示 (ソースの欄を出していないとき)。何も編集していない空の文書なら、
    /// 最初の空の段落を作って入る (新しいタブをプレビューだけで開いたとき、すぐ打てるように)
    pub focus: bool,
}

/// 編集中のブロックの場所
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Anchor {
    /// 原文にある葉 (段落・見出し・コードブロック。開始位置。バイト)
    Block(usize),
    /// 本文のない項目 (項目の開始位置。バイト)
    Empty(usize),
    /// まだ原文にない最上位の空の段落 (挿入する位置。バイト)
    New(usize),
    /// まだ原文にない、入れ物 (引用・項目) の中の空の段落。`pos` は挿入する位置、`after` は直前のブロックの開始位置
    NewIn { pos: usize, after: usize },
}

/// 画像の代替テキスト・パスを変える小窓の状態
#[derive(Clone, Debug)]
struct ImgPopup {
    /// 画像の位置 (書式つきテキストでの文字の位置)
    at: usize,
    alt: String,
    url: String,
    first: bool,
}

/// リンクの URL を入れる小窓の状態
#[derive(Clone, Debug)]
struct LinkPopup {
    url: String,
    /// 開いたときのリンク先 (変えずに OK なら何もしない)
    orig: String,
    /// 対象の範囲 (文字)
    range: (usize, usize),
    first: bool,
}

/// 原文から外した空の項目 (行頭から印・チェックボックスまでの文字列と、印の種類)
#[derive(Clone)]
struct Ghost {
    head: String,
    /// 外した行に改行があったか (最後の行を外したとき、戻すときに改行を付けるか)
    eol: bool,
    ordered: bool,
    num: u64,
    task: bool,
}

/// コードブロックを編集しているときの状態
#[derive(Clone)]
struct CodeAct {
    /// 言語の欄の内容 (開きのフェンスの情報文字列)
    lang: String,
    /// 原文に書いた (読んだ) 情報文字列
    lang_synced: String,
    /// 原文に書いた (読んだ) 中身
    synced: String,
}

/// 表を切り取った直後の空の段落でだけ、同じ原文を同じ場所へ戻せるようにする。
#[derive(Clone)]
struct TableCut {
    pos: usize,
    table: usize,
    raw: Arc<str>,
}

/// 編集中の状態 (`Context` の一時データに持つ)
#[derive(Clone)]
struct Active {
    anchor: Anchor,
    table_cut: Option<TableCut>,
    /// 見出しの段階 (段落なら `None`)
    level: Option<u8>,
    rich: RichText,
    /// `TextEdit` の中身。変換中は `rich.text` と食い違う (未確定文字列が入る)。コードブロックでは中身そのもの
    buf: String,
    conv: Conventions,
    /// 入れ物 (引用・項目) の 2 行目以降の行頭に付ける接頭辞 (最上位は空)
    prefix: String,
    /// コードブロックのとき
    code: Option<CodeAct>,
    /// 原文から外した空の項目 (空の項目の行が前の段落の続きとして読まれてしまうとき、行を外して覚えておく)
    ghost: Option<Ghost>,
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
    /// 画像の代替テキスト・パスを変える小窓
    img_popup: Option<ImgPopup>,
    /// 画像の上でボタンを押した (書式つきテキストでの位置)。離すまで、画像の上にいればその画像を選ぶ
    img_press: Option<usize>,
    /// ポインターの下の画像 (書式つきテキストでの位置。右クリックのメニュー用)
    img_hover: Option<usize>,
    /// 読み取りの表示の上でボタンを押して編集に入ったとき、押した位置 (文字)。
    /// ボタンを離すまで、押した位置からポインターの位置までを選択する (押したままのドラッグで選べるように)
    drag_anchor: Option<usize>,
    /// 表のセルを編集しているとき、その場所
    cell: Option<CellAt>,
    /// 表のセルの範囲の選択 (2 つ以上のセルを選んでいるときだけ)
    tsel: Option<TSel>,
    /// カーソルが見えるようにスクロールする (編集欄のカーソルの位置が分かるフレームまで持ち越す)
    show_caret: bool,
    /// 最後に描いた編集欄の場所 (変わったら、カーソルが見えるようにスクロールする)
    shown_anchor: Option<Anchor>,
    /// 編集に入ったら続けて行うこと (複数の段落の選択を消したあとの打ち込み・Enter)
    pending: Option<Pending>,
    /// 記法をブロックに変えた直後: Ctrl+Z で、打った文字のままの段落に戻す
    auto_undo: Option<AutoUndo>,
    /// 記法の自動変換を Ctrl+Z で戻した直後の Ctrl+Y で、変えた後の状態にやり直すための記録
    auto_redo: Option<AutoRedo>,
    /// まだ原文にない空の段落を、引用として作る (行頭の `> ` を変えたとき。最初の文字で `> ` を付けて書く)
    quote_new: bool,
    /// このフレームの入力を受ける前の選択 (文字。(選択の反対側, カーソル))。書き戻しを断ったとき、これに戻す
    prev_sel: Option<(usize, usize)>,
}

/// 記法をブロックに変える前の状態
#[derive(Clone, Debug)]
struct AutoUndo {
    /// 変える前の全文 (打った記法を文字のまま書いた段落)
    before: String,
    /// 変えた後の全文 (これと違えば、もう戻さない)
    after: String,
    /// 段落の開始位置とカーソルの位置 (変える前の全文で)
    start: usize,
    caret: usize,
}

/// 記法の自動変換を戻した後の、やり直しの記録
#[derive(Clone, Debug)]
struct AutoRedo {
    /// 戻した後の全文 (これと違えば、もうやり直さない)
    before: String,
    /// 変えた後の全文と、編集を続ける場所・見出しの段階・引用として作るか
    after: String,
    landing: Landing,
    level: Option<u8>,
    quote_new: bool,
    undo: AutoUndo,
}

/// 表のセルの場所 (`table` は表の開始位置。`row` は見出しの行が 0)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CellAt {
    pub table: usize,
    pub row: usize,
    pub col: usize,
}

/// 表のセルの範囲の選択。`anchor` は選び始めのセル (編集中のセル)、`focus` は反対の角 ((行, 列))
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TSel {
    /// 表の開始位置
    pub table: usize,
    pub anchor: (usize, usize),
    pub focus: (usize, usize),
}

impl TSel {
    fn at(table: usize, anchor: (usize, usize), focus: (usize, usize)) -> Option<TSel> {
        (anchor != focus).then_some(TSel { table, anchor, focus })
    }
    /// 範囲の行 (上, 下)
    fn rows(&self) -> (usize, usize) {
        (self.anchor.0.min(self.focus.0), self.anchor.0.max(self.focus.0))
    }
    /// 範囲の列 (左, 右)
    fn cols(&self) -> (usize, usize) {
        (self.anchor.1.min(self.focus.1), self.anchor.1.max(self.focus.1))
    }
    fn contains(&self, r: usize, c: usize) -> bool {
        let ((r0, r1), (c0, c1)) = (self.rows(), self.cols());
        (r0..=r1).contains(&r) && (c0..=c1).contains(&c)
    }
}

fn leaf_block<'a>(blocks: &'a [Block], leaf: &Leaf) -> Option<&'a Block> {
    match cell_of(leaf.kind) {
        Some(c) => tableops::cell_block(tableops::find_table(blocks, c.table)?, c.row, c.col),
        None => ops::find_block(blocks, leaf.src.start),
    }
}

fn cell_of(kind: LeafKind) -> Option<CellAt> {
    match kind {
        LeafKind::Cell { table, row, col } => Some(CellAt { table, row, col }),
        _ => None,
    }
}

/// フレームの最後に行う状態の切り替え
enum Trans {
    /// 葉 (`idx` は葉の番号) の編集に入る。コードブロックでは `Caret::Index` は中身の文字の位置
    Activate { idx: usize, caret: Caret },
    /// 読み取りの表示の上でボタンを押した: その位置で編集に入り、離すまでドラッグで選択する
    Press { idx: usize, at: usize },
    Deactivate,
    /// 文書の最後 (バイト位置) に空の段落を作って編集する
    Phantom(usize),
    /// 表のセル (`idx` は葉の番号。範囲の `anchor` のセル) の編集に入り、セルの範囲を選ぶ
    Select { idx: usize, sel: TSel },
    /// 水平線・数式・HTML (開始位置) を選ぶ
    Obj(usize),
    /// 水平線・数式・HTML (開始位置) を消す
    DeleteObj(usize),
    /// 葉 (`idx`) の右クリックのメニューで選んだ操作
    Menu { idx: usize, cmd: MenuCmd },
    /// 葉 (`idx`) の編集に入り、画像 (書式つきテキストでの位置 `at`) を選ぶ
    SelImg { idx: usize, at: usize },
}

/// 段落・見出し・コードブロックの右クリックのメニューの操作
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MenuCmd {
    Format(FormatCmd),
    Delete,
    /// 画像 (書式つきテキストでの位置) の代替テキスト・パスを変える
    ImgEdit(usize),
    ImgCopy(usize),
    ImgDelete(usize),
    /// 脚注 (本文と、すべての参照) を消す
    DeleteFootnote,
}

/// 編集中の段落の画像: クリックで選ぶ (押したまま画像の上にいる間は、その画像を選んだままにする)、選んだ画像に枠を描く
fn image_select(ctx: &egui::Context, ui: &egui::Ui, te_id: egui::Id, st: &mut Active, imgs: &[(usize, egui::Rect)]) {
    let (pressed, down, ptr, mods) = ctx.input(|i| (i.pointer.primary_pressed(), i.pointer.primary_down(), i.pointer.interact_pos(), i.modifiers));
    st.img_hover = img_under(imgs, &st.buf, ptr);
    if imgs.is_empty() {
        st.img_press = None;
        return;
    }
    if pressed && !mods.shift && !mods.command {
        st.img_press = st.img_hover;
    }
    if let Some(k) = st.img_press {
        let rect = imgs.iter().find(|&&(i, _)| buf_to_rich_idx(&st.buf, i) == k).map(|&(_, r)| r);
        let on = ptr.is_some_and(|p| rect.is_some_and(|r| r.contains(p)));
        if down && !on {
            // 画像の外へ動かした: 普通の文字の選択に任せる
            st.img_press = None;
        } else {
            let a = rich_to_buf_idx(&st.rich.text, k);
            set_cursor(ctx, te_id, CCursorRange::two(CCursor::new(a), CCursor::new(a + MATH_PH_COUNT)));
            if !down {
                st.img_press = None;
            }
        }
    }
    // 選択の中の画像に色を重ね、画像 1 つだけを選んでいるときは枠を描く
    let sel = TextEditState::load(ctx, te_id).and_then(|s| s.cursor.char_range()).map(|r| {
        let (a, b) = (r.primary.index.min(r.secondary.index), r.primary.index.max(r.secondary.index));
        (a, b)
    });
    let v = &ui.visuals().selection;
    for &(i, r) in imgs {
        let pressed_here = st.img_press == Some(buf_to_rich_idx(&st.buf, i));
        let (inside, only) = match sel {
            Some((a, b)) => (a <= i && i + MATH_PH_COUNT <= b, a == i && b == i + MATH_PH_COUNT),
            None => (false, false),
        };
        if inside || pressed_here {
            ui.painter().rect_filled(r, 0.0, v.bg_fill.gamma_multiply(0.35));
        }
        if only || pressed_here {
            ui.painter().rect_stroke(r.expand(1.0), 2.0, egui::Stroke::new(2.0, v.stroke.color));
        }
    }
}

/// ポインターの下の画像の、書式つきテキストでの位置
fn img_under(imgs: &[(usize, egui::Rect)], buf: &str, ptr: Option<egui::Pos2>) -> Option<usize> {
    let p = ptr?;
    imgs.iter().find(|(_, r)| r.contains(p)).map(|&(i, _)| buf_to_rich_idx(buf, i))
}

/// `resp` に葉 `li` の右クリックのメニューを付ける
fn menu_on(cx: &mut Cx, resp: &egui::Response, li: usize, img_at: Option<usize>) {
    let Some(leaf) = cx.ed.as_ref().filter(|e| e.can_edit()).and_then(|e| e.leaves.get(li).cloned()) else { return };
    // 右クリックした所の画像を、メニューを開いている間 覚えておく
    let key = resp.id.with("md_menu_img");
    if resp.secondary_clicked() {
        resp.ctx.data_mut(|d| d.insert_temp::<Option<usize>>(key, img_at));
    }
    let img = resp.ctx.data(|d| d.get_temp::<Option<usize>>(key)).flatten();
    let mut pick = None;
    resp.context_menu(|ui| pick = block_menu(ui, &leaf, img));
    if let (Some(cmd), Some(ed)) = (pick, cx.ed.as_mut()) {
        ed.trans = Some(Trans::Menu { idx: li, cmd });
    }
}

/// 段落・見出し・コードブロックの右クリックのメニュー (種類を変える・水平線を入れる・消す)
fn block_menu(ui: &mut egui::Ui, l: &Leaf, img: Option<usize>) -> Option<MenuCmd> {
    let mut out = None;
    let mut item = |ui: &mut egui::Ui, label: &str, on: bool, cmd: MenuCmd| {
        if ui.add(egui::Button::new(label).selected(on)).clicked() {
            out = Some(cmd);
            ui.close_menu();
        }
    };
    let f = MenuCmd::Format;
    if l.footnote.is_some() {
        if let Some(k) = img {
            item(ui, "代替テキスト・パスを変更…", false, MenuCmd::ImgEdit(k));
            item(ui, "画像を削除", false, MenuCmd::ImgDelete(k));
            ui.separator();
        }
        item(ui, "脚注を削除", false, MenuCmd::DeleteFootnote);
        return out;
    }
    if let Some(k) = img {
        item(ui, "代替テキスト・パスを変更…", false, MenuCmd::ImgEdit(k));
        item(ui, "画像をコピー", false, MenuCmd::ImgCopy(k));
        item(ui, "画像を削除", false, MenuCmd::ImgDelete(k));
        ui.separator();
    }
    if l.kind == LeafKind::Code {
        item(ui, "段落に戻す", false, f(FormatCmd::CodeBlock));
        ui.separator();
        item(ui, "下に水平線を入れる", false, f(FormatCmd::Rule));
        ui.separator();
        item(ui, "コードブロックを削除", false, MenuCmd::Delete);
        return out;
    }
    let level = match l.kind {
        LeafKind::Heading(n) => n,
        _ => 0,
    };
    let list = l.item.as_ref().filter(|_| l.blk_idx == 0);
    item(ui, "本文", level == 0, f(FormatCmd::Heading(0)));
    ui.menu_button("見出し", |ui| {
        for n in 1..=6u8 {
            item(ui, &format!("見出し {n}"), level == n, f(FormatCmd::Heading(n)));
        }
    });
    ui.separator();
    item(ui, "箇条書き", list.is_some_and(|c| !c.ordered && c.task.is_none()), f(FormatCmd::Bullet));
    item(ui, "番号付きリスト", list.is_some_and(|c| c.ordered), f(FormatCmd::Numbered));
    item(ui, "タスク", list.is_some_and(|c| c.task.is_some()), f(FormatCmd::Task));
    item(ui, "引用", l.quote.is_some(), f(FormatCmd::Quote));
    if level == 0 {
        item(ui, "コードブロック", false, f(FormatCmd::CodeBlock));
    }
    ui.separator();
    item(ui, "下に水平線を入れる", false, f(FormatCmd::Rule));
    ui.separator();
    item(ui, if level == 0 { "段落を削除" } else { "見出しを削除" }, false, MenuCmd::Delete);
    out
}

/// 描画中の編集の状態 (`Cx` が持つ)
pub(super) struct EdRt<'a> {
    input: &'a EditIn<'a>,
    paste: Option<PasteAction>,
    blocks: &'a [Block],
    base_dir: Option<std::path::PathBuf>,
    /// 編集できる葉 (文書の順)
    leaves: Vec<Leaf>,
    /// 開始位置 → 編集できる葉の番号
    by_start: HashMap<usize, usize>,
    key: egui::Id,
    te_id: egui::Id,
    st: Option<Active>,
    /// 編集中の葉の番号 (原文にある葉のとき)
    active_leaf: Option<usize>,
    /// 最上位の、まだ原文にない空の段落を、この番号の最上位ブロックの前に描く
    phantom_idx: Option<usize>,
    /// リストの項目の境目に空の段落を描く: (最上位のリストの番号, 項目の番号)
    phantom_split: Option<(usize, usize)>,
    /// 入れ物の中の空の段落を、この開始位置のブロックの後ろに描く
    phantom_in: Option<usize>,
    /// このフレームで書き換えた全文 (複数回書き換えても、続きから)
    work_text: Option<String>,
    /// このフレームの書き換えの前に、履歴の区切りとして残す全文
    pre_text: Option<String>,
    commit_kind: Option<CommitKind>,
    commit_at: usize,
    /// 編集できるブロックの画面上の範囲 (これ以外のクリックで編集をやめる)
    rects: Vec<egui::Rect>,
    trans: Option<Trans>,
    undo_req: Option<UndoReq>,
    info: Option<EditInfo>,
    /// 最後のブロックの下端 (画面上)
    content_bottom: f32,
    /// 編集中の欄のカーソルの位置 (画面上)
    caret_rect: Option<egui::Rect>,
    /// このフレームで編集に入った・打った・カーソルを動かした (カーソルが見えるようにスクロールする)
    caret_follow: bool,
    /// 最上位のブロックの画面上の上端と下端 (番号, 上, 下)
    tops: Vec<(usize, f32, f32)>,
    /// 選んでいる水平線・数式・HTML (開始位置)
    obj_sel: Option<usize>,
    /// 表のセルの範囲のコピー
    copy: Option<TableCopy>,
    /// 複数の段落の選択 (選んでいる間は、どの段落も編集欄にしない)
    msel: Option<MSel>,
    /// 描いた段落・見出しの場所 (このフレーム)
    hits: Vec<Hit>,
    /// 編集中の段落から、複数の段落の選択を始める頼み
    msel_req: Option<MReq>,
    /// 段落 (の一部・複数) のコピー
    copy_blocks: Option<BlocksCopy>,
    /// 利用者に知らせること (書き戻しを断ったときの理由)
    notice: Option<String>,
}

// ---------------------------------------------------------------------------
// ブロック ⇔ 書式つきテキスト
// ---------------------------------------------------------------------------

/// 段落・見出しで、プレビューの編集の対象にできるか。
/// 読み込める画像を含む段落は、画像を表示するため編集の対象にしない (dev13 で対応する)
fn eligible(b: &Block, _base_dir: Option<&std::path::Path>) -> bool {
    // 画像を含む段落も、画像を 1 文字として編集する (dev30)
    matches!(b.kind, BlockKind::Paragraph { .. } | BlockKind::Heading { .. })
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

/// コードブロックの中身 (解析結果) を、編集欄の文字列にする (改行は LF、最後の改行は除く)
pub(super) fn code_buf(t: &str) -> String {
    let t = t.replace("\r\n", "\n");
    t.strip_suffix('\n').unwrap_or(&t).to_string()
}

fn resolve_caret(caret: Caret, n: usize) -> usize {
    match caret {
        Caret::Index(i) => i.min(n),
        Caret::Start => 0,
        Caret::End => n,
    }
}

impl Active {
    /// 何も入っていない状態 (書き換える項目だけ設定して使う)
    fn blank(anchor: Anchor) -> Active {
        Active {
            anchor,
            table_cut: None,
            level: None,
            rich: RichText::default(),
            buf: String::new(),
            conv: Conventions::default(),
            prefix: String::new(),
            code: None,
            ghost: None,
            typing_style: None,
            typing_at: 0,
            focus_req: true,
            caret: Some(0),
            sel_restore: None,
            last_src: String::new(),
            galley: None,
            had_focus: false,
            link_popup: None,
            img_popup: None,
            img_press: None,
            img_hover: None,
            drag_anchor: None,
            cell: None,
            tsel: None,
            show_caret: false,
            shown_anchor: None,
            pending: None,
            auto_undo: None,
            auto_redo: None,
            quote_new: false,
            prev_sel: None,
        }
    }

    /// 見出しへの変換では、書き戻す前に編集欄も 1 行にそろえる。
    fn set_level(&mut self, level: Option<u8>) {
        self.level = level;
        if level.is_some() && self.rich.text.contains('\n') {
            flatten_heading(&mut self.rich.text);
            self.buf = to_buf(&self.rich);
        }
    }

    fn from_block(b: &Block, text: &str, caret: Caret) -> Option<Active> {
        let src = slice(text, &b.src).to_string();
        let prefix = ops::prefix_for(text, b.src.start.min(text.len()));
        let mut a = Active::blank(Anchor::Block(b.src.start));
        a.prefix = prefix;
        if let BlockKind::Code { text: t, .. } = &b.kind {
            let content = code_buf(t);
            let lang = ops::code_info(text, &b.src);
            a.caret = Some(resolve_caret(caret, content.chars().count()));
            a.code = Some(CodeAct { lang: lang.clone(), lang_synced: lang, synced: content.clone() });
            a.buf = content;
            a.last_src = src;
            return Some(a);
        }
        let (level, rich) = block_rich(b)?;
        a.caret = Some(resolve_caret(caret, rich.char_len()));
        a.buf = to_buf(&rich);
        a.conv = Conventions::detect(&src);
        a.rich = rich;
        a.set_level(level);
        a.last_src = src;
        Some(a)
    }

    /// 本文のない項目の編集
    fn empty_item(start: usize) -> Active {
        Active::blank(Anchor::Empty(start))
    }

    fn phantom(pos: usize, level: Option<u8>) -> Active {
        let mut a = Active::blank(Anchor::New(pos));
        a.set_level(level);
        a
    }

    fn phantom_in(pos: usize, after: usize, prefix: String) -> Active {
        let mut a = Active::blank(Anchor::NewIn { pos, after });
        a.prefix = prefix;
        a
    }

    /// ブロックの原文 (本文が空なら `None`)
    fn body(&self) -> Option<String> {
        if self.rich.text.trim().is_empty() && self.rich.atoms.is_empty() {
            return None;
        }
        Some(body_of(self.level, &self.rich, &self.conv))
    }

    /// 原文が他から書き換わったとき、ブロック `b` の内容で作り直す (カーソルの位置は保つ)
    fn reload(&mut self, b: &Block, text: &str, old_caret: usize) {
        let now = slice(text, &b.src);
        self.prefix = ops::prefix_for(text, b.src.start.min(text.len()));
        if let BlockKind::Code { text: t, .. } = &b.kind {
            let content = code_buf(t);
            self.caret = Some(old_caret.min(content.chars().count()));
            let lang = ops::code_info(text, &b.src);
            self.code = Some(CodeAct { lang: lang.clone(), lang_synced: lang, synced: content.clone() });
            self.buf = content;
            self.last_src = now.to_string();
            return;
        }
        if let Some((level, rich)) = block_rich(b) {
            self.caret = Some(old_caret.min(rich.char_len()));
            self.buf = to_buf(&rich);
            self.rich = rich;
            self.set_level(level);
            self.conv = Conventions::detect(now);
            self.last_src = now.to_string();
            self.typing_style = None;
            self.link_popup = None;
            self.img_popup = None;
        }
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

fn flatten_heading(text: &mut String) {
    if text.contains('\n') {
        *text = text.replace('\n', " ");
    }
}

/// 書式つきテキストを、段落・見出しの原文にする
pub(super) fn body_of(level: Option<u8>, rich: &RichText, conv: &Conventions) -> String {
    match level {
        Some(l) => {
            // 見出しは 1 行。強制改行 (Shift+Enter) は、Markdown にする前に空白にする
            // (Markdown にしてから改行だけを空白にすると、`前半\ 後半` のようにバックスラッシュが残る)
            let mut flat;
            let rich = if rich.text.contains('\n') {
                flat = rich.clone();
                flatten_heading(&mut flat.text);
                &flat
            } else {
                rich
            };
            rich::heading_markdown(l, &rich.to_markdown(conv))
        }
        None => rich.to_markdown(conv),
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
    /// 文字の家族 (本文と同じ)
    family: FontFamily,
    /// 上へずらす量 (脚注の番号)
    raise: f32,
}

/// 書式つきテキストの組版の結果
pub(super) struct RichJob {
    pub job: LayoutJob,
    pub links: Vec<LinkSpan>,
    pub marks: Vec<Mark>,
    pub maths: Vec<MathPh>,
    pub labels: Vec<LabelPh>,
    pub images: Vec<ImgPh>,
}

/// 画像を描くための情報 (段落の欄の幅など)
#[derive(Clone)]
pub(super) struct ImgEnv {
    pub base: Option<std::path::PathBuf>,
    pub avail: f32,
    pub max_side: f32,
}

impl ImgEnv {
    fn new(ui: &egui::Ui, base: Option<&std::path::Path>) -> ImgEnv {
        ImgEnv { base: base.map(|p| p.to_path_buf()), avail: ui.available_width(), max_side: max_side_points(ui) }
    }
}

/// 文字の場所取りの上に描く画像 (`idx` は組版の文字の位置)
#[derive(Clone, Debug)]
pub(super) struct ImgPh {
    idx: usize,
    uri: String,
    size: egui::Vec2,
}

/// 画像を描く大きさと URI。描けない (ファイルがない・読み込めない・大きすぎる) なら None (代わりに文字で示す)
fn image_ph(ctx: &egui::Context, env: &ImgEnv, url: &str) -> Option<(String, egui::Vec2)> {
    #[cfg(test)]
    if let Some(wh) = url.strip_prefix("test-img:") {
        let (w, h) = wh.split_once('x')?;
        return Some((url.to_string(), egui::vec2(w.parse().ok()?, h.parse().ok()?)));
    }
    let path = resolve_image(url, env.base.as_deref())?;
    let svg = is_svg(&path);
    let dims = cached_image_dims(&path);
    if !svg && image_too_large(dims, ctx.input(|i| i.max_texture_side)) {
        return None;
    }
    let uri = image_uri(&path);
    let svg_size = if svg { dims } else { None };
    let poll = local_image(uri.clone(), env.avail, svg, svg_size, env.max_side)
        .load_for_size(ctx, egui::vec2(env.avail.min(env.max_side), env.max_side))
        .ok()?;
    let fit = |w: f32, h: f32| {
        let s = 1.0f32.min(env.avail.max(1.0) / w).min(env.max_side / w).min(env.max_side / h);
        egui::vec2((w * s).max(1.0), (h * s).max(1.0))
    };
    let size = match (dims, poll) {
        (Some((w, h)), _) if w > 0 && h > 0 => fit(w as f32, h as f32),
        (_, egui::load::TexturePoll::Ready { texture }) => fit(texture.size.x, texture.size.y),
        // 大きさの分からない SVG: 欄の幅に合わせる
        _ if svg => egui::vec2(env.avail.min(env.max_side), env.avail.min(env.max_side) * 0.75),
        _ => return None,
    };
    Some((uri, size))
}

#[cfg(test)]
thread_local! {
    /// テスト用: このフレームで描いた画像の範囲
    static TEST_IMG_RECTS: std::cell::RefCell<Vec<egui::Rect>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// 画像を描き、画像の範囲 (組版の文字の位置, 画面上の範囲) を返す
fn paint_images(ui: &egui::Ui, galley: &Galley, origin: egui::Pos2, images: &[ImgPh]) -> Vec<(usize, egui::Rect)> {
    let mut out = Vec::new();
    if images.is_empty() {
        return out;
    }
    let origin = snap_pos(origin, ui.ctx().pixels_per_point());
    for ph in images {
        let mut first = 0;
        for row in &galley.rows {
            let n = row.glyphs.len();
            if first <= ph.idx && ph.idx < first + n {
                let gl = &row.glyphs[ph.idx - first];
                let rect = egui::Rect::from_min_size(origin + egui::vec2(gl.pos.x, row.rect.top()), ph.size);
                if ui.is_rect_visible(rect) {
                    egui::Image::from_uri(ph.uri.clone()).paint_at(ui, rect);
                }
                #[cfg(test)]
                TEST_IMG_RECTS.with(|v| v.borrow_mut().push(rect));
                out.push((ph.idx, rect));
                break;
            }
            first += n + usize::from(row.ends_with_newline);
        }
    }
    out
}

/// 画像の代替テキスト・パスを変える小窓。OK で Some(Some((代替テキスト, パス)))、取り消しで Some(None)
fn img_window(ctx: &egui::Context, id: egui::Id, p: &mut ImgPopup) -> Option<Option<(String, String)>> {
    let mut result = None;
    egui::Window::new("画像")
        .id(id.with("md_img_win"))
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ctx, |ui| {
            let mut enter = false;
            egui::Grid::new(id.with("md_img_grid")).num_columns(2).show(ui, |ui| {
                ui.label("代替テキスト");
                let r = crate::ime::undo_whole(ui, |ui| ui.add(egui::TextEdit::singleline(&mut p.alt).desired_width(320.0)));
                if p.first {
                    r.request_focus();
                    p.first = false;
                }
                enter |= r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                ui.end_row();
                ui.label("パス");
                let r = crate::ime::undo_whole(ui, |ui| ui.add(egui::TextEdit::singleline(&mut p.url).desired_width(320.0)));
                enter |= r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                ui.end_row();
            });
            ui.horizontal(|ui| {
                if (ui.button("OK").clicked() || enter) && !p.url.trim().is_empty() {
                    result = Some(Some((p.alt.clone(), p.url.trim().to_string())));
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

/// 書式つきテキストの位置 `at` の画像 (なければ None) の (原子の番号, 代替テキスト, パス)
fn image_atom(r: &RichText, at: usize) -> Option<(usize, String, String)> {
    let mut k = 0;
    for (i, c) in r.text.chars().enumerate() {
        if c == ATOM_CHAR {
            if i == at {
                return match r.atoms.get(k) {
                    Some(Atom::Image { url, alt, .. }) => Some((k, alt.clone(), url.clone())),
                    _ => None,
                };
            }
            k += 1;
        }
    }
    None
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
    fn add(&mut self, text: &str, fmt: TextFormat, link: Option<&Arc<str>>, decos: &[(MarkKind, Color32)]) {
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

/// 置換で長くなった段落でも、描画に使う書式を文字数ぶん複製しない。
/// 範囲は文字単位、返す文字列は原文を借りる。画像・数式などの場所取りは 1 つずつ分ける。
fn rich_segments(r: &RichText) -> impl Iterator<Item = (&str, Option<&RichStyle>)> {
    let mut runs = r.runs.iter().peekable();
    let mut it = r.text.char_indices().enumerate().peekable();
    std::iter::from_fn(move || {
        let (i, (a, ch)) = it.next()?;
        while runs.peek().is_some_and(|run| run.range.end <= i) {
            runs.next();
        }
        let (end, style) = match runs.peek() {
            Some(run) if run.range.start <= i => (run.range.end, Some(&run.style)),
            Some(run) => (run.range.start, None),
            None => (usize::MAX, None),
        };
        if ch != ATOM_CHAR {
            while it.next_if(|(j, (_, c))| *j < end && *c != ATOM_CHAR).is_some() {}
        }
        let b = it.peek().map_or(r.text.len(), |(_, (b, _))| *b);
        Some((&r.text[a..b], style))
    })
}

/// 書式つきテキストを 1 つの `LayoutJob` にする。`job` の文字数は `r.text` の文字数と同じ
/// (数式・画像の 1 文字は、場所取りの 1 文字になる)。`cache` があれば数式を組む
pub(super) fn rich_job(
    ctx: &egui::Context,
    mut cache: Option<&mut MathCache>,
    r: &RichText,
    base: Base,
    th: &Theme,
    img: Option<&ImgEnv>,
) -> RichJob {
    let default_style = RichStyle::default();
    let mut acc = JobAcc::default();
    let mut ph_sections: Vec<usize> = Vec::new();
    let mut maths: Vec<MathPh> = Vec::new();
    let mut labels: Vec<LabelPh> = Vec::new();
    let mut images: Vec<ImgPh> = Vec::new();
    let mut atom_k = 0;
    for (text, style) in rich_segments(r) {
        let st = style.unwrap_or(&default_style);
        if text.starts_with(ATOM_CHAR) {
            let atom = r.atoms.get(atom_k);
            atom_k += 1;
            let family = if base.bold && th.bold_font { FontFamily::Name(BOLD_FAMILY.into()) } else { th.family.clone() };
            let font_id = FontId::new(base.size, family);
            // (文字で示すもの, 色, 下線を引くか)
            let mut label: Option<(String, Color32)> = None;
            // 脚注の参照なら、その名前
            let mut note: Option<String> = None;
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
                            acc.add(&text, fmt, st.link.as_ref(), &[]);
                            maths.push(MathPh { idx, count: MATH_PH_COUNT, tex: tex.clone(), display: *display, size: base.size, mbox: m });
                        }
                        other => {
                            let mode = if *display { MathMode::Display } else { MathMode::Inline };
                            let color = if matches!(other, Some(Err(_))) { th.err } else { base.color };
                            label = Some((math::markdown_source(tex, mode), color));
                        }
                    }
                }
                Some(Atom::Image { url, alt, .. }) => match img.and_then(|e| image_ph(ctx, e, url)) {
                    Some((uri, size)) => {
                        // 画像の大きさの場所取り (行の上端に寄せ、行の高さを画像に合わせる)
                        let plain = FontId::new(base.size, th.family.clone());
                        let adv = ctx.fonts(|f| f.glyph_width(&plain, MATH_PH_CHAR));
                        let fmt = TextFormat {
                            font_id: plain,
                            color: Color32::TRANSPARENT,
                            line_height: Some(size.y.ceil()),
                            extra_letter_spacing: size.x - adv * MATH_PH_COUNT as f32,
                            valign: egui::Align::Min,
                            ..Default::default()
                        };
                        let idx = acc.n;
                        ph_sections.push(acc.job.sections.len());
                        let ph: String = std::iter::repeat(MATH_PH_CHAR).take(MATH_PH_COUNT).collect();
                        acc.add(&ph, fmt, st.link.as_ref(), &[]);
                        images.push(ImgPh { idx, uri, size });
                    }
                    None => label = Some((format!("[画像: {alt}]"), th.weak)),
                },
                Some(Atom::Footnote { label: l }) => {
                    label = Some((footnote_number(l), th.link));
                    note = Some(l.clone());
                }
                None => label = Some(("?".to_string(), th.err)),
            }
            if let Some((text, color)) = label {
                // 脚注の番号は小さく、上に寄せる (Ctrl+クリックで脚注へ)
                let (lsize, raise, url) = match &note {
                    Some(l) => (whole_size(base.size * 0.7, th.ppp), base.size * 0.35, Some(Arc::<str>::from(footnote_url(l)))),
                    None => (base.size, 0.0, None),
                };
                let plain = FontId::new(lsize, th.family.clone());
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
                let decos: &[(MarkKind, Color32)] = if st.link.is_some() && note.is_none() { &[(MarkKind::Underline, color)] } else { &[] };
                let ph: String = std::iter::repeat(MATH_PH_CHAR).take(MATH_PH_COUNT).collect();
                acc.add(&ph, fmt, url.as_ref().or(st.link.as_ref()), decos);
                labels.push(LabelPh { idx, label: text, color, size: lsize, family: th.family.clone(), raise });
            }
            continue;
        }
        if st.raw_html {
            acc.add(text, mono_format(base.size, th.weak, th), None, &[]);
        } else {
            let (fmt, decos) = inline_format(base, th, st.strong, st.emph, st.code, st.link.is_some(), st.strike);
            acc.add(text, fmt, st.link.as_ref(), &decos);
        }
    }
    if r.text.is_empty() {
        // 空でも、行の高さが決まるよう、書式を持つ区間を 1 つ置く
        let (fmt, _) = inline_format(base, th, false, false, false, false, false);
        acc.add("", fmt, None, &[]);
    }
    // 数式の入った行を広げるため、場所取り以外の文字は行の上下の中央に置く
    if !ph_sections.is_empty() {
        for (i, sec) in acc.job.sections.iter_mut().enumerate() {
            if ph_sections.binary_search(&i).is_err() {
                sec.format.valign = egui::Align::Center;
            }
        }
    }
    fill_empty_link_urls(&acc.job.text, &mut acc.links);
    RichJob { job: acc.job, links: acc.links, marks: acc.marks, maths, labels, images }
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
        let g = ui.fonts(|f| f.layout_no_wrap(l.label.clone(), FontId::new(l.size, l.family.clone()), l.color));
        let Some(base_off) = g.rows.first().and_then(|r| r.glyphs.first()).map(|gl| gl.pos.y) else {
            continue;
        };
        ui.painter().galley(origin + egui::vec2(b.x0, b.base - base_off - l.raise), g, l.color);
    }
}

// ---------------------------------------------------------------------------
// 開始・終了
// ---------------------------------------------------------------------------

/// 編集中の状態から貼り付け先を特定する。コードの編集欄は本文だけなので全選択でも A。
fn preview_paste(ctx: &egui::Context, te: egui::Id, key: egui::Id, input: &EditIn, st: Option<&Active>, multi: Option<MSel>) -> Option<PasteAction> {
    let content = input.paste?;
    if !ctx.memory(|m| m.has_focus(te) || m.has_focus(key.with("msel"))) && !(input.focus && input.text.trim().is_empty()) {
        return None;
    }
    let dest = match st {
        Some(s) if s.code.is_some() => Destination::Code,
        Some(s) if s.cell.is_some() => Destination::Cell,
        Some(s) if !s.buf.is_empty() && TextEditState::load(ctx, te).and_then(|s| s.cursor.char_range())
            .is_some_and(|r| { let [a,b] = r.sorted(); a.index == 0 && b.index == s.buf.chars().count() }) => Destination::Whole,
        _ if multi.is_some() => Destination::Whole,
        _ => Destination::Insert,
    };
    let plan = paste::decide(content, dest);
    if let PasteAction::Text(t) = &plan {
        ctx.input_mut(|i| i.events.retain_mut(|e| {
            if let egui::Event::Paste(s) = e {
                if t.is_empty() { return false; }
                s.clone_from(t);
            }
            true
        }));
    }
    Some(plan)
}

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
        // 編集欄へのフォーカスの指示: 何も編集していない空の文書なら、このフレームのうちに最初の空の段落を
        // 作って入る (同じフレームの入力から受け取る。次のフレームに回すと、最初の入力を取りこぼし、
        // 後から開いた検索欄のフォーカスを取り返してしまう)
        if st.is_none() && input.focus && input.editable && input.text.trim().is_empty() {
            let mut a = Active::phantom(input.text.len(), None);
            a.focus_req = true;
            st = Some(a);
        }
        let base_dir = opts.base_dir.clone();
        let leaves = ops::collect_leaves(&doc.blocks, &|b| eligible(b, base_dir.as_deref()));
        let by_start: HashMap<usize, usize> =
            leaves.iter().enumerate().filter(|(_, l)| l.editable).map(|(i, l)| (l.src.start, i)).collect();
        let text = input.text;
        let mut active_leaf = None;
        let (mut phantom_idx, mut phantom_split, mut phantom_in) = (None, None, None);
        if let Some(a) = st.as_mut() {
            match a.anchor {
                Anchor::Block(start) => {
                    // 補完セルは原文の位置が重なるので、表・行・列で復元する。
                    let found = match a.cell {
                        Some(c) => leaves.iter().position(|l| l.editable && cell_of(l.kind) == Some(c)),
                        None => by_start.get(&start).copied().filter(|&i| leaves[i].kind != LeafKind::EmptyItem),
                    }
                    .and_then(|i| leaf_block(&doc.blocks, &leaves[i]).map(|b| (i, b)));
                    match found {
                        Some((i, b)) => {
                            active_leaf = Some(i);
                            a.anchor = Anchor::Block(b.src.start);
                            a.cell = cell_of(leaves[i].kind);
                            if a.tsel.is_some_and(|s| a.cell.map(|c| c.table) != Some(s.table)) {
                                a.tsel = None;
                            }
                            let is_code = matches!(b.kind, BlockKind::Code { .. });
                            if is_code != a.code.is_some() {
                                // 種類が変わった (段落 ⇔ コードブロック): 作り直す
                                if let Some(n) = Active::from_block(b, text, Caret::End) {
                                    *a = n;
                                }
                            } else if slice(text, &b.src).trim_end() != a.last_src.trim_end() {
                                // 別の所 (ソースの編集・Undo) で書き換わった: 作り直す
                                let old_caret = TextEditState::load(ctx, te_id)
                                    .and_then(|s| s.cursor.char_range())
                                    .map_or(0, |c| c.primary.index);
                                a.reload(b, text, old_caret);
                            }
                        }
                        None => st = None,
                    }
                }
                Anchor::Empty(start) => {
                    match by_start.get(&start).copied().filter(|&i| leaves[i].kind == LeafKind::EmptyItem) {
                        Some(i) => active_leaf = Some(i),
                        None => st = None,
                    }
                }
                Anchor::New(pos) => {
                    let mut pos = pos.min(text.len());
                    while !text.is_char_boundary(pos) {
                        pos -= 1;
                    }
                    a.anchor = Anchor::New(pos);
                    // リストの項目の境目なら、リストを 2 つに分けて描く
                    phantom_split = doc.blocks.iter().enumerate().find_map(|(i, b)| match &b.kind {
                        BlockKind::List { items, .. } if b.src.start < pos && pos < b.src.end => {
                            items.iter().position(|it| it.src.start == pos).filter(|&k| k > 0).map(|k| (i, k))
                        }
                        _ => None,
                    });
                    if phantom_split.is_none() {
                        phantom_idx = Some(doc.blocks.iter().filter(|b| b.src.end <= pos).count());
                    }
                }
                Anchor::NewIn { pos, after } => {
                    // 直前のブロックは葉 (段落など) か、入れ物の中の引用 (引用から Enter で出たとき)
                    let after_ok = leaves.iter().any(|l| l.src.start == after && l.kind != LeafKind::EmptyItem)
                        || ops::find_nested(&doc.blocks, after).is_some_and(|b| matches!(b.kind, BlockKind::Quote { .. }));
                    if after_ok {
                        let mut pos = pos.min(text.len());
                        while !text.is_char_boundary(pos) {
                            pos -= 1;
                        }
                        a.anchor = Anchor::NewIn { pos, after };
                        phantom_in = Some(after);
                    } else {
                        st = None;
                    }
                }
            }
        }
        // 複数の段落の選択 (両端が今もある段落・見出しのときだけ。段落を編集中なら使わない)
        let text_leaf = |s: usize| by_start.get(&s).is_some_and(|&i| matches!(leaves[i].kind, LeafKind::Para | LeafKind::Heading(_)));
        let msel = ctx
            .data(|d| d.get_temp::<Option<MSel>>(key.with("msel")))
            .flatten()
            .filter(|m| st.is_none() && (m.all || m.anchor.leaf != m.focus.leaf) && text_leaf(m.anchor.leaf) && text_leaf(m.focus.leaf));
        EdRt {
            paste: preview_paste(ctx, te_id, key, input, st.as_ref(), msel),
            input,
            blocks: &doc.blocks,
            base_dir,
            leaves,
            by_start,
            key,
            te_id,
            st,
            active_leaf,
            phantom_idx,
            phantom_split,
            phantom_in,
            work_text: None,
            pre_text: None,
            commit_kind: None,
            commit_at: 0,
            rects: Vec::new(),
            trans: None,
            undo_req: None,
            info: None,
            content_bottom: f32::MIN,
            caret_rect: None,
            caret_follow: false,
            tops: Vec::new(),
            obj_sel: ctx
                .data(|d| d.get_temp::<Option<usize>>(key.with("obj_sel")))
                .flatten()
                .filter(|&p| find_obj(&doc.blocks, p).is_some()),
            copy: None,
            msel,
            hits: Vec::new(),
            msel_req: None,
            copy_blocks: None,
            notice: None,
        }
    }

    /// プレビューで編集できるか
    pub(super) fn can_edit(&self) -> bool {
        self.input.editable
    }

    /// カーソルが見えるようにスクロールするなら、カーソルの位置 (画面上)
    pub(super) fn caret_to_show(&self) -> Option<egui::Rect> {
        self.caret_rect.filter(|_| self.caret_follow)
    }

    pub(super) fn phantom_idx(&self) -> Option<usize> {
        self.phantom_idx
    }

    pub(super) fn phantom_split(&self) -> Option<(usize, usize)> {
        self.phantom_split
    }

    pub(super) fn phantom_in(&self) -> Option<usize> {
        self.phantom_in
    }

    pub(super) fn note_bottom(&mut self, y: f32) {
        self.content_bottom = self.content_bottom.max(y);
    }

    /// 最上位のブロック `i` を描いた範囲 (画面上)
    pub(super) fn note_top(&mut self, i: usize, y0: f32, y1: f32) {
        self.tops.push((i, y0, y1));
    }

    /// 固いブロック同士の間・文書の先頭の固いブロックの上の、クリックで段落を入れられる帯
    /// (縦の範囲, 線を引く y, 段落を作る位置)。いま空の段落を作っているすき間は除く
    fn gap_zones(&self) -> Vec<(egui::Rangef, f32, usize)> {
        const H: f32 = 5.0;
        let open = self.st.as_ref().and_then(|a| match a.anchor {
            Anchor::New(p) => Some(p),
            _ => None,
        });
        let mut zones = Vec::new();
        if let Some(&(k, t0, _)) = self.tops.first().filter(|t| t.0 == 0) {
            if self.is_solid(k) && open != Some(0) {
                let mid = t0 - 2.0;
                zones.push((egui::Rangef::new(mid - H, t0 + 1.0), mid, 0));
            }
        }
        for w in self.tops.windows(2) {
            let ((k, _, b0), (k2, t1, _)) = (w[0], w[1]);
            if k2 != k + 1 || !self.is_solid(k) || !self.is_solid(k2) {
                continue;
            }
            let pos = self.blocks[k].src.end;
            if open == Some(pos) {
                continue;
            }
            let mid = (b0 + t1) / 2.0;
            zones.push((egui::Rangef::new(b0.min(mid - H), t1.max(mid + H)), mid, pos));
        }
        zones
    }

    fn cur_text(&self) -> &str {
        self.work_text.as_deref().unwrap_or(self.input.text)
    }

    fn set_text(&mut self, text: String, kind: CommitKind, at: usize) {
        self.work_text = Some(text);
        self.commit_kind = Some(match (self.commit_kind, kind) {
            (Some(CommitKind::Revert), _) | (_, CommitKind::Revert) => CommitKind::Revert,
            (Some(CommitKind::Redo), _) | (_, CommitKind::Redo) => CommitKind::Redo,
            (Some(CommitKind::Point), _) | (_, CommitKind::Point) => CommitKind::Point,
            _ => CommitKind::Typing,
        });
        self.commit_at = at;
    }

    /// 編集できる葉を、`from` から前 (`step` が負) か後ろ (正) へ探す
    fn find_editable(&self, from: Option<usize>, step: i32) -> Option<usize> {
        let mut i = from? as i64;
        while i >= 0 && (i as usize) < self.leaves.len() {
            if self.leaves[i as usize].editable {
                return Some(i as usize);
            }
            i += step as i64;
        }
        None
    }

    /// 最上位のブロック `k` が、前後に段落を入れられない「固い」ブロック (表・水平線・コード・数式・HTML・
    /// 画像だけの段落など、編集できる段落でないもの) か
    fn is_solid(&self, k: usize) -> bool {
        match self.blocks.get(k).map(|b| &b.kind) {
            Some(BlockKind::Heading { .. } | BlockKind::List { .. } | BlockKind::Quote { .. }) => false,
            Some(BlockKind::Paragraph { .. }) => !self.leaves.iter().any(|l| l.top == k && l.editable),
            Some(_) => true,
            None => false,
        }
    }

    /// 矢印キーで葉 `target` (なければ文書の端) へ移る途中にある、段落のない「すき間」の位置 (そこに空の段落を作る)。
    /// すき間は、固いブロック同士の間と、固いブロックと文書の端の間。
    /// `from`: いまいる最上位のブロック (まだ原文にない段落なら None)、`pos`: まだ原文にない段落の位置、`step`: 1 (下)・-1 (上)
    fn gap_toward(&self, from: Option<usize>, pos: usize, target: Option<usize>, step: i32) -> Option<usize> {
        let n = self.blocks.len();
        let tgt = target.map(|t| self.leaves[t].top);
        if from.is_some() && tgt == from {
            return None;
        }
        let mut prev_solid = from.is_some_and(|t| self.is_solid(t));
        if step > 0 {
            let start = match from {
                Some(t) => t + 1,
                None => self.blocks.iter().take_while(|b| b.src.start < pos).count(),
            };
            let mut prev_end = from.and_then(|t| self.blocks.get(t)).map(|b| b.src.end);
            for k in start..tgt.unwrap_or(n).max(start) {
                if prev_solid && self.is_solid(k) {
                    return prev_end;
                }
                prev_solid = self.is_solid(k);
                prev_end = Some(self.blocks[k].src.end);
            }
            match tgt {
                Some(t) => prev_end.filter(|_| prev_solid && self.is_solid(t)),
                None => prev_end.filter(|_| prev_solid),
            }
        } else {
            let start = match from {
                Some(t) => t,
                None => self.blocks.iter().filter(|b| b.src.end <= pos).count(),
            };
            let low = tgt.map_or(0, |t| t + 1);
            for k in (low..start.max(low)).rev() {
                if prev_solid && self.is_solid(k) {
                    return Some(self.blocks[k].src.end);
                }
                prev_solid = self.is_solid(k);
            }
            match tgt {
                Some(t) => (prev_solid && self.is_solid(t)).then(|| self.blocks[t].src.end),
                None => prev_solid.then_some(0),
            }
        }
    }

    /// 矢印キーで上下 (`step`) に移る: 途中にすき間があればそこに空の段落を作り、なければ葉 `target` に入る
    fn arrow_to(&mut self, from: Option<usize>, pos: usize, target: Option<usize>, step: i32) {
        if let Some(p) = self.gap_toward(from, pos, target, step) {
            self.trans = Some(Trans::Phantom(p));
        } else if let Some(j) = target {
            self.trans = Some(Trans::Activate { idx: j, caret: if step > 0 { Caret::Start } else { Caret::End } });
        }
    }

    /// 選んでいる水平線・数式・HTML から矢印キーで上下 (`step`) に移る
    fn obj_arrow(&mut self, pos: usize, step: i32) {
        let top = self.blocks.iter().position(|b| b.src.start == pos);
        let n = self.leaves.iter().filter(|l| l.src.start < pos).count();
        let j = if step > 0 { self.find_editable(Some(n), 1) } else { self.find_editable(n.checked_sub(1), -1) };
        self.arrow_to(top, pos, j, step);
    }

    /// 水平線・数式・HTML (開始位置 `pos`) を消し、その場所 (後ろが段落・見出しならその先頭、それ以外は空の段落) で編集を始める
    fn delete_obj(&mut self, pos: usize) -> Option<Active> {
        let b = find_obj(self.blocks, pos)?;
        let top = self.blocks.iter().any(|t| t.src.start == pos);
        // 入れ物 (引用・リスト) の中なら、`> ` などの接頭辞ごと行を取り除く
        let (new, p) = if top { rich::remove_block_source(self.cur_text(), b.src.clone()) } else { msel::remove_lines(self.cur_text(), &b.src) };
        let doc = crate::markdown::parse(&new);
        let next = if top {
            match doc.blocks.iter().find(|x| x.src.start == p) {
                Some(x) if matches!(x.kind, BlockKind::Paragraph { .. } | BlockKind::Heading { .. }) => {
                    Active::from_block(x, &new, Caret::Start)
                }
                _ => Some(Active::phantom(p, None)),
            }
        } else {
            None
        };
        self.set_text(new, CommitKind::Point, p);
        next.map(|mut a| {
            a.focus_req = true;
            a
        })
    }

    /// いまの編集の場所が脚注の本文の中なら、その脚注の名前
    fn footnote_of(&self, st: &Active) -> Option<String> {
        let s = match st.anchor {
            Anchor::Block(s) | Anchor::Empty(s) => s,
            _ => return None,
        };
        self.leaves.iter().find(|l| l.src.start == s).and_then(|l| l.footnote.clone())
    }

    /// 脚注 `label` を消す: 最上位の本文のブロックと、本文の中のすべての参照 (`[^label]`)。
    /// 参照は Markdown として読んだときの参照だけ (コードの中・エスケープした `\[^label]` は残す)
    fn delete_footnote(&mut self, label: &str) {
        let text = self.cur_text().to_string();
        let doc = crate::markdown::parse(&text);
        let key = label.to_lowercase();
        let def = doc
            .blocks
            .iter()
            .find(|b| matches!(&b.kind, BlockKind::Footnote { label: l, .. } if l.to_lowercase() == key))
            .map(|b| b.src.clone());
        // 参照の場所 (定義の中にあるものは、定義といっしょに消える)
        let refs: Vec<std::ops::Range<usize>> = crate::markdown::parse::footnote_refs(&text)
            .into_iter()
            .filter(|(l, r)| l.to_lowercase() == key && !def.as_ref().is_some_and(|d| d.start <= r.start && r.end <= d.end))
            .map(|(_, r)| r)
            .collect();
        let mut new = text.clone();
        for r in refs.iter().rev() {
            new.replace_range(r.clone(), "");
        }
        let shift = |p: usize| p - refs.iter().filter(|r| r.end <= p).map(|r| r.len()).sum::<usize>();
        let (new, at) = match def {
            Some(d) => rich::remove_block_source(&new, shift(d.start)..shift(d.end)),
            None => {
                let at = refs.first().map_or(new.len(), |r| shift(r.start));
                (new, at)
            }
        };
        let at = at.min(new.len());
        self.set_text(new, CommitKind::Point, at);
    }

    /// 葉 `idx` の位置 `at` の画像のコピー (3 つの形)
    fn image_copy(&self, idx: usize, at: usize) -> Option<BlocksCopy> {
        let l = self.leaves.get(idx)?;
        let b = ops::find_block(self.blocks, l.src.start)?;
        let (_, rich) = block_rich(b)?;
        image_atom(&rich, at)?;
        let part = rich.split_at(at + 1).0.split_at(at).1;
        let md = part.to_markdown(&Conventions::detect(slice(self.input.text, &b.src)));
        Some(BlocksCopy { plain: rich_plain(&part), html: crate::markdown::clip::html_of(&md), md })
    }

    /// 葉 `idx` (段落・見出し・コードブロック) を取り除き、その前の段落の末尾 (なければ空の段落) で編集を続ける
    fn delete_leaf(&mut self, idx: usize) -> Option<Active> {
        let l = self.leaves.get(idx)?.clone();
        let b = ops::find_block(self.blocks, l.src.start)?;
        let (new, landing) = msel::remove_span(self.cur_text(), &l, &l, b, b, self.base_dir.as_deref())?;
        let mut st = Active::blank(Anchor::New(0));
        let mut range = None;
        land(self, &mut st, &mut range, new, landing).then_some(st).map(|mut a| {
            a.focus_req = true;
            a
        })
    }

    /// 葉 `idx` の編集を始める状態を作る
    fn make_active(&self, idx: usize, caret: Caret) -> Option<Active> {
        let l = self.leaves.get(idx)?;
        if l.kind == LeafKind::EmptyItem {
            return Some(Active::empty_item(l.src.start));
        }
        let b = leaf_block(self.blocks, l)?;
        let mut a = Active::from_block(b, self.input.text, caret)?;
        a.cell = cell_of(l.kind);
        Some(a)
    }

    /// フレームの最後: クリックによる切り替えを行い、結果を `out` に入れ、状態を保存する。
    /// `pane` はスクロール領域の見える範囲
    pub(super) fn finish(mut self, ctx: &egui::Context, out: &mut PreviewOutput, pane: egui::Rect) {
        self.msel_step(ctx);
        let (pressed, pos) = ctx.input(|i| (i.pointer.primary_pressed(), i.pointer.interact_pos()));
        let popup_open = self.st.as_ref().is_some_and(|a| a.link_popup.is_some() || a.img_popup.is_some());
        if self.trans.is_none() && pressed && !popup_open {
            // メニュー・ポップアップ (前面の層) の上で押したときは、編集をやめない
            // (押した時点で編集をやめると、離したときのメニューの項目が届かない)
            let on_popup = |p: egui::Pos2| {
                ctx.layer_id_at(p).is_some_and(|l| !matches!(l.order, egui::Order::Background | egui::Order::Middle))
            };
            if let Some(p) = pos.filter(|p| pane.contains(*p) && !on_popup(*p)) {
                if !self.rects.iter().any(|r| r.contains(p)) {
                    if let Some(&(_, _, at)) = self.gap_zones().iter().find(|z| z.0.contains(p.y)) {
                        // 固いブロック同士の間のクリック: そこに空の段落を作る
                        self.trans = Some(Trans::Phantom(at));
                    } else if p.y > self.content_bottom + 4.0 {
                        // 内容より下の空きをクリック: 最後が段落・見出しならその末尾 (なければ最後に空の段落)
                        let last = self
                            .blocks
                            .last()
                            .and_then(|b| self.by_start.get(&b.src.start).copied())
                            .filter(|&i| {
                                let l = &self.leaves[i];
                                l.is_top() && matches!(l.kind, LeafKind::Para | LeafKind::Heading(_))
                            });
                        self.trans = Some(match last {
                            Some(l) => Trans::Activate { idx: l, caret: Caret::End },
                            None => Trans::Phantom(self.input.text.len()),
                        });
                    } else {
                        self.trans = Some(Trans::Deactivate);
                    }
                }
            }
        }
        // 段落を入れられるすき間の上: 横線を引いて知らせる
        if self.trans.is_none() && !popup_open {
            let hover = ctx.input(|i| i.pointer.hover_pos());
            if let Some(p) = hover.filter(|p| pane.contains(*p) && !self.rects.iter().any(|r| r.contains(*p))) {
                if let Some(&(_, y, _)) = self.gap_zones().iter().find(|z| z.0.contains(p.y)) {
                    let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("md_gap_line"))).with_clip_rect(pane);
                    let c = ctx.style().visuals.selection.stroke.color;
                    painter.hline(pane.left() + 8.0..=pane.right() - 8.0, y, egui::Stroke::new(2.0, c));
                    painter.circle_filled(egui::pos2(pane.left() + 8.0, y), 3.5, c);
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                    egui::show_tooltip_at_pointer(ctx, egui::LayerId::background(), egui::Id::new("md_gap_tip"), |ui| {
                        ui.label("クリックで段落を挿入");
                    });
                }
            }
        }
        #[cfg(test)]
        if let Some((idx, cmd)) = ctx.data_mut(|d| {
            let id = egui::Id::new("test_menu");
            let v = d.get_temp::<(usize, MenuCmd)>(id);
            d.remove::<(usize, MenuCmd)>(id);
            v
        }) {
            self.trans = Some(Trans::Menu { idx, cmd });
        }
        let trans = self.trans.take();
        if trans.is_some() && !matches!(trans, Some(Trans::Obj(_))) {
            self.obj_sel = None;
        }
        if trans.is_some() {
            self.msel = None;
        }
        match trans {
            Some(Trans::Obj(pos)) => {
                self.st = None;
                self.obj_sel = Some(pos);
                ctx.memory_mut(|m| m.request_focus(self.key.with(("rule", pos))));
                ctx.request_repaint();
            }
            Some(Trans::DeleteObj(pos)) => {
                self.st = self.delete_obj(pos);
                ctx.request_repaint();
            }
            Some(Trans::Activate { idx, caret }) => {
                self.st = self.make_active(idx, caret);
                ctx.request_repaint();
            }
            Some(Trans::Menu { idx, cmd }) => {
                match cmd {
                    MenuCmd::Format(c) => {
                        // 編集中の葉ならカーソルの位置のまま、そうでなければ末尾で編集に入ってから
                        if self.active_leaf != Some(idx) || self.st.is_none() {
                            self.st = self.make_active(idx, Caret::End);
                        }
                        if let Some(a) = self.st.as_mut() {
                            a.pending = Some(Pending::Format(c));
                            a.focus_req = true;
                        }
                    }
                    MenuCmd::Delete => self.st = self.delete_leaf(idx),
                    MenuCmd::DeleteFootnote => {
                        if let Some(l) = self.leaves.get(idx).and_then(|l| l.footnote.clone()) {
                            self.st = None;
                            self.delete_footnote(&l);
                        }
                    }
                    MenuCmd::ImgCopy(k) => self.copy_blocks = self.image_copy(idx, k),
                    MenuCmd::ImgEdit(k) | MenuCmd::ImgDelete(k) => {
                        if self.active_leaf != Some(idx) || self.st.is_none() {
                            self.st = self.make_active(idx, Caret::Index(k));
                        }
                        if let Some(a) = self.st.as_mut() {
                            let edit = matches!(cmd, MenuCmd::ImgEdit(_));
                            a.pending = Some(if edit { Pending::ImgEdit(k) } else { Pending::ImgDelete(k) });
                            // 小窓を開くときは、小窓の入力欄にフォーカスを渡す
                            a.focus_req = !edit;
                        }
                    }
                }
                ctx.request_repaint();
            }
            Some(Trans::SelImg { idx, at }) => {
                self.st = self.make_active(idx, Caret::Index(at));
                if let Some(a) = self.st.as_mut() {
                    a.caret = None;
                    a.sel_restore = Some((at, at + 1));
                    a.focus_req = true;
                }
                ctx.request_repaint();
            }
            Some(Trans::Press { idx, at }) => {
                self.st = self.make_active(idx, Caret::Index(at));
                if let Some(a) = self.st.as_mut() {
                    let n = if a.code.is_some() { a.buf.chars().count() } else { a.rich.char_len() };
                    a.drag_anchor = Some(at.min(n));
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
            Some(Trans::Select { idx, sel }) => {
                self.st = self.make_active(idx, Caret::End);
                if let Some(a) = self.st.as_mut() {
                    a.tsel = Some(sel);
                }
                ctx.request_repaint();
            }
            None => {}
        }
        if let Some(text) = self.work_text.take() {
            out.edit = Some(EditCommit {
                text,
                kind: self.commit_kind.unwrap_or(CommitKind::Typing),
                at: self.commit_at,
                pre: self.pre_text.take(),
            });
            ctx.request_repaint();
        }
        // 書き戻しを断った理由は、しばらくの間、ポインターの近くに出す
        if let Some(msg) = self.notice.take() {
            out.notice = Some(msg.clone());
            let until = ctx.input(|i| i.time) + 4.0;
            ctx.data_mut(|d| d.insert_temp(self.key.with("notice"), (msg, until)));
        }
        if let Some((msg, until)) = ctx.data(|d| d.get_temp::<(String, f64)>(self.key.with("notice"))) {
            if ctx.input(|i| i.time) < until {
                let layer = egui::LayerId::new(egui::Order::Tooltip, self.key.with("notice_layer"));
                egui::show_tooltip_text(ctx, layer, self.key.with("notice_tip"), msg);
                ctx.request_repaint_after(std::time::Duration::from_millis(500));
            }
        }
        out.undo_req = self.undo_req;
        out.edit_info = self.info;
        out.table_copy = self.copy.take();
        out.blocks_copy = self.copy_blocks.take();
        if self.st.is_some() {
            self.msel = None;
        }
        out.active_src_line = self.st.as_ref().and_then(|a| match a.anchor {
            Anchor::Block(p) | Anchor::Empty(p) | Anchor::New(p) | Anchor::NewIn { pos: p, .. } => {
                // 書き換えた後の全文で数える (このフレームの描画の結果)
                let t = out.edit.as_ref().map_or(self.input.text, |e| e.text.as_str());
                let p = p.min(t.len());
                Some(t.as_bytes()[..p].iter().filter(|&&b| b == b'\n').count() + 1)
            }
        });
        let st = self.st.take();
        ctx.data_mut(|d| {
            d.insert_temp::<Option<Active>>(self.key, st);
            d.insert_temp::<Option<usize>>(self.key.with("obj_sel"), self.obj_sel);
            d.insert_temp::<Option<MSel>>(self.key.with("msel"), self.msel);
        });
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
    /// Tab: リストの項目を字下げする
    Tab,
    /// Shift+Tab: リストの項目を字上げする
    BackTab,
    /// コードブロックでの Tab (空白 4 つを入れる)
    CodeTab,
    /// 段落の端での Shift+矢印 (複数の段落の選択を始める)
    Ext(Dir),
    /// 段落全体を選んでいるときの Ctrl+A (文書全体を選ぶ)
    SelectAll,
}

/// キーを調べる対象の編集欄の種類
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Rich,
    Code,
}

fn classify(key: egui::Key, m: egui::Modifiers, c: &Ctl, mode: Mode) -> Option<Act> {
    use egui::Key;
    let plain = !m.alt && !m.command && !m.shift;
    let ctrl = m.command && !m.alt && !m.shift;
    let ctrl_shift = m.command && !m.alt && m.shift;
    if mode == Mode::Code {
        // コードブロック: Enter・矢印・文字はそのまま編集欄に任せる。先頭・末尾の行からの上下、
        // 先頭・末尾での左右・BackSpace・Delete、Esc・Tab・Undo だけ
        return Some(match key {
            Key::Escape if plain => Act::Escape,
            Key::ArrowUp if plain && c.first_row => Act::Up,
            Key::ArrowDown if plain && c.last_row => Act::Down,
            Key::ArrowLeft if plain && c.sel_empty() && c.caret == 0 => Act::Left,
            Key::ArrowRight if plain && c.sel_empty() && c.caret == c.len => Act::Right,
            Key::Backspace if plain && c.sel_empty() && c.caret == 0 => Act::BackspaceAtStart,
            Key::Delete if plain && c.sel_empty() && c.caret == c.len => Act::DeleteAtEnd,
            Key::Tab if plain => Act::CodeTab,
            Key::K if ctrl_shift => Act::Format(FormatCmd::CodeBlock),
            Key::R if ctrl_shift => Act::Format(FormatCmd::Rule),
            Key::Z if ctrl => Act::Undo,
            Key::Z if ctrl_shift => Act::Redo,
            Key::Y if ctrl => Act::Redo,
            _ => return None,
        });
    }
    let shift_only = m.shift && !m.alt && !m.command;
    Some(match key {
        Key::ArrowUp if shift_only && c.first_row => Act::Ext(Dir::Up),
        Key::ArrowDown if shift_only && c.last_row => Act::Ext(Dir::Down),
        Key::ArrowLeft if shift_only && c.caret == 0 => Act::Ext(Dir::Left),
        Key::ArrowRight if shift_only && c.caret == c.len => Act::Ext(Dir::Right),
        Key::A if ctrl && c.sel == (0, c.len) => Act::SelectAll,
        Key::Enter if plain => Act::Enter,
        Key::Backspace if plain && c.sel_empty() && c.caret == 0 => Act::BackspaceAtStart,
        Key::Delete if plain && c.sel_empty() && c.caret == c.len => Act::DeleteAtEnd,
        Key::ArrowUp if plain && c.first_row => Act::Up,
        Key::ArrowDown if plain && c.last_row => Act::Down,
        Key::ArrowLeft if plain && c.sel_empty() && c.caret == 0 => Act::Left,
        Key::ArrowRight if plain && c.sel_empty() && c.caret == c.len => Act::Right,
        Key::Escape if plain => Act::Escape,
        Key::Tab if plain => Act::Tab,
        Key::Tab if m.shift && !m.alt && !m.command => Act::BackTab,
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
        Key::L if ctrl_shift => Act::Format(FormatCmd::Bullet),
        Key::P if ctrl_shift => Act::Format(FormatCmd::Numbered),
        Key::M if ctrl_shift => Act::Format(FormatCmd::Task),
        Key::Q if ctrl_shift => Act::Format(FormatCmd::Quote),
        Key::K if ctrl_shift => Act::Format(FormatCmd::CodeBlock),
        Key::R if ctrl_shift => Act::Format(FormatCmd::Rule),
        Key::F if m.command && m.alt && !m.shift => Act::Format(FormatCmd::Footnote),
        _ => return None,
    })
}

/// 編集欄が処理する前に、このフレームの最初の対象のキーを取り除いて返す
fn take_act(i: &mut egui::InputState, c: &Ctl, escape_only: bool, mode: Mode) -> Option<Act> {
    let mut found = None;
    for (n, e) in i.events.iter().enumerate() {
        if let egui::Event::Key { key, pressed: true, modifiers, .. } = e {
            if let Some(a) = classify(*key, *modifiers, c, mode).filter(|a| !escape_only || *a == Act::Escape) {
                found = Some((n, a));
                break;
            }
        }
    }
    let (n, a) = found?;
    i.events.remove(n);
    Some(a)
}

/// 変換中に、ほかの欄 (ソースの編集欄など) からフォーカスを奪うことになるか。
/// 変換中にフォーカスが移ると、egui は Ime イベントを捨て、IME の有効・無効も切り替わって、
/// 確定できなくなる。そのため、ほかの欄で変換している間は、プレビューの要求は取り下げる
/// (プレビュー自身で変換しているとき = フォーカスが自分にあるときは、今までどおり)
fn steals_focus_from_composition(ctx: &egui::Context, te_id: egui::Id, composing: bool) -> bool {
    composing && ctx.memory(|m| m.focused()).is_some_and(|f| f != te_id)
}

fn cursor_ctl(ctx: &egui::Context, te_id: egui::Id, st: &Active) -> Ctl {
    let is_code = st.code.is_some();
    let len = if is_code { st.buf.chars().count() } else { st.rich.char_len() };
    let range = TextEditState::load(ctx, te_id).and_then(|s| s.cursor.char_range());
    let (sel, caret) = match range {
        Some(r) => {
            let [a, b] = r.sorted();
            let f = |i: usize| if is_code { i.min(len) } else { buf_to_rich_idx(&st.buf, i).min(len) };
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

/// 編集中のブロックの内容を原文へ書き戻す。空なら (種類に応じて) 原文のブロックを取り除く。
/// `range` は原文でのブロックの範囲 (まだ原文にない段落なら `None`)。書き換えた後の範囲に更新する
fn sync_to_source(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, kind: CommitKind) -> bool {
    if sync_inner(ed, st, range, kind) {
        return true;
    }
    reject_sync(ed, st, range);
    false
}

/// 書き戻しを断ったとき: 編集欄を、原文のブロックの内容 (編集の前の状態) と入力の前の選択に戻し、理由を知らせる。
/// 断った変更は、原文にも取り消しの履歴にも入っていない
fn reject_sync(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>) {
    ed.notice = Some("この編集は、文書のほかの部分の構造を変えてしまうため、反映しませんでした".to_string());
    let Anchor::Block(start) = st.anchor else { return };
    let text = ed.cur_text();
    let doc = crate::markdown::parse(text);
    let Some(b) = ops::find_block(&doc.blocks, start) else { return };
    let sel = st.prev_sel;
    st.reload(b, text, sel.map_or(0, |s| s.1));
    *range = Some(b.src.clone());
    if let Some(s) = sel {
        st.caret = None;
        st.sel_restore = Some(s);
    }
    st.focus_req = true;
}

fn sync_inner(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, kind: CommitKind) -> bool {
    st.auto_redo = None;
    if st.code.is_some() {
        sync_code(ed, st, range, kind);
        return true;
    }
    if st.cell.is_some() {
        return sync_cell(ed, st, range, kind);
    }
    #[cfg(test)]
    if REJECT_NEXT_SYNC.with(|c| c.replace(false)) {
        return false;
    }
    let raw = st.body();
    let pref = raw.as_ref().map(|b| ops::with_prefix(b, &st.prefix));
    match (raw, pref, range.clone()) {
        (None, _, Some(rg)) => return emptied(ed, st, range, rg),
        (None, _, None) => {}
        (Some(_), Some(body), Some(rg)) => {
            let (new, r) = rich::replace_block_source(ed.cur_text(), rg, &body);
            if new != ed.cur_text() {
                // 書き換えで、ほかのブロックの構造が変わってしまうなら、書かない
                // (編集中の段落が `$$...$$` だけになって表示数式に変わるのは、正常な変換として許す)
                if !shape_change_ok(&shape_of(ed.cur_text()), &shape_of(&new)) {
                    return false;
                }
                ed.set_text(new, kind, r.start);
            }
            st.last_src = slice(ed.cur_text(), &r).to_string();
            *range = Some(r);
        }
        (Some(raw), Some(_), None) => match st.anchor {
            Anchor::New(pos) if st.quote_new => {
                // 引用として作る: 段落に `> ` を付けて書く
                let body = format!("> {}", ops::with_prefix(&raw, "> "));
                let (new, r) = rich::insert_block_source(ed.cur_text(), pos, &body);
                ed.set_text(new, CommitKind::Point, r.start);
                let r = r.start + 2..r.end;
                st.anchor = Anchor::Block(r.start);
                st.prefix = "> ".to_string();
                st.quote_new = false;
                st.last_src = slice(ed.cur_text(), &r).to_string();
                *range = Some(r);
            }
            Anchor::New(pos) => {
                let (new, r) = rich::insert_block_source(ed.cur_text(), pos, &raw);
                ed.set_text(new, CommitKind::Point, r.start);
                st.anchor = Anchor::Block(r.start);
                st.last_src = slice(ed.cur_text(), &r).to_string();
                *range = Some(r);
            }
            Anchor::Empty(start) => {
                // 本文のない項目に、最初の文字を入れる
                let text = ed.cur_text();
                let crlf = text.contains("\r\n");
                let (ins, need_space) = ops::empty_item_slot(text, start);
                let mut prefix = ops::prefix_for(text, ins);
                if need_space {
                    prefix.push(' ');
                }
                let body = ops::with_prefix(&raw, &prefix);
                let body = if crlf { body.replace('\n', "\r\n") } else { body };
                let para_start = ins + usize::from(need_space);
                let mut new = String::with_capacity(text.len() + body.len() + 1);
                new.push_str(&text[..ins]);
                if need_space {
                    new.push(' ');
                }
                new.push_str(&body);
                new.push_str(&text[ins..]);
                let r = para_start..para_start + body.len();
                ed.set_text(new, CommitKind::Point, para_start);
                st.prefix = prefix;
                st.anchor = Anchor::Block(para_start);
                st.last_src = slice(ed.cur_text(), &r).to_string();
                *range = Some(r);
            }
            Anchor::NewIn { pos, .. } if st.ghost.is_some() => {
                // 原文から外していた空の項目に、最初の文字を入れる (項目の行を書き戻す)
                let g = st.ghost.clone().expect("ghost");
                let text = ed.cur_text();
                let crlf = text.contains("\r\n");
                let eol = if crlf { "\r\n" } else { "\n" };
                let pos = pos.min(text.len());
                let mut body = ops::with_prefix(&raw, &st.prefix);
                if crlf {
                    body = body.replace('\n', "\r\n");
                }
                let mut new = String::with_capacity(text.len() + body.len() + g.head.len() + 2);
                new.push_str(&text[..pos]);
                if pos > 0 && !new.ends_with('\n') {
                    new.push_str(eol);
                }
                new.push_str(&g.head);
                let para_start = new.len();
                new.push_str(&body);
                if pos < text.len() || g.eol {
                    new.push_str(eol);
                }
                new.push_str(&text[pos..]);
                if ops::find_block(&crate::markdown::parse(&new).blocks, para_start).is_none() {
                    return false;
                }
                let r = para_start..para_start + body.len();
                ed.set_text(new, CommitKind::Point, para_start);
                st.ghost = None;
                st.anchor = Anchor::Block(para_start);
                st.last_src = slice(ed.cur_text(), &r).to_string();
                *range = Some(r);
            }
            Anchor::NewIn { pos, .. } => {
                let (new, r) = ops::insert_in_container(ed.cur_text(), pos, &st.prefix, &raw);
                ed.set_text(new, CommitKind::Point, r.start);
                st.anchor = Anchor::Block(r.start);
                st.last_src = slice(ed.cur_text(), &r).to_string();
                *range = Some(r);
            }
            Anchor::Block(_) => {}
        },
        _ => {}
    }
    true
}

/// 書き換えの前後のブロックの構造 (shape_of) が、許せる違いか。同じか、編集した段落 1 つが表示数式になっただけ
fn shape_change_ok(old: &[u8], new: &[u8]) -> bool {
    if old == new {
        return true;
    }
    old.len() == new.len() && old.iter().zip(new).filter(|(a, b)| a != b).count() == 1 && old.iter().zip(new).any(|(&a, &b)| a == b'p' && b == b'm')
}

/// 段落の本文が空になったとき: 最上位ならブロックを取り除き (続きの空の段落は原文にまだない)、
/// 項目の最初の段落なら本文のない項目にし、それ以外 (引用の中など) は段落の行を取り除いて前の葉へ戻る
fn emptied(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, rg: Range<usize>) -> bool {
    let leaf = fresh(ed, st).map(|f| f.leaf().clone());
    let text = ed.cur_text().to_string();
    match leaf {
        Some(l) if l.first_in_item() && l.item.is_some() => {
            let (new, _) = rich::replace_block_source(&text, rg, "");
            // 前の段落の続きとして読まれてしまうときは、land が項目の行を外して覚える
            let start = l.item.as_ref().map_or(0, |c| c.item.start);
            return land(ed, st, range, new, Landing::EmptyItem { start });
        }
        Some(l) if !l.is_top() => {
            let (new, pos) = ops::remove_container_para(&text, &rg);
            ed.set_text(new, CommitKind::Point, pos);
            *range = None;
            // 前の葉があればその末尾へ。なければ、最上位に空の段落を置く
            let prev = ed.leaves.iter().position(|x| x.src.start == l.src.start).and_then(|i| i.checked_sub(1));
            match prev.filter(|&p| ed.leaves[p].editable) {
                Some(p) => {
                    ed.trans = Some(Trans::Activate { idx: p, caret: Caret::End });
                    st.last_src.clear();
                }
                None => {
                    st.anchor = Anchor::New(pos);
                    st.prefix.clear();
                    st.last_src.clear();
                }
            }
        }
        _ => {
            let (new, pos) = rich::remove_block_source(&text, rg);
            ed.set_text(new, CommitKind::Point, pos);
            st.anchor = Anchor::New(pos);
            st.last_src.clear();
            *range = None;
        }
    }
    true
}

/// 表のセルの中身を原文へ書き戻す (強制改行は `<br>`、`|` は `\|` にする。空ならセルを空にする)
fn sync_cell(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, kind: CommitKind) -> bool {
    let Some(rg) = range.clone() else { return true };
    let mut conv = st.conv.clone();
    conv.hard_break = rich::HardBreak::Backslash;
    let body = if st.rich.text.trim().is_empty() && st.rich.atoms.is_empty() {
        String::new()
    } else {
        tableops::cell_markdown(&st.rich.to_markdown(&conv))
    };
    if slice(ed.cur_text(), &rg) == body {
        st.last_src = body;
        return true;
    }
    // 列が足りない行の書いていないセルは、行の末尾に区切りを足してから書く (セルは表の位置・行・列で決める)
    let (new, r) = match st.cell {
        Some(c) => match tableops::write_cell_at(ed.cur_text(), c.table, c.row, c.col, &body) {
            Some(x) => x,
            None => return false,
        },
        None => tableops::write_cell(ed.cur_text(), rg, &body),
    };
    // 書き換えで、表やほかのブロックの構造が変わってしまうなら、書かない
    if shape_of(&new) != shape_of(ed.cur_text()) {
        return false;
    }
    if new != ed.cur_text() {
        ed.set_text(new, kind, r.start);
    }
    st.anchor = Anchor::Block(r.start);
    st.last_src = body;
    *range = Some(r);
    true
}

/// 表を書き換え (行・列の追加と削除、寄せ)、書き換えた後のセルの編集に移る
fn table_edit(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, cell: CellAt, cmd: TableCmd) -> bool {
    let doc = crate::markdown::parse(ed.cur_text());
    let Some(t) = tableops::find_table(&doc.blocks, cell.table) else { return false };
    let Some((new, (r, c))) = tableops::apply(ed.cur_text(), t, cell.row, cell.col, cmd) else {
        if cmd == TableCmd::DelCol {
            ed.notice = Some("ほかの列の内容を保てないため、列を削除しませんでした".to_string());
        }
        return false;
    };
    land_cell(ed, st, range, new, CellAt { table: cell.table, row: r, col: c }, Caret::End)
}

/// 書き換えた全文 `new` の、表のセル `cell` の編集の状態にする
fn land_cell(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, new: String, cell: CellAt, caret: Caret) -> bool {
    let doc = crate::markdown::parse(&new);
    let Some(t) = tableops::find_table(&doc.blocks, cell.table) else { return false };
    let Some(cb) = tableops::cell_block(t, cell.row, cell.col) else { return false };
    let Some(mut a) = Active::from_block(cb, &new, caret) else { return false };
    a.cell = Some(cell);
    a.focus_req = true;
    let start = cb.src.start;
    *range = Some(cb.src.clone());
    ed.set_text(new, CommitKind::Point, start);
    *st = a;
    true
}

/// 表のセルの範囲への、行・列の追加と削除・寄せ。寄せのときは範囲を選んだまま
fn range_table(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, sel: TSel, cmd: TableCmd) -> bool {
    let Some((new, (r, c))) = tableops::apply_range(ed.cur_text(), sel.table, sel.rows(), sel.cols(), cmd) else {
        if cmd == TableCmd::DelCol {
            ed.notice = Some("ほかの列の内容を保てないため、列を削除しませんでした".to_string());
        }
        return false;
    };
    let keep = matches!(cmd, TableCmd::Align(_)).then_some(sel);
    let (r, c) = if keep.is_some() { sel.anchor } else { (r, c) };
    if !land_cell(ed, st, range, new, CellAt { table: sel.table, row: r, col: c }, Caret::End) {
        return false;
    }
    st.tsel = keep;
    true
}

/// 範囲を書き換えた全文 `new` で、範囲を選んだまま `anchor` のセルの編集の状態にする
fn land_range(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, new: String, sel: TSel) -> bool {
    let cell = CellAt { table: sel.table, row: sel.anchor.0, col: sel.anchor.1 };
    if !land_cell(ed, st, range, new, cell, Caret::End) {
        return false;
    }
    st.tsel = Some(sel);
    true
}

/// 表のセルの範囲のすべてのセルに、書式を付ける (すべてのセルが持っていれば外す)
fn range_format(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, sel: TSel, cmd: FormatCmd) -> bool {
    let attr = match cmd {
        FormatCmd::Bold => Attr::Strong,
        FormatCmd::Italic => Attr::Emph,
        FormatCmd::Strike => Attr::Strike,
        FormatCmd::Code => Attr::Code,
        _ => return false,
    };
    let text = ed.cur_text().to_string();
    let doc = crate::markdown::parse(&text);
    let Some(t) = tableops::find_table(&doc.blocks, sel.table) else { return false };
    let ((r0, r1), (c0, c1)) = (sel.rows(), sel.cols());
    let mut cells = Vec::new();
    for r in r0..=r1 {
        for c in c0..=c1 {
            if let Some((_, rt)) = tableops::cell_block(t, r, c).and_then(block_rich) {
                if rt.char_len() > 0 {
                    cells.push(((r, c), rt));
                }
            }
        }
    }
    if cells.is_empty() {
        return false;
    }
    let all = cells.iter().all(|(_, rt)| rt.has(0..rt.char_len(), attr));
    let mut conv = st.conv.clone();
    conv.hard_break = rich::HardBreak::Backslash;
    let items: Vec<((usize, usize), String)> = cells
        .into_iter()
        .filter_map(|(at, mut rt)| {
            let n = rt.char_len();
            if rt.has(0..n, attr) != all {
                return None;
            }
            rt.toggle(0..n, attr);
            Some((at, tableops::cell_markdown(&rt.to_markdown(&conv))))
        })
        .collect();
    let Some(new) = tableops::write_cells(&text, sel.table, &items) else {
        ed.notice = Some("表のほかのセルや原文を保てないため、書式の変更を反映しませんでした".to_string());
        return false;
    };
    land_range(ed, st, range, new, sel)
}

/// 表のセルの範囲の文字 (書式なし) を、TSV (Excel などに貼り付けられる形) にする
fn range_tsv(text: &str, sel: TSel) -> Option<String> {
    let doc = crate::markdown::parse(text);
    let t = tableops::find_table(&doc.blocks, sel.table)?;
    let ((r0, r1), (c0, c1)) = (sel.rows(), sel.cols());
    let rows: Vec<String> = (r0..=r1)
        .map(|r| {
            (c0..=c1)
                .map(|c| {
                    tableops::cell_block(t, r, c)
                        .and_then(block_rich)
                        .map(|(_, rt)| tableops::tsv_quote(&rich_plain(&rt)))
                        .unwrap_or_default()
                })
                .collect::<Vec<_>>()
                .join("\t")
        })
        .collect();
    Some(rows.join("\r\n"))
}

/// 表だけを除いた構造と、実際に行を取り除いた後の解析結果を照合する。
/// 表と一緒に空になる入れ物だけを除き、他の段落や子項目の所属は変えない。
fn table_cut_preserves_others(ed: &EdRt, table: usize, removed: &Range<usize>, new: &str) -> bool {
    fn omit(blocks: &mut Vec<Block>, table: usize, removed: &Range<usize>) {
        blocks.retain_mut(|b| {
            if !b.src.contains(&table) {
                return true;
            }
            match &mut b.kind {
                BlockKind::Table { .. } => b.src.start != table,
                BlockKind::Quote { blocks } => {
                    omit(blocks, table, removed);
                    !blocks.is_empty()
                }
                BlockKind::List { items, .. } => {
                    items.retain_mut(|item| {
                        if !item.src.contains(&table) {
                            return true;
                        }
                        omit(&mut item.blocks, table, removed);
                        !item.blocks.is_empty() || !removed.contains(&item.src.start)
                    });
                    !items.is_empty()
                }
                _ => true,
            }
        });
    }
    let mut expected = ed.blocks.to_vec();
    omit(&mut expected, table, removed);
    let after = crate::markdown::parse(new);
    expected.iter().map(|b| msel::shape(&b.kind)).eq(after.blocks.iter().map(|b| msel::shape(&b.kind)))
        && crate::markdown::parse::ref_defs(ed.cur_text()) == crate::markdown::parse::ref_defs(new)
}

/// 表のセルの範囲のコピー (タブ区切り・HTML・Markdown)
fn table_copy(ed: &EdRt, sel: TSel, cut: bool) -> Option<(TableCopy, Option<Range<usize>>)> {
    let text = ed.cur_text();
    let clip = tableops::range_clip(text, sel.table, sel.rows(), sel.cols())?;
    // 専用形式を書けず TSV だけになった場合に失われる非表示列があれば、切り取らない。
    if cut && (clip.has_hidden_columns() || clip.source.is_some() != is_whole(ed, sel)) {
        return None;
    }
    // 表全体は削除する範囲そのものを専用形式に入れる。直前の空行は文書に残す。
    let remove = if cut && clip.source.is_some() {
        let table = tableops::find_table(ed.blocks, sel.table)?;
        let start = ops::line_start(text, table.src.start);
        let end = text.len() - text.get(table.src.end..)?.trim_start_matches(['\r', '\n']).len();
        Some(start..end)
    } else {
        None
    };
    let md = match &remove {
        Some(r) => {
            let raw = text.get(r.clone())?;
            if raw.trim_end_matches(['\r', '\n']).lines().count() != clip.source.as_ref()?.len() {
                return None;
            }
            raw.to_string()
        }
        None => clip.markdown("", "\r\n"),
    };
    if md.contains('\0') || (clip.source.is_some() && !tableops::TableClip::from_markdown(&md)?.same_table(&clip)) {
        return None;
    }
    let copy = TableCopy {
        tsv: range_tsv(text, sel)?,
        html: tableops::range_html(text, sel.table, sel.rows(), sel.cols())?,
        md,
    };
    Some((copy, remove))
}

/// 範囲が表のすべてのセルか
fn is_whole(ed: &EdRt, sel: TSel) -> bool {
    let (nr, nc) = table_dims(ed, sel.table);
    nr > 0 && nc > 0 && sel.rows() == (0, nr - 1) && sel.cols() == (0, nc - 1)
}

/// 表を消す (最上位の表だけ)。消した後は、その位置の空の段落を編集する
fn remove_table(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, sel: TSel) -> bool {
    let Some(src) = ed.blocks.iter().find(|b| b.src.start == sel.table && matches!(b.kind, BlockKind::Table { .. })).map(|b| b.src.clone())
    else {
        return false;
    };
    let (new, pos) = rich::remove_block_source(ed.cur_text(), src);
    finish_table_removal(ed, st, range, new, pos);
    true
}

fn finish_table_removal(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, new: String, pos: usize) {
    ed.set_text(new, CommitKind::Point, pos);
    let mut a = Active::phantom(pos, None);
    a.focus_req = true;
    *st = a;
    *range = None;
}

/// 新しい表 (空のセル) を `pos` に入れ、最初のセルの編集に移る
fn insert_table(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, rows: usize, cols: usize, pos: Option<usize>) -> bool {
    let Some(pos) = pos else { return false };
    let eol = if ed.cur_text().contains("\r\n") { "\r\n" } else { "\n" };
    let clip = tableops::TableClip { original: None, source: None, aligns: Vec::new(), cells: vec![vec![String::new(); cols.max(1)]; rows.max(1)] };
    let (new, r) = rich::insert_block_source(ed.cur_text(), pos, &clip.markdown("", eol));
    land_cell(ed, st, range, new, CellAt { table: r.start, row: 0, col: 0 }, Caret::End)
}

/// 表の (行の数, 列の数) (葉から数える)
fn table_dims(ed: &EdRt, table: usize) -> (usize, usize) {
    ed.leaves.iter().filter_map(|l| cell_of(l.kind)).filter(|c| c.table == table).fold((0, 0), |(r, c), x| {
        (r.max(x.row + 1), c.max(x.col + 1))
    })
}

/// 表の (行, 列) のセルの葉の番号
fn cell_leaf(ed: &EdRt, table: usize, row: usize, col: usize) -> Option<usize> {
    ed.leaves.iter().position(|l| l.editable && cell_of(l.kind) == Some(CellAt { table, row, col }))
}

fn clear_range(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, sel: TSel) -> bool {
    let changed = tableops::clear_cells(ed.cur_text(), sel.table, sel.rows(), sel.cols())
        .is_some_and(|new| land_range(ed, st, range, new, sel));
    if !changed && ed.leaves.iter().any(|l| {
        !l.src.is_empty() && cell_of(l.kind).is_some_and(|c| c.table == sel.table && sel.contains(c.row, c.col))
    }) {
        ed.notice = Some("表のほかのセルや原文を保てないため、セルの内容を消去しませんでした".to_string());
    }
    changed
}

/// 表のセルの編集中の、範囲の選択のキー (Shift+矢印で範囲を広げる。範囲があるときの Delete・コピー・切り取りなど)。
/// 扱ったキーは入力から取り除く。原文を書き換えたら true
fn range_keys(ctx: &egui::Context, ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, cell: CellAt, ctl: &Ctl) -> bool {
    use egui::{Event, Key};
    enum K {
        Extend(i64, i64),
        /// `back`: BackSpace (表のすべてを選んでいれば、表を消す)
        Clear { back: bool },
        Copy { cut: bool },
        Collapse,
    }
    let multi = st.tsel.is_some();
    let paste_whole = st.tsel.is_some_and(|s| is_whole(ed, s)) && matches!(&ed.paste, Some(PasteAction::Fill(c)) if c.needs_source());
    let mut ks = Vec::new();
    ctx.input_mut(|i| {
        i.events.retain(|e| {
            let (k, eat) = match e {
                Event::Key { key, pressed: true, modifiers: m, .. } => {
                    let shift = m.shift && !m.command && !m.alt;
                    let plain = !m.shift && !m.command && !m.alt;
                    match key {
                        Key::ArrowUp if shift => (Some(K::Extend(-1, 0)), true),
                        Key::ArrowDown if shift => (Some(K::Extend(1, 0)), true),
                        Key::ArrowLeft if shift && (multi || ctl.caret == 0) => (Some(K::Extend(0, -1)), true),
                        Key::ArrowRight if shift && (multi || ctl.caret == ctl.len) => (Some(K::Extend(0, 1)), true),
                        Key::Delete | Key::Backspace if plain && multi => (Some(K::Clear { back: *key == Key::Backspace }), true),
                        Key::ArrowUp | Key::ArrowDown | Key::ArrowLeft | Key::ArrowRight | Key::Escape if plain && multi => {
                            (Some(K::Collapse), true)
                        }
                        Key::Enter | Key::Tab if multi => (Some(K::Collapse), false),
                        _ => (None, false),
                    }
                }
                Event::Copy if multi => (Some(K::Copy { cut: false }), true),
                Event::Cut if multi => (Some(K::Copy { cut: true }), true),
                Event::Paste(_) if multi && matches!(ed.paste, Some(PasteAction::Clear)) => (Some(K::Clear { back: false }), true),
                Event::Paste(_) if paste_whole => (None, false),
                Event::Text(_) | Event::Paste(_) if multi => (Some(K::Collapse), false),
                _ => (None, false),
            };
            if let Some(k) = k {
                ks.push(k);
            }
            !eat
        })
    });
    let mut changed = false;
    for k in ks {
        let sel = st.tsel;
        match k {
            K::Extend(dr, dc) => {
                let (nr, nc) = table_dims(ed, cell.table);
                let s = sel.unwrap_or(TSel { table: cell.table, anchor: (cell.row, cell.col), focus: (cell.row, cell.col) });
                let f = (
                    (s.focus.0 as i64 + dr).clamp(0, nr.max(1) as i64 - 1) as usize,
                    (s.focus.1 as i64 + dc).clamp(0, nc.max(1) as i64 - 1) as usize,
                );
                st.tsel = TSel::at(s.table, s.anchor, f);
            }
            K::Clear { back } => {
                if let Some(s) = sel {
                    if back && is_whole(ed, s) && remove_table(ed, st, range, s) {
                        changed = true;
                        break;
                    }
                    changed |= clear_range(ed, st, range, s);
                }
            }
            K::Copy { cut } => {
                if let Some(s) = sel {
                    let Some((copy, remove)) = table_copy(ed, s, cut) else {
                        ed.notice = Some(if cut {
                            "表の原文を保てないため、切り取りませんでした"
                        } else {
                            "表の原文を保てないため、コピーしませんでした"
                        }.to_string());
                        continue;
                    };
                    if cut {
                        // 表のすべてを切り取ったら、表を消す (一部なら中身を消す)
                        if let Some(r) = remove {
                            let mut new = ed.cur_text().to_string();
                            let raw = Arc::from(&new[r.clone()]);
                            new.replace_range(r.clone(), "");
                            if !table_cut_preserves_others(ed, s.table, &r, &new) {
                                ed.notice = Some("表の外の段落やリストの構造が変わるため、切り取りませんでした".to_string());
                                continue;
                            }
                            ed.copy = Some(copy);
                            finish_table_removal(ed, st, range, new, r.start);
                            st.table_cut = Some(TableCut { pos: r.start, table: s.table, raw });
                            changed = true;
                            break;
                        }
                        changed |= clear_range(ed, st, range, s);
                    }
                    ed.copy = Some(copy);
                }
            }
            K::Collapse => st.tsel = None,
        }
    }
    if multi || st.tsel.is_some() {
        ctx.request_repaint();
    }
    changed
}

/// 貼り方は共通の規則で決定済み。ここでは書き戻しと再解析だけを行う。
fn apply_paste(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, top_end: Option<usize>, ctl: &Ctl) -> bool {
    let Some(action) = ed.paste.take() else { return false };
    match action {
        PasteAction::Text(_) => false,
        PasteAction::Document(md) => paste_blocks(ed, st, range, &md, ctl),
        PasteAction::Clear => {
            let Some(c) = st.cell else { return false };
            clear_range(ed, st, range, TSel { table: c.table, anchor: (c.row,c.col), focus: (c.row,c.col) });
            true
        }
        PasteAction::Fill(ref clip) => {
            let Some(cell) = st.cell else { return false };
            if clip.needs_source() {
                // セル単位では写せない原文は、表全体を選んだときだけまとめて差し替える。
                let applied = st.tsel.filter(|s| is_whole(ed, *s))
                    .and_then(|s| tableops::replace_whole(ed.cur_text(), s.table, clip))
                    .is_some_and(|new| shape_of(&new) == shape_of(ed.cur_text())
                        && land_cell(ed, st, range, new, CellAt { table: cell.table, row: 0, col: 0 }, Caret::End));
                if !applied {
                    ed.notice = Some("表示されていない列や行末の原文を保つため、表の外に貼り付けてください".to_string());
                }
                return true;
            }
            let result = tableops::fill_cells(ed.cur_text(), cell.table, cell.row, cell.col, &clip.cells);
            let applied = result.is_some_and(|(new, _)| {
                shape_of(&new) == shape_of(ed.cur_text()) && land_cell(ed, st, range, new, cell, Caret::End)
            });
            if !applied {
                ed.notice = Some("表のほかのセルや文書の構造が変わるおそれがあるため、貼り付けませんでした".to_string());
            }
            // 拒否した貼り付けもここで消費し、通常の文字入力に回さない。
            return true;
        }
        PasteAction::Replace(ref clip) => {
            let Anchor::Block(start) = st.anchor else { return false };
            let single = ed.blocks.len() == 1 && ed.blocks[0].src.start == start
                && matches!(ed.blocks[0].kind, BlockKind::Paragraph { .. } | BlockKind::Heading { .. });
            let selection = MSel { anchor: MPos {leaf:start, ch:0}, focus: MPos {leaf:start, ch:ctl.len}, dragging:false, all:false };
            // 単一段落の全文選択でも非表示の参照定義は消さない。
            let visible = !single || (ed.cur_text()[..start].trim().is_empty()
                && ed.cur_text()[ed.blocks[0].src.end..].trim().is_empty());
            if let Some(active) = visible.then(|| ed.paste_selected_table((!single).then_some(selection), clip, range)).flatten() {
                *st = active;
            } else {
                ed.notice = Some("原文や選択範囲の外の内容を保てないため、貼り付けませんでした".to_string());
            }
            true
        }
        PasteAction::Insert(ref clip) => {
            let applied = top_end.is_some_and(|pos| {
                // 元の位置なら、通常の挿入で空行を増減せず、親の記号と字下げも含めて戻す。
                if let Some(cut) = &st.table_cut {
                    if cut.pos == pos && matches!(st.anchor, Anchor::New(_)) && clip.original.as_deref() == Some(&*cut.raw) {
                        let mut new = ed.cur_text().to_string();
                        new.insert_str(pos, &cut.raw);
                        let cell = CellAt { table: cut.table, row: 0, col: 0 };
                        let restored = tableops::range_clip(&new, cell.table, (0, clip.cells.len().saturating_sub(1)), (0, clip.ncol() - 1));
                        return restored.is_some_and(|t| t.same_table(clip)) && land_cell(ed, st, range, new, cell, Caret::End);
                    }
                }
                let eol = if ed.cur_text().contains("\r\n") { "\r\n" } else { "\n" };
                let (new, r) = rich::insert_block_source(ed.cur_text(), pos, &clip.markdown("", eol));
                land_cell(ed, st, range, new, CellAt { table: r.start, row: 0, col: 0 }, Caret::End)
            });
            if !applied {
                ed.notice = Some("表の原文を保てないため、貼り付けませんでした".to_string());
            }
            return true;
        }
    }
}

/// 表のセルの間の移動。`down`: 下のセルへ (`add` なら、最後の行では行を足す)。
/// 移る先が表の外なら、表の前・後ろの葉へ
#[derive(Clone, Copy, PartialEq, Eq)]
enum CellMove {
    Up,
    Down { add: bool },
    Next,
    Prev,
}

fn cell_move(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, cell: CellAt, mv: CellMove) {
    let table_leaves: Vec<usize> = ed
        .leaves
        .iter()
        .enumerate()
        .filter(|(_, l)| matches!(l.kind, LeafKind::Cell { table, .. } if table == cell.table))
        .map(|(i, _)| i)
        .collect();
    let at = |r: usize, c: usize| -> Option<usize> {
        // その行にその列のセルがなければ、その行の最後のセル
        let row: Vec<(usize, usize)> = table_leaves
            .iter()
            .filter_map(|&i| match ed.leaves[i].kind {
                LeafKind::Cell { row, col, .. } if row == r && ed.leaves[i].editable => Some((col, i)),
                _ => None,
            })
            .collect();
        row.iter().find(|(k, _)| *k == c).or_else(|| row.iter().filter(|(k, _)| *k < c).last()).map(|(_, i)| *i)
    };
    let last_row = table_leaves.iter().filter_map(|&i| cell_of(ed.leaves[i].kind)).map(|c| c.row).max().unwrap_or(0);
    let (first, last) = (table_leaves.first().copied(), table_leaves.last().copied());
    let cur = table_leaves.iter().copied().find(|&i| cell_of(ed.leaves[i].kind) == Some(cell));
    let go = |ed: &mut EdRt, idx: Option<usize>, caret: Caret| {
        if let Some(j) = idx {
            ed.trans = Some(Trans::Activate { idx: j, caret });
        }
    };
    match mv {
        CellMove::Up if cell.row > 0 => go(ed, at(cell.row - 1, cell.col), Caret::End),
        CellMove::Up => {
            let j = first.and_then(|f| f.checked_sub(1)).and_then(|f| ed.find_editable(Some(f), -1));
            let top = first.map(|f| ed.leaves[f].top);
            ed.arrow_to(top, 0, j, -1);
        }
        CellMove::Down { .. } if cell.row < last_row => go(ed, at(cell.row + 1, cell.col), Caret::End),
        CellMove::Down { add: true } => {
            let row = last_row;
            let _ = table_edit(ed, st, range, CellAt { row, ..cell }, TableCmd::RowBelow);
        }
        CellMove::Down { add: false } => {
            // 表の後ろに編集できる段落がない・すぐ後ろが固いブロック: 表 (を含む最上位のブロック) の後ろに空の段落を作る
            let j = last.and_then(|l| ed.find_editable(Some(l + 1), 1));
            let top = last.map(|l| ed.leaves[l].top);
            ed.arrow_to(top, 0, j, 1);
        }
        CellMove::Next => match cur.filter(|&c| Some(c) != last) {
            Some(c) => go(ed, Some(c + 1), Caret::End),
            None => {
                let _ = table_edit(ed, st, range, CellAt { row: last_row, col: 0, ..cell }, TableCmd::RowBelow);
            }
        },
        CellMove::Prev => {
            if let Some(c) = cur.filter(|&c| Some(c) != first) {
                go(ed, Some(c - 1), Caret::End);
            }
        }
    }
}

/// コードブロックの中身・言語の欄を原文へ書き戻す
fn sync_code(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, kind: CommitKind) {
    let Some(rg) = range.clone() else { return };
    let Some(code) = st.code.as_mut() else { return };
    let info = (code.lang != code.lang_synced).then(|| code.lang.clone());
    let (new, r) = ops::write_code(ed.cur_text(), &rg, &st.prefix, &st.buf, info.as_deref());
    if new != ed.cur_text() {
        ed.set_text(new, kind, r.start);
    }
    code.synced = st.buf.clone();
    code.lang_synced = code.lang.clone();
    st.last_src = slice(ed.cur_text(), &r).to_string();
    *range = Some(r);
}

/// 編集中の葉を、いまの原文を解析し直して調べた結果
struct Fresh {
    doc: MdDoc,
    leaves: Vec<Leaf>,
    i: usize,
}

impl Fresh {
    fn leaf(&self) -> &Leaf {
        &self.leaves[self.i]
    }
}

fn fresh(ed: &EdRt, st: &Active) -> Option<Fresh> {
    let start = match st.anchor {
        Anchor::Block(s) | Anchor::Empty(s) => s,
        _ => return None,
    };
    let mut f = fresh_at(ed, start)?;
    if let Some(c) = st.cell {
        f.i = f.leaves.iter().position(|l| cell_of(l.kind) == Some(c))?;
    }
    Some(f)
}

fn fresh_at(ed: &EdRt, start: usize) -> Option<Fresh> {
    let doc = crate::markdown::parse(ed.cur_text());
    let base = ed.base_dir.as_deref();
    let leaves = ops::collect_leaves(&doc.blocks, &|b| eligible(b, base));
    let i = leaves.iter().position(|l| l.src.start == start)?;
    Some(Fresh { doc, leaves, i })
}

/// 文書全体のブロックの構造 (種類と入れ子だけ。段落と見出しは同じ扱い)。
/// 書き換えのあとで、編集したブロック以外の構造が変わっていないかの確かめに使う
fn shape_of(text: &str) -> Vec<u8> {
    fn walk(blocks: &[Block], out: &mut Vec<u8>) {
        for b in blocks {
            match &b.kind {
                BlockKind::Heading { .. } | BlockKind::Paragraph { .. } => out.push(b'p'),
                BlockKind::Code { .. } => out.push(b'c'),
                BlockKind::Quote { blocks } => {
                    out.push(b'q');
                    walk(blocks, out);
                    out.push(b')');
                }
                BlockKind::List { ordered, items, .. } => {
                    out.push(if *ordered { b'o' } else { b'l' });
                    for it in items {
                        out.push(b'i');
                        walk(&it.blocks, out);
                        out.push(b')');
                    }
                    out.push(b')');
                }
                BlockKind::Table { .. } => out.push(b't'),
                BlockKind::Rule => out.push(b'r'),
                BlockKind::Math { .. } => out.push(b'm'),
                BlockKind::Html { .. } => out.push(b'h'),
                BlockKind::Footnote { blocks, .. } => {
                    out.push(b'f');
                    walk(blocks, out);
                    out.push(b')');
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(&crate::markdown::parse(text).blocks, &mut out);
    out
}

/// 空の項目の行 (`start` が印の位置) を書いたままだと、前の段落の続きや見出しの下線として読まれてしまうとき:
/// その行を原文から外し、行があった位置の「まだ原文にない項目」として編集を続ける
/// (最初の文字を打つと、項目の行を書き戻す)。子がある項目は外せないので false
fn ghost_land(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, text: &str, start: usize) -> bool {
    let Some(m) = ops::parse_marker(text, start) else { return false };
    let ls = ops::line_start(text, start);
    let le = ops::line_end(text, start);
    let col = start - ls;
    // 次の行がもっと深く字下げされていれば、子がある
    if le < text.len() {
        let next = &text[le + 1..];
        let nl = next.find('\n').map_or(next.len(), |i| i);
        let line = &next[..nl];
        let lead = line.bytes().take_while(|&b| matches!(b, b' ' | b'>')).count();
        if !line.trim().is_empty() && lead > col {
            return false;
        }
    }
    // 先頭の項目になるので、番号付きは 1 にそろえる (1 以外は、段落に割り込めない)
    let marker = if m.ordered { format!("1{}", m.delim) } else { text[start..start + m.marker_len].to_string() };
    let rest = text[start + m.marker_len..start + m.eol_at].to_string();
    let mut head = format!("{}{}{}", &text[ls..start], marker, rest);
    if !head.ends_with([' ', '\t']) {
        head.push(' ');
    }
    let cut_end = (le + 1).min(text.len());
    let new = format!("{}{}", &text[..ls], &text[cut_end..]);
    // 外すと、後ろの項目が上の段落に取り込まれたり、見出しが増えたりするなら、書き換えない
    let (before, after) = (items_and_headings(ed.cur_text()), items_and_headings(&new));
    if after.0 + 1 < before.0 || after.1 > before.1 {
        return false;
    }
    // 前の葉 (この行の前にある、編集できる段落) の後ろに置く
    let doc = crate::markdown::parse(&new);
    let base = ed.base_dir.as_deref();
    let leaves = ops::collect_leaves(&doc.blocks, &|b| eligible(b, base));
    let Some(after) = leaves
        .iter()
        .filter(|l| l.src.start < ls && l.editable && l.kind != LeafKind::EmptyItem && !l.is_top())
        .max_by_key(|l| l.src.start)
        .map(|l| l.src.start)
    else {
        return false;
    };
    let prefix = ops::prefix_for(&head, head.len());
    let mut a = Active::phantom_in(ls, after, prefix);
    a.ghost = Some(Ghost { head, eol: le < text.len(), ordered: m.ordered, num: 1, task: m.box_at.is_some() });
    ed.set_text(new, CommitKind::Point, ls);
    *st = a;
    *range = None;
    true
}

/// 本文の中の、リストの項目の数と見出しの数
fn items_and_headings(text: &str) -> (usize, usize) {
    fn count(blocks: &[Block], n: &mut (usize, usize)) {
        for b in blocks {
            match &b.kind {
                BlockKind::Heading { .. } => n.1 += 1,
                BlockKind::Quote { blocks } | BlockKind::Footnote { blocks, .. } => count(blocks, n),
                BlockKind::List { items, .. } => {
                    n.0 += items.len();
                    items.iter().for_each(|i| count(&i.blocks, n));
                }
                _ => {}
            }
        }
    }
    let mut n = (0, 0);
    count(&crate::markdown::parse(text).blocks, &mut n);
    n
}

/// CommonMark では項目にならない空の子の項目 (`start` が印の位置) を、行を外さずに残すか:
/// ソースで作って前からある行 (印の種類や字下げだけを変えたとき) と、
/// 外すと、後ろの項目が上の段落に取り込まれたり、上の項目を見出しに変えたりする行
fn keeps_soft_item(old: &str, new: &str, start: usize) -> bool {
    let ls = ops::line_start(new, start);
    let nth = new[..ls].matches('\n').count();
    if old.matches('\n').count() == new.matches('\n').count() {
        let at = old.split_inclusive('\n').take(nth).map(str::len).sum::<usize>();
        let lead = old[at..].bytes().take_while(|b| matches!(b, b' ' | b'\t' | b'>')).count();
        if crate::markdown::parse::soft_empty_item(old, at + lead) {
            return true;
        }
    }
    // 行を外した後に、ほかの項目と見出しがそのまま残るか
    let le = ops::line_end(new, start);
    let without = format!("{}{}", &new[..ls], &new[(le + 1).min(new.len())..]);
    let (with, without) = (items_and_headings(new), items_and_headings(&without));
    with != (without.0 + 1, without.1)
}

/// 書き換えた全文 `new_text` を、`landing` の場所の編集の状態にして反映する。
/// 着地点が見つからない (書き換えが期待どおりに解析されない) ときは何もしないで false
fn land(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, new_text: String, landing: Landing) -> bool {
    // 新しい書き換え: 記法の自動変換のやり直しは、もうしない
    st.auto_redo = None;
    let doc = crate::markdown::parse(&new_text);
    let (next, rg, at): (Option<Active>, Option<Range<usize>>, usize) = match landing {
        Landing::Block { start, caret } => match ops::find_block(&doc.blocks, start) {
            Some(b) => (Active::from_block(b, &new_text, caret), Some(b.src.clone()), start),
            None => (None, None, start),
        },
        Landing::EmptyItem { start } => {
            let ok = ops::collect_leaves(&doc.blocks, &|_| true)
                .iter()
                .any(|l| l.kind == LeafKind::EmptyItem && l.src.start == start);
            if !ok || (crate::markdown::parse::soft_empty_item(&new_text, start) && !keeps_soft_item(ed.cur_text(), &new_text, start)) {
                return ghost_land(ed, st, range, &new_text, start);
            }
            (Some(Active::empty_item(start)), None, start)
        }
        Landing::Phantom { pos } => (Some(Active::phantom(pos, None)), None, pos),
        Landing::PhantomIn { pos, after } => match ops::find_nested(&doc.blocks, after) {
            Some(_) => (Some(Active::phantom_in(pos, after, ops::prefix_for(&new_text, after))), None, pos),
            None => (None, None, pos),
        },
    };
    let Some(next) = next else { return false };
    ed.set_text(new_text, CommitKind::Point, at);
    *st = next;
    *range = rg;
    true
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
                st.set_level(new);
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
                let cur = st.rich.style_at(s..e).link.as_deref().unwrap_or_default().to_string();
                st.link_popup = Some(LinkPopup { url: cur.clone(), orig: cur, range: (s, e), first: true });
            }
            false
        }
        _ => false,
    }
}

/// 文字の位置 `pos` (の前後) にあるリンクの範囲
fn link_run_at(r: &RichText, pos: usize) -> Option<(usize, usize)> {
    let styles = r.styles();
    // 行き先と題の組で 1 つのリンクとみなす (隣り合う、行き先が同じで題が違うリンクを分ける)
    let at = |i: usize| styles.get(i).and_then(|s| s.link.clone().map(|l| (l, s.link_title.clone())));
    let link = at(pos).or_else(|| pos.checked_sub(1).and_then(at))?;
    let same = |i: usize| at(i).as_ref() == Some(&link);
    let mut s = pos.min(styles.len());
    while s > 0 && same(s - 1) {
        s -= 1;
    }
    let mut e = pos.min(styles.len());
    while e < styles.len() && same(e) {
        e += 1;
    }
    (s < e).then_some((s, e))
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
            let r = crate::ime::undo_whole(ui, |ui| ui.add(egui::TextEdit::singleline(&mut p.url).desired_width(320.0)));
            if p.first {
                r.request_focus();
                p.first = false;
            }
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.horizontal(|ui| {
                if ui.button("OK").clicked() || enter {
                    // 変えていないかは、整える前の値で比べる
                    result = Some(Some(if p.url == p.orig { p.url.clone() } else { p.url.trim().to_string() }));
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

/// 見出しの段階 (段落なら `None`) に応じた文字の基準
fn base_for(cx: &Cx, level: Option<u8>) -> Base {
    let size = cx.th.size;
    match level {
        Some(l) => Base { size: heading_size(size, l, cx.th.ppp), color: if l >= 6 { cx.th.weak } else { cx.th.strong }, bold: true },
        None => Base { size, color: cx.th.text, bold: false },
    }
}

/// 編集中の描画の場所
enum At<'b> {
    /// 原文にある段落・見出し
    Leaf { li: usize, block: &'b Block },
    /// 本文のない項目
    Empty { li: usize },
    /// まだ原文にない空の段落
    Slot,
}

/// 編集できる葉 (段落・見出し・コードブロック) を、編集できる形で描く。編集の対象でなければ false (呼び出し側が通常どおり描く)
pub(super) fn render_editable(cx: &mut Cx, ui: &mut egui::Ui, b: &Block, id: egui::Id) -> bool {
    let Some(ed) = cx.ed.as_ref() else { return false };
    let Some(&li) = ed.by_start.get(&b.src.start) else { return false };
    let leaf_kind = ed.leaves[li].kind;
    let is_active = ed.active_leaf == Some(li);
    match (&b.kind, leaf_kind) {
        (BlockKind::Code { .. }, LeafKind::Code) => {
            if is_active {
                active_code(cx, ui, b, li, id);
            } else {
                passive_code(cx, ui, b, li, id);
            }
            true
        }
        (BlockKind::Paragraph { inlines }, LeafKind::Para) | (BlockKind::Heading { inlines, .. }, LeafKind::Heading(_)) => {
            let level = match &b.kind {
                BlockKind::Heading { level, .. } => Some(*level),
                _ => None,
            };
            let base = base_for(cx, level);
            let top = ui.cursor().top();
            if is_active {
                if let Some(resp) = active_block(cx, ui, At::Leaf { li, block: b }, base, level) {
                    let img = cx.ed.as_ref().and_then(|e| e.st.as_ref()).and_then(|a| a.img_hover);
                    menu_on(cx, &resp, li, img);
                }
            } else {
                passive_block(cx, ui, b, li, base);
            }
            if let Some(l) = level {
                heading_tail(cx, ui, l, inlines, top);
            }
            true
        }
        _ => false,
    }
}

/// 原文から外した空の項目を、印 (箇条書きの点・番号・チェックボックス) つきで描く
fn render_ghost(cx: &mut Cx, ui: &mut egui::Ui, g: &Ghost) {
    let size = cx.th.size;
    let font = FontId::new(size, cx.th.family.clone());
    let label = format!("{}.", g.num);
    let marker_w = if g.ordered {
        ui.fonts(|f| f.layout_no_wrap(label.clone(), font.clone(), Color32::WHITE).size().x)
    } else {
        0.0
    };
    let margin = (size * 1.5).max(marker_w + size * 0.7);
    let ppp = ui.ctx().pixels_per_point();
    let depth: usize = ui.data(|d| d.get_temp(egui::Id::new("md_list_depth"))).unwrap_or(0);
    let shape = [MarkerShape::Disc, MarkerShape::Ring, MarkerShape::Square][depth % 3];
    let top = ui.cursor().top();
    let right = ui.cursor().left() + margin - size * 0.4;
    let outer = (cx.first_line_center.take(), cx.capture_first_line);
    cx.capture_first_line = true;
    let base = base_for(cx, None);
    egui::Frame::none().inner_margin(egui::Margin { left: margin, ..Default::default() }).show(ui, |ui| {
        let _ = active_block(cx, ui, At::Slot, base, None);
    });
    let center_y = cx.first_line_center.take().unwrap_or(snap_pos(egui::pos2(0.0, top), ppp).y + default_first_line_center(ui.ctx(), size, &cx.th.family));
    (cx.first_line_center, cx.capture_first_line) = outer;
    if g.task {
        paint_checkbox(ui, checkbox_rect(right, center_y, size, ppp), false, &cx.th);
    } else if g.ordered {
        let galley = ui.fonts(|f| f.layout_no_wrap(label, font, cx.th.text));
        let c = glyph_ink_center(&galley).unwrap_or(galley.size().y / 2.0);
        let pos = snap_pos(egui::pos2(right - galley.size().x, center_y - c), ppp);
        ui.painter().galley(pos, galley, cx.th.text);
    } else {
        let center = egui::pos2(right - size * 0.2, center_y);
        ui.painter().add(marker_shape(shape, center, size, cx.th.text));
    }
}

/// 空の段落 (まだ原文にない) を、挿入位置に描く
/// 開始位置が `start` の水平線 (入れ物の中も探す)
fn find_obj(blocks: &[Block], start: usize) -> Option<&Block> {
    ops::find_nested(blocks, start).filter(|b| is_obj(b))
}

/// クリックで選んで消す「もの」のブロック (水平線・数式・HTML)
fn is_obj(b: &Block) -> bool {
    matches!(b.kind, BlockKind::Rule | BlockKind::Math { .. } | BlockKind::Html { .. })
}

/// もののブロックの呼び名
fn obj_name(b: &Block) -> &'static str {
    match b.kind {
        BlockKind::Math { .. } => "数式",
        BlockKind::Html { .. } => "HTML",
        _ => "水平線",
    }
}

/// 水平線・数式・HTML のブロック (`rect` はクリックを受ける範囲): クリックで選び、選んでいれば Delete・BackSpace で消す。
/// 右クリックのメニューからも消せる
pub(super) fn obj_block(cx: &mut Cx, ui: &mut egui::Ui, b: &Block, rect: egui::Rect) {
    let Some(ed) = cx.ed.as_mut() else { return };
    if !ed.input.editable {
        return;
    }
    let pos = b.src.start;
    let id = ed.key.with(("rule", pos));
    let resp = ui.interact(rect, id, egui::Sense::click());
    ed.rects.push(rect);
    // (egui はクリックを少し外側でも受けるので、すき間のクリックと取り合わないように、範囲の中だけ)
    let inside = resp.interact_pointer_pos().is_some_and(|p| rect.contains(p));
    if (resp.clicked() || resp.secondary_clicked()) && inside {
        ed.trans = Some(Trans::Obj(pos));
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if ed.obj_sel == Some(pos) {
        let v = &ui.visuals().selection;
        ui.painter().rect(rect, 3.0, v.bg_fill.gamma_multiply(0.45), egui::Stroke::new(1.5, v.stroke.color));
        if resp.has_focus() {
            use egui::Key;
            ui.memory_mut(|m| {
                m.set_focus_lock_filter(
                    id,
                    egui::EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: true },
                )
            });
            let key = ui.input_mut(|i| {
                [Key::Delete, Key::Backspace, Key::Escape, Key::ArrowUp, Key::ArrowLeft, Key::ArrowDown, Key::ArrowRight, Key::Enter]
                    .into_iter()
                    .find(|&k| i.consume_key(egui::Modifiers::NONE, k))
            });
            match key {
                Some(Key::Delete | Key::Backspace) => ed.trans = Some(Trans::DeleteObj(pos)),
                Some(Key::Escape) => ed.trans = Some(Trans::Deactivate),
                Some(Key::ArrowUp | Key::ArrowLeft) => ed.obj_arrow(pos, -1),
                Some(Key::ArrowDown | Key::ArrowRight) => ed.obj_arrow(pos, 1),
                // Enter: 水平線の後ろに空の段落
                Some(_) => ed.trans = Some(Trans::Phantom(b.src.end)),
                None => {}
            }
        }
    }
    let name = obj_name(b);
    resp.on_hover_text("クリックで選択 (Delete で削除)・ダブルクリックでソースへ").context_menu(|ui| {
        if ui.button(format!("{name}を削除")).clicked() {
            ed.trans = Some(Trans::DeleteObj(pos));
            ui.close_menu();
        }
    });
}

pub(super) fn render_phantom(cx: &mut Cx, ui: &mut egui::Ui) {
    let size = cx.th.size;
    let Some(ed) = cx.ed.as_ref() else { return };
    let level = ed.st.as_ref().and_then(|a| a.level);
    if let Some(g) = ed.st.as_ref().and_then(|a| a.ghost.clone()) {
        return render_ghost(cx, ui, &g);
    }
    let base = base_for(cx, level);
    let quote_new = ed.st.as_ref().is_some_and(|a| a.quote_new);
    let resp = active_block(cx, ui, At::Slot, base, level);
    if let Some(r) = resp.filter(|_| quote_new) {
        // 引用として作る段落: 引用の縦の線を左に
        let bar = egui::Stroke::new(3.0, cx.th.weak);
        let x = r.rect.left() - 9.0;
        ui.painter().line_segment([egui::pos2(x, r.rect.top()), egui::pos2(x, r.rect.bottom())], bar);
    }
    if let Some(l) = level {
        if l <= 2 {
            ui.add_space(size * 0.3);
            hline(ui);
        }
        ui.add_space(size * 0.2);
    }
}

/// 本文のない項目を描く (読み取りの表示は、クリックして編集に入れる 1 行ぶんの場所)
pub(super) fn render_empty_item(cx: &mut Cx, ui: &mut egui::Ui, item_start: usize) {
    let Some(ed) = cx.ed.as_ref() else { return };
    let Some(&li) = ed.by_start.get(&item_start) else { return };
    let active = ed.active_leaf == Some(li);
    let base = base_for(cx, None);
    if active {
        if let Some(r) = active_block(cx, ui, At::Empty { li }, base, None) {
            if cx.ed.as_ref().is_some_and(|e| e.leaves[li].footnote.is_some()) {
                menu_on(cx, &r, li, None);
            }
        }
        return;
    }
    let h = text_line_h(base.size);
    let (rect, r) = ui.allocate_exact_size(egui::vec2(ui.available_width(), h), egui::Sense::click());
    if r.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Text);
    }
    if cx.ed.as_ref().is_some_and(|e| e.leaves[li].footnote.is_some()) {
        menu_on(cx, &r, li, None);
    }
    let pressed = ui.input(|i| i.pointer.primary_pressed());
    let hit = pressed && r.contains_pointer();
    if let Some(ed) = cx.ed.as_mut() {
        if hit {
            ed.trans = Some(Trans::Activate { idx: li, caret: Caret::Start });
        }
        ed.rects.push(rect);
        ed.content_bottom = ed.content_bottom.max(rect.bottom());
    }
}

/// タスクのチェックボックスのクリック: 原文の `[ ]` ⇔ `[x]` を切り替える (編集中かどうかに関わらず)
pub(super) fn checkbox_click(cx: &mut Cx, ui: &mut egui::Ui, rect: egui::Rect, item_start: usize) {
    let Some(ed) = cx.ed.as_mut() else { return };
    let r = ui.interact(rect.expand(3.0), ui.id().with(("md_task", item_start)), egui::Sense::click());
    if r.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if r.clicked() {
        if let Some(t) = ops::toggle_checkbox(ed.cur_text(), item_start) {
            ed.set_text(t, CommitKind::Point, item_start);
        }
    }
    ed.rects.push(r.rect);
}

/// 行の中央の位置を、リストの印を置くために記録する (項目の最初の段落のとき)
fn capture_center(cx: &mut Cx, ui: &egui::Ui, galley: &Galley, origin: egui::Pos2) {
    if cx.capture_first_line {
        cx.capture_first_line = false;
        if let Some(c) = ref_ink_center(ui.ctx(), galley, &[], 1) {
            cx.first_line_center = Some(snap_pos(origin, ui.ctx().pixels_per_point()).y + c);
        }
    }
}

/// 読み取りの表示 (クリックで編集に入る)
fn passive_block(cx: &mut Cx, ui: &mut egui::Ui, b: &Block, idx: usize, base: Base) {
    let Some((_, rich)) = block_rich(b) else { return };
    let ctx = ui.ctx().clone();
    let env = ImgEnv::new(ui, cx.opts.base_dir.as_deref());
    let mut rj = rich_job(&ctx, Some(&mut *cx.math), &rich, base, &cx.th, Some(&env));
    rj.job.wrap.max_width = ui.available_width();
    let galley = ui.fonts(|f| f.layout_job(rj.job.clone()));
    let bg_idx = rj.marks.iter().any(|m| m.kind == MarkKind::Code).then(|| ui.painter().add(egui::Shape::Noop));
    // 複数の段落の選択の色 (文字の後ろ)
    let sel_slot = cx.ed.as_ref().is_some_and(|e| e.msel.is_some()).then(|| ui.painter().add(egui::Shape::Noop));
    let width = ui.available_width();
    let find_slot = cx.find_slot(ui.painter());
    let label = ui.add(Label::new(galley.clone()).selectable(false));
    // 複数の段落の選択の所は、検索の強調を塗らない (選択の色が見えるように)
    if let Some((a, b, _)) = cx.ed.as_ref().and_then(|e| e.msel_span_len(idx, rich.text.chars().count())) {
        let (a, b) = (rich_to_buf_idx(&rich.text, a), rich_to_buf_idx(&rich.text, b));
        cx.find_cut = (a < b).then_some(((a, b), true));
    }
    cx.find_galley(ui, find_slot, &galley, label.rect.min, &[]);
    capture_center(cx, ui, &galley, label.rect.min);
    // 文字のない右側のクリックも受け取る (行の末尾にカーソルを置く)
    let full = egui::Rect::from_min_size(label.rect.min, egui::vec2(width.max(label.rect.width()), label.rect.height()));
    let r = ui.interact(full, ui.id().with(("md_passive", idx)), egui::Sense::click());
    if r.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Text);
    }
    let imgs = paint_decorations(cx, ui, &galley, label.rect.min, &rj, bg_idx);
    let buf = to_buf(&rich);
    let ptr = ui.input(|i| i.pointer.interact_pos());
    let img_at = img_under(&imgs, &buf, ptr);
    menu_on(cx, &r, idx, img_at);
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
    if let Some(ed) = cx.ed.as_mut() {
        if let Some(slot) = sel_slot {
            msel::paint_span(ui, ed, idx, &galley, label.rect.min, &buf, &rich.text, slot);
        }
        if matches!(ed.leaves[idx].kind, LeafKind::Para | LeafKind::Heading(_)) {
            ed.hits.push(Hit { li: idx, rect: full, origin: label.rect.min, galley: galley.clone(), buf: buf.clone(), text: rich.text.clone() });
        }
    }
    // Shift+クリック (段落を編集中・複数の段落を選んでいるとき) は、選択を広げる (フレームの最後に行う)
    let shift = ui.input(|i| i.modifiers.shift);
    let extend = shift
        && cx.ed.as_ref().is_some_and(|e| {
            e.msel.is_some()
                || e.st.as_ref().is_some_and(|a| a.code.is_none() && a.cell.is_none() && matches!(a.anchor, Anchor::Block(_)))
        });
    // ボタンを押した時点で編集に入る (押したままドラッグすれば、そのまま選択できる)
    let pressed = ui.input(|i| i.pointer.primary_pressed());
    if pressed && !ctrl && !extend && r.contains_pointer() {
        if let Some(p) = ui.input(|i| i.pointer.interact_pos()) {
            let i = buf_to_rich_idx(&buf, galley.cursor_from_pos(p - label.rect.min).ccursor.index);
            if let Some(ed) = cx.ed.as_mut() {
                // 画像の上: その画像を選んで編集に入る
                ed.trans = Some(match img_at {
                    Some(k) => Trans::SelImg { idx, at: k },
                    None => Trans::Press { idx, at: i },
                });
            }
        }
    }
    if let Some(ed) = cx.ed.as_mut() {
        ed.rects.push(r.rect);
        ed.content_bottom = ed.content_bottom.max(r.rect.bottom());
    }
}

/// 装飾 (インラインコードの背景・下線・取り消し線・数式・場所取りの文字) を描く
fn paint_decorations(cx: &mut Cx, ui: &egui::Ui, galley: &Galley, origin: egui::Pos2, rj: &RichJob, bg_idx: Option<egui::layers::ShapeIdx>) -> Vec<(usize, egui::Rect)> {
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
    paint_images(ui, galley, origin, &rj.images)
}

/// 編集中のブロック。編集欄を描いたら、その応答を返す
fn active_block(cx: &mut Cx, ui: &mut egui::Ui, at: At, base: Base, level: Option<u8>) -> Option<egui::Response> {
    let ctx = ui.ctx().clone();
    let Some(mut st) = cx.ed.as_mut().and_then(|e| e.st.take()) else { return None };
    let (te_id, input) = {
        let ed = cx.ed.as_ref().expect("ed");
        (ed.te_id, ed.input)
    };
    if matches!(at, At::Leaf { .. }) && st.level != level {
        st.set_level(level);
    }
    let composing = input.composing;
    let mut range: Option<Range<usize>> = match &at {
        At::Leaf { block, .. } => Some(block.src.clone()),
        _ => None,
    };
    // 検索の一致の記録は、原文のあるブロックだけ
    cx.find_scope(match &at {
        At::Leaf { block, .. } => Some(block.src.start),
        _ => None,
    });
    // 隣の編集できる葉 (矢印キーの移動先)
    // (`from_top`: いまいる最上位のブロック。まだ原文にない最上位の段落なら None、`slot_pos`: その位置)
    let (prev_i, next_i, is_top, list, quote_leaf, from_top, slot_pos) = {
        let ed = cx.ed.as_ref().expect("ed");
        match &at {
            At::Leaf { li, .. } | At::Empty { li } => {
                let l = &ed.leaves[*li];
                let list = l.item.as_ref().filter(|_| l.blk_idx == 0).map(|c| (c.ordered, c.task.is_some()));
                (li.checked_sub(1), Some(li + 1), l.is_top() && !matches!(at, At::Empty { .. }), list, l.quote.is_some(), Some(l.top), 0)
            }
            At::Slot => {
                let pos = match st.anchor {
                    Anchor::New(p) | Anchor::NewIn { pos: p, .. } => p,
                    _ => 0,
                };
                let n = ed.leaves.iter().filter(|l| l.src.start < pos).count();
                let top = match st.anchor {
                    Anchor::NewIn { .. } => ed.blocks.iter().position(|b| b.src.start <= pos && pos <= b.src.end),
                    _ => None,
                };
                (n.checked_sub(1), Some(n), matches!(st.anchor, Anchor::New(_)), None, false, top, pos)
            }
        }
    };
    let has_focus = ui.memory(|m| m.has_focus(te_id));
    // 表を入れる位置: いまの葉を含む最上位のブロックの後ろ (まだ原文にない最上位の段落なら、その位置)
    let top_end = {
        let ed = cx.ed.as_ref().expect("ed");
        match (&at, st.anchor) {
            (_, Anchor::New(p)) => Some(p),
            (At::Leaf { li, .. } | At::Empty { li }, _) => {
                if is_top {
                    range.as_ref().map(|r| r.end)
                } else {
                    ed.blocks.get(ed.leaves[*li].top).map(|b| b.src.end)
                }
            }
            (At::Slot, Anchor::NewIn { pos, .. }) => ed.blocks.iter().find(|b| b.src.start <= pos && pos <= b.src.end).map(|b| b.src.end),
            _ => None,
        }
    };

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
        // 複数の段落の選択を消したあとの、打ち込み・Enter
        if let Some(p) = st.pending.take() {
            let len = st.rich.char_len();
            let c = st.caret.unwrap_or(len).min(len);
            match p {
                Pending::Text(t) => {
                    let (l, r) = st.rich.split_at(c);
                    let mid = RichText::plain(&t);
                    st.rich = RichText::concat(&RichText::concat(&l, &mid), &r);
                    st.buf = to_buf(&st.rich);
                    st.caret = Some(c + mid.char_len());
                    let ed = cx.ed.as_mut().expect("ed");
                    sync_to_source(ed, &mut st, &mut range, CommitKind::Typing);
                    structural = true;
                }
                Pending::Enter => {
                    ctl = Ctl { sel: (c, c), caret: c, len, first_row: false, last_row: false };
                    acts.push(Act::Enter);
                }
                Pending::Format(cmd) => acts.push(Act::Format(cmd)),
                Pending::ImgDelete(k) if image_atom(&st.rich, k).is_some() => {
                    st.rich = RichText::concat(&st.rich.split_at(k).0, &st.rich.split_at(k + 1).1);
                    st.buf = to_buf(&st.rich);
                    st.caret = Some(k);
                    let ed = cx.ed.as_mut().expect("ed");
                    sync_to_source(ed, &mut st, &mut range, CommitKind::Point);
                    structural = true;
                }
                Pending::ImgEdit(k) => {
                    if let Some((_, alt, url)) = image_atom(&st.rich, k) {
                        st.img_popup = Some(ImgPopup { at: k, alt, url, first: true });
                    }
                }
                Pending::ImgDelete(_) => {}
            }
        }
        // 表のセルの範囲の選択 (Shift+矢印・範囲の Delete・コピーなど)
        if let Some(cell) = st.cell.filter(|_| (has_focus || st.had_focus) && st.link_popup.is_none() && st.img_popup.is_none()) {
            let ed = cx.ed.as_mut().expect("ed");
            if range_keys(&ctx, ed, &mut st, &mut range, cell, &ctl) {
                structural = true;
                ctl = cursor_ctl(&ctx, te_id, &st);
            }
        }
        // 小窓が開いている間は、編集欄へのキーを奪わない
        if (has_focus || st.had_focus) && st.link_popup.is_none() && st.img_popup.is_none() {
            if let Some(a) = ctx.input_mut(|i| take_act(i, &ctl, !has_focus, Mode::Rich)) {
                acts.push(a);
            }
        }
        // 脚注の本文の中か・次の葉が脚注の本文か
        let (in_fn, next_fn) = {
            let ed = cx.ed.as_ref().expect("ed");
            let nf = match &at {
                At::Leaf { li, .. } | At::Empty { li } => ed.leaves.get(li + 1).is_some_and(|l| l.footnote.is_some()),
                At::Slot => false,
            };
            (ed.footnote_of(&st).is_some(), nf)
        };
        for act in acts {
            let ed = cx.ed.as_mut().expect("ed");
            // 表のセルの範囲を選んでいるとき: 書式・表の指示は範囲のすべてのセルに
            if let Some(sel) = st.tsel.filter(|_| st.cell.is_some()) {
                let done = match act {
                    Act::Format(FormatCmd::Table(tc)) => {
                        structural |= range_table(ed, &mut st, &mut range, sel, tc);
                        true
                    }
                    Act::Format(f @ (FormatCmd::Bold | FormatCmd::Italic | FormatCmd::Strike | FormatCmd::Code)) => {
                        structural |= range_format(ed, &mut st, &mut range, sel, f);
                        true
                    }
                    Act::Format(FormatCmd::Link) => true,
                    _ => false,
                };
                if done {
                    ctl = cursor_ctl(&ctx, te_id, &st);
                    continue;
                }
            }
            // 表のセル: Enter・Tab はセルの間の移動、上下は上下のセルへ。ブロックの種類を変える指示は使えない
            if let Some(cell) = st.cell {
                let handled = match act {
                    Act::Enter => {
                        structural = true;
                        cell_move(ed, &mut st, &mut range, cell, CellMove::Down { add: true });
                        true
                    }
                    Act::Tab | Act::BackTab => {
                        structural = true;
                        let mv = if act == Act::Tab { CellMove::Next } else { CellMove::Prev };
                        cell_move(ed, &mut st, &mut range, cell, mv);
                        true
                    }
                    Act::Up => {
                        cell_move(ed, &mut st, &mut range, cell, CellMove::Up);
                        true
                    }
                    Act::Down => {
                        cell_move(ed, &mut st, &mut range, cell, CellMove::Down { add: false });
                        true
                    }
                    Act::BackspaceAtStart | Act::DeleteAtEnd => true,
                    Act::Format(FormatCmd::Table(tc)) => {
                        structural = true;
                        table_edit(ed, &mut st, &mut range, cell, tc);
                        true
                    }
                    Act::Format(
                        FormatCmd::Heading(_)
                        | FormatCmd::Bullet
                        | FormatCmd::Numbered
                        | FormatCmd::Task
                        | FormatCmd::Quote
                        | FormatCmd::CodeBlock
                        | FormatCmd::Rule
                        | FormatCmd::InsertTable { .. },
                    ) => true,
                    Act::Ext(_) | Act::SelectAll => true,
                    _ => false,
                };
                if handled {
                    ctl = cursor_ctl(&ctx, te_id, &st);
                    continue;
                }
            }
            match act {
                Act::Undo => {
                    if !auto_revert(ed, &mut st, &mut range) {
                        ed.undo_req = Some(UndoReq::Undo);
                    } else {
                        structural = true;
                    }
                }
                Act::Redo => {
                    if auto_redo(ed, &mut st, &mut range) {
                        structural = true;
                    } else {
                        ed.undo_req = Some(UndoReq::Redo);
                    }
                }
                Act::Escape => ed.trans = Some(Trans::Deactivate),
                Act::Ext(dir) => {
                    // 段落の端での Shift+矢印: 隣の段落まで選ぶ (選び始めは、いまの選択の動かない方の端)
                    if let Anchor::Block(s) = st.anchor {
                        let ch = if ctl.caret == ctl.sel.0 { ctl.sel.1 } else { ctl.sel.0 };
                        ed.msel_req = Some(MReq::Extend { anchor: MPos { leaf: s, ch }, dir });
                    }
                }
                Act::SelectAll => ed.msel_req = Some(MReq::All),
                // 脚注の本文の中: ブロックの種類を変える・入れる指示、脚注の中の脚注は使わない
                Act::Format(
                    FormatCmd::Heading(_)
                    | FormatCmd::Bullet
                    | FormatCmd::Numbered
                    | FormatCmd::Task
                    | FormatCmd::Quote
                    | FormatCmd::CodeBlock
                    | FormatCmd::Rule
                    | FormatCmd::InsertTable { .. }
                    | FormatCmd::Footnote,
                ) if in_fn => {}
                Act::Format(FormatCmd::Footnote) => {
                    structural |= insert_footnote(ed, &mut st, &mut range, &ctl);
                }
                // 脚注の本文の Enter は改行 (段落を分けない)、端の BackSpace・Delete は前後とつながない
                Act::Enter if in_fn => {
                    // Shift+Enter と同じにする (編集欄に改行を入れさせる)
                    if matches!(st.anchor, Anchor::Block(_)) {
                        ctx.input_mut(|i| {
                            i.events.push(egui::Event::Key {
                                key: egui::Key::Enter,
                                physical_key: None,
                                pressed: true,
                                repeat: false,
                                modifiers: egui::Modifiers::SHIFT,
                            })
                        });
                    }
                }
                Act::BackspaceAtStart | Act::Tab | Act::BackTab if in_fn => {}
                Act::DeleteAtEnd if in_fn || next_fn => {}
                Act::Format(cmd) => match cmd {
                    FormatCmd::Footnote => {}
                    FormatCmd::Bullet
                    | FormatCmd::Numbered
                    | FormatCmd::Task
                    | FormatCmd::Quote
                    | FormatCmd::CodeBlock
                    | FormatCmd::Rule => {
                        structural |= block_cmd(ed, &mut st, &mut range, cmd, &ctl);
                    }
                    FormatCmd::InsertTable { rows, cols } => {
                        structural |= insert_table(ed, &mut st, &mut range, rows, cols, top_end);
                    }
                    // 見出しは段落・見出しだけ (本文のない項目・外した項目では使わない)
                    FormatCmd::Heading(_) if matches!(st.anchor, Anchor::Empty(_)) || st.ghost.is_some() => {}
                    _ => {
                        if apply_format(&mut st, cmd, &ctl) {
                            st.sel_restore = Some(ctl.sel);
                            sync_to_source(ed, &mut st, &mut range, CommitKind::Point);
                            st.buf = to_buf(&st.rich);
                        }
                    }
                },
                Act::Enter => {
                    structural = true;
                    do_enter(ed, &mut st, &mut range, &ctl);
                }
                Act::BackspaceAtStart => {
                    structural = true;
                    do_backspace(ed, &mut st, &mut range);
                }
                Act::DeleteAtEnd => {
                    structural = true;
                    do_delete(ed, &mut st, &mut range);
                }
                Act::Tab | Act::BackTab => {
                    structural = true;
                    do_tab(ed, &mut st, &mut range, &ctl, act == Act::BackTab);
                }
                Act::CodeTab => {}
                Act::Up | Act::Left => {
                    let j = ed.find_editable(prev_i, -1);
                    ed.arrow_to(from_top, slot_pos, j, -1);
                }
                Act::Down | Act::Right => {
                    let j = ed.find_editable(next_i, 1);
                    ed.arrow_to(from_top, slot_pos, j, 1);
                }
            }
            ctl = cursor_ctl(&ctx, te_id, &st);
        }
        // 表の貼り付け (セルの中では右下へ流し込み、表の外では表計算ソフトからの貼り付けを表にする)
        if !structural && (has_focus || st.had_focus) && st.link_popup.is_none() && st.img_popup.is_none() {
            if ctx.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Paste(_)))) {
                let ed = cx.ed.as_mut().expect("ed");
                structural = apply_paste(ed, &mut st, &mut range, top_end, &ctl);
            }
        }
    }

    // 段落 → コードブロックに変わった: 次のフレームで描く
    if st.code.is_some() {
        let ed = cx.ed.as_mut().expect("ed");
        ed.st = Some(st);
        ui.allocate_space(egui::vec2(1.0, text_line_h(base.size)));
        ctx.request_repaint();
        return None;
    }

    // 小窓
    if let Some(mut p) = st.link_popup.take() {
        match link_window(&ctx, te_id, &mut p) {
            // 空のまま OK は、リンクを外す (行き先が空のリンクでも)
            Some(Some(url)) if url == p.orig && !url.is_empty() => {
                // 変えていない: 原文はそのまま
                st.sel_restore = Some(p.range);
                st.focus_req = true;
            }
            Some(Some(url)) => {
                let link = (!url.is_empty()).then_some(url);
                let changed = st.rich.set_link(p.range.0..p.range.1, link);
                st.sel_restore = Some(p.range);
                st.focus_req = true;
                // 何も変わらなければ、原文はそのまま (段落の書き戻しで参照リンクなどを変えない)
                if changed {
                    let ed = cx.ed.as_mut().expect("ed");
                    sync_to_source(ed, &mut st, &mut range, CommitKind::Point);
                }
            }
            Some(None) => {
                st.sel_restore = Some(p.range);
                st.focus_req = true;
            }
            None => st.link_popup = Some(p),
        }
    }
    if let Some(mut p) = st.img_popup.take() {
        match img_window(&ctx, te_id, &mut p) {
            Some(Some((alt, url))) => {
                if let Some((k, _, _)) = image_atom(&st.rich, p.at) {
                    // 題 (`"..."`) は変えずに残す
                    let title = match &st.rich.atoms[k] {
                        Atom::Image { title, .. } => title.clone(),
                        _ => String::new(),
                    };
                    st.rich.atoms[k] = Atom::Image { url, alt, title };
                    st.buf = to_buf(&st.rich);
                    let ed = cx.ed.as_mut().expect("ed");
                    sync_to_source(ed, &mut st, &mut range, CommitKind::Point);
                    structural = true;
                }
                st.caret = None;
                st.sel_restore = Some((p.at, p.at + 1));
                st.focus_req = true;
            }
            Some(None) => {
                st.caret = None;
                st.sel_restore = Some((p.at, p.at + 1));
                st.focus_req = true;
            }
            None => st.img_popup = Some(p),
        }
    }

    let fresh_focus = std::mem::take(&mut st.focus_req);
    if fresh_focus && !steals_focus_from_composition(&ctx, te_id, composing) {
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
    // 入力を受ける前の選択 (書き戻しを断ったとき、これに戻す)
    st.prev_sel = (st.code.is_none() && !composing)
        .then(|| TextEditState::load(&ctx, te_id).and_then(|s| s.cursor.char_range()))
        .flatten()
        .map(|r| (buf_to_rich_idx(&st.buf, r.secondary.index), buf_to_rich_idx(&st.buf, r.primary.index)));

    // 段落の中の選択のコピー・切り取り: 書式なしの文字・HTML・RsEditor 用の Markdown の 3 つの形で
    if !composing && !structural && st.cell.is_none() && has_focus {
        let ev = ctx.input(|i| {
            i.events.iter().find_map(|e| match e {
                egui::Event::Copy => Some(false),
                egui::Event::Cut => Some(true),
                _ => None,
            })
        });
        let (a, b) = cursor_ctl(&ctx, te_id, &st).sel;
        if let Some(cut) = ev.filter(|_| a < b) {
            ctx.input_mut(|i| i.events.retain(|e| !matches!(e, egui::Event::Copy | egui::Event::Cut)));
            let part = st.rich.split_at(b).0.split_at(a).1;
            let md = part.to_markdown(&st.conv);
            let ed = cx.ed.as_mut().expect("ed");
            ed.copy_blocks = Some(BlocksCopy { plain: rich_plain(&part), html: crate::markdown::clip::html_of(&md), md });
            if cut {
                st.rich = RichText::concat(&st.rich.split_at(a).0, &st.rich.split_at(b).1);
                st.buf = to_buf(&st.rich);
                st.caret = Some(a);
                sync_to_source(ed, &mut st, &mut range, CommitKind::Point);
                structural = true;
            }
        }
    }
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
    let is_cell = st.cell.is_some();
    // 表のセルの画像は、今までどおり文字で示す
    let img_env = (!is_cell).then(|| ImgEnv::new(ui, cx.opts.base_dir.as_deref()));
    let captured: std::cell::RefCell<Option<RichJob>> = std::cell::RefCell::new(None);
    let find_on = cx.find_on();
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
            let mut rj = rich_job(ctx, math_opt.as_deref_mut(), r, base, th, img_env.as_ref());
            // 数式の 2 文字がそろわないとき (片方だけ消した直後など) は、そのまま文字で組む
            if !exact {
                rj.job = LayoutJob::simple(s.to_owned(), FontId::new(base.size, th.family.clone()), base.color, wrap_width);
            }
            // 表のセルは折り返さない (列の幅を中身に合わせる)
            rj.job.wrap.max_width = if is_cell { f32::INFINITY } else { wrap_width };
            let galley = ui.fonts(|f| f.layout_job(rj.job.clone()));
            *captured.borrow_mut() = Some(rj);
            galley
        };
        let old_fill = crate::hide_selection_fill(ui, composing);
        let bg_idx = ui.painter().add(egui::Shape::Noop);
        let find_slot = find_on.then(|| ui.painter().add(egui::Shape::Noop));
        let fill_slot = crate::reserve_preedit_slot(ui);
        let out = egui::TextEdit::multiline(buf)
            .id(te_id)
            .lock_focus(true)
            .frame(false)
            .margin(egui::Margin::ZERO)
            .font(egui::FontId::proportional(1.0))
            .desired_rows(1)
            .desired_width(ui.available_width())
            .layouter(&mut layouter)
            .show(ui);
        ui.visuals_mut().selection.bg_fill = old_fill;
        crate::paint_preedit_for(ui, &out, composing, input.segs, old_fill, fill_slot);
        (out, bg_idx, find_slot)
    };
    let (out, bg_idx, find_slot) = out;
    cx.find_cut = edit_cut(&out, composing);
    cx.find_galley(ui, find_slot, &out.galley, out.galley_pos, &[]);
    let rj = captured.into_inner();
    if let (At::Leaf { li, .. }, None) = (&at, st.cell) {
        let ed = cx.ed.as_mut().expect("ed");
        ed.hits.push(Hit {
            li: *li,
            rect: out.response.rect,
            origin: out.galley_pos,
            galley: out.galley.clone(),
            buf: st.buf.clone(),
            text: st.rich.text.clone(),
        });
    }
    if let Some(rj) = &rj {
        let g = out.galley.clone();
        let imgs = paint_decorations(cx, ui, &g, out.galley_pos, rj, Some(bg_idx));
        image_select(&ctx, ui, te_id, &mut st, &imgs);
        capture_center(cx, ui, &g, out.galley_pos);
        // Ctrl+クリックでリンクを開く
        let ctrl = ui.input(|i| i.modifiers.command);
        if !rj.links.is_empty() && out.response.hovered() {
            if let Some(p) = ui.input(|i| i.pointer.hover_pos()) {
                if let Some(i) = char_at(&g, p - out.galley_pos) {
                    if let Some(l) = rj.links.iter().find(|l| l.start <= i && i < l.end) {
                        if ctrl {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            if out.response.clicked() && cx.out.open_link.is_none() {
                                cx.out.open_link = Some(l.url.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    // 初めて描いた編集欄 (編集に入った・Enter で作った空の段落など) は、カーソルが見えるようにする
    // (分割・結合をしたフレームは、まだ前の場所に描いているので、次のフレームで数える)
    let first_draw = !structural && st.shown_anchor != Some(st.anchor);
    if !structural {
        st.shown_anchor = Some(st.anchor);
    }
    // 打って欄が高くなった (Shift+Enter・折り返し): このフレームは前の高さで場所を取っているので、
    // 次のフレームでもカーソルが見えるようにする
    let grew = out.response.changed() && st.galley.as_ref().is_some_and(|g| out.galley.rect.height() > g.rect.height() + 0.5);
    st.galley = Some(out.galley.clone());
    st.had_focus = out.response.has_focus();
    // カーソルが見えるようにスクロールする (編集に入った・打った・カーソルを動かしたフレームだけ)
    st.show_caret |= fresh_focus || structural || first_draw;
    if let Some(cr) = out.cursor_range {
        let idx = cr.primary.ccursor.index;
        let rect = out.galley.pos_from_ccursor(cr.primary.ccursor).translate(out.galley_pos.to_vec2());
        let ed = cx.ed.as_mut().expect("ed");
        ed.caret_rect = Some(rect);
        ed.caret_follow |= std::mem::take(&mut st.show_caret) || out.response.changed() || idx != prev_caret_buf;
        if is_cell && ed.caret_follow {
            ui.scroll_to_rect(rect.expand(2.0), None);
        }
    }
    if grew {
        st.show_caret = true;
        ctx.request_repaint();
    }
    // 押したまま動かしている間は、押した位置からポインターの位置までを選択する
    if let Some(anchor) = st.drag_anchor {
        let (down, pos) = ctx.input(|i| (i.pointer.primary_down(), i.pointer.interact_pos()));
        match pos.filter(|_| down) {
            Some(p) => {
                let a = rich_to_buf_idx(&st.rich.text, anchor.min(st.rich.char_len()));
                let b = snap_mid(&st.buf, out.galley.cursor_from_pos(p - out.galley_pos).ccursor.index, true);
                set_cursor(&ctx, te_id, CCursorRange::two(CCursor::new(a), CCursor::new(b)));
                drag_autoscroll(ui, &ctx, p);
                // 段落の上下の外へ出た: 複数の段落の選択にする
                let r = out.response.rect;
                if (p.y < r.top() || p.y > r.bottom()) && st.cell.is_none() {
                    if let Anchor::Block(s) = st.anchor {
                        cx.ed.as_mut().expect("ed").msel_req = Some(MReq::Drag(MPos { leaf: s, ch: anchor }));
                    }
                }
            }
            None => st.drag_anchor = None,
        }
    }

    // 入力された文字を書式つきテキストに反映し、原文へ書き戻す
    if !composing && st.buf != to_buf(&st.rich) {
        let cursor_after = out.cursor_range.map(|c| buf_to_rich_idx(&st.buf, c.primary.ccursor.index));
        if st.level.is_some() {
            flatten_heading(&mut st.buf);
        }
        let collapsed = collapse(&st.buf);
        let ts = st.typing_style.take();
        st.rich.apply_edit_with_cursor(&collapsed, ts.as_ref(), cursor_after);
        let edited = std::mem::replace(&mut st.buf, to_buf(&st.rich));
        if edited != st.buf {
            st.caret = Some(cursor_after.unwrap_or(0).min(st.rich.char_len()));
        }
        let ed = cx.ed.as_mut().expect("ed");
        let synced = sync_to_source(ed, &mut st, &mut range, CommitKind::Typing);
        if input.autoformat && synced {
            if let Some(c) = cursor_after {
                autoformat_space(ed, &mut st, &mut range, c);
            }
        }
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
    let mut info = edit_info(&st, &ctl);
    info.list = list.map(|(ordered, _)| ordered);
    info.task = list.is_some_and(|(_, task)| task);
    info.quote = quote_leaf || st.prefix.contains('>');
    info.sel_cols = 1;
    if let Some(c) = st.cell {
        info.cell = true;
        info.cell_head = c.row == 0;
        if let Some(s) = st.tsel {
            info.cell_head = s.rows().0 == 0;
            info.sel_cols = s.cols().1 - s.cols().0 + 1;
        }
        let ed = cx.ed.as_ref().expect("ed");
        info.table_cols = ed
            .leaves
            .iter()
            .filter_map(|l| cell_of(l.kind))
            .filter(|x| x.table == c.table)
            .map(|x| x.col + 1)
            .max()
            .unwrap_or(1);
    }
    let ed = cx.ed.as_mut().expect("ed");
    ed.info = Some(info);
    ed.rects.push(out.response.rect);
    ed.content_bottom = ed.content_bottom.max(out.response.rect.bottom());
    ed.st = Some(st);
    Some(out.response)
}

/// RsEditor でコピーした段落 (Markdown の原文 `md`) を、編集中の場所に貼り付ける (選択は置き換える)
fn paste_blocks(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, md: &str, ctl: &Ctl) -> bool {
    let text = ed.cur_text().to_string();
    let base = ed.base_dir.clone();
    if text.is_empty() && matches!(st.anchor, Anchor::New(0)) {
        return apply_res(ed, st, range, Some(msel::document_paste(md, base.as_deref())));
    }
    let res = match st.anchor {
        Anchor::Block(s) if st.code.is_none() => {
            msel::replace_span(ed, MPos { leaf: s, ch: ctl.sel.0 }, MPos { leaf: s, ch: ctl.sel.1 }, Some(msel::Ins::Md(md)), false)
        }
        Anchor::New(pos) => paste_at_slot(&text, pos, None, md, base.as_deref()),
        Anchor::NewIn { pos, .. } if st.ghost.is_none() => paste_at_slot(&text, pos, Some(&st.prefix), md, base.as_deref()),
        _ => return false,
    };
    if !apply_res(ed, st, range, res) {
        // 拒否した貼り付けを、通常の文字入力として処理し直さない。
        ed.notice = Some("原文や前後の段落を保てないため、貼り付けませんでした".to_string());
    }
    true
}

/// 空の段落に貼る。閉じていないコードでは自動挿入される終端改行をコピー元に合わせる。
fn paste_at_slot(text: &str, pos: usize, prefix: Option<&str>, md: &str, base: Option<&std::path::Path>) -> Option<(String, Landing)> {
    let (md, open) = msel::trimmed_markdown(md);
    let body = md.strip_suffix('\n').unwrap_or(&md);
    let (mut new, r) = match prefix {
        Some(p) => ops::insert_in_container(text, pos, p, body),
        None => rich::insert_block_source(text, pos, body),
    };
    if open.is_some() {
        if !text.get(pos..)?.trim_matches(['\r', '\n']).is_empty() {
            return None;
        }
        // insert_block_source の範囲には終端の改行も含まれる。入れ物内の挿入範囲は本文だけ。
        let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
        new.truncate(r.end);
        if prefix.is_none() {
            new.truncate(new.strip_suffix(eol)?.len());
        }
        if md.ends_with('\n') {
            new.push_str(eol);
        }
        if msel::open_code_body(&new) != open {
            return None;
        }
    }
    let landing = msel::land_before(&new, r.end.min(new.len()), base);
    Some((new, landing))
}

/// 段落・見出しでないブロックが複数の段落の選択の間にあれば、色を重ねる
pub(super) fn paint_msel_block(cx: &Cx, ui: &egui::Ui, b: &Block, rect: egui::Rect) {
    if let Some(ed) = cx.ed.as_ref() {
        msel::paint_block(ed, ui, b, rect);
    }
}

/// 新しい表の大きさを、マス目の上で選ぶ (Word の「表の挿入」のように)。選んだ (行の数, 列の数) を返す。
/// 行の数は見出しの行を含む
pub fn table_size_picker(ui: &mut egui::Ui) -> Option<(usize, usize)> {
    const ROWS: usize = 8;
    const COLS: usize = 10;
    const S: f32 = 16.0;
    const G: f32 = 3.0;
    let id = ui.id().with("md_table_picker");
    let size = egui::vec2(COLS as f32 * (S + G) - G, ROWS as f32 * (S + G) - G);
    ui.label("表を挿入");
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    let mut hov: (usize, usize) = ui.data(|d| d.get_temp(id)).unwrap_or((0, 0));
    if let Some(p) = resp.hover_pos() {
        let r = (((p.y - rect.top()) / (S + G)) as usize).min(ROWS - 1) + 1;
        let c = (((p.x - rect.left()) / (S + G)) as usize).min(COLS - 1) + 1;
        hov = (r, c);
        ui.data_mut(|d| d.insert_temp(id, hov));
    }
    let v = ui.visuals();
    let (on, off, line) = (v.selection.bg_fill, v.extreme_bg_color, v.widgets.noninteractive.bg_stroke);
    let p = ui.painter();
    for r in 0..ROWS {
        for c in 0..COLS {
            let min = rect.min + egui::vec2(c as f32 * (S + G), r as f32 * (S + G));
            let cell = egui::Rect::from_min_size(min, egui::vec2(S, S));
            let fill = if r < hov.0 && c < hov.1 { on } else { off };
            p.rect(cell, 2.0, fill, line);
        }
    }
    ui.label(if hov.0 > 0 { format!("{} 列 × {} 行（見出しの行を含む）", hov.1, hov.0) } else { "マス目で大きさを選びます".into() });
    if resp.clicked() && hov.0 > 0 {
        ui.data_mut(|d| d.remove::<(usize, usize)>(id));
        ui.close_menu();
        return Some(hov);
    }
    None
}

/// 表の右クリックのメニュー (書式の帯の「表」のメニューも同じ)。選んだ指示を返す
/// `head`: 見出しの行を含むか (上に行を挿入・行を削除は使えない)。`sel_cols`: 対象の列の数 (すべての列なら列を削除は使えない)
pub fn table_menu_items(ui: &mut egui::Ui, head: bool, ncol: usize, sel_cols: usize) -> Option<TableCmd> {
    let mut pick = None;
    let mut item = |ui: &mut egui::Ui, enabled: bool, label: &str, cmd: TableCmd| {
        if ui.add_enabled(enabled, egui::Button::new(label)).clicked() {
            pick = Some(cmd);
            ui.close_menu();
        }
    };
    item(ui, !head, "上に行を挿入", TableCmd::RowAbove);
    item(ui, true, "下に行を挿入", TableCmd::RowBelow);
    item(ui, true, "左に列を挿入", TableCmd::ColLeft);
    item(ui, true, "右に列を挿入", TableCmd::ColRight);
    ui.separator();
    item(ui, !head, "行を削除", TableCmd::DelRow);
    item(ui, ncol > sel_cols, "列を削除", TableCmd::DelCol);
    ui.separator();
    item(ui, true, "左寄せ", TableCmd::Align(Align::Left));
    item(ui, true, "中央寄せ", TableCmd::Align(Align::Center));
    item(ui, true, "右寄せ", TableCmd::Align(Align::Right));
    item(ui, true, "寄せなし", TableCmd::Align(Align::None));
    ui.separator();
    // 範囲の選び方の案内
    ui.label(
        egui::RichText::new(
            "セルの範囲を選ぶ:
・セルからセルへドラッグ
・セルを編集中に、別のセルを Shift+クリック
・Shift+矢印キー
・表の左の帯で行、上の帯で列、左上の角で表全体",
        )
        .small()
        .weak(),
    );
    pick
}

/// 表を、セルを編集できる形で描く。セルの文字は段落と同じ組版 (`rich_job`) で組むので、
/// 編集に切り替えても文字の位置は動かない。列の幅・行の高さは、編集中のセルは編集中の内容で決める
pub(super) fn render_table_edit(cx: &mut Cx, ui: &mut egui::Ui, aligns: &[Align], cells: &[Vec<Block>], id: egui::Id) {
    let size = cx.th.size;
    let ncol = cells.iter().map(|r| r.len()).chain([aligns.len()]).max().unwrap_or(0);
    if ncol == 0 {
        return;
    }
    let ctx = ui.ctx().clone();
    struct C<'b> {
        block: Option<&'b Block>,
        li: Option<usize>,
        active: bool,
        rich: RichText,
        rj: Option<RichJob>,
        galley: Arc<Galley>,
    }
    // 編集中のセルは、編集欄の中身 (打ったばかりの文字・変換中の文字を含む) で大きさを決める
    // (列の幅・行の高さが、打つそばから変わるように)
    let (active_leaf, active_rich) = match cx.ed.as_ref() {
        Some(ed) => (
            ed.active_leaf,
            ed.st.as_ref().map(|a| {
                let buf = to_buf(&a.rich);
                if a.buf == buf {
                    (a.rich.clone(), None)
                } else {
                    let mut t = a.rich.clone();
                    t.apply_edit(&collapse(&a.buf), a.typing_style.as_ref());
                    if to_buf(&t) == a.buf {
                        (t, None)
                    } else {
                        (a.rich.clone(), Some(a.buf.clone()))
                    }
                }
            }),
        ),
        None => (None, None),
    };
    // セルの葉は、表の中で行・列の順に並ぶ。位置 (開始位置) ではなく、行・列で葉を決める
    // (列が足りない行の書いていないセルは、同じ位置に重なる)
    let first_leaf = cells.first().and_then(|l| l.first()).and_then(|b| cx.ed.as_ref()?.by_start.get(&b.src.start).copied());
    let mut row_start = 0usize;
    let mut table: Vec<Vec<C>> = Vec::with_capacity(cells.len());
    for (r, line) in cells.iter().enumerate() {
        let base = Base { size, color: cx.th.text, bold: r == 0 };
        let mut row = Vec::with_capacity(ncol);
        for c in 0..ncol {
            let block = line.get(c);
            let li = block.and_then(|b| {
                let ed = cx.ed.as_ref()?;
                let i = first_leaf? + row_start + c;
                let l = ed.leaves.get(i)?;
                (l.editable && cell_of(l.kind).is_some() && l.src == b.src).then_some(i)
            });
            let active = li.is_some() && li == active_leaf;
            let (rich, plain) = match (active, &active_rich, block.and_then(block_rich)) {
                (true, Some((ar, plain)), _) => (ar.clone(), plain.clone()),
                (_, _, Some((_, rt))) => (rt, None),
                _ => (RichText::default(), None),
            };
            let mut rj = rich_job(&ctx, Some(&mut *cx.math), &rich, base, &cx.th, None);
            if let Some(p) = plain {
                // 書式に合わせられない途中の中身 (数式の片方だけを消した直後など): 文字のまま組む
                rj.job = LayoutJob::simple(p, FontId::new(base.size, cx.th.family.clone()), base.color, f32::INFINITY);
            }
            rj.job.wrap.max_width = f32::INFINITY;
            let galley = ctx.fonts(|f| f.layout_job(rj.job.clone()));
            row.push(C { block, li, active, rich, rj: Some(rj), galley });
        }
        row_start += line.len();
        table.push(row);
    }
    // 編集中のセル・セルの範囲の選択 (この表のものだけ)
    let tstart = table
        .iter()
        .flatten()
        .find_map(|c| c.li)
        .and_then(|li| cx.ed.as_ref().and_then(|ed| cell_of(ed.leaves[li].kind)))
        .map(|c| c.table);
    let (cur_cell, tsel) = match cx.ed.as_ref().and_then(|ed| ed.st.as_ref()) {
        Some(a) => (a.cell.filter(|c| Some(c.table) == tstart), a.tsel.filter(|s| Some(s.table) == tstart)),
        None => (None, None),
    };
    let nrows = table.len();
    let sizes: Vec<Vec<egui::Vec2>> = table.iter().map(|r| r.iter().map(|c| c.galley.size()).collect()).collect();
    let (xs, ys) = table_grid(&sizes, TABLE_PAD, text_line_h(size));
    let total = egui::vec2(xs[xs.len() - 1], ys[ys.len() - 1]);
    let (panel, text) = (ui.visuals().panel_fill, cx.th.text);
    let head_bg = mix(panel, text, 0.12);
    let stripe_bg = mix(panel, text, 0.055);
    let border = Stroke::new(1.0, mix(panel, text, 0.35));
    let mut menu: Option<(CellAt, TableCmd)> = None;
    let (pressed, ctrl, shift) = ui.input(|i| (i.pointer.primary_pressed(), i.modifiers.command, i.modifiers.shift));
    let sel_fill = ui.visuals().selection.bg_fill;
    // Shift+クリックしたセル (範囲を広げる先)・範囲の外のクリック (範囲をやめる)
    let mut shift_to: Option<(usize, usize)> = None;
    let mut collapse = false;
    let shown = egui::ScrollArea::horizontal().id_salt(id.with("table_scroll")).auto_shrink([true, true]).drag_to_scroll(false).show(ui, |ui| {
        let (alloc, _) = ui.allocate_exact_size(total + egui::vec2(2.0, 2.0), egui::Sense::hover());
        let rect = alloc.shrink(1.0);
        let p = ui.painter().clone();
        let at = |x: f32, y: f32| rect.min + egui::vec2(x, y);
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
        // 選んだセルの範囲
        if let Some(s) = tsel {
            let ((r0, r1), (c0, c1)) = (s.rows(), s.cols());
            let (r1, c1) = (r1.min(nrows - 1), c1.min(ncol - 1));
            if r0 <= r1 && c0 <= c1 {
                p.rect_filled(egui::Rect::from_min_max(at(xs[c0], ys[r0]), at(xs[c1 + 1], ys[r1 + 1])), 0.0, sel_fill.gamma_multiply(0.45));
            }
        }
        for &y in &ys[1..ys.len() - 1] {
            p.hline(rect.x_range(), rect.top() + y, border);
        }
        for &x in &xs[1..xs.len() - 1] {
            p.vline(rect.left() + x, rect.y_range(), border);
        }
        p.rect_stroke(rect, 0.0, border);
        for (r, line) in table.iter_mut().enumerate() {
            let base = Base { size, color: cx.th.text, bold: r == 0 };
            for (c, cell) in line.iter_mut().enumerate() {
                let crect = egui::Rect::from_min_max(at(xs[c], ys[r]), at(xs[c + 1], ys[r + 1]));
                let a = aligns.get(c).copied().unwrap_or(Align::None);
                // 編集中でなく、検索もしていない、見えていないセルは、文字の位置を計算せずに飛ばす
                // (操作に使うセルの矩形だけ記録する)
                if !cell.active && !cx.find_on() && !ui.is_rect_visible(crect) {
                    if let Some(ed) = cx.ed.as_mut() {
                        ed.rects.push(crect);
                    }
                    continue;
                }
                #[cfg(test)]
                TABLE_POS_CALLS.with(|c| c.set(c.get() + 1));
                let ink = if cell.rich.text.is_empty() { None } else { ref_ink_center(&ctx, &cell.galley, &[], usize::MAX) };
                let pos = snap_pos(cell_text_pos(crect, cell.galley.size(), ink, a, TABLE_PAD.x), ctx.pixels_per_point());
                let here = cell.li.zip(cell.block).and_then(|(li, b)| {
                    let ed = cx.ed.as_ref()?;
                    cell_of(ed.leaves[li].kind).map(|ca| (li, b, ca))
                });
                if cell.active {
                    let Some((li, b, ca)) = here else { continue };
                    if pressed && !ctrl && ui.input(|i| i.pointer.interact_pos()).is_some_and(|pt| crect.contains(pt)) {
                        if shift && tsel.is_some() {
                            shift_to = Some((r, c));
                        } else if !shift {
                            collapse = true;
                        }
                    }
                    // 編集欄: 文字の位置は読み取りの表示と同じ。幅はセルの右端まで (中身が広ければ中身の幅)
                    let w = (crect.right() - TABLE_PAD.x - pos.x).max(cell.galley.size().x + 2.0);
                    let h = cell.galley.size().y.max(text_line_h(size));
                    let area = egui::Rect::from_min_size(pos, egui::vec2(w, h));
                    let resp = ui
                        .allocate_new_ui(egui::UiBuilder::new().max_rect(area).id_salt(("md_cell_edit", r, c)), |ui| {
                            active_block(cx, ui, At::Leaf { li, block: b }, base, None)
                        })
                        .inner;
                    if let Some(resp) = resp {
                        let ncol_now = ncol;
                        let (head, sc) = menu_scope(tsel, ca);
                        resp.context_menu(|ui| {
                            if let Some(cmd) = table_menu_items(ui, head, ncol_now, sc) {
                                menu = Some((ca, cmd));
                            }
                        });
                    }
                    if let Some(ed) = cx.ed.as_mut() {
                        ed.rects.push(crect);
                    }
                    continue;
                }
                if cx.find_on() {
                    cx.find_scope(cell.block.map(|b| b.src.start));
                }
                if !ui.is_rect_visible(crect) {
                    // 見えていないセルも一致を記録する (次・前の移動のため)
                    cx.find_galley(ui, None, &cell.galley, pos, &[]);
                    if let Some(ed) = cx.ed.as_mut() {
                        ed.rects.push(crect);
                    }
                    continue;
                }
                let Some(rj) = cell.rj.take() else { continue };
                let bg_idx = rj.marks.iter().any(|m| m.kind == MarkKind::Code).then(|| p.add(egui::Shape::Noop));
                // コードの背景 → 検索の背景 → 文字の順
                let find_slot = cx.find_slot(&p);
                cx.find_galley(ui, find_slot, &cell.galley, pos, &[]);
                p.galley(pos, cell.galley.clone(), text);
                paint_decorations(cx, ui, &cell.galley, pos, &rj, bg_idx);
                let Some((li, _, ca)) = here else { continue };
                let resp = ui.interact(crect, id.with(("md_cell", r, c)), egui::Sense::click());
                if resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Text);
                }
                if !rj.links.is_empty() && resp.hovered() {
                    if let Some(h) = ui.input(|i| i.pointer.hover_pos()) {
                        if let Some(i) = char_at(&cell.galley, h - pos) {
                            if let Some(l) = rj.links.iter().find(|l| l.start <= i && i < l.end) {
                                link_response(cx, ui, &resp, &l.url);
                            }
                        }
                    }
                }
                if pressed && !ctrl && resp.contains_pointer() {
                    if shift && cur_cell.is_some() {
                        // Shift+クリック: 編集中のセルからここまでの範囲を選ぶ
                        shift_to = Some((r, c));
                    } else if let Some(pt) = ui.input(|i| i.pointer.interact_pos()) {
                        let i = buf_to_rich_idx(&to_buf(&cell.rich), cell.galley.cursor_from_pos(pt - pos).ccursor.index);
                        if let Some(ed) = cx.ed.as_mut() {
                            ed.trans = Some(Trans::Press { idx: li, at: i });
                        }
                    }
                }
                let (head, sc) = menu_scope(tsel, ca);
                resp.context_menu(|ui| {
                    if let Some(cmd) = table_menu_items(ui, head, ncol, sc) {
                        menu = Some((ca, cmd));
                    }
                });
                if let Some(ed) = cx.ed.as_mut() {
                    ed.rects.push(crect);
                }
            }
        }
        alloc
    });
    if let (Some(ed), Some(ts)) = (cx.ed.as_mut(), tstart) {
        let grid = shown.inner.shrink(1.0);
        table_select(ui, ed, TableGeo { table: ts, grid, clip: shown.inner_rect, xs: &xs, ys: &ys, id }, cur_cell, tsel, (pressed && !ctrl, shift), shift_to, collapse);
    }
    if let Some(ed) = cx.ed.as_mut() {
        ed.content_bottom = ed.content_bottom.max(shown.inner.bottom());
        if let Some((ca, cmd)) = menu {
            table_menu_cmd(ed, ca, cmd);
        }
    }
}

/// 右クリックのメニューの対象 (見出しの行を含むか, 列の数)。範囲の中のセルなら範囲、外なら そのセル
fn menu_scope(tsel: Option<TSel>, ca: CellAt) -> (bool, usize) {
    match tsel.filter(|s| s.contains(ca.row, ca.col)) {
        Some(s) => (s.rows().0 == 0, s.cols().1 - s.cols().0 + 1),
        None => (ca.row == 0, 1),
    }
}

/// 表の画面上の配置 (範囲の選択に使う)
struct TableGeo<'g> {
    table: usize,
    /// 表の枠 (画面上)
    grid: egui::Rect,
    /// 表の見えている範囲 (横にスクロールするとき)
    clip: egui::Rect,
    /// 列・行の境目 (表の左上から)
    xs: &'g [f32],
    ys: &'g [f32],
    id: egui::Id,
}

impl TableGeo<'_> {
    fn nrows(&self) -> usize {
        self.ys.len() - 1
    }
    fn ncol(&self) -> usize {
        self.xs.len() - 1
    }
    /// 位置の行 (表の外なら近い行)
    fn row_at(&self, y: f32) -> usize {
        let y = y - self.grid.top();
        (0..self.nrows()).rev().find(|&r| self.ys[r] <= y).unwrap_or(0)
    }
    fn col_at(&self, x: f32) -> usize {
        let x = x - self.grid.left();
        (0..self.ncol()).rev().find(|&c| self.xs[c] <= x).unwrap_or(0)
    }
    /// 行のつまみ (表の左の帯)・列のつまみ (表の上の帯)・角のつまみ (左上。表のすべて)
    fn handles(&self) -> (egui::Rect, egui::Rect, egui::Rect) {
        const W: f32 = 9.0;
        let (l, r) = (self.grid.left().max(self.clip.left()), self.grid.right().min(self.clip.right()));
        (
            egui::Rect::from_min_max(egui::pos2(l - W - 1.0, self.grid.top()), egui::pos2(l - 1.0, self.grid.bottom())),
            egui::Rect::from_min_max(egui::pos2(l, self.grid.top() - W - 1.0), egui::pos2(r, self.grid.top() - 1.0)),
            egui::Rect::from_min_max(egui::pos2(l - W - 1.0, self.grid.top() - W - 1.0), egui::pos2(l - 1.0, self.grid.top() - 1.0)),
        )
    }
}

/// 表のセルの範囲の選び方: セルの上のドラッグ・Shift+クリック、行・列のつまみ (表の左・上の帯) のクリックとドラッグ
#[allow(clippy::too_many_arguments)]
fn table_select(
    ui: &mut egui::Ui,
    ed: &mut EdRt,
    g: TableGeo,
    cur_cell: Option<CellAt>,
    tsel: Option<TSel>,
    (press, shift): (bool, bool),
    shift_to: Option<(usize, usize)>,
    collapse: bool,
) {
    let ts = g.table;
    let (nrows, ncol) = (g.nrows(), g.ncol());
    if nrows == 0 || ncol == 0 {
        return;
    }
    let (row_zone, col_zone, corner) = g.handles();
    let cur = cur_cell.map(|c| (c.row, c.col));
    let mut new = tsel;
    let mut touched = false;
    if collapse {
        new = None;
        touched = true;
    }
    if let (Some(to), Some(cc)) = (shift_to, cur) {
        let anchor = tsel.map_or(cc, |s| s.anchor);
        new = TSel::at(ts, anchor, to);
        touched = true;
    }
    // つまみ: 指したところに印、押したら行・列を選ぶ
    let bar = ui.visuals().selection.bg_fill;
    let rr = ui.interact(row_zone, g.id.with("md_row_handles"), egui::Sense::click());
    let cr = ui.interact(col_zone, g.id.with("md_col_handles"), egui::Sense::click());
    let kr = ui.interact(corner, g.id.with("md_corner_handle"), egui::Sense::click());
    let row_bar = |r: usize| {
        egui::Rect::from_min_max(
            egui::pos2(row_zone.right() - 4.0, g.grid.top() + g.ys[r] + 1.0),
            egui::pos2(row_zone.right() - 1.0, g.grid.top() + g.ys[r + 1] - 1.0),
        )
    };
    let col_bar = |c: usize| {
        let (l, r) = (g.grid.left() + g.xs[c] + 1.0, g.grid.left() + g.xs[c + 1] - 1.0);
        egui::Rect::from_min_max(
            egui::pos2(l.max(col_zone.left()), col_zone.bottom() - 4.0),
            egui::pos2(r.min(col_zone.right()), col_zone.bottom() - 1.0),
        )
    };
    let rr = rr.on_hover_text("クリックで行を選択 (ドラッグ・Shift+クリックで複数の行)");
    let cr = cr.on_hover_text("クリックで列を選択 (ドラッグ・Shift+クリックで複数の列)");
    let kr = kr.on_hover_text("クリックで表全体を選択 (Ctrl+C でコピー、BackSpace で表を削除)");
    let p = ui.painter().clone();
    let hover = ui.input(|i| i.pointer.hover_pos());
    if let Some(h) = hover.filter(|_| rr.hovered()) {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        p.rect_filled(row_bar(g.row_at(h.y)), 1.0, bar.gamma_multiply(0.6));
    }
    if let Some(h) = hover.filter(|_| cr.hovered()) {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        p.rect_filled(col_bar(g.col_at(h.x)), 1.0, bar.gamma_multiply(0.6));
    }
    let corner_mark = egui::Rect::from_min_max(corner.right_bottom() - egui::vec2(5.0, 5.0), corner.right_bottom());
    if kr.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        p.rect_filled(corner_mark, 1.0, bar.gamma_multiply(0.6));
    }
    if let Some(s) = tsel {
        let ((r0, r1), (c0, c1)) = (s.rows(), s.cols());
        if c0 == 0 && c1 + 1 >= ncol {
            for r in r0..=r1.min(nrows - 1) {
                p.rect_filled(row_bar(r), 1.0, bar);
            }
        }
        if r0 == 0 && r1 + 1 >= nrows {
            for c in c0..=c1.min(ncol - 1) {
                p.rect_filled(col_bar(c), 1.0, bar);
            }
            if c0 == 0 && c1 + 1 >= ncol {
                p.rect_filled(corner_mark, 1.0, bar);
            }
        }
    }
    ed.rects.push(row_zone);
    ed.rects.push(col_zone);
    ed.rects.push(corner);
    let (down, origin, pos) = ui.input(|i| (i.pointer.primary_down(), i.pointer.press_origin(), i.pointer.interact_pos()));
    if press {
        if let Some(pt) = pos {
            let pick = if kr.contains_pointer() && corner.contains(pt) {
                Some(((0, 0), (nrows - 1, ncol - 1)))
            } else if rr.contains_pointer() && row_zone.contains(pt) {
                let r = g.row_at(pt.y);
                let ar = if shift { tsel.map(|s| s.anchor.0).or(cur.map(|c| c.0)).unwrap_or(r) } else { r };
                Some(((ar, 0), (r, ncol - 1)))
            } else if cr.contains_pointer() && col_zone.contains(pt) {
                let c = g.col_at(pt.x);
                let ac = if shift { tsel.map(|s| s.anchor.1).or(cur.map(|c| c.1)).unwrap_or(c) } else { c };
                Some(((0, ac), (nrows - 1, c)))
            } else {
                None
            };
            if let Some((a, f)) = pick {
                if let Some(idx) = cell_leaf(ed, ts, a.0, a.1) {
                    ed.trans = Some(match TSel::at(ts, a, f) {
                        Some(sel) => Trans::Select { idx, sel },
                        None => Trans::Activate { idx, caret: Caret::End },
                    });
                }
                return;
            }
        }
    } else if let (true, Some(o), Some(pt), false) = (down, origin, pos, shift) {
        // 押したまま動かす: 押したセル (つまみ) から、いまの位置のセル (行・列) まで
        let drag = if g.grid.contains(o) && g.clip.contains(o) {
            let a = (g.row_at(o.y), g.col_at(o.x));
            (cur == Some(a)).then(|| TSel::at(ts, a, (g.row_at(pt.y), g.col_at(pt.x))))
        } else if row_zone.contains(o) {
            let a = (g.row_at(o.y), 0);
            (cur == Some(a)).then(|| TSel::at(ts, a, (g.row_at(pt.y), ncol - 1)))
        } else if col_zone.contains(o) {
            let a = (0, g.col_at(o.x));
            (cur == Some(a)).then(|| TSel::at(ts, a, (nrows - 1, g.col_at(pt.x))))
        } else {
            None
        };
        if let Some(d) = drag {
            if d != new {
                new = d;
                touched = true;
            }
        }
    }
    if touched {
        if let Some(a) = ed.st.as_mut() {
            if a.tsel != new {
                a.tsel = new;
                a.focus_req = true;
            }
        }
        ui.ctx().request_repaint();
    }
}

/// 右クリックのメニューで選んだ、表の書き換え。書き換えた後のセルの編集に移る
fn table_menu_cmd(ed: &mut EdRt, ca: CellAt, cmd: TableCmd) {
    let mut st = ed.st.take().unwrap_or_else(|| Active::blank(Anchor::Block(ca.table)));
    let mut range = None;
    let before = st.clone();
    let sel = st.tsel.filter(|s| s.table == ca.table && s.contains(ca.row, ca.col));
    let ok = match sel {
        Some(s) => range_table(ed, &mut st, &mut range, s, cmd),
        None => table_edit(ed, &mut st, &mut range, ca, cmd),
    };
    if ok {
        // このフレームの残りでは、ほかのブロックを編集中として描かない (状態は書き換えた後のセルのもの)
        ed.active_leaf = None;
        ed.st = Some(st);
    } else {
        ed.st = Some(before);
    }
}

/// 押したまま動かしているとき、見えている範囲の上下の外まで動かしたら、その方向へスクロールする
fn drag_autoscroll(ui: &mut egui::Ui, ctx: &egui::Context, p: egui::Pos2) {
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

// ---------------------------------------------------------------------------
// コードブロック
// ---------------------------------------------------------------------------

/// コードブロックの横スクロールバーの分の高さ (浮き型のバーが文字に重ならないように、下に空ける)
fn hbar_room(ui: &egui::Ui) -> f32 {
    let sc = ui.spacing().scroll;
    sc.bar_width + sc.bar_outer_margin
}

/// 横スクロールバーが出ているときの、バーの帯 (幅は `ScrollArea` と同じ計算)。出ていなければ `None`
fn code_bar_zone(ui: &egui::Ui, inner: egui::Rect, content: egui::Vec2) -> Option<egui::Rect> {
    if content.x <= inner.width() + 0.5 {
        return None;
    }
    let sc = ui.spacing().scroll;
    let bottom = inner.max.y + sc.allocated_width();
    let top = (bottom - sc.bar_outer_margin - sc.bar_width).min(inner.max.y);
    Some(egui::Rect::from_min_max(egui::pos2(inner.min.x, top), egui::pos2(inner.max.x, bottom)))
}

/// コードブロックの読み取りの表示 (クリックで編集に入る)
fn passive_code(cx: &mut Cx, ui: &mut egui::Ui, b: &Block, li: usize, id: egui::Id) {
    let BlockKind::Code { lang, text } = &b.kind else { return };
    let size = cx.th.size;
    // (中身の範囲, 組版)。押した位置を文字の位置にするため
    let mut body: Option<(egui::Rect, Arc<Galley>)> = None;
    let fr = egui::Frame::none().fill(cx.th.code_bg).rounding(4.0).inner_margin(8.0).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        if !lang.is_empty() {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                ui.label(egui::RichText::new(lang).size(size * 0.75).color(cx.th.weak));
            });
        }
        let view_w = ui.available_width();
        let so = egui::ScrollArea::horizontal().id_salt(id.with("code")).auto_shrink([false, true]).drag_to_scroll(false).show(ui, |ui| {
            // 表示は LF にそろえる (CRLF の文書で改行が文字として描かれないように)
            let norm = text.replace("\r\n", "\n");
            let t = norm.strip_suffix('\n').unwrap_or(&norm);
            let font = FontId::new(size * 0.92, FontFamily::Monospace);
            // 色分け (文法の読み込み中・言語が不明・大きすぎるときは色なし)
            let dark = ui.visuals().dark_mode;
            let job = Highlighter::global(ui.ctx()).and_then(|h| h.highlight(t, lang, dark, font.clone(), cx.th.text));
            let mut job = match job {
                Some(j) => (*j).clone(),
                // 1 行用 (simple_singleline) では改行が文字として描かれるので、改行を扱える組み方にする
                None => LayoutJob::simple(t.to_owned(), font, cx.th.text, f32::INFINITY),
            };
            job.wrap.max_width = f32::INFINITY;
            let galley = ui.fonts(|f| f.layout_job(job));
            let find_slot = cx.find_slot(ui.painter());
            let r = ui.add(Label::new(galley.clone()).wrap_mode(TextWrapMode::Extend).selectable(false));
            cx.find_galley(ui, find_slot, &galley, r.rect.min, &[]);
            // 横にはみ出すときは、下にスクロールバーの分の余白を取る (バーが最後の行に重ならないように)
            if galley.size().x > view_w + 0.5 {
                ui.add_space(hbar_room(ui));
            }
            body = Some((r.rect, galley));
        });
        // `inner_rect` は縦を縮める前の値なので、縦は中身の高さにする
        let inner = egui::Rect::from_min_size(so.inner_rect.min, egui::vec2(so.inner_rect.width(), so.content_size.y));
        code_bar_zone(ui, inner, so.content_size)
    });
    let rect = fr.response.rect;
    menu_on(cx, &fr.response, li, None);
    // 横スクロールバーの帯の上では、編集に入らない (バーの操作は egui に任せる)
    let on_bar = fr.inner.is_some_and(|z| ui.input(|i| i.pointer.interact_pos()).is_some_and(|p| z.contains(p)));
    if !on_bar {
        check_dblclick(cx, ui, rect, b.src.start);
        if ui.rect_contains_pointer(rect) {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Text);
        }
    }
    let pressed = ui.input(|i| i.pointer.primary_pressed());
    if pressed && !on_bar && ui.rect_contains_pointer(rect) {
        if let Some(p) = ui.input(|i| i.pointer.interact_pos()) {
            let at = match &body {
                Some((r, g)) if r.contains(p) => g.cursor_from_pos(p - r.min).ccursor.index,
                _ => usize::MAX,
            };
            if let Some(ed) = cx.ed.as_mut() {
                ed.trans = Some(if at == usize::MAX {
                    Trans::Activate { idx: li, caret: Caret::End }
                } else {
                    Trans::Press { idx: li, at }
                });
            }
        }
    }
    if let Some(ed) = cx.ed.as_mut() {
        ed.rects.push(rect);
        ed.content_bottom = ed.content_bottom.max(rect.bottom());
    }
}

/// 編集中のコードブロック: 等幅の編集欄と、右上の言語の欄
fn active_code(cx: &mut Cx, ui: &mut egui::Ui, b: &Block, li: usize, id: egui::Id) {
    let ctx = ui.ctx().clone();
    let Some(mut st) = cx.ed.as_mut().and_then(|e| e.st.take()) else { return };
    if st.code.is_none() {
        cx.ed.as_mut().expect("ed").st = Some(st);
        return;
    }
    let (te_id, input) = {
        let ed = cx.ed.as_ref().expect("ed");
        (ed.te_id, ed.input)
    };
    let composing = input.composing;
    let mut range = Some(b.src.clone());
    let (prev_i, next_i) = (li.checked_sub(1), Some(li + 1));
    let has_focus = ui.memory(|m| m.has_focus(te_id));
    let mut structural = false;
    if !composing {
        let ctl = cursor_ctl(&ctx, te_id, &st);
        let mut acts: Vec<Act> = Vec::new();
        if let Some(cmd) = input.format_cmd {
            if matches!(cmd, FormatCmd::CodeBlock | FormatCmd::Rule) {
                acts.push(Act::Format(cmd));
            }
            st.focus_req = true;
        }
        // 右クリックのメニューで選んだ指示
        if let Some(Pending::Format(cmd)) = st.pending.take() {
            if matches!(cmd, FormatCmd::CodeBlock | FormatCmd::Rule) {
                acts.push(Act::Format(cmd));
            }
        }
        if has_focus || st.had_focus {
            if let Some(a) = ctx.input_mut(|i| take_act(i, &ctl, !has_focus, Mode::Code)) {
                acts.push(a);
            }
        }
        for act in acts {
            let ed = cx.ed.as_mut().expect("ed");
            match act {
                Act::Undo => {
                    if auto_revert(ed, &mut st, &mut range) {
                        structural = true;
                    } else {
                        ed.undo_req = Some(UndoReq::Undo);
                    }
                }
                Act::Redo => ed.undo_req = Some(UndoReq::Redo),
                Act::Escape => ed.trans = Some(Trans::Deactivate),
                Act::BackspaceAtStart | Act::DeleteAtEnd if st.buf.trim().is_empty() => {
                    // 空のコードブロック: ブロックを消す
                    structural |= remove_empty_code(ed, &mut st, &mut range, li);
                }
                Act::Up | Act::Left | Act::BackspaceAtStart => {
                    let j = ed.find_editable(prev_i, -1);
                    ed.arrow_to(Some(ed.leaves[li].top), 0, j, -1);
                }
                Act::Down | Act::Right | Act::DeleteAtEnd => {
                    // 後ろが固いブロック・文書の終わり: コードブロックの後ろに空の段落を作る
                    let j = ed.find_editable(next_i, 1);
                    ed.arrow_to(Some(ed.leaves[li].top), 0, j, 1);
                }
                Act::CodeTab => {
                    // 選択を空白 4 つに置き換える (Tab 文字は入れない)
                    let r = TextEditState::load(&ctx, te_id).and_then(|s| s.cursor.char_range());
                    let n = st.buf.chars().count();
                    let (a, z) = r.map_or((n, n), |r| {
                        let [x, y] = r.sorted();
                        (x.index.min(n), y.index.min(n))
                    });
                    let chars: Vec<char> = st.buf.chars().collect();
                    let mut s: String = chars[..a].iter().collect();
                    s.push_str("    ");
                    s.extend(chars[z..].iter());
                    st.buf = s;
                    set_cursor(&ctx, te_id, CCursorRange::one(CCursor::new(a + 4)));
                    structural = true;
                    sync_to_source(ed, &mut st, &mut range, CommitKind::Typing);
                }
                Act::Format(cmd) => {
                    structural |= block_cmd(ed, &mut st, &mut range, cmd, &ctl);
                }
                _ => {}
            }
        }
    }
    // コードブロック → 段落に変わった: 次のフレームで描く
    if st.code.is_none() {
        let ed = cx.ed.as_mut().expect("ed");
        ed.st = Some(st);
        ui.allocate_space(egui::vec2(1.0, text_line_h(cx.th.size)));
        ctx.request_repaint();
        return;
    }
    if std::mem::take(&mut st.focus_req) && !steals_focus_from_composition(&ctx, te_id, composing) {
        ctx.memory_mut(|m| m.request_focus(te_id));
    }
    if let Some(c) = st.caret.take() {
        set_cursor(&ctx, te_id, CCursorRange::one(CCursor::new(c.min(st.buf.chars().count()))));
    }
    if structural {
        ctx.input_mut(|i| {
            i.events.retain(|e| {
                !matches!(e, egui::Event::Key { .. } | egui::Event::Text(_) | egui::Event::Paste(_) | egui::Event::Ime(_))
            })
        });
    }

    let size = cx.th.size;
    let text_color = cx.th.text;
    let code_bg = cx.th.code_bg;
    let font = FontId::new(size * 0.92, FontFamily::Monospace);
    let dark = ui.visuals().dark_mode;
    let lang_id = te_id.with("md_code_lang");
    let mut galley_out = None;
    let mut text_out = None;
    let mut hscroll = None;
    let find_on = cx.find_on();
    let mut code_find_slot = None;
    let fr = egui::Frame::none().fill(code_bg).rounding(4.0).inner_margin(8.0).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        // 言語の欄 (右上)
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
            if let Some(c) = st.code.as_mut() {
                let te = egui::TextEdit::singleline(&mut c.lang)
                    .id(lang_id)
                    .desired_width(size * 7.0)
                    .hint_text("言語")
                    .font(FontId::proportional(size * 0.75));
                crate::ime::undo_whole(ui, |ui| ui.add(te));
            }
        });
        let lang_word = st.code.as_ref().and_then(|c| c.lang.split_whitespace().next().map(str::to_string)).unwrap_or_default();
        // 折り返さない (長い行は横スクロール)
        let mut layouter = |ui: &egui::Ui, s: &str, _wrap_width: f32| {
            let hl = Highlighter::global(ui.ctx()).and_then(|h| h.highlight(s, &lang_word, dark, font.clone(), text_color));
            let mut job = match hl {
                Some(j) => (*j).clone(),
                None => LayoutJob::simple(s.to_owned(), font.clone(), text_color, f32::INFINITY),
            };
            job.wrap.max_width = f32::INFINITY;
            ui.fonts(|f| f.layout_job(job))
        };
        let col_w = ui.available_width();
        // 読み取りの表示と同じ id にして、横スクロールの位置を引き継ぐ
        let mut sa = egui::ScrollArea::horizontal().id_salt(id.with("code")).auto_shrink([false, true]).drag_to_scroll(false);
        let want_x: Option<f32> = ctx.data_mut(|d| d.remove_temp(id.with("code_hx")));
        if let Some(x) = want_x {
            sa = sa.horizontal_scroll_offset(x);
        }
        let so = sa.show(ui, |ui| {
            let old_fill = crate::hide_selection_fill(ui, composing);
            code_find_slot = find_on.then(|| ui.painter().add(egui::Shape::Noop));
            let fill_slot = crate::reserve_preedit_slot(ui);
            let out = egui::TextEdit::multiline(&mut st.buf)
                .id(te_id)
                .lock_focus(true)
                .frame(false)
                .margin(egui::Margin::ZERO)
                .font(FontId::new(size * 0.92, FontFamily::Monospace))
                .desired_rows(1)
                .desired_width(col_w)
                .layouter(&mut layouter)
                .show(ui);
            ui.visuals_mut().selection.bg_fill = old_fill;
            crate::paint_preedit_for(ui, &out, composing, input.segs, old_fill, fill_slot);
            if out.galley.size().x > col_w + 0.5 {
                ui.add_space(hbar_room(ui));
            }
            // 検索の一致 (横スクロールの中で。枠の外へはみ出さず、はみ出した一致は枠を動かして見せる)
            cx.find_scope(Some(b.src.start));
            cx.find_cut = edit_cut(&out, composing);
            cx.find_galley(ui, code_find_slot, &out.galley, out.galley_pos, &[]);
            // 貼り付けで行が伸びた直後は、次の描画で新しい幅と高さに合わせて追従する。
            let follow = std::mem::take(&mut st.show_caret);
            if follow || out.response.changed() {
                if let Some(cr) = out.cursor_range {
                    let rect = out.galley.pos_from_ccursor(cr.primary.ccursor).translate(out.galley_pos.to_vec2());
                    ui.scroll_to_rect(rect.expand(2.0), None);
                    if let Some(ed) = cx.ed.as_mut() {
                        ed.caret_rect = Some(rect);
                        ed.caret_follow = true;
                    }
                }
            }
            st.show_caret = out.response.changed() && input.paste.is_some();
            galley_out = Some((out.galley.clone(), out.galley_pos, out.response.has_focus()));
            text_out = Some(out);
        });
        hscroll = Some((so.inner_rect, so.state.offset.x));
        #[cfg(test)]
        ctx.data_mut(|d| d.insert_temp(egui::Id::new("test_code_hscroll"), (so.state.offset.x, text_out.as_ref().map_or(0, |o| o.galley.rows.len()))));
    });
    let Some(out) = text_out else { return };
    menu_on(cx, &out.response, li, None);
    if let Some((g, _, focus)) = &galley_out {
        st.galley = Some(g.clone());
        st.had_focus = *focus;
    }
    // 押したまま動かしている間は、押した位置からポインターの位置までを選択する
    if let Some(anchor) = st.drag_anchor {
        let (down, pos) = ctx.input(|i| (i.pointer.primary_down(), i.pointer.interact_pos()));
        match pos.filter(|_| down) {
            Some(p) => {
                let n = st.buf.chars().count();
                let b2 = out.galley.cursor_from_pos(p - out.galley_pos).ccursor.index;
                set_cursor(&ctx, te_id, CCursorRange::two(CCursor::new(anchor.min(n)), CCursor::new(b2.min(n))));
                drag_autoscroll(ui, &ctx, p);
                // 左右の外まで動かしたら、その方向へ横スクロールする (次のフレームの位置として渡す)
                if let Some((inner, x)) = hscroll {
                    let dx = if p.x < inner.left() {
                        -(inner.left() - p.x).min(30.0)
                    } else if p.x > inner.right() {
                        (p.x - inner.right()).min(30.0)
                    } else {
                        0.0
                    };
                    if dx != 0.0 {
                        ctx.data_mut(|d| d.insert_temp(id.with("code_hx"), (x + dx).max(0.0)));
                    }
                }
            }
            None => st.drag_anchor = None,
        }
    }
    // 中身・言語の欄の変更を原文へ書き戻す
    if !composing {
        let changed = st.code.as_ref().is_some_and(|c| c.synced != st.buf || c.lang != c.lang_synced);
        if changed {
            let ed = cx.ed.as_mut().expect("ed");
            sync_code(ed, &mut st, &mut range, CommitKind::Typing);
            ctx.request_repaint();
        }
    }
    let ed = cx.ed.as_mut().expect("ed");
    ed.info = Some(EditInfo { code_block: true, quote: st.prefix.contains('>'), ..EditInfo::default() });
    ed.rects.push(fr.response.rect);
    ed.content_bottom = ed.content_bottom.max(fr.response.rect.bottom());
    ed.st = Some(st);
}

/// 空のコードブロックを消す。最上位ならその場所に空の段落を、入れ物の中なら前の葉の末尾で編集を続ける
fn remove_empty_code(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, li: usize) -> bool {
    let Some(rg) = range.clone() else { return false };
    let text = ed.cur_text().to_string();
    let leaf = ed.leaves[li].clone();
    if leaf.is_top() {
        let (new, p) = rich::remove_block_source(&text, rg);
        return land(ed, st, range, new, Landing::Phantom { pos: p });
    }
    let Some(prev) = ed.find_editable(li.checked_sub(1), -1).map(|j| ed.leaves[j].clone()) else { return false };
    if prev.kind == LeafKind::EmptyItem || prev.src.start >= rg.start {
        return false;
    }
    let (new, _) = ops::remove_container_para(&text, &rg);
    land(ed, st, range, new, Landing::Block { start: prev.src.start, caret: Caret::End })
}

fn edit_info(st: &Active, ctl: &Ctl) -> EditInfo {
    let (a, b) = ctl.sel;
    let style = match &st.typing_style {
        Some(t) if a == b && st.typing_at == ctl.caret => t.clone(),
        _ => st.rich.style_at(a..b),
    };
    EditInfo {
        level: st.level,
        strong: style.strong,
        emph: style.emph,
        strike: style.strike,
        code: style.code,
        link: style.link.is_some(),
        ..EditInfo::default()
    }
}

// ---------------------------------------------------------------------------
// Enter・BackSpace・Delete・Tab、ブロックの種類の変更
// ---------------------------------------------------------------------------

/// 「見出しの段階 (段落なら None)」で書式つきテキストを原文にする
fn md_of(level: Option<u8>, r: &RichText, conv: &Conventions) -> String {
    body_of(level, r, conv)
}

/// 書式つきテキストの文字 (記号なし)。数式・画像は書いてあるとおりの記法にする。強制改行は `\n`
fn rich_plain(r: &RichText) -> String {
    let mut k = 0;
    let mut s = String::new();
    for c in r.text.chars() {
        if c != ATOM_CHAR {
            s.push(c);
            continue;
        }
        match r.atoms.get(k) {
            Some(Atom::Math { tex, display }) => {
                let mode = if *display { MathMode::Display } else { MathMode::Inline };
                s.push_str(&math::markdown_source(tex, mode));
            }
            Some(Atom::Image { url, alt, title }) if !title.is_empty() => s.push_str(&format!("![{alt}]({url} \"{title}\")")),
            Some(Atom::Image { url, alt, .. }) => s.push_str(&format!("![{alt}]({url})")),
            Some(Atom::Footnote { label }) => s.push_str(&format!("[^{label}]")),
            None => {}
        }
        k += 1;
    }
    s
}

/// 書き換えを反映する (`res` が `None`・着地点が見つからないときは何もしない)。反映したら true
fn apply_res(
    ed: &mut EdRt,
    st: &mut Active,
    range: &mut Option<Range<usize>>,
    res: Option<(String, Landing)>,
) -> bool {
    match res {
        Some((new, landing)) => land(ed, st, range, new, landing),
        None => false,
    }
}

/// Enter: カーソルの所で段落・項目を分ける (選択があれば先に消す)
fn do_enter(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, ctl: &Ctl) {
    match st.anchor {
        Anchor::New(_) => return,
        Anchor::NewIn { after, .. } => return enter_empty_in(ed, st, range, after),
        Anchor::Empty(_) => return enter_empty(ed, st, range),
        Anchor::Block(_) => {}
    }
    if st.code.is_some() {
        return;
    }
    if ed.input.autoformat && ctl.sel_empty() && ctl.caret == st.rich.char_len() && autoformat_enter(ed, st, range) {
        return;
    }
    let (a, b) = ctl.sel;
    let left = st.rich.split_at(a).0;
    let right = st.rich.split_at(b).1;
    // 前半が空 (行頭の Enter・空の段落) のときは、空の段落を作れないので何もしない
    if left.text.trim().is_empty() && left.atoms.is_empty() {
        return;
    }
    let Some(rg) = range.clone() else { return };
    let Some(fr) = fresh(ed, st) else { return };
    let leaf = fr.leaf().clone();
    let text = ed.cur_text().to_string();
    let left_md = md_of(st.level, &left, &st.conv);
    let right_empty = right.text.trim().is_empty() && right.atoms.is_empty();
    let right_md = right.to_markdown(&st.conv);
    let res = if leaf.is_top() {
        if right_empty {
            // 続きの段落は、原文にはまだ作らない
            let (new, r) = rich::replace_block_source(&text, rg, &left_md);
            Some((new, Landing::Phantom { pos: r.end }))
        } else {
            let crlf = rich::block_is_crlf(&text, &rg);
            let body = format!("{left_md}\n\n{right_md}");
            let (new, r) = rich::replace_block_source(&text, rg, &body);
            // 後半の段落の開始位置: 前半 (改行の書き方に合わせた長さ) と空行のあと
            let left_len = if crlf { left_md.replace('\n', "\r\n").len() } else { left_md.len() };
            let eol = if crlf { 2 } else { 1 };
            Some((new, Landing::Block { start: r.start + left_len + 2 * eol, caret: Caret::Start }))
        }
    } else if let Some(c) = leaf.item.as_ref().filter(|_| leaf.blk_idx == 0) {
        ops::split_item(&text, c, &rg, &left_md, &right_md)
    } else {
        Some(ops::split_in_container(&text, &rg, &left_md, &right_md))
    };
    apply_res(ed, st, range, res);
}

/// 本文のない項目での Enter: 入れ子なら字上げ、最上位ならリストから出て普通の段落になる
fn enter_empty(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>) {
    let Some(fr) = fresh(ed, st) else { return };
    let Some(c) = fr.leaf().item.clone() else { return };
    let text = ed.cur_text().to_string();
    let res = if c.parent.is_some() {
        ops::outdent_item(&text, &c, None, Caret::Start)
    } else {
        ops::leave_list(&text, &c, None)
    };
    apply_res(ed, st, range, res);
}

/// 入れ物の中の、まだ原文にない空の段落での Enter: 入れ物から 1 段出る。
/// - 引用の最後なら、引用の後ろに空の段落を作る (引用が入れ物の中なら、その入れ物の中に)
/// - 引用の途中なら、引用をそこで 2 つに分け、間に空の段落を作る
/// - 項目の最後なら、次の項目 (本文のない項目) を作る
fn enter_empty_in(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, after: usize) {
    if st.ghost.is_some() {
        return;
    }
    let Some(fr) = fresh_at(ed, after) else { return };
    let leaf = fr.leaf().clone();
    let text = ed.cur_text().to_string();
    if let Some(q) = leaf.quote.clone() {
        let top = fr.doc.blocks.get(leaf.top).is_some_and(|b| b.src.start == q.quote.start);
        let qb = ops::find_nested(&fr.doc.blocks, q.quote.start);
        let next = match qb.map(|b| &b.kind) {
            Some(BlockKind::Quote { blocks }) => blocks.get(leaf.blk_idx + 1).map(|b| b.src.start),
            _ => return,
        };
        let outer = ops::prefix_for(&text, q.quote.start);
        match next {
            None => {
                // 引用の最後: 原文はそのままで、引用の後ろへ
                let mut a = if top {
                    Active::phantom(fr.doc.blocks[leaf.top].src.end, None)
                } else {
                    Active::phantom_in(ops::item_text_end(&text, &q.quote), q.quote.start, outer)
                };
                a.focus_req = true;
                *st = a;
                *range = None;
                ed.caret_follow = true;
            }
            Some(ns) => {
                // 引用の途中: 引用を分ける
                let crlf = rich::block_is_crlf(&text, &q.quote);
                let eol = if crlf { "\r\n" } else { "\n" };
                let pend = ops::trimmed_end(&text, &leaf.src);
                let nls = ops::line_start(&text, ns);
                let new = format!("{}{eol}{}{eol}{}", &text[..pend], outer.trim_end(), &text[nls..]);
                let landing = if top {
                    Landing::Phantom { pos: pend + eol.len() }
                } else {
                    Landing::PhantomIn { pos: pend, after: q.quote.start }
                };
                land(ed, st, range, new, landing);
            }
        }
    } else if let Some(c) = leaf.item.clone().filter(|c| leaf.blk_idx + 1 >= c.n_blocks) {
        // 項目の最後の段落の後ろ: 次の項目を作る
        let s0 = c.item.start;
        apply_res(ed, st, range, ops::split_item(&text, &c, &(s0..s0), "", ""));
    }
}

/// 行頭に打った記法 (`trig`。最後の空白を含む) の種類
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AutoKind {
    Heading(u8),
    Bullet,
    Numbered,
    Quote,
    Task,
    /// `- [ ] ` (項目でない段落に、まとめて打ったとき)
    TaskItem,
}

/// 段落の先頭からカーソル (`caret`) までが記法と空白だけなら、その種類
fn auto_kind(text: &str, caret: usize) -> Option<AutoKind> {
    let head: String = text.chars().take(caret).collect();
    let body = head.strip_suffix(' ').or_else(|| head.strip_suffix('\u{3000}'))?;
    if !body.is_empty() && body.len() <= 6 && body.chars().all(|c| c == '#') {
        return Some(AutoKind::Heading(body.len() as u8));
    }
    match body {
        "-" | "*" | "+" => return Some(AutoKind::Bullet),
        ">" => return Some(AutoKind::Quote),
        "[ ]" | "[]" => return Some(AutoKind::Task),
        "- [ ]" | "- []" | "* [ ]" | "* []" | "+ [ ]" | "+ []" => return Some(AutoKind::TaskItem),
        _ => {}
    }
    let digits = body.strip_suffix(['.', ')'])?;
    (!digits.is_empty() && digits.len() <= 9 && digits.chars().all(|c| c.is_ascii_digit())).then_some(AutoKind::Numbered)
}

/// 行頭に記法と空白を打ったら、その段落をブロック (見出し・項目・引用・タスク) に変える。変えたら true。
/// 変える前の状態を覚えておき、直後の Ctrl+Z で戻せるようにする
fn autoformat_space(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, caret: usize) -> bool {
    if st.level.is_some() || st.cell.is_some() || st.code.is_some() || st.ghost.is_some() {
        return false;
    }
    let Some(kind) = auto_kind(&st.rich.text, caret) else { return false };
    let (Anchor::Block(start), Some(rg)) = (st.anchor, range.clone()) else { return false };
    let Some(fr) = fresh(ed, st) else { return false };
    let leaf = fr.leaf().clone();
    if leaf.kind != LeafKind::Para || leaf.footnote.is_some() {
        return false;
    }
    let before = ed.cur_text().to_string();
    let rest = st.rich.split_at(caret).1;
    let empty = rest.text.trim().is_empty() && rest.atoms.is_empty();
    let rest_md = body_of(None, &rest, &st.conv);
    let crlf = rich::block_is_crlf(&before, &rg);
    let nl = |s: &str| if crlf { s.replace('\n', "\r\n") } else { s.to_string() };
    let pre = ops::prefix_for(&before, start);
    let end = ops::trimmed_end(&before, &rg);
    let first_in_item = leaf.item.as_ref().is_some_and(|_| leaf.blk_idx == 0);
    // 段落の原文を、`head` (記法) と残りの本文に置き換える
    let put = |head: &str| -> String {
        let body = nl(&ops::with_prefix(&rest_md, &format!("{pre}{}", " ".repeat(head.chars().count()))));
        format!("{}{}{}{}", &before[..start], head, body, &before[end..])
    };
    let ok = match kind {
        AutoKind::Heading(n) => {
            if empty {
                // 空の見出し: 段落を取り除き、見出しとして作る空の段落にする (最上位だけ)
                if !leaf.is_top() {
                    return false;
                }
                let (new, p) = rich::remove_block_source(&before, rg);
                land(ed, st, range, new, Landing::Phantom { pos: p }) && {
                    st.set_level(Some(n));
                    true
                }
            } else {
                st.rich = rest;
                st.buf = to_buf(&st.rich);
                st.set_level(Some(n));
                st.caret = Some(0);
                sync_to_source(ed, st, range, CommitKind::Point)
            }
        }
        AutoKind::Bullet | AutoKind::Numbered if !first_in_item => {
            let head: String = st.rich.text.chars().take(caret - 1).collect::<String>() + " ";
            let head = if kind == AutoKind::Bullet { "- ".to_string() } else { head };
            let new = put(&head);
            let landing = if empty {
                Landing::EmptyItem { start }
            } else {
                Landing::Block { start: start + head.len(), caret: Caret::Start }
            };
            land(ed, st, range, new, landing)
        }
        AutoKind::TaskItem if !first_in_item => {
            let new = put("- [ ] ");
            let landing = if empty { Landing::EmptyItem { start } } else { Landing::Block { start: start + 6, caret: Caret::Start } };
            land(ed, st, range, new, landing)
        }
        AutoKind::Quote if empty => {
            if !leaf.is_top() {
                return false;
            }
            let (new, p) = rich::remove_block_source(&before, rg);
            land(ed, st, range, new, Landing::Phantom { pos: p }) && {
                st.quote_new = true;
                true
            }
        }
        AutoKind::Quote => {
            let body = nl(&ops::with_prefix(&rest_md, &format!("{pre}> ")));
            let new = format!("{}> {}{}", &before[..start], body, &before[end..]);
            land(ed, st, range, new, Landing::Block { start: start + 2, caret: Caret::Start })
        }
        AutoKind::Task if first_in_item && leaf.item.as_ref().is_some_and(|c| c.task.is_none()) && !empty => {
            let new = put("[ ] ");
            land(ed, st, range, new, Landing::Block { start: start + 4, caret: Caret::Start })
        }
        AutoKind::Task if first_in_item && leaf.item.as_ref().is_some_and(|c| c.task.is_none()) => {
            // 本文のない項目に戻してから、チェックボックスを付ける (ツールバーのタスクと同じ)
            let item = leaf.item.as_ref().map_or(start, |c| c.item.start);
            let bare = format!("{}{}", before[..start].trim_end_matches(' '), &before[end..]);
            let base = ed.base_dir.clone();
            let leaves = ops::collect_leaves(&crate::markdown::parse(&bare).blocks, &|b| eligible(b, base.as_deref()));
            let c = leaves.iter().find(|l| l.kind == LeafKind::EmptyItem && l.src.start == item).and_then(|l| l.item.clone());
            match c.and_then(|c| ops::set_task(&bare, &c, true, None, Caret::Start)) {
                Some((new, landing)) => land(ed, st, range, new, landing),
                None => false,
            }
        }
        _ => false,
    };
    if ok {
        ed.pre_text = Some(before.clone());
        st.auto_undo = Some(AutoUndo { before, after: ed.cur_text().to_string(), start, caret });
        st.focus_req = true;
    }
    ok
}

/// 段落の末尾での Enter: 段落が ``` (言語つきも) ならコードブロックに、`---`・`***`・`___` なら水平線に変える。変えたら true
fn autoformat_enter(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>) -> bool {
    if st.level.is_some() || st.cell.is_some() || st.ghost.is_some() {
        return false;
    }
    let (Anchor::Block(start), Some(rg)) = (st.anchor, range.clone()) else { return false };
    let t = st.rich.text.trim().to_string();
    if !st.rich.atoms.is_empty() {
        return false;
    }
    let Some(fr) = fresh(ed, st) else { return false };
    let leaf = fr.leaf().clone();
    if leaf.kind != LeafKind::Para || !leaf.is_top() {
        return false;
    }
    let before = ed.cur_text().to_string();
    let caret = st.rich.char_len();
    let fence = ["```", "~~~"].into_iter().find(|f| t.starts_with(f));
    let rule = t.len() >= 3 && ['-', '*', '_'].into_iter().any(|c| t.chars().filter(|&x| x != ' ').all(|x| x == c)) && t.chars().filter(|&x| x != ' ').count() >= 3;
    let ok = if let Some(f) = fence.filter(|f| !t[f.len()..].contains(['`', '~'])) {
        let lang = t[f.len()..].trim();
        let (new, _) = rich::replace_block_source(&before, rg, &format!("```{lang}\n```"));
        land(ed, st, range, new, Landing::Block { start, caret: Caret::Start })
    } else if rule {
        let (new, r) = rich::replace_block_source(&before, rg, "---");
        land(ed, st, range, new, Landing::Phantom { pos: r.end })
    } else {
        false
    };
    if ok {
        ed.pre_text = Some(before.clone());
        st.auto_undo = Some(AutoUndo { before, after: ed.cur_text().to_string(), start, caret });
        st.focus_req = true;
    }
    ok
}

/// 記法をブロックに変えた直後の Ctrl+Z: 打った文字のままの段落に戻す。戻したら true
fn auto_revert(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>) -> bool {
    let Some(u) = st.auto_undo.take() else { return false };
    if u.after != ed.cur_text() {
        return false;
    }
    // やり直すときに戻る場所 (変えた後の編集の状態)
    let landing = match st.anchor {
        Anchor::Block(s) => Landing::Block { start: s, caret: Caret::Index(st.caret.unwrap_or(0)) },
        Anchor::Empty(s) => Landing::EmptyItem { start: s },
        Anchor::New(p) => Landing::Phantom { pos: p },
        Anchor::NewIn { pos, after } => Landing::PhantomIn { pos, after },
    };
    let (level, quote_new) = (st.level, st.quote_new);
    let ok = land(ed, st, range, u.before.clone(), Landing::Block { start: u.start, caret: Caret::Index(u.caret) });
    if ok {
        ed.commit_kind = Some(CommitKind::Revert);
        st.auto_redo = Some(AutoRedo { before: u.before.clone(), after: u.after.clone(), landing, level, quote_new, undo: u });
    }
    ok
}

/// 記法の自動変換を戻した直後の Ctrl+Y: 変えた後の状態に戻す。やり直したら true
fn auto_redo(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>) -> bool {
    let Some(r) = st.auto_redo.take() else { return false };
    if r.before != ed.cur_text() {
        return false;
    }
    let ok = land(ed, st, range, r.after.clone(), r.landing);
    if ok {
        ed.commit_kind = Some(CommitKind::Redo);
        st.set_level(r.level);
        st.quote_new = r.quote_new;
        st.auto_undo = Some(r.undo);
        st.focus_req = true;
    }
    ok
}

/// 直前の、同じ入れ物の中の隣のブロックが、つなげる段落・見出しなら、その葉を返す
fn prev_sibling(fr: &Fresh) -> Option<&Leaf> {
    let leaf = fr.leaf();
    let pl = &fr.leaves[fr.i.checked_sub(1)?];
    (pl.container == leaf.container
        && pl.blk_idx + 1 == leaf.blk_idx
        && pl.editable
        && matches!(pl.kind, LeafKind::Para | LeafKind::Heading(_)))
    .then_some(pl)
}

/// 行頭の BackSpace
/// - 見出しなら段落にする
/// - 最上位・入れ物の中の段落は、前の段落・見出しとつなぐ (引用の最初の段落は引用から出る)
/// - リストの項目は、最初の項目ならリストから出る (入れ子なら字上げ)・それ以外は前の項目につなぐ
fn do_backspace(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>) {
    if st.quote_new {
        // 引用として作ろうとしていた空の段落: 普通の段落に戻す
        st.quote_new = false;
        return;
    }
    if matches!(st.anchor, Anchor::New(_)) && st.level.is_some() {
        // 見出しとして作ろうとしていた空の段落: 普通の段落に戻す
        st.level = None;
        return;
    }
    match st.anchor {
        Anchor::New(pos) => {
            // 空の段落: 前の最上位のブロックが編集できる葉なら、その末尾へ戻る (隣り合っているときだけ)
            // (前が引用・リストなら、その中の最後の葉の末尾へ)
            let n = ed.leaves.iter().filter(|l| l.src.start < pos).count();
            let prev = n.checked_sub(1).filter(|&j| {
                let l = &ed.leaves[j];
                let prev_top = ed.phantom_idx.and_then(|p| p.checked_sub(1)).and_then(|p| ed.blocks.get(p).map(|b| (p, b)));
                l.editable
                    && prev_top.is_some_and(|(p, b)| {
                        (l.is_top() && b.src.start == l.src.start)
                            || (l.top == p && matches!(b.kind, BlockKind::Quote { .. } | BlockKind::List { .. }))
                    })
            });
            if let Some(j) = prev {
                ed.trans = Some(Trans::Activate { idx: j, caret: Caret::End });
            } else if let Some(t) = ed.phantom_idx.and_then(|p| p.checked_sub(1)) {
                // 前が水平線なら消す。表・コードなら、その最後へ移る (空の段落は消える)
                back_into_solid(ed, st, range, t, pos);
            }
            return;
        }
        Anchor::NewIn { after, .. } => {
            // 直前の葉の末尾へ戻る (直前が引用なら、その中の最後の葉)
            let j = ed.by_start.get(&after).copied().or_else(|| {
                let b = ops::find_nested(ed.blocks, after)?;
                ed.leaves.iter().rposition(|l| l.editable && b.src.start <= l.src.start && l.src.end <= b.src.end)
            });
            if let Some(j) = j {
                ed.trans = Some(Trans::Activate { idx: j, caret: Caret::End });
            }
            return;
        }
        _ => {}
    }
    if st.code.is_some() {
        return;
    }
    if matches!(st.anchor, Anchor::Block(_)) && st.level.is_some() {
        st.level = None;
        st.caret = Some(0);
        sync_to_source(ed, st, range, CommitKind::Point);
        return;
    }
    let Some(fr) = fresh(ed, st) else { return };
    let leaf = fr.leaf().clone();
    let text = ed.cur_text().to_string();
    let is_empty_item = leaf.kind == LeafKind::EmptyItem;
    let md_cur = body_of(None, &st.rich, &st.conv);
    let res = if let Some(c) = leaf.item.clone().filter(|_| leaf.blk_idx == 0) {
        let para_start = (!is_empty_item).then_some(leaf.src.start);
        if c.idx == 0 {
            if c.parent.is_some() {
                ops::outdent_item(&text, &c, para_start, Caret::Start)
            } else if is_empty_item {
                ops::leave_list(&text, &c, None)
            } else {
                ops::leave_list(&text, &c, Some((&md_cur, Caret::Start)))
            }
        } else {
            merge_into_prev_item(&fr, &text, &c, st)
        }
    } else if let (Some(q), Some(rg)) = (leaf.quote.clone().filter(|_| leaf.blk_idx == 0), range.clone()) {
        // 引用の最初の段落: 引用から出る
        Some(ops::leave_quote(&text, &q, &rg, &md_cur, Caret::Start))
    } else {
        let merged = range.clone().and_then(|rg| merge_prev_sibling(&fr, &text, &rg, st));
        if merged.is_none() && leaf.is_top() {
            if let Some(t) = leaf.top.checked_sub(1) {
                let start = leaf.src.start;
                back_into_solid(ed, st, range, t, start);
                return;
            }
        }
        merged
    };
    apply_res(ed, st, range, res);
}

/// 最上位の段落 (まだ原文にない空の段落を含む。`pos` はその位置) の先頭の BackSpace で、前の最上位のブロック `t` が
/// 水平線ならそれを消し (段落はそのまま)、数式・HTML なら選び、表・コードならその最後へ移る
fn back_into_solid(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, t: usize, pos: usize) {
    let Some(b) = ed.blocks.get(t) else { return };
    match b.kind {
        BlockKind::Rule => {
            let (new, p) = rich::remove_block_source(ed.cur_text(), b.src.clone());
            let landing = match st.anchor {
                Anchor::New(_) => Landing::Phantom { pos: p },
                _ => Landing::Block { start: p, caret: Caret::Start },
            };
            land(ed, st, range, new, landing);
        }
        // 数式・HTML: 消す前に、まず選ぶ (もう一度 BackSpace で消える)
        BlockKind::Math { .. } | BlockKind::Html { .. } => ed.trans = Some(Trans::Obj(b.src.start)),
        BlockKind::Table { .. } | BlockKind::Code { .. } => {
            let _ = pos;
            if let Some(j) = ed.leaves.iter().rposition(|l| l.top == t && l.editable) {
                ed.trans = Some(Trans::Activate { idx: j, caret: Caret::End });
            }
        }
        _ => {}
    }
}

/// 最上位の段落 (`pos` はまだ原文にない空の段落の位置) の末尾の Delete で、次の最上位のブロック `t` が
/// 水平線ならそれを消し、数式・HTML なら選び、表・コードなら (空の段落のときだけ) その最初へ移る
fn delete_into_solid(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, t: usize, cur_start: Option<usize>) {
    let Some(b) = ed.blocks.get(t) else { return };
    match b.kind {
        BlockKind::Rule => {
            let (new, _) = rich::remove_block_source(ed.cur_text(), b.src.clone());
            let landing = match (st.anchor, cur_start) {
                (Anchor::New(p), _) => Landing::Phantom { pos: p },
                (_, Some(s)) => Landing::Block { start: s, caret: Caret::End },
                _ => return,
            };
            land(ed, st, range, new, landing);
        }
        BlockKind::Math { .. } | BlockKind::Html { .. } => ed.trans = Some(Trans::Obj(b.src.start)),
        BlockKind::Table { .. } | BlockKind::Code { .. } if matches!(st.anchor, Anchor::New(_)) => {
            if let Some(j) = ed.leaves.iter().position(|l| l.top == t && l.editable) {
                ed.trans = Some(Trans::Activate { idx: j, caret: Caret::Start });
            }
        }
        _ => {}
    }
}

/// 直前の兄弟のブロック (段落・見出し) の末尾に、いまの段落をつなぐ
fn merge_prev_sibling(fr: &Fresh, text: &str, rg: &Range<usize>, st: &Active) -> Option<(String, Landing)> {
    let pl = prev_sibling(fr)?;
    let pb = ops::find_block(&fr.doc.blocks, pl.src.start)?;
    let (plevel, prich) = block_rich(pb)?;
    let pconv = Conventions::detect(slice(text, &pb.src));
    let join = prich.char_len();
    let merged = RichText::concat(&prich, &st.rich);
    let body = md_of(plevel, &merged, &pconv);
    let pref = ops::prefix_for(text, pl.src.start);
    let (new, _) = rich::replace_block_source(text, pl.src.start..rg.end, &ops::with_prefix(&body, &pref));
    Some((new, Landing::Block { start: pl.src.start, caret: Caret::Index(join) }))
}

/// 項目の最初の段落を、直前の項目の最後の段落につなぐ (この項目の子は、直前の項目に移る)
fn merge_into_prev_item(fr: &Fresh, text: &str, c: &ops::ItemCtx, st: &Active) -> Option<(String, Landing)> {
    let leaf = fr.leaf();
    let prev = c.items.get(c.idx.checked_sub(1)?)?;
    let t = fr.leaves.iter().filter(|l| l.src.start >= prev.start && l.src.end <= prev.end).last()?;
    if t.kind != LeafKind::Para || !t.editable {
        return None;
    }
    let tb = ops::find_block(&fr.doc.blocks, t.src.start)?;
    let (_, trich) = block_rich(tb)?;
    let join = trich.char_len();
    let tconv = Conventions::detect(slice(text, &tb.src));
    let merged = RichText::concat(&trich, &st.rich);
    let md = body_of(None, &merged, &tconv);
    let cur_para = if leaf.kind == LeafKind::EmptyItem {
        let e = ops::item_text_end(text, &c.item);
        e..e
    } else {
        leaf.src.clone()
    };
    ops::merge_item(text, c, &t.src, &md, &cur_para, join)
}

/// 行末の Delete: 次の兄弟の段落・見出しをつなぐ
fn do_delete(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>) {
    if let Anchor::New(_) = st.anchor {
        // 空の段落: 次が水平線なら消す、表・コードならその最初へ
        if let Some(t) = ed.phantom_idx {
            delete_into_solid(ed, st, range, t, None);
        }
        return;
    }
    if !matches!(st.anchor, Anchor::Block(_)) || st.code.is_some() {
        return;
    }
    let Some(rg) = range.clone() else { return };
    let Some(fr) = fresh(ed, st) else { return };
    let leaf = fr.leaf().clone();
    // 最上位の段落・見出しの次が水平線: 水平線を消す (数式・HTML は選ぶ)
    if leaf.is_top() && ed.blocks.get(leaf.top + 1).is_some_and(is_obj) {
        delete_into_solid(ed, st, range, leaf.top + 1, Some(rg.start));
        return;
    }
    let Some(nl) = fr.leaves.get(fr.i + 1) else { return };
    if nl.container != leaf.container
        || nl.blk_idx != leaf.blk_idx + 1
        || !nl.editable
        || !matches!(nl.kind, LeafKind::Para | LeafKind::Heading(_))
    {
        return;
    }
    let Some(nb) = ops::find_block(&fr.doc.blocks, nl.src.start) else { return };
    let Some((_, nrich)) = block_rich(nb) else { return };
    let text = ed.cur_text().to_string();
    let join = st.rich.char_len();
    let merged = RichText::concat(&st.rich, &nrich);
    let body = md_of(st.level, &merged, &st.conv);
    let pref = ops::prefix_for(&text, leaf.src.start);
    let (new, _) = rich::replace_block_source(&text, rg.start..nl.src.end, &ops::with_prefix(&body, &pref));
    land(ed, st, range, new, Landing::Block { start: rg.start, caret: Caret::Index(join) });
}

/// Tab / Shift+Tab: リストの項目の字下げ・字上げ (項目の最初の段落・本文のない項目のとき)。それ以外では何もしない
fn do_tab(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, ctl: &Ctl, back: bool) {
    if st.code.is_some() {
        return;
    }
    let Some(fr) = fresh(ed, st) else { return };
    let leaf = fr.leaf().clone();
    let Some(c) = leaf.item.clone().filter(|_| leaf.blk_idx == 0) else { return };
    let text = ed.cur_text().to_string();
    let para_start = (leaf.kind != LeafKind::EmptyItem).then_some(leaf.src.start);
    let caret = Caret::Index(ctl.caret);
    let res = if back {
        ops::outdent_item(&text, &c, para_start, caret)
    } else {
        ops::indent_item(&text, &c, para_start, caret)
    };
    apply_res(ed, st, range, res);
}

/// ブロックの種類を変える指示 (箇条書き・番号付き・タスク・引用・コードブロック・水平線)。構造を変えたら true
/// 脚注の名前に使う、まだ使っていない番号 (数字の名前の最大 + 1)
fn next_footnote_label(text: &str) -> String {
    // 数字の名前だけを見る (`[^` の後ろの短い範囲だけを調べ、長い文字列を作らない)
    let mut used = std::collections::HashSet::new();
    let mut max = 0u64;
    let b = text.as_bytes();
    let mut i = 0;
    while let Some(k) = text[i..].find("[^") {
        let s = i + k + 2;
        let mut e = s;
        while e < b.len() && e - s < 24 && (b[e].is_ascii_digit() || b[e] == b' ') {
            e += 1;
        }
        if e < b.len() && b[e] == b']' {
            if let Ok(n) = text[s..e].trim().parse::<u64>() {
                used.insert(n);
                max = max.max(n);
            }
        }
        i = s;
    }
    // 最大の番号の次 (あふれるときは、使っていない番号を 1 から探す)
    match max.checked_add(1) {
        Some(n) => n.to_string(),
        None => (1u64..).find(|n| !used.contains(n)).unwrap_or(1).to_string(),
    }
}

/// 脚注を作る: カーソルの位置 (選択は置き換える) に参照を入れ、文書の最後に空の本文を足して、本文の編集に移る
fn insert_footnote(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, ctl: &Ctl) -> bool {
    if st.code.is_some() || st.ghost.is_some() {
        return false;
    }
    let label = next_footnote_label(ed.cur_text());
    let (a, b) = ctl.sel;
    let mid = RichText::from_inlines(&[Inline::FootnoteRef(label.clone())]);
    st.rich = RichText::concat(&RichText::concat(&st.rich.split_at(a).0, &mid), &st.rich.split_at(b).1);
    st.buf = to_buf(&st.rich);
    st.caret = Some(a + 1);
    sync_to_source(ed, st, range, CommitKind::Point);
    let mut new = ed.cur_text().to_string();
    let eol = if new.contains("\r\n") { "\r\n" } else { "\n" };
    if !new.is_empty() && !new.ends_with('\n') {
        new.push_str(eol);
    }
    if !new.is_empty() && !new.ends_with(&format!("{eol}{eol}")) {
        new.push_str(eol);
    }
    let start = new.len();
    new.push_str(&format!("[^{label}]:{eol}"));
    land(ed, st, range, new, Landing::EmptyItem { start })
}

fn block_cmd(ed: &mut EdRt, st: &mut Active, range: &mut Option<Range<usize>>, cmd: FormatCmd, ctl: &Ctl) -> bool {
    let text = ed.cur_text().to_string();
    // まだ原文にない空の段落
    match st.anchor {
        Anchor::New(pos) => {
            let res = match cmd {
                FormatCmd::Bullet | FormatCmd::Numbered | FormatCmd::Task => {
                    let head = match cmd {
                        FormatCmd::Bullet => "- ",
                        FormatCmd::Numbered => "1. ",
                        _ => "- [ ] ",
                    };
                    let (new, r) = rich::insert_block_source(&text, pos, head);
                    Some((new, Landing::EmptyItem { start: r.start }))
                }
                FormatCmd::Rule => Some(ops::insert_rule(&text, pos)),
                _ => None,
            };
            return apply_res(ed, st, range, res);
        }
        Anchor::NewIn { after, .. } => {
            let res = if cmd == FormatCmd::Rule {
                fresh_at(ed, after).map(|fr| {
                    let top_end = fr.doc.blocks[fr.leaf().top].src.end;
                    ops::insert_rule(&text, top_end)
                })
            } else {
                None
            };
            return apply_res(ed, st, range, res);
        }
        _ => {}
    }
    let Some(fr) = fresh(ed, st) else { return false };
    let leaf = fr.leaf().clone();
    let is_empty_item = leaf.kind == LeafKind::EmptyItem;
    let is_code = st.code.is_some();
    let caret = Caret::Index(ctl.caret);
    let md = if is_empty_item || is_code { String::new() } else { body_of(None, &st.rich, &st.conv) };
    let rg = range.clone();
    let item = leaf.item.clone().filter(|_| leaf.blk_idx == 0);
    let para_start = (!is_empty_item).then_some(leaf.src.start);
    // 項目を、リストから出して普通の段落にする (入れ子の項目は、1 段字上げする)
    let item_off = |c: &ops::ItemCtx| -> Option<(String, Landing)> {
        if c.parent.is_some() {
            return ops::outdent_item(&text, c, para_start, caret);
        }
        let m = (!is_empty_item).then_some((md.as_str(), caret));
        ops::leave_list(&text, c, m)
    };
    let res: Option<(String, Landing)> = match cmd {
        FormatCmd::Bullet | FormatCmd::Numbered | FormatCmd::Task => {
            if is_code {
                None
            } else if let Some(c) = item.as_ref() {
                match cmd {
                    FormatCmd::Bullet if !c.ordered && c.task.is_none() => item_off(c),
                    FormatCmd::Bullet if c.ordered => ops::convert_list(&text, c, false, para_start, caret),
                    FormatCmd::Bullet => ops::set_task(&text, c, false, para_start, caret),
                    FormatCmd::Numbered if c.ordered && c.task.is_none() => item_off(c),
                    FormatCmd::Numbered if !c.ordered => ops::convert_list(&text, c, true, para_start, caret),
                    FormatCmd::Numbered => ops::set_task(&text, c, false, para_start, caret),
                    _ => ops::set_task(&text, c, c.task.is_none(), para_start, caret),
                }
            } else if !is_empty_item {
                // (引用の中・項目の 2 つめ以降の段落も、その中で項目にする)
                let kind = match cmd {
                    FormatCmd::Bullet => ops::NewMarker::Bullet,
                    FormatCmd::Numbered => ops::NewMarker::Numbered,
                    _ => ops::NewMarker::Task,
                };
                rg.as_ref().map(|rg| ops::para_to_item(&text, rg, &md, kind, caret))
            } else {
                None
            }
        }
        FormatCmd::Quote => match (leaf.quote.as_ref(), rg.as_ref()) {
            (Some(q), Some(rg)) if !is_code && item.is_none() => Some(ops::leave_quote(&text, q, rg, &md, caret)),
            _ if !is_empty_item && !is_code => rg.as_ref().map(|rg| ops::para_to_quote(&text, rg, &md, caret)),
            _ => None,
        },
        FormatCmd::CodeBlock => match rg.as_ref() {
            Some(rg) if is_code => {
                // コードブロック → 段落: 行は強制改行でつなぐ (空の行は除く)
                let lines: Vec<&str> = st.buf.lines().filter(|l| !l.trim().is_empty()).collect();
                let body = RichText::plain(&lines.join("\n")).to_markdown(&Conventions::default());
                Some(ops::code_to_para(&text, rg, &body, Caret::Start))
            }
            Some(rg) if !is_code && !is_empty_item => Some(ops::para_to_code(&text, rg, &rich_plain(&st.rich))),
            _ => None,
        },
        FormatCmd::Rule => {
            let top_end = fr.doc.blocks[leaf.top].src.end;
            Some(ops::insert_rule(&text, top_end))
        }
        _ => None,
    };
    apply_res(ed, st, range, res)
}


/// 編集中の欄の、検索の強調から除く範囲 (選択。フォーカスがあるときだけ) と、変換中か
fn edit_cut(out: &egui::text_edit::TextEditOutput, composing: bool) -> Option<((usize, usize), bool)> {
    if !out.response.has_focus() {
        return None;
    }
    let [a, b] = out.cursor_range?.sorted_cursors();
    let (a, b) = (a.ccursor.index, b.ccursor.index);
    (a < b).then_some(((a, b), composing))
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
        cursor_rect: Option<egui::Rect>,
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
        /// 描く別の入力欄 (ソースの編集欄の代わり)。あれば画面の下に出す
        other: Option<egui::Id>,
        paste_kind: tableops::PasteKind,
        /// 押している修飾キー
        mods: Modifiers,
        /// 最後にコピーした文字列 (表の範囲のコピーのタブ区切り)
        copied: String,
        /// 最後にコピーした表の範囲
        copy: Option<TableCopy>,
        /// 貼り付けを、RsEditor でコピーした表として扱う
        clip: Option<tableops::TableClip>,
        /// 次のフレームで、このスクロール量にする
        scroll: Option<f32>,
        /// 最後にコピーした段落
        bcopy: Option<BlocksCopy>,
        /// 貼り付けを、RsEditor でコピーした段落 (この Markdown) として扱う
        blocks_clip: Option<String>,
        /// 記法の自動変換を切る
        no_auto: bool,
        /// 次のフレームで、編集欄へのフォーカスの指示を渡す
        focus: bool,
        /// 検索 (色付け・一致の一覧)
        find: Option<PreviewFind>,
        /// 最後のフレームの検索の一致
        hits: Vec<PreviewHit>,
    }

    impl H {
        fn new(src: &str) -> H {
            let ctx = egui::Context::default();
            ctx.set_fonts(crate::build_font_definitions());
            let mut h = H {
                cursor_rect: None,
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
                other: None,
                paste_kind: tableops::PasteKind::Plain,
                mods: Modifiers::NONE,
                copied: String::new(),
                copy: None,
                clip: None,
                scroll: None,
                bcopy: None,
                blocks_clip: None,
                no_auto: false,
                focus: false,
                find: None,
                hits: Vec::new(),
            };
            h.settle_frames(2);
            h
        }

        fn frame(&mut self, events: Vec<Event>, fmt: Option<FormatCmd>) -> PreviewOutput {
            self.t += 0.05;
            TEST_IMG_RECTS.with(|v| v.borrow_mut().clear());
            let paste = events.iter().find_map(|e| match e {
                Event::Paste(raw) => Some(self.paste_kind.content(raw, self.clip.clone(), self.blocks_clip.clone())),
                _ => None,
            });
            let raw = egui::RawInput {
                time: Some(self.t),
                events,
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
                modifiers: self.mods,
                ..Default::default()
            };
            let opts = ViewOpts { font_size: 14.0, base_dir: None, scroll_to: None, set_scroll_y: self.scroll.take(), find: self.find.clone() };
            let focus = std::mem::take(&mut self.focus);
            let ein = EditIn {
                text: &self.text,
                editable: true,
                composing: self.composing,
                segs: &[],
                format_cmd: fmt,
                paste: paste.as_ref(),
                autoformat: !self.no_auto,
                focus,
            };
            let mut out = None;
            let mut top = 0.0;
            let doc = &self.doc;
            let other = self.other;
            let full = self.ctx.run(raw, |ctx| {
                if let Some(id) = other {
                    egui::TopBottomPanel::bottom("other_panel").show(ctx, |ui| {
                        let mut s = String::new();
                        ui.add(egui::TextEdit::singleline(&mut s).id(id));
                    });
                }
                egui::CentralPanel::default().show(ctx, |ui| {
                    top = ui.cursor().top();
                    out = Some(show_edit(ui, doc, &opts, &ein, egui::Id::new("t")));
                });
            });
            self.cursor_rect = full.platform_output.ime.map(|ime| ime.cursor_rect);
            if !full.platform_output.copied_text.is_empty() {
                self.copied = full.platform_output.copied_text.clone();
            }
            let out = out.unwrap();
            if let Some(c) = &out.table_copy {
                self.copied = c.tsv.clone();
                self.copy = Some(c.clone());
            }
            if let Some(c) = &out.blocks_copy {
                self.copied = c.plain.clone();
                self.bcopy = Some(c.clone());
            }
            self.top = top;
            self.hits = out.find_hits.clone();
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

        fn settle_frames(&mut self, frames: usize) {
            math::settled_frames(frames, || {
                self.frame(vec![], None);
                ((), math_pending(&self.ctx) == 0)
            });
        }

        fn settle(&mut self) {
            self.settle_frames(3);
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

    /// 編集欄へのフォーカスの指示: 空の文書なら最初の空の段落に入り、クリックせずに打てる
    #[test]
    fn focus_on_empty_doc_starts_a_paragraph() {
        // 指示が無ければ、打っても何も入らない
        let mut h = H::new("");
        h.type_text("abc");
        assert_eq!(h.text, "");
        // 指示があれば、そのまま打てる
        // 指示と同じフレームの入力から受け取る (最初の 1 文字を取りこぼさない)
        let mut h = H::new("");
        h.focus = true;
        h.type_text("abc");
        assert_eq!(h.text.trim_end(), "abc");
        // 指示の次のフレームで検索欄などへフォーカスが移ったら、本文は取り返さない
        let mut h = H::new("");
        h.other = Some(egui::Id::new("other_field"));
        h.focus = true;
        h.frame(vec![], None);
        h.ctx.memory_mut(|m| m.request_focus(egui::Id::new("other_field")));
        h.frame(vec![], None);
        h.type_text("q");
        assert_eq!(h.text, "", "ほかの欄へ移した後の入力は本文に入らない");
        // 空でない文書では、指示があっても編集を始めない (どこに入るかを勝手に決めない)
        let mut h = H::new("x\n");
        h.focus = true;
        h.frame(vec![], None);
        h.frame(vec![], None);
        h.type_text("y");
        assert_eq!(h.text, "x\n");
    }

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
    fn enter_at_the_bottom_scrolls_to_the_caret() {
        let long: String = (0..60).map(|i| format!("段落 {i} の文字です。

")).collect();
        let mut h = H::new(&long);
        // 画面の下の端にある段落
        let i = (0..h.blocks.len()).rev().find(|&i| h.top + h.blocks[i].2 < 590.0).unwrap();
        h.click_block(i);
        h.key(Key::End, Modifiers::NONE);
        let mut y = 0.0;
        for _ in 0..4 {
            h.key(Key::Enter, Modifiers::NONE);
            h.type_text("x");
            y = h.frame(vec![], None).scroll_y;
        }
        assert!(y > 0.0, "カーソルが見えるようにスクロールする: {y}");
        // スクロールした後も、打った段落に入る
        assert!(h.text.contains("x

x

x

x"), "{:?}", &h.text[h.text.len() - 80..]);
        // ホイールなどで動かしたスクロールは、カーソルが動かなければ戻さない
        h.frame(vec![Event::MouseWheel { unit: egui::MouseWheelUnit::Point, delta: egui::vec2(0.0, -300.0), modifiers: Modifiers::NONE }], None);
        h.settle();
        let y2 = h.frame(vec![], None).scroll_y;
        assert!(y2 > y, "{y} -> {y2}");
    }

    #[test]
    fn shift_enter_at_the_bottom_scrolls_to_the_caret() {
        // 最後の段落で、打たずに Shift+Enter (段落の中の改行) を続ける
        let long: String = (0..60).map(|i| format!("段落 {i} の文字です。

")).collect();
        let mut h = H::new(&long);
        // 画面の下の端にある段落
        let i = (0..h.blocks.len()).rev().find(|&i| h.top + h.blocks[i].2 < 590.0).unwrap();
        h.click_block(i);
        h.key(Key::End, Modifiers::NONE);
        let mut ys = Vec::new();
        for _ in 0..6 {
            h.key(Key::Enter, Modifiers::SHIFT);
            h.frame(vec![], None);
            ys.push(h.frame(vec![], None).scroll_y);
        }
        assert!(ys.windows(2).all(|w| w[1] > w[0] + 1.0), "改行のたびに下へスクロールする: {ys:?}");
    }

    #[test]
    fn shift_enter_in_the_last_paragraph_scrolls_to_the_caret() {
        // 文書の最後の段落 (下に何もない) を、いちばん下までスクロールしてから編集する
        let long: String = (0..60).map(|i| format!("段落 {i} の文字です。\n\n")).collect();
        let mut h = H::new(&long);
        h.scroll = Some(100000.0);
        h.frame(vec![], None);
        h.settle();
        let y0 = h.frame(vec![], None).scroll_y;
        assert!(y0 > 0.0);
        // 最後の段落をクリック (位置はスクロールした分だけ上にある)
        let (_, b0, b1) = h.blocks[h.blocks.len() - 1].clone();
        let y = h.top + (b0 + b1) / 2.0 - y0;
        assert!(y < 600.0, "{y}");
        h.frame(h.ptr(70.0, y, None), None);
        h.frame(h.ptr(70.0, y, Some(true)), None);
        h.frame(h.ptr(70.0, y, Some(false)), None);
        h.settle();
        h.key(Key::End, Modifiers::NONE);
        let mut ys = vec![h.frame(vec![], None).scroll_y];
        for _ in 0..4 {
            h.key(Key::Enter, Modifiers::SHIFT);
            ys.push(h.frame(vec![], None).scroll_y);
        }
        assert!(ys.windows(2).all(|w| w[1] > w[0] + 1.0), "改行のたびに下へスクロールする: {ys:?}");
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
        assert!(h.info.is_none(), "ほかの段落まで引きずったので、複数の段落の選択になる");
    }

    /// 長い行のコードブロックを持つ文書
    fn long_code_doc() -> String {
        format!("前

```
{}
short
```

後
", "x".repeat(400))
    }

    #[test]
    fn code_hscrollbar_press_does_not_activate_but_text_does() {
        let mut h = H::new(&long_code_doc());
        h.settle();
        let (_, _, y1) = h.blocks[1].clone();
        // 下端の帯 (横スクロールバー) の上で押す
        let yb = h.top + y1 - 8.0 - 3.0;
        h.frame(h.ptr(100.0, yb, None), None);
        h.frame(h.ptr(100.0, yb, Some(true)), None);
        // 押したまま枠の中 (文字の上) へ動かしても、編集には入らない
        h.frame(h.ptr(100.0, h.top + y1 - 8.0 - 20.0, None), None);
        h.frame(h.ptr(100.0, h.top + y1 - 8.0 - 20.0, Some(false)), None);
        h.settle();
        assert!(h.info.is_none(), "スクロールバーの上では編集に入らない");
        // 文字の上 (1 行目) を押すと入る
        let yt = h.top + y1 - 8.0 - 26.0 + 5.0;
        h.frame(h.ptr(100.0, yt, None), None);
        h.frame(h.ptr(100.0, yt, Some(true)), None);
        h.frame(h.ptr(100.0, yt, Some(false)), None);
        h.settle();
        assert!(h.info.is_some_and(|i| i.code_block), "文字の上を押すと編集に入る");
    }

    #[test]
    fn active_code_does_not_wrap_and_keeps_scroll() {
        let mut h = H::new(&long_code_doc());
        h.click_block(1);
        assert!(h.info.as_ref().is_some_and(|i| i.code_block), "コードブロックの編集に入る");
        // 折り返さない: 表示の行数が論理行数 (長い行・short) のまま
        let (_, rows) = code_scroll(&h);
        assert_eq!(rows, 2, "長い行が折り返されない");
        // 中身の先頭 (長い行の行頭) では横スクロールは 0。行末へ動かすと進む
        h.key(Key::Home, Modifiers::CTRL);
        let (before, _) = code_scroll(&h);
        h.key(Key::End, Modifiers::NONE);
        let (after, _) = code_scroll(&h);
        assert!(after > before, "行末へ動かすと横スクロールが進む: {before} -> {after}");
        assert_eq!(h.text, long_code_doc());
    }

    #[test]
    fn code_hscroll_is_kept_from_passive_to_active() {
        let mut h = H::new(&long_code_doc());
        // 読み取りの表示で横にスクロールしておく (バーの帯をつかんで右へ)
        let (_, _, y1) = h.blocks[1].clone();
        let yb = h.top + y1 - 8.0 - 3.0;
        h.frame(h.ptr(60.0, yb, None), None);
        h.frame(h.ptr(60.0, yb, Some(true)), None);
        for x in [100.0, 300.0, 500.0] {
            h.frame(h.ptr(x, yb, None), None);
        }
        h.frame(h.ptr(500.0, yb, Some(false)), None);
        h.settle();
        assert!(h.info.is_none());
        // 編集に入る (文字の上)
        let yt = h.top + y1 - 8.0 - 26.0 + 5.0;
        h.frame(h.ptr(300.0, yt, None), None);
        h.frame(h.ptr(300.0, yt, Some(true)), None);
        h.frame(h.ptr(300.0, yt, Some(false)), None);
        h.settle();
        assert!(h.info.is_some_and(|i| i.code_block));
        let (x, _) = code_scroll(&h);
        assert!(x > 0.0, "編集に入っても横スクロールの位置を引き継ぐ: {x}");
    }

    /// 編集中のコードブロックの (横スクロールの位置, 表示の行数) (テスト用)
    fn code_scroll(h: &H) -> (f32, usize) {
        h.ctx.data(|d| d.get_temp::<(f32, usize)>(egui::Id::new("test_code_hscroll"))).unwrap_or((0.0, 0))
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
        let mut h = H::new("First\n\n---\n\nLast\n");
        h.click_block(2);
        h.caret_at(0);
        h.key(Key::ArrowLeft, Modifiers::NONE);
        h.type_text("+");
        assert_eq!(h.text, "First+\n\n---\n\nLast\n");
    }

    const TABLE: &str = "First\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\nLast\n";

    /// 表の前の段落から、矢印キーで最初のセルの編集に入る
    fn enter_table() -> H {
        let mut h = H::new(TABLE);
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::ArrowRight, Modifiers::NONE);
        assert!(h.info.is_some_and(|i| i.cell && i.cell_head), "最初のセルの編集に入る");
        h
    }

    #[test]
    fn table_cells_are_edited_and_navigated() {
        let mut h = enter_table();
        h.type_text("X");
        assert_eq!(h.text, "First\n\n| Xa | b |\n|---|---|\n| 1 | 2 |\n\nLast\n");
        // Tab で右のセルへ (末尾から)
        h.key(Key::Tab, Modifiers::NONE);
        h.type_text("Y");
        assert_eq!(h.text, "First\n\n| Xa | bY |\n|---|---|\n| 1 | 2 |\n\nLast\n");
        // Enter で下のセルへ
        h.key(Key::Enter, Modifiers::NONE);
        assert!(h.info.is_some_and(|i| i.cell && !i.cell_head));
        h.type_text("Z");
        assert_eq!(h.text, "First\n\n| Xa | bY |\n|---|---|\n| 1 | 2Z |\n\nLast\n");
        // 最後の行で Enter: 行を足して、その行の同じ列へ
        h.key(Key::Enter, Modifiers::NONE);
        h.type_text("W");
        assert_eq!(h.text, "First\n\n| Xa | bY |\n|---|---|\n| 1 | 2Z |\n|   | W |\n\nLast\n");
        // Shift+Enter は <br>、| は \|
        h.key(Key::Enter, Modifiers::SHIFT);
        h.type_text("v|w");
        assert!(h.text.contains("| W<br>v\\|w |"), "{}", h.text);
        // 最後のセルで Tab: 行を足して、その行の最初のセルへ
        h.key(Key::Tab, Modifiers::NONE);
        h.type_text("Q");
        assert!(h.text.contains("\n| Q |   |\n\nLast"), "{}", h.text);
        // Shift+Tab で前のセルへ戻る
        h.key(Key::Tab, SHIFT);
        h.type_text("R");
        assert!(h.text.contains("| W<br>v\\|wR |"), "{}", h.text);
        // 上の行・表の外へ
        h.key(Key::ArrowUp, Modifiers::NONE);
        h.key(Key::ArrowUp, Modifiers::NONE);
        h.key(Key::ArrowUp, Modifiers::NONE);
        h.type_text("S");
        assert!(h.text.contains("| Xa | bYS |"), "{}", h.text);
        h.key(Key::ArrowUp, Modifiers::NONE);
        h.type_text("T");
        assert!(h.text.starts_with("FirstT\n"), "{}", h.text);
    }

    #[test]
    fn table_rows_and_columns_from_commands() {
        let mut h = enter_table();
        h.key(Key::Enter, Modifiers::NONE); // 本文の行の最初のセルへ
        let cmd = |h: &mut H, c: TableCmd| {
            h.frame(vec![], Some(FormatCmd::Table(c)));
            h.settle();
        };
        cmd(&mut h, TableCmd::RowAbove);
        h.type_text("n");
        assert_eq!(h.text, "First\n\n| a | b |\n|---|---|\n| n |   |\n| 1 | 2 |\n\nLast\n");
        cmd(&mut h, TableCmd::ColRight);
        h.type_text("c");
        assert_eq!(h.text, "First\n\n| a |   | b |\n|---| --- |---|\n| n | c |   |\n| 1 |   | 2 |\n\nLast\n");
        cmd(&mut h, TableCmd::Align(Align::Center));
        assert!(h.text.contains("|---| :---: |---|"), "{}", h.text);
        cmd(&mut h, TableCmd::DelCol);
        assert_eq!(h.text, "First\n\n| a | b |\n|---|---|\n| n |   |\n| 1 | 2 |\n\nLast\n");
        cmd(&mut h, TableCmd::DelRow);
        assert_eq!(h.text, TABLE);
        // 見出しや段落を作る指示は、セルでは何もしない
        h.frame(vec![], Some(FormatCmd::Heading(2)));
        h.frame(vec![], Some(FormatCmd::Bullet));
        h.settle();
        assert_eq!(h.text, TABLE);
        // 太字はセルの中で使える
        h.key(Key::A, CTRL);
        h.key(Key::B, CTRL);
        assert!(h.text.contains("| 1 | **2** |"), "{}", h.text);
    }

    #[test]
    fn clicking_a_cell_edits_it() {
        let mut h = H::new(TABLE);
        let (_, y0, _) = h.blocks[1].clone();
        // 本文の行の最初のセルの、文字の右の余白
        let (x, y) = (45.0, h.top + y0 + 1.0 + 33.0 + 16.0);
        h.frame(h.ptr(x, y, None), None);
        h.frame(h.ptr(x, y, Some(true)), None);
        h.frame(h.ptr(x, y, Some(false)), None);
        h.settle();
        assert!(h.info.is_some_and(|i| i.cell && !i.cell_head));
        h.type_text("k");
        assert_eq!(h.text, "First\n\n| a | b |\n|---|---|\n| 1k | 2 |\n\nLast\n");
    }

    #[test]
    fn review2_refused_paste_is_not_inserted_as_plain_text() {
        let mut h = enter_table3();
        let before = h.commits.len();
        h.clip = Some(tableops::TableClip { cells: vec![vec!["x|y".into(), "z".into()]], ..Default::default() });
        let out = h.frame(vec![Event::Paste("x|y\tz".into())], None);
        h.settle();
        assert!(out.notice.is_some());
        assert_eq!(h.text, TABLE3);
        assert_eq!(h.commits.len(), before);
    }

    #[test]
    fn pasting_tsv_fills_cells_and_makes_tables() {
        // セルの中: 右下へ流し込み、足りない行・列を足す
        let mut h = enter_table();
        h.key(Key::Enter, Modifiers::NONE);
        h.key(Key::Tab, Modifiers::NONE);
        h.frame(vec![Event::Paste("x\ty\r\np\tq\r\n".into())], None);
        h.settle();
        assert_eq!(h.text, "First\n\n| a | b |   |\n|---|---| --- |\n| 1 | x | y |\n|   | p | q |\n\nLast\n");
        // 1 つの値 (タブ・改行なし) は、普通の貼り付け
        h.frame(vec![Event::Paste("Z".into())], None);
        h.settle();
        assert!(h.text.contains("| 1 | xZ | y |"), "{}", h.text);
        // 表の外: 表計算ソフトからの貼り付けなら、段落の後ろに表を入れて、その最初のセルへ
        let mut h = H::new("Para\n\nEnd\n");
        h.paste_kind = tableops::PasteKind::Table;
        h.click_block(0);
        h.frame(vec![Event::Paste("h1\th2\n1\t2\n".into())], None);
        h.settle();
        assert_eq!(h.text, "Para\n\n| h1 | h2 |\n| --- | --- |\n| 1 | 2 |\n\nEnd\n");
        assert!(h.info.is_some_and(|i| i.cell && i.cell_head));
        // 表計算ソフトからでなければ、普通の貼り付け
        let mut h = H::new("Para\n\nEnd\n");
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.frame(vec![Event::Paste("a\tb".into())], None);
        h.settle();
        assert!(!h.text.contains("| a |"), "{}", h.text);
    }

    #[test]
    fn down_from_last_table_row_makes_paragraph_below() {
        let mut h = H::new("First\n\n| a |\n|---|\n| 1 |\n");
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::ArrowRight, Modifiers::NONE);
        h.key(Key::ArrowDown, Modifiers::NONE);
        assert!(h.info.is_some_and(|i| i.cell && !i.cell_head));
        // 最後の行で ↓: 表の下の空の段落へ (打つまで原文は変えない)
        h.key(Key::ArrowDown, Modifiers::NONE);
        assert!(h.info.is_some_and(|i| !i.cell));
        assert_eq!(h.text, "First\n\n| a |\n|---|\n| 1 |\n");
        h.type_text("X");
        assert_eq!(h.text, "First\n\n| a |\n|---|\n| 1 |\n\nX\n");
        // 表の後ろに段落があれば、そこへ移る (段落は作らない)
        let mut h = enter_table();
        h.key(Key::ArrowDown, Modifiers::NONE);
        h.key(Key::ArrowDown, Modifiers::NONE);
        h.type_text("Y");
        assert_eq!(h.text, "First\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\nYLast\n");
    }

    #[test]
    fn arrows_stop_in_gaps_between_solid_blocks() {
        // 表と表の間
        let two = "First\n\n| a |\n|---|\n| 1 |\n\n| b |\n|---|\n| 2 |\n\nLast\n";
        let mut h = H::new(two);
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::ArrowRight, Modifiers::NONE);
        h.key(Key::ArrowDown, Modifiers::NONE);
        h.key(Key::ArrowDown, Modifiers::NONE);
        assert!(h.info.is_some_and(|i| !i.cell), "表と表の間の空の段落に止まる");
        assert_eq!(h.text, two, "打つまで原文は変えない");
        // そのまま ↓ で次の表へ、↑ で戻ると、また間に止まる
        h.key(Key::ArrowDown, Modifiers::NONE);
        assert!(h.info.is_some_and(|i| i.cell && i.cell_head));
        h.key(Key::ArrowUp, Modifiers::NONE);
        assert!(h.info.is_some_and(|i| !i.cell));
        h.type_text("X");
        assert_eq!(h.text, "First\n\n| a |\n|---|\n| 1 |\n\nX\n\n| b |\n|---|\n| 2 |\n\nLast\n");

        // 表と水平線、水平線と水平線の間
        let rules = "First\n\n| a |\n|---|\n| 1 |\n\n---\n\n---\n\nLast\n";
        let mut h = H::new(rules);
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::ArrowRight, Modifiers::NONE);
        h.key(Key::ArrowDown, Modifiers::NONE);
        h.key(Key::ArrowDown, Modifiers::NONE);
        h.type_text("X");
        assert_eq!(h.text, "First\n\n| a |\n|---|\n| 1 |\n\nX\n\n---\n\n---\n\nLast\n");
        h.key(Key::ArrowDown, Modifiers::NONE);
        h.type_text("Y");
        assert_eq!(h.text, "First\n\n| a |\n|---|\n| 1 |\n\nX\n\n---\n\nY\n\n---\n\nLast\n");
        // 段落・水平線・段落は、今までどおり水平線を飛び越す
        h.key(Key::ArrowDown, Modifiers::NONE);
        h.type_text("Z");
        assert!(h.text.ends_with("---\n\nZLast\n"), "{:?}", h.text);
    }

    #[test]
    fn clicking_a_gap_between_solid_blocks_makes_a_paragraph() {
        let two = "First\n\n| a |\n|---|\n| 1 |\n\n| b |\n|---|\n| 2 |\n\n---\n\nLast\n";
        let mut h = H::new(two);
        assert_eq!(h.blocks.len(), 5, "{:?}", h.blocks);
        let click = |h: &mut H, y: f32| {
            h.frame(h.ptr(300.0, y, None), None);
            h.frame(h.ptr(300.0, y, Some(true)), None);
            h.frame(h.ptr(300.0, y, Some(false)), None);
            h.settle();
        };
        // 表と表の間
        let y = h.top + (h.blocks[1].2 + h.blocks[2].1) / 2.0;
        click(&mut h, y);
        assert!(h.info.is_some_and(|i| !i.cell), "空の段落の編集に入る");
        h.type_text("X");
        assert_eq!(h.text, "First\n\n| a |\n|---|\n| 1 |\n\nX\n\n| b |\n|---|\n| 2 |\n\n---\n\nLast\n");
        // 表と水平線の間 (X を入れたので 1 つずれる)
        let y = h.top + (h.blocks[3].2 + h.blocks[4].1) / 2.0;
        click(&mut h, y);
        h.type_text("Y");
        assert_eq!(h.text, "First\n\n| a |\n|---|\n| 1 |\n\nX\n\n| b |\n|---|\n| 2 |\n\nY\n\n---\n\nLast\n");
        // 段落と表の間のクリックでは、空の段落を作らない
        let y = h.top + (h.blocks[0].2 + h.blocks[1].1) / 2.0;
        click(&mut h, y);
        h.type_text("Q");
        assert!(!h.text.contains("\n\nQ\n\n| a"), "{:?}", h.text);
        // 文書の先頭の表の上
        let mut h = H::new("| a |\n|---|\n| 1 |\n\nLast\n");
        let y = h.top + h.blocks[0].1 - 2.0;
        click(&mut h, y);
        h.type_text("S");
        assert_eq!(h.text, "S\n\n| a |\n|---|\n| 1 |\n\nLast\n");
    }

    #[test]
    fn rules_are_selected_and_deleted() {
        let doc = "First\n\n---\n\nLast\n";
        // クリックで選び、Delete で消す (後ろの段落の先頭で編集を続ける)
        let mut h = H::new(doc);
        h.click_block(1);
        assert!(h.info.is_none(), "水平線を選んでいる間は段落の編集はない");
        h.key(Key::Delete, Modifiers::NONE);
        assert_eq!(h.text, "First\n\nLast\n");
        h.type_text("Z");
        assert_eq!(h.text, "First\n\nZLast\n");
        // BackSpace でも消える。Esc で選択をやめると消えない
        let mut h = H::new(doc);
        h.click_block(1);
        h.key(Key::Escape, Modifiers::NONE);
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, doc);
        h.click_block(1);
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, "First\n\nLast\n");
        // 選んだ水平線から ↓ で次の段落へ
        let mut h = H::new(doc);
        h.click_block(1);
        h.key(Key::ArrowDown, Modifiers::NONE);
        h.type_text("D");
        assert_eq!(h.text, "First\n\n---\n\nDLast\n");
    }

    #[test]
    fn backspace_and_delete_next_to_rules_and_tables() {
        let doc = "First\n\n---\n\nLast\n";
        // 水平線の後ろの段落の先頭で BackSpace: 水平線を消す
        let mut h = H::new(doc);
        h.click_block(2);
        h.key(Key::Home, Modifiers::NONE);
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, "First\n\nLast\n");
        h.type_text("Q");
        assert_eq!(h.text, "First\n\nQLast\n");
        // 水平線の前の段落の末尾で Delete: 水平線を消す
        let mut h = H::new(doc);
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::Delete, Modifiers::NONE);
        assert_eq!(h.text, "First\n\nLast\n");
        h.type_text("Q");
        assert_eq!(h.text, "FirstQ\n\nLast\n");
        // 水平線と水平線の間の空の段落で BackSpace: 前の水平線を消す
        let mut h = H::new("A\n\n---\n\n---\n\nB\n");
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::ArrowDown, Modifiers::NONE);
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, "A\n\n---\n\nB\n");
        // 表の後ろの段落の先頭で BackSpace: 表の最後のセルへ (段落は変えない)
        let mut h = H::new("| a |\n|---|\n| 1 |\n\nLast\n");
        h.click_block(1);
        h.key(Key::Home, Modifiers::NONE);
        h.key(Key::Backspace, Modifiers::NONE);
        assert!(h.info.is_some_and(|i| i.cell && !i.cell_head));
        h.type_text("Q");
        assert_eq!(h.text, "| a |\n|---|\n| 1Q |\n\nLast\n");
        // 表と表の間の空の段落で Delete: 次の表の最初のセルへ
        let mut h = H::new("First\n\n| a |\n|---|\n| 1 |\n\n| b |\n|---|\n| 2 |\n");
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::ArrowRight, Modifiers::NONE);
        h.key(Key::ArrowDown, Modifiers::NONE);
        h.key(Key::ArrowDown, Modifiers::NONE);
        h.key(Key::Delete, Modifiers::NONE);
        assert!(h.info.is_some_and(|i| i.cell && i.cell_head));
        h.type_text("Q");
        assert!(h.text.contains("| Qb |"), "{:?}", h.text);
    }

    #[test]
    fn enter_on_empty_quote_line_leaves_the_quote() {
        // 引用の最後の段落の末尾で Enter → 空の段落 (引用の中) → もう一度 Enter で引用の後ろへ
        let mut h = H::new("> ab\n\nNext\n");
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::Enter, Modifiers::NONE);
        h.key(Key::Enter, Modifiers::NONE);
        assert_eq!(h.text, "> ab\n\nNext\n", "まだ打っていないので原文は変わらない");
        h.type_text("Z");
        assert_eq!(h.text, "> ab\n\nZ\n\nNext\n");
        // 引用の途中: 引用を 2 つに分けて、間に段落
        let mut h = H::new("> a\n>\n> b\n");
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::Enter, Modifiers::NONE);
        h.key(Key::Enter, Modifiers::NONE);
        h.type_text("Z");
        assert_eq!(h.text, "> a\n\nZ\n\n> b\n");
        // 入れ子の引用: 1 段だけ出る
        let mut h = H::new("> > a\n");
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::Enter, Modifiers::NONE);
        h.key(Key::Enter, Modifiers::NONE);
        h.type_text("Z");
        assert_eq!(h.text, "> > a\n>\n> Z\n");
        // 空の段落で BackSpace: 引用の中の最後の段落の末尾へ戻る
        let mut h = H::new("> ab\n");
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::Enter, Modifiers::NONE);
        h.key(Key::Enter, Modifiers::NONE);
        h.key(Key::Backspace, Modifiers::NONE);
        h.key(Key::Backspace, Modifiers::NONE);
        h.type_text("Q");
        assert_eq!(h.text, "> aQ\n");
    }

    #[test]
    fn enter_on_empty_paragraph_after_item_body_makes_next_item() {
        let mut h = H::new("- a\n\n  b\n");
        h.click_block(1);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::Enter, Modifiers::NONE);
        h.key(Key::Enter, Modifiers::NONE);
        h.type_text("c");
        assert!(h.text.starts_with("- a\n\n  b\n") && h.text.contains("- c"), "{:?}", h.text);
    }

    #[test]
    fn code_block_edges_move_out_and_empty_code_is_removed() {
        let doc = "a\n\n```\nxy\n```\n\nb\n";
        // 先頭で ←: 前の段落の末尾へ
        let mut h = H::new(doc);
        h.click_block(1);
        h.key(Key::Home, Modifiers::NONE);
        assert!(h.info.unwrap().code_block);
        h.key(Key::ArrowLeft, Modifiers::NONE);
        assert!(!h.info.unwrap().code_block);
        h.type_text("Z");
        assert_eq!(h.text, "aZ\n\n```\nxy\n```\n\nb\n");
        // 末尾で →: 次の段落の先頭へ
        let mut h = H::new(doc);
        h.click_block(1);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::ArrowRight, Modifiers::NONE);
        h.type_text("Z");
        assert_eq!(h.text, "a\n\n```\nxy\n```\n\nZb\n");
        // 先頭で BackSpace (中身あり): 前の段落の末尾へ (コードは消さない)
        let mut h = H::new(doc);
        h.click_block(1);
        h.key(Key::Home, Modifiers::NONE);
        h.key(Key::Backspace, Modifiers::NONE);
        h.type_text("Z");
        assert_eq!(h.text, "aZ\n\n```\nxy\n```\n\nb\n");
        // 空のコードブロックで BackSpace: ブロックを消して、その場所に空の段落
        let mut h = H::new("a\n\n```\n```\n\nb\n");
        h.click_block(1);
        assert!(h.info.unwrap().code_block);
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, "a\n\nb\n");
        h.type_text("Z");
        assert_eq!(h.text, "a\n\nZ\n\nb\n");
        // 中身を全部消してから BackSpace でも消える
        let mut h = H::new(doc);
        h.click_block(1);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::Backspace, Modifiers::NONE);
        h.key(Key::Backspace, Modifiers::NONE);
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, "a\n\nb\n");
    }

    #[test]
    fn math_and_html_blocks_are_selected_and_deleted() {
        let doc = "First\n\n$$\nx^2\n$$\n\nLast\n";
        let mut h = H::new(doc);
        h.click_block(1);
        assert!(h.info.is_none(), "数式を選んでいる間は段落の編集はない");
        h.key(Key::Delete, Modifiers::NONE);
        assert_eq!(h.text, "First\n\nLast\n");
        // 後ろの段落の先頭で BackSpace: まず選び、もう一度で消す
        let mut h = H::new(doc);
        h.click_block(2);
        h.key(Key::Home, Modifiers::NONE);
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, doc);
        assert!(h.info.is_none());
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, "First\n\nLast\n");
        // HTML のブロック: 前の段落の末尾で Delete で選び、Delete で消す
        let doc = "First\n\n<div>x</div>\n\nLast\n";
        let mut h = H::new(doc);
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::Delete, Modifiers::NONE);
        assert_eq!(h.text, doc);
        h.key(Key::Delete, Modifiers::NONE);
        assert_eq!(h.text, "First\n\nLast\n");
        // クリックで選んで BackSpace
        let mut h = H::new(doc);
        h.click_block(1);
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, "First\n\nLast\n");
    }

    #[test]
    fn headings_in_quotes_and_lists_are_edited() {
        let mut h = H::new("> ## Title\n");
        h.click_block(0);
        assert_eq!(h.info.unwrap().level, Some(2));
        h.key(Key::End, Modifiers::NONE);
        h.type_text("X");
        assert_eq!(h.text, "> ## TitleX\n");
        h.key(Key::Home, Modifiers::NONE);
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, "> TitleX\n", "行頭の BackSpace で段落にする");
        let mut h = H::new("- # Item\n- b\n");
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.type_text("!");
        assert_eq!(h.text, "- # Item!\n- b\n");
        // 引用の中の段落を見出しにする
        let mut h = H::new("> abc\n");
        h.click_block(0);
        h.key(Key::Num3, Modifiers::COMMAND);
        assert_eq!(h.text, "> ### abc\n");
    }

    const THREE: &str = "Alpha one\n\nBeta two\n\nGamma three\n";

    #[test]
    fn shift_arrows_select_across_paragraphs_and_delete() {
        let mut h = H::new(THREE);
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::ArrowRight, Modifiers::SHIFT);
        assert!(h.info.is_none(), "複数の段落を選んでいる間は編集欄はない");
        for _ in 0..3 {
            h.key(Key::ArrowRight, Modifiers::SHIFT);
        }
        h.key(Key::Delete, Modifiers::NONE);
        assert_eq!(h.text, "Alpha onea two\n\nGamma three\n");
        h.type_text("Z");
        assert_eq!(h.text, "Alpha oneZa two\n\nGamma three\n");
        // Shift+← で前の段落へ戻れる・Esc でやめる
        let mut h = H::new(THREE);
        h.click_block(1);
        h.key(Key::Home, Modifiers::NONE);
        h.key(Key::ArrowLeft, Modifiers::SHIFT);
        h.key(Key::ArrowLeft, Modifiers::SHIFT);
        h.key(Key::Escape, Modifiers::NONE);
        h.key(Key::Delete, Modifiers::NONE);
        assert_eq!(h.text, THREE);
    }

    #[test]
    fn typing_and_enter_replace_a_multi_paragraph_selection() {
        let mut h = H::new(THREE);
        h.click_block(0);
        h.caret_at(5);
        h.key(Key::ArrowDown, Modifiers::SHIFT);
        h.key(Key::ArrowDown, Modifiers::SHIFT);
        assert!(h.info.is_none());
        h.frame(vec![Event::Text("X".into())], None);
        h.settle();
        assert!(h.text.starts_with("AlphaX"), "{:?}", h.text);
        assert_eq!(h.text.matches("\n\n").count(), 0, "3 つの段落が 1 つになる: {:?}", h.text);
        // Enter: 消してから段落を分ける
        let mut h = H::new(THREE);
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::ArrowRight, Modifiers::SHIFT);
        h.key(Key::ArrowRight, Modifiers::SHIFT);
        h.key(Key::Enter, Modifiers::NONE);
        h.settle();
        assert_eq!(h.text, "Alpha one\n\neta two\n\nGamma three\n");
    }

    #[test]
    fn select_all_twice_copies_cuts_and_deletes_everything() {
        let doc = "# Title\n\nSome **bold** text\n\n| a |\n|---|\n| 1 |\n\nLast\n";
        let mut h = H::new(doc);
        h.click_block(1);
        h.key(Key::A, CTRL);
        assert!(h.info.is_some(), "1 回目は段落の中の全体");
        h.key(Key::A, CTRL);
        assert!(h.info.is_none(), "2 回目は文書全体");
        h.frame(vec![Event::Copy], None);
        let c = h.bcopy.clone().expect("copy");
        assert_eq!(c.md, doc);
        assert!(c.html.contains("<h1>") && c.html.contains("<table>"), "{}", c.html);
        assert!(c.plain.contains("Title") && c.plain.contains("Some bold text"), "{}", c.plain);
        h.frame(vec![Event::Cut], None);
        h.settle();
        assert_eq!(h.text, "");
        h.type_text("Z");
        assert_eq!(h.text, "Z\n");
    }

    #[test]
    fn dragging_and_shift_click_select_across_paragraphs() {
        let mut h = H::new(THREE);
        let y = |h: &H, i: usize| h.top + (h.blocks[i].1 + h.blocks[i].2) / 2.0;
        let (y0, y2) = (y(&h, 0), y(&h, 2));
        h.frame(h.ptr(21.0, y0, None), None);
        h.frame(h.ptr(21.0, y0, Some(true)), None);
        h.frame(h.ptr(60.0, (y0 + y2) / 2.0, None), None);
        h.frame(h.ptr(600.0, y2, None), None);
        h.frame(h.ptr(600.0, y2, Some(false)), None);
        h.settle();
        assert!(h.info.is_none());
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, "", "最初の段落の先頭から最後の段落の末尾まで");
        // Shift+クリック
        let mut h = H::new(THREE);
        h.click_block(0);
        h.key(Key::Home, Modifiers::NONE);
        h.mods = Modifiers::SHIFT;
        let y1 = y(&h, 1);
        h.frame(h.ptr(600.0, y1, None), None);
        h.frame(h.ptr(600.0, y1, Some(true)), None);
        h.frame(h.ptr(600.0, y1, Some(false)), None);
        h.mods = Modifiers::NONE;
        h.settle();
        assert!(h.info.is_none());
        h.key(Key::Delete, Modifiers::NONE);
        assert_eq!(h.text, "Gamma three\n");
    }

    #[test]
    fn copy_inside_a_paragraph_keeps_formatting_and_paste_blocks() {
        let mut h = H::new("Some **bold** text\n\nNext\n");
        h.click_block(0);
        h.key(Key::A, CTRL);
        h.frame(vec![Event::Copy], None);
        let c = h.bcopy.clone().expect("copy");
        assert_eq!(c.md, "Some **bold** text");
        assert_eq!(c.plain, "Some bold text");
        // RsEditor の段落を、段落の途中に貼り付ける (書式とブロックを保つ)
        let mut h = H::new("Alpha one\n");
        h.blocks_clip = Some("# H\n\n- a\n- b\n".into());
        h.click_block(0);
        h.caret_at(5);
        h.frame(vec![Event::Paste("H\na\nb".into())], None);
        h.settle();
        assert!(h.text.starts_with("Alpha\n\n# H\n\n- a\n- b\n\n"), "{:?}", h.text);
        assert!(h.text.contains("one"), "{:?}", h.text);
        // 段落 1 つなら、文字の間に書式つきで入る
        let mut h = H::new("Alpha one\n");
        h.blocks_clip = Some("**B**".into());
        h.click_block(0);
        h.caret_at(5);
        h.frame(vec![Event::Paste("B".into())], None);
        h.settle();
        assert_eq!(h.text, "Alpha**B** one\n");
        // 切り取り: 選んだ所を消す
        let mut h = H::new("Alpha one\n");
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        for _ in 0..4 {
            h.key(Key::ArrowLeft, Modifiers::SHIFT);
        }
        h.frame(vec![Event::Cut], None);
        h.settle();
        assert_eq!(h.text, "Alpha\n");
        assert_eq!(h.bcopy.clone().unwrap().plain, " one");
    }

    /// 文書 "A" の後ろに空の段落を作ってから `typed` を打つ
    /// 葉 `idx` の右クリックのメニューで `cmd` を選ぶ
    fn menu(h: &mut H, idx: usize, cmd: MenuCmd) {
        h.ctx.data_mut(|d| d.insert_temp(egui::Id::new("test_menu"), (idx, cmd)));
        h.frame(vec![], None);
        h.settle();
    }

    #[test]
    fn block_menu_changes_types_inserts_rules_and_deletes() {
        let f = MenuCmd::Format;
        // 編集していない段落: 見出しに・箇条書きに
        let mut h = H::new("A\n\nB\n");
        menu(&mut h, 1, f(FormatCmd::Heading(2)));
        assert_eq!(h.text, "A\n\n## B\n");
        menu(&mut h, 1, f(FormatCmd::Heading(0)));
        assert_eq!(h.text, "A\n\nB\n");
        menu(&mut h, 0, f(FormatCmd::Bullet));
        assert!(h.text.starts_with("- A\n"), "{:?}", h.text);
        // 編集中の段落の引用・水平線
        let mut h = H::new("A\n\nB\n");
        h.click_block(0);
        menu(&mut h, 0, f(FormatCmd::Quote));
        assert!(h.text.starts_with("> A\n"), "{:?}", h.text);
        let mut h = H::new("A\n\nB\n");
        menu(&mut h, 0, f(FormatCmd::Rule));
        assert!(h.text.contains("---"), "{:?}", h.text);
        // 削除: 段落・見出し・引用の中の段落
        let mut h = H::new("A\n\n# B\n\nC\n");
        menu(&mut h, 1, MenuCmd::Delete);
        assert_eq!(h.text, "A\n\nC\n");
        menu(&mut h, 0, MenuCmd::Delete);
        assert_eq!(h.text, "C\n");
        let mut h = H::new("> A\n>\n> B\n");
        menu(&mut h, 1, MenuCmd::Delete);
        assert_eq!(h.text.trim_end(), "> A", "{:?}", h.text);
        // コードブロック: 段落に戻す・消す
        let mut h = H::new("```\nx\n```\n");
        menu(&mut h, 0, f(FormatCmd::CodeBlock));
        assert_eq!(h.text, "x\n");
        let mut h = H::new("A\n\n```\nx\n```\n");
        menu(&mut h, 1, MenuCmd::Delete);
        assert_eq!(h.text, "A\n");
        // 右クリックでメニューが開いても、編集の状態は壊れない
        let mut h = H::new("A\n\nB\n");
        let (_, y0, y1) = h.blocks[1].clone();
        let p = egui::pos2(30.0, h.top + (y0 + y1) / 2.0);
        h.frame(vec![Event::PointerMoved(p), Event::PointerButton { pos: p, button: egui::PointerButton::Secondary, pressed: true, modifiers: Modifiers::NONE }], None);
        h.frame(vec![Event::PointerButton { pos: p, button: egui::PointerButton::Secondary, pressed: false, modifiers: Modifiers::NONE }], None);
        h.settle();
        assert_eq!(h.text, "A\n\nB\n");
    }

    /// 描いた画像の範囲 (最後のフレーム)
    fn img_rects() -> Vec<egui::Rect> {
        TEST_IMG_RECTS.with(|v| v.borrow().clone())
    }

    fn click_at(h: &mut H, p: egui::Pos2) {
        h.frame(h.ptr(p.x, p.y, None), None);
        h.frame(h.ptr(p.x, p.y, Some(true)), None);
        h.frame(h.ptr(p.x, p.y, Some(false)), None);
        h.settle();
    }

    #[test]
    fn paragraphs_with_images_are_edited_and_images_selected() {
        let src = "A ![p](test-img:40x30) B\n";
        // 画像を含む段落も編集できる (画像は 1 文字)
        let mut h = H::new(src);
        assert_eq!(img_rects().len(), 1, "画像を描く");
        let r = img_rects()[0];
        assert!((r.width() - 40.0).abs() < 0.5 && (r.height() - 30.0).abs() < 0.5, "{r:?}");
        h.click_block(0);
        assert!(h.info.is_some());
        h.key(Key::End, Modifiers::NONE);
        h.type_text("X");
        assert_eq!(h.text, "A ![p](test-img:40x30) BX\n");
        // 読み取りの表示の画像をクリック: 画像を選ぶ → Delete で消す
        let mut h = H::new(src);
        let c = img_rects()[0].center();
        click_at(&mut h, c);
        assert!(h.info.is_some());
        h.key(Key::Delete, Modifiers::NONE);
        assert_eq!(h.text, "A  B\n");
        // 編集中の段落の画像をクリックして選ぶ → コピー
        let mut h = H::new(src);
        h.click_block(0);
        let c = img_rects()[0].center();
        click_at(&mut h, c);
        h.frame(vec![Event::Copy], None);
        h.settle();
        assert_eq!(h.bcopy.as_ref().map(|b| b.md.as_str()), Some("![p](test-img:40x30)"));
        // 選んで文字を打つと、画像を置き換える
        h.type_text("Z");
        assert_eq!(h.text, "A Z B\n");
    }

    #[test]
    fn image_menu_edits_copies_and_deletes() {
        let src = "A ![p](test-img:40x30) B\n";
        let mut h = H::new(src);
        menu(&mut h, 0, MenuCmd::ImgCopy(2));
        assert_eq!(h.bcopy.as_ref().map(|b| b.md.as_str()), Some("![p](test-img:40x30)"));
        assert_eq!(h.text, src);
        menu(&mut h, 0, MenuCmd::ImgDelete(2));
        assert_eq!(h.text, "A  B\n");
        // 代替テキスト・パスの小窓: 代替テキストに足して Enter
        let mut h = H::new(src);
        menu(&mut h, 0, MenuCmd::ImgEdit(2));
        h.type_text("X");
        h.key(Key::Enter, Modifiers::NONE);
        assert_eq!(h.text, "A ![pX](test-img:40x30) B\n");
        // 取り消し (Esc) では変えない
        menu(&mut h, 0, MenuCmd::ImgEdit(2));
        h.type_text("Y");
        h.key(Key::Escape, Modifiers::NONE);
        assert_eq!(h.text, "A ![pX](test-img:40x30) B\n");
    }

    #[test]
    fn footnotes_parse_number_and_copy() {
        let doc = parse("B[^b] A[^a]\n\n[^a]: x\n\n[^b]: y\n\n[^e]:\n");
        assert!(matches!(&doc.blocks[0].kind, BlockKind::Paragraph { inlines } if inlines.iter().any(|i| matches!(i, Inline::FootnoteRef(l) if l == "b"))));
        let defs: Vec<(String, usize)> = doc
            .blocks
            .iter()
            .filter_map(|b| match &b.kind {
                BlockKind::Footnote { label, blocks } => Some((label.clone(), blocks.len())),
                _ => None,
            })
            .collect();
        assert_eq!(defs, vec![("a".into(), 1), ("b".into(), 1), ("e".into(), 0)]);
        // 番号は参照した順 (参照のない脚注は後ろ)
        let n = super::super::number_footnotes(&doc.blocks);
        assert_eq!((n["b"], n["a"], n["e"]), (1, 2, 3));
        // 葉: 脚注の本文は脚注の名前つき、空の脚注は 1 行の場所
        let leaves = ops::collect_leaves(&doc.blocks, &|_| true);
        let fl: Vec<(LeafKind, Option<String>)> = leaves.iter().map(|l| (l.kind, l.footnote.clone())).collect();
        assert_eq!(fl[1..], [(LeafKind::Para, Some("a".into())), (LeafKind::Para, Some("b".into())), (LeafKind::EmptyItem, Some("e".into()))]);
        // コピーの形
        assert!(crate::markdown::clip::plain_of("A[^1]\n\n[^1]: x\n").contains("[^1]: x"));
        assert!(crate::markdown::clip::html_of("A[^1]\n\n[^1]: x\n").contains("<sup>[1]</sup>"));
        // 文書の最後にまとめて描く (落ちない)。参照の段落の編集でも [^1] を保つ
        let mut h = H::new("A[^1] B\n\n[^1]: x\n");
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.type_text("C");
        assert_eq!(h.text, "A[^1] BC\n\n[^1]: x\n");
    }

    #[test]
    fn footnotes_are_created_edited_and_deleted() {
        let mut h = H::new("A\n");
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::F, Modifiers { alt: true, ctrl: true, command: true, ..Default::default() });
        assert_eq!(h.text, "A[^1]\n\n[^1]:\n");
        // 本文の編集に移っている
        h.type_text("note");
        assert_eq!(h.text, "A[^1]\n\n[^1]: note\n");
        // 本文の Enter は改行 (脚注は 1 つの段落のまま)
        h.key(Key::Enter, Modifiers::NONE);
        h.type_text("x");
        let doc = parse(&h.text);
        assert!(
            doc.blocks.iter().any(|b| matches!(&b.kind, BlockKind::Footnote { blocks, .. } if blocks.len() == 1)),
            "{:?}",
            h.text
        );
        assert!(h.text.contains("note") && h.text.trim_end().ends_with('x'), "{:?}", h.text);
        let mut h = H::new("A[^1]\n\n[^1]: note\n");
        let li = 1;
        menu(&mut h, li, MenuCmd::Format(FormatCmd::Bullet));
        assert_eq!(h.text, "A[^1]\n\n[^1]: note\n", "脚注の中では種類を変えない");
        h.key(Key::Home, Modifiers::NONE);
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, "A[^1]\n\n[^1]: note\n", "脚注の先頭の BackSpace はつながない");
        // 前の段落の末尾の Delete でも、脚注をつながない
        let mut h = H::new("A[^1]\n\n[^1]: note\n");
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::Delete, Modifiers::NONE);
        assert_eq!(h.text, "A[^1]\n\n[^1]: note\n");
        // 脚注を消す: 本文と参照
        let mut h = H::new("A[^1] B[^1]\n\n[^1]: note\n");
        menu(&mut h, 1, MenuCmd::DeleteFootnote);
        assert_eq!(h.text.trim_end(), "A B");
        // 次の番号
        assert_eq!(next_footnote_label("x[^1] [^3]\n\n[^note]: a\n"), "4");
    }

    fn after_a(typed: &str) -> H {
        let mut h = H::new("A\n");
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::Enter, Modifiers::NONE);
        h.type_text(typed);
        h
    }

    #[test]
    fn typing_markdown_marks_converts_blocks() {
        // 見出し (段落の先頭に打つ)
        let mut h = H::new("Hello\n");
        h.click_block(0);
        h.key(Key::Home, Modifiers::NONE);
        h.type_text("# ");
        assert_eq!(h.text, "# Hello\n");
        assert_eq!(h.info.unwrap().level, Some(1));
        // 直後の Ctrl+Z で、打った文字のままの段落に戻る
        h.key(Key::Z, CTRL);
        assert!(!has_heading(&h.text), "{:?}", h.text);
        assert!(h.text.contains("# Hello"), "{:?}", h.text);
        // 空の段落に打つ見出し: 打つまで原文は変えない
        let mut h = after_a("## ");
        assert_eq!(h.text, "A\n");
        assert_eq!(h.info.unwrap().level, Some(2));
        h.type_text("T");
        assert_eq!(h.text, "A\n\n## T\n");
        // 箇条書き・番号付き・タスク
        let mut h = after_a("- ");
        h.type_text("x");
        assert_eq!(h.text, "A\n\n- x\n");
        let mut h = after_a("1. ");
        h.type_text("x");
        assert_eq!(h.text, "A\n\n1. x\n");
        let mut h = after_a("- [ ] ");
        h.type_text("t");
        assert_eq!(h.text, "A\n\n- [ ] t\n");
        let mut h = after_a("- ");
        h.type_text("[ ] ");
        h.type_text("t");
        assert_eq!(h.text, "A\n\n- [ ] t\n", "項目に [ ] を打つとタスクになる");
        // 引用
        let mut h = after_a("> ");
        assert_eq!(h.text, "A\n");
        h.type_text("q");
        assert_eq!(h.text, "A\n\n> q\n");
        // 全角の空白でも変わる
        let mut h = after_a("#\u{3000}");
        h.type_text("J");
        assert_eq!(h.text, "A\n\n# J\n");
    }

    #[test]
    fn enter_after_fence_or_rule_marks_converts() {
        let mut h = after_a("```rust");
        h.key(Key::Enter, Modifiers::NONE);
        assert!(h.info.unwrap().code_block, "{:?}", h.text);
        h.type_text("x");
        assert_eq!(h.text, "A\n\n```rust\nx\n```\n");
        let mut h = after_a("---");
        h.key(Key::Enter, Modifiers::NONE);
        h.type_text("B");
        assert_eq!(h.text, "A\n\n---\n\nB\n");
        // 直後の Ctrl+Z で戻る
        let mut h = after_a("***");
        h.key(Key::Enter, Modifiers::NONE);
        h.key(Key::Z, CTRL);
        assert!(h.text.contains("***") || h.text.contains("\\*\\*\\*"), "{:?}", h.text);
        assert!(!h.text.contains("---"), "{:?}", h.text);
    }

    #[test]
    fn autoformat_can_be_turned_off() {
        let mut h = H::new("A\n");
        h.no_auto = true;
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::Enter, Modifiers::NONE);
        h.type_text("# x");
        assert!(!has_heading(&h.text), "{:?}", h.text);
        assert!(h.text.contains("# x"), "{:?}", h.text);
    }

    #[test]
    fn block_shortcuts_and_nested_conversions() {
        let mut h = H::new("abc\n");
        h.click_block(0);
        h.key(Key::L, CTRL | Modifiers::SHIFT);
        assert_eq!(h.text, "- abc\n");
        let mut h = H::new("abc\n");
        h.click_block(0);
        h.key(Key::Q, CTRL | Modifiers::SHIFT);
        assert_eq!(h.text, "> abc\n");
        // 引用の中の段落を、引用の中で項目・コードブロックにする
        let mut h = H::new("> abc\n");
        h.click_block(0);
        h.key(Key::L, CTRL | Modifiers::SHIFT);
        assert_eq!(h.text, "> - abc\n");
        let mut h = H::new("> abc\n");
        h.click_block(0);
        h.key(Key::K, CTRL | Modifiers::SHIFT);
        assert_eq!(h.text, "> ```\n> abc\n> ```\n");
        assert!(h.info.unwrap().code_block);
        // コードブロックから段落に戻す (引用の中でも)
        h.key(Key::K, CTRL | Modifiers::SHIFT);
        assert_eq!(h.text, "> abc\n");
        // 水平線
        let mut h = H::new("abc\n");
        h.click_block(0);
        h.key(Key::R, CTRL | Modifiers::SHIFT);
        assert_eq!(h.text, "abc\n\n---\n");
    }

    #[test]
    fn arrows_reach_the_ends_of_the_document() {
        // 文書の先頭の表の上
        let mut h = H::new("| a |\n|---|\n| 1 |\n\nLast\n");
        h.click_block(1);
        h.key(Key::Home, Modifiers::NONE);
        h.key(Key::ArrowUp, Modifiers::NONE);
        assert!(h.info.is_some_and(|i| i.cell && !i.cell_head));
        h.key(Key::ArrowUp, Modifiers::NONE);
        h.key(Key::ArrowUp, Modifiers::NONE);
        assert!(h.info.is_some_and(|i| !i.cell), "表の上の空の段落に止まる");
        h.type_text("X");
        assert_eq!(h.text, "X\n\n| a |\n|---|\n| 1 |\n\nLast\n");
        // 文書の最後の水平線の下・最初の水平線の上
        let mut h = H::new("---\n\nMid\n\n---\n");
        h.click_block(1);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::ArrowDown, Modifiers::NONE);
        h.type_text("E");
        assert_eq!(h.text, "---\n\nMid\n\n---\n\nE\n");
        h.key(Key::ArrowUp, Modifiers::NONE);
        h.key(Key::Home, Modifiers::NONE);
        h.key(Key::ArrowUp, Modifiers::NONE);
        h.type_text("S");
        assert_eq!(h.text, "S\n\n---\n\nMid\n\n---\n\nE\n");
    }

    const TABLE3: &str = "First\n\n| a | b | c |\n|---|---|---|\n| 1 | 2 | 3 |\n| 4 | 5 | 6 |\n\nLast\n";

    /// 3 列の表の本文の最初のセル (1, 0) の編集に入る
    fn enter_table3() -> H {
        let mut h = H::new(TABLE3);
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::ArrowRight, Modifiers::NONE);
        h.key(Key::ArrowDown, Modifiers::NONE);
        assert!(h.info.is_some_and(|i| i.cell && !i.cell_head));
        h
    }

    impl H {
        /// 表 (上から 2 番目のブロック) の行 `r` の中ほどの y
        fn table_row_y(&self, r: usize) -> f32 {
            let (_, y0, _) = self.blocks[1].clone();
            self.top + y0 + 1.0 + 33.0 * r as f32 + 16.0
        }
        fn click_at(&mut self, x: f32, y: f32) {
            self.frame(self.ptr(x, y, None), None);
            self.frame(self.ptr(x, y, Some(true)), None);
            self.frame(self.ptr(x, y, Some(false)), None);
            self.settle();
        }
    }

    #[test]
    fn table_range_by_shift_arrows() {
        let mut h = enter_table3();
        // セルの文字の末尾で Shift+→: 右のセルまでの範囲
        h.key(Key::ArrowRight, SHIFT);
        h.key(Key::ArrowDown, SHIFT);
        assert_eq!(h.info.unwrap().sel_cols, 2);
        // Delete で中身を消す (表の形はそのまま)
        h.key(Key::Delete, Modifiers::NONE);
        assert_eq!(h.text, "First\n\n| a | b | c |\n|---|---|---|\n|  |  | 3 |\n|  |  | 6 |\n\nLast\n");
        assert_eq!(h.info.unwrap().sel_cols, 2, "消した後も範囲を選んだまま");
        // 文字を打つと範囲をやめ、編集中のセルに入る
        h.type_text("Z");
        assert_eq!(h.text, "First\n\n| a | b | c |\n|---|---|---|\n| Z |  | 3 |\n|  |  | 6 |\n\nLast\n");
        assert_eq!(h.info.unwrap().sel_cols, 1);
        // 文字の途中では Shift+← は文字の選択
        h.key(Key::ArrowLeft, SHIFT);
        assert_eq!(h.info.unwrap().sel_cols, 1);
    }

    #[test]
    fn review4_cut_with_hidden_column_is_refused_before_copy() {
        let src = "First\n\n名前 | 数量\n---|---\nA | 10 | 要確認\nB | 20 | 発注済\n\nLast\n";
        let mut h = H::new(src);
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::ArrowRight, Modifiers::NONE);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::ArrowRight, SHIFT);
        h.key(Key::ArrowDown, SHIFT);
        h.key(Key::ArrowDown, SHIFT);
        assert!(h.info.is_some_and(|i| i.sel_cols == 2));
        let out = h.frame(vec![Event::Cut], None);
        assert_eq!(h.text, src);
        assert!(out.notice.is_some() && out.table_copy.is_none());
        assert!(h.commits.is_empty());
        let copy = h.frame(vec![Event::Copy], None).table_copy.unwrap();
        assert!(!copy.tsv.contains("要確認") && !copy.html.contains("発注済"));
        let clip = tableops::TableClip::from_markdown(&copy.md).unwrap();
        let mut dest = H::new("本文\n");
        dest.click_block(0);
        dest.clip = Some(clip.clone());
        dest.frame(vec![Event::Paste(copy.tsv.clone())], None);
        dest.settle();
        assert!(dest.text.contains("A | 10 | 要確認\nB | 20 | 発注済"));
        h.clip = Some(clip);
        let out = h.frame(vec![Event::Paste(copy.tsv)], None);
        assert!(out.notice.is_some());
        assert_eq!(h.text, src);
    }

    #[test]
    fn review5_cut_after_unicode_space() {
        for tail in [" | 発注済", ""] {
            let table = format!("名前 | 数量\n---|---\nA | 10\n　\nB | 20{tail}");
            let src = format!("First\n\n{table}\n\nLast\n");
            let mut h = H::new(&src);
            h.click_block(0);
            h.key(Key::End, Modifiers::NONE);
            h.key(Key::ArrowRight, Modifiers::NONE);
            h.key(Key::End, Modifiers::NONE);
            h.key(Key::ArrowRight, SHIFT);
            for _ in 0..3 {
                h.key(Key::ArrowDown, SHIFT);
            }
            let out = h.frame(vec![Event::Cut], None);
            if tail.is_empty() {
                assert_eq!(out.table_copy.unwrap().md, format!("{table}\n\n"));
                assert_eq!(h.text, "First\n\nLast\n");
            } else {
                assert_eq!(h.text, src);
                assert!(out.notice.is_some() && out.table_copy.is_none() && h.commits.is_empty());
                assert_eq!(h.frame(vec![Event::Copy], None).table_copy.unwrap().md, table.replace('\n', "\r\n"));
            }
        }
    }

    fn cut_table_after_text(src: &str) -> (H, TableCopy) {
        let mut h = H::new(src);
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::ArrowRight, Modifiers::NONE);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::ArrowRight, SHIFT);
        h.key(Key::ArrowDown, SHIFT);
        assert!(h.info.is_some_and(|i| i.sel_cols == 2), "{src:?}");
        let out = h.frame(vec![Event::Cut], None);
        let copy = out.table_copy.unwrap_or_else(|| panic!("{src:?} {:?}", out.notice));
        h.settle();
        assert!(!h.text.contains("数量"), "{src:?}");
        (h, copy)
    }

    fn cut_and_restore_table(src: &str) {
        let (mut h, copy) = cut_table_after_text(src);
        h.clip = Some(tableops::TableClip::from_markdown(&copy.md).unwrap());
        h.frame(vec![Event::Paste(copy.tsv)], None);
        h.settle();
        assert_eq!(h.text, src);
        assert!(h.info.is_some_and(|i| i.cell && i.cell_head));
    }

    #[test]
    fn review7_cut_keeps_item_membership() {
        for (prev, first, cont) in [
            ("- 前", "- ", "  "), ("1. 前", "2. ", "   "), ("前", "10. ", "    "),
            ("> - 前", "> - ", ">   "), ("- 前", "  - ", "    "), ("前", "- > ", "  > "),
        ] {
            for eol in ["\n", "\r\n"] {
                for tail in ["補足", "- 子項目", "補足\n\n続き"] {
                    let gap = format!("\n{}\n", cont.trim_end());
                    let tail = tail.replace("\n\n", &format!("{gap}{cont}"));
                    let src = format!("{prev}\n\n{first}名前 | 数量\n{cont}---|---\n{cont}A | 10{gap}{cont}{tail}\n").replace('\n', eol);
                    let mut h = H::new(&src);
                    h.click_block(0);
                    h.key(Key::End, Modifiers::NONE);
                    h.key(Key::ArrowRight, Modifiers::NONE);
                    h.key(Key::End, Modifiers::NONE);
                    h.key(Key::ArrowRight, SHIFT);
                    h.key(Key::ArrowDown, SHIFT);
                    let out = h.frame(vec![Event::Cut], None);
                    assert_eq!(h.text, src);
                    assert!(out.notice.is_some() && out.table_copy.is_none() && h.commits.is_empty(), "{src:?}");
                }
            }
        }
    }

    #[test]
    fn review7_safe_table_cut_in_item() {
        for (head, cont) in [("- 前", "  "), ("10. 前", "    "), ("> - 前", ">   "), ("> 前", "> ")] {
            for eol in ["\n", "\r\n"] {
                let gap = format!("\n{}\n", cont.trim_end());
                for tail in ["", "補足"] {
                    let rest = if tail.is_empty() { String::new() } else { format!("{cont}{tail}\n") };
                    let src = format!("{head}{gap}{cont}名前 | 数量\n{cont}---|---\n{cont}A | 10\n{rest}");
                    let src = src.replace(&format!("10\n{cont}補足"), &format!("10{gap}{cont}補足")).replace('\n', eol);
                    let (h, _) = cut_table_after_text(&src);
                    assert!(h.text.contains("前") && h.text.contains(tail), "{src:?}");
                }
            }
        }
    }

    #[test]
    fn review7_table_paste_selection() {
        let md = "名前|数量\n---|---:\n**商品**|10|保留";
        let mut h = H::new("前\n\nAa\n\nBb\n\n後\n");
        select_from_second(&mut h, 5);
        h.clip = tableops::TableClip::from_markdown(md);
        h.frame(vec![Event::Paste("名前\t数量\n商品\t10".into())], None);
        h.settle();
        assert_eq!(h.text, format!("前\n\n{md}\n\n後\n"));
    }

    #[test]
    fn review7_open_code_does_not_swallow_text() {
        for src in ["Before\n\nAfter\n", "Before tail\n"] {
            let mut h = H::new(src);
            h.click_block(0);
            h.caret_at(6);
            h.blocks_clip = Some("~~~\nx\n\n".to_string());
            let out = h.frame(vec![Event::Paste("x".into())], None);
            h.settle();
            assert_eq!(h.text, src);
            assert!(out.notice.is_some() && h.commits.is_empty());
        }
    }

    #[test]
    fn paste_rules_preview_parent() {
        for (prefix, next) in [("- ", "  "), ("> ", "> "), ("> - ", ">   "), ("- - ", "    ")] {
            for nl in ["\n", "\r\n"] {
                let src = format!("前{nl}{nl}{prefix}old{nl}{nl}後{nl}");
                let mut h = H::new(&src);
                h.click_block(1);
                h.key(Key::A, CTRL);
                h.paste_kind = tableops::PasteKind::Html("<!--表--><td>A</td><td>B</td>".into());
                let out = h.frame(vec![Event::Paste(String::new())], None);
                h.settle();
                assert_eq!(h.text, src.replace("old", &format!("| A | B |{nl}{next}| --- | --- |")), "{src:?} {:?}",out.notice);
            }
        }
    }

    #[test]
    fn paste_rules_preview_text_and_table() {
        for dest in ["段落","セル","全選択","複数","コード"] {
            for (html, raw, want) in [
                ("<p>前</p><table><tr><td>A</td><td>B</td></tr></table><p>後</p>", "a\tb","a\tb"),
                ("<p>文字</p>","\"\"","\"\""),
            ] {
                let run = |kind| {
                    let mut h = match dest {
                        "セル" => enter_table3(),
                        "コード" => H::new("~~~\nabc\n~~~\n"),
                        _ => H::new("前\n\nAa\n\nBb\n\n後\n"),
                    };
                    match dest {
                        "セル" => { h.key(Key::A, CTRL); }
                        "全選択" => { h.click_block(1); h.key(Key::A, CTRL); h.key(Key::A, CTRL); }
                        "複数" => select_from_second(&mut h,5),
                        _ => { h.click_block(0); h.caret_at(1); }
                    }
                    h.paste_kind = kind;
                    h.frame(vec![Event::Paste(raw.into())],None);
                    h.settle();
                    h.text
                };
                let got = run(tableops::PasteKind::Html(html.into()));
                assert_eq!(got,run(tableops::PasteKind::Text));
                assert!(got.contains(want),"{dest} {got:?}");
            }
        }
    }

    #[test]
    fn review13_plain_preview() {
        use tableops::PasteKind;
        fn paste(dest: &str, raw: &str, kind: PasteKind) -> String {
            let mut h = match dest {
                "コード" => H::new("~~~\nabc\n~~~\n"),
                "段落" | "全選択" => H::new("First\n\nLast\n"),
                _ => enter_table3(),
            };
            match dest {
                "コード" | "段落" => { h.click_block(0); h.caret_at(1); }
                "全選択" => { h.click_block(0); h.key(Key::A, CTRL); h.key(Key::A, CTRL); }
                "セル" => { h.key(Key::A, CTRL); }
                "矢印" => { h.key(Key::ArrowDown, SHIFT); }
                "行" => { h.click_at(15.0, h.table_row_y(2)); }
                _ => { h.click_at(30.0, h.top + h.blocks[1].1 - 5.0); }
            }
            h.paste_kind = kind.clone();
            h.frame(vec![Event::Paste(raw.to_string())], None);
            h.settle();
            h.text
        }
        for dest in ["段落", "全選択", "コード", "セル", "矢印", "行", "列"] {
            for raw in ["\"\"", "\"a\"", "\"a\"\"b\"", "\"引用\"文", r#""a\\b""#, "let x = \"\";", ""] {
                let got = paste(dest, raw, PasteKind::Plain);
                assert_eq!(got, paste(dest, raw, PasteKind::Text), "{dest} {raw:?}");
                if raw.is_empty() {
                    assert_eq!(got, match dest {
                        "コード" => "~~~\nabc\n~~~\n",
                        "段落" | "全選択" => "First\n\nLast\n",
                        _ => TABLE3,
                    });
                } else if !raw.contains('\\') {
                    assert!(got.contains(raw), "{dest} {raw:?} {got:?}");
                }
            }
            for value in ["a\nb", "a\"b"] {
                let html = format!(r#"<td title="a > b">{}</td>"#, value.replace('\n', "<br>"));
                let raw = crate::html_single_tsv(&html).unwrap();
                for kind in [PasteKind::Table, crate::html_paste_kind(Some(&html), &raw)] {
                    let cell = value.replace('\n', "<br>");
                    let table = format!("| {cell} |\n| --- |");
                    let expected = match dest {
                        "コード" => paste(dest, if kind == PasteKind::Table { &raw } else { raw.trim_end() }, PasteKind::Text),
                        "段落" => format!("First\n\n{table}\n\nLast\n"),
                        "全選択" => table,
                        "行" => TABLE3.replace("| 4 |", &format!("| {cell} |")),
                        "列" => TABLE3.replace("| a |", &format!("| {cell} |")),
                        _ => TABLE3.replace("| 1 |", &format!("| {cell} |")),
                    };
                    assert_eq!(paste(dest, &raw, kind), expected, "{dest} {value:?}");
                }
            }
        }
    }

    #[test]
    fn review14_html_literal_range() {
        for (html, raw) in [("<td>\"\"</td>", "\"\""), ("<td>&quot;&quot;</td>", "\"\"\r\n"),
                            ("<td>\"x\"</td>", "\"x\"")] {
            let mut h = enter_table3();
            h.key(Key::A, CTRL);
            h.key(Key::ArrowDown, SHIFT);
            let text = raw.to_string();
            h.paste_kind = crate::html_paste_kind(Some(html), &text);
            h.frame(vec![Event::Paste(text)], None);
            h.settle();
            assert_eq!(h.text, TABLE3.replace("| 1 |", &format!("| {} |", raw.trim_end())));
        }
    }

    #[test]
    fn review19_preview_footnote_cell() {
        for nl in ["\n", "\r\n"] {
            for marker in ["    ", "\t", "    > ", "      "] {
                for bars in ["|", ""] {
                    let src = format!("R[^a]\n\n[^a]: 本文\n\n{marker}{bars}H | I{bars}\n{marker}{bars}---|---{bars}\n{marker}{bars}A | B{bars}\n\n後").replace('\n', nl);
                    let mut h = H::new(&src);
                    let bottom = h.frame(vec![], None).footnote_pos[0].2;
                    h.click_at(91.0, h.top + bottom - 18.0);
                    assert!(h.info.is_some_and(|i| i.cell && !i.cell_head), "{src:?}");
                    h.paste_kind = tableops::PasteKind::Table;
                    h.frame(vec![Event::Paste("新\t値".into())], None);
                    h.settle();
                    assert_eq!(h.text, src.replace("A | B", "新 | 値"));
                }
            }
        }
    }

    #[test]
    fn review19_preview_keeps_definitions() {
        for nl in ["\n", "\r\n"] {
            for keep in [
                "[^a]: 脚注", "[key]: /keep", "  [key]: /keep  ", "[^a]: 脚注\n\n    - 子",
                "[^a]: 脚注\n\n    ~~~\n    x\n    ~~~", "[^a]: 脚注\n\n    H | I\n    ---|---\n    a | b",
                "[key]: /keep\n\n[^a]: 脚注", "[^a]: 脚注\n\n[key]: /keep", "[key]: /keep\n[key]: /later\n  \"題\"",
            ] {
                let src = format!("R[^a] [L][key]\n\nAa\n\n{keep}\n\nBb\n\n後").replace('\n', nl);
                for kind in ["sheet", "html", "native"] {
                    let mut h = H::new(&src);
                    select_from_second(&mut h, 5);
                    match kind {
                        "sheet" => h.paste_kind = tableops::PasteKind::Table,
                        "html" => h.paste_kind = tableops::PasteKind::Html("<td>新</td><td>表</td>".into()),
                        _ => h.clip = Some(tableops::TableClip::from_markdown("| 新 | 表 |\n| --- | --- |").unwrap()),
                    }
                    h.frame(vec![Event::Paste("新\t表".into())], None);
                    h.settle();
                    let expected = format!("R[^a] [L][key]\n\n| 新 | 表 |\n| --- | --- |\n\n{keep}\n\n後").replace('\n', nl);
                    assert_eq!(h.text, expected, "{kind} {src:?}");
                }
            }
        }
    }

    /// プレビューでリストの一部の項目だけを表に置き換えると、残りの項目はリストのまま残る。
    #[test]
    fn review20_preview_partial_list() {
        for nl in ["\n", "\r\n"] {
            for (body, from, want) in [
                ("前\n\n- Aa\n- Bb\n- Cc\n\n後\n", 1, "前\n\n| 新 | 表 |\n| --- | --- |\n\n- Cc\n\n後\n"),
                ("前\n\n- Aa\n- Bb\n- Cc\n\n後\n", 2, "前\n\n- Aa\n\n| 新 | 表 |\n| --- | --- |\n\n後\n"),
                ("前\n\n- Aa\n- Bb\n- Cc\n- Dd\n\n後\n", 2, "前\n\n- Aa\n\n| 新 | 表 |\n| --- | --- |\n\n- Dd\n\n後\n"),
                ("前\n\n1. Aa\n2. Bb\n3. Cc\n\n後\n", 1, "前\n\n| 新 | 表 |\n| --- | --- |\n\n3. Cc\n\n後\n"),
            ] {
                let (body, want) = (body.replace('\n', nl), want.replace('\n', nl));
                let mut h = H::new(&body);
                h.click_block(from);
                h.key(Key::Home, Modifiers::NONE);
                for _ in 0..5 {
                    h.key(Key::ArrowRight, Modifiers::SHIFT);
                }
                h.paste_kind = tableops::PasteKind::Table;
                h.frame(vec![Event::Paste("新\t表".into())], None);
                h.settle();
                assert_eq!(h.text, want, "{body:?}");
            }
        }
    }

    /// プレビューで脚注の本文を丸ごと選んで表を貼ると、ソースと同じく脚注の中の表に置き換える。
    #[test]
    fn review21_preview_footnote_body() {
        for nl in ["\n", "\r\n"] {
            for label in ["[^a]", "[^longer-label]"] {
                let src = format!("説明{label}\n\n{label}: 補足情報\n").replace('\n', nl);
                let mut h = H::new(&src);
                let (_, top, bottom) = h.frame(vec![], None).footnote_pos[0].clone();
                h.click_at(91.0, h.top + (top + bottom) / 2.0);
                h.key(Key::A, Modifiers::COMMAND);
                h.paste_kind = tableops::PasteKind::Table;
                h.frame(vec![Event::Paste("新\t表".into())], None);
                h.settle();
                assert_eq!(h.text, format!("説明{label}\n\n{label}: | 新 | 表 |\n    | --- | --- |\n").replace('\n', nl), "{src:?}");
            }
        }
    }

    /// 脚注の本文がリストや引用で始まるときも、本文の段落を選んで表を貼ると脚注のラベルは残す。
    #[test]
    fn review23_preview_footnote_body_block() {
        for nl in ["\n", "\r\n"] {
            for body in ["- 説明[^a]\n- [^a]: - 補足情報\n", "> 説明[^a]\n>\n> [^a]: - 補足情報\n", "- 説明[^a]\n- [^a]: > 補足情報\n"] {
                let src = body.replace('\n', nl);
                let mut h = H::new(&src);
                h.frame(vec![], None);
                let p = src.find("補").unwrap();
                let (_, top, bottom) = h.blocks.iter().filter(|b| b.0.contains(&p)).min_by_key(|b| b.0.len()).unwrap().clone();
                h.click_at(200.0, h.top + (top + bottom) / 2.0);
                h.key(Key::A, Modifiers::COMMAND);
                h.paste_kind = tableops::PasteKind::Table;
                h.frame(vec![Event::Paste("新\t表".into())], None);
                h.settle();
                assert!(h.text.contains("[^a]: ") && h.text.contains("| 新 | 表 |") && !h.text.contains("補足"), "{src:?} {:?}", h.text);
            }
        }
    }

    /// リストの項目の中の脚注の本文を選んで表を貼っても、項目の印と脚注のラベルは残す。
    #[test]
    fn review22_preview_footnote_in_list() {
        for nl in ["\n", "\r\n"] {
            let src = "- 説明[^a]\n- [^a]: 補足情報\n".replace('\n', nl);
            let mut h = H::new(&src);
            h.frame(vec![], None);
            let p = src.find("補").unwrap();
            let (_, top, bottom) = h.blocks.iter().filter(|b| b.0.contains(&p)).min_by_key(|b| b.0.len()).unwrap().clone();
            // 脚注の本文の上 (文字を打てば本文に入る位置) をクリックする。
            h.click_at(200.0, h.top + (top + bottom) / 2.0);
            h.key(Key::A, Modifiers::COMMAND);
            h.paste_kind = tableops::PasteKind::Table;
            h.frame(vec![Event::Paste("新\t表".into())], None);
            h.settle();
            assert!(h.text.contains("- [^a]: | 新 | 表 |"), "{:?}", h.text);
            assert!(h.text.starts_with("- 説明[^a]"), "{:?}", h.text);
        }
    }

    #[test]
    fn review18_preview_blocks() {
        for (body, want) in [
            ("前\n\n- Aa\n- Bb\n\n後\n", "前\n\n| 新 | 表 |\n| --- | --- |\n\n後\n"),
            ("前\n\n> Aa\n>\n> ***\n>\n> Bb\n\n後\n", "前\n\n> | 新 | 表 |\n> | --- | --- |\n\n後\n"),
        ] {
            let mut h = H::new(body);
            select_from_second(&mut h,5);
            h.paste_kind = tableops::PasteKind::Table;
            h.frame(vec![Event::Paste("新\t表".into())],None);
            h.settle();
            assert_eq!(h.text, want);
        }
    }

    #[test]
    fn review18_preview_shrink() {
        for dest in ["コード","セル","全選択","段落"] {
            let mut h = match dest {
                "コード" => H::new("~~~\nabc\n~~~\n"),
                "セル" => enter_table3(),
                _ => H::new("First\n\nLast\n"),
            };
            if dest != "セル" {h.click_block(0);}
            if dest == "セル" {h.paste_kind = tableops::PasteKind::Table;}
            h.frame(vec![Event::Paste("x".repeat(800))],None);
            h.settle_frames(12);
            h.key(Key::A,CTRL);
            if dest=="全選択" {h.key(Key::A,CTRL);}
            h.frame(vec![Event::Paste("短".into())],None);
            h.settle_frames(12);
            assert!(h.text.contains("短"),"{dest}");
            let r=h.cursor_rect.unwrap();
            assert!(h.ctx.screen_rect().contains(r.center()),"{dest} {r:?}");
        }
    }

    #[test]
    fn review16_preview_scroll() {
        for dest in ["コード","セル","全選択","段落"] {
            for value in ["x".to_string(), "x".repeat(800), vec!["x";70].join("\n")] {
                let mut h = match dest {
                    "コード" => H::new("~~~\nabc\n~~~\n"),
                    "セル" => enter_table3(),
                    _ => H::new("First\n\nLast\n"),
                };
                if dest != "セル" { h.click_block(0); }
                if dest=="全選択" { h.key(Key::A, CTRL); h.key(Key::A, CTRL); }
                if dest=="セル" { h.paste_kind = tableops::PasteKind::Table; }
                let raw = if dest=="セル" { tableops::tsv_quote(&value) } else { value.clone() };
                h.frame(vec![Event::Paste(raw)],None);
                h.settle_frames(10);
                let out = h.frame(vec![],None);
                assert!(h.text.contains('x'),"{dest}");
                if value.contains('\n') {
                    assert!(out.scroll_y > 0.0, "{dest} {}",out.scroll_y);
                }
                let cursor = h.cursor_rect.expect("貼り付け後のカーソル");
                assert!(h.ctx.screen_rect().contains(cursor.center()),"{dest} {} {cursor:?}",value.len());
                if dest=="コード" && value.len()==800 {assert!(code_scroll(&h).0>0.0);}
            }
        }
    }

    #[test]
    fn review17_preview_parent() {
        for (body, want) in [
            ("- **商品**", "- | 新 | 表 |\n  | --- | --- |"),
            ("> 1. [資料](url)", "> 1. | 新 | 表 |\n>    | --- | --- |"),
            ("  本文", "  | 新 | 表 |\n  | --- | --- |"),
            ("> 本文\n>\n> ***", "> | 新 | 表 |\n> | --- | --- |"),
        ] {
            let mut h = H::new(body);
            h.click_block(0);
            h.key(Key::A, CTRL);
            h.key(Key::A, CTRL);
            h.paste_kind = tableops::PasteKind::Table;
            h.frame(vec![Event::Paste("新\t表".into())], None);
            h.settle();
            assert_eq!(h.text, want, "{body}");
        }
    }

    #[test]
    fn review16_preview_parent() {
        for (prefix,next) in [("> ","> "),("- ","  "),("12. ","    "),("> - ",">   "),("- > ","  > ")] {
            let mut h = H::new(&format!("{prefix}old"));
            h.click_block(0);
            h.key(Key::A, CTRL);
            h.key(Key::A, CTRL);
            h.paste_kind = tableops::PasteKind::Table;
            h.frame(vec![Event::Paste("新\t表".into())],None);
            h.settle();
            assert_eq!(h.text,format!("{prefix}| 新 | 表 |\n{next}| --- | --- |"));
        }
    }

    #[test]
    fn review15_spaces() {
        for value in [" ", "　", "\t", " 　\t ", ""] {
            for multi in [true,false] {
                let mut h = enter_table3();
                if multi { h.key(Key::ArrowDown, SHIFT); }
                h.paste_kind = tableops::PasteKind::Table;
                h.frame(vec![Event::Paste(format!("\"{value}\"\n"))],None);
                h.settle();
                let mut want = TABLE3.replace("| 1 |",&format!("| {value} |"));
                if multi && value.is_empty() { want = want.replace("| 4 |","|  |"); }
                assert_eq!(h.text,want,"{value:?} {multi}");
            }
        }
    }

    #[test]
    fn review13_empty_range() {
        for method in ["矢印", "文字選択後", "ドラッグ", "行", "列"] {
            let mut h = enter_table3();
            let (a,b) = (h.table_row_y(1), h.table_row_y(2));
            let clear = match method {
                "列" => {
                    h.click_at(30.0, h.top + h.blocks[1].1 - 5.0);
                    "a14"
                }
                "行" => { h.click_at(15.0, b); "456" }
                "ドラッグ" => {
                    for (y, down) in [(a,None),(a,Some(true)),(a+10.0,None),(b,None),(b,Some(false))] {
                        h.frame(h.ptr(45.0, y, down), None);
                    }
                    h.settle();
                    "14"
                }
                _ => {
                    h.key(if method == "矢印" { Key::End } else { Key::A },
                          if method == "矢印" { Modifiers::NONE } else { CTRL });
                    h.key(Key::ArrowDown, SHIFT);
                    "14"
                }
            };
            h.paste_kind = tableops::PasteKind::Table;
            h.frame(vec![Event::Paste("\"\"\n".into())], None);
            h.settle();
            let want = clear.chars().fold(TABLE3.to_owned(), |s,c| s.replace(&format!("| {c} |"), "|  |"));
            assert_eq!(h.text, want, "{method}");
        }
    }

    #[test]
    fn review12_single_matrix() {
        fn paste(dest: &str, raw: &str, kind: tableops::PasteKind) -> String {
            let mut h = match dest {
                "セル" => enter_table3(),
                _ => H::new("前\n\nAa\n\nBb\n\n後\n"),
            };
            match dest {
                "セル" => { h.key(Key::A, CTRL); }
                "段落" => select_from_second(&mut h, 1),
                "複数" => select_from_second(&mut h, 5),
                _ => {
                    h.click_block(1);
                    h.key(Key::A, CTRL);
                    h.key(Key::A, CTRL);
                }
            }
            h.paste_kind = kind.clone();
            let mut events = vec![Event::Paste(raw.into())];
            crate::normalize_text_events(&mut events);
            h.frame(events, None);
            h.settle();
            h.text
        }
        use tableops::PasteKind;
        for value in ["東京\n駅", "a\tb", "a\"b", ""] {
            let raw = format!("\"{}\"\r\n", value.replace('"', "\"\""));
            let html = format!("<td>{}</td>", value.replace('\n', "<br>"));
            for dest in ["セル", "段落", "複数", "全選択"] {
                let cell = value.replace('\n', "<br>");
                let table = if cell.is_empty() { "|   |\n| --- |".to_string() } else { format!("| {cell} |\n| --- |") };
                let want = match dest {
                    "セル" => TABLE3.replace("| 1 |", &format!("| {cell} |")),
                    "段落" => format!("前\n\nAa\n\n{table}\n\nBb\n\n後\n"),
                    "複数" => format!("前\n\n{table}\n\n後\n"),
                    _ => table,
                };
                let only = crate::html_single_tsv(&html).unwrap();
                assert_eq!(paste(dest, &only, crate::html_paste_kind(Some(&html), &only)), want, "{dest} {value:?}");
                // 書式なしの引用符は普通の文字入力と同じ扱い。
                if dest == "セル" && value == "a\tb" {
                    assert_eq!(paste(dest, &raw, PasteKind::Plain), TABLE3.replace("| 1 | 2 |", "| \"a | b\" |"));
                } else {
                    assert_eq!(paste(dest, &raw, PasteKind::Plain), paste(dest, &raw, PasteKind::Text));
                }
                for kind in [PasteKind::Table, crate::html_paste_kind(Some(&html), &raw)] {
                    assert_eq!(paste(dest, &raw, kind.clone()), want, "{dest} {value:?} {kind:?}");
                }
            }
        }
    }

    #[test]
    fn review12_empty_cell() {
        for raw in ["\r\n", "\"\"\r\n"] {
            let mut h = enter_table3();
            h.key(Key::A, CTRL);
            h.paste_kind = tableops::PasteKind::Table;
            h.frame(vec![Event::Paste(raw.into())], None);
            h.settle();
            assert_eq!(h.text, TABLE3.replace("| 1 |", "|  |"));
        }
    }

    #[test]
    fn review11_excel_single() {
        fn paste(dest: &str, text: &str, kind: tableops::PasteKind) -> String {
            let mut h = match dest {
                "セル" => enter_table3(),
                "空" => H::new(""),
                "コード" => H::new("~~~\nabc\n~~~\n"),
                "コードから全選択" => H::new("~~~\nabc\n~~~\n\nFirst\n\nLast\n"),
                _ => H::new("First\n\nLast\n"),
            };
            match dest {
                "セル" => { h.key(Key::End, Modifiers::NONE); }
                "空" => { h.focus = true; h.frame(vec![], None); }
                "段落" | "コード" => { h.click_block(0); h.caret_at(2); }
                _ => {
                    h.click_block(usize::from(dest == "コードから全選択"));
                    h.key(Key::A, CTRL);
                    h.key(Key::A, CTRL);
                }
            }
            h.paste_kind = kind.clone();
            let mut events = vec![Event::Paste(text.into())];
            crate::normalize_text_events(&mut events);
            h.frame(events, None);
            h.settle();
            h.text
        }
        for value in ["東京\n駅", "a\tb", "a\"b", "\"引用\"\n二行目\t末尾", "通常"] {
            for eol in ["\n", "\r\n"] {
                let raw = format!("\"{}\"\n", value.replace('"', "\"\"")).replace('\n', eol);
                for dest in ["セル", "段落", "全選択", "空", "コード", "コードから全選択"] {
                    let got = paste(dest, &raw, tableops::PasteKind::Table);
                    let cell = value.replace('\n', "<br>");
                    let table = format!("| {cell} |\n| --- |");
                    let expected = match dest {
                        "セル" => TABLE3.replace("| 1 |", &format!("| {cell} |")),
                        "コード" => paste(dest, &raw, tableops::PasteKind::Text),
                        "段落" => format!("First\n\n{table}\n\nLast\n"),
                        "空" => format!("{table}\n"),
                        _ => table,
                    };
                    assert_eq!(got, expected, "{dest} {raw:?}");
                }
            }
        }
    }

    #[test]
    fn review11_tables_in_preview() {
        use tableops::PasteKind;
        let rows = "<tr><td>A</td><td>B</td></tr><tr><td>x</td><td>y</td></tr>";
        for (text, kind, first, second) in [
            ("A\tB\nx\ty", crate::html_paste_kind(Some(rows), "A\tB\nx\ty"), "A | B", "x | y"),
            ("\"a\"\"b\"\t\"c\td\"\n\"x\ny\"\tz\n", PasteKind::Table, "a\"b | c\td", "x<br>y | z"),
            ("\tB\n\tD", PasteKind::Table, "  | B", "  | D"),
        ] {
            for dest in ["セル", "段落", "空", "全選択"] {
                let mut h = match dest {
                    "セル" => enter_table3(),
                    "空" => H::new(""),
                    _ => H::new("~~~\nabc\n~~~\n\nFirst\n\nLast\n"),
                };
                match dest {
                    "空" => { h.focus = true; h.frame(vec![], None); }
                    "段落" => { h.click_block(1); h.caret_at(2); }
                    "全選択" => { h.click_block(1); h.key(Key::A, CTRL); h.key(Key::A, CTRL); }
                    _ => {}
                }
                h.paste_kind = kind.clone();
                h.frame(vec![Event::Paste(text.into())], None);
                h.settle();
                assert!(h.text.contains(first) && h.text.contains(second), "{dest} {:?}", h.text);
                if dest == "セル" {
                    assert!(h.text.contains("| 3 |") && h.text.contains("| 6 |"));
                } else {
                    assert!(parse(&h.text).blocks.iter().any(|b| matches!(b.kind, BlockKind::Table { .. })));
                    assert_eq!(h.text.contains("~~~"), dest == "段落");
                }
            }
        }
    }

    #[test]
    fn review11_plain_indent() {
        for pad in ["\t", "\t\t", " \t", "　\t"] {
            for raw in [format!("{pad}\"name\": \"sample\",\n{pad}\"count\": 10"),
                        format!("A\tB\n{pad}x"), format!("{pad}x\ty\n{pad}z\tw")] {
                let mut h = enter_table3();
                h.key(Key::End, Modifiers::NONE);
                h.frame(vec![Event::Paste(raw.clone())], None);
                h.settle();
                assert_eq!(h.text, TABLE3.replace("| 1 |", &format!("| 1{} |", raw.replace('\n', "<br>"))));
            }
        }
    }

    #[test]
    fn review10_cell_paste() {
        let table = "<table><tr><td>A</td><td>B</td></tr><tr><td>x</td><td>y</td></tr></table>";
        let mixed = format!("<p>前</p>{table}<p>後</p>");
        for (kind, text, html, fill) in [
            ("HTML", "前\nA\tB\nx\ty\n後", mixed.as_str(), false),
            ("HTML", "前\t説明\nA\tB\nx\ty\n後\t補足", mixed.as_str(), false),
            ("HTML", "前\t説明\n後\t補足", "<p>前</p><p>後</p>", false),
            ("文字", "前\n後", "", false),
            ("文字", "前\nA\tB\n後", "", false),
            ("HTML", "A\tB\nx\ty", table, true),
            ("Excel", "A\tB\nx\ty", "", true),
            ("専用", "A\tB\nx\ty", "", true),
            ("TSV", "A\tB\nx\ty", "", true),
        ] {
            for eol in ["\n", "\r\n"] {
                let mut h = enter_table3();
                h.key(Key::End, Modifiers::NONE);
                let pasted = text.replace('\n', eol);
                h.paste_kind = if kind == "Excel" {
                    tableops::PasteKind::Table
                } else {
                    crate::html_paste_kind((kind == "HTML").then_some(html), &pasted)
                };
                if kind == "専用" {
                    h.clip = tableops::TableClip::from_markdown("A|B\n---|---\nx|y");
                }
                // 実際の raw_input_hook と同じ改行の正規化を通す。
                let mut events = vec![Event::Paste(pasted)];
                crate::normalize_text_events(&mut events);
                h.frame(events, None);
                h.settle();
                let want = if fill {
                    TABLE3.replace("1 | 2", "A | B").replace("4 | 5", "x | y")
                } else {
                    TABLE3.replace("| 1 |", &format!("| 1{} |", text.replace('\n', "<br>")))
                };
                assert_eq!(h.text, want, "{kind} {text:?} {eol:?}");
            }
        }
    }

    #[test]
    fn review9_paste_matrix() {
        let table = "<table><tr><td>A</td><td>B</td></tr><tr><td>1</td><td>2</td></tr></table>";
        let mixed = format!("<p>前</p>{table}<p>後</p>");
        for (kind, text, html, cols) in [
            ("Excel", "名前\r\nりんご\r\nみかん\r\n", "", 1),
            ("Excel", "A\tB\r\n1\t2\r\n", "", 2),
            ("専用", "A\tB\n1\t2", "", 2),
            ("HTML", "A\tB\n1\t2", table, 2),
            ("HTML", "名前\nりんご\nみかん", "<table><tr><th>名前</th></tr><tr><td>りんご</td></tr><tr><td>みかん</td></tr></table>", 1),
            ("HTML", "前\nA\tB\n1\t2\n後", mixed.as_str(), 0),
            ("HTML", "前\n後", "<p>前</p><p>後</p>", 0),
            ("文字", "前\nA\tB\n後", "", 0),
        ] {
            for dest in ["全選択", "範囲", "途中", "空"] {
                let mut h = match dest {
                    "空" => H::new(""),
                    "範囲" => H::new("先頭\n\nAa\n\nBb\n\n末尾\n"),
                    _ => H::new("First\n\nLast\n"),
                };
                match dest {
                    "空" => { h.focus = true; h.frame(vec![], None); }
                    "範囲" => select_from_second(&mut h, 5),
                    "途中" => { h.click_block(0); h.caret_at(2); }
                    _ => { h.click_block(0); h.key(Key::A, CTRL); h.key(Key::A, CTRL); }
                }
                h.paste_kind = if kind == "Excel" {
                    tableops::PasteKind::Table
                } else {
                    crate::html_paste_kind((kind == "HTML").then_some(html), text)
                };
                if kind == "専用" {
                    h.clip = tableops::TableClip::from_markdown("A|B\n---|---:\n1|2|保留");
                }
                h.frame(vec![Event::Paste(text.into())], None);
                h.settle();
                let doc = parse(&h.text);
                let tables: Vec<_> = doc.blocks.iter().filter_map(|b| match &b.kind {
                    BlockKind::Table { cells, .. } => Some(cells),
                    _ => None,
                }).collect();
                assert_eq!(tables.len(), usize::from(cols > 0), "{kind} {dest} {:?}", h.text);
                if cols > 0 {
                    assert!(tables[0].iter().all(|r| r.len() == cols));
                    assert_eq!(tables[0].len(), if cols == 1 { 3 } else { 2 });
                    if kind == "専用" { assert!(h.text.contains("1|2|保留")); }
                    if cols == 1 { assert!(h.text.contains("| りんご |\n| みかん |")); }
                } else {
                    assert!(h.text.contains('前') && h.text.contains('後'), "{dest} {:?}", h.text);
                }
                if dest == "範囲" { assert!(h.text.starts_with("先頭") && h.text.contains("末尾")); }
            }
        }
    }

    #[test]
    fn review8_excel_all() {
        for eol in ["\n", "\r\n"] {
            for cols in 2..=5 {
                let row = vec!["A|B"; cols].join("\t");
                let data = vec!["C:\\work\\"; cols].join("\t");
                let tsv = format!("{row}\r\n{data}\r\n");
                for src in ["First\n\nLast\n", "Only\n", "# Title\n"] {
                    let mut h = H::new(&src.replace('\n', eol));
                    h.click_block(0);
                    h.key(Key::A, CTRL);
                    h.key(Key::A, CTRL);
                    h.paste_kind = tableops::PasteKind::Table;
                    h.frame(vec![Event::Paste(tsv.clone())], None);
                    h.settle();
                    let grid = tableops::parse_tsv(&tsv);
                    assert_eq!(h.text, tableops::table_markdown(&grid, "", eol), "{src:?}");
                    assert!(matches!(&parse(&h.text).blocks[..], [b] if matches!(&b.kind,
                        BlockKind::Table { cells, .. } if cells.len() == 2 && cells.iter().all(|r| r.len() == cols))));
                }
            }
        }
    }

    #[test]
    fn review8_excel_selection_boundaries() {
        let mut h = H::new("前\n\nAa\n\nBb\n\n後\n");
        select_from_second(&mut h, 5);
        h.paste_kind = tableops::PasteKind::Table;
        h.frame(vec![Event::Paste(" A \tB\r\n\"x\r\ny\"\t\r\n".into())], None);
        h.settle();
        assert_eq!(h.text, "前\n\n| A | B |\n| --- | --- |\n| x<br>y |   |\n\n後\n");

        let src = "Only\n\n[ref]: https://example.com\n";
        let mut h = H::new(src);
        h.click_block(0);
        h.key(Key::A, CTRL);
        h.paste_kind = tableops::PasteKind::Table;
        let out = h.frame(vec![Event::Paste("A\tB".into())], None);
        h.settle();
        assert_eq!(h.text, src);
        assert!(out.notice.is_some() && h.commits.is_empty());
    }

    #[test]
    fn review8_single_table_all() {
        let md = "A|B\n---|---:\n**a**|b|保留";
        for src in ["Only", "**Only**\n", "# Title\n"] {
            for times in 1..=2 {
                let mut h = H::new(src);
                h.click_block(0);
                for _ in 0..times { h.key(Key::A, CTRL); }
                h.clip = tableops::TableClip::from_markdown(md);
                h.frame(vec![Event::Paste("A\tB\na\tb".into())], None);
                h.settle();
                assert_eq!(h.text, md, "{src:?}");
            }
        }
    }

    #[test]
    fn review7_table_paste_all() {
        for eol in ["\n", "\r\n"] {
            for width in 2..=4 {
                for tail in ["", "|保留", "|隠し列 \t"] {
                    let row = vec!["**A**"; width].join("|");
                    let sep = vec![":---:"; width].join("|");
                    let md = format!("{row}{eol}{sep}{eol}{row}{tail}");
                    let mut h = H::new(&format!("First{eol}{eol}Last{eol}"));
                    h.click_block(0);
                    h.key(Key::A, CTRL);
                    h.key(Key::A, CTRL);
                    h.clip = tableops::TableClip::from_markdown(&md);
                    h.frame(vec![Event::Paste("A\tA\r\nA\tA".into())], None);
                    h.settle();
                    assert_eq!(h.text, md);
                    assert!(matches!(parse(&h.text).blocks[0].kind, BlockKind::Table { .. }));
                }
            }
        }
    }

    #[test]
    fn review6_table_cut_spacing() {
        cut_and_restore_table("First\n\n  名前 | 数量\n  --- | ---\n  A | 10\n\n\nLast\n");
        for indent in ["", " ", "  ", "   "] {
            for eol in ["\n", "\r\n"] {
                for (before, after) in [(2, 2), (3, 4), (4, 0), (2, 1)] {
                    let end = if after > 1 { "Last\n" } else { "" };
                    let src = format!("First{}{indent}| 名前 | 数量 |\n{indent}|:---|---:|\n{indent}| A\\|B | 10 |{}{end}",
                        "\n".repeat(before), "\n".repeat(after));
                    cut_and_restore_table(&src.replace('\n', eol));
                }
            }
        }
    }

    #[test]
    fn review6_table_cut_nested() {
        for (first, next) in [("> ", "> "), ("- ", "  "), ("> - ", ">   "), ("- > ", "  > "), ("1. ", "   "), ("> > ", "> > ")] {
            for eol in ["\n", "\r\n"] {
                for gap in ["\n\n", "\n\n\n\n"] {
                    let src = format!("First{gap}{first}名前 | 数量\n{next}---|---\n{next}A | 10{gap}Last\n");
                    cut_and_restore_table(&src.replace('\n', eol));
                }
            }
        }
    }

    #[test]
    fn review6_table_cut_continuations() {
        for eol in ["\n", "\r\n"] {
            for (before, prefix) in [("- First\n\n", "    "), ("1. First\n\n", "     "), ("> - First\n>\n", ">     ")] {
                let src = format!("{before}{prefix}名前 | 数量\n{prefix}---|---\n{prefix}A | 10\n\nLast\n");
                cut_and_restore_table(&src.replace('\n', eol));
            }
        }
    }

    #[test]
    fn review6_table_cut_then_different_clip() {
        let (mut h, _) = cut_table_after_text("First\n\n  名前 | 数量\n  --- | ---\n  A | 10\n\n\nLast\n");
        h.clip = tableops::TableClip::from_markdown("x|y\n---|---\n1|2");
        h.frame(vec![Event::Paste("x\ty\r\n1\t2".into())], None);
        h.settle();
        assert_eq!(h.text, "First\n\nx|y\n---|---\n1|2\n\nLast\n");
    }

    #[test]
    fn review6_table_cut_line_ends() {
        cut_and_restore_table("First\n\n  名前 | 数量  \n  --- | ---\n  A | 10 \t\n\nLast\n");
    }

    #[test]
    fn review4_ordinary_whole_table_cut_and_paste() {
        let mut h = H::new("First\n\na | b\n---|---\n1 | 2\n\nLast\n");
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::ArrowRight, Modifiers::NONE);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::ArrowRight, SHIFT);
        h.key(Key::ArrowDown, SHIFT);
        let out = h.frame(vec![Event::Cut], None);
        let copy = out.table_copy.unwrap();
        h.settle();
        assert_eq!(h.text, "First\n\nLast\n");
        h.clip = tableops::TableClip::from_markdown(&copy.md);
        h.click_block(1);
        h.frame(vec![Event::Paste(copy.tsv)], None);
        h.settle();
        assert_eq!(h.text, "First\n\nLast\n\na | b\n---|---\n1 | 2\n");
    }

    #[test]
    fn table_range_copy_cut_and_format() {
        let mut h = enter_table3();
        h.key(Key::ArrowRight, SHIFT);
        h.key(Key::ArrowDown, SHIFT);
        h.frame(vec![Event::Copy], None);
        h.settle();
        assert_eq!(h.copied, "1\t2\r\n4\t5");
        assert_eq!(h.text, TABLE3, "コピーでは変わらない");
        // 書式は範囲のすべてのセルに
        h.key(Key::B, CTRL);
        assert_eq!(h.text, "First\n\n| a | b | c |\n|---|---|---|\n| **1** | **2** | 3 |\n| **4** | **5** | 6 |\n\nLast\n");
        h.key(Key::B, CTRL);
        assert_eq!(h.text, TABLE3, "すべて太字なら外す");
        // 切り取り
        h.frame(vec![Event::Cut], None);
        h.settle();
        assert_eq!(h.copied, "1\t2\r\n4\t5");
        assert_eq!(h.text, "First\n\n| a | b | c |\n|---|---|---|\n|  |  | 3 |\n|  |  | 6 |\n\nLast\n");
        // Esc で範囲をやめる (編集はそのまま)
        h.key(Key::Escape, Modifiers::NONE);
        assert!(h.info.is_some_and(|i| i.cell && i.sel_cols == 1));
    }

    #[test]
    fn table_range_rows_and_columns() {
        let mut h = enter_table3();
        h.key(Key::ArrowDown, SHIFT);
        h.frame(vec![], Some(FormatCmd::Table(TableCmd::DelRow)));
        h.settle();
        assert_eq!(h.text, "First\n\n| a | b | c |\n|---|---|---|\n\nLast\n");
        let mut h = enter_table3();
        h.key(Key::ArrowRight, SHIFT);
        h.frame(vec![], Some(FormatCmd::Table(TableCmd::Align(Align::Center))));
        h.settle();
        assert_eq!(h.text, "First\n\n| a | b | c |\n| :---: | :---: |---|\n| 1 | 2 | 3 |\n| 4 | 5 | 6 |\n\nLast\n");
        assert_eq!(h.info.unwrap().sel_cols, 2, "寄せの後も範囲を選んだまま");
        h.frame(vec![], Some(FormatCmd::Table(TableCmd::DelCol)));
        h.settle();
        assert_eq!(h.text, "First\n\n| c |\n|---|\n| 3 |\n| 6 |\n\nLast\n");
        assert!(h.info.is_some_and(|i| i.cell && i.sel_cols == 1));
    }

    #[test]
    fn table_range_by_mouse() {
        // セルの上のドラッグ
        let mut h = H::new(TABLE3);
        let (y1, y2) = (h.table_row_y(1), h.table_row_y(2));
        h.frame(h.ptr(45.0, y1, None), None);
        h.frame(h.ptr(45.0, y1, Some(true)), None);
        for y in [y1 + 10.0, y2] {
            h.frame(h.ptr(45.0, y, None), None);
        }
        h.frame(h.ptr(45.0, y2, Some(false)), None);
        h.settle();
        h.frame(vec![Event::Copy], None);
        assert_eq!(h.copied, "1\r\n4");
        // Shift+クリック: 編集中のセルから
        let mut h = enter_table3();
        h.mods = SHIFT;
        h.click_at(45.0, h.table_row_y(2));
        h.mods = Modifiers::NONE;
        h.frame(vec![Event::Copy], None);
        assert_eq!(h.copied, "1\r\n4");
        // 範囲の外 (編集中のセル) をクリックすると範囲をやめる
        h.click_at(45.0, h.table_row_y(1));
        assert_eq!(h.info.unwrap().sel_cols, 1);
        // 行のつまみ (表の左の帯): 行のすべてのセル
        let mut h = H::new(TABLE3);
        h.click_at(15.0, h.table_row_y(2));
        assert!(h.info.is_some_and(|i| i.cell && i.sel_cols == 3));
        h.mods = SHIFT;
        h.click_at(15.0, h.table_row_y(1));
        h.mods = Modifiers::NONE;
        h.frame(vec![Event::Copy], None);
        assert_eq!(h.copied, "1\t2\t3\r\n4\t5\t6");
        h.key(Key::Delete, Modifiers::NONE);
        assert_eq!(h.text, "First\n\n| a | b | c |\n|---|---|---|\n|  |  |  |\n|  |  |  |\n\nLast\n");
        // 列のつまみ (表の上の帯): 列のすべてのセル
        let mut h = H::new(TABLE3);
        let (_, y0, _) = h.blocks[1].clone();
        h.click_at(30.0, h.top + y0 - 5.0);
        h.frame(vec![Event::Copy], None);
        assert_eq!(h.copied, "a\r\n1\r\n4");
        assert!(h.info.is_some_and(|i| i.cell_head && i.sel_cols == 1));
    }

    #[test]
    fn emptying_a_cell_keeps_the_table() {
        let mut h = enter_table();
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, "First\n\n|  | b |\n|---|---|\n| 1 | 2 |\n\nLast\n");
        // 先頭での BackSpace は何もしない (前の段落とつながない)
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, "First\n\n|  | b |\n|---|---|\n| 1 | 2 |\n\nLast\n");
        h.type_text("e");
        assert_eq!(h.text, "First\n\n| e | b |\n|---|---|\n| 1 | 2 |\n\nLast\n");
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
    fn review3_auto_heading_flattens_breaks() {
        for marks in ["#", "##", "######"] {
            for br in ["\\\n", "  \n"] {
                let mut h = H::new(&format!("前半{br}後半\n"));
                h.click_block(0);
                h.caret_at(0);
                h.type_text(marks);
                h.type_text(if marks == "##" { "　" } else { " " });
                assert_eq!(h.text, format!("{marks} 前半 後半\n"));
                let st = h.ctx.data(|d| d.get_temp::<Option<Active>>(egui::Id::new("t").with("md_edit_state"))).flatten().unwrap();
                assert_eq!(st.rich.text, "前半 後半");
                assert_eq!(st.buf, st.rich.text);
            }
        }
    }

    #[test]
    fn review2_heading_conversion_flattens_breaks() {
        for toolbar in [false, true] {
            let mut h = H::new("前半\\\n後半\n");
            h.click_block(0);
            if toolbar {
                h.frame(vec![], Some(FormatCmd::Heading(2)));
                h.settle();
            } else {
                h.key(Key::Num2, CTRL);
            }
            assert_eq!(h.text, "## 前半 後半\n");
            let st = h.ctx.data(|d| d.get_temp::<Option<Active>>(egui::Id::new("t").with("md_edit_state"))).flatten().unwrap();
            assert_eq!(st.rich.text, "前半 後半");
            assert_eq!(st.buf, st.rich.text);
        }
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
        let mut h = H::new("# T\n\nText\n\n---\n\n| a | b |\n|---|---|\n| 1 | 2 |\n");
        h.click_block(1);
        assert!(h.info.is_some());
        // 水平線をクリック: 編集をやめる
        let (_, y0, y1) = h.blocks[2].clone();
        let y = h.top + (y0 + y1) / 2.0;
        h.frame(h.ptr(70.0, y, None), None);
        h.frame(h.ptr(70.0, y, Some(true)), None);
        h.frame(h.ptr(70.0, y, Some(false)), None);
        h.settle();
        assert!(h.info.is_none());
        // 内容より下の空きをクリック: 最後が表なので、最後に空の段落を作って編集に入る
        let y = h.top + h.blocks.last().unwrap().2 + 60.0;
        h.frame(h.ptr(70.0, y, None), None);
        h.frame(h.ptr(70.0, y, Some(true)), None);
        h.frame(h.ptr(70.0, y, Some(false)), None);
        h.settle();
        assert!(h.info.is_some());
        h.type_text("end");
        assert_eq!(h.text, "# T\n\nText\n\n---\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\nend\n");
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

    /// ほかの欄で変換している間は、プレビューの「フォーカスをください」の要求でフォーカスを奪わない
    #[test]
    fn focus_request_does_not_steal_focus_from_other_composition() {
        let other = egui::Id::new("source_editor");
        let key = egui::Id::new("t").with("md_edit_state");
        let req = |h: &mut H| {
            h.ctx.data_mut(|d| {
                let mut st = d.get_temp::<Option<Active>>(key).flatten().expect("編集中");
                st.focus_req = true;
                d.insert_temp::<Option<Active>>(key, Some(st));
            });
        };
        let te = egui::Id::new("t").with("md_edit_te");
        // 変換中: フォーカスはほかの欄に残り、要求は取り下げられる
        let mut h = H::new(DOC);
        h.other = Some(other);
        h.click_block(1);
        h.ctx.memory_mut(|m| m.request_focus(other));
        h.composing = true;
        req(&mut h);
        h.settle();
        assert_eq!(h.ctx.memory(|m| m.focused()), Some(other));
        h.composing = false;
        h.settle();
        assert_eq!(h.ctx.memory(|m| m.focused()), Some(other), "取り下げた要求は変換の後でも復活しない");
        // 変換中でなければ、今までどおりフォーカスを取る
        let mut h = H::new(DOC);
        h.other = Some(other);
        h.click_block(1);
        h.ctx.memory_mut(|m| m.request_focus(other));
        req(&mut h);
        h.settle();
        assert_eq!(h.ctx.memory(|m| m.focused()), Some(te));
        // プレビュー自身で変換している (フォーカスが自分にある) ときは、要求も通る
        let mut h = H::new(DOC);
        h.click_block(1);
        h.composing = true;
        req(&mut h);
        h.settle();
        assert_eq!(h.ctx.memory(|m| m.focused()), Some(te));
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

    // ---- dev11: リスト・引用・コードブロック ----

    #[test]
    fn typing_in_nested_list_and_quote_changes_only_that_paragraph() {
        let mut h = H::new("- a\n  - bb\n- c\n\n> q1\n");
        // 葉: a, bb, c, q1
        h.click_block(1);
        assert!(h.info.is_some(), "入れ子の項目の編集に入る");
        h.key(Key::End, Modifiers::NONE);
        h.type_text("!");
        assert_eq!(h.text, "- a\n  - bb!\n- c\n\n> q1\n");
        h.click_block(3);
        h.key(Key::End, Modifiers::NONE);
        h.type_text("?");
        assert_eq!(h.text, "- a\n  - bb!\n- c\n\n> q1?\n");
        assert!(h.info.unwrap().quote);
        // CRLF の文書でも、ほかの部分は変わらない
        let mut h = H::new("- a\r\n  - bb\r\n- c\r\n\r\n> q1\r\n");
        h.click_block(1);
        h.key(Key::End, Modifiers::NONE);
        h.type_text("!");
        assert_eq!(h.text, "- a\r\n  - bb!\r\n- c\r\n\r\n> q1\r\n");
    }

    #[test]
    fn hard_break_in_quote_and_list_keeps_container_prefix() {
        let mut h = H::new("> q1\n");
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::Enter, SHIFT);
        h.type_text("x");
        assert!(h.text.starts_with("> q1"), "{:?}", h.text);
        assert!(h.text.contains("\n> x") || h.text.contains("\n>x"), "継続の行にも > が付く: {:?}", h.text);
        let mut h = H::new("- a\n");
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::Enter, SHIFT);
        h.type_text("x");
        assert!(h.text.contains("\n  x"), "継続の行は項目の内容に揃える: {:?}", h.text);
    }

    #[test]
    fn enter_splits_list_items_for_each_kind() {
        let mut h = H::new("- a\n- b\n");
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::Enter, Modifiers::NONE);
        h.type_text("x");
        assert_eq!(h.text, "- a\n- x\n- b\n");
        let mut h = H::new("9. a\n10. b\n");
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::Enter, Modifiers::NONE);
        h.type_text("x");
        assert_eq!(h.text, "9. a\n10. x\n10. b\n");
        let mut h = H::new("- [x] a\n");
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::Enter, Modifiers::NONE);
        h.type_text("x");
        assert_eq!(h.text, "- [x] a\n- [ ] x\n");
        // 途中で割ると、後ろの文字が新しい項目になる。子はもとの項目に残る
        let mut h = H::new("- ab\n  - c\n");
        h.click_block(0);
        h.caret_at(1);
        h.key(Key::Enter, Modifiers::NONE);
        assert_eq!(h.text, "- a\n  - c\n- b\n");
    }

    #[test]
    fn enter_on_empty_item_outdents_or_leaves_list() {
        let mut h = H::new("- p\n- a\n  - b\n  - c\n- d\n");
        h.click_block(3); // c
        h.key(Key::A, CTRL);
        h.key(Key::Backspace, Modifiers::NONE);
        h.key(Key::Enter, Modifiers::NONE);
        assert_eq!(h.text, "- p\n- a\n  - b\n- \n- d\n", "入れ子は 1 段浅くなる");
        h.key(Key::Enter, Modifiers::NONE);
        h.type_text("z");
        assert_eq!(h.text, "- p\n- a\n  - b\n\nz\n\n- d\n", "最上位は、リストを抜けて普通の段落になる");
    }

    #[test]
    fn backspace_at_item_start_merges_or_leaves_list() {
        let mut h = H::new("- a\n- b\n  - c\n");
        h.click_block(1);
        h.caret_at(0);
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, "- ab\n  - c\n", "前の項目の末尾に合わさる。子は前の項目の下へ");
        let mut h = H::new("- a\n- b\n");
        h.click_block(0);
        h.caret_at(0);
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, "a\n\n- b\n", "最初の項目は、普通の段落になる");
    }

    #[test]
    fn tab_and_shift_tab_indent_and_outdent_items() {
        let mut h = H::new("- a\n- b\n");
        h.click_block(1);
        h.key(Key::Tab, Modifiers::NONE);
        assert_eq!(h.text, "- a\n  - b\n");
        h.key(Key::Tab, SHIFT);
        assert_eq!(h.text, "- a\n- b\n");
        let mut h = H::new("1. a\n2. b\n");
        h.click_block(1);
        h.key(Key::Tab, Modifiers::NONE);
        assert!(h.text.starts_with("1. a\n   "), "番号付きの内容の幅だけ字下げ: {:?}", h.text);
        // 先頭の項目は字下げできない
        let mut h = H::new("- a\n- b\n");
        h.click_block(0);
        h.key(Key::Tab, Modifiers::NONE);
        assert_eq!(h.text, "- a\n- b\n");
    }

    #[test]
    fn clicking_task_checkbox_toggles_source() {
        let mut h = H::new("- [ ] a\n- [x] b\n");
        let (_, y0, y1) = h.blocks[0].clone();
        let y = h.top + (y0 + y1) / 2.0;
        h.frame(h.ptr(18.0, y, None), None);
        h.frame(h.ptr(18.0, y, Some(true)), None);
        h.frame(h.ptr(18.0, y, Some(false)), None);
        h.settle();
        assert_eq!(h.text, "- [x] a\n- [x] b\n");
        assert!(h.info.is_none(), "編集には入らない");
    }

    #[test]
    fn quote_enter_splits_and_backspace_leaves() {
        let mut h = H::new("> ab\n");
        h.click_block(0);
        h.caret_at(1);
        h.key(Key::Enter, Modifiers::NONE);
        assert_eq!(h.text, "> a\n>\n> b\n");
        let mut h = H::new("> ab\n");
        h.click_block(0);
        h.caret_at(0);
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, "ab\n", "引用を抜けて普通の段落になる");
    }

    #[test]
    fn code_block_edit_tab_leave_and_language() {
        let mut h = H::new("a\n\n```rust\nfn x()\n```\n\nb\n");
        h.click_block(1);
        assert!(h.info.unwrap().code_block);
        h.key(Key::End, Modifiers::NONE);
        h.type_text("{");
        assert_eq!(h.text, "a\n\n```rust\nfn x(){\n```\n\nb\n");
        h.key(Key::Enter, Modifiers::NONE);
        assert!(h.text.contains("{\n\n```") || h.text.contains("{\n```") == false, "{:?}", h.text);
        h.key(Key::Tab, Modifiers::NONE);
        assert!(h.text.contains("\n    \n```"), "Tab は空白 4 つ: {:?}", h.text);
        // 最後の行で下へ: コードブロックを出て次のブロックへ
        h.key(Key::ArrowDown, Modifiers::NONE);
        assert!(!h.info.unwrap().code_block);
        h.type_text("Z");
        assert!(h.text.ends_with("Zb\n"), "{:?}", h.text);
        assert!(h.text.starts_with("a\n\n```rust\n"), "{:?}", h.text);
    }

    #[test]
    fn block_type_conversions_toggle_back() {
        let cases = [
            (FormatCmd::Bullet, "- hello\n"),
            (FormatCmd::Numbered, "1. hello\n"),
            (FormatCmd::Task, "- [ ] hello\n"),
            (FormatCmd::Quote, "> hello\n"),
        ];
        for (cmd, want) in cases {
            let mut h = H::new("hello\n");
            h.click_block(0);
            h.frame(vec![], Some(cmd));
            h.settle();
            assert_eq!(h.text, want, "{cmd:?}");
            h.frame(vec![], Some(cmd));
            h.settle();
            if cmd == FormatCmd::Task {
                assert_eq!(h.text, "- hello\n", "タスクを外すと普通の箇条書き");
                h.frame(vec![], Some(FormatCmd::Bullet));
                h.settle();
            }
            assert_eq!(h.text, "hello\n", "{cmd:?} をもう一度で本文に戻る");
        }
        let mut h = H::new("hello\n");
        h.click_block(0);
        h.frame(vec![], Some(FormatCmd::CodeBlock));
        h.settle();
        assert_eq!(h.text, "```\nhello\n```\n");
        assert!(h.info.unwrap().code_block);
        h.frame(vec![], Some(FormatCmd::CodeBlock));
        h.settle();
        assert_eq!(h.text, "hello\n");
        // 箇条書き → 番号付き → タスク
        let mut h = H::new("- a\n- b\n");
        h.click_block(0);
        h.frame(vec![], Some(FormatCmd::Numbered));
        h.settle();
        assert_eq!(h.text, "1. a\n2. b\n", "リスト全体が番号付きになる");
        // 見出しからも箇条書きにできる
        let mut h = H::new("# t\n");
        h.click_block(0);
        h.frame(vec![], Some(FormatCmd::Bullet));
        h.settle();
        assert!(h.text.starts_with("- "), "{:?}", h.text);
    }

    #[test]
    fn insert_horizontal_rule_after_block() {
        let mut h = H::new("a\n\nb\n");
        h.click_block(0);
        h.frame(vec![], Some(FormatCmd::Rule));
        h.settle();
        assert_eq!(h.text, "a\n\n---\n\nb\n");
        h.type_text("n");
        assert_eq!(h.text, "a\n\n---\n\nn\n\nb\n", "新しい空の段落に入る");
    }

    #[test]
    fn arrows_walk_through_list_quote_and_code() {
        let mut h = H::new("- a\n\n> q\n\n```\nc\n```\n\nz\n");
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::ArrowDown, Modifiers::NONE);
        h.type_text("1");
        assert_eq!(h.text, "- a\n\n> 1q\n\n```\nc\n```\n\nz\n");
        h.key(Key::ArrowDown, Modifiers::NONE);
        assert!(h.info.unwrap().code_block, "コードブロックに入る");
        h.key(Key::ArrowDown, Modifiers::NONE);
        h.type_text("2");
        assert!(h.text.ends_with("2z\n"), "{:?}", h.text);
        h.key(Key::ArrowUp, Modifiers::NONE);
        assert!(h.info.unwrap().code_block);
    }

    // ---- 空の項目が前の段落の続きになってしまう書き方の防止 ----

    fn has_heading(text: &str) -> bool {
        fn any(bs: &[Block]) -> bool {
            bs.iter().any(|b| match &b.kind {
                BlockKind::Heading { .. } => true,
                BlockKind::Quote { blocks } => any(blocks),
                BlockKind::List { items, .. } => items.iter().any(|i| any(&i.blocks)),
                _ => false,
            })
        }
        any(&parse(text).blocks)
    }

    /// 2 つ目の項目の末尾で Enter → 文字を打つ → Tab (字下げ) → 打った文字を Backspace で消す
    fn nest_then_empty(src: &str, mark: &str, typed: &str) -> H {
        let mut h = H::new(src);
        h.click_block(1);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::Enter, Modifiers::NONE);
        h.type_text(typed);
        h.key(Key::Tab, Modifiers::NONE);
        assert!(h.text.contains(&format!("  {mark}{typed}")), "字下げされる: {:?}", h.text);
        for _ in 0..typed.chars().count() {
            h.key(Key::Backspace, Modifiers::NONE);
        }
        h
    }

    #[test]
    fn emptying_nested_item_never_turns_parent_into_heading() {
        for (src, mark, orig) in [
            ("- りんご\n- みかん\n- ぶどう\n", "- ", "- りんご\n- みかん\n- ぶどう\n"),
            ("- りんご\n- みかん\n- ぶどう\n", "- ", "- りんご\n- みかん\n- ぶどう\n"),
            ("- [ ] a\n- [ ] みかん\n- [ ] c\n", "- [ ] ", "- [ ] a\n- [ ] みかん\n- [ ] c\n"),
            ("1. a\n2. みかん\n3. c\n", "1. ", "1. a\n2. みかん\n3. c\n"),
        ] {
            for crlf in [false, true] {
                let (src, orig) = if crlf { (src.replace('\n', "\r\n"), orig.replace('\n', "\r\n")) } else { (src.to_string(), orig.to_string()) };
                let mut h = nest_then_empty(&src, mark, "いちご");
                assert!(!has_heading(&h.text));
                if mark.contains('[') {
                    // チェックボックスつきの空の項目は、段落の下線にならないので、そのまま残る
                    assert!(h.text.contains("  - [ ] \n") || h.text.contains("  - [ ] \r\n"), "{:?}", h.text);
                    continue;
                }
                assert_eq!(h.text, orig, "項目の行は原文から外れる (crlf={crlf})");
                assert!(h.info.is_some(), "空の項目の編集を続けている");
                // 文字を打つと、項目が戻る
                h.type_text("z");
                assert!(!has_heading(&h.text), "{:?}", h.text);
                assert!(h.text.contains(&format!("  {mark}z")) || h.text.contains(&format!("  1. z")), "{:?}", h.text);
                assert!(h.text.contains("みかん"), "{:?}", h.text);
                if crlf {
                    assert!(!h.text.replace("\r\n", "").contains('\n'), "改行は CRLF のまま: {:?}", h.text);
                }
            }
        }
    }

    /// ソースで作った空の子がある項目の末尾で Enter: 子の印の後ろの空白を保ち、上の項目を見出しにしない
    #[test]
    fn enter_on_parent_keeps_an_empty_child() {
        for (src, want) in [
            ("- aaa\n  - \n", "- aaa\n  - \n- z\n"),
            ("- aaa\n  - \n- b\n", "- aaa\n  - \n- z\n- b\n"),
            ("1. aaa\n   1. \n", "1. aaa\n   1. \n2. z\n"),
            ("> - aaa\n>   - \n", "> - aaa\n>   - \n> - z\n"),
        ] {
            for crlf in [false, true] {
                let conv = |s: &str| if crlf { s.replace('\n', "\r\n") } else { s.to_string() };
                let mut h = H::new(&conv(src));
                h.click_block(0);
                h.key(Key::End, Modifiers::NONE);
                h.key(Key::Enter, Modifiers::NONE);
                assert!(!has_heading(&h.text), "{:?}", h.text);
                h.type_text("z");
                assert_eq!(h.text, conv(want));
            }
        }
    }

    /// 空の子の行を外すと後ろの番号付きの項目が段落に取り込まれるときは、行を残す
    #[test]
    fn soft_empty_item_stays_before_numbered_siblings() {
        // ソースで作った空の子を、番号付きに変える
        let mut h = H::new("- aaa\n  - \n  - bbb\n");
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::ArrowDown, Modifiers::NONE);
        h.frame(vec![], Some(FormatCmd::Numbered));
        assert_eq!(h.text, "- aaa\n  1. \n  2. bbb\n");
        h.type_text("z");
        assert_eq!(h.text, "- aaa\n  1. z\n  2. bbb\n");
        // 後ろが、空白の無い印だけの行・タブで字下げした番号付きの項目
        for (src, want) in [
            ("- aaa\n  - x\n  -\n", "- aaa\n  - \n  -\n"),
            ("10. aaa\n    1. x\n\t2. bbb\n", "10. aaa\n    1. \n\t2. bbb\n"),
        ] {
            let mut h = H::new(src);
            h.click_block(1);
            h.key(Key::End, Modifiers::NONE);
            h.key(Key::Backspace, Modifiers::NONE);
            assert_eq!(h.text, want);
            assert!(!has_heading(&h.text));
        }
        // 残しても外しても上の項目が見出しになるときは、書き換えない
        let src = "- aaa\n  1. x\n  2. bbb\n     ===\n";
        let mut h = H::new(src);
        h.click_block(1);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, src);
        // プレビューで、先頭の番号付きの子の文字を消す
        let mut h = H::new("- aaa\n  1. x\n  2. bbb\n");
        h.click_block(1);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, "- aaa\n  1. \n  2. bbb\n");
        h.type_text("z");
        assert_eq!(h.text, "- aaa\n  1. z\n  2. bbb\n");
    }

    /// ソースで作った空の子に、プレビューで文字を打つ
    #[test]
    fn typing_into_an_empty_child_made_in_the_source() {
        for (src, want) in [("- aaa\n  - \n- b\n", "- aaa\n  - z\n- b\n"), ("1. aaa\n   1. \n", "1. aaa\n   1. z\n")] {
            let mut h = H::new(src);
            h.click_block(0);
            h.key(Key::End, Modifiers::NONE);
            h.key(Key::ArrowDown, Modifiers::NONE);
            h.type_text("z");
            assert_eq!(h.text, want);
        }
    }

    #[test]
    fn leaving_removed_empty_item_without_typing_keeps_it_removed() {
        let mut h = nest_then_empty("- a\n- b\n- c\n", "- ", "xy");
        assert_eq!(h.text, "- a\n- b\n- c\n");
        h.key(Key::Escape, Modifiers::NONE);
        assert_eq!(h.text, "- a\n- b\n- c\n");
        assert!(!has_heading(&h.text));
    }

    #[test]
    fn tab_on_empty_item_after_paragraph_does_not_corrupt() {
        // 空の項目を字下げすると前の段落の下線になる書き方 → 行を外して続ける
        let mut h = H::new("- a\n- b\n");
        h.click_block(1);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::Enter, Modifiers::NONE);
        h.key(Key::Tab, Modifiers::NONE);
        assert!(!has_heading(&h.text), "{:?}", h.text);
        h.type_text("q");
        assert_eq!(h.text, "- a\n- b\n  - q\n");
    }

    #[test]
    fn top_level_empty_item_stays_a_list_item() {
        let mut h = H::new("- a\n- b\n");
        h.click_block(1);
        h.key(Key::A, CTRL);
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, "- a\n- \n");
        assert!(!has_heading(&h.text));
        h.type_text("c");
        assert_eq!(h.text, "- a\n- c\n");
    }

    #[test]
    fn crlf_plain_code_block_shows_lf_and_writes_crlf() {
        let src = "a\r\n\r\n```\r\nx\r\ny\r\n```\r\n\r\nb\r\n";
        let mut h = H::new(src);
        h.click_block(1);
        assert!(h.info.unwrap().code_block);
        assert_eq!(h.text, src, "触っただけでは変わらない");
        {
            let key = egui::Id::new("t").with("md_edit_state");
            let st = h.ctx.data(|d| d.get_temp::<Option<Active>>(key)).flatten().expect("active");
            assert!(!st.buf.contains('\r'), "表示用の中身に CR を含まない: {:?}", st.buf);
        }
        h.key(Key::End, Modifiers::NONE);
        h.type_text("!");
        assert_eq!(h.text, "a\r\n\r\n```\r\nx\r\ny!\r\n```\r\n\r\nb\r\n");
    }

    // ---- dev32: Codex のレビューの指摘の回帰テスト ----

    #[test]
    fn deleting_a_footnote_keeps_code_and_counts_only_real_references() {
        let src = "A[^a]\n\n```\nprint(\"[^a]\")\n```\n\n[^a]: note\n";
        let mut h = H::new(src);
        menu(&mut h, 2, MenuCmd::DeleteFootnote);
        assert_eq!(h.text, "A\n\n```\nprint(\"[^a]\")\n```\n");
        // 番号があふれるときは、使っていない番号
        assert_eq!(next_footnote_label("x[^18446744073709551615] [^1]\n"), "2");
    }

    #[test]
    fn selection_across_paragraphs_keeps_footnotes_shown_at_the_end() {
        let src = "R[^a]\n\nAa\n\n[^a]: keep\n\nBb\n";
        let mut h = H::new(src);
        h.click_block(1);
        h.key(Key::Home, Modifiers::NONE);
        for _ in 0..5 {
            h.key(Key::ArrowRight, Modifiers::SHIFT);
        }
        h.frame(vec![Event::Copy], None);
        assert_eq!(h.bcopy.as_ref().map(|c| c.md.as_str()), Some("Aa\n\nBb"));
        h.key(Key::Delete, Modifiers::NONE);
        assert!(h.text.contains("R[^a]") && h.text.contains("[^a]: keep"), "{:?}", h.text);
        assert!(!h.text.contains("Aa") && !h.text.contains("Bb"), "{:?}", h.text);
    }

    #[test]
    fn editing_next_to_an_image_keeps_its_title() {
        let mut h = H::new("T ![p](test-img:40x30 \"cap\")\n");
        h.click_block(0);
        h.key(Key::Home, Modifiers::NONE);
        h.type_text("X");
        assert_eq!(h.text, "XT ![p](test-img:40x30 \"cap\")\n");
    }

    #[test]
    fn deleting_a_rule_in_a_quote_does_not_pull_the_next_paragraph_in() {
        let mut h = H::new("> ***\n\nBody\n");
        h.click_block(0);
        h.key(Key::Delete, Modifiers::NONE);
        assert!(!h.text.contains("> Body"), "{:?}", h.text);
        assert!(h.text.contains("Body") && !h.text.contains("***"), "{:?}", h.text);
    }

    #[test]
    fn shrinking_and_copying_in_one_frame_does_not_panic() {
        let mut h = H::new("ABC\n\nDEF\n");
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.key(Key::ArrowRight, Modifiers::SHIFT);
        assert!(h.info.is_none());
        let ev = Event::Key { key: Key::ArrowLeft, physical_key: None, pressed: true, repeat: false, modifiers: SHIFT };
        h.frame(vec![ev, Event::Copy], None);
        h.settle();
        assert_eq!(h.text, "ABC\n\nDEF\n");
    }

    #[test]
    fn select_all_twice_includes_blocks_at_both_ends() {
        let mut h = H::new("---\n\nAa\n\nBb\n\n---\n");
        h.click_block(1);
        h.key(Key::A, CTRL);
        h.key(Key::A, CTRL);
        assert!(h.info.is_none());
        h.frame(vec![Event::Cut], None);
        h.settle();
        assert_eq!(h.text, "");
        // 段落が 1 つだけでも、ほかのブロックがあれば文書全体を選べる
        let mut h = H::new("---\n\nAa\n");
        h.click_block(1);
        h.key(Key::A, CTRL);
        h.key(Key::A, CTRL);
        assert!(h.info.is_none());
        h.frame(vec![Event::Copy], None);
        assert_eq!(h.bcopy.as_ref().map(|c| c.md.as_str()), Some("---\n\nAa\n"));
        h.key(Key::Delete, Modifiers::NONE);
        assert_eq!(h.text, "");
    }

    #[test]
    fn autoformat_records_the_literal_text_and_reverts_through_history() {
        let mut h = H::new("Hello\n");
        h.click_block(0);
        h.key(Key::Home, Modifiers::NONE);
        h.type_text("# ");
        let c = h.commits.last().cloned().expect("commit");
        assert_eq!(c.kind, CommitKind::Point);
        assert!(c.pre.as_deref().is_some_and(|p| p.contains("# Hello") && !has_heading(p)), "{:?}", c.pre);
        h.key(Key::Z, CTRL);
        assert_eq!(h.commits.last().map(|c| c.kind), Some(CommitKind::Revert));
    }

    #[test]
    fn typing_over_a_multi_paragraph_selection_is_one_edit() {
        let mut h = H::new("ABC\n\nDEF\n");
        h.click_block(0);
        h.caret_at(1);
        h.key(Key::ArrowDown, Modifiers::SHIFT);
        assert!(h.info.is_none());
        let n = h.commits.len();
        h.frame(vec![Event::Text("X".into())], None);
        h.settle();
        assert!(h.text.starts_with("AX") && !h.text.contains("\n\n"), "{:?}", h.text);
        assert_eq!(h.commits.len(), n + 1, "消すのと打つのは 1 回の書き換え");
    }

    #[test]
    fn copying_list_items_from_the_start_keeps_the_first_marker() {
        let mut h = H::new("- Aa\n- Bb\n");
        h.click_block(0);
        h.key(Key::Home, Modifiers::NONE);
        for _ in 0..5 {
            h.key(Key::ArrowRight, Modifiers::SHIFT);
        }
        h.frame(vec![Event::Copy], None);
        assert_eq!(h.bcopy.as_ref().map(|c| c.md.as_str()), Some("- Aa\n- Bb"));
    }

    // ---- dev32: 再レビューの指摘の回帰テスト ----

    #[test]
    fn kept_footnotes_stay_footnotes_before_an_unclosed_fence() {
        let src = "R[^a]\n\nAa\n\n[^a]: keep\n\nBb\n\n```\ncode\n";
        let mut h = H::new(src);
        h.click_block(1);
        h.key(Key::Home, Modifiers::NONE);
        for _ in 0..5 {
            h.key(Key::ArrowRight, Modifiers::SHIFT);
        }
        h.key(Key::Delete, Modifiers::NONE);
        let doc = parse(&h.text);
        assert!(doc.blocks.iter().any(|b| matches!(&b.kind, BlockKind::Footnote { label, .. } if label == "a")), "{:?}", h.text);
        assert!(doc.blocks.iter().any(|b| matches!(&b.kind, BlockKind::Code { text, .. } if text.trim_end() == "code")), "{:?}", h.text);
        assert!(!h.text.contains("Aa") && !h.text.contains("Bb"), "{:?}", h.text);
    }

    #[test]
    fn next_footnote_label_ignores_long_bracket_runs() {
        let src = format!("{}]", "[^".repeat(50_000));
        assert_eq!(next_footnote_label(&src), "1");
        assert_eq!(next_footnote_label("a[^ 7 ] b[^x]"), "8");
    }

    #[test]
    fn pasting_lines_over_a_heading_keeps_the_lines() {
        let mut h = H::new("# Title\n\nBody\n");
        h.click_block(1);
        h.key(Key::A, CTRL);
        h.key(Key::A, CTRL);
        assert!(h.info.is_none());
        h.frame(vec![Event::Paste("one\ntwo".into())], None);
        h.settle();
        assert_eq!(h.text, "one\n\ntwo\n");
    }

    #[test]
    fn image_titles_keep_entity_like_text() {
        let mut h = H::new("T ![p](test-img:40x30 \"&amp;copy; \\\"q\\\"\")\n");
        let title = |t: &str| {
            let doc = parse(t);
            match &doc.blocks[0].kind {
                BlockKind::Paragraph { inlines } => inlines.iter().find_map(|i| match i {
                    Inline::Image { title, .. } => Some(title.clone()),
                    _ => None,
                }),
                _ => None,
            }
        };
        let before = title(&h.text);
        assert_eq!(before.as_deref(), Some("&copy; \"q\""));
        h.click_block(0);
        h.key(Key::Home, Modifiers::NONE);
        h.type_text("X");
        assert_eq!(title(&h.text), before, "{:?}", h.text);
    }

    #[test]
    fn select_all_copy_keeps_trailing_spaces() {
        let mut h = H::new("Aa\n\n```\nabc  \n");
        h.click_block(0);
        h.key(Key::A, CTRL);
        h.key(Key::A, CTRL);
        h.frame(vec![Event::Copy], None);
        assert_eq!(h.bcopy.as_ref().map(|c| c.md.as_str()), Some("Aa\n\n```\nabc  \n"));
    }

    // ---- dev32: 3 回目のレビューの指摘の回帰テスト ----

    #[test]
    fn kept_footnotes_after_removing_lines_do_not_split_characters() {
        let src = "前\n\n- 甲\n\n[^a]: 注\n\n# 乙\n日本語\n";
        let mut h = H::new(src);
        h.click_block(1);
        h.key(Key::Home, Modifiers::NONE);
        for _ in 0..3 {
            h.key(Key::ArrowRight, Modifiers::SHIFT);
        }
        h.key(Key::Delete, Modifiers::NONE);
        let doc = parse(&h.text);
        assert!(doc.blocks.iter().any(|b| matches!(&b.kind, BlockKind::Footnote { label, .. } if label == "a")), "{:?}", h.text);
        assert!(h.text.contains("前") && h.text.contains("日本語") && !h.text.contains("甲"), "{:?}", h.text);
    }

    #[test]
    fn redo_after_reverting_an_empty_heading_restores_it() {
        let mut h = after_a("## ");
        h.key(Key::Z, CTRL);
        h.key(Key::Y, CTRL);
        assert_eq!(h.commits.last().map(|c| c.kind), Some(CommitKind::Redo));
        assert_eq!(h.text, "A\n");
        assert_eq!(h.info.and_then(|i| i.level), Some(2));
        h.type_text("T");
        assert_eq!(h.text, "A\n\n## T\n");
    }

    #[test]
    fn pasting_one_line_with_a_newline_over_a_heading_makes_a_paragraph() {
        let mut h = H::new("# Title\n\nBody\n");
        h.click_block(1);
        h.key(Key::A, CTRL);
        h.key(Key::A, CTRL);
        h.frame(vec![Event::Paste("one\n".into())], None);
        h.settle();
        assert_eq!(h.text, "one\n");
    }

    #[test]
    fn footnotes_shown_in_place_are_highlighted_and_removed_together() {
        let mut h = H::new("Aa\n\n> [^a]: n\n\nBb\n");
        h.click_block(0);
        h.key(Key::Home, Modifiers::NONE);
        for _ in 0..5 {
            h.key(Key::ArrowRight, Modifiers::SHIFT);
        }
        h.key(Key::Delete, Modifiers::NONE);
        assert!(!h.text.contains("[^a]"), "その場に表示した脚注は、選んだ範囲として消える: {:?}", h.text);
    }

    // ---- dev32: 4 回目のレビューの指摘の回帰テスト ----

    #[test]
    fn kept_footnotes_find_a_safe_place_between_indented_and_open_code() {
        let src = "    lead\n\nR[^a]\n\nAa\n\n[^a]: keep\n\nBb\n\n```\ntail\n";
        let mut h = H::new(src);
        // 「Aa」の段落 (上から 2 つ目の段落)
        h.click_block(2);
        h.key(Key::Home, Modifiers::NONE);
        for _ in 0..5 {
            h.key(Key::ArrowRight, Modifiers::SHIFT);
        }
        h.key(Key::Delete, Modifiers::NONE);
        let doc = parse(&h.text);
        assert!(doc.blocks.iter().any(|b| matches!(&b.kind, BlockKind::Footnote { label, .. } if label == "a")), "{:?}", h.text);
        assert!(doc.blocks.iter().any(|b| matches!(&b.kind, BlockKind::Code { text, .. } if text.trim_end() == "tail")), "{:?}", h.text);
        assert!(doc.blocks.iter().any(|b| matches!(&b.kind, BlockKind::Code { text, .. } if text.trim_end() == "lead")), "{:?}", h.text);
        assert!(!h.text.contains("Aa") && !h.text.contains("Bb"), "{:?}", h.text);
    }

    #[test]
    fn redo_of_a_reverted_conversion_is_dropped_after_new_edits() {
        let mut h = H::new("Hello\n");
        h.click_block(0);
        h.key(Key::Home, Modifiers::NONE);
        h.type_text("# ");
        h.key(Key::Z, CTRL);
        let reverted = h.text.clone();
        h.key(Key::End, Modifiers::NONE);
        h.type_text("X");
        h.key(Key::Backspace, Modifiers::NONE);
        assert_eq!(h.text, reverted);
        let n = h.commits.len();
        h.key(Key::Y, CTRL);
        assert_eq!(h.commits.len(), n, "新しい編集の後の Ctrl+Y では、変換をやり直さない");
        assert_eq!(h.undo.last(), Some(&UndoReq::Redo));
    }

    #[test]
    fn cut_and_paste_all_keeps_blank_lines_of_open_code() {
        let src = "Aa\n\n```\nabc\n\n\n";
        let mut h = H::new(src);
        h.click_block(0);
        h.key(Key::A, CTRL);
        h.key(Key::A, CTRL);
        h.frame(vec![Event::Cut], None);
        h.settle();
        assert_eq!(h.text, "");
        h.blocks_clip = h.bcopy.as_ref().map(|c| c.md.clone());
        h.frame(vec![Event::Paste("x".into())], None);
        h.settle();
        assert_eq!(h.text, src);
    }

    // ---- dev32: 5 回目のレビューの指摘の回帰テスト ----

    #[test]
    fn kept_footnotes_do_not_change_where_links_go() {
        let src = "[key]: /original\n\n[L][key] R[^a]\n\nAa\n\n[^a]: n\n\n    [key]: /other\n\nBb\n";
        let mut h = H::new(src);
        h.click_block(1);
        h.key(Key::Home, Modifiers::NONE);
        for _ in 0..5 {
            h.key(Key::ArrowRight, Modifiers::SHIFT);
        }
        h.key(Key::Delete, Modifiers::NONE);
        assert!(!h.text.contains("Aa") && !h.text.contains("Bb"), "{:?}", h.text);
        let doc = parse(&h.text);
        let link = doc.blocks.iter().find_map(|b| match &b.kind {
            BlockKind::Paragraph { inlines } => inlines.iter().find_map(|i| match i {
                Inline::Text { text, style } if text == "L" => style.link.clone(),
                _ => None,
            }),
            _ => None,
        });
        assert_eq!(link.as_deref(), Some("/original"), "{:?}", h.text);
        assert!(doc.blocks.iter().any(|b| matches!(&b.kind, BlockKind::Footnote { label, .. } if label == "a")), "{:?}", h.text);
    }

    #[test]
    fn open_tilde_code_ending_with_backticks_keeps_blank_lines_on_paste() {
        let src = "Aa\n\n~~~\nx\n```\n\n\n";
        let mut h = H::new(src);
        h.click_block(0);
        h.key(Key::A, CTRL);
        h.key(Key::A, CTRL);
        h.frame(vec![Event::Cut], None);
        h.settle();
        assert_eq!(h.text, "");
        h.blocks_clip = h.bcopy.as_ref().map(|c| c.md.clone());
        h.frame(vec![Event::Paste("x".into())], None);
        h.settle();
        assert_eq!(h.text, src);
    }

    // ---- dev32: 6 回目のレビューの指摘の回帰テスト ----

    fn first_link(text: &str, label: &str) -> Option<String> {
        parse(text).blocks.iter().find_map(|b| match &b.kind {
            BlockKind::Paragraph { inlines } => inlines.iter().find_map(|i| match i {
                Inline::Text { text, style } if text == label => style.link.as_deref().map(str::to_string),
                _ => None,
            }),
            _ => None,
        })
    }

    #[test]
    fn kept_footnotes_keep_their_definitions_in_the_original_order() {
        let src = "[L][key] R[^a]\n\nAa\n\n[^a]: n\n\n    [key]: /first\n\nBb\n\n[key]: /later\n\nEnd\n";
        assert_eq!(first_link(src, "L").as_deref(), Some("/first"));
        let mut h = H::new(src);
        h.click_block(1);
        h.key(Key::Home, Modifiers::NONE);
        for _ in 0..5 {
            h.key(Key::ArrowRight, Modifiers::SHIFT);
        }
        h.key(Key::Delete, Modifiers::NONE);
        assert!(!h.text.contains("Aa") && !h.text.contains("Bb"), "{:?}", h.text);
        assert_eq!(first_link(&h.text, "L").as_deref(), Some("/first"), "{:?}", h.text);
        // 先に書いた定義が本文にあるときも、行き先は変わらない
        let src = "[key]: /original\n\n[L][key] R[^a]\n\nAa\n\n[^a]: n\n\n    [key]: /other\n\nBb\n";
        let mut h = H::new(src);
        h.click_block(1);
        h.key(Key::Home, Modifiers::NONE);
        for _ in 0..5 {
            h.key(Key::ArrowRight, Modifiers::SHIFT);
        }
        h.key(Key::Delete, Modifiers::NONE);
        assert_eq!(first_link(&h.text, "L").as_deref(), Some("/original"), "{:?}", h.text);
    }

    #[test]
    fn review5_trim_nested_fences() {
        for (open, cont) in [("", ""), ("- ", "  "), ("> ", "> "), ("> - ", ">   ")] {
            for mark in ["~~~", "```"] {
                for suffix in ["", "  ", "\t", "　"] {
                    let md = format!("{open}{mark}\n{cont}abc\n{cont}{mark}{suffix}\n{cont}\n{cont}\n");
                    let closed = suffix.trim_matches(' ').is_empty();
                    let expected = if closed { md.trim_end_matches('\n') } else { &md };
                    assert_eq!(msel::trim_md(&md.replace('\n', "\r\n")), expected, "{md:?}");
                }
            }
        }
    }

    fn whole_document_roundtrip(src: &str, cut: bool) {
        let mut h = H::new(src);
        h.click_block(0);
        h.key(Key::A, CTRL);
        h.key(Key::A, CTRL);
        h.frame(vec![if cut { Event::Cut } else { Event::Copy }], None);
        h.settle();
        if cut {
            assert_eq!(h.text, "");
        }
        h.blocks_clip = Some(h.bcopy.as_ref().unwrap().md.clone());
        h.frame(vec![Event::Paste("x".into())], None);
        h.settle();
        assert_eq!(h.text, src, "cut={cut}");
    }

    #[test]
    fn review7_open_code_in_empty_slot() {
        for eol in ["\n", "\r\n"] {
            for dest in [0, 1, 3] {
                for n in [0, 1, 3] {
                    let md = format!("~~~\nabc{}", "\n".repeat(n));
                    let left = format!("First{eol}{eol}Before");
                    let src = format!("{left}{}", eol.repeat(dest));
                    let (new, _) = paste_at_slot(&src, left.len(), None, &md, None).unwrap();
                    assert_eq!(new, format!("{left}{eol}{eol}{}", md.replace('\n', eol)));
                    let src = format!("- First{eol}{eol}  Before{}", eol.repeat(dest));
                    let pos = src.trim_end().len();
                    let (new, _) = paste_at_slot(&src, pos, Some("  "), &md, None).unwrap();
                    assert_eq!(msel::open_code_body(&new), msel::open_code_body(&md));
                }
            }
        }
    }

    #[test]
    fn review7_paste_open_code_endings() {
        for eol in ["\n", "\r\n"] {
            for tail in ["~~~\nabc", "```rs\nabc\n```\t", "- ~~~\n  abc"] {
                for count in [3, 0, 1] {
                    let md = format!("Aa\n\n{tail}{}", "\n".repeat(count)).replace('\n', eol);
                    for dest in [0, 1, 2, 4] {
                        let mut h = H::new(&format!("Before{}", eol.repeat(dest)));
                        h.click_block(0);
                        h.key(Key::End, Modifiers::NONE);
                        h.blocks_clip = Some(md.clone());
                        h.frame(vec![Event::Paste("x".into())], None);
                        h.settle();
                        let nl = if dest == 0 { "\n" } else { eol };
                        assert_eq!(h.text, format!("Before{nl}{nl}{}", md.replace("\r\n", "\n").replace('\n', nl)));
                    }
                }
            }
        }
    }

    #[test]
    fn review6_paste_open_code_after_paragraph() {
        for eol in ["\n", "\r\n"] {
            let mut h = H::new(&format!("Before{eol}"));
            h.click_block(0);
            h.key(Key::End, Modifiers::NONE);
            let md = "Aa\n\n~~~\nabc\n\n\n".replace('\n', eol);
            h.blocks_clip = Some(md.clone());
            h.frame(vec![Event::Paste("x".into())], None);
            h.settle();
            assert_eq!(h.text, format!("Before{eol}{eol}{md}"));
        }
    }

    #[test]
    fn review6_copy_paste_selected_document() {
        whole_document_roundtrip("Aa\n\n~~~\nabc\n\n\n", false);
    }

    #[test]
    fn review6_cut_paste_endings() {
        for last in ["~~~\nabc", "~~~\nabc\n~~~\t", "```rs\nabc\n```　", "- ~~~\n  abc",
                     "> - ~~~\n>   abc\n>", "~~~\nabc\n~~~", "Bb  ", "# 見出し"] {
            for eol in ["\n", "\r\n"] {
                for n in [0, 1, 3] {
                    let src = format!("Aa\n\n{last}{}", "\n".repeat(n)).replace('\n', eol);
                    for cut in [true, false] {
                        whole_document_roundtrip(&src, cut);
                    }
                }
            }
        }
    }

    #[test]
    fn review5_paste_open_fence() {
        for suffix in ["\t", " \t ", "　", "\u{a0}"] {
            let src = format!("Aa\n\n~~~\nabc\n~~~{suffix}\n\n\n");
            let mut h = H::new(&src);
            h.click_block(0);
            h.key(Key::A, CTRL);
            h.key(Key::A, CTRL);
            h.frame(vec![Event::Cut], None);
            h.settle();
            h.blocks_clip = h.bcopy.as_ref().map(|c| c.md.clone());
            h.frame(vec![Event::Paste("x".into())], None);
            h.settle();
            assert_eq!(h.text, src);
        }
    }

    #[test]
    fn fences_indented_four_spaces_do_not_close_code() {
        let src = "Aa\n\n~~~\nx\n    ~~~\n\n\n";
        let mut h = H::new(src);
        h.click_block(0);
        h.key(Key::A, CTRL);
        h.key(Key::A, CTRL);
        h.frame(vec![Event::Cut], None);
        h.settle();
        h.blocks_clip = h.bcopy.as_ref().map(|c| c.md.clone());
        h.frame(vec![Event::Paste("x".into())], None);
        h.settle();
        assert_eq!(h.text, src);
    }

    // ---- dev32: 7 回目のレビューの指摘の回帰テスト (脚注は動かさず、その前後だけを消す) ----

    #[test]
    fn kept_footnotes_stay_in_place_before_link_definitions() {
        let src = "[L][key] R[^a]\n\nAa\n\n[^a]: n\n\n    [key]: /first\n\n# Bb\n[key]: /later\n\nEnd\n";
        assert_eq!(first_link(src, "L").as_deref(), Some("/first"));
        let mut h = H::new(src);
        h.click_block(1);
        h.key(Key::Home, Modifiers::NONE);
        for _ in 0..5 {
            h.key(Key::ArrowRight, Modifiers::SHIFT);
        }
        h.key(Key::Delete, Modifiers::NONE);
        assert!(!h.text.contains("Aa") && !h.text.contains("Bb"), "{:?}", h.text);
        assert_eq!(first_link(&h.text, "L").as_deref(), Some("/first"), "{:?}", h.text);
        assert!(parse(&h.text).blocks.iter().any(|b| matches!(&b.kind, BlockKind::Footnote { label, .. } if label == "a")), "{:?}", h.text);
        // 残りの文字は、前の段落は脚注の前・後ろの段落は脚注の後ろ
        let mut h = H::new("R[^a]\n\nAa\n\n[^a]: n\n\nBb\n");
        h.click_block(1);
        h.key(Key::Home, Modifiers::NONE);
        h.key(Key::ArrowRight, Modifiers::NONE);
        for _ in 0..3 {
            h.key(Key::ArrowRight, Modifiers::SHIFT);
        }
        h.frame(vec![Event::Text("X".into())], None);
        h.settle();
        assert_eq!(h.text, "R[^a]\n\nAX\n\n[^a]: n\n\nb\n");
    }

    #[test]
    fn open_code_in_a_list_keeps_blank_lines_on_paste() {
        let src = "Aa\n\n- ~~~\n  x\n\n\n";
        let mut h = H::new(src);
        h.click_block(0);
        h.key(Key::A, CTRL);
        h.key(Key::A, CTRL);
        h.frame(vec![Event::Cut], None);
        h.settle();
        h.blocks_clip = h.bcopy.as_ref().map(|c| c.md.clone());
        h.frame(vec![Event::Paste("x".into())], None);
        h.settle();
        assert_eq!(h.text, src);
    }

    // ---- dev32: 8 回目のレビューの指摘の回帰テスト ----

    /// 上から 2 つ目の段落の頭から `n` 文字を Shift+→ で選ぶ
    fn select_from_second(h: &mut H, n: usize) {
        h.click_block(1);
        h.key(Key::Home, Modifiers::NONE);
        for _ in 0..n {
            h.key(Key::ArrowRight, Modifiers::SHIFT);
        }
    }

    #[test]
    fn deleting_around_a_footnote_never_swallows_following_code() {
        let src = "R[^a]\n\nAa\n\n[^a]: note\n\nBb\n\n    KEEP\n";
        let mut h = H::new(src);
        select_from_second(&mut h, 5);
        h.key(Key::Delete, Modifiers::NONE);
        // 後ろのコードが脚注に取り込まれてしまうので、書き換えない
        assert_eq!(h.text, src);
    }

    #[test]
    fn hidden_link_definitions_in_a_selection_are_kept() {
        let src = "[L][key] R[^a]\n\nAa\n\n[key]: /keep\n\n[^a]: n\n\nBb\n";
        let mut h = H::new(src);
        select_from_second(&mut h, 5);
        h.key(Key::Delete, Modifiers::NONE);
        assert!(!h.text.contains("Aa") && !h.text.contains("Bb"), "{:?}", h.text);
        assert_eq!(first_link(&h.text, "L").as_deref(), Some("/keep"), "{:?}", h.text);
        // 脚注がなくても、間のリンクの定義は残す
        let src = "[L][key]\n\nAa\n\n[key]: /keep\n\nBb\n";
        let mut h = H::new(src);
        select_from_second(&mut h, 5);
        h.key(Key::Delete, Modifiers::NONE);
        assert_eq!(first_link(&h.text, "L").as_deref(), Some("/keep"), "{:?}", h.text);
    }

    #[test]
    fn typing_after_a_multi_line_paste_around_a_footnote_goes_after_it() {
        let mut h = H::new("R[^a]\n\nAa\n\n[^a]: n\n\nBb\n");
        h.click_block(1);
        h.key(Key::Home, Modifiers::NONE);
        h.key(Key::ArrowRight, Modifiers::NONE);
        for _ in 0..3 {
            h.key(Key::ArrowRight, Modifiers::SHIFT);
        }
        h.frame(vec![Event::Paste("X\nY".into())], None);
        h.settle();
        h.type_text("Z");
        assert!(h.text.contains("YZ"), "{:?}", h.text);
    }

    #[test]
    fn open_code_in_a_footnote_keeps_blank_lines_on_paste() {
        assert_eq!(msel::trim_md("R[^a]\n\n[^a]:\n    ~~~\n    x\n\n\n"), "R[^a]\n\n[^a]:\n    ~~~\n    x\n\n\n");
        assert_eq!(msel::trim_md("\nA\n\n"), "A");
    }

    // ---- dev32: 9 回目のレビューの指摘の回帰テスト ----

    #[test]
    fn deleting_a_nested_link_definition_used_outside_is_refused() {
        let src = "[L][key]\n\nAa\n\n> [key]: /keep\n\nBb\n";
        let mut h = H::new(src);
        select_from_second(&mut h, 5);
        h.key(Key::Delete, Modifiers::NONE);
        assert_eq!(h.text, src, "選択の外のリンクが切れるので書き換えない");
        assert!(h.info.is_none(), "選択はそのまま");
    }

    #[test]
    fn a_refused_cut_keeps_the_clipboard_and_the_selection() {
        let src = "R[^a]\n\nAa\n\n[^a]: note\n\nBb\n\n    KEEP\n";
        let mut h = H::new(src);
        select_from_second(&mut h, 5);
        h.frame(vec![Event::Cut], None);
        h.settle();
        assert_eq!(h.text, src);
        assert!(h.bcopy.is_none(), "切り取れなかったので、クリップボードは変えない");
        assert!(h.info.is_none(), "選択はそのまま");
    }

    #[test]
    fn copies_leave_out_hidden_link_definitions_that_stay() {
        let mut h = H::new("Aa\n\n[key]: /keep\n\nBb\n");
        h.click_block(0);
        h.key(Key::Home, Modifiers::NONE);
        for _ in 0..5 {
            h.key(Key::ArrowRight, Modifiers::SHIFT);
        }
        h.frame(vec![Event::Copy], None);
        assert_eq!(h.bcopy.as_ref().map(|c| c.md.as_str()), Some("Aa\n\nBb"));
    }

    #[test]
    fn block_shapes_compare_titles_but_not_positions() {
        let a = parse("> ![i](u \"src: 1\")\n");
        let b = parse("\n\n> ![i](u \"src: 2\")\n");
        let c = parse("\n\n> ![i](u \"src: 1\")\n");
        assert_ne!(msel::shape(&a.blocks[0].kind), msel::shape(&b.blocks[0].kind));
        assert_eq!(msel::shape(&a.blocks[0].kind), msel::shape(&c.blocks[0].kind));
    }

    // ---- dev32: 10 回目のレビューの指摘の回帰テスト ----

    #[test]
    fn deleting_in_a_quote_keeps_link_definitions_used_by_siblings() {
        let src = "> [L][key]\n>\n> Aa\n>\n> [key]: /keep\n>\n> Bb\n";
        let mut h = H::new(src);
        select_from_second(&mut h, 5);
        h.key(Key::Delete, Modifiers::NONE);
        assert_eq!(h.text, src, "リンクの定義が消えるので書き換えない");
    }

    #[test]
    fn copies_bring_the_link_definitions_they_use() {
        let mut h = H::new("Aa\n\n[M][key]\n\n[key]: /keep \"t\"\n\nBb\n");
        h.click_block(0);
        h.key(Key::Home, Modifiers::NONE);
        for _ in 0..6 {
            h.key(Key::ArrowRight, Modifiers::SHIFT);
        }
        h.frame(vec![Event::Copy], None);
        let md = h.bcopy.as_ref().map(|c| c.md.clone()).unwrap_or_default();
        assert_eq!(first_link(&md, "M").as_deref(), Some("/keep"), "{md:?}");
        assert!(md.contains("[M](/keep \"t\")") && !md.contains("[key]:"), "定義は持ち込まず、行き先を書いたリンクにする: {md:?}");
    }

    #[test]
    fn copies_keep_paragraphs_apart_around_left_out_footnotes() {
        let mut h = H::new("Aa\n[^a]: note\n\nBb\n");
        h.click_block(0);
        h.key(Key::Home, Modifiers::NONE);
        for _ in 0..5 {
            h.key(Key::ArrowRight, Modifiers::SHIFT);
        }
        h.frame(vec![Event::Copy], None);
        assert_eq!(h.bcopy.as_ref().map(|c| c.md.as_str()), Some("Aa\n\nBb"));
    }

    // ---- dev32: 11 回目のレビューの指摘の回帰テスト (コピーの参照リンクは行き先を書いたリンクにする) ----

    /// 上から 1 つ目の段落の頭から `n` 文字を Shift+→ で選んでコピーした Markdown
    fn copy_from_first(src: &str, n: usize) -> String {
        let mut h = H::new(src);
        h.click_block(0);
        h.key(Key::Home, Modifiers::NONE);
        for _ in 0..n {
            h.key(Key::ArrowRight, Modifiers::SHIFT);
        }
        h.frame(vec![Event::Copy], None);
        h.bcopy.as_ref().map(|c| c.md.clone()).unwrap_or_default()
    }

    #[test]
    fn pasting_copied_reference_links_keeps_both_documents_links() {
        let md = copy_from_first("Aa\n\n[M][k]\n\n[k]: /keep\n\nBb\n", 6);
        // 同じ名前の定義がある別の文書に貼る
        let dst = "[Old][k]\n\nXx\n\nYy\n\n[k]: /local\n";
        let mut h = H::new(dst);
        h.blocks_clip = Some(md.clone());
        select_from_second(&mut h, 5);
        h.frame(vec![Event::Paste("x".into())], None);
        h.settle();
        assert_eq!(first_link(&h.text, "Old").as_deref(), Some("/local"), "{:?}", h.text);
        assert_eq!(first_link(&h.text, "M").as_deref(), Some("/keep"), "{:?}", h.text);
    }

    #[test]
    fn copied_reference_links_keep_entities_and_unicode_labels() {
        let md = copy_from_first("Aa\n\n[M][k]\n\n[k]: </?v=&amp;amp;>\n\nBb\n", 6);
        assert_eq!(first_link(&md, "M").as_deref(), Some("/?v=&amp;"), "{md:?}");
        let md = copy_from_first("Aa\n\n[M][STRASSE]\n\n[Straße]: /keep\n\nBb\n", 6);
        assert_eq!(first_link(&md, "M").as_deref(), Some("/keep"), "{md:?}");
        // 参照の画像も、題ごと
        let md = copy_from_first("Aa\n\n![I][k]\n\n[k]: test-img:4x4 \"cap\"\n\nBb\n", 6);
        assert!(md.contains("![I](test-img:4x4 \"cap\")"), "{md:?}");
    }

    // ---- dev32: 12 回目のレビューの指摘の回帰テスト ----

    #[test]
    fn copied_reference_links_in_table_cells_escape_pipes() {
        let md = copy_from_first("Aa\n\n| h |\n|---|\n| [M][k] |\n\n[k]: </a|b> \"t|u\"\n\nBb\n", 6);
        let doc = parse(&md);
        let t = doc.blocks.iter().find_map(|b| match &b.kind {
            BlockKind::Table { aligns, rows, .. } => Some((aligns.len(), rows.clone())),
            _ => None,
        });
        let (cols, rows) = t.unwrap_or_else(|| panic!("{md:?}"));
        assert_eq!(cols, 1, "{md:?}");
        let link = rows[0][0].iter().find_map(|i| match i {
            Inline::Text { text, style } if text == "M" => Some((style.link.as_deref().map(str::to_string), style.link_title.as_deref().map(str::to_string))),
            _ => None,
        });
        assert_eq!(link, Some((Some("/a|b".to_string()), Some("t|u".to_string()))), "{md:?}");
    }

    #[test]
    fn copied_linked_reference_images_convert_both() {
        let md = copy_from_first("Aa\n\n[![I][img]][page]\n\n[img]: /i.png\n[page]: /p\n\nBb\n", 6);
        assert!(md.contains("[![I](/i.png)](/p)"), "{md:?}");
    }

    #[test]
    fn copied_reference_links_keep_escapes_in_their_text() {
        let md = copy_from_first("Aa\n\n[\\]][k] [x\\]y][]\n\n[k]: /go\n[x\\]y]: /z\n\nBb\n", 10);
        assert!(md.contains("[\\]](/go)"), "{md:?}");
        assert!(md.contains("[x\\]y](/z)"), "{md:?}");
        assert!(!md.contains("[]"), "{md:?}");
    }

    #[test]
    fn copied_reference_links_with_empty_or_backslash_dest() {
        let md = copy_from_first("Aa\n\n[M][k] [N][j]\n\n[k]: <> \"t\"\n[j]: /a\\\n\nBb\n", 6);
        assert_eq!(first_link(&md, "M").as_deref(), Some(""), "{md:?}");
        assert_eq!(first_link(&md, "N").as_deref(), Some("/a\\"), "{md:?}");
    }

    #[test]
    fn link_titles_survive_paragraph_edits_and_copies() {
        let src = "[a](/u \"t\") b\n\nCc\n";
        let mut h = H::new(src);
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        h.type_text("x");
        h.settle();
        assert!(h.text.contains("[a](/u \"t\")"), "{:?}", h.text);
        let md = copy_from_first("Aa\n\n[a](/u \"t\") b\n\nCc\n", 6);
        assert!(md.contains("[a](/u \"t\")"), "{md:?}");
    }

    // ---- dev32: 13 回目のレビューの指摘の回帰テスト ----

    #[test]
    fn copied_multiline_titles_keep_table_rows() {
        let md = copy_from_first("Aa\n\n| h | i |\n|---|---|\n| [M][k] | KEEP |\n\n[k]: /go \"first\nsecond\"\n\nBb\n", 6);
        let doc = parse(&md);
        let rows = doc.blocks.iter().find_map(|b| match &b.kind {
            BlockKind::Table { rows, .. } => Some(rows.clone()),
            _ => None,
        });
        let rows = rows.unwrap_or_else(|| panic!("{md:?}"));
        assert_eq!(rows.len(), 1, "{md:?}");
        let title = rows[0][0].iter().find_map(|i| match i {
            Inline::Text { text, style } if text == "M" => style.link_title.clone(),
            _ => None,
        });
        assert_eq!(title.as_deref(), Some("first\nsecond"), "{md:?}");
    }

    #[test]
    fn changing_a_link_url_keeps_its_title_and_only_that_link() {
        let mut r = crate::markdown::rich::RichText::from_inlines(&match &parse("[a](/u \"t1\")[b](/u \"t2\")\n").blocks[0].kind {
            BlockKind::Paragraph { inlines } => inlines.clone(),
            _ => unreachable!(),
        });
        assert_eq!(link_run_at(&r, 0), Some((0, 1)));
        r.set_link(0..1, Some("/v".into()));
        assert_eq!(r.style_at(0..1).link_title.as_deref(), Some("t1"));
        assert_eq!(r.style_at(1..2).link.as_deref(), Some("/u"));
    }

    #[test]
    fn deeply_nested_parentheses_in_copied_dest_stay_a_link() {
        let url = format!("/{}x{}", "(".repeat(40), ")".repeat(40));
        let src = format!("Aa\n\n[M][k]\n\n[k]: <{url}>\n\nBb\n");
        let md = copy_from_first(&src, 200);
        assert_eq!(first_link(&md, "M").as_deref(), Some(url.as_str()), "{md:?}");
    }

    // ---- dev32: 14 回目のレビューの指摘の回帰テスト ----

    #[test]
    fn copied_dest_with_newline_keeps_table_rows() {
        let md = copy_from_first("Aa\n\n| h | i |\n|---|---|\n| [M][k] | KEEP |\n\n[k]: </x&#10;y>\n\nBb\n", 6);
        let rows = parse(&md).blocks.iter().find_map(|b| match &b.kind {
            BlockKind::Table { rows, .. } => Some(rows.clone()),
            _ => None,
        });
        let rows = rows.unwrap_or_else(|| panic!("{md:?}"));
        assert_eq!(rows.len(), 1, "{md:?}");
        let link = rows[0][0].iter().find_map(|i| match i {
            Inline::Text { text, style } if text == "M" => style.link.clone(),
            _ => None,
        });
        assert_eq!(link.as_deref(), Some("/x\ny"), "{md:?}");
    }

    #[test]
    fn deeply_nested_reference_images_are_copied() {
        let n = 64;
        let mut body = "I".to_string();
        for _ in 0..n {
            body = format!("![{body}][k]");
        }
        let src = format!("Aa\n\n{body}\n\n[k]: /i\n\nBb\n");
        let md = copy_from_first(&src, 200);
        assert!(!md.contains("][k]"), "{md:?}");
        assert!(md.contains("![I](/i)"), "{md:?}");
        assert_eq!(md.matches("](/i)").count(), n, "{md:?}");
    }

    // ---- dev32: 15 回目のレビューの指摘の回帰テスト ----

    #[test]
    fn copied_dest_with_backslash_before_newline_is_kept() {
        for nl in ["&#10;", "&#13;"] {
            let src = format!("Aa\n\n[M][k]\n\n[k]: </x&#92;{nl}y>\n\nBb\n");
            let want = first_link(&src, "M");
            assert!(want.is_some());
            let md = copy_from_first(&src, 6);
            assert_eq!(first_link(&md, "M"), want, "{md:?}");
        }
    }

    // ---- dev32: 16 回目のレビューの指摘の回帰テスト ----

    #[test]
    fn unlinking_plain_text_changes_nothing() {
        let mut r = crate::markdown::rich::RichText::from_inlines(&match &parse("ab [M](<> \"c\")\n").blocks[0].kind {
            BlockKind::Paragraph { inlines } => inlines.clone(),
            _ => unreachable!(),
        });
        assert!(!r.set_link(0..2, None));
        // 行き先が空のリンクは外せる
        assert!(r.set_link(3..4, None));
        assert_eq!(r.style_at(3..4).link, None);
        assert_eq!(r.style_at(3..4).link_title, None);
    }

    // ---- プレビューの検索 (段 1) ----

    /// 編集できる表でも、検索していないとき、見えていないセルの文字の位置は計算しない
    #[test]
    fn editable_table_skips_offscreen_cells_unless_finding() {
        let mut src = String::from("| h |\n|---|\n");
        for i in 0..200 {
            src.push_str(&format!("| c{i} |\n"));
        }
        let mut h = H::new(&src);
        h.settle();
        TABLE_POS_CALLS.with(|c| c.set(0));
        h.frame(vec![], None);
        let n = TABLE_POS_CALLS.with(|c| c.get());
        assert!(n < 60, "見えているセルだけ: {n}");
        h.find = find_of("c", false);
        h.settle();
        TABLE_POS_CALLS.with(|c| c.set(0));
        h.frame(vec![], None);
        assert!(TABLE_POS_CALLS.with(|c| c.get()) >= 201, "検索中は全セル");
        assert_eq!(h.hits.len(), 200);
        // セルをクリックして編集に入れる (操作が壊れていない)
        h.find = None;
        h.settle();
        let y = h.top + 12.0 + 40.0;
        h.frame(h.ptr(30.0, y, None), None);
        h.frame(h.ptr(30.0, y, Some(true)), None);
        h.frame(h.ptr(30.0, y, Some(false)), None);
        h.settle();
        assert!(h.info.is_some(), "セルをクリックして編集に入れる");
    }

    fn find_of(q: &str, cs: bool) -> Option<PreviewFind> {
        Some(PreviewFind { query: q.into(), case_sensitive: cs, current: None, scroll_to_current: false, paint: true, only_current: false })
    }

    const FIND_DOC: &str = "# 見出し abc\n\nAlpha abc Abc\n\n| h | abc |\n|---|---|\n| abc | x |\n\n```\nabc code\n```\n";

    /// 段落・見出し・表のセル・コードブロックの一致が、上から順に出る。大文字小文字の区別に従う
    #[test]
    fn find_hits_in_all_kinds_in_order() {
        let mut h = H::new(FIND_DOC);
        h.find = find_of("abc", false);
        h.settle();
        assert_eq!(h.hits.len(), 6, "{:?}", h.hits);
        let tops: Vec<f32> = h.hits.iter().map(|x| x.top).collect();
        assert!(tops.windows(2).all(|w| w[0] <= w[1]), "上から順: {tops:?}");
        assert!(h.hits.iter().all(|x| x.bottom > x.top));
        // 見出し・段落 (2 件)・表 (2 件)・コード
        let starts: Vec<usize> = h.hits.iter().map(|x| x.key.start).collect();
        assert_eq!(starts[0], 0);
        assert_eq!(starts[1], starts[2]);
        assert_eq!(h.hits[1].range, 6..9);
        assert_eq!(h.hits[2].range, 10..13);
        h.find = find_of("abc", true);
        h.settle();
        assert_eq!(h.hits.len(), 5, "大文字小文字を区別: {:?}", h.hits);
        h.find = None;
        h.settle();
        assert!(h.hits.is_empty(), "検索しないときは何も記録しない");
        h.find = find_of("", false);
        h.settle();
        assert!(h.hits.is_empty());
    }

    /// 数式の場所取りの文字・画像の代わりの文字には一致しない
    #[test]
    fn rich_segments_keep_unicode_and_atom_boundaries() {
        let mut r = RichText { text: format!("あい{ATOM_CHAR}{ATOM_CHAR}うえ"), ..Default::default() };
        r.runs.push(rich::Run { range: 1..5, style: RichStyle { strong: true, ..Default::default() } });
        let v: Vec<_> = rich_segments(&r).map(|(t, s)| (t, s.is_some_and(|s| s.strong))).collect();
        assert_eq!(v, [("あ", false), ("い", true), ("\u{fffc}", true), ("\u{fffc}", true), ("う", true), ("え", false)]);
        let plain = RichText { text: "あ".repeat(1000), ..Default::default() };
        assert_eq!(rich_segments(&plain).count(), 1);
    }

    #[test]
    fn separated_link_spans_share_the_destination() {
        let mut acc = JobAcc::default();
        let url: Arc<str> = "/long".repeat(100).into();
        for _ in 0..8 {
            acc.add("字", TextFormat::default(), Some(&url), &[]);
            acc.add(" ", TextFormat::default(), None, &[]);
        }
        assert_eq!(acc.links.len(), 8);
        assert!(acc.links.iter().all(|l| Arc::ptr_eq(&url, &l.url)));
    }

    #[test]
    fn find_skips_math_placeholders() {
        let mut h = H::new("$i$ x i\n\n![a](none.png) i\n");
        h.find = find_of("i", false);
        h.settle();
        assert_eq!(h.hits.len(), 2, "{:?}", h.hits);
        assert!(h.hits[0].range.start >= 2, "数式の場所取りの後ろ: {:?}", h.hits[0]);
    }

    /// 編集中の段落でも一致が出る。今の一致は引き直せる
    #[test]
    fn find_hits_in_active_paragraph_and_cell() {
        let mut h = H::new(FIND_DOC);
        h.find = find_of("abc", false);
        h.settle();
        let before = h.hits.clone();
        // 段落を編集中にする
        h.click_block(1);
        assert_eq!(h.hits.len(), before.len());
        assert_eq!(h.hits, before.iter().cloned().map(|mut x| {
            x.top = h.hits.iter().find(|y| y.key == x.key && y.pos == x.pos).unwrap().top;
            x.bottom = h.hits.iter().find(|y| y.key == x.key && y.pos == x.pos).unwrap().bottom;
            x
        }).collect::<Vec<_>>());
        // 表のセルを編集中にする
        h.click_block(2);
        assert_eq!(h.hits.len(), before.len(), "{:?}", h.hits);
    }

    /// 編集中の段落で選んだ一致は、上から重ねて描かない (選択の色が見える)。変換中は下の背景も塗らない
    #[test]
    fn find_skips_selection_in_active_paragraph() {
        let mut h = H::new("Alpha abc abc\n");
        h.find = find_of("abc", false);
        h.settle();
        h.click_block(0);
        h.caret_at(6);
        for _ in 0..3 {
            h.key(Key::ArrowRight, Modifiers::SHIFT);
        }
        let count = |h: &mut H| {
            super::super::FIND_UNDER_OVER.with(|c| c.set((0, 0)));
            h.frame(vec![], None);
            super::super::FIND_UNDER_OVER.with(|c| c.get())
        };
        assert_eq!(count(&mut h), (6, 3), "選んだ 3 文字は重ねない");
        h.composing = true;
        assert_eq!(count(&mut h), (3, 3), "変換中は下の背景も塗らない");
        h.composing = false;
        h.key(Key::ArrowRight, Modifiers::NONE);
        assert_eq!(count(&mut h), (6, 6), "選択を外せば元どおり");
    }

    /// 複数の段落の選択の所も、検索の強調を塗らない
    #[test]
    fn find_skips_multi_paragraph_selection() {
        let mut h = H::new("x abc\n\nabc y\n");
        h.find = find_of("abc", false);
        h.settle();
        h.click_block(0);
        h.key(Key::End, Modifiers::NONE);
        // 1 つ目の段落の終わりから、2 つ目の段落の「abc」まで
        for _ in 0..4 {
            h.key(Key::ArrowRight, Modifiers::SHIFT);
        }
        assert!(h.info.is_none(), "複数の段落を選んでいる");
        super::super::FIND_UNDER_OVER.with(|c| c.set((0, 0)));
        h.frame(vec![], None);
        // 1 つ目の段落の「abc」は塗り、選んだ 2 つ目の段落の「abc」は塗らない
        assert_eq!(super::super::FIND_UNDER_OVER.with(|c| c.get()), (3, 3));
    }

    /// 今の一致にスクロールする
    #[test]
    fn find_scrolls_to_current_hit() {
        let mut src = String::new();
        for i in 0..60 {
            src.push_str(&format!("行 {i}\n\n"));
        }
        src.push_str("末尾 needle\n");
        let mut h = H::new(&src);
        h.find = find_of("needle", false);
        h.settle();
        assert_eq!(h.hits.len(), 1);
        let hit = h.hits[0].clone();
        h.find = Some(PreviewFind { current: Some((hit.key, hit.pos.clone())), scroll_to_current: true, ..h.find.clone().unwrap() });
        let out = h.frame(vec![], None);
        h.settle();
        assert!(out.scroll_y > 0.0 || h.frame(vec![], None).scroll_y > 0.0);
    }

    fn table_cell_texts(text: &str) -> Vec<Vec<String>> {
        let doc = parse(text);
        let t = doc.blocks.iter().find(|b| matches!(b.kind, BlockKind::Table { .. })).expect("table");
        let BlockKind::Table { cells, .. } = &t.kind else { unreachable!() };
        cells.iter().map(|r| r.iter().map(|c| text[c.src.clone()].to_string()).collect()).collect()
    }

    /// 列の足りない行 (`| りんご |`) の書いていないセルへ入力しても、次の行には書かない
    #[test]
    fn regression_tab_across_two_omitted_cells() {
        let mut h = H::new("| 名前 | 数量 | 単価 |\n|---|---|---|\n| りんご |\n| みかん | 20 | 100 |\n");
        h.click_block(0);
        h.key(Key::Tab, Modifiers::NONE);
        h.key(Key::Tab, Modifiers::NONE);
        h.type_text("150");
        assert_eq!(table_cell_texts(&h.text)[1], ["りんご", "", "150"]);
    }

    #[test]
    fn regression_click_second_omitted_cell() {
        let mut h = H::new(&TABLE3.replace("| 1 | 2 | 3 |", "| 1 |"));
        h.click_at(110.0, h.table_row_y(1));
        h.type_text("150");
        assert_eq!(table_cell_texts(&h.text)[1], ["1", "", "150"]);
    }

    #[test]
    fn regression_empty_parent_preserves_children_and_notifies() {
        let src = "- 親項目\n  - 子項目\n- 次の項目\n";
        let mut h = H::new(src);
        h.click_at(70.0, h.top + h.blocks[0].1 + 10.0);
        h.caret_at(0);
        h.key(Key::End, SHIFT);
        let out = h.key(Key::Backspace, Modifiers::NONE);
        assert!(out.notice.is_some());
        assert_eq!(h.text, src);
        let st = h.ctx.data(|d| d.get_temp::<Option<Active>>(egui::Id::new("t").with("md_edit_state"))).flatten().unwrap();
        assert_eq!(st.buf, "親項目");
    }

    #[test]
    fn typing_into_an_omitted_cell_stays_in_its_row() {
        let src = "| 名前 | 数量 |\n| --- | --- |\n| りんご |\n| みかん | 20 |\n";
        let mut h = H::new(src);
        h.click_block(0);
        // 表の中ほどをクリックすると、本文の最初の行のセル。その右の (書いていない) セルへ
        h.key(Key::Tab, Modifiers::NONE);
        h.type_text("10");
        assert_eq!(h.text, "| 名前 | 数量 |\n| --- | --- |\n| りんご | 10 |\n| みかん | 20 |\n");
        assert_eq!(table_cell_texts(&h.text)[2], vec!["みかん", "20"]);
        // 列がいくつも足りない行: 左の書いていないセルから順に書ける
        let src = "| a | b | c |\n|---|---|---|\n| x |\n| y | 2 | 3 |\n";
        let mut h = H::new(src);
        // 短い英字の表では click_block の位置は 2 列目。先頭の x を選んでから移動する。
        h.click_at(45.0, h.top + (h.blocks[0].1 + h.blocks[0].2) / 2.0);
        h.key(Key::Tab, Modifiers::NONE);
        h.type_text("B");
        assert_eq!(table_cell_texts(&h.text), vec![vec!["a", "b", "c"], vec!["x", "B", ""], vec!["y", "2", "3"]], "{}", h.text);
        h.key(Key::Tab, Modifiers::NONE);
        h.type_text("C");
        assert_eq!(table_cell_texts(&h.text), vec![vec!["a", "b", "c"], vec!["x", "B", "C"], vec!["y", "2", "3"]], "{}", h.text);
    }

    /// 外側の縦線のない表の最初のセルを空にしても、後ろのセルは左へずれない
    #[test]
    fn emptying_the_first_cell_of_a_pipeless_table_keeps_columns() {
        let src = "名前 | 数量 | 単価\n--- | --- | ---\nりんご | 10 | 100\nみかん | 20 | 200\n";
        let mut h = H::new(src);
        h.click_block(0);
        h.key(Key::Home, Modifiers::NONE);
        h.key(Key::Delete, Modifiers::NONE);
        h.key(Key::Delete, Modifiers::NONE);
        h.key(Key::Delete, Modifiers::NONE);
        h.key(Key::Delete, Modifiers::NONE);
        assert_eq!(table_cell_texts(&h.text), vec![vec!["名前", "数量", "単価"], vec!["", "10", "100"], vec!["みかん", "20", "200"]], "{}", h.text);
    }

    /// 段落が `$$...$$` だけになる編集は、表示数式への正常な変換として書き戻す
    #[test]
    fn paragraph_becoming_display_math_is_written() {
        let mut h = H::new("計算式 $$x^2$$\n");
        h.click_block(0);
        h.caret_at(0);
        for _ in 0..4 {
            h.key(Key::Delete, Modifiers::NONE);
        }
        assert_eq!(h.text, "$$x^2$$\n");
        assert!(matches!(parse(&h.text).blocks[0].kind, BlockKind::Math { .. }));
    }

    /// 書き戻しを断ったとき、編集欄は編集前の文字と選択に戻り、理由を知らせ、取り消しの履歴には入らない
    #[test]
    fn rejected_write_restores_the_editor_and_selection() {
        let mut h = H::new("abc def\n\nzzz\n");
        h.click_block(0);
        h.caret_at(0);
        for _ in 0..3 {
            h.key(Key::ArrowRight, SHIFT);
        }
        let before = h.commits.len();
        REJECT_NEXT_SYNC.with(|c| c.set(true));
        let out = h.frame(vec![Event::Text("X".into())], None);
        assert!(out.notice.is_some(), "理由を知らせる");
        h.settle();
        assert_eq!(h.text, "abc def\n\nzzz\n");
        assert_eq!(h.commits.len(), before, "取り消しの履歴に入らない");
        let st = h.ctx.data(|d| d.get_temp::<Option<Active>>(egui::Id::new("t").with("md_edit_state"))).flatten().unwrap();
        assert_eq!(st.rich.text, "abc def", "編集欄は編集前の文字");
        assert_eq!(st.buf, "abc def");
        // 選択 (先頭の 3 文字) が戻る
        let te = TextEditState::load(&h.ctx, egui::Id::new("t").with("md_edit_te")).and_then(|s| s.cursor.char_range());
        assert!(te.is_some_and(|r| r.sorted().map(|c| c.index) == [0, 3]), "{te:?}");
        // その後の入力は通る
        h.type_text("Y");
        assert!(h.text.starts_with("Ydef") || h.text.starts_with("Y def"), "{:?}", h.text);
    }

    /// 数式だけのリンクがある段落を編集しても、リンクの行き先は消えない
    #[test]
    fn editing_a_paragraph_keeps_a_math_only_link() {
        let mut h = H::new("説明は [$E=mc^2$](https://example.com) を参照してください。\n");
        h.click_block(0);
        h.caret_at(2);
        h.key(Key::Backspace, Modifiers::NONE);
        h.key(Key::Backspace, Modifiers::NONE);
        h.type_text("詳細");
        assert_eq!(h.text, "詳細は [$E=mc^2$](https://example.com) を参照してください。\n");
    }

    /// 英数字と日本語が混ざる項目で Enter を押しても落ちない
    #[test]
    fn enter_in_a_list_item_with_ascii_then_japanese_does_not_panic() {
        for body in ["A項目", "1件目", "AI関連"] {
            let mut h = H::new(&format!("- {body}\n- 次\n"));
            h.click_block(0);
            h.key(Key::End, Modifiers::NONE);
            h.key(Key::Enter, Modifiers::NONE);
            h.type_text("x");
            assert!(h.text.starts_with(&format!("- {body}\n- x\n")), "{:?}", h.text);
        }
    }

    /// 見出しの中の強制改行は、空白になる (バックスラッシュを残さない)
    #[test]
    fn shift_enter_in_a_heading_becomes_a_space() {
        let mut h = H::new("## 前半後半\n");
        h.click_block(0);
        h.caret_at(2);
        h.key(Key::Enter, SHIFT);
        assert_eq!(h.text, "## 前半 後半\n");
        let st = h.ctx.data(|d| d.get_temp::<Option<Active>>(egui::Id::new("t").with("md_edit_state"))).flatten().unwrap();
        assert_eq!(st.rich.text, "前半 後半");
        assert_eq!(st.buf, "前半 後半");
        let mut r = RichText::plain("前半\n後半");
        r.runs = rich::build_runs(&vec![rich::RichStyle::default(); 5]);
        assert_eq!(body_of(Some(2), &r, &Conventions::default()), "## 前半 後半");
        assert_eq!(body_of(None, &r, &Conventions::default()), "前半\\\n後半");
    }

    #[test]
    fn shape_changes_allowed_only_for_paragraph_to_math() {
        assert!(shape_change_ok(b"pp", b"pp"));
        assert!(shape_change_ok(b"pp", b"pm"));
        assert!(!shape_change_ok(b"pp", b"pt"));
        assert!(!shape_change_ok(b"pp", b"ppp"));
        assert!(!shape_change_ok(b"pp", b"mm"));
        assert!(!shape_change_ok(b"mp", b"pp"));
    }
}
