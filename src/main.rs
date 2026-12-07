// リリースビルドではコンソールウィンドウを表示しない
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod dataclasys;
mod encoding;
mod fileio;
mod ime;
mod markdown;
mod math;
#[cfg(windows)]
mod instance;
mod recovery;
mod search;
mod settings;
mod tabdrag;

use eframe::egui;
use egui::text::{CCursor, CCursorRange};
use egui::widgets::text_edit::TextEditState;
use egui::{Key, KeyboardShortcut, Modifiers, ViewportCommand};
use encoding::{Enc, Eol};
use fileio::Fingerprint;
use markdown::{view, MdDoc, ViewMode};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

const APP_NAME: &str = "RsEditor";

/// タブを切り離したウィンドウを、OS の移動ループ (`Sys::start_move_loop`) でカーソルに
/// 付けるか。false なら、毎フレーム `Sys::set_window_pos` で動かすだけにする
const USE_NATIVE_MOVE_LOOP: bool = true;
/// Cargo.toml の version (例: "1.0.0")
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
/// ウィンドウの最小の大きさ (点)。普通の桁数で、下の状態表示の右側
/// (行・列・文字数・改行・文字コード・版) が収まり、左側のメッセージにも少し残る幅にする
const MIN_WINDOW_W: f32 = 560.0;
const MIN_WINDOW_H: f32 = 300.0;

/// 行番号の欄の右側の余白 (px)
const GUTTER_PAD: f32 = 12.0;

/// 検索一致の背景色 (通常の一致, 現在の一致)。半透明なので文字色の上でも読める
fn match_colors(dark: bool) -> (egui::Color32, egui::Color32) {
    let current = egui::Color32::from_rgba_unmultiplied(255, 140, 0, 200);
    if dark {
        (
            egui::Color32::from_rgba_unmultiplied(200, 170, 0, 70),
            current,
        )
    } else {
        (
            egui::Color32::from_rgba_unmultiplied(255, 230, 0, 120),
            current,
        )
    }
}

/// これより大きい文書は、保存内容との完全な比較 (ハッシュ) をしない (入力のたびに全文を走査して
/// 重くならないように)。その場合は、編集したら変更あり (dirty) のままにする
const EXACT_DIRTY_LIMIT: usize = 20 * 1024 * 1024;

/// 保存 (または読み込み) した時点の内容の要約。元の内容に戻したとき (Undo など) に
/// 「変更あり」を解除するために使う
#[derive(Clone, PartialEq)]
struct Snapshot {
    len: usize,
    hash: u64,
    enc: Enc,
    eol: Eol,
    /// ハッシュを取ったか (大きな文書では取らない)
    exact: bool,
}

fn hash_text(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

impl Snapshot {
    fn of(text: &str, enc: Enc, eol: Eol) -> Self {
        let exact = text.len() <= EXACT_DIRTY_LIMIT;
        Snapshot {
            len: text.len(),
            hash: if exact { hash_text(text) } else { 0 },
            enc,
            eol,
            exact,
        }
    }
}

/// 文書の版ごとに数え直す値のキャッシュ
struct DocStats {
    rev: u64,
    chars: usize,
    lines: usize,
}

/// galley の各表示行が属する論理行の番号 (1 始まり)。行番号を、見えている行からだけ描くために使う。
///
/// galley そのものは持たない (egui が文字の描画用の画像 (フォントアトラス) を作り直したときに、
/// 古い galley を使い回すと文字が崩れるため。galley は毎フレーム egui の
/// キャッシュ (`Fonts::layout_job`) から受け取る)。どの galley の結果かを `Weak` で覚え、
/// 同じ galley のときだけ使い回す (Weak は確保領域を生かすので、ポインタの再利用で
/// 別の galley と取り違えることはない)
struct RowLines {
    galley: Weak<egui::Galley>,
    lines: Vec<u32>,
}

/// 各表示行の論理行番号。`ends_with_newline` は各表示行が改行で終わるか
fn row_line_numbers(ends_with_newline: impl Iterator<Item = bool>) -> Vec<u32> {
    let mut line = 1u32;
    ends_with_newline
        .map(|nl| {
            let n = line;
            if nl {
                line += 1;
            }
            n
        })
        .collect()
}

/// 画面の上端 `top` より下にかかる最初の表示行の番号 (二分探索)。
/// `galley_pos_y` は galley の左上の画面上の y 座標
fn first_visible_row(galley: &egui::Galley, galley_pos_y: f32, top: f32) -> usize {
    galley
        .rows
        .partition_point(|r| galley_pos_y + r.rect.max.y < top)
}

/// 検索結果のキャッシュ。検索語・検索条件・文書の版が変わったときだけ作り直す。
/// 一致は先頭から `search::MAX_STORED_MATCHES` 件までしか覚えない (表示の強調と件数表示用)
struct FindCache {
    rev: u64,
    query: String,
    case_sensitive: bool,
    /// 一致箇所 (文字位置の範囲)
    matches: Vec<(usize, usize)>,
    /// 一致箇所 (バイト位置の範囲)。表示の強調に使う
    byte_ranges: Vec<(usize, usize)>,
    /// 上限を超える一致が、まだ後ろにあるか
    capped: bool,
}

/// このフレームの、検索の現在位置 (件数の表示と、現在の一致の強調で共有する。
/// 選択範囲から 1 フレームに 1 回だけ求める)
#[derive(Clone, Copy, Default)]
struct FindPos {
    /// 選択がちょうど一致箇所と同じとき、その一致の番号
    exact: Option<usize>,
    /// 選択の後ろの次の一致 (選択が一致箇所そのものならその番号)
    current: Option<usize>,
}

/// 1つのタブ (= 1つの文書)
struct Doc {
    id: u64,
    path: Option<PathBuf>,
    untitled_no: usize,
    text: String,
    enc: Enc,
    eol: Eol,
    dirty: bool,
    /// 読み込み時にデコードできないバイトがあった (U+FFFD に置き換わっている) か。
    /// そのまま上書き保存すると、元の不正なバイトが失われる
    lossy_load: bool,
    /// 保存・読み込みした時点の内容。`dirty` の判定に使う
    saved: Snapshot,
    /// 保存・読み込みした時点のファイルの指紋。外部での変更の検出に使う
    fingerprint: Option<Fingerprint>,
    /// ディスク上にあると最後に知っていた内容 (平文のバイト列。DataClasys で復号して開いた
    /// ファイルは復号後) の要約。保存のときに、ディスクの変更が暗号化し直されただけかの判定に使う
    plain_digest: Option<u64>,
    /// DataClasys で復号して開いた文書か。文字コードを指定して開き直すときに、
    /// 復号してから指定の文字コードを適用するために覚える
    decrypted: bool,
    /// 保存した直後に、保存先が書いた内容と一致するか確かめられなかった
    /// (`fileio::Written::Unverified`)。指紋が当てにならないので、次の保存の前に確認する
    disk_unverified: bool,
    cursor_idx: usize,
    line_col: (usize, usize),
    /// 文字列を変更するたびに増やす版番号 (各種キャッシュの判定に使う)
    rev: u64,
    /// 変更の世代。本文の編集のほか、保存・保存先の変更・文字コード/改行コード/BOM の変更でも
    /// 増える。バックグラウンドの読み込みの結果を取り込んでよいか (読み込み中に文書が
    /// 変わっていないか) の判定に使う
    generation: u64,
    /// 読み込み時に改行コードが混在していて、まだ保存して統一していないか
    mixed_eol: bool,
    find_cache: Option<FindCache>,
    stats: Option<DocStats>,
    row_lines: Option<RowLines>,
    /// Markdown のタブの表示モード (Markdown でないタブでは使わず、常にソース)。
    /// 文書が持つので、タブを別のウィンドウへ移しても保たれる
    view_mode: ViewMode,
    /// Markdown の解析結果。`rev` が変わったときだけ解析し直す (`md_refresh`)
    md: Option<MdCache>,
    /// 最後に本文を入力で編集した時刻 (egui の time)。プレビューの解析を、入力が止まるまで待たせる
    last_edit_at: Option<f64>,
}

/// Markdown の解析結果のキャッシュ (`rev` はその解析の元にした本文の版)
struct MdCache {
    rev: u64,
    doc: MdDoc,
}

/// 入力が止まってから、プレビューを解析し直すまでの待ち (秒)
const MD_DEBOUNCE_SECS: f64 = 0.2;

/// プレビューの解析をやり直すか。キャッシュが無ければ (最初の表示) すぐ解析し、
/// 版が違うときは、最後の入力から `MD_DEBOUNCE_SECS` 以上たっているときだけ解析する
fn should_reparse(cache_rev: Option<u64>, rev: u64, idle_secs: f64) -> bool {
    match cache_rev {
        None => true,
        Some(r) => r != rev && idle_secs >= MD_DEBOUNCE_SECS,
    }
}

/// 文書の保存先に合わせた表示モード。Markdown なら `chosen` (最後に選んだモード)、そうでなければソース
fn view_mode_for_path(path: Option<&Path>, chosen: ViewMode) -> ViewMode {
    if markdown::is_markdown(path) {
        chosen
    } else {
        ViewMode::Source
    }
}

impl Doc {
    /// 空の文書
    fn blank(id: u64, untitled_no: usize) -> Self {
        Doc {
            id,
            path: None,
            untitled_no,
            text: String::new(),
            enc: Enc::Utf8,
            eol: Eol::CrLf,
            dirty: false,
            lossy_load: false,
            saved: Snapshot::of("", Enc::Utf8, Eol::CrLf),
            fingerprint: None,
            plain_digest: None,
            decrypted: false,
            disk_unverified: false,
            cursor_idx: 0,
            line_col: (1, 1),
            rev: 0,
            generation: 0,
            mixed_eol: false,
            find_cache: None,
            stats: None,
            row_lines: None,
            view_mode: ViewMode::Source,
            md: None,
            last_edit_at: None,
        }
    }

    /// 読み込んだ内容から文書を作る
    /// `md_view` は、最後に選んだ Markdown の表示モード (Markdown のファイルのときだけ使う)
    fn from_loaded(id: u64, path: PathBuf, l: fileio::Loaded, md_view: ViewMode) -> Self {
        let mut d = Doc::blank(id, 0);
        d.view_mode = view_mode_for_path(Some(&path), md_view);
        d.path = Some(path);
        d.enc = l.enc;
        d.eol = l.eol;
        d.text = l.text;
        d.lossy_load = l.lossy;
        d.mixed_eol = l.mixed_eol;
        d.fingerprint = l.fingerprint;
        d.plain_digest = Some(l.plain_digest);
        d.decrypted = l.decrypted;
        d.mark_saved();
        d
    }

    /// Markdown のタブで、プレビューを出す (分割・プレビュー) か
    fn shows_preview(&self) -> bool {
        markdown::is_markdown(self.path.as_deref()) && self.view_mode != ViewMode::Source
    }

    /// Markdown のタブで、ソースの編集欄を出す (ソース・分割。Markdown でなければ常に出す) か
    fn shows_source(&self) -> bool {
        !markdown::is_markdown(self.path.as_deref()) || self.view_mode != ViewMode::Preview
    }

    /// プレビューの解析結果を、必要なら作り直す。`now` は egui の time。
    /// 入力の途中 (版が違うが入力が止まっていない) は古いまま返し、あと何秒待つかを返す
    fn md_refresh(&mut self, now: f64) -> Option<f64> {
        let idle = self.last_edit_at.map_or(f64::INFINITY, |t| now - t);
        let cache_rev = self.md.as_ref().map(|c| c.rev);
        if should_reparse(cache_rev, self.rev, idle) {
            self.md = Some(MdCache {
                rev: self.rev,
                doc: markdown::parse(&self.text),
            });
            None
        } else if cache_rev != Some(self.rev) {
            Some((MD_DEBOUNCE_SECS - idle).max(0.0))
        } else {
            None
        }
    }

    /// 本文を変更したとき (版と世代を進める)
    fn edited(&mut self) {
        self.rev += 1;
        self.generation += 1;
    }

    /// 本文以外 (保存・保存先・文字コード・改行コード) を変更したとき (世代だけ進める)
    fn meta_changed(&mut self) {
        self.generation += 1;
    }

    fn title(&self) -> String {
        match &self.path {
            Some(p) => p
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string()),
            None => format!("無題 {}", self.untitled_no),
        }
    }

    /// 閉じる・終了・保存の前に「未保存の内容がある」と扱うか。保存先を確かめられなかった
    /// 文書 (`disk_unverified`) も含める。確認の判定は、すべてこれで行う
    fn has_unsaved(&self) -> bool {
        self.dirty || self.disk_unverified
    }

    /// いまの内容を「保存済み」として記録する
    fn mark_saved(&mut self) {
        self.saved = Snapshot::of(&self.text, self.enc, self.eol);
        self.dirty = false;
    }

    /// 内容・文字コード・改行コードを変えた後に、保存済みの内容と比べて変更あり (dirty) を更新する。
    /// 元に戻した (Undo、改行コードを戻すなど) ときは変更なしに戻る。
    /// 大きな文書では完全な比較をせず、変更ありのままにする。
    /// 長さが違えばハッシュは取らない (たいていの編集は長さが変わるので軽い)
    fn update_dirty(&mut self) {
        let s = &self.saved;
        self.dirty = if self.disk_unverified {
            // 保存の直後に保存先を確かめられなかった文書は、保存済みの版へ戻しても、
            // いまの内容がディスクにあるとは言えない。変更なしに戻さない
            true
        } else if self.enc != s.enc || self.eol != s.eol {
            true
        } else if !s.exact || self.text.len() > EXACT_DIRTY_LIMIT || self.text.len() != s.len {
            true
        } else {
            hash_text(&self.text) != s.hash
        };
    }

    /// (文字数, 行数)。版が変わったときだけ数え直す
    fn stats(&mut self) -> (usize, usize) {
        if !matches!(&self.stats, Some(s) if s.rev == self.rev) {
            let bytes = self.text.as_bytes();
            // UTF-8 の先頭バイト (継続バイト 10xxxxxx 以外) の数 = 文字数
            let chars = bytes.iter().filter(|&&b| (b & 0xC0) != 0x80).count();
            let lines = bytes.iter().filter(|&&b| b == b'\n').count() + 1;
            self.stats = Some(DocStats {
                rev: self.rev,
                chars,
                lines,
            });
        }
        let s = self.stats.as_ref().unwrap();
        (s.chars, s.lines)
    }

    /// 検索結果が古ければ作り直す
    fn ensure_matches(&mut self, query: &str, case_sensitive: bool) {
        let fresh = matches!(
            &self.find_cache,
            Some(c) if c.rev == self.rev && c.case_sensitive == case_sensitive && c.query == query
        );
        if !fresh {
            let (byte_ranges, capped) = search::find_bytes_limited(
                &self.text,
                query,
                case_sensitive,
                search::MAX_STORED_MATCHES,
            );
            let matches = search::bytes_to_chars(&self.text, &byte_ranges);
            self.find_cache = Some(FindCache {
                rev: self.rev,
                query: query.to_owned(),
                case_sensitive,
                matches,
                byte_ranges,
                capped,
            });
        }
    }

    /// 現在の一致一覧 (ensure_matches を呼んでいなければ空)
    fn matches(&self) -> &[(usize, usize)] {
        self.find_cache
            .as_ref()
            .map(|c| c.matches.as_slice())
            .unwrap_or(&[])
    }
}

/// 検索・置換バーの状態
#[derive(Default)]
struct FindState {
    open: bool,
    /// 置換の行を表示するか
    show_replace: bool,
    query: String,
    replacement: String,
    case_sensitive: bool,
    /// 次の描画で検索欄にフォーカスを移すか
    focus_query: bool,
}

/// 文書ごとの編集欄の id
fn editor_id(doc_id: u64) -> egui::Id {
    egui::Id::new(("editor", doc_id))
}

/// 編集欄の選択範囲 (文字位置, 昇順)
fn editor_sel(ctx: &egui::Context, id: egui::Id) -> Option<(usize, usize)> {
    let range = TextEditState::load(ctx, id)?.cursor.char_range()?;
    let [a, b] = range.sorted();
    Some((a.index, b.index))
}

/// 編集欄の選択範囲を設定する (次の描画から反映される)
fn set_editor_sel(ctx: &egui::Context, id: egui::Id, start: usize, end: usize) {
    let mut state = TextEditState::load(ctx, id).unwrap_or_default();
    state.cursor.set_char_range(Some(CCursorRange::two(
        CCursor::new(start),
        CCursor::new(end),
    )));
    state.store(ctx, id);
}

/// 本文の大きさに応じた、Undo 履歴の最大件数。
///
/// 履歴は各時点の本文を丸ごと持つので、大きな文書では件数を絞らないとメモリを使い尽くす。
/// egui 0.29 の `TextEditState::undoer()` は履歴全体を複製して返し、複製を避ける API が
/// 無い (複製の確保の失敗も捕まえられない)。そこで、複製されても困らない大きさに収まるよう、
/// 文書の大きさに反比例して件数を減らす (全体で約 256 MiB、最小 2 件、最大 100 件)。
fn undo_limit(text_len: usize) -> usize {
    #[cfg(not(test))]
    const BUDGET: usize = 256 * 1024 * 1024;
    // テストでは、小さな文書で件数が絞られる状況を作れるよう、予算を差し替えられる
    #[cfg(test)]
    let budget = TEST_UNDO_BUDGET.with(|b| b.get()).unwrap_or(256 * 1024 * 1024);
    #[cfg(not(test))]
    let budget = BUDGET;
    (budget / text_len.max(1)).clamp(2, 100)
}

#[cfg(test)]
thread_local! {
    static TEST_UNDO_BUDGET: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

type Undoer = egui::util::undoer::Undoer<(CCursorRange, String)>;

fn bounded_undoer(limit: usize) -> Undoer {
    Undoer::with_settings(egui::util::undoer::Settings {
        max_undos: limit,
        ..Default::default()
    })
}

/// 編集欄の Undo 履歴に設定している件数の上限 (egui の履歴からは読み出せないので、
/// 設定したときに記録しておく)。記録が無ければ既定の 100
#[derive(Clone, Copy)]
struct UndoLimit(usize);

fn recorded_undo_limit(ctx: &egui::Context, id: egui::Id) -> usize {
    ctx.data(|d| d.get_temp::<UndoLimit>(id)).map_or(100, |l| l.0)
}

/// `replace_text_with_undo` の、失敗しうる準備 (複製・予約) をすべて済ませたもの。
/// `apply` は失敗しない。保存のように「ディスクへ書いた後で画面を更新する」処理が、
/// 書いた後に失敗して画面とファイルが食い違うことのないよう、準備だけを先にできるようにしてある
struct PreparedReplace {
    new_text: String,
    undoer: Undoer,
    limit: usize,
    range: CCursorRange,
}

/// 置換後の本文と Undo 履歴を用意する。メモリが足りずに複製できないときは `None`
/// (何も変えない)
fn prepare_replace(
    ctx: &egui::Context,
    id: egui::Id,
    text: &str,
    new_text: String,
    new_sel: (usize, usize),
) -> Option<PreparedReplace> {
    let (old_copy, new_copy) = (try_clone(text)?, try_clone(&new_text)?);
    let state = TextEditState::load(ctx, id).unwrap_or_default();
    let old_range = state
        .cursor
        .char_range()
        .unwrap_or_else(|| CCursorRange::one(CCursor::new(0)));
    let new_range = CCursorRange::two(CCursor::new(new_sel.0), CCursor::new(new_sel.1));
    // 大きな文書では、履歴の件数を絞った新しい履歴にする (それ以前の履歴は捨てる)
    let want = undo_limit(text.len().max(new_text.len()));
    let recorded = recorded_undo_limit(ctx, id);
    let (mut undoer, limit) = if want < recorded {
        (bounded_undoer(want), want)
    } else {
        (state.undoer(), recorded)
    };
    undoer.add_undo(&(old_range, old_copy));
    let new_state = (new_range, new_copy);
    // 新しい編集なので、Undo 後に残っている Redo を捨てる。egui 0.29 の Undoer には
    // Redo を消す API が無いが、最新の履歴と異なる状態で redo() を呼ぶと Redo が消える
    let _ = undoer.redo(&new_state);
    undoer.add_undo(&new_state);
    Some(PreparedReplace {
        new_text,
        undoer,
        limit,
        range: new_range,
    })
}

impl PreparedReplace {
    /// 本文・履歴・キャレットを置き換える (新しい確保をしない)
    fn apply(self, ctx: &egui::Context, id: egui::Id, text: &mut String) {
        let mut state = TextEditState::load(ctx, id).unwrap_or_default();
        *text = self.new_text;
        state.set_undoer(self.undoer);
        state.cursor.set_char_range(Some(self.range));
        state.store(ctx, id);
        ctx.data_mut(|d| d.insert_temp(id, UndoLimit(self.limit)));
    }
}

/// 置換など、編集欄の外から本文を書き換える。
///
/// egui の Undo 履歴は編集欄にフォーカスがある間しか記録されないため、そのまま書き換えると
/// Ctrl+Z で「置換の直前に入力した文字」まで一緒に消えてしまう。
/// そこで書き換えの前後の状態を明示的に履歴へ積み、Ctrl+Z 1 回で置換 1 回分だけ戻るようにする。
///
/// 履歴のために本文を 2 回複製する。メモリが足りずに複製できないときは (確保の失敗でプロセスごと
/// 落ちて、他のタブの編集を失わないよう) 何も変えずに false を返す。
fn replace_text_with_undo(
    ctx: &egui::Context,
    id: egui::Id,
    text: &mut String,
    new_text: String,
    new_sel: (usize, usize),
) -> bool {
    match prepare_replace(ctx, id, text, new_text, new_sel) {
        Some(p) => {
            p.apply(ctx, id, text);
            true
        }
        None => false,
    }
}

/// 確保に失敗しても落ちない文字列の複製
fn try_clone(s: &str) -> Option<String> {
    let mut v = String::new();
    v.try_reserve_exact(s.len()).ok()?;
    v.push_str(s);
    Some(v)
}

/// 編集欄の Undo 履歴とキャレットを初期状態に戻す (文書を読み直したとき、読み直す前の履歴で
/// 別の内容に戻ってしまわないように)。履歴の件数は、新しい本文の大きさ `text_len` に合わせる
fn reset_editor_state(ctx: &egui::Context, id: egui::Id, text_len: usize) {
    let mut state = TextEditState::load(ctx, id).unwrap_or_default();
    let limit = undo_limit(text_len);
    state.set_undoer(bounded_undoer(limit));
    state
        .cursor
        .set_char_range(Some(CCursorRange::one(CCursor::new(0))));
    state.store(ctx, id);
    ctx.data_mut(|d| d.insert_temp(id, UndoLimit(limit)));
}

/// 編集や貼り付けで文書が大きくなり、Undo 履歴の件数の上限 (`undo_limit`) が下の段階に
/// 入ったときに、履歴を新しい上限の履歴へ作り直す (最近の状態は残す)。
///
/// 読み込み時にだけ件数を決めると、空のタブへ大きな文章を貼り付けた文書などが、
/// 既定の 100 件のまま巨大な本文を何十個も覚えてしまう。
/// egui の `Undoer` には履歴を読み出す API が無いので、複製に対して `undo` を繰り返し呼んで
/// 古い状態を順に取り出し、新しい `Undoer` へ古い方から積み直す。段階をまたいだときだけ
/// 呼ぶので (編集のたびではない)、複製のコストは稀にしか掛からない。
/// 現在の状態 (貼り付けの直後など) も取り消し点として積むので、貼り付けは Ctrl+Z で戻せる。
/// 複製できないほどメモリが足りないときは何もしない (次の編集でもう一度試す)
fn shrink_undo_history(ctx: &egui::Context, id: egui::Id, text: &str, want: usize) {
    let mut state = TextEditState::load(ctx, id).unwrap_or_default();
    let range = state
        .cursor
        .char_range()
        .unwrap_or_else(|| CCursorRange::one(CCursor::new(0)));
    let Some(copy) = try_clone(text) else {
        return;
    };
    let current = (range, copy);
    let mut old = state.undoer();
    // 新しい方から、現在の状態を除いて want - 1 件まで取り出す
    let mut recent = Vec::new();
    let mut probe = current.clone();
    while recent.len() + 1 < want {
        let Some(prev) = old.undo(&probe).cloned() else {
            break;
        };
        probe = prev.clone();
        recent.push(prev);
    }
    drop(old);
    let mut undoer = bounded_undoer(want);
    while let Some(st) = recent.pop() {
        undoer.add_undo(&st);
    }
    undoer.add_undo(&current);
    state.set_undoer(undoer);
    state.store(ctx, id);
    ctx.data_mut(|d| d.insert_temp(id, UndoLimit(want)));
}

/// 閉じた文書の編集欄の状態 (Undo 履歴を含む) を、egui の記憶から取り除く。
/// 取り除かないと、閉じたタブの履歴 (本文の複製を含む) がずっと残る
fn forget_editor_state(ctx: &egui::Context, id: egui::Id) {
    ctx.data_mut(|d| {
        d.remove::<TextEditState>(id);
        d.remove::<UndoLimit>(id);
    });
}

/// 現在行の行頭からキャレット (バイト位置 `pos`) までの空白・タブ・全角スペース (U+3000)
/// (= 引き継ぐインデント)。バイト列を後ろへたどるだけで、本文を複製しない。
/// 全角スペースは `fullwidth` が true のときだけ引き継ぐ (ソースコードでは全角スペースの混入が
/// コンパイルエラーになるので、設定で切り替える)。UTF-8 の 3 バイト (E3 80 80) として数え、
/// `pos` をまたぐ途中では止めない
fn line_indent(text: &str, pos: usize, fullwidth: bool) -> &str {
    const IDEOGRAPHIC_SPACE: &[u8] = "\u{3000}".as_bytes();
    let b = text.as_bytes();
    let pos = pos.min(b.len());
    let line_start = b[..pos]
        .iter()
        .rposition(|&c| c == b'\n')
        .map_or(0, |p| p + 1);
    let mut end = line_start;
    while end < pos {
        if b[end] == b' ' || b[end] == b'\t' {
            end += 1;
        } else if fullwidth && b[end..pos].starts_with(IDEOGRAPHIC_SPACE) {
            end += IDEOGRAPHIC_SPACE.len();
        } else {
            break;
        }
    }
    &text[line_start..end]
}

/// Markdown の強制改行 (行末の空白 2 つ以上、または `\`) の行で Enter を押したときの、次の行の行頭。
/// 同じ段落の続きになるよう、引用の `>` は残し、リストの印 (`-`・`*`・`+`・`1.`・`1)`) は同じ幅の空白にする
/// (新しい項目は作らない)。強制改行の行でなければ `None`
fn md_hard_break_indent(text: &str, pos: usize) -> Option<String> {
    let pos = pos.min(text.len());
    let line_start = text[..pos].rfind('\n').map_or(0, |p| p + 1);
    let line = text[line_start..pos].trim_end_matches('\r');
    let body = line.trim_end_matches(' ');
    let hard = (line.len() - body.len() >= 2 || (line == body && body.ends_with('\\') && !body.ends_with("\\\\")))
        && !body.trim().is_empty();
    if !hard {
        return None;
    }
    Some(md_line_prefix(line).1)
}

/// Markdown の行の行頭の、段落の続きの位置までの部分: (行の先頭からのバイト数, 続きの行に付ける行頭)。
/// 行頭の空白・引用の `>` (後ろの空白 1 つまで)・リストの印 1 つ (後ろの空白 1〜4 個まで) を数える。
/// 続きの行の行頭では、空白と `>` はそのまま、リストの印は同じ幅の空白にする
fn md_line_prefix(line: &str) -> (usize, String) {
    let b = line.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    loop {
        // 行頭の空白 (タブも) はそのまま写す
        while i < b.len() && (b[i] == b' ' || b[i] == b'\t') {
            out.push(b[i] as char);
            i += 1;
        }
        if i < b.len() && b[i] == b'>' {
            out.push('>');
            i += 1;
            if i < b.len() && b[i] == b' ' {
                out.push(' ');
                i += 1;
            }
            continue;
        }
        // リストの印 (後ろに空白が要る)
        let mut j = i;
        if j < b.len() && matches!(b[j], b'-' | b'*' | b'+') {
            j += 1;
        } else {
            while j < b.len() && j - i < 9 && b[j].is_ascii_digit() {
                j += 1;
            }
            if j == i || j >= b.len() || !matches!(b[j], b'.' | b')') {
                break;
            }
            j += 1;
        }
        if j < b.len() && b[j] == b' ' {
            // 印の後ろの空白 (1〜4 個) まで含めた幅を空白にする
            let mut k = j;
            while k < b.len() && k - j < 4 && b[k] == b' ' {
                k += 1;
            }
            out.extend(std::iter::repeat(' ').take(k - i));
            i = k;
        }
        break;
    }
    (i, out)
}

/// キャレットや選択範囲を動かす入力か (この入力の後ろにある Enter は、動いた後の位置で
/// インデントを求める必要がある)。Enter 以外のキー (矢印・Home/End・PageUp/Down・Ctrl+A など)、
/// マウスのボタン、ドラッグ中のマウスの移動が該当する。
/// `dragging` はこのフレームの終わりにマウスのボタンが押されたままか
fn moves_caret(e: &egui::Event, dragging: bool) -> bool {
    match e {
        egui::Event::Key { pressed: true, .. } | egui::Event::PointerButton { .. } => true,
        egui::Event::PointerMoved(_) => dragging,
        _ => false,
    }
}

/// 本文を書き換える入力か (この入力の後ろにある Enter は、書き換え後の本文で処理する必要がある)
fn mutates_text(e: &egui::Event) -> bool {
    match e {
        egui::Event::Text(_)
        | egui::Event::Paste(_)
        | egui::Event::Cut
        | egui::Event::Ime(egui::ImeEvent::Preedit(_) | egui::ImeEvent::Commit(_)) => true,
        egui::Event::Key {
            key, pressed: true, ..
        } => matches!(
            key,
            Key::Backspace
                | Key::Delete
                | Key::Tab
                | Key::Enter
                | Key::Z
                | Key::Y
                | Key::H
                | Key::K
                | Key::U
                | Key::W
        ),
        _ => false,
    }
}

/// 主ボタンの押す・離すイベントか
fn is_primary_button(e: &egui::Event) -> bool {
    matches!(e, egui::Event::PointerButton { button: egui::PointerButton::Primary, .. })
}

/// 編集欄にフォーカスがあるとき、Enter (Ctrl/Alt なし。Shift 付きも含む) の押下を、
/// その場で「改行 + 現在行のインデント」の文字入力 (`Event::Text`) に置き換える。
///
/// イベント列の中の位置はそのままなので、同じフレームの他の入力との順序が保たれる。
/// 文字入力として egui の TextEdit が処理するので、Undo/Redo の履歴も egui の通常の入力と
/// 同じに扱われる (改行とインデントは 1 つの入力として一緒に戻る)。
/// IME の確定 Enter は `ImeGuard` が先に取り除くので、ここへは届かない。
///
/// インデントは「このフレームの最初の時点の本文とキャレット」から求める。同じフレームで
/// Enter より前に本文を書き換える入力 (文字入力・貼り付けなど) や、キャレット・選択範囲を
/// 動かす入力 (矢印キー・マウスなど。`moves_caret`) があると、その結果が反映されていない状態で
/// 求めてしまう。そのときは、その Enter と後ろのイベントをこのフレームの入力から外して返す。
/// 呼び出し側は、それを次のフレームの入力の先頭へ戻す (`App::deferred_events`)。
///
/// 持ち越しの本命は `App::raw_input_hook` (`auto_indent_split`) で行う。ここでの持ち越しは、
/// フレームの途中で条件が食い違ったとき (フォーカスを取った直後など) の安全網
fn apply_auto_indent(
    ctx: &egui::Context,
    id: egui::Id,
    text: &str,
    fullwidth: bool,
    markdown: bool,
) -> Vec<egui::Event> {
    if !ctx.memory(|m| m.has_focus(id)) {
        return Vec::new();
    }
    let is_enter = is_auto_indent_enter;
    if !ctx.input(|i| i.events.iter().any(is_enter)) {
        return Vec::new();
    }
    let Some(range) = TextEditState::load(ctx, id).and_then(|s| s.cursor.char_range()) else {
        return Vec::new(); // 状態がまだ無いときは egui の通常の改行に任せる
    };
    let caret = search::char_to_byte(text, range.sorted()[0].index);
    // Markdown の強制改行の行では、同じ段落の続きの位置から始める
    let indent = markdown
        .then(|| md_hard_break_indent(text, caret))
        .flatten()
        .unwrap_or_else(|| line_indent(text, caret, fullwidth).to_string());
    let newline = format!("\n{indent}");
    let has_indent = newline.len() > 1;
    ctx.input_mut(|i| {
        let dragging = i.pointer.any_down();
        let mut mutated = false;
        let mut defer_from = None;
        for (n, e) in i.events.iter_mut().enumerate() {
            if is_enter(e) {
                if mutated {
                    defer_from = Some(n);
                    break;
                }
                if has_indent {
                    *e = egui::Event::Text(newline.clone());
                }
                mutated = true;
            } else if mutates_text(e) || moves_caret(e, dragging) {
                mutated = true;
            }
        }
        defer_from
            .map(|n| i.events.split_off(n))
            .unwrap_or_default()
    })
}

/// 自動インデントの対象になる Enter (Ctrl/Alt なしの押下) か
fn is_auto_indent_enter(e: &egui::Event) -> bool {
    matches!(e, egui::Event::Key { key: Key::Enter, pressed: true, modifiers, .. }
        if !modifiers.ctrl && !modifiers.alt && !modifiers.command && !modifiers.mac_cmd)
}

/// 自動インデントのために次のフレームへ持ち越す入力の位置を、入力の列 (フレームの最初の
/// 状態) から求める。`None` なら持ち越さない。
///
/// 編集欄が処理する入力の順序を保つため、次のように切る:
/// - Enter より前に本文を書き換える・キャレットを動かす入力があれば、その Enter と
///   それ以降のすべて (Ctrl+S・Ctrl+Tab・Ctrl+W などのショートカットも含む)
/// - Enter が先頭の (影響する入力が前に無い) ときは、その Enter の次以降のすべて
///
/// 後者が必要なのは、ショートカットがフレームの先頭で (編集欄が Enter を処理する前に)
/// 消費されるため。同じフレームに残すと、保存・タブの切り替えが改行より先に行われてしまう。
/// `dragging` はこのフレームの終わりにマウスのボタンが押されたままか
fn auto_indent_split(events: &[egui::Event], dragging: bool) -> Option<usize> {
    let mut mutated = false;
    for (n, e) in events.iter().enumerate() {
        if is_auto_indent_enter(e) {
            if mutated {
                return Some(n);
            }
            return (n + 1 < events.len()).then_some(n + 1);
        } else if mutates_text(e) || moves_caret(e, dragging) {
            mutated = true;
        }
    }
    None
}

/// タブ・フォーカスの行き先を変えるショートカット (Ctrl+Tab / Ctrl+Shift+Tab・Ctrl+W・
/// Ctrl+N / T・Ctrl+O・Ctrl+F / H) か。これより後ろの入力の宛先は、このショートカットを
/// 処理した後でないと決まらない
fn changes_target(e: &egui::Event) -> bool {
    matches!(e, egui::Event::Key { key, pressed: true, modifiers, .. }
        if (modifiers.ctrl || modifiers.command || modifiers.mac_cmd)
            && matches!(
                key,
                Key::Tab | Key::W | Key::N | Key::T | Key::O | Key::F | Key::H
            ))
}

/// 行き先を変えるショートカットで切る位置。ショートカットとそれ以降をすべて次のフレームへ
/// 持ち越す (このフレームはそれより前の入力だけを処理する)。ショートカットが先頭なら、
/// それだけをこのフレームで処理し、次以降を持ち越す。`None` なら切らない
///
/// `esc_closes` は、Esc が検索バーを閉じる操作として処理される (検索バーが開いていて、
/// 確認の画面が無い) とき。Esc も、閉じた後でフォーカスが編集欄へ戻るので、切れ目にする
fn target_change_split(events: &[egui::Event], esc_closes: bool) -> Option<(usize, usize)> {
    let is_esc = |e: &egui::Event| {
        esc_closes
            && matches!(e, egui::Event::Key { key: Key::Escape, pressed: true, modifiers, .. }
                if !modifiers.ctrl && !modifiers.alt && !modifiers.shift
                    && !modifiers.command && !modifiers.mac_cmd)
    };
    let t = events.iter().position(|e| changes_target(e) || is_esc(e))?;
    let at = if t > 0 { t } else { t + 1 };
    (at < events.len()).then_some((t, at))
}

/// タブの操作 (押して離すまで) の区切りで切る位置。タブの列にかかわる押下が 1 つ終わった
/// (主ボタンを離した) 後に、次の主ボタンの押下か、文書へ届く入力 (キーの押下・文字・貼り付け・
/// コピー・切り取り・IME) があれば、その入力とそれ以降のすべてを次のフレームへ持ち越す (`tab_bar` は 1 フレームに 1 つの押下だけを処理する。後の押下の選択・並べ替えが、
/// 先の押下の結果の並びや選択の上で行われる)。`None` なら切らない
///
/// `carried` は、前のフレームから持ち越した押下 (`WinUi::tab_down`) がある。`in_strip` は、押した位置が
/// タブの題名の上 (前のフレームで控えた列の範囲・メニューなどに隠れていない) か。
/// 編集欄の中のふつうのクリック・選択などは、タブの押下を伴わないので切らない
fn tab_gesture_split(
    events: &[egui::Event],
    carried: bool,
    in_strip: impl Fn(egui::Pos2) -> bool,
) -> Option<usize> {
    let mut open = carried;
    let mut ended = false;
    for (n, e) in events.iter().enumerate() {
        // 終わった後のキー・文字・貼り付け・コピー・IME は、選択中の文書へ届く入力 (ショートカットを含む)。
        // タブの操作の結果 (選んだ文書) が決まる前に処理しないよう、その手前から次のフレームへ持ち越す
        // (ポインタの移動・ホイール・キーを離す通知などは、文書に無関係なので切らない)
        if ended
            && matches!(
                e,
                egui::Event::Key { pressed: true, .. }
                    | egui::Event::Text(_)
                    | egui::Event::Paste(_)
                    | egui::Event::Copy
                    | egui::Event::Cut
                    | egui::Event::Ime(_)
            )
        {
            return Some(n);
        }
        if let egui::Event::PointerButton { button: egui::PointerButton::Primary, pressed, pos, .. } = e {
            if *pressed {
                if ended {
                    return Some(n);
                }
                open = in_strip(*pos);
            } else if open {
                open = false;
                ended = true;
            }
        }
    }
    None
}

/// 持ち越す入力の切る位置と、持ち越す入力に宛先 (いまの文書) があるか。
/// 自動インデントの Enter (`auto_indent_split`) と、行き先を変えるショートカット
/// (`target_change_split`) のうち、先にあるほうで切る。ショートカットのほうが先なら、
/// 持ち越した入力はショートカットの結果の行き先へ届くよう、宛先を持たない
fn input_split(
    events: &[egui::Event],
    dragging: bool,
    esc_closes: bool,
) -> Option<(usize, bool)> {
    let enter = auto_indent_split(events, dragging);
    match (enter, target_change_split(events, esc_closes)) {
        (Some(e), Some((t, at))) if t < e => Some((at, false)),
        (None, Some((_, at))) => Some((at, false)),
        (Some(e), _) => Some((e, true)),
        (None, None) => None,
    }
}

/// Markdown のソースの色分けの結果 (文書・版・配色・本文の長さごとに使い回す)
struct MdSrcColor {
    doc_id: u64,
    rev: u64,
    dark: bool,
    /// 色分け (syntect) の読み込みが終わっていたか (終わったら作り直す)
    hl_loaded: bool,
    len: usize,
    colors: Arc<Vec<(std::ops::Range<usize>, egui::Color32)>>,
}

/// Markdown のソースの色。`text` は `doc_id` の版 `rev` の本文のとき `cached` に覚えて使い回す。
/// それ以外 (入力で本文が変わった後の 2 回目のレイアウト) は、覚えずにその場で求める
fn md_source_colors(
    cached: &mut Option<MdSrcColor>,
    ctx: &egui::Context,
    doc_id: u64,
    rev: Option<u64>,
    text: &str,
    visuals: &egui::Visuals,
) -> Option<Arc<Vec<(std::ops::Range<usize>, egui::Color32)>>> {
    if text.is_empty() || text.len() > markdown::source_hl::MAX_BYTES {
        return None;
    }
    let dark = visuals.dark_mode;
    let hl = markdown::highlight::Highlighter::global(ctx);
    let hl_loaded = hl.is_some();
    if let (Some(c), Some(rev)) = (cached.as_ref(), rev) {
        if c.doc_id == doc_id && c.rev == rev && c.dark == dark && c.hl_loaded == hl_loaded && c.len == text.len() {
            return Some(c.colors.clone());
        }
    }
    let pal = markdown::source_hl::Palette::from_visuals(visuals);
    let analysis = markdown::source_hl::analyze(text);
    let colors = Arc::new(markdown::source_hl::colorize(text, &analysis, &pal, hl));
    if let Some(rev) = rev {
        *cached = Some(MdSrcColor { doc_id, rev, dark, hl_loaded, len: text.len(), colors: colors.clone() });
    }
    Some(colors)
}

/// 折り返しの 2 行目以降を行頭のインデントの幅だけ右へずらす (ぶら下げインデント) 処理の対象にする
/// 本文の大きさの上限 (バイト)。これを超える文書は、毎フレームの作り直しが重いので、ずらさない
const HANG_MAX_BYTES: usize = 128 * 1024;

/// 1 行の、ぶら下げインデントの幅にあたる行頭の部分のバイト数。
/// 全ての文書: 行頭の空白 (半角空白・タブ・全角空白)。
/// Markdown: それに加えて、引用の `>`・リストの印と後ろの空白まで (`- abc` の `abc` の位置)。
/// 行頭の部分の後ろに何もない行は、折り返しがないので 0
fn hang_prefix_len(line: &str, markdown: bool) -> usize {
    let ws = line
        .char_indices()
        .find(|&(_, c)| !matches!(c, ' ' | '\t' | '\u{3000}'))
        .map_or(line.len(), |(i, _)| i);
    let n = if markdown { ws + md_line_prefix(&line[ws..]).0 } else { ws };
    if n >= line.trim_end_matches('\r').len() {
        0
    } else {
        n
    }
}

/// `job` の本文の `a..b` の部分だけの LayoutJob (折り返しの幅は `wrap`) と、
/// 新しいセクションの番号から元のセクションの番号への対応を作る。
/// セクションは本文の順に並んでいるものとする。部分が空でもセクションを 1 つは持たせる
/// (空の行の高さをフォントから決めるため)
fn hang_slice_job(job: &egui::text::LayoutJob, a: usize, b: usize, wrap: f32) -> (egui::text::LayoutJob, Vec<u32>) {
    let mut sections = Vec::new();
    let mut map = Vec::new();
    let first = job.sections.partition_point(|s| s.byte_range.end <= a);
    for (i, s) in job.sections.iter().enumerate().skip(first) {
        if s.byte_range.start >= b {
            break;
        }
        let (st, en) = (s.byte_range.start.max(a), s.byte_range.end.min(b));
        if st >= en {
            continue;
        }
        sections.push(egui::text::LayoutSection {
            leading_space: 0.0,
            byte_range: st - a..en - a,
            format: s.format.clone(),
        });
        map.push(i as u32);
    }
    if sections.is_empty() {
        let i = first.min(job.sections.len().saturating_sub(1));
        sections.push(egui::text::LayoutSection {
            leading_space: 0.0,
            byte_range: 0..0,
            format: job.sections.get(i).map(|s| s.format.clone()).unwrap_or_default(),
        });
        map.push(i as u32);
    }
    let mut j = egui::text::LayoutJob::default();
    j.text = job.text[a..b].to_owned();
    j.sections = sections;
    j.wrap = job.wrap.clone();
    j.wrap.max_width = wrap;
    j.first_row_min_height = job.first_row_min_height;
    j.break_on_newline = job.break_on_newline;
    j.halign = job.halign;
    j.justify = job.justify;
    j.round_output_size_to_nearest_ui_point = job.round_output_size_to_nearest_ui_point;
    (j, map)
}

/// 行を (dx, dy) だけ動かす (文字の位置・行の枠・描画用のメッシュ)
fn hang_shift_row(row: &mut egui::epaint::text::Row, d: egui::Vec2) {
    row.rect = row.rect.translate(d);
    for g in &mut row.glyphs {
        g.pos += d;
    }
    row.visuals.mesh.translate(d);
    row.visuals.mesh_bounds = row.visuals.mesh_bounds.translate(d);
}

/// 描画用のメッシュを `a` の後ろに `b` を続ける形でまとめる。
/// メッシュは [背景][文字][下線など] の順に並んでいる (選択範囲の塗りは文字の手前に差し込まれる)。
/// 背景どうし・文字どうし・下線どうしをそれぞれ続けて、この順を保つ
fn hang_merge_visuals(a: egui::epaint::text::RowVisuals, b: egui::epaint::text::RowVisuals) -> egui::epaint::text::RowVisuals {
    // メッシュを [背景][文字][下線] の頂点と番号の 3 区間に分ける
    fn parts(v: &egui::epaint::text::RowVisuals) -> [(std::ops::Range<usize>, std::ops::Range<usize>); 3] {
        let m = &v.mesh;
        let (gs, ge) = (v.glyph_vertex_range.start.min(m.vertices.len()), v.glyph_vertex_range.end.min(m.vertices.len()));
        let gis = v.glyph_index_start.min(m.indices.len());
        // 文字の三角形の番号は全て ge より小さい。下線の番号は ge 以上
        let gie = m.indices[gis..].iter().position(|&i| i as usize >= ge).map_or(m.indices.len(), |p| gis + p);
        [(0..gs, 0..gis), (gs..ge, gis..gie), (ge..m.vertices.len(), gie..m.indices.len())]
    }
    let (pa, pb) = (parts(&a), parts(&b));
    let mut mesh = egui::epaint::Mesh::default();
    mesh.texture_id = if a.mesh.vertices.is_empty() { b.mesh.texture_id } else { a.mesh.texture_id };
    let mut out_gi = 0;
    let mut out_gv = 0..0;
    for k in 0..3 {
        if k == 1 {
            out_gi = mesh.indices.len();
            out_gv.start = mesh.vertices.len();
        }
        for (v, p) in [(&a, &pa[k]), (&b, &pb[k])] {
            let base = mesh.vertices.len() as u32;
            mesh.vertices.extend_from_slice(&v.mesh.vertices[p.0.clone()]);
            let off = p.0.start as u32;
            mesh.indices.extend(v.mesh.indices[p.1.clone()].iter().map(|&i| i - off + base));
        }
        if k == 1 {
            out_gv.end = mesh.vertices.len();
        }
    }
    egui::epaint::text::RowVisuals {
        mesh_bounds: mesh.calc_bounds(),
        mesh,
        glyph_index_start: out_gi,
        glyph_vertex_range: out_gv,
    }
}

/// `job` を配置して Galley にする。折り返しがあるとき、論理行の 2 行目以降を、その行の行頭の
/// インデントの幅だけ右へずらす (ぶら下げインデント。見た目だけで、本文は変えない)。
/// インデントは、全ての文書で行頭の空白、Markdown ではさらに引用の `>`・リストの印まで。
/// ずらす行がない・折り返しなし・本文が大きいときは、`Fonts::layout_job` の結果をそのまま返す。
///
/// ずらす行は、行頭の部分 (1 行に収める) と残りの部分 (折り返しの幅を行頭の部分の幅だけ狭める) を
/// 別々に配置し、残りの 1 行目に行頭の部分の文字を左から付け足す。ずらさない行は、続く行とまとめて
/// 1 つの塊として配置する。塊ごとの Galley の行を縦に並べて、1 つの Galley にまとめる。
/// 色のセクションの番号は元の job のものに付け替える
fn hang_wrapped_lines(fonts: &egui::epaint::text::Fonts, job: egui::text::LayoutJob, markdown: bool) -> Arc<egui::epaint::text::Galley> {
    let wrap = job.wrap.max_width;
    if !wrap.is_finite() || job.text.len() > HANG_MAX_BYTES || job.sections.is_empty() {
        return fonts.layout_job(job);
    }
    let ppp = fonts.pixels_per_point();
    let round = |x: f32| (x * ppp).round() / ppp;
    // 塊の一覧: ずらさない範囲 (本文の範囲) か、ずらす行
    enum Seg {
        Plain(usize, usize),
        Hang { ls: usize, pl: usize, le: usize, w: f32, prefix: Arc<egui::epaint::text::Galley> },
    }
    let mut segs: Vec<Seg> = Vec::new();
    let mut plain: Option<(usize, usize)> = None;
    let mut any = false;
    let mut pos = 0;
    for line in job.text.split('\n') {
        let (ls, le) = (pos, pos + line.len());
        pos = le + 1;
        let pl = hang_prefix_len(line, markdown);
        let mut hang = None;
        if pl > 0 {
            let (pj, _) = hang_slice_job(&job, ls, ls + pl, f32::INFINITY);
            let prefix = fonts.layout_job(pj);
            let w = prefix.rows.first().and_then(|r| r.glyphs.last()).map_or(0.0, |g| round(g.max_x()));
            // インデントが折り返しの幅の半分を超える行は、ずらさない
            if w > 0.0 && w * 2.0 <= wrap {
                hang = Some((w, prefix));
            }
        }
        if let Some((w, prefix)) = hang {
            if let Some((a, b)) = plain.take() {
                segs.push(Seg::Plain(a, b));
            }
            segs.push(Seg::Hang { ls, pl, le, w, prefix });
            any = true;
        } else {
            plain = Some((plain.map_or(ls, |p| p.0), le));
        }
    }
    if !any {
        return fonts.layout_job(job);
    }
    if let Some((a, b)) = plain.take() {
        segs.push(Seg::Plain(a, b));
    }

    let mut rows: Vec<egui::epaint::text::Row> = Vec::new();
    let mut y = 0.0f32;
    let n = segs.len();
    for (si, seg) in segs.iter().enumerate() {
        let last_seg = si + 1 == n;
        let first_new = rows.len();
        let remap = |row: &mut egui::epaint::text::Row, map: &[u32]| {
            row.section_index_at_start = map[(row.section_index_at_start as usize).min(map.len() - 1)];
            for g in &mut row.glyphs {
                g.section_index = map[(g.section_index as usize).min(map.len() - 1)];
            }
        };
        let piece_end;
        match seg {
            Seg::Plain(a, b) => {
                let (pj, map) = hang_slice_job(&job, *a, *b, wrap);
                let g = fonts.layout_job(pj);
                for r in &g.rows {
                    let mut r = r.clone();
                    remap(&mut r, &map);
                    hang_shift_row(&mut r, egui::vec2(0.0, y));
                    rows.push(r);
                }
                piece_end = g.rows.last().map_or(0.0, |r| r.rect.max.y);
            }
            Seg::Hang { ls, pl, le, w, prefix } => {
                let (_, pmap) = hang_slice_job(&job, *ls, *ls + *pl, f32::INFINITY);
                let (rj, rmap) = hang_slice_job(&job, *ls + *pl, *le, wrap - *w);
                let g = fonts.layout_job(rj);
                let mut head = prefix.rows[0].clone();
                remap(&mut head, &pmap);
                hang_shift_row(&mut head, egui::vec2(0.0, y));
                for (i, r) in g.rows.iter().enumerate() {
                    let mut r = r.clone();
                    remap(&mut r, &rmap);
                    hang_shift_row(&mut r, egui::vec2(*w, y));
                    if i == 0 {
                        // 行頭の部分と残りの 1 行目を 1 行にまとめる
                        let mut glyphs = std::mem::take(&mut head.glyphs);
                        glyphs.append(&mut r.glyphs);
                        r.glyphs = glyphs;
                        r.rect = egui::Rect::from_min_max(
                            egui::pos2(head.rect.min.x, r.rect.min.y.min(head.rect.min.y)),
                            egui::pos2(r.rect.max.x.max(head.rect.max.x), r.rect.max.y.max(head.rect.max.y)),
                        );
                        r.section_index_at_start = head.section_index_at_start;
                        r.visuals = hang_merge_visuals(std::mem::take(&mut head.visuals), std::mem::take(&mut r.visuals));
                    }
                    rows.push(r);
                }
                piece_end = g.rows.last().map_or(0.0, |r| r.rect.max.y).max(prefix.rows[0].rect.max.y);
            }
        }
        y += piece_end;
        // 塊の最後の行は、次の塊があるときだけ改行で終わる
        if rows.len() > first_new {
            if let Some(r) = rows.last_mut() {
                r.ends_with_newline = !last_seg;
            }
        }
    }

    let (mut min_x, mut max_x) = (0.0f32, 0.0f32);
    let mut mesh_bounds = egui::Rect::NOTHING;
    let (mut num_vertices, mut num_indices) = (0, 0);
    for r in &rows {
        min_x = min_x.min(r.rect.min.x);
        max_x = max_x.max(r.rect.max.x);
        mesh_bounds = mesh_bounds.union(r.visuals.mesh_bounds);
        num_vertices += r.visuals.mesh.vertices.len();
        num_indices += r.visuals.mesh.indices.len();
    }
    let mut rect = egui::Rect::from_min_max(egui::pos2(min_x, 0.0), egui::pos2(max_x, y));
    if job.round_output_size_to_nearest_ui_point {
        // egui の Galley と同じく、大きさを整数にそろえる (折り返しの幅は超えない)
        let exceed = rect.width() > wrap + 1.0;
        rect.min = rect.min.round();
        rect.max = rect.max.round();
        if !exceed {
            rect.max.x = rect.max.x.min(rect.min.x + wrap).floor();
        }
    }
    Arc::new(egui::epaint::text::Galley {
        job: Arc::new(job),
        rows,
        elided: false,
        rect,
        mesh_bounds,
        num_vertices,
        num_indices,
        pixels_per_point: ppp,
    })
}

/// 前景色の範囲 (`fg`, Markdown の色) と背景色の範囲 (`bg`, 検索の一致) を重ね、
/// 全体を隙間なく覆う LayoutJob 用のセクションにする。範囲が本文の外・文字の途中なら無視する
fn merge_color_sections(
    text: &str,
    font: &egui::FontId,
    base: egui::Color32,
    fg: &[(std::ops::Range<usize>, egui::Color32)],
    bg: &[(std::ops::Range<usize>, egui::Color32)],
) -> Vec<egui::text::LayoutSection> {
    let valid = |r: &std::ops::Range<usize>| {
        r.start < r.end && r.end <= text.len() && text.is_char_boundary(r.start) && text.is_char_boundary(r.end)
    };
    // 区切り位置 (昇順・重複なし)
    let mut cuts = vec![0, text.len()];
    for (r, _) in fg.iter().chain(bg.iter()).filter(|(r, _)| valid(r)) {
        cuts.push(r.start);
        cuts.push(r.end);
    }
    cuts.sort_unstable();
    cuts.dedup();
    let (mut fi, mut bi) = (0, 0);
    let mut out = Vec::new();
    for w in cuts.windows(2) {
        let (a, b) = (w[0], w[1]);
        let find = |list: &[(std::ops::Range<usize>, egui::Color32)], i: &mut usize| {
            while *i < list.len() && (!valid(&list[*i].0) || list[*i].0.end <= a) {
                *i += 1;
            }
            list.get(*i).filter(|(r, _)| r.start <= a && b <= r.end).map(|(_, c)| *c)
        };
        let color = find(fg, &mut fi).unwrap_or(base);
        let back = find(bg, &mut bi).unwrap_or(egui::Color32::TRANSPARENT);
        out.push(egui::text::LayoutSection {
            leading_space: 0.0,
            byte_range: a..b,
            format: egui::TextFormat { background: back, ..egui::TextFormat::simple(font.clone(), color) },
        });
    }
    out
}

/// 一致箇所の背景を付けた LayoutJob 用のセクションを作る。全体を隙間なく覆うように並べる
fn highlight_sections(
    text: &str,
    font: &egui::FontId,
    color: egui::Color32,
    ranges: &[(usize, usize)],
    current: Option<usize>,
    bg: (egui::Color32, egui::Color32),
) -> Vec<egui::text::LayoutSection> {
    let section = |range: std::ops::Range<usize>, back: egui::Color32| egui::text::LayoutSection {
        leading_space: 0.0,
        byte_range: range,
        format: egui::TextFormat {
            background: back,
            ..egui::TextFormat::simple(font.clone(), color)
        },
    };
    let mut out = Vec::new();
    let mut pos = 0;
    for (i, &(a, b)) in ranges.iter().enumerate() {
        if a < pos || a >= b || b > text.len() {
            continue;
        }
        if a > pos {
            out.push(section(pos..a, egui::Color32::TRANSPARENT));
        }
        out.push(section(a..b, if Some(i) == current { bg.1 } else { bg.0 }));
        pos = b;
    }
    if !out.is_empty() && pos < text.len() {
        out.push(section(pos..text.len(), egui::Color32::TRANSPARENT));
    }
    out
}

/// 変換中 (未確定) の文字範囲 (文字位置, 昇順)。
///
/// egui 0.29 の TextEdit は、Preedit の文字列を本文へ実際に挿入して選択状態にする
/// (次の Preedit で置き換えるため、この選択を保つ必要がある)。そのため変換中は
/// 「選択範囲 = 未確定文字列」になる。egui-winit は winit の文節情報を捨てるので、
/// 文節ごとの区別はできず、未確定文字列全体を 1 つの範囲として扱う。
fn preedit_range(composing: bool, sel: Option<(usize, usize)>) -> Option<(usize, usize)> {
    sel.filter(|&(a, b)| composing && a < b)
}

/// 変換中は通常の選択色を消す (未確定文字列を選択範囲に見せず、下線と淡い背景で示すため)。
/// 戻り値は元の色で、描画後に `selection.bg_fill` へ戻す
fn hide_selection_fill(ui: &mut egui::Ui, composing: bool) -> egui::Color32 {
    let old = ui.visuals().selection.bg_fill;
    if composing {
        ui.visuals_mut().selection.bg_fill = egui::Color32::TRANSPARENT;
    }
    old
}

/// 未確定文字列の各表示行での範囲 (galley 内の座標)。折り返し・複数行にも対応する
fn preedit_rects(galley: &egui::Galley, range: (usize, usize)) -> Vec<egui::Rect> {
    let mut out = Vec::new();
    let mut offset = 0;
    for row in &galley.rows {
        let len = row.char_count_excluding_newline();
        let (a, b) = (range.0.max(offset), range.1.min(offset + len));
        if a < b {
            let (x0, x1) = (row.x_offset(a - offset), row.x_offset(b - offset));
            out.push(egui::Rect::from_min_max(
                egui::pos2(row.rect.min.x + x0, row.rect.min.y),
                egui::pos2(row.rect.min.x + x1, row.rect.max.y),
            ));
        }
        offset += row.char_count_including_newline();
    }
    out
}

/// 未確定文字列に下線と背景を重ねて描く。
///
/// `segs` (IME から取得した文節) があれば文節ごとに描き分ける:
/// 変換対象の文節は太い下線と濃い背景、他の変換済み文節は細い下線、
/// 未変換の入力は細い点線。文節の間には隙間を空ける。
/// `segs` が空のときは未確定文字列全体を 1 つの範囲として描く。
fn paint_preedit(
    ui: &egui::Ui,
    galley: &egui::Galley,
    galley_pos: egui::Pos2,
    range: (usize, usize),
    segs: &[ime::Segment],
    sel_fill: egui::Color32,
    slot: egui::layers::ShapeIdx,
    painter: &egui::Painter,
) {
    use ime::Kind;
    let accent = ui.visuals().selection.stroke.color;
    let text_color = ui.visuals().text_color();
    let off = galley_pos.to_vec2();
    let n = range.1 - range.0;
    // 背景は TextEdit の表示前に確保したスロットへ入れ、本文の下に描く
    let mut fills: Vec<egui::Shape> = Vec::new();
    let set_fills = |fills: Vec<egui::Shape>| painter.set(slot, egui::Shape::Vec(fills));
    if segs.is_empty() || segs.last().map(|s| s.range.end) != Some(n) {
        // 全体の薄い背景 (選択色の半透明)
        let tint = sel_fill.gamma_multiply(0.5);
        for r in preedit_rects(galley, range) {
            let r = r.translate(off);
            fills.push(egui::Shape::rect_filled(r, 0.0, tint));
        }
        set_fills(fills);
        for r in preedit_rects(galley, range) {
            let r = r.translate(off);
            painter.line_segment(
                [
                    egui::pos2(r.min.x, r.max.y - 1.0),
                    egui::pos2(r.max.x, r.max.y - 1.0),
                ],
                egui::Stroke::new(1.5, accent),
            );
        }
        return;
    }
    for (i, seg) in segs.iter().enumerate() {
        let last = i + 1 == segs.len();
        let (a, b) = (range.0 + seg.range.start, range.0 + seg.range.end);
        for r in preedit_rects(galley, (a, b)) {
            let r = r.translate(off);
            // 文節の境目が分かるよう、末尾側を 1px 空ける
            let x1 = if last {
                r.max.x
            } else {
                (r.max.x - 1.0).max(r.min.x)
            };
            match seg.kind {
                Kind::Target => {
                    fills.push(egui::Shape::rect_filled(
                        egui::Rect::from_min_max(r.min, egui::pos2(x1, r.max.y)),
                        0.0,
                        sel_fill,
                    ));
                    painter.line_segment(
                        [
                            egui::pos2(r.min.x, r.max.y - 1.0),
                            egui::pos2(x1, r.max.y - 1.0),
                        ],
                        egui::Stroke::new(1.5, accent),
                    );
                }
                Kind::Converted => {
                    painter.line_segment(
                        [
                            egui::pos2(r.min.x, r.max.y - 0.5),
                            egui::pos2(x1, r.max.y - 0.5),
                        ],
                        egui::Stroke::new(1.0, text_color),
                    );
                }
                Kind::Input => {
                    // 点線
                    let stroke = egui::Stroke::new(1.0, text_color);
                    let y = r.max.y - 0.5;
                    let mut x = r.min.x;
                    while x < x1 {
                        painter.line_segment(
                            [egui::pos2(x, y), egui::pos2((x + 2.0).min(x1), y)],
                            stroke,
                        );
                        x += 4.0;
                    }
                }
            }
        }
    }
    set_fills(fills);
}

/// TextEdit の表示前に呼び、変換中の背景を入れるスロットを確保する
/// (後から `paint_preedit` が埋める。本文より前に描かれるので背景は本文の下になる)
fn reserve_preedit_slot(ui: &egui::Ui) -> egui::layers::ShapeIdx {
    ui.painter().add(egui::Shape::Noop)
}

/// TextEdit の出力から、変換中の範囲に下線などを描く
fn paint_preedit_for(
    ui: &egui::Ui,
    out: &egui::text_edit::TextEditOutput,
    composing: bool,
    segs: &[ime::Segment],
    sel_fill: egui::Color32,
    slot: egui::layers::ShapeIdx,
) {
    if !out.response.has_focus() {
        return;
    }
    let sel = out.cursor_range.map(|c| {
        let [a, b] = c.sorted_cursors();
        (a.ccursor.index, b.ccursor.index)
    });
    let range = preedit_range(composing, sel);
    if let Some(r) = range {
        // TextEdit と同じく、欄の中 (text_clip_rect) だけに描く
        let painter = ui
            .painter()
            .with_clip_rect(out.text_clip_rect.intersect(ui.clip_rect()));
        paint_preedit(ui, &out.galley, out.galley_pos, r, segs, sel_fill, slot, &painter);
    }
    set_ime_area(ui, out, range, segs);
}

/// IME の候補ウィンドウを出す位置を、カーソル (変換中は対象の文節の先頭) にする。
///
/// egui-winit 0.29 は IME の位置として `IMEOutput::rect` (TextEdit 全体の矩形) を
/// Windows に渡す。winit はその左上を候補ウィンドウの位置、矩形全体を「避ける範囲」に
/// するため、本文のような大きな欄では候補ウィンドウが欄の外 (画面の端など) に出てしまう。
/// そこで `rect` を 1 文字分の高さの細い矩形に置き換える。
/// 候補ウィンドウと文字の間の余白 (ポイント)
const IME_AREA_GAP: f32 = 4.0;

fn set_ime_area(
    ui: &egui::Ui,
    out: &egui::text_edit::TextEditOutput,
    preedit: Option<(usize, usize)>,
    segs: &[ime::Segment],
) {
    let transform = ui
        .memory(|m| m.layer_transforms.get(&ui.layer_id()).copied())
        .unwrap_or_default();
    let area = preedit.map(|(a, _)| {
        let start = segs
            .iter()
            .find(|s| s.kind == ime::Kind::Target)
            .map_or(a, |s| a + s.range.start);
        // 折り返しの境目では、その文字を実際に描く次の行の位置を使う
        let ccursor = CCursor {
            index: start,
            prefer_next_row: true,
        };
        let r = out
            .galley
            .pos_from_ccursor(ccursor)
            .translate(out.galley_pos.to_vec2());
        // 横スクロールで欄の外に隠れているときは、欄の見えている端に寄せる
        let vis = out.text_clip_rect.intersect(ui.clip_rect());
        let x = if vis.is_positive() {
            r.min.x.clamp(vis.min.x, vis.max.x)
        } else {
            r.min.x
        };
        transform * egui::Rect::from_min_size(egui::pos2(x, r.min.y), egui::vec2(1.0, r.height()))
    });
    ui.ctx().output_mut(|o| {
        if let Some(ime) = &mut o.ime {
            // 候補ウィンドウが文字に密着しないよう、上下に少し余白を足す
            // (候補ウィンドウはこの矩形を避けて、下か上に出る)
            ime.rect = area
                .unwrap_or(ime.cursor_rect)
                .expand2(egui::vec2(0.0, IME_AREA_GAP));
        }
    });
}

/// 1 行の入力欄 (検索・置換) を、変換中の表示付きで出す
/// 検索欄の id。egui の記憶 (編集欄の状態) は全ウィンドウで共有なので、ウィンドウごとに分ける
fn find_query_id(win: WindowId) -> egui::Id {
    egui::Id::new(("find_query", win))
}

fn singleline_with_preedit(
    ui: &mut egui::Ui,
    text: &mut String,
    id: Option<egui::Id>,
    composing: bool,
    segs: &[ime::Segment],
) -> egui::Response {
    let old = hide_selection_fill(ui, composing);
    // TextEdit は枠 (frame) を自分の show() 冒頭で確保したスロットに描く。そのスロットより
    // 後ろに背景スロットを置くと、枠の不透明な塗りに隠れてしまう。そこで枠は TextEdit に
    // 任せず (frame(false))、枠 → 変換中の背景 → 本文 の順になるよう自前で枠を描く。
    let frame_slot = ui.painter().add(egui::Shape::Noop);
    let fill_slot = reserve_preedit_slot(ui);
    let mut te = egui::TextEdit::singleline(text)
        .desired_width(200.0)
        .frame(false);
    if let Some(id) = id {
        te = te.id(id);
    }
    let out = te.show(ui);
    ui.visuals_mut().selection.bg_fill = old;
    // egui 0.29 の TextEdit 既定の余白 Margin::symmetric(4.0, 2.0) を戻した外側の矩形
    let frame_rect = {
        let visuals = ui.style().interact(&out.response);
        out.response
            .rect
            .expand2(egui::vec2(4.0, 2.0))
            .expand(visuals.expansion)
    };
    let (rounding, stroke) = {
        let visuals = ui.style().interact(&out.response);
        if out.response.has_focus() {
            (visuals.rounding, ui.visuals().selection.stroke)
        } else {
            (visuals.rounding, visuals.bg_stroke)
        }
    };
    ui.painter().set(
        frame_slot,
        egui::epaint::RectShape::new(frame_rect, rounding, ui.visuals().extreme_bg_color, stroke),
    );
    paint_preedit_for(ui, &out, composing, segs, old, fill_slot);
    out.response
}

/// 保存の後に続けてやること。確認の画面をはさんで保存が中断しても、確認後に元の操作を再開する
#[derive(Clone, Copy, PartialEq, Debug)]
enum Then {
    /// 保存だけ
    None,
    /// 保存できたらそのタブ (文書の id) を閉じる
    Close(u64),
    /// 保存できたら、残りの未保存の文書の保存を続け、すべて終わったら終了する
    SaveAll,
}

/// 保存の途中でユーザーが「それでよい」と答えた確認 (同じ確認を繰り返さないため)
#[derive(Clone, Default, Debug, PartialEq)]
struct Confirmed {
    /// 読み込み時にデコードできなかったバイトが失われること
    lossy_load: bool,
    /// ファイルが外部で変更されていること。「上書きする」と答えたときに見せた状態の指紋を
    /// 覚えておく (`Some(None)` は「存在しない」状態)。単なる真偽値にすると、承知した後に
    /// 別の確認 (文字コードの警告など) を出している間にファイルがもう一度変わっても、
    /// 気づかずに上書きしてしまう。保存の直前に、この指紋のとおりかをもう一度確かめる
    conflict: Option<Option<Fingerprint>>,
    /// 文字コードで表現できない文字が変わること
    lossy: bool,
    /// 保存先を選んだ (保存を始めた) 時点で、保存先が「こうなっているはず」と承知した状態
    /// (`None` はまだ決めていない。`Some(None)` は「存在しない」)。確認の画面をいくつはさんでも
    /// 持ち回り、保存の直前にこのとおりかを確かめる。確認のたびに「いま見えている状態」を
    /// 取り直すと、確認の待ち時間の間に他のプログラムが作った・変えたファイルを、
    /// 気づかずに承知したことにして上書きしてしまう。更新してよいのは、利用者が
    /// 「上書きする」(`conflict`) と答えたときだけ
    baseline: Option<Option<Fingerprint>>,
}

#[derive(Clone)]
enum Modal {
    ConfirmClose(u64),
    ConfirmExit,
    /// 文字コードで表現できない (または別の文字に変わる) 文字がある
    Lossy {
        id: u64,
        path: PathBuf,
        then: Then,
        ok: Confirmed,
        /// 変わる文字の例 ("¥ → \" の形)
        examples: Vec<String>,
    },
    /// 読み込み時にデコードできなかったバイトが、上書き保存で失われる
    LossyLoad {
        id: u64,
        path: PathBuf,
        then: Then,
        ok: Confirmed,
    },
    /// 読み込み後に、ファイルが他のプログラムで変更・削除・作成された。
    /// `seen` は、いま見えているファイルの指紋 (`None` は存在しない)。「上書きする」と
    /// 答えたら、この状態を承知したものとして扱う
    Conflict {
        id: u64,
        path: PathBuf,
        then: Then,
        ok: Confirmed,
        seen: Option<Fingerprint>,
    },
    /// 保存した直後に、保存先が書いた内容と一致するか確かめられなかった (他のプログラムが
    /// 直後に書き換えた可能性がある)。文書は変更ありのまま残している。`preserved` は、
    /// 置き換えの直前に他のプログラムが書いていた版を退避した場所 (あれば)
    Unverified {
        id: u64,
        path: PathBuf,
        preserved: Option<PathBuf>,
    },
    /// 未保存の編集を捨てて、指定した文字コードで読み直す
    ConfirmReload { id: u64, enc: Enc },
    /// 大きなファイルを開く確認
    ConfirmLargeOpen { path: PathBuf, size: u64 },
    /// UTF-32 の BOM で始まるファイル (未対応)。UTF-16 としても読めるときは、その選択肢を出す
    Utf32 {
        path: PathBuf,
        name: &'static str,
        as_utf16: Option<Enc>,
    },
    /// Markdown のリンクを開く前の確認 (実行系のファイル・未知のスキーム)。`exec` は実行系のファイルか
    ConfirmOpenLink { target: std::ffi::OsString, exec: bool },
    Info(String),
    /// 前回までに正しく終わらなかったプロセスの、復元できる文書の一覧 (中身は `Shared::recovery_offer`)
    Recovery,
}

enum Action {
    /// 自動退避の文書 (退避のファイル) を、このウィンドウのタブとして復元する
    RecoverDoc(PathBuf),
    /// 自動退避の文書を破棄する
    DiscardRecovered(PathBuf),
    /// 自動退避の文書をすべて、退避した時のウィンドウの分かれ方で復元する
    RecoverAll,
    /// 自動退避の文書をすべて破棄する (`false` は確かめを出すだけ、`true` で破棄する)
    DiscardAllRecovered(bool),
    /// 復元の一覧を閉じる (何も消さない。次の起動でまた出す)
    RecoverLater,
    /// 「すべて破棄」の確かめをやめて、一覧に戻る
    CancelDiscardAll,
    New,
    Open,
    Save,
    SaveAs,
    /// タブのクリック: 文書の id で選ぶ (番号は実行時に引き直す。同じフレームで先に積んだ
    /// 並べ替え・復元で並びが変わっても、押した文書を選ぶ)。複数選択は解く
    SelectTab(u64),
    Close(usize),
    CloseActive,
    NextTab,
    PrevTab,
    Exit,
    Reload(Enc),
    Convert(Enc),
    SetEol(Eol),
    SaveAndClose(u64),
    DiscardAndClose(u64),
    SaveAllAndExit,
    ExitNow,
    /// 新しいウィンドウを開く (空のタブ 1 つ)
    NewWindow,
    /// タブ (文書の id) を新しいウィンドウへ移す
    MoveToNewWindow(u64),
    /// タブ (文書の id) を別のウィンドウの最後へ移す
    MoveToWindow { doc: u64, to: WindowId },
    /// タブ (文書の id) をドラッグでウィンドウから切り離す (カーソルの位置は `Sys` から取る)
    TearOff(u64),
    /// 確認に答えたうえで、保存を続ける
    SaveConfirmed {
        id: u64,
        path: PathBuf,
        then: Then,
        ok: Confirmed,
    },
    /// 確認の画面から「名前を付けて保存」を選んだ
    SaveAsFor(u64, Then),
    /// 未保存の編集を捨てて読み直す
    ReloadNow(u64, Enc),
    /// 大きなファイルを確認のうえ開く
    OpenAnyway(PathBuf),
    /// 文字コードを指定して (新しいタブで) 開く
    OpenAs(PathBuf, Enc),
    /// 確認のうえ、Markdown のリンクの行き先を Windows の関連付けで開く
    OpenLinkNow(std::ffi::OsString),
    DismissModal,
    /// 検索バーを開く (true なら置換の行も表示する)
    OpenFind(bool),
    CloseFind,
    FindNext,
    FindPrev,
    ReplaceOne,
    ReplaceAll,
    /// プレビューで編集中のブロックへ書式を付ける (ツールバー・「書式」メニュー)
    Format(view::FormatCmd),
    /// Markdown のタブの表示モードを選ぶ (ボタン・「表示」メニュー)
    SetView(ViewMode),
    /// Markdown のタブの表示モードを ソース → 分割 → プレビュー の順に切り替える (Ctrl+E)
    CycleView,
    /// タブのドラッグで並べ替える。文書 `doc` を、並び `order` (文書の id) の中での位置へ動かす。
    /// 位置は実行するときに、いま残っている文書だけで数え直す (同じフレームの先の操作でタブが
    /// 閉じられても、前後のタブとの関係を保つ)。選択中の文書は変えない
    MoveTab { doc: u64, order: Vec<u64> },
    /// タブを、この並び (文書の id) にする (複数選択したタブをまとめて動かすとき)。並びに無い
    /// 文書は後ろへ、いま無い文書は飛ばす。選択中の文書は変えない
    ReorderTabs(Vec<u64>),
    /// 確認の画面が出たとき、並べ替えの途中のタブを元の並びと選択へ戻す (確認の画面が出ていても行う)
    RestoreTabs { order: Vec<u64>, active: Option<u64> },
    /// Ctrl+クリック: タブ (文書の id) を複数選択に加える / 外す
    ToggleTabSel(u64),
    /// Shift+クリック: 選択中のタブからこのタブ (文書の id) までを複数選択にする
    RangeTabSel(u64),
    /// 文書 (id) のタブを選択する (タブのドラッグを離したとき。同じフレームの他の操作で
    /// 並びが変わっても取り違えない)
    SelectDoc(u64),
}

/// タブの題名の左の空き。選択中のタブの題名を、選択の背景 (青) の左端からこの幅だけ離して書く。
/// 題名のボタンは枠なし (`frame(false)`) で、egui は枠なしのボタンの内側の余白を 0 にするので、
/// 題名の文字列の先頭の空き (`LayoutJob` の `leading_space`) で離す
const TAB_TITLE_PAD_X: f32 = 8.0;

/// 変更ありの印 (●) の色。暗い配色と明るい配色で、背景に合わせて濃さを変える
fn modified_mark_color(dark: bool) -> egui::Color32 {
    if dark {
        egui::Color32::from_rgb(255, 150, 40)
    } else {
        egui::Color32::from_rgb(230, 110, 0)
    }
}

/// タブの題名。変更ありなら、先頭にオレンジ色の「●」を付ける。題名の文字の色は
/// `PLACEHOLDER` にして、ボタンの状態 (選択・ホバー) の色で描かせる
fn tab_title_job(ui: &egui::Ui, modified: bool, title: &str) -> egui::text::LayoutJob {
    let font = egui::TextStyle::Button.resolve(ui.style());
    let mut job = egui::text::LayoutJob::default();
    // 先頭の空き (選択の背景の左端と題名の間)
    let mut lead = TAB_TITLE_PAD_X;
    if modified {
        job.append(
            "● ",
            lead,
            egui::TextFormat::simple(font.clone(), modified_mark_color(ui.visuals().dark_mode)),
        );
        lead = 0.0;
    }
    job.append(title, lead, egui::TextFormat::simple(font, egui::Color32::PLACEHOLDER));
    job
}

/// 題名ボタンで受け付けた主ボタンの押下 (離すまで持つ)
#[derive(Clone, Copy, Debug, PartialEq)]
struct TabDown {
    doc: u64,
    pos: egui::Pos2,
    /// 押したとき Ctrl か Shift があった (ドラッグを始めない)
    ctl: bool,
    cmd: bool,
    /// 押した位置から `TAB_DRAG_START` 以上動いたことがある (戻っても残る)
    moved: bool,
    /// 押している間に Esc で取り消した (離しても何もしない)
    esc: bool,
    /// その Esc がこのフレームの入力で付いた (並べ替えを元へ戻すのは、このときだけ。次のフレームへは持ち越さない)
    esc_new: bool,
}

/// タブの列が見る入力 (届いた順)
#[derive(Clone, Copy, Debug)]
enum TabEv {
    Move(egui::Pos2),
    Press { pos: egui::Pos2, cmd: bool, shift: bool },
    Release { pos: egui::Pos2, cmd: bool, shift: bool },
}

/// 同じウィンドウの中のタブの並べ替え (ドラッグの途中)
#[derive(Clone, Debug, PartialEq)]
struct TabReorder {
    /// ドラッグしている文書
    doc: u64,
    /// ドラッグを始めたときのタブの並び (文書の id。Esc で戻す先)
    orig_order: Vec<u64>,
    /// Esc で取り消した (ボタンを離すまで、並べ替えも切り離しもしない)
    cancelled: bool,
    /// タブをつかんだ位置 (タブの左端からポインタまで。点)。ドラッグの間、タブをこの位置で
    /// ポインタに付けて描き、入れる位置はタブの中央で決める
    grab_x: f32,
    /// 複数選択したタブをまとめて動かしているときの、そのタブ (並びの順。`doc` を含む)。
    /// 1 つだけなら空
    group: Vec<u64>,
    /// ドラッグを始める前に選択中だったタブ (ドラッグを始めるとつかんだタブを選択中にするので、
    /// Esc でこれへ戻す)
    orig_active: Option<u64>,
    /// ドラッグを始める前の複数選択 (複数選択の外のタブをドラッグすると、選択中のタブが外に出て
    /// 複数選択が解けるので、Esc でこれへ戻す)
    orig_sel: Vec<u64>,
}

impl TabReorder {
    /// 動かしているタブ (並びの順)
    fn members(&self) -> Vec<u64> {
        if self.group.is_empty() {
            vec![self.doc]
        } else {
            self.group.clone()
        }
    }

    /// ドラッグを始めたときの並びで、いまも残っている文書 (`present`) の中での `doc` の位置。
    /// ドラッグの途中で他のタブが閉じられても、残ったタブとの前後関係で元へ戻せる
    fn orig_index(&self, present: &[u64]) -> usize {
        self.orig_order
            .iter()
            .filter(|d| present.contains(d))
            .position(|d| *d == self.doc)
            .unwrap_or(0)
    }
}

/// 変換中の IME まわりの異常 (原因調査用の記録に使う)
#[derive(Default, Clone, PartialEq, Eq, Debug)]
struct ImeDiag {
    /// フレームの出力に IME の欄が無い (egui-winit が `set_ime_allowed(false)` を呼ぶ)
    no_ime_output: bool,
    /// ソースの編集欄にフォーカスが無い
    source_unfocused: bool,
}

/// 変換中の異常の状態が変わったときだけ、記録する 1 行を返す。
/// 変換中でなければ状態を戻す (異常のまま終わったときは、その旨を 1 行返す)
fn ime_diag_line(
    prev: &mut ImeDiag,
    composing: bool,
    now: ImeDiag,
    focused: Option<egui::Id>,
) -> Option<String> {
    if !composing {
        let was = std::mem::take(prev);
        return (was != ImeDiag::default()).then(|| "IME 変換が終わった (変換中に異常があった)".to_string());
    }
    if *prev == now {
        return None;
    }
    *prev = now.clone();
    Some(format!(
        "IME 変換中: IME の欄の出力 {}、ソースの編集欄のフォーカス {} (フォーカスの先: {:?})",
        if now.no_ime_output { "なし (IME を切り離す)" } else { "あり" },
        if now.source_unfocused { "なし" } else { "あり" },
        focused
    ))
}

/// IME の変換確定 (Enter) が改行や「次を検索」として二重に処理されるのを防ぐ。
///
/// 原因: Windows の winit は、IME が処理中のキー入力を論理キー `Named(Process)` として
/// 通知する。egui-winit 0.29 はこれを `None` とみなし、物理キー (Enter) へフォールバックして
/// `Event::Key { key: Enter }` を発行してしまう。そのため確定の Enter が
/// `Event::Ime(Commit)` と別に TextEdit へ届き、改行が入る。
/// 対策: 変換中、および確定直後の Enter の押下イベントを入力から取り除く。
#[derive(Default)]
struct ImeGuard {
    /// 変換中 (未確定文字列がある) か
    composing: bool,
    /// 変換中の未確定文字列 (IME から取得した文節情報との照合用)
    preedit: String,
    /// 変換中の文節 (取得できなければ空 = 全体を 1 つの範囲として扱う)
    segs: Vec<ime::Segment>,
    /// 直近の Commit の時刻 (egui の time)
    last_commit: Option<f64>,
    /// 直近の Commit の後に、まだ取り除ける Enter の数 (Commit のたびに 1 に戻る。
    /// 今の変換の間にすでに Enter を取り除いていたときは 0)。
    /// 確定の Enter は 1 回だけなので、猶予の間でも 2 回目以降の Enter は本物の改行として通す
    commit_enter_budget: u32,
    /// 最後の (空でない) Preedit の後に来た「空の Preedit / Disabled」の数。
    /// 最後の Preedit 以降に Commit が来ていれば None
    ends_since_preedit: Option<u32>,
    /// 取り除いた Enter の押下が、まだ離されていない (Enter の離した通知 `pressed: false` が
    /// まだ来ていない) とき、最後に取り除いた (または Commit が来た) 時刻。
    /// 同じ物理的な 1 回の押下が、変換中の Enter と確定後の遅れた Enter の 2 つに分かれて
    /// 届くことがあるため、離されるまで (猶予の間は) 続く Enter の押下も同じものとして取り除く。
    /// 離した通知が来たら、その後の押下は本物の Enter として通す
    enter_held_since: Option<f64>,
    /// 今の変換の間に Enter の押下を取り除いたか
    dropped_enter_in_composition: bool,
    /// 最後に Ime イベント (Enabled / Preedit / Commit / Disabled) が来た時刻
    last_ime_at: Option<f64>,
    /// OS の IME がいま変換中か (`ime::os_composing`)。Enter が来たフレームの前に、
    /// 呼び出し側が調べて入れる。調べていない・取得できないときは `None`
    os_composing: Option<bool>,
    /// 変換中のまま固まった状態を解除した (記録に書くための印。書いたら呼び出し側が下ろす)
    released: bool,
    /// 変換を始めたときの選択中の文書 (変換の途中でタブが切り替わったかを見る)
    doc: Option<u64>,
    /// 変換の途中でタブが切り替わったので、その変換は確定したものとして終えた。切り替え前の変換に
    /// 属する遅れた IME の通知 (Preedit / Commit / Disabled) は、次の変換の開始 (Enabled) まで捨てる
    /// (切り替え先の文書の本文や選択を変えないため)
    stale: bool,
}

impl ImeGuard {
    /// 確定の Enter が Commit の前後どちらに来ても取り除くための猶予 (秒)。
    /// Enter の離した通知が届かなかったときも、この時間が過ぎれば Enter を通す
    const GRACE: f64 = 0.05;

    /// 変換中のまま、Ime イベントがこの時間 (秒) 来ないときに Enter が来たら、
    /// IME はもう終わっている (アプリだけが変換中と思っている) とみなして解除する。
    /// 候補を選びながら考えている間も、Enter が来た時点で OS の IME が変換中なら解除しない
    const STUCK_SECS: f64 = 3.0;

    /// 入力を整える前に呼ぶ。選択中の文書が `active` で、変換の途中に切り替わっていたら、その変換を
    /// 確定したものとして終える (未確定文字列の扱いは egui に任せる。保持はしない)
    fn note_active(&mut self, active: Option<u64>) {
        if self.composing && self.doc != active {
            self.composing = false;
            self.preedit.clear();
            self.segs.clear();
            self.ends_since_preedit = None;
            self.stale = true;
        }
        if !self.composing {
            self.doc = active;
        }
    }

    /// 入力イベントを整える (確定の Enter と、偽の確定を取り除く)。
    ///
    /// 偽の確定: winit 0.30 (Windows) は変換の終了 (WM_IME_ENDCOMPOSITION) 時に、IME の
    /// 確定文字列 (GCS_RESULTSTR) が残っていると、それを Commit として送る。一度候補を
    /// 出した後は古い確定文字列が残るため、Backspace で未確定文字列をすべて消すと、
    /// 消したはずの文字が確定として挿入されてしまう。
    /// 本当の確定では、未確定文字列の後に Disabled が 1 つ来てから Commit が来る。
    /// 偽の確定では、未確定文字列を消した通知 (空の Preedit か Disabled) がその前に
    /// もう 1 つ来る。そこで 2 つ以上来た後の Commit は捨て、空の Preedit に置き換える
    /// (TextEdit に未確定文字列が残っていれば、それを消すため)。
    ///
    /// 変換の取り消し: 変換中に Disabled が来たとき (取り消し)、egui は未確定文字列を
    /// 本文へ挿入したまま残してしまう (Disabled は何も消さない)。そこで Disabled の直前に
    /// 空の Preedit を挿入し、egui に未確定文字列を消させる。後から本物の Commit が来ても、
    /// egui は消した位置 (カーソルが元の位置と同じ) へ確定文字列を挿入するので影響しない。
    /// この挿入した空の Preedit は、上の偽の確定の判定には数えない。
    fn filter(&mut self, time: f64, events: &mut Vec<egui::Event>) {
        let mut out = Vec::with_capacity(events.len() + 1);
        for e in events.drain(..) {
            if matches!(e, egui::Event::Ime(_)) {
                self.last_ime_at = Some(time);
            }
            if self.stale
                && matches!(
                    &e,
                    egui::Event::Ime(
                        egui::ImeEvent::Preedit(_) | egui::ImeEvent::Commit(_) | egui::ImeEvent::Disabled
                    )
                )
            {
                continue;
            }
            match &e {
                // 新しい変換の開始: 前の変換の数え上げを持ち越さない
                egui::Event::Ime(egui::ImeEvent::Enabled) => {
                    self.stale = false;
                    self.ends_since_preedit = None;
                    self.dropped_enter_in_composition = false;
                    out.push(e);
                }
                egui::Event::Ime(egui::ImeEvent::Preedit(t)) if !t.is_empty() => {
                    if !self.composing {
                        self.dropped_enter_in_composition = false;
                    }
                    self.ends_since_preedit = Some(0);
                    self.composing = true;
                    self.preedit = t.clone();
                    out.push(e);
                }
                egui::Event::Ime(egui::ImeEvent::Preedit(_)) => {
                    if let Some(n) = &mut self.ends_since_preedit {
                        *n += 1;
                    }
                    self.composing = false;
                    self.preedit.clear();
                    out.push(e);
                }
                egui::Event::Ime(egui::ImeEvent::Disabled) => {
                    if let Some(n) = &mut self.ends_since_preedit {
                        *n += 1;
                    }
                    if self.composing {
                        out.push(egui::Event::Ime(egui::ImeEvent::Preedit(String::new())));
                    }
                    self.composing = false;
                    self.preedit.clear();
                    out.push(e);
                }
                egui::Event::Ime(egui::ImeEvent::Commit(_)) => {
                    let fake = self.ends_since_preedit.is_some_and(|n| n >= 2);
                    self.ends_since_preedit = None;
                    self.composing = false;
                    self.preedit.clear();
                    if fake {
                        out.push(egui::Event::Ime(egui::ImeEvent::Preedit(String::new())));
                    } else {
                        self.last_commit = Some(time);
                        // 今の変換の間に Enter を取り除いていれば、それが確定の Enter。
                        // まだなら、確定の後に遅れて届く Enter を 1 回だけ取り除く
                        self.commit_enter_budget = if self.dropped_enter_in_composition {
                            0
                        } else {
                            1
                        };
                        self.dropped_enter_in_composition = false;
                        if let Some(t) = &mut self.enter_held_since {
                            *t = time; // 猶予は確定からの時間で数える
                        }
                        out.push(e);
                    }
                }
                egui::Event::Key {
                    key: Key::Enter,
                    pressed: false,
                    ..
                } => {
                    // 離された: これ以降の押下は新しい押下。確定の Enter の押下が
                    // アプリに届かないまま (変換の処理に取られて) 離された場合も、
                    // 確定の後の Enter 用に残っている取り除く権利は、ここで使い切ったものとする
                    // (残すと、次の本物の Enter が 1 回だけ取り除かれてしまう)
                    self.enter_held_since = None;
                    self.commit_enter_budget = 0;
                    out.push(e);
                }
                egui::Event::Key {
                    key: Key::Enter,
                    pressed: true,
                    ..
                } => {
                    if self.composing {
                        let idle = self.last_ime_at.is_some_and(|t| time - t >= Self::STUCK_SECS);
                        if idle && self.os_composing != Some(true) {
                            // 変換中のまま固まっている: 変換を終える。未確定文字列は本文に残る (消さない)。
                            // egui の IME の状態は Disabled で戻す。この Enter は確定のつもりで押されたものなので、
                            // 改行としては通さない (押し続けの繰り返しも同じ押下の続きとして捨てる)
                            self.composing = false;
                            self.preedit.clear();
                            self.segs.clear();
                            self.ends_since_preedit = None;
                            self.dropped_enter_in_composition = false;
                            self.released = true;
                            out.push(egui::Event::Ime(egui::ImeEvent::Disabled));
                            self.enter_held_since = Some(time);
                            continue;
                        } else {
                            self.dropped_enter_in_composition = true;
                            self.enter_held_since = Some(time);
                            continue;
                        }
                    }
                    // 取り除いた押下がまだ離されていない間 (猶予の間) の Enter は、同じ押下の続き
                    if let Some(t) = self.enter_held_since {
                        if time - t <= Self::GRACE {
                            self.enter_held_since = Some(time);
                            continue;
                        }
                        self.enter_held_since = None;
                    }
                    // 確定の直後 (猶予の間) の Enter は 1 回だけ取り除く。それ以降は本物の Enter
                    let after_commit = self.last_commit.is_some_and(|c| time - c <= Self::GRACE);
                    if after_commit && self.commit_enter_budget > 0 {
                        self.commit_enter_budget -= 1;
                        continue;
                    }
                    out.push(e);
                }
                _ => out.push(e),
            }
        }
        *events = out;
    }
}

/// バックグラウンドの読み込みの種類
enum LoadKind {
    /// 新しいタブで開く
    Open,
    /// 開いている文書を、文字コードを指定して読み直す。
    /// `generation` は読み込みを始めた時点の文書の世代 (`Doc::generation`)。
    /// 読み込み中に文書が変わっていたら、結果は取り込まずに捨てる
    Reload { doc_id: u64, generation: u64 },
}

/// 読み込みを頼んだ時点の、ユーザーの操作の状態。読み込みが終わったときに、
/// その間にユーザーが別のタブへ移った・別の欄へフォーカスを移したのなら、
/// 新しいタブを勝手に選択したり、フォーカスを奪ったりしないために使う
struct LoadOrigin {
    /// 選択していた文書
    active_doc: Option<u64>,
    /// フォーカスのあった欄
    focus: Option<egui::Id>,
    /// 選択していた文書の編集の世代 (`Doc::generation`)。読み込みの間に同じタブへ
    /// 入力を続けていた (世代が進んだ) なら、新しいタブを選択して入力の行き先を奪わない
    active_generation: Option<u64>,
}

/// バックグラウンドのスレッドで実行中の読み込み
struct PendingLoad {
    /// 読み込みを頼んだウィンドウ。結果は、そのウィンドウのフレームの最後に取り込む
    window: WindowId,
    path: PathBuf,
    /// 同じファイルかどうかの判定用 (`fileio::FileKey`)
    key: fileio::FileKey,
    kind: LoadKind,
    origin: LoadOrigin,
    rx: mpsc::Receiver<Result<fileio::Loaded, fileio::LoadError>>,
}

/// 読み込みの結果を伝える状態表示 (デコードエラー・改行コードの混在)
fn load_notes(lossy: bool, mixed_eol: bool, eol: Eol) -> String {
    let mut s = String::new();
    if lossy {
        s.push_str(" ※デコードできないバイトがありました");
    }
    if mixed_eol {
        s.push_str(&format!(
            " ※改行コードが混在しています。保存時は {} に統一されます",
            eol.label()
        ));
    }
    s
}

/// ウィンドウの番号。起動中は変わらず、使い回さない
type WindowId = u64;

/// エディタのウィンドウの viewport の id。ウィンドウの番号だけから決まる
fn window_viewport_id(id: WindowId) -> egui::ViewportId {
    egui::ViewportId::from_hash_of(("editor", id))
}

/// 1 つのウィンドウに見えるタブの列 (文書の id の並び)。文書そのものは `Core::docs` が持つ。
/// ウィンドウの描画・操作のコード (`Ctl`) が、これまでどおり「タブの番号」で文書を
/// 扱えるように、文書の表 (`map`) とタブの並び (`order`) を束ねる
struct Tabs<'a> {
    map: &'a mut HashMap<u64, Doc>,
    order: &'a mut Vec<u64>,
}

impl Tabs<'_> {
    fn len(&self) -> usize {
        self.order.len()
    }

    fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    fn get(&self, idx: usize) -> Option<&Doc> {
        self.order.get(idx).and_then(|id| self.map.get(id))
    }

    /// タブの並びの順に文書をたどる
    fn iter(&self) -> impl Iterator<Item = &Doc> + '_ {
        self.order.iter().filter_map(|id| self.map.get(id))
    }

    /// 文書を、このウィンドウの最後のタブとして加える
    fn push(&mut self, d: Doc) {
        self.order.push(d.id);
        self.map.insert(d.id, d);
    }

    /// タブを取り除いて、その文書を返す
    fn remove(&mut self, idx: usize) -> Doc {
        let id = self.order.remove(idx);
        self.map.remove(&id).expect("タブの文書がある")
    }

    /// `idx` のタブの文書を、別の文書に置き換える (古い文書を返す)
    fn replace(&mut self, idx: usize, d: Doc) -> Doc {
        let old = self.map.remove(&self.order[idx]).expect("タブの文書がある");
        self.order[idx] = d.id;
        self.map.insert(d.id, d);
        old
    }

    /// タブを `from` から `to` (移した後の位置) へ動かす。文書は動かさない
    fn move_to(&mut self, from: usize, to: usize) {
        let id = self.order.remove(from);
        self.order.insert(to, id);
    }

    /// 開いているすべての文書 (他のウィンドウのタブも含む)
    fn all(&self) -> impl Iterator<Item = &Doc> + '_ {
        self.map.values()
    }
}

impl std::ops::Index<usize> for Tabs<'_> {
    type Output = Doc;
    fn index(&self, idx: usize) -> &Doc {
        &self.map[&self.order[idx]]
    }
}

impl std::ops::IndexMut<usize> for Tabs<'_> {
    fn index_mut(&mut self, idx: usize) -> &mut Doc {
        self.map.get_mut(&self.order[idx]).expect("タブの文書がある")
    }
}

/// タブ 1 枚の理想の幅 (論理ポイント)。これより広くはしない
const TAB_MAX_WIDTH: f32 = 240.0;
/// タブの幅の下限。これより狭くはせず、収まらないときは横スクロールにする
const TAB_MIN_WIDTH: f32 = 80.0;
/// タブを列の端で止めているときに、列をスクロールする速さ (点/秒)
const TAB_EDGE_SCROLL_SPEED: f32 = 600.0;
/// 複数のタブを動かしているとき、ポインタが列の端からこれだけ (点) の内側に入ったらスクロールする
const TAB_EDGE_ZONE: f32 = 16.0;
/// タブのドラッグを始める、押した位置からの距離 (点)
const TAB_DRAG_START: f32 = 6.0;
/// タブの幅がこれより狭いとき、「×」は選択中のタブとポインタの下のタブだけに出す
const TAB_CLOSE_ALWAYS_WIDTH: f32 = 110.0;

/// 全タブ共通の幅を決める (Chrome と同じ)。`reserved` は、タブ以外が列の中で取る幅
/// (「+」ボタンと、各項目の間の隙間)。`n` 枚が `max` で収まるなら `max`、収まらなければ
/// 残りの幅を等分して縮め、`min` を下回るときは `min` で止める (はみ出しは横スクロール)
/// `ui` の今の位置に、部品の egui の id が `id` だけで決まる子の `Ui` (幅 `width`) を作って
/// `add` で描き、使った範囲を `ui` に割り当てる。
///
/// egui 0.29 の子の `Ui` (`push_id` など) は、中の部品の id に親の通し番号を混ぜるので、
/// 同じ `id_salt` でも、描く順が変わると中の部品の id が変わる (ドラッグ中のタブの並べ替えで
/// ドラッグが途切れる)。ここでは親を持たない `Ui` を作ることで、描く順に依らない id にする
fn keyed_child<R>(
    ui: &mut egui::Ui,
    id: egui::Id,
    width: f32,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let h = ui.available_height();
    let h = if h.is_finite() && h > 0.0 { h } else { 1000.0 };
    let max = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(width.max(1.0), h));
    let mut b = egui::UiBuilder::new()
        .max_rect(max)
        .layout(egui::Layout::top_down(egui::Align::Min))
        .style(ui.style().clone());
    if !ui.is_enabled() {
        b = b.disabled();
    }
    let mut child = egui::Ui::new(ui.ctx().clone(), ui.layer_id(), id, b);
    child.set_clip_rect(ui.clip_rect());
    let r = add(&mut child);
    ui.advance_cursor_after_rect(child.min_rect());
    r
}

fn tab_width(n: usize, available: f32, reserved: f32, max: f32, min: f32) -> f32 {
    if n == 0 {
        return max;
    }
    let each = (available - reserved) / n as f32;
    if !each.is_finite() {
        return max;
    }
    each.min(max).max(min)
}

/// マウスで閉じた直後に、タブの幅を据え置く状態 (Chrome と同じ: ポインタがタブの列から
/// 出るまで、残りのタブを広げない。続けて閉じるとき、ボタンが動かずに済む)
#[derive(Clone, Copy, Debug, PartialEq)]
struct TabFreeze {
    /// 据え置く幅
    width: f32,
    /// 閉じた後のタブの枚数。これと違う枚数になったら (新規・ショートカットで閉じる・
    /// 出し入れ) 据え置きをやめる
    n_tabs: usize,
}

/// 今のフレームで使うタブの幅と、次のフレームへ持ち越す据え置きの状態を決める。
/// 据え置くのは、枚数が据え置いたときのままで、ポインタがタブの列の上にあり、据え置いた幅が
/// 通常の幅より広くない (広いと、本来収まるのにはみ出してしまう) ときだけ
fn tab_freeze_step(
    freeze: Option<TabFreeze>,
    n_tabs: usize,
    hovering: bool,
    computed: f32,
) -> (f32, Option<TabFreeze>) {
    match freeze {
        Some(f) if f.n_tabs == n_tabs && hovering && f.width <= computed + 0.5 => {
            (f.width, Some(f))
        }
        _ => (computed, None),
    }
}

/// マウスで閉じようとした文書 (`pending`) の後始末を 1 フレーム分進める。
/// 文書がこのウィンドウから無くなったら、残りの枚数で据え置きを始める。まだ残っていて、
/// 確認の画面も出ていなければ (取り消された)、据え置きの予約を捨てる
fn pending_close_step(
    pending: Option<(u64, f32)>,
    doc_present: bool,
    modal_open: bool,
    n_tabs: usize,
) -> (Option<TabFreeze>, Option<(u64, f32)>) {
    match pending {
        Some((_, width)) if !doc_present => (Some(TabFreeze { width, n_tabs }), None),
        Some(p) if modal_open => (None, Some(p)),
        _ => (None, None),
    }
}

/// 1 つのウィンドウの状態のうち、タブの並び以外
struct WinUi {
    id: WindowId,
    viewport: egui::ViewportId,
    /// 選択中のタブの番号 (`WindowState::tabs` の添字)
    active: usize,
    /// 表示を待っている確認・お知らせ。先頭を表示し、新しいものは後ろへ足す
    /// (保存の途中の確認が、別の通知で上書きされて続きの操作を失わないように)
    modals: VecDeque<Modal>,
    status: String,
    /// このウィンドウは、未保存の確認なしに閉じてよい (確認に答えた後)
    allow_exit: bool,
    /// このウィンドウを閉じる。ホスト (`Host::update`) が取り除く
    closing: bool,
    /// ホストが「閉じる要求」を伝えてきた (OS からの終了要求など)。
    /// 次のフレームで、ウィンドウの閉じるボタンと同じ扱いにする
    close_asked: bool,
    ime_guard: ImeGuard,
    /// 変換中の IME まわりの異常の記録 (状態が変わったときだけ書くため、前回の状態を覚える)
    ime_diag: ImeDiag,
    focus_editor: bool,
    last_title: String,
    find: FindState,
    /// このフレームの検索の現在位置 (件数の表示と強調で共有する)
    find_pos: FindPos,
    /// 一致箇所を画面内にスクロールする要求 (文書id, 文字位置)。次の描画で処理する
    scroll_req: Option<(u64, usize)>,
    /// プレビューで見せる見出しの名前 (`#名前` のリンクを開いたとき。見せたら空にする)
    md_scroll_to: Option<String>,
    /// プレビューの編集へ渡す書式の指示 (ツールバー・書式メニュー)。次の描画で渡す
    format_cmd: Option<view::FormatCmd>,
    /// プレビューで編集中のブロックの書式の状態 (文書の id, 状態。ツールバーの表示用)
    md_edit_info: Option<(u64, view::EditInfo)>,
    /// プレビューで続けて打った文字を履歴で 1 つにまとめるための記録 (文書の id, 打った後の版, 時刻)
    md_typing: Option<(u64, u64, f64)>,
    /// 分割表示のスクロール位置の同期の状態
    md_sync: markdown::sync::MdSync,
    /// Markdown のソースの色分けの結果の使い回し (本文の版が変わるまで)
    md_src_color: Option<MdSrcColor>,
    /// タブの列をスクロールして見せ終わった、選択中の文書 (選択が変わったときだけスクロールする)
    tab_shown: Option<u64>,
    /// マウスで閉じた直後のタブの幅の据え置き (`tab_freeze_step`)
    tab_freeze: Option<TabFreeze>,
    /// マウスで閉じようとした文書の id と、そのときのタブの幅。確認の画面を経て実際に
    /// 取り除かれたときに、据え置きを始める (`pending_close_step`)
    tab_freeze_pending: Option<(u64, f32)>,
    /// 同じウィンドウの中でタブをドラッグして並べ替えている途中 (`tab_bar`)。ドラッグを始めたときの
    /// 位置を控え、Esc で元へ戻す
    tab_reorder: Option<TabReorder>,
    /// この時刻 (egui の秒) までは、並びが変わったタブを滑らせる (並べ替えの後の動き)
    tab_anim_until: f64,
    /// 複数選択しているタブ (文書の id。選択中のタブを含む)。2 つ以上のときだけ意味を持つ
    tab_sel: Vec<u64>,
    /// 並べ替えの途中で Esc が押された (`Ctl::raw_input_hook` が記録し、`tab_bar` が消費する)
    reorder_esc: bool,
    /// 同じ入力の中の、押下の後に届いた取り消しの Esc: それぞれ、その前に届いた主ボタンの
    /// 押す・離すイベントの数 (`Ctl::raw_input_hook` が記録し、`tab_bar` が消費する)
    esc_marks: Vec<usize>,
    /// 次のフレームへ持ち越した入力 (`deferred_events`) の中の主ボタンのイベントに対する Esc の印
    /// (持ち越した入力の先頭からの数)
    deferred_marks: Vec<usize>,
    /// タブの列の層と、前のフレームで列が有効だったか (Esc をタブの取り消しとして受けてよい押下の判定)
    tab_covers: Vec<egui::Rect>,
    tab_enabled: bool,
    /// 各タブの題名ボタンの範囲 (点。`raw_input_hook` が、押したタブの判定に使う)
    tab_title_rects: Vec<(u64, egui::Rect)>,
    /// 前のフレームでボタンが押されていたタブ (文書の id・位置)。egui がまだドラッグとみなす前の
    /// Esc も、並べ替えの取り消しとして扱うため
    tab_press: Option<(u64, usize)>,
    /// 題名ボタンで受け付けた主ボタンの押下 (離すまで持つ)。離したことは egui のクリック・ドラッグの
    /// 判定ではなく、生の解放イベントで知る (動かした直後に離したときは egui はどちらも返さない)
    tab_down: Option<TabDown>,
    /// 前のフレームのタブの列の表示幅。変わったときに、選択中のタブが画面外なら見える所まで
    /// スクロールする (手動のスクロールとは争わない)
    tab_strip_w: f32,
    /// 自動インデントが次のフレームへ持ち越した入力 (`apply_auto_indent`) と、その入力の宛先の
    /// 文書の id。次のフレームの入力の先頭へ戻す。宛先がある (`Some`) ときは、そのとき宛先の
    /// 文書が選択中・フォーカス中でなければ、別のタブへ入力が流れ込まないよう捨てる。
    /// 宛先が無い (`None`) のは、タブやフォーカスを変えるショートカットの後ろの入力。
    /// 宛先は、そのショートカットを処理した後で決まるので、確かめずに戻す
    deferred_events: Option<(Option<u64>, Vec<egui::Event>)>,
    /// `deferred_events` の終わりの、まだ `ImeGuard` を通していない入力の数 (タブの操作の区切りで
    /// 持ち越した分)。残り (先頭側) は整理済み。次のフレームで、切り替え先の文書が決まった後に、
    /// 未整理の分だけを一度だけ整理する (0 なら全部整理済み)
    deferred_raw: usize,
    /// 前のフレームの終わりに、選択中の編集欄にフォーカスがあったか。
    /// `raw_input_hook` はフレームの外で呼ばれ、そのとき `ctx.memory` が指すのは
    /// 「最後に処理した viewport」のフォーカス (= 別のウィンドウかもしれない) なので、
    /// 自分のフレームの終わりに控えておく
    editor_focused: bool,
    /// 同じく、前のフレームの終わりにポインタのボタンが押されていたか
    pointer_down: bool,
    /// 「すべて終了」の途中で、このウィンドウの未保存の確認を出している
    /// (確認に答えても、すぐには閉じず、全ウィンドウの確認がそろってから閉じる)
    in_exit_all: bool,
    /// 「すべて終了」の確認に答え終わった (閉じてよい)
    exit_ok: bool,
    /// 直前の保存で出した、平文の複写を消せなかった通知 (保存は成功している)。
    /// 保存の続き (`resume`) が受け取り、続きがあれば `after_info` へ移す
    save_notice: Option<String>,
    /// 保存の続き (閉じる・終了) を、この通知を閉じた後まで待たせている。
    /// 通知を読む前にウィンドウが閉じて、平文が残った場所を確かめられなくなるのを防ぐ
    after_info: Option<(String, Then)>,
    /// このフレームの入力が、`raw_input_hook` から `update_ui` の完了までの間にある (処理中)。
    /// 持ち越しの入力を `raw_input` へ戻した後でも、フレームの前の `pump` がタブを動かすと、
    /// その入力が別の文書へ届いてしまう。処理中は動かさない (`Core::has_pending_input`)
    in_flight: bool,
    /// 次の入力 (`raw_input_hook`) へ、ボタンを離した通知を差し込む。タブをドラッグして
    /// 切り離すと、このウィンドウは OS のマウスの取り込みを失い、離した通知を受け取れないので、
    /// egui の「ボタンが押されたまま」の状態を、こちらで終わらせる
    synth_release: bool,
    /// このウィンドウのハンドル (まだ分からなければ 0)。最初の描画で、作るときに付けたタイトルの印
    /// から見つける (`Core::note_frame`)。フォーカスを得たときの `GetFocus` は控え
    hwnd: isize,
    /// 閉じるために、OS のウィンドウを隠し済み (`Sys::hide_closing_window`)
    close_hidden: bool,
    /// 前のフレームで、このウィンドウにフォーカスがあったか
    focused: bool,
    /// 作るときの位置と大きさ (切り離す・新しいウィンドウで開くとき)
    init_geom: Option<InitGeom>,
    /// 隠して作ったウィンドウを表示するときに、一度だけ `SetWindowPos` で置く外枠の左上
    /// (画面の物理ピクセル)。作る前の位置 (`ViewportBuilder::with_position`) は点で渡すが、
    /// egui-winit は主モニターの倍率で物理ピクセルに直すので、DPI の違うモニターでは外れる。
    /// 表示する前に物理ピクセルのまま置き直す (`Ctl::reveal_if_hidden`)
    place_at: Option<(i32, i32)>,
    /// 位置が決まっているウィンドウ (`init_geom` あり) は、隠した状態で作る
    /// (`ViewportBuilder::with_visible(false)`)。最初の仮の位置を一瞬でも見せないため
    hidden_start: bool,
    /// ホストが一度でも宣言したか (隠して作る指定は、最初の宣言にだけ付ける。
    /// egui は宣言のたびに `Visible` の命令を出してしまうため)
    declared: bool,
    /// ROOT が、隠して作る指定なしで宣言し直した (egui が保持する宣言の `visible: false` が消えた)。
    /// これより前に表示すると、保持された宣言から `Visible(false)` が出続けて、また隠れる
    /// (`declare_editor_windows`)
    redeclared: bool,
    /// 画面に出ているか。隠して作ったウィンドウは、置いてから表示するまで false
    shown: bool,
    /// 最初の描画 (作った直後の 1 回) が済んだか。ウィンドウとハンドルが実在する印
    ready: bool,
    /// 予備のウィンドウ: タブがまだ無い、隠れた先回りのウィンドウ (アプリが動いている間は
    /// いつも 1 つ用意しておき、切り離す・新しいウィンドウを開くときに文書を入れて使う)。
    /// 本物のウィンドウとは数えない
    spare: bool,
    /// 予備が使える状態になったことを記録した (`Core::trace_spare_ready` が一度だけ記録する)
    spare_ready_traced: bool,
    /// winit へ送りたい最終の可視状態。表示・隠すを 1 回の `pump` の中で何度行っても、
    /// 最後の状態だけを `Core::flush_visibility` が 1 度送る (古い `Visible(true)` が後から届いて、
    /// 隠したウィンドウが再び現れるのを防ぐ)
    vis_sync: Option<bool>,
    /// ネイティブの表示 (`Sys::show_window`: アクティブにして前面へ出す) をまだ行っていない。
    /// 大きさ・位置・タイトルは先に合わせ、表示は `Core::flush_visibility` が、その `pump` の
    /// 最終の可視状態が決まってから行う (表示してすぐ預けるとき、表示も前面化もしない)
    show_pending: bool,
    /// 作った時刻 (`Shared::clock` の秒)。ホストの見張り (`Core::watchdog_tick`) が、
    /// 隠して作ったウィンドウの表示までの猶予を測る
    created: f64,
    /// ホストが最初に宣言した時刻 (秒。計測用: 宣言から最初の描画までの時間を記録する)
    declared_at: f64,
    /// このウィンドウの、画面上の位置の情報 (毎フレーム公開する。まだ描いていなければ無し)
    geom: Option<tabdrag::WinGeom>,
    /// タブの列と各タブの範囲 (このウィンドウの中の点)。`tab_bar` が描くたびに更新する
    bar_local: Option<egui::Rect>,
    /// タブの列の、見えている範囲 (スクロールの切り抜き。このウィンドウの中の点)
    strip_vis_local: Option<egui::Rect>,
    tab_rects_local: Vec<(u64, egui::Rect)>,
    /// 前のフレームの終わりのポインタの位置 (ウィンドウの中の点)。`synth_release` で使う
    pointer_pos: Option<egui::Pos2>,
    /// タブをドラッグして運んでいる間だけ、タイトル行とメニューを隠している (`Core::hide_chrome`)。
    /// 戻すときに必要な値を持つ。隠していなければ None
    chrome_hidden: Option<HiddenChrome>,
    /// winit へ送った枠の状態 (true = 枠あり)。`Core::flush_chrome` が、`chrome_hidden` に
    /// 合わせて、変わったときだけ `Decorations` を送る
    deco_sent: bool,
    /// `Decorations(false)` を送った時点の `Shared::pass_epoch`。これより後のフレームになるまで、
    /// 隠して運ぶウィンドウを表示しない (`Core::flush_visibility`)
    deco_epoch: u64,
    /// ウィンドウごと運び始めたときの、つかんだ位置 (`grab`) の補間 (`tabdrag::glide_grab`)。
    /// 終わる・運び終わると None。補間の間は OS の移動ループを始めない
    glide: Option<Glide>,
    /// 直近に描いたメニューの高さ (点)。隠すときの、タブの列の位置の計算に使う
    menu_h: f32,
    /// 最大化・全画面で表示している (最後に公開した位置の情報から)
    maximized: bool,
    /// 運搬を取り消して元の位置へ戻した後、枠を戻してから最大化し直す (`Core::flush_chrome`)
    maximize_pending: bool,
    /// Esc でウィンドウごとの運搬を取り消して、預かっていたこのウィンドウへタブを戻したとき、
    /// 出し直す予約 (OS の移動ループが終わってから: `Core::serve_reshow`)。予約がある間は、
    /// タブを持つ普通のウィンドウ (予備ではない) として数えるが、隠れたままにする
    reshow: Option<Reshow>,
}

/// ウィンドウごと運び始めたとき、タブの列を画面上で動かさない位置から、つかんだタブが
/// カーソルの下に来る位置へ、なめらかに近づける (`grab` の補間)
#[derive(Clone, Copy, Debug, PartialEq)]
struct Glide {
    /// 始めた時刻 (`Shared::clock` の秒)
    start: f64,
    from: egui::Vec2,
    to: egui::Vec2,
}

/// タイトル行とメニューを隠したウィンドウが、戻すときに使う値
#[derive(Clone, Copy, Debug, PartialEq)]
struct HiddenChrome {
    /// 隠したメニューの高さ (点。戻す先の DPI で物理ピクセルにする)
    menu_pt: f32,
    /// 隠す前の内側の大きさ (点)。戻すときは、この大きさへ戻す
    /// (最小サイズで縮められなかった実測値に、メニューの高さを足さない)
    inner_pt: egui::Vec2,
    /// 隠したときの倍率と、タイトル行・枠の大きさ (物理ピクセル。外枠の左上から内側の左上まで)。
    /// 戻す先の倍率・枠の太さが OS から取れないときの代わり
    ppp: f32,
    offset: egui::Vec2,
}

/// 預かっていた元のウィンドウを出し直す予約 (`WinUi::reshow`)
#[derive(Clone, Copy, Debug)]
struct Reshow {
    /// 置く外枠 (画面の物理ピクセル)。`None` ならそのまま
    to: Option<egui::Rect>,
    /// 出した後で最大化し直す
    maximize: bool,
    since: f64,
    last_cancel: f64,
}

/// ドラッグの運搬が終わったウィンドウの、タイトル行とメニューを戻す待ち
/// (OS の移動ループが終わってから、元の位置へ広げて戻す: `Core::serve_chrome_restore`)
#[derive(Clone, Copy, Debug)]
struct ChromeRestore {
    win: WindowId,
    /// 戻す外枠 (画面の物理ピクセル)。`None` なら、タブの列をその場に残して広げる
    to: Option<egui::Rect>,
    /// 戻した後で最大化し直す
    maximize: bool,
    /// 待ち始めた時刻 (秒)。ループが終わらなくても、`DYING_TIMEOUT_SECS` で諦めて戻す
    since: f64,
    /// 最後に移動ループの取り消しを投函した時刻 (秒)
    last_cancel: f64,
}

/// 新しいウィンドウを作るときの位置と大きさ
#[derive(Clone, Copy, Debug, PartialEq)]
struct InitGeom {
    /// 外枠の左上 (画面の物理ピクセル)
    outer_min: egui::Pos2,
    /// 内側の大きさ (点)
    inner_size: egui::Vec2,
    /// 位置を点へ直すための、元のウィンドウの `pixels_per_point`
    ppp: f32,
}

impl WinUi {
    /// 作るときの位置と大きさを決める (位置は、作った後の置き直しの目標にもなる)
    fn set_init(&mut self, init: Option<InitGeom>) {
        self.init_geom = init;
        self.place_at = init.map(|g| (g.outer_min.x.round() as i32, g.outer_min.y.round() as i32));
        // 位置が決まっているウィンドウは、隠して作って、置いてから見せる
        self.hidden_start = init.is_some();
        self.shown = init.is_none();
    }

    /// 預かっていたウィンドウを普通の予備へ昇格するとき: ハンドル・viewport・宣言の状態だけ残し、
    /// 編集用の UI の状態 (検索バー・確認の画面・選択など) は作りたての状態へ戻す。
    /// 戻さないと、前の持ち主の状態が、予備を次に使うウィンドウへ持ち越される
    fn reset_editing_state(&mut self) {
        let old = std::mem::replace(self, WinUi::new(self.id));
        self.hwnd = old.hwnd;
        self.init_geom = old.init_geom;
        self.hidden_start = true;
        self.declared = old.declared;
        self.redeclared = old.redeclared;
        self.shown = false;
        self.ready = old.ready;
        self.spare = true;
        self.spare_ready_traced = old.spare_ready_traced;
        self.vis_sync = old.vis_sync;
        self.created = old.created;
        self.declared_at = old.declared_at;
        // 枠の状態は winit の実際の状態 (まだ送っていない戻しも `flush_chrome` が送る)
        self.deco_sent = old.deco_sent;
        self.menu_h = old.menu_h;
    }

    fn new(id: WindowId) -> Self {
        WinUi {
            id,
            viewport: window_viewport_id(id),
            active: 0,
            modals: VecDeque::new(),
            status: "準備完了".into(),
            allow_exit: false,
            closing: false,
            close_asked: false,
            ime_guard: ImeGuard::default(),
            ime_diag: ImeDiag::default(),
            focus_editor: true,
            last_title: String::new(),
            find: FindState::default(),
            find_pos: FindPos::default(),
            scroll_req: None,
            md_scroll_to: None,
            format_cmd: None,
            md_edit_info: None,
            md_typing: None,
            md_sync: Default::default(),
            md_src_color: None,
            tab_shown: None,
            tab_freeze: None,
            tab_freeze_pending: None,
            tab_reorder: None,
            tab_anim_until: 0.0,
            tab_sel: Vec::new(),
            reorder_esc: false,
            esc_marks: Vec::new(),
            deferred_marks: Vec::new(),
            tab_covers: Vec::new(),
            tab_enabled: false,
            tab_title_rects: Vec::new(),
            tab_press: None,
            tab_down: None,
            tab_strip_w: 0.0,
            deferred_events: None,
            deferred_raw: 0,
            editor_focused: false,
            pointer_down: false,
            in_exit_all: false,
            exit_ok: false,
            save_notice: None,
            after_info: None,
            in_flight: false,
            synth_release: false,
            hwnd: 0,
            close_hidden: false,
            focused: false,
            init_geom: None,
            place_at: None,
            hidden_start: false,
            declared: false,
            redeclared: false,
            shown: true,
            ready: false,
            spare: false,
            spare_ready_traced: false,
            vis_sync: None,
            show_pending: false,
            created: 0.0,
            declared_at: 0.0,
            geom: None,
            bar_local: None,
            strip_vis_local: None,
            tab_rects_local: Vec::new(),
            pointer_pos: None,
            chrome_hidden: None,
            deco_sent: true,
            deco_epoch: 0,
            glide: None,
            menu_h: 0.0,
            maximized: false,
            maximize_pending: false,
            reshow: None,
        }
    }
}

/// 1 つのウィンドウ。タブの並び (`tabs`、文書の id) と、それ以外の状態 (`ui`) に分けてあるのは、
/// 文書の表 (`Core::docs`) を借りながら、同時に `ui` も書き換えられるようにするため
struct WindowState {
    tabs: Vec<u64>,
    ui: WinUi,
}

impl WindowState {
    /// タブ `doc` をつかんでドラッグしたときに、まとめて動かすタブ (並びの順)。
    /// 複数選択の中のタブならその選択、そうでなければ空 (`doc` だけ)
    fn drag_group(&self, doc: u64) -> Vec<u64> {
        if self.ui.tab_sel.len() >= 2 && self.ui.tab_sel.contains(&doc) {
            self.tabs.iter().copied().filter(|d| self.ui.tab_sel.contains(d)).collect()
        } else {
            Vec::new()
        }
    }

    /// 予備のウィンドウとして今すぐ使える状態か (作られて最初の描画が済み、ROOT が宣言し直し、
    /// ハンドルが分かっていて、まだ空)。`Core::ready_spare` と、その記録の共通の条件
    fn spare_is_ready(&self) -> bool {
        let u = &self.ui;
        u.spare && u.ready && u.redeclared && u.hwnd != 0 && self.tabs.is_empty() && !u.closing
    }

    fn new(id: WindowId) -> Self {
        WindowState {
            tabs: Vec::new(),
            ui: WinUi::new(id),
        }
    }
}

/// 他のプロセス (2 回目以降の起動) から届いた「開く」の依頼。
/// 依頼した側 (待ち受けのスレッド) は `reply` の返事を待ち、引き受けた (`true`) ときだけ、
/// 起動した側に「渡せた」と伝えて終わらせる。断る (`false`)・返事が間に合わない
/// ときは、起動した側が自分でファイルを開く
pub(crate) struct ExtOpen {
    pub paths: Vec<PathBuf>,
    pub reply: mpsc::Sender<bool>,
}

/// ドラッグ中に届いた依頼を、処理できないまま待たせる最長 (これを過ぎたら断る)。
/// 待ち受け側が返事を待つ時間 (5 秒) より短い
const EXT_DRAG_WAIT: std::time::Duration = std::time::Duration::from_secs(4);

/// すべてのウィンドウで共有する状態 (文書・ウィンドウ以外)
struct Shared {
    next_id: u64,
    untitled_counter: usize,
    font_size: f32,
    wrap: bool,
    show_line_numbers: bool,
    /// Enter で現在行のインデントを引き継ぐか
    auto_indent: bool,
    /// 自動インデントで全角スペース (U+3000) も引き継ぐか (既定は切。ソースコードでの混入を避ける)
    indent_fullwidth: bool,
    /// 他から開いたファイル (2 回目以降の起動) を、今のウィンドウのタブで開くか。切なら新しいウィンドウ
    open_in_tab: bool,
    /// Markdown のタブで最後に選んだ表示モード (新しく開いた Markdown のタブの初期モード)
    markdown_view: ViewMode,
    /// Markdown のソース (編集画面) を色分けするか
    markdown_source_color: bool,
    /// settings.ini の `dataclasys_client` (メニューには無い。空なら自動)
    dataclasys_client: String,
    /// 最後にフォーカスのあった本物のエディタのウィンドウ (他から開いたファイルの行き先)
    last_focused: Option<WindowId>,
    /// 2 回目以降の起動から届くファイルの一覧の受け口 (単一インスタンスの待ち受けスレッドが送る)
    ext_rx: Option<mpsc::Receiver<ExtOpen>>,
    /// 届いたが、まだ処理していない依頼と、届いた時刻 (ドラッグ中は、処理できるまで待たせる。
    /// 長引いたら断る)
    ext_queue: VecDeque<(std::time::Instant, ExtOpen)>,
    /// バックグラウンドスレッドから描画を促すために使う
    ctx: egui::Context,
    /// 実行中の読み込み (どのウィンドウの頼みかは `PendingLoad::window`)
    loads: Vec<PendingLoad>,
    /// 他のウィンドウで開いている文書を開こうとした要求 (文書の id)。ホストが、その文書を
    /// 持つウィンドウを選択して前面に出す (ウィンドウの描画の中からは他のウィンドウを触れない)
    activate_requests: Vec<u64>,
    /// 「表示」の設定ファイルの場所。`None` なら保存しない (`APPDATA` が無いとき・テスト)
    settings_path: Option<PathBuf>,
    /// 最後に保存した (または読み込んだ) 設定。これと違えば保存する
    saved_settings: settings::Settings,
    /// 設定の保存に失敗したとき、次に再試行してよい時刻 (それまでは再試行しない)
    settings_retry_at: Option<std::time::Instant>,
    /// エディタのウィンドウのアイコン (読み込めなければ無し)
    icon: Option<Arc<egui::IconData>>,
    /// ウィンドウを増減する・文書をウィンドウの間で動かす・全体を終了する要求。
    /// ウィンドウの描画の中 (`Core::with_window`) ではウィンドウの一覧を触れないので、
    /// 要求として積み、`Core::pump` が処理する
    requests: Vec<Request>,
    /// 閉じる途中でないウィンドウの数 (`Core::with_window` が更新する)
    live_windows: usize,
    /// 他のウィンドウの (番号, 選択中のタブの名前)。タブの右クリックメニューの
    /// 「別のウィンドウへ移動」の行き先 (`Core::refresh_peers` が更新する)
    peers: Vec<(WindowId, String)>,
    /// 「すべて終了」の進行 (なければ `None`)
    exit: Option<ExitAll>,
    /// タブのドラッグ (ウィンドウの間) の状態。ドラッグしていなければ `None`
    drag: Option<tabdrag::DragSession>,
    /// ボタンを離した瞬間に、入力の反映待ちで移せなかった結合 (反映が済んだら実行する)
    pending_attach: Option<PendingAttach>,
    /// OS の移動ループが終わるのを待ってから閉じるウィンドウ (と、待ち始めた時刻)
    dying: Vec<Dying>,
    /// 運び終わったウィンドウの、タイトル行とメニューを戻す待ち (`Core::serve_chrome_restore`)
    chrome_restore: Vec<ChromeRestore>,
    /// 運搬中に、いずれかのエディタのウィンドウが Esc の押下を受け取った (`Ctl::raw_input_hook`)。
    /// `drag_tick` が一度だけ消費する。`escape_down()` は瞬間の状態しか見ないので、
    /// pump の間に押して離された Esc を取りこぼさないための記録。ドラッグの開始・終了で消す
    esc_seen: bool,
    /// 運んでいるタブを止めている、後ろのウィンドウの本文 (前に出すまでの時間を計る)
    body_hover: Option<BodyHover>,
    /// ポーリング (`escape_down`) でドラッグを取り消した Esc が、まだ押されたまま
    /// (離されるまで)。同じ Esc の押下イベントが、エディタに届いて検索バーを閉じないよう、
    /// フックで取り除く (`Ctl::raw_input_hook`)
    esc_consumed: bool,
    /// 描画のフレーム (ホストの更新・エディタのウィンドウの描画) の通し番号。各フレームの最初に進める。
    /// 命令は、それを送ったフレームが終わった後 (= 次のフレームの最初以降) に winit へ渡るので、
    /// 枠を外す命令を送ったのと同じフレームの中の表示は、まだ反映前
    pass_epoch: u64,
    /// ROOT へ終了 (`Close`) を一度送った (エディタのウィンドウが無くなった後)。
    /// 送った後の `Close` の通知は取り消さない (取り消すとプロセスが終わらない)
    root_close_sent: bool,
    /// 先回りして作ってある予備のウィンドウ (隠れていて、タブがまだ無い)。最初の本物の
    /// ウィンドウが表示された後に 1 つ作り、使われたらすぐ次を作る (`Core::warm_spare`)。
    /// ドラッグが切り離しなしで終わっても捨てない。「すべて終了」・見張り・本物のウィンドウが
    /// 無くなったときだけ片付ける
    spare: Option<WindowId>,
    /// ドラッグの間だけ預かっている、隠れた空のウィンドウ (`Core::park_carried`)。切り離して運んで
    /// いたウィンドウが、別のウィンドウのタブの列へ戻されて空になったとき、壊さずに隠して持つ。
    /// 同じドラッグの次の切り離しで、予備と同じように使う (作り直さない)。ドラッグが終わったら、
    /// 予備が無ければ予備になり、あれば捨てる (`Core::settle_parked`)。`WinUi::spare` も立てて、
    /// 予備と同じ除外 (本物のウィンドウに数えない・当たり判定に入れない・終了で閉じる) を受ける
    parked: Option<WindowId>,
    /// 預かったウィンドウの移動ループの取り消しを最後に投函した時刻 (秒)
    parked_cancel: f64,
    /// 終了の途中に、出し直しを待っていたウィンドウを出した: 表示の命令を送った後で、
    /// 保存の確認を出しているウィンドウ (`ExitState::asking`) を前面へ出し直す (`Core::pump`)
    reraise_asking: bool,
    /// `reraise_asking` の念押し: 出し直したウィンドウの表示・最大化が反映された後 (この時刻以降の
    /// `pump`) に、もう一度だけ確認のウィンドウを前面へ (別のウィンドウへの命令の反映の順序に頼らない)
    reraise_asking_at: Option<f64>,
    /// 使えるウィンドウが無くて、切り離しを待たせている (元のウィンドウ, 文書)。
    /// 使えるようになったら、そのときのカーソルの下へ切り離す。待つ間に離されたら、
    /// 普通の新しいウィンドウとして開く (`Core::open_released`)
    tear_wait: Option<(WindowId, u64)>,
    /// 予備の作り直しを、ドラッグ中だったので先送りした (記録は一度だけ)
    warm_deferred: bool,
    /// 切り離しを待つ間にボタンが離された: 離した位置で普通の新しいウィンドウを開く予約。
    /// 元のウィンドウが入力を処理中だと、その場では切り離せないので、反映が済んでから開く
    /// (`Core::serve_pending_open`)
    pending_open: Option<PendingOpen>,
    /// 見張り: 一度でも、利用者に見える本物のウィンドウがあったか (起動直後の猶予の判定)
    wd_seen_real: bool,
    /// 見張り: 見えるウィンドウが無い状態が続き始めた時刻 (秒)。見えていれば `None`
    wd_none_since: Option<f64>,
    /// OS (カーソル・ボタン・ウィンドウの移動)。テストでは偽物に差し替える
    sys: Box<dyn tabdrag::Sys>,
    /// 起動時刻 (`clock` の基準)
    t0: std::time::Instant,
    /// テスト用: 時刻を固定する (`clock` がこの値を返す)
    #[cfg(test)]
    fake_clock: Option<f64>,
    /// 環境変数 `RSE_TRACE` に書いたファイルへ、切り離しの各段階の時刻を追記する (遅延の計測用)
    trace_path: Option<PathBuf>,
    /// 保存していない編集の自動退避 (このプロセスのフォルダ)。作れなかったら `None` (退避しない)
    recovery: Option<recovery::Session>,
    /// 自動退避の、文書ごとの進み具合 (文書の id ごと)
    rec_docs: HashMap<u64, RecTrack>,
    /// 最後に書いたウィンドウとタブの並び
    rec_layout: Vec<Vec<u64>>,
    /// 起動時に見つかった、復元できる文書の一覧 (答えるまで、その退避のフォルダを握る)
    recovery_offer: Option<RecoveryOffer>,
    /// 「すべて復元」で、新しいウィンドウに開く文書のグループ (`Request::OpenRestored` が開く)
    restore_groups: Vec<Vec<Doc>>,
    /// 起動時に別のスレッドで探している、復元できる文書の一覧の受け口
    offer_rx: Option<mpsc::Receiver<(Vec<recovery::Claimed>, Vec<PathBuf>)>>,
}

/// 離した位置で開く予約 (`Shared::pending_open`)
#[derive(Clone, Debug, PartialEq)]
struct PendingOpen {
    from: WindowId,
    doc: u64,
    /// 離した位置 (画面の物理ピクセル)
    cursor: egui::Pos2,
    /// 離した時点で運ぶことにしたタブ (並びの順。1 枚だけなら、そのタブ)。予約の実行前に選択が
    /// 変わっても、組み合わせを変えない
    group: Vec<u64>,
    /// タブをカーソルに付けて描いていたときの、つかんだ位置 (タブの左端から。点)。新しいウィンドウでも、
    /// タブの中のこの位置がカーソルの下に来るよう置く。無ければ、列の中のタブの位置から
    grab: Option<f32>,
}

/// `Core::tear_off` の結果
#[derive(Clone, Copy, Debug, PartialEq)]
enum TearOutcome {
    /// 切り離した (ドラッグのセッションを始めた)
    Done,
    /// 使えるウィンドウがまだ無い。窓は作らず、使えるようになるまで待つ
    Wait,
    /// 切り離せない (ボタンが離された・まだ描かれていない・確認の画面や入力の反映待ち)
    No,
}

/// 別のウィンドウのタブの列へ放した (ボタンを離した) のに、持ち越しの入力の反映待ちで
/// 文書を移せなかった結合。ドラッグのセッションは終わっても、結合は反映が済んでから実行する
/// (`Core::serve_pending_attach`)
#[derive(Clone, Debug, PartialEq)]
struct PendingAttach {
    doc: u64,
    /// まとめて運んでいたタブ (並びの順。1 つだけなら空)
    group: Vec<u64>,
    /// 文書を運んでいたウィンドウ (結合したら退役させる)
    win: WindowId,
    target: WindowId,
    /// 結合先での挿入位置
    index: usize,
}

/// OS の移動ループが終わるのを待っているウィンドウ
struct Dying {
    win: WindowId,
    /// 最後に移動ループの取り消しを投函した時刻 (秒)
    last_cancel: f64,
    /// 待ち始めた時刻 (秒)。ループが終わらなくても、`DYING_TIMEOUT_SECS` で諦めて閉じる
    since: f64,
}

/// 移動ループが終わるのを待つ最長の秒数 (終了が止まらないための安全策)
const DYING_TIMEOUT_SECS: f64 = 3.0;

/// ウィンドウの描画の中からは直接できない操作の要求
#[derive(Clone, Debug, PartialEq)]
enum Request {
    /// 新しいウィンドウ (`from` から少しずらした位置に)
    NewWindow { from: WindowId },
    /// タブを新しいウィンドウへ (`from` から少しずらした位置に)
    MoveToNewWindow { from: WindowId, doc: u64 },
    /// タブを別のウィンドウの最後へ
    MoveToWindow { doc: u64, to: WindowId },
    /// タブをドラッグで切り離す
    TearOff { from: WindowId, doc: u64 },
    /// すべてのウィンドウを閉じて終了する (未保存の確認は、ウィンドウごとに 1 つずつ)
    ExitAll,
    /// 復元した文書 (`Shared::restore_groups`) を、グループごとに新しいウィンドウで開く
    OpenRestored { from: WindowId },
}

/// 「すべて終了」の進行。未保存の文書があるウィンドウを 1 つずつ前面に出して確認し、
/// 全部のウィンドウの確認がそろってから、すべて閉じる (途中でキャンセルされたら何も閉じない)
struct ExitAll {
    /// これから確認するウィンドウ
    queue: VecDeque<WindowId>,
    /// いま確認している (答えを待っている) ウィンドウ
    asking: Option<WindowId>,
    /// 「保存せずに終了」と答え済みの文書: 文書の id → そのときの編集の世代 (`Doc::generation`)。
    /// 確認の間に別のウィンドウで編集された文書や、答えた後に編集し直した文書は、世代が
    /// 違うので答え済みと見なさず、閉じる直前の再走査で改めて確認する
    approved: HashMap<u64, u64>,
}

impl Shared {
    /// 文書 `old` が別の id の文書 `new` に置き換わったとき (未編集の空タブを読み込み結果で
    /// 置き換えたとき)、`old` を指している共有の状態を `new` へ付け替える。
    /// 付け替えないと、ドラッグ中のタブ・保留中の結合・積まれた要求が、存在しない文書を指して失われる
    fn repoint_doc(&mut self, old: u64, new: u64) {
        if let Some(d) = self.drag.as_mut() {
            let swap = |x: &mut u64| {
                if *x == old {
                    *x = new;
                }
            };
            swap(&mut d.doc);
            d.group.iter_mut().for_each(swap);
            if let Some(o) = d.origin.as_mut() {
                o.order.iter_mut().for_each(swap);
                if let Some(a) = o.active.as_mut() {
                    swap(a);
                }
            }
        }
        if let Some(p) = self.pending_attach.as_mut() {
            if p.doc == old {
                p.doc = new;
            }
        }
        for r in self.requests.iter_mut() {
            match r {
                Request::MoveToNewWindow { doc, .. }
                | Request::MoveToWindow { doc, .. }
                | Request::TearOff { doc, .. } => {
                    if *doc == old {
                        *doc = new;
                    }
                }
                Request::NewWindow { .. } | Request::ExitAll | Request::OpenRestored { .. } => {}
            }
        }
        for id in self.activate_requests.iter_mut() {
            if *id == old {
                *id = new;
            }
        }
    }

    /// 起動してからの秒数
    fn clock(&self) -> f64 {
        #[cfg(test)]
        if let Some(t) = self.fake_clock {
            return t;
        }
        self.t0.elapsed().as_secs_f64()
    }

    /// 計測用の記録 (`RSE_TRACE` が無ければ何もしない)
    fn trace(&self, what: &str) {
        let Some(path) = &self.trace_path else {
            return;
        };
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "[{:>9.3} ms] {}", self.clock() * 1000.0, what);
        }
    }

    /// 今の「表示」の設定
    fn current_settings(&self) -> settings::Settings {
        settings::Settings {
            wrap: self.wrap,
            show_line_numbers: self.show_line_numbers,
            auto_indent: self.auto_indent,
            indent_fullwidth: self.indent_fullwidth,
            dataclasys_client: self.dataclasys_client.clone(),
            open_in_tab: self.open_in_tab,
            font_size: self.font_size,
            dark: self.ctx.style().visuals.dark_mode,
            markdown_view: self.markdown_view,
            markdown_source_color: self.markdown_source_color,
        }
    }

    /// 読み込んだ設定を反映する (文字サイズは毎フレーム `font_size` から使われる)
    fn apply_settings(&mut self, st: &settings::Settings) {
        self.wrap = st.wrap;
        self.show_line_numbers = st.show_line_numbers;
        self.auto_indent = st.auto_indent;
        self.indent_fullwidth = st.indent_fullwidth;
        self.dataclasys_client = st.dataclasys_client.clone();
        dataclasys::set_client_setting(&self.dataclasys_client);
        self.open_in_tab = st.open_in_tab;
        self.markdown_view = st.markdown_view;
        self.markdown_source_color = st.markdown_source_color;
        self.font_size = st.font_size;
        if self.ctx.style().visuals.dark_mode != st.dark {
            self.ctx.set_visuals(if st.dark {
                egui::Visuals::dark()
            } else {
                egui::Visuals::light()
            });
        }
    }

    /// 設定が最後の保存から変わっていれば保存する (毎フレーム呼ぶ。変化が無ければ比較だけ)。
    /// 失敗しても画面には出さない。失敗したときは `saved_settings` を更新せず、2 秒後
    /// (以降も失敗が続けば 2 秒ごと) に再試行する。保存は他のプロセスの変更と合流する
    /// (`Settings::save_merged`)
    fn save_settings_if_changed(&mut self) {
        let Some(path) = self.settings_path.clone() else {
            return;
        };
        let cur = self.current_settings();
        if cur == self.saved_settings {
            self.settings_retry_at = None;
            return;
        }
        // スライダーのドラッグ中は書かず、離したときにまとめて書く
        if self.ctx.input(|i| i.pointer.any_down()) {
            return;
        }
        self.try_save_settings(&path, cur);
    }

    /// 設定を保存し、成功したときだけ `saved_settings` を更新する。失敗なら再試行の時刻を決める
    fn try_save_settings(&mut self, path: &Path, cur: settings::Settings) {
        const RETRY: std::time::Duration = std::time::Duration::from_secs(2);
        if let Some(t) = self.settings_retry_at {
            if std::time::Instant::now() < t {
                self.ctx.request_repaint_after(t - std::time::Instant::now());
                return;
            }
        }
        if cur.save_merged(&self.saved_settings, path) {
            self.saved_settings = cur;
            self.settings_retry_at = None;
        } else {
            self.settings_retry_at = Some(std::time::Instant::now() + RETRY);
            self.ctx.request_repaint_after(RETRY);
        }
    }
}

/// 自動退避の、文書ごとの進み具合
#[derive(Clone, Debug, PartialEq, Default)]
struct RecTrack {
    /// 最後に見た変更の世代 (`Doc::generation`)
    seen_gen: u64,
    /// 最後に世代が変わった時刻 (秒)
    changed_at: f64,
    /// 退避していない変更が始まった時刻 (秒)。退避済みなら `None`
    pending_since: Option<f64>,
    /// 書き込みのスレッドへ渡して、結果を待っている世代。待っている間は次を渡さない
    /// (書き込みが遅くても、文書ごとに本文の複製が 1 つまでしか溜まらない)
    in_flight: Option<u64>,
    /// 書けたと知らされた世代
    written_gen: Option<u64>,
    /// 退避のファイルがある (かもしれない)。消すときの判定に使う
    has_file: bool,
    /// 書けなかったとき、次に試してよい時刻 (秒)
    retry_at: Option<f64>,
    /// 復元した文書なら、元の退避のファイルとその名前 (`recovery::file_key`)。書くたびに
    /// 元を消すよう頼み、記録に `restored_from` を書く (移しに失敗して書き直す場合も、
    /// 次の起動で元を見分けられるように)
    migrate: Option<(PathBuf, String)>,
}

/// 退避の書き込みに失敗したとき、次に試すまでの秒数
const RECOVERY_RETRY_SECS: f64 = 5.0;

/// 起動時に見つかった、復元できる文書の一覧 (確認の画面 `Modal::Recovery` の中身)
struct RecoveryOffer {
    sessions: Vec<recovery::Claimed>,
    /// 「すべて破棄」の確かめを出している
    confirm_discard_all: bool,
}

impl RecoveryOffer {
    fn count(&self) -> usize {
        self.sessions.iter().map(|c| c.docs.len()).sum()
    }

    fn entries(&self) -> impl Iterator<Item = &recovery::Found> + '_ {
        self.sessions.iter().flat_map(|c| c.docs.iter())
    }

    fn take(&mut self, file: &Path) -> Option<recovery::Found> {
        self.sessions.iter_mut().find_map(|c| c.take(file))
    }

    /// 文書を破棄する。消せなかったら `false` (一覧に残る)
    fn discard(&mut self, file: &Path) -> bool {
        for c in &mut self.sessions {
            match c.discard(file) {
                Ok(true) => return true,
                Ok(false) => {}
                Err(_) => return false,
            }
        }
        true
    }
}

/// 自動退避の対象にするか: 保存していない変更があり、大きすぎず、復号して開いた文書でない
/// (復号した文書を退避すると、平文をディスクに残すことになる)
fn recoverable(d: &Doc) -> bool {
    d.has_unsaved() && !d.decrypted && d.text.len() <= recovery::MAX_BYTES
}

impl Doc {
    /// 自動退避に書く内容 (本文を複製する)
    fn recovery_record(&self) -> recovery::Record {
        recovery::Record {
            doc_id: self.id,
            title: self.title(),
            path: self.path.clone(),
            untitled_no: self.untitled_no,
            enc: self.enc,
            eol: self.eol,
            lossy_load: self.lossy_load,
            mixed_eol: self.mixed_eol,
            fingerprint: self.fingerprint.clone(),
            plain_digest: self.plain_digest,
            disk_unverified: self.disk_unverified,
            restored_from: None,
            cursor: self.cursor_idx,
            saved_at: recovery::now_secs(),
            text: self.text.clone(),
        }
    }

    /// 自動退避から復元した文書。保存するまで「変更あり」のまま (元のファイルは書き換えない)。
    /// 元のファイルの指紋は退避した時点のものなので、その後にほかで書き換えられていれば、
    /// 保存のときに「ファイルが変更されています」の確認が出る
    fn from_recovered(id: u64, untitled_no: usize, r: recovery::Record) -> Self {
        let mut d = Doc::blank(id, untitled_no);
        d.path = r.path;
        d.text = r.text;
        d.enc = r.enc;
        d.eol = r.eol;
        d.lossy_load = r.lossy_load;
        d.mixed_eol = r.mixed_eol;
        d.fingerprint = r.fingerprint;
        d.plain_digest = r.plain_digest;
        // 保存の直後に保存先を確かめられなかった文書は、復元しても次の保存の前に確認する
        d.disk_unverified = r.disk_unverified;
        d.cursor_idx = r.cursor.min(d.text.chars().count());
        d.line_col = line_col(&d.text, d.cursor_idx);
        // 保存済みの内容は分からない: どの内容とも一致しない要約にして、変更ありのままにする
        d.saved = Snapshot {
            len: usize::MAX,
            hash: 0,
            enc: r.enc,
            eol: r.eol,
            exact: false,
        };
        d.dirty = true;
        d.generation = 1;
        d
    }
}

/// アプリ全体の状態。`Arc<Mutex<Core>>` として、ホスト (`Host`) と、すべてのエディタの
/// ウィンドウの描画の処理が共有する。
///
/// eframe (native) は、すべての viewport を 1 つのスレッドで処理する。ロックは、型の上で
/// 共有するために使うだけで、競合はしない。ただし、ロックを持ったまま egui の描画の処理を
/// 呼び戻す (別の viewport の処理が割り込む) 可能性のある操作はしないこと
/// (ウィンドウの描画の処理・ホストの更新・入力のフックの中だけでロックし、その中で使い切る)
struct Core {
    /// 開いているすべての文書。どれかのウィンドウのタブに属する (どこにも属さない文書は持たない)
    docs: HashMap<u64, Doc>,
    /// ウィンドウ (作った順)
    windows: Vec<WindowState>,
    next_window_id: WindowId,
    sh: Shared,
}

impl Core {
    /// ウィンドウが 1 つも無い状態
    fn new(ctx: egui::Context) -> Self {
        let mut core = Core {
            docs: HashMap::new(),
            windows: Vec::new(),
            next_window_id: 1,
            sh: Shared {
                next_id: 1,
                untitled_counter: 0,
                font_size: 15.0,
                wrap: true,
                show_line_numbers: true,
                auto_indent: true,
                indent_fullwidth: false,
                open_in_tab: true,
                markdown_view: ViewMode::default(),
                markdown_source_color: true,
                dataclasys_client: String::new(),
                last_focused: None,
                ext_rx: None,
                ext_queue: VecDeque::new(),
                ctx,
                loads: Vec::new(),
                activate_requests: Vec::new(),
                settings_path: None,
                saved_settings: settings::Settings::default(),
                settings_retry_at: None,
                icon: None,
                requests: Vec::new(),
                live_windows: 0,
                peers: Vec::new(),
                exit: None,
                drag: None,
                pending_attach: None,
                dying: Vec::new(),
                chrome_restore: Vec::new(),
                esc_seen: false,
                body_hover: None,
                esc_consumed: false,
                pass_epoch: 0,
                root_close_sent: false,
                spare: None,
                parked: None,
                parked_cancel: 0.0,
                reraise_asking: false,
                reraise_asking_at: None,
                tear_wait: None,
                warm_deferred: false,
                pending_open: None,
                wd_seen_real: false,
                wd_none_since: None,
                sys: Box::new(tabdrag::WinSys),
                t0: std::time::Instant::now(),
                #[cfg(test)]
                fake_clock: None,
                trace_path: std::env::var_os("RSE_TRACE").map(PathBuf::from),
                recovery: None,
                rec_docs: HashMap::new(),
                rec_layout: Vec::new(),
                recovery_offer: None,
                restore_groups: Vec::new(),
                offer_rx: None,
            },
        };
        core.sh.saved_settings = core.sh.current_settings();
        core
    }

    /// 空のタブ 1 つだけの新しいウィンドウを作る
    fn add_window(&mut self) -> WindowId {
        let id = self.add_empty_window(None);
        self.with_window(id, |c| c.new_doc());
        id
    }

    /// タブが 1 つも無いウィンドウを作る (すぐに文書を入れること。ホストが宣言して初めて画面に出る)
    fn add_empty_window(&mut self, init: Option<InitGeom>) -> WindowId {
        let id = self.next_window_id;
        self.next_window_id += 1;
        let mut w = WindowState::new(id);
        w.ui.created = self.sh.clock();
        w.ui.set_init(init);
        self.windows.push(w);
        self.sh.ctx.request_repaint_of(egui::ViewportId::ROOT);
        id
    }

    fn window(&self, id: WindowId) -> Option<&WindowState> {
        self.windows.iter().find(|w| w.ui.id == id)
    }

    fn window_mut(&mut self, id: WindowId) -> Option<&mut WindowState> {
        self.windows.iter_mut().find(|w| w.ui.id == id)
    }

    /// 文書 `doc` を、ウィンドウ `dst` の `index` 番目のタブへ移す (同じウィンドウなら並べ替え)。
    /// 移した文書を選択する。元のウィンドウのタブが 0 個になったら、そのウィンドウは閉じる
    /// (空のタブは作らない)。確認の画面が出ているウィンドウが絡むときは何もしない
    /// (確認は文書の位置や所属を前提に続くため)。移せたら true。
    ///
    /// 編集欄の状態 (カーソル・Undo・スクロール) は、文書の id から決まる egui の id に結び付いていて、
    /// ウィンドウとは無関係なので、そのまま付いてくる。ウィンドウごとの記憶のうち、動かした
    /// 文書に向いたもの (持ち越した入力・スクロール要求・タブの列のスクロール済み・フォーカス) は捨てる
    fn move_doc(&mut self, doc: u64, dst: WindowId, index: usize) -> bool {
        let Some(si) = self.windows.iter().position(|w| w.tabs.contains(&doc)) else {
            return false;
        };
        let Some(di) = self.windows.iter().position(|w| w.ui.id == dst) else {
            return false;
        };
        if self.windows[di].ui.closing {
            return false;
        }
        let ctx = self.sh.ctx.clone();
        if si == di {
            let w = &mut self.windows[si];
            if !w.ui.modals.is_empty() {
                return false;
            }
            let from = w.tabs.iter().position(|&t| t == doc).unwrap_or(0);
            let to = index.min(w.tabs.len() - 1);
            if from != to {
                w.tabs.remove(from);
                w.tabs.insert(to, doc);
            }
            w.ui.active = to;
            w.ui.focus_editor = true;
            ctx.request_repaint_of(w.ui.viewport);
            return true;
        }
        if !self.windows[si].ui.modals.is_empty() || !self.windows[di].ui.modals.is_empty() {
            return false;
        }
        // どちらかのウィンドウに、まだ処理していない持ち越しの入力 (自動インデントの Enter や
        // 後続の文字など) があるうちは動かさない。動かすと選択中のタブが変わり、その入力は
        // 行き先を失って消える。次のフレームで入力が反映されてから動かす (呼び出し側が再試行する)
        if self.has_pending_input(si) || self.has_pending_input(di) {
            return false;
        }
        let (src_id, src_vp, emptied) = {
            let sw = &mut self.windows[si];
            let from = sw.tabs.iter().position(|&t| t == doc).unwrap_or(0);
            sw.tabs.remove(from);
            // 選択中のタブの位置を、`close_now` と同じ規則で直す
            if from < sw.ui.active || sw.ui.active >= sw.tabs.len() {
                sw.ui.active = sw.ui.active.saturating_sub(1);
            }
            sw.ui.tab_shown = None;
            sw.ui.editor_focused = false;
            sw.ui.focus_editor = true;
            // 持ち越した入力は、上で確かめたとおり空 (残っているのは空の印だけ)
            sw.ui.deferred_events = None;
            sw.ui.deferred_raw = 0;
            if sw.ui.scroll_req.is_some_and(|(d, _)| d == doc) {
                sw.ui.scroll_req = None;
            }
            let emptied = sw.tabs.is_empty();
            if emptied {
                sw.ui.closing = true;
            }
            (sw.ui.id, sw.ui.viewport, emptied)
        };
        let (dst_id, dst_vp) = {
            let dw = &mut self.windows[di];
            let at = index.min(dw.tabs.len());
            dw.tabs.insert(at, doc);
            dw.ui.active = at;
            dw.ui.tab_shown = None;
            dw.ui.editor_focused = false;
            dw.ui.focus_editor = true;
            dw.ui.deferred_events = None;
            dw.ui.deferred_raw = 0;
            (dw.ui.id, dw.ui.viewport)
        };
        // 読み込みの結果の取り込み先: 動かした文書の読み直しと、空になって閉じるウィンドウの頼み
        for l in &mut self.sh.loads {
            let reload_of_doc = matches!(l.kind, LoadKind::Reload { doc_id, .. } if doc_id == doc);
            if l.window == src_id && (emptied || reload_of_doc) {
                l.window = dst_id;
            }
        }
        for vp in [src_vp, dst_vp, egui::ViewportId::ROOT] {
            ctx.request_repaint_of(vp);
        }
        true
    }

    /// `windows` の `i` 番目のウィンドウが、まだ処理していない入力 (持ち越し中のもの、または
    /// 入力の整理の後で描画の完了を待っているもの) を持っているか
    fn has_pending_input(&self, i: usize) -> bool {
        self.windows[i].ui.in_flight
            || self.windows[i]
                .ui
                .deferred_events
                .as_ref()
                .is_some_and(|(_, ev)| !ev.is_empty())
    }

    /// 文書 `doc` を移すのに、持ち越しの入力の反映待ちが要るか (どちらかのウィンドウに
    /// 入力が残っていて、`move_doc` が断る状況か)
    fn move_must_wait(&self, doc: u64, dst: WindowId) -> bool {
        let Some(si) = self.windows.iter().position(|w| w.tabs.contains(&doc)) else {
            return false;
        };
        let Some(di) = self.windows.iter().position(|w| w.ui.id == dst) else {
            return false;
        };
        si != di && (self.has_pending_input(si) || self.has_pending_input(di))
    }

    /// 複数のタブ `group` (並びの順) を、ウィンドウ `dst` の、ほかのタブ (`group` を除いたタブ) の
    /// 間の `index` 番目へ、並べてまとめて入れる (別のウィンドウからでも、同じウィンドウの中の
    /// 並べ替えでも)。`lead` を選択中にし、`group` を `dst` の複数選択にする。
    /// 1 つでも動かせない (確認の画面・入力の反映待ち・閉じる途中) なら、何も動かさず false
    /// (一部だけ動いて抜けたり重なったりしない)。1 つだけなら `move_doc` と同じ
    fn move_group(&mut self, group: &[u64], dst: WindowId, index: usize, lead: u64) -> bool {
        if group.len() <= 1 {
            let doc = group.first().copied().unwrap_or(lead);
            return self.move_doc(doc, dst, index);
        }
        let Some(di) = self.windows.iter().position(|w| w.ui.id == dst) else {
            return false;
        };
        if self.windows[di].ui.closing || !self.windows[di].ui.modals.is_empty() || self.has_pending_input(di) {
            return false;
        }
        for d in group {
            let Some(si) = self.windows.iter().position(|w| w.tabs.contains(d)) else {
                return false;
            };
            if !self.windows[si].ui.modals.is_empty() || self.has_pending_input(si) {
                return false;
            }
        }
        // 別のウィンドウのタブを、まず `dst` へ移す (確かめたとおり、断られない)
        for d in group {
            if !self.windows[di].tabs.contains(d) {
                let end = self.windows.iter().find(|w| w.ui.id == dst).map_or(0, |w| w.tabs.len());
                if !self.move_doc(*d, dst, end) {
                    return false;
                }
            }
        }
        let Some(dw) = self.window_mut(dst) else {
            return false;
        };
        let mut order: Vec<u64> = dw.tabs.iter().copied().filter(|d| !group.contains(d)).collect();
        let at = index.min(order.len());
        order.splice(at..at, group.iter().copied());
        dw.tabs = order;
        if let Some(i) = dw.tabs.iter().position(|d| *d == lead) {
            dw.ui.active = i;
        }
        dw.ui.tab_sel = group.to_vec();
        dw.ui.tab_shown = None;
        dw.ui.focus_editor = true;
        let vp = dw.ui.viewport;
        // 元のウィンドウの複数選択から外す
        for w in &mut self.windows {
            if w.ui.id != dst {
                w.ui.tab_sel.retain(|d| !group.contains(d));
            }
        }
        self.sh.ctx.request_repaint_of(vp);
        true
    }

    /// 文書 `doc` を、新しいウィンドウ (位置・大きさは `init`) へ切り離す。
    /// そのウィンドウのタブが `doc` 1 つだけなら (切り離しても同じなので) 何もしない
    #[cfg(test)]
    fn detach_doc(&mut self, doc: u64, init: Option<InitGeom>) -> Option<WindowId> {
        self.detach_doc_via(doc, init, None)
    }

    /// `detach_doc` の本体。`spare` (隠れた予備のウィンドウ) があれば、新しいウィンドウは
    /// 作らず、そこへ文書を入れる (`init` は使わない: 位置・大きさは `show_spare_at` で置く)
    fn detach_doc_via(
        &mut self,
        doc: u64,
        init: Option<InitGeom>,
        spare: Option<WindowId>,
    ) -> Option<WindowId> {
        let si = self.windows.iter().position(|w| w.tabs.contains(&doc))?;
        if self.windows[si].tabs.len() <= 1
            || !self.windows[si].ui.modals.is_empty()
            || self.has_pending_input(si)
        {
            return None;
        }
        if let Some(sid) = spare {
            return self.move_doc(doc, sid, 0).then_some(sid);
        }
        let nid = self.add_empty_window(init);
        if self.move_doc(doc, nid, 0) {
            Some(nid)
        } else {
            self.windows.retain(|w| w.ui.id != nid);
            None
        }
    }

    /// `from` から少し (30px) ずらした位置の、新しいウィンドウの置き場所。
    /// 元のウィンドウがまだ描かれていなければ `None` (OS に任せる)
    fn offset_geom(&self, from: WindowId) -> Option<InitGeom> {
        let g = self.window(from)?.ui.geom.as_ref()?;
        Some(InitGeom {
            outer_min: g.outer_min() + egui::vec2(30.0, 30.0),
            inner_size: g.inner.size() / g.ppp,
            ppp: g.ppp,
        })
    }

    /// 各ウィンドウの「選択中のタブの名前」を、右クリックメニューの行き先として控える
    fn refresh_peers(&mut self) {
        self.sh.peers = self
            .windows
            .iter()
            // 出し直しを待っている (まだ見えない) ウィンドウは、移す先に出さない
            .filter(|w| !w.ui.closing && !w.tabs.is_empty() && w.ui.reshow.is_none())
            .map(|w| {
                let name = w
                    .tabs
                    .get(w.ui.active)
                    .and_then(|id| self.docs.get(id))
                    .map(|d| d.title())
                    .unwrap_or_default();
                (w.ui.id, name)
            })
            .collect();
    }

    /// ウィンドウの描画の中から頼まれたこと (`Request`) と、全体の終了・ドラッグの進行を処理する。
    /// ウィンドウの描画の前後と、ホストの更新で呼ぶ (`with_window` の外で)
    fn pump(&mut self, ctx: &egui::Context) {
        self.serve_activate_requests(ctx);
        self.serve_requests(ctx);
        self.drive_exit(ctx);
        self.drag_tick(ctx);
        self.serve_pending_attach(ctx);
        self.serve_chrome_restore();
        self.serve_reshow();
        self.serve_pending_open();
        self.settle_parked();
        self.tidy_spare();
        self.flush_visibility();
        self.flush_chrome();
        let now = self.sh.clock();
        let again = self.sh.reraise_asking_at.is_some_and(|t| now >= t);
        if again {
            self.sh.reraise_asking_at = None;
        }
        let first = std::mem::take(&mut self.sh.reraise_asking);
        if first {
            self.sh.reraise_asking_at = Some(now + 0.2);
            ctx.request_repaint_after_for(std::time::Duration::from_millis(220), egui::ViewportId::ROOT);
        }
        if first || again {
            if let Some(w) = self.sh.exit.as_ref().and_then(|e| e.asking).and_then(|a| self.window(a)) {
                let (vp, hwnd) = (w.ui.viewport, w.ui.hwnd);
                raise_window(&*self.sh.sys, ctx, vp, hwnd);
            }
        }
    }

    /// 各ウィンドウの枠 (OS のタイトル行) の状態を、`chrome_hidden` に合わせて winit へ送る。
    /// 変わったときだけ送る。`flush_visibility` の後に送る: 表示の命令が先に届かないと、
    /// winit は (枠の変更で) まだ「非表示」のウィンドウを隠してしまう
    /// (`apply_diff` が、可視でないフラグのとき `SW_HIDE` する)。
    /// 枠の変更は外枠の位置・大きさを変えない (`SWP_NOMOVE | SWP_NOSIZE | SWP_FRAMECHANGED`)。
    /// 内側 (クライアント領域) だけが、枠のぶん広がる・縮む
    fn flush_chrome(&mut self) {
        let ctx = self.sh.ctx.clone();
        let epoch = self.sh.pass_epoch;
        for w in &mut self.windows {
            let want = w.ui.chrome_hidden.is_none();
            if want != w.ui.deco_sent {
                w.ui.deco_sent = want;
                w.ui.deco_epoch = epoch;
                ctx.send_viewport_cmd_to(w.ui.viewport, ViewportCommand::Decorations(want));
            }
            // 枠を戻す命令の後に、最大化し直す (順序を保つ)
            if w.ui.maximize_pending && want && w.ui.deco_sent {
                w.ui.maximize_pending = false;
                ctx.send_viewport_cmd_to(w.ui.viewport, ViewportCommand::Maximized(true));
            }
        }
    }

    /// 運び終わったウィンドウ `win` の、タイトル行とメニューを戻す予約をする。
    /// 隠していなければ何もしない。OS の移動ループが終わってから、`serve_chrome_restore` が
    /// タブの列を画面上のその場に残して (上へ広げて) 戻す
    fn end_carry(&mut self, win: WindowId) {
        self.end_carry_to(win, None, false);
    }

    /// `end_carry` の、戻す外枠を決める版 (`to`。Esc で取り消して元の位置へ戻すとき)。
    /// タイトル行を隠していなくても、`to` があれば、移動ループが終わってからその位置へ戻す
    /// `maximize` なら、戻した後で最大化し直す (最大化から運び出したウィンドウの取り消し)
    fn end_carry_to(&mut self, win: WindowId, to: Option<egui::Rect>, maximize: bool) {
        if to.is_none() && !maximize && !self.window(win).is_some_and(|w| w.ui.chrome_hidden.is_some()) {
            return;
        }
        let now = self.sh.clock();
        self.sh.chrome_restore.retain(|r| r.win != win);
        self.sh.chrome_restore.push(ChromeRestore {
            win,
            to,
            maximize,
            since: now,
            last_cancel: now,
        });
        self.sh.ctx.request_repaint_of(egui::ViewportId::ROOT);
    }

    /// 運んでいたウィンドウ `win` が別のウィンドウへ結合して空になった (預ける・片付ける):
    /// 位置は戻さず、枠とメニューの状態だけ元に戻す (隠れるウィンドウなので)
    fn drop_chrome(&mut self, win: WindowId) {
        self.sh.chrome_restore.retain(|r| r.win != win);
        if let Some(w) = self.window_mut(win) {
            w.ui.chrome_hidden = None;
            w.ui.glide = None;
        }
    }

    /// `end_carry` の予約を進める (毎回の `pump`)。OS の移動ループが続いている間は待つ
    /// (ループの最中に位置を変えない。取り消しは 1 秒おきに投函し直す)。終わったら、
    /// 外枠の上端を、メニューとタイトル行の高さぶん上へずらして広げ (下端は動かさない)、
    /// タブの列を画面上のその場に残す。画面の作業領域の上端からはみ出すときは、下へずらして収める。
    /// 枠は `flush_chrome` が戻す (外枠を先に決めるので、反映の順序に左右されない)
    fn serve_chrome_restore(&mut self) {
        if self.sh.chrome_restore.is_empty() {
            return;
        }
        let now = self.sh.clock();
        let in_loop = self.sh.sys.in_move_size();
        let mut wait = Vec::new();
        for mut r in std::mem::take(&mut self.sh.chrome_restore) {
            let Some(w) = self.window(r.win) else {
                continue; // もう無い
            };
            let hidden = w.ui.chrome_hidden;
            if hidden.is_none() && r.to.is_none() && !r.maximize {
                continue; // もう戻した
            }
            let hwnd = w.ui.hwnd;
            if in_loop && now - r.since < DYING_TIMEOUT_SECS {
                if hwnd != 0 && now - r.last_cancel > 1.0 {
                    r.last_cancel = now;
                    self.sh.sys.cancel_move_loop(hwnd);
                }
                wait.push(r);
                continue;
            }
            let live = !w.tabs.is_empty() && !w.ui.spare && !w.ui.closing && w.ui.shown;
            if let (true, true, Some(to)) = (live, hwnd != 0, r.to) {
                // 元の位置へ戻す (Esc で取り消した)
                self.sh.sys.set_window_outer(hwnd, to);
                self.sh.trace(&format!("chrome: restored to the start (window {}, outer {:?})", r.win, to));
            } else if let (true, true, Some(h)) = (live, hwnd != 0, hidden) {
                if let Some(cur) = self.sh.sys.window_rect(hwnd) {
                    let work = self.sh.sys.work_area(cur.center());
                    // 放した場所のモニターの DPI で、メニューの高さ・内側の大きさ・枠の太さを求める
                    // 点 → 物理ピクセルは、実効の倍率 (OS の DPI × egui の表示倍率 = Ctrl+= などのズーム)。
                    // OS の枠の太さは、OS の DPI だけ (`frame_insets`)
                    let zoom = self.sh.ctx.zoom_factor();
                    let hidden_os = h.ppp / zoom;
                    let os_k = self.sh.sys.window_scale(hwnd).unwrap_or(hidden_os);
                    let k = os_k * zoom;
                    let ins = self
                        .sh
                        .sys
                        .frame_insets(hwnd)
                        .unwrap_or_else(|| tabdrag::Insets::from_offset(h.offset).scaled(os_k / hidden_os));
                    let rect = tabdrag::restore_rect(cur, h.inner_pt * k, h.menu_pt * k, ins, work);
                    self.sh.sys.set_window_outer(hwnd, rect);
                    self.sh.trace(&format!("chrome: restored (window {}, outer {:?})", r.win, rect));
                }
            }
            let vp = self.window(r.win).map(|w| w.ui.viewport);
            if let Some(w) = self.window_mut(r.win) {
                w.ui.chrome_hidden = None;
                w.ui.glide = None;
                w.ui.geom = None; // 隠していたときの位置。次の描画で公開し直す
                if r.maximize && live {
                    w.ui.maximize_pending = true;
                }
            }
            if let Some(vp) = vp {
                self.sh.ctx.request_repaint_of(vp);
            }
        }
        if !wait.is_empty() {
            self.sh
                .ctx
                .request_repaint_after_for(std::time::Duration::from_millis(30), egui::ViewportId::ROOT);
        }
        wait.append(&mut self.sh.chrome_restore);
        self.sh.chrome_restore = wait;
    }

    /// `Shared::reshow` の予約を進める (毎回の `pump`)。OS の移動ループが続いている間は待つ
    /// (ループが位置を動かさないように。取り消しは 1 秒おきに投函し直す)。終わったら、外枠を置いて
    /// 表示し、前面へ出す (最大化していたなら最大化し直す)。終了の途中なら待たない
    fn serve_reshow(&mut self) {
        let ids: Vec<WindowId> = self.windows.iter().filter(|w| w.ui.reshow.is_some()).map(|w| w.ui.id).collect();
        for id in ids {
            self.serve_reshow_of(id);
        }
    }

    fn serve_reshow_of(&mut self, id: WindowId) {
        let Some(w) = self.window(id) else {
            return;
        };
        let Some(mut r) = w.ui.reshow else {
            return;
        };
        if w.tabs.is_empty() || w.ui.closing {
            if let Some(w) = self.window_mut(id) {
                w.ui.reshow = None;
            }
            return;
        }
        let hwnd = w.ui.hwnd;
        let now = self.sh.clock();
        let ending = self.sh.exit.is_some() || self.sh.root_close_sent;
        if !ending && self.sh.sys.in_move_size() && now - r.since < DYING_TIMEOUT_SECS {
            if hwnd != 0 && now - r.last_cancel > 1.0 {
                r.last_cancel = now;
                self.sh.sys.cancel_move_loop(hwnd);
            }
            if let Some(w) = self.window_mut(id) {
                w.ui.reshow = Some(r);
            }
            self.sh
                .ctx
                .request_repaint_after_for(std::time::Duration::from_millis(30), egui::ViewportId::ROOT);
            return;
        }
        if let Some(w) = self.window_mut(id) {
            w.ui.reshow = None;
        }
        self.show_spare_placed(id, None, None, r.to);
        if let Some(w) = self.window_mut(id) {
            if r.maximize {
                w.ui.maximize_pending = true;
            }
            w.ui.focus_editor = true;
        }
        let asking = self.sh.exit.as_ref().and_then(|e| e.asking);
        if ending && asking.is_some_and(|a| a != id) {
            // 終了の途中: 保存の確認を出しているウィンドウを、このウィンドウの表示の後で前面へ戻す
            self.sh.reraise_asking = true;
        } else if let Some(w) = self.window(id) {
            let (vp, hwnd) = (w.ui.viewport, w.ui.hwnd);
            let ctx = self.sh.ctx.clone();
            raise_window(&*self.sh.sys, &ctx, vp, hwnd);
        }
        self.sh.trace(&format!("reshow: window {id} shown again at {:?}", r.to));
    }

    /// 各ウィンドウの最終の可視状態を、winit へ 1 度だけ送る (`WinUi::vis_sync`)。
    /// 1 回の `pump` で表示と隠すが続いても、送るのは最後の状態だけ
    fn flush_visibility(&mut self) {
        let ctx = self.sh.ctx.clone();
        for w in &mut self.windows {
            // タイトル行を隠して運ぶウィンドウは、枠を外す命令が反映されてから表示する
            // (先に表示すると、タイトル行が一瞬見える)。この `pump` の最後の `flush_chrome` が
            // 命令を送り、次の `pump` で表示する (隠れている間の枠の変更は、可視でない
            // ウィンドウを隠し直すだけで害がない)
            // 送ったフレームが終わる前 (同じフレームの最初と最後の `pump` など) も待つ
            if w.ui.show_pending
                && w.ui.chrome_hidden.is_some()
                && (w.ui.deco_sent || w.ui.deco_epoch >= self.sh.pass_epoch)
            {
                continue;
            }
            let show = std::mem::take(&mut w.ui.show_pending);
            let vis = w.ui.vis_sync.take();
            // 最終的に隠す (預ける) ウィンドウは、表示しない
            if show && vis == Some(true) && w.ui.hwnd != 0 {
                self.sh.sys.show_window(w.ui.hwnd);
            }
            if let Some(v) = vis {
                ctx.send_viewport_cmd_to(w.ui.viewport, ViewportCommand::Visible(v));
            }
        }
    }

    /// 離した位置で開く予約 (`PendingOpen`) を、元のウィンドウの入力の反映が済んでから実行する
    fn serve_pending_open(&mut self) {
        let Some(p) = self.sh.pending_open.clone() else {
            return;
        };
        let fi = self.windows.iter().position(|w| w.ui.id == p.from);
        let valid = fi.is_some_and(|i| !self.windows[i].ui.closing && self.windows[i].tabs.contains(&p.doc));
        if !valid || self.sh.drag.is_some() || self.sh.exit.is_some() || self.sh.root_close_sent {
            self.sh.pending_open = None;
            return;
        }
        if fi.is_some_and(|i| self.has_pending_input(i)) {
            self.sh
                .ctx
                .request_repaint_after_for(std::time::Duration::from_millis(16), egui::ViewportId::ROOT);
            return;
        }
        self.sh.pending_open = None;
        self.open_released_at(p.from, p.doc, p.cursor, p.grab, Some(p.group));
    }

    /// 放した瞬間に移せなかった結合 (`PendingAttach`) を、入力の反映が済んでから実行する。
    /// 成功する・文書か結合先が無くなる・また別のドラッグが始まる、のどれかまで、毎回試す
    fn serve_pending_attach(&mut self, ctx: &egui::Context) {
        let Some(p) = self.sh.pending_attach.clone() else {
            return;
        };
        let in_carrier = self.window(p.win).is_some_and(|w| w.tabs.contains(&p.doc));
        let target_ok = self.window(p.target).is_some_and(|w| !w.ui.closing);
        if !in_carrier || !target_ok || self.sh.drag.is_some() {
            self.sh.pending_attach = None;
            return;
        }
        if self.move_must_wait(p.doc, p.target) {
            ctx.request_repaint_of(egui::ViewportId::ROOT);
            return;
        }
        let members = if p.group.len() > 1 { p.group.clone() } else { vec![p.doc] };
        if self.move_group(&members, p.target, p.index, p.doc) {
            self.sh.pending_attach = None;
            self.park_carried(p.win, ctx);
            // ドラッグで結合したときと同じく、結合先で選択して前面へ
            self.finish_drag(
                &tabdrag::DragSession {
                    doc: p.doc,
                    phase: tabdrag::Phase::Inserted { target: p.target },
                    grab: egui::Vec2::ZERO,
                    native_attempts: 0,
                    last_attempt: f64::NEG_INFINITY,
                    native_seen: false,
                    origin: None,
                    tab_grab: 0.0,
                    group: p.group.clone(),
                },
                ctx,
            );
        } else {
            // 確認の画面が出ているなど、待っても移せない
            self.sh.pending_attach = None;
        }
    }

    /// 予備のウィンドウを用意する (毎回の `pump` で、無ければ作る): 最初の本物のウィンドウが
    /// 表示され最初の描画が済んだ後から、アプリが動いている間はいつも 1 つ、隠れた状態で持つ。
    /// タブはまだ入れず、画面には出さず、ウィンドウの一覧・終了・当たり判定にも数えない。
    /// 大きさは、描画済みの本物のウィンドウと同じにしておく (使うときに改めて合わせる)。
    /// 「すべて終了」の途中・アプリを終える途中・表示できる本物のウィンドウが無いときは作らない
    fn warm_spare(&mut self) {
        if let Some(sid) = self.sh.spare {
            // 持っている予備が無効 (もう無い・閉じる途中・使用済み) なら忘れる
            if !self.window(sid).is_some_and(|w| w.ui.spare && !w.ui.closing) {
                self.sh.spare = None;
            }
        }
        if self.sh.spare.is_some()
            || self.sh.parked.is_some()
            || self.sh.exit.is_some()
            || self.sh.root_close_sent
        {
            return;
        }
        let real = |w: &&WindowState| {
            !w.ui.spare && !w.tabs.is_empty() && !w.ui.closing && w.ui.shown && w.ui.ready
        };
        // 位置の情報がある (描画済みの) ウィンドウがあれば、それと同じ大きさで作る
        let Some(src) = self
            .windows
            .iter()
            .filter(real)
            .find(|w| w.ui.geom.is_some())
            .or_else(|| self.windows.iter().find(real))
            .map(|w| w.ui.id)
        else {
            return;
        };
        // ドラッグの間は作らない (ウィンドウと GL コンテキストを作ると描画が引っかかり、
        // 遅れて現れたウィンドウが前面に出る原因になる)。ドラッグが終わってから作る。
        // 例外: 切り離しを待たせているのに、予備がまったく無い (待っても使えるものが来ない)
        let dragging = self.sh.drag.is_some()
            || self.sh.sys.in_move_size()
            || self.sh.pending_attach.is_some()
            || self.sh.pending_open.is_some()
            || self.sh.requests.iter().any(|r| matches!(r, Request::TearOff { .. }));
        let starving = self.sh.tear_wait.is_some() && self.sh.spare.is_none();
        if dragging && !starving {
            if !self.sh.warm_deferred {
                self.sh.warm_deferred = true;
                self.sh.trace("spare: re-warm deferred (drag in progress)");
            }
            return;
        }
        if std::mem::take(&mut self.sh.warm_deferred) {
            self.sh.trace("spare: re-warm after drag");
        }
        let init = self.offset_geom(src);
        let sid = self.add_empty_window(init);
        if let Some(w) = self.window_mut(sid) {
            // 位置の指定が無くても、隠して作る
            w.ui.hidden_start = true;
            w.ui.shown = false;
            w.ui.spare = true;
        }
        self.sh.spare = Some(sid);
        self.sh.trace(&format!("spare: created (window {sid})"));
    }

    /// すぐ使える予備のウィンドウ (作られて最初の描画が済み、ハンドルが分かっていて、まだ空)
    /// 普通の新しいウィンドウ用の予備: 預かったウィンドウ (同じドラッグの出し入れ専用で、
    /// まだ他の持ち主の UI の状態が残る) は使わず、作りたての予備だけを使う
    fn ready_fresh_spare(&self) -> Option<WindowId> {
        let sid = self.sh.spare?;
        self.window(sid).is_some_and(|w| w.spare_is_ready()).then_some(sid)
    }

    /// ドラッグで預かっているウィンドウ (`parked`) があれば、それを先に使う (作り直しなしの往復のため)
    fn ready_spare(&self) -> Option<WindowId> {
        [self.sh.parked, self.sh.spare]
            .into_iter()
            .flatten()
            .find(|sid| {
                // 預かったウィンドウは、OS の移動ループが終わる (取り消しが届く) までは使わない
                let awaiting_cancel = self.sh.parked == Some(*sid) && self.sh.sys.in_move_size();
                !awaiting_cancel && self.window(*sid).is_some_and(|w| w.spare_is_ready())
            })
    }

    /// 予備のウィンドウ `id` が使える状態 (最初の描画が済み、ROOT が宣言し直した) になったら記録する
    /// (計測用。どちらが後でも、そろった瞬間に一度だけ)
    /// (`ready_spare` と同じ条件が初めてそろったときだけ)
    fn trace_spare_ready(&mut self, id: WindowId) {
        let now = self.sh.clock();
        let Some(w) = self.window_mut(id) else {
            return;
        };
        if w.ui.spare_ready_traced || !w.spare_is_ready() {
            return;
        }
        w.ui.spare_ready_traced = true;
        let waiting = self.sh.tear_wait.is_some()
            || self.sh.requests.iter().any(|r| matches!(r, Request::TearOff { .. }));
        if waiting {
            // 待っている切り離しを、すぐ実行させる
            self.sh.ctx.request_repaint_of(egui::ViewportId::ROOT);
        }
        let Some(w) = self.window_mut(id) else {
            return;
        };
        let ms = (now - w.ui.created) * 1000.0;
        self.sh.trace(&format!("spare: ready (window {id}, {ms:.0} ms after created)"));
    }

    /// 予備がすぐ使えない理由 (計測用の記録)
    fn spare_unready_reason(&self) -> String {
        let Some(sid) = self.sh.spare.or(self.sh.parked) else {
            return "no spare".into();
        };
        let Some(w) = self.window(sid) else {
            return "spare window gone".into();
        };
        let u = &w.ui;
        format!(
            "spare {sid}: first frame {}, redeclared {}, hwnd {}, empty {}, closing {}, {:.0} ms since created",
            u.ready,
            u.redeclared,
            u.hwnd != 0,
            w.tabs.is_empty(),
            u.closing,
            (self.sh.clock() - u.created) * 1000.0
        )
    }

    /// 予備のウィンドウを捨てる (ホストが宣言をやめて、eframe がウィンドウを壊す)。
    /// 預かったウィンドウは、OS の移動ループがまだ続いていれば、すぐには壊さない
    /// (`dying` で、ループが終わる・`DYING_TIMEOUT_SECS` たつまで待つ)
    fn discard_spare(&mut self) {
        let in_loop = self.sh.sys.in_move_size();
        let now = self.sh.clock();
        for (sid, parked) in [(self.sh.parked.take(), true), (self.sh.spare.take(), false)]
            .into_iter()
            .filter_map(|(s, p)| s.map(|s| (s, p)))
        {
            let hwnd = self.window(sid).map_or(0, |w| w.ui.hwnd);
            if parked && in_loop && hwnd != 0 {
                self.sh.sys.cancel_move_loop(hwnd);
                self.sh.dying.push(Dying {
                    win: sid,
                    last_cancel: now,
                    since: now,
                });
                self.sh.trace(&format!("parked: discard waits for the move loop (window {sid})"));
                self.sh.ctx.request_repaint_of(egui::ViewportId::ROOT);
                continue;
            }
            if let Some(w) = self.window_mut(sid) {
                if w.ui.spare && w.tabs.is_empty() {
                    w.ui.closing = true;
                    self.sh.trace(&format!("spare: discarded (window {sid})"));
                    self.sh.ctx.request_repaint_of(egui::ViewportId::ROOT);
                }
            }
        }
    }

    /// ドラッグが終わったら、預かっているウィンドウ (`parked`) を片付ける (毎回の `pump`):
    /// 予備が無ければそれを予備にし (作り直しが要らない)、あれば捨てる。OS の移動ループが
    /// まだ続いていれば、終わるまで待つ (ループの最中にウィンドウを壊さない)
    fn settle_parked(&mut self) {
        // 切り離しの待ちの記録は、待ちの元 (要求かドラッグ) が無くなったら捨てる
        if self.sh.drag.is_none() && !self.sh.requests.iter().any(|r| matches!(r, Request::TearOff { .. })) {
            self.sh.tear_wait = None;
        }
        let Some(pid) = self.sh.parked else {
            return;
        };
        if !self.window(pid).is_some_and(|w| w.ui.spare && !w.ui.closing) {
            self.sh.parked = None; // もう無い
            return;
        }
        if self.sh.drag.is_some() || self.sh.tear_wait.is_some() {
            return;
        }
        if self.sh.sys.in_move_size() {
            self.nudge_parked_cancel(pid);
            self.sh
                .ctx
                .request_repaint_after_for(std::time::Duration::from_millis(30), egui::ViewportId::ROOT);
            return;
        }
        let spare_ok = self
            .sh
            .spare
            .is_some_and(|s| self.window(s).is_some_and(|w| w.ui.spare && !w.ui.closing));
        self.sh.parked = None;
        if spare_ok || self.sh.exit.is_some() || self.sh.root_close_sent {
            if let Some(w) = self.window_mut(pid) {
                w.ui.closing = true;
            }
            self.sh.trace(&format!("parked: retired (window {pid})"));
            self.sh.ctx.request_repaint_of(egui::ViewportId::ROOT);
        } else {
            // 昇格: 前の持ち主の UI の状態 (検索バーなど) は引き継がない
            if let Some(w) = self.window_mut(pid) {
                w.ui.reset_editing_state();
            }
            self.sh.spare = Some(pid);
            self.sh.trace(&format!("parked: became the spare (window {pid})"));
        }
    }

    /// 預かったウィンドウの移動ループの取り消しを、1 秒おきに投函し直す (取り消しが効かなかったとき用)
    fn nudge_parked_cancel(&mut self, pid: WindowId) {
        let now = self.sh.clock();
        if now - self.sh.parked_cancel <= 1.0 {
            return;
        }
        let hwnd = self.window(pid).map_or(0, |w| w.ui.hwnd);
        if hwnd != 0 {
            self.sh.parked_cancel = now;
            self.sh.sys.cancel_move_loop(hwnd);
        }
    }

    /// 無効になった予備 (使われた・閉じた) の記録を整理し、予備が無ければ作り直す
    /// (切り離さずにドラッグが終わっても、予備は捨てない)
    fn tidy_spare(&mut self) {
        self.warm_spare();
    }

    /// 予備のウィンドウ `sid` に文書を入れた直後に、カーソル (`cursor`) から `grab` だけ離れた
    /// 位置へ置いて表示する (`show_spare_at`)
    fn show_spare(&mut self, sid: WindowId, cursor: egui::Pos2, grab: egui::Vec2, size: Option<egui::Vec2>) {
        let pos = tabdrag::follow_target(cursor, grab);
        self.show_spare_at(sid, Some(pos), size);
    }

    /// 予備のウィンドウ `sid` に文書を入れた直後に、外枠の左上 `pos` (物理ピクセル) へ置き、
    /// 内側の大きさ `size` (物理ピクセル。無ければそのまま) に合わせて表示する。
    /// 隠れたまま、大きさと位置を合わせ、タイトルを付けてから見せるので、途中の状態は見えない。
    /// 隠れたウィンドウは再描画されない (作った直後の 1 回だけ描く) ので、表示した直後の
    /// 描画で、移したタブの中身が出る。使った予備は、次の `pump` で作り直す
    /// 位置 `pos` が分からなければ (元のウィンドウの場所が不明。最小化中など) 動かさず、
    /// 予備を作ったときの場所のまま表示する
    fn show_spare_at(&mut self, sid: WindowId, pos: Option<(i32, i32)>, size: Option<egui::Vec2>) {
        self.show_spare_placed(sid, pos, size, None);
    }

    /// `show_spare_at` の本体。`outer` があれば、位置と大きさの代わりに、外枠をその矩形
    /// (画面の物理ピクセル) にする (タイトル行とメニューを隠して運ぶウィンドウ: `tear_off`)
    fn show_spare_placed(
        &mut self,
        sid: WindowId,
        pos: Option<(i32, i32)>,
        size: Option<egui::Vec2>,
        outer: Option<egui::Rect>,
    ) {
        // 移した文書の本当のタイトル (通常の更新と同じ文字列)。表示する前に付けて、
        // 内部の識別用の印が一瞬でも見えないようにする
        let title = self
            .window(sid)
            .and_then(|w| w.tabs.first())
            .and_then(|id| self.docs.get(id))
            .map(window_title);
        let Some(w) = self.window_mut(sid) else {
            return;
        };
        w.ui.spare = false;
        w.ui.shown = true;
        w.ui.place_at = None;
        if let Some(t) = &title {
            // `update_ui` が同じ題を送り直さないよう控える
            w.ui.last_title = t.clone();
        }
        let (hwnd, vp) = (w.ui.hwnd, w.ui.viewport);
        match (pos, size) {
            _ if outer.is_some() => {
                let r = outer.unwrap();
                self.sh.sys.set_window_outer(hwnd, r);
                self.sh.trace(&format!("spare: placed (outer {r:?}, chrome hidden) (window {sid})"));
            }
            (Some((x, y)), Some(sz)) => {
                let (cw, ch) = (sz.x.round() as i32, sz.y.round() as i32);
                self.sh.sys.set_window_rect(hwnd, x, y, cw, ch);
                self.sh.trace(&format!("spare: resized to {cw}x{ch} at ({x}, {y}) (window {sid})"));
            }
            (Some((x, y)), None) => self.sh.sys.set_window_pos(hwnd, x, y),
            (None, _) => {}
        }
        if let Some(t) = &title {
            self.sh.sys.set_title(hwnd, t);
            // egui (winit) の持つタイトルも同じにする (後で印へ戻されないように)
            self.sh.ctx.send_viewport_cmd_to(vp, ViewportCommand::Title(t.clone()));
        }
        // 表示そのものは、この `pump` の最終の可視状態が決まってから (`flush_visibility`)。
        // `SetWindowPos` だけでは winit の内部の可視状態が「非表示」のままで、
        // `Focus` が無視され、後の `Visible(false)` も効かないので、状態も合わせる
        if let Some(w) = self.window_mut(sid) {
            w.ui.vis_sync = Some(true);
            w.ui.show_pending = true;
        }
        if self.sh.parked == Some(sid) {
            self.sh.parked = None;
            self.sh.trace(&format!("parked: reused (window {sid})"));
        }
        if self.sh.spare == Some(sid) {
            self.sh.spare = None;
        }
        self.sh.trace(&format!("spare: shown at {pos:?} (window {sid})"));
        self.sh.ctx.request_repaint_of(vp);
        // 次の予備を作らせる (ホストを起こす)
        self.sh.ctx.request_repaint_of(egui::ViewportId::ROOT);
    }

    /// ウィンドウの描画の最初に呼ぶ: ハンドルが分からなければ、作るときに付けたタイトルの印
    /// (`window_title_marker`) で探す。フォーカスを得れば `GetFocus` のほうでも分かる (そちらは
    /// 隠れたウィンドウでは使えない)。最初の描画が済んだ印も付ける
    fn note_frame(&mut self, id: WindowId, focus_hwnd: isize) {
        let need = self.window(id).is_some_and(|w| w.ui.hwnd == 0);
        let found = if need {
            self.sh.sys.find_window_by_title(&window_title_marker(id))
        } else {
            0
        };
        let first = self.window(id).is_some_and(|w| !w.ui.ready);
        if let Some(w) = self.window_mut(id) {
            if found != 0 {
                w.ui.hwnd = found;
            }
            // 印で分かったハンドルは上書きしない (`GetFocus` は、別のウィンドウを返しうる)
            if focus_hwnd != 0 && w.ui.hwnd == 0 {
                w.ui.hwnd = focus_hwnd;
            }
            w.ui.ready = true;
        }
        if first {
            let since = self.window(id).map_or(0.0, |w| (self.sh.clock() - w.ui.declared_at) * 1000.0);
            self.sh.trace(&format!(
                "window {id}: first frame {since:.0} ms after declare (hwnd {found:#x} by title, focus {focus_hwnd:#x})"
            ));
        }
        self.trace_spare_ready(id);
    }

    /// 空のタブ 1 つだけの新しいウィンドウを開く (`from` から少しずらした位置に。`None` なら既定の位置)。
    /// 予備がすぐ使えるなら、それを置いてから表示する。使えなければ作る。開いたウィンドウを返す
    fn open_new_window(&mut self, from: Option<WindowId>) -> WindowId {
        let init = from.and_then(|f| self.offset_geom(f));
        if let Some(sid) = self.ready_fresh_spare() {
            // 予備がすぐ使える: 空のタブ 1 つを入れて、置いてから表示する
            self.with_window(sid, |c| c.new_doc());
            self.show_spare_at(sid, spare_place(init), init.map(spare_size));
            sid
        } else {
            self.sh.trace(&format!("new window: spare not ready ({})", self.spare_unready_reason()));
            let id = self.add_window();
            if let Some(w) = self.window_mut(id) {
                w.ui.set_init(init);
            }
            id
        }
    }

    /// 他のプロセス (2 回目以降の起動) から頼まれたファイルの行き先にできるウィンドウ:
    /// 最後にフォーカスのあった本物のウィンドウ。それが無ければ、ほかの本物のウィンドウ。
    /// 予備・タブの無いウィンドウ・閉じる途中・退役待ち (`dying`) は除く
    fn external_target(&self) -> Option<WindowId> {
        let live = |w: &WindowState| {
            !w.ui.spare
                && !w.ui.closing
                && !w.tabs.is_empty()
                && !self.sh.dying.iter().any(|d| d.win == w.ui.id)
        };
        // 見えているウィンドウを先に (出し直しを待っているウィンドウは、ほかに無いときだけ)
        for visible in [true, false] {
            let ok = |w: &WindowState| live(w) && (!visible || w.ui.reshow.is_none());
            if let Some(w) = self.sh.last_focused.and_then(|id| self.window(id)) {
                if ok(w) {
                    return Some(w.ui.id);
                }
            }
            if let Some(w) = self.windows.iter().find(|w| ok(w)) {
                return Some(w.ui.id);
            }
        }
        None
    }

    /// 他のプロセスから頼まれたファイル `paths` を開く。
    /// 設定 `open_in_tab` が入で本物のウィンドウがあれば、その 1 つ (`external_target`) のタブとして開いて
    /// 前面に出す。切、またはウィンドウが無ければ、新しいウィンドウで開く。
    /// 一覧が空なら、空のタブ (新しいウィンドウなら空のウィンドウ) を開く。
    /// 既に別のウィンドウで開いているファイルは、そのウィンドウのタブを選択して前面に出す
    fn handle_external_open(&mut self, ctx: &egui::Context, paths: Vec<PathBuf>) {
        let target = if self.sh.open_in_tab { self.external_target() } else { None };
        if let Some(id) = target {
            self.with_window(id, |c| {
                if paths.is_empty() {
                    c.new_doc();
                } else {
                    for p in paths {
                        c.open_path(p);
                    }
                }
            });
            if let Some(w) = self.window(id) {
                raise_window(&*self.sh.sys, ctx, w.ui.viewport, w.ui.hwnd);
                ctx.request_repaint_of(w.ui.viewport);
            }
            return;
        }
        // 新しいウィンドウで開く。既に開いているファイルは、そのウィンドウを前面に出すだけ
        // (空のウィンドウを増やさない)
        let mut fresh = Vec::new();
        for p in paths.iter().cloned() {
            let key = fileio::FileKey::of(&p);
            let open = self
                .docs
                .values()
                .find(|d| d.path.as_deref().is_some_and(|dp| fileio::FileKey::of(dp).same_as(&key)))
                .map(|d| d.id);
            match open {
                Some(doc) => {
                    self.sh.activate_requests.push(doc);
                    ctx.request_repaint_of(egui::ViewportId::ROOT);
                }
                None => fresh.push(p),
            }
        }
        if !paths.is_empty() && fresh.is_empty() {
            return;
        }
        let from = self.sh.last_focused;
        let id = self.open_new_window(from);
        self.with_window(id, |c| {
            for p in fresh {
                c.open_path(p);
            }
        });
        if let Some(w) = self.window(id) {
            ctx.request_repaint_of(w.ui.viewport);
        }
    }

    /// 届いた依頼を処理する (ホストの更新で呼ぶ)。処理すると決めた (引き受けた) ときに、
    /// 依頼元へ `true` を返す。
    /// - 「すべて終了」の確認中・ウィンドウを閉じ終える途中: 引き受けず、すぐ `false` を返す
    ///   (引き受けても、そのままプロセスが終わって、ファイルが開かれないため)
    /// - ドラッグ中: 終わるまで待たせて、終わってから引き受ける。`EXT_DRAG_WAIT` を過ぎたら `false`
    /// - 依頼元が既に諦めていた (返事を受け取る側が無い) 依頼は、依頼元が自分で開くので処理しない
    fn serve_external_opens(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.sh.ext_rx {
            while let Ok(m) = rx.try_recv() {
                self.sh.ext_queue.push_back((std::time::Instant::now(), m));
            }
        }
        if self.sh.ext_queue.is_empty() {
            return;
        }
        // 「すべて終了」の依頼がまだ処理されていない (このフレームの `pump` で始まる) ときも引き受けない
        let exit_pending = self.sh.requests.iter().any(|r| matches!(r, Request::ExitAll));
        if self.sh.exit.is_some() || self.sh.root_close_sent || exit_pending {
            for (_, m) in self.sh.ext_queue.drain(..) {
                let _ = m.reply.send(false);
            }
            return;
        }
        if self.sh.drag.is_some() {
            let now = std::time::Instant::now();
            self.sh.ext_queue.retain(|(since, m)| {
                let keep = now.duration_since(*since) < EXT_DRAG_WAIT;
                if !keep {
                    let _ = m.reply.send(false);
                }
                keep
            });
            if !self.sh.ext_queue.is_empty() {
                ctx.request_repaint_after_for(std::time::Duration::from_millis(100), egui::ViewportId::ROOT);
            }
            return;
        }
        while let Some((_, m)) = self.sh.ext_queue.pop_front() {
            if m.reply.send(true).is_err() {
                continue;
            }
            self.handle_external_open(ctx, m.paths);
        }
    }

    fn serve_requests(&mut self, ctx: &egui::Context) {
        for r in std::mem::take(&mut self.sh.requests) {
            match r {
                Request::NewWindow { from } => {
                    self.open_new_window(Some(from));
                }
                Request::OpenRestored { from } => {
                    for group in std::mem::take(&mut self.sh.restore_groups) {
                        let nid = self.open_new_window(Some(from));
                        self.with_window(nid, |c| c.fill_restored(ctx, group));
                    }
                }
                Request::MoveToNewWindow { from, doc } => {
                    // 移す前に反映すべき持ち越しの入力が残っていれば、次の `pump` で再試行する
                    let src_pending = self
                        .windows
                        .iter()
                        .position(|w| w.tabs.contains(&doc))
                        .is_some_and(|i| self.has_pending_input(i));
                    if src_pending {
                        self.sh.requests.push(Request::MoveToNewWindow { from, doc });
                        continue;
                    }
                    let init = self.offset_geom(from);
                    let spare = self.ready_fresh_spare();
                    if spare.is_none() {
                        self.sh
                            .trace(&format!("move to new window: spare not ready ({})", self.spare_unready_reason()));
                    }
                    if let Some(nid) = self.detach_doc_via(doc, init, spare) {
                        if spare == Some(nid) {
                            self.show_spare_at(nid, spare_place(init), init.map(spare_size));
                        }
                    }
                }
                Request::MoveToWindow { doc, to } => {
                    if self.move_must_wait(doc, to) {
                        self.sh.requests.push(Request::MoveToWindow { doc, to });
                        continue;
                    }
                    let end = self.window(to).map_or(0, |w| w.tabs.len());
                    if self.move_doc(doc, to, end) {
                        if let Some(w) = self.window(to) {
                            raise_window(&*self.sh.sys, ctx, w.ui.viewport, w.ui.hwnd);
                        }
                    }
                }
                Request::TearOff { from, doc } => {
                    if self.sh.drag.is_some() || self.sh.exit.is_some() || self.sh.root_close_sent {
                        continue;
                    }
                    let waited = self.sh.tear_wait == Some((from, doc));
                    // 元のウィンドウがもうその文書を持っていなければ、待つ意味が無い
                    if waited && !self.window(from).is_some_and(|w| !w.ui.closing && w.tabs.contains(&doc)) {
                        self.sh.tear_wait = None;
                        continue;
                    }
                    // 待つ間にタブの列へ戻っていたら (ボタンはまだ押されている)、切り離しをやめる
                    if waited && self.sh.sys.primary_down() && self.cursor_back_in_bar(from, tabdrag::STRIP_MARGIN) {
                        self.sh.tear_wait = None;
                        self.sh.trace("pending tear-off: cancelled (cursor is back in the tab bar)");
                        continue;
                    }
                    match self.tear_off(from, doc, true, None) {
                        TearOutcome::Done => {}
                        TearOutcome::Wait => {
                            // 使えるウィンドウがまだ無い: 作って遅れて前面に出すことはせず、
                            // タブはそのまま持たせて、使えるようになるまで毎回の `pump` で再試行する
                            self.note_tear_wait(from, doc);
                            let r = Request::TearOff { from, doc };
                            if !self.sh.requests.contains(&r) {
                                self.sh.requests.push(r);
                            }
                            // 使えるようになったときは `trace_spare_ready` が起こす。それまでは
                            // 離されたかどうかを、短い間隔で見るだけ (毎回すぐ再描画しない)
                            self.sh.ctx.request_repaint_after_for(
                                std::time::Duration::from_millis(20),
                                egui::ViewportId::ROOT,
                            );
                        }
                        TearOutcome::No => {
                            if waited {
                                // 待つ間にボタンが離された: 普通の新しいウィンドウとして開く
                                self.sh.tear_wait = None;
                                if !self.sh.sys.primary_down() {
                                    let grab = self.window(from).and_then(|w| {
                                        w.ui.tab_reorder.as_ref().filter(|r| r.doc == doc && !r.cancelled).map(|r| r.grab_x)
                                    });
                                    self.queue_open_released(from, doc, tabdrag::STRIP_MARGIN, grab);
                                }
                            } else {
                                // 持ち越しの入力の反映待ちなら、次の `pump` で再試行する
                                // (ボタンが離されたなら、次の試行で何もせず終わる)
                                let pending = self
                                    .windows
                                    .iter()
                                    .position(|w| w.ui.id == from)
                                    .is_some_and(|i| self.has_pending_input(i));
                                let r = Request::TearOff { from, doc };
                                if pending && !self.sh.requests.contains(&r) {
                                    self.sh.requests.push(r);
                                }
                            }
                        }
                    }
                }
                Request::ExitAll => self.start_exit_all(ctx),
            }
        }
    }

    /// タブ `doc` を、ウィンドウ `from` から切り離して、カーソルに付いてくる状態 (`Carrying`) にする。
    /// - タブが 1 つだけなら、ウィンドウごと (新しいウィンドウは作らない)
    /// - そうでなければ、使える空のウィンドウ (預かったもの・予備) へ入れて、そのタブがカーソルの下に
    ///   来る位置へ置いて表示する。使えるものがまだ無ければ、窓を作らず `Wait` を返す
    ///   (呼び出し側が、使えるようになるまで再試行する: 遅れて現れた窓が前面に出るのを避ける)
    ///
    /// `press_in_from` は、`from` が (ボタンを押された側として) 離した通知を受け取れなくなるか。
    /// その場合は、`from` の egui に離した通知を差し込む (`WinUi::synth_release`)。
    /// ボタンがもう離されていたり、`from` がまだ描かれていなかったりしたら何もしない (`No`)
    /// `carried_grab` は、別のウィンドウから運んで入れたタブをもう一度切り離すときの、つかんだ位置
    /// (タブの左端から。点)。そのタブは、この位置でカーソルに付けて描いている
    fn tear_off(&mut self, from: WindowId, doc: u64, press_in_from: bool, carried_grab: Option<f32>) -> TearOutcome {
        let Some(cursor) = self.sh.sys.cursor_pos() else {
            return TearOutcome::No;
        };
        if !self.sh.sys.primary_down() {
            return TearOutcome::No;
        }
        let Some(fi) = self.windows.iter().position(|w| w.ui.id == from) else {
            return TearOutcome::No;
        };
        let Some(mut geom) = self.windows[fi].ui.geom.clone() else {
            return TearOutcome::No;
        };
        // 列の中でドラッグしていたタブは、押し始めた位置でつかんだままポインタに付けて描いている:
        // そのタブの位置を、並びの位置ではなく描いている位置 (カーソルからつかんだ位置だけ左) にして、
        // 切り離した後もつかんだ位置を保つ
        // ウィンドウごと運ぶときは、ウィンドウ全体を同じだけずらした位置 (`geom_whole`) から置く場所を求める
        // (タブとウィンドウの位置関係は変えない)。いまの位置 (`real_geom`) は、隠した瞬間の置き場所に使う
        let real_geom = geom.clone();
        let mut geom_whole = geom.clone();
        // (別のウィンドウから入れたタブも同じ: 運んでいたときのつかんだ位置で描いている)
        let float_grab = carried_grab.or_else(|| {
            self.windows[fi].ui.tab_reorder.as_ref().filter(|r| r.doc == doc && !r.cancelled).map(|r| r.grab_x)
        });
        if let Some(grab_pt) = float_grab {
            let ppp = geom.ppp;
            if let Some(t) = geom.tabs.iter_mut().find(|(id, _, _)| *id == doc) {
                let w = t.2 - t.1;
                let x0 = cursor.x - (grab_pt * ppp).clamp(0.0, w.max(0.0));
                let dx = x0 - t.1;
                t.1 = x0;
                t.2 = x0 + w;
                geom_whole.inner = geom_whole.inner.translate(egui::vec2(dx, 0.0));
                geom_whole.bar = geom_whole.bar.translate(egui::vec2(dx, 0.0));
                for t in geom_whole.tabs.iter_mut() {
                    t.1 += dx;
                    t.2 += dx;
                }
            }
        }
        // 運搬を終えて戻す途中のウィンドウは、まだ持たない
        if self.windows[fi].ui.chrome_hidden.is_some() {
            return TearOutcome::No;
        }
        let n_tabs = self.windows[fi].tabs.len();
        let group = self.windows[fi].drag_group(doc);
        // 全部のタブを運ぶなら、ウィンドウごと
        let whole = n_tabs <= group.len().max(1);
        let menu_pt = self.windows[fi].ui.menu_h;
        let menu_px = menu_pt * geom.ppp;
        let src_hwnd = self.windows[fi].ui.hwnd;
        let src_maximized = self.windows[fi].ui.maximized;
        // 最大化しているウィンドウから運び出すときは、元に戻したときの大きさ (標準の大きさ) にする
        let normal_inner = src_maximized.then(|| self.normal_inner_px(src_hwnd, &geom));
        let base_inner = normal_inner.unwrap_or(geom.inner.size());
        let hidden_state = HiddenChrome {
            menu_pt,
            inner_pt: base_inner / geom.ppp,
            ppp: geom.ppp,
            offset: geom.outer_offset,
        };
        // 始めた場所 (Esc で取り消したときに戻す先)。並べ替えの途中から切り離したときは、
        // 並べ替える前の並び
        let origin = {
            let w = &self.windows[fi];
            if whole {
                let rect = if w.ui.hwnd == 0 {
                    None
                } else if src_maximized {
                    self.sh.sys.normal_rect(w.ui.hwnd)
                } else {
                    self.sh.sys.window_rect(w.ui.hwnd)
                };
                // 選択は、ドラッグを始める前のタブ (始めるとつかんだタブを選択中にするので)
                let before = w.ui.tab_reorder.as_ref().filter(|r| r.doc == doc).and_then(|r| r.orig_active);
                tabdrag::Origin {
                    win: from,
                    order: w.tabs.clone(),
                    whole: true,
                    active: before.or_else(|| w.tabs.get(w.ui.active).copied()),
                    sel: w.ui.tab_sel.clone(),
                    rect,
                    maximized: src_maximized && w.ui.hwnd != 0,
                }
            } else {
                let order = w
                    .ui
                    .tab_reorder
                    .as_ref()
                    .filter(|r| r.doc == doc && !r.cancelled)
                    .map(|r| r.orig_order.clone())
                    .unwrap_or_else(|| w.tabs.clone());
                // 選択は、ドラッグを始める前のタブ (始めるとつかんだタブを選択中にするので)
                let before = w.ui.tab_reorder.as_ref().filter(|r| r.doc == doc).and_then(|r| r.orig_active);
                tabdrag::Origin {
                    win: from,
                    order,
                    whole: false,
                    active: before.or_else(|| w.tabs.get(w.ui.active).copied()),
                    sel: w
                        .ui
                        .tab_reorder
                        .as_ref()
                        .filter(|r| r.doc == doc)
                        .map_or_else(|| w.ui.tab_sel.clone(), |r| r.orig_sel.clone()),
                    rect: None,
                    maximized: false,
                }
            }
        };
        // つかんだ位置 (タブの左端から。点: 倍率の違うウィンドウへ入れても、タブの中の同じ位置をつかむ)
        let tab_grab = geom
            .tabs
            .iter()
            .find(|(id, _, _)| *id == doc)
            .map_or(0.0, |(_, x0, x1)| (cursor.x - x0).clamp(0.0, (x1 - x0).max(0.0)) / geom.ppp.max(0.01));
        // まとめて運ぶとき、つかんだタブより前に並ぶタブの数 (新しいウィンドウで、つかんだタブが
        // カーソルの下に来るよう、その幅の分だけ左へずらす)
        let lead_k = group.iter().position(|d| *d == doc).unwrap_or(0);
        let pitch = geom
            .tabs
            .iter()
            .find(|(id, _, _)| *id == doc)
            .map_or(0.0, |(_, x0, x1)| x1 - x0);
        let (win, grab) = if whole {
            self.sh.trace(&format!("tear-off: begin (window {from}, doc {doc}, whole window)"));
            let (hwnd, maximized) = (src_hwnd, src_maximized);
            if hwnd != 0 && maximized {
                // 最大化から運び出す: 元に戻したときの大きさにし、タイトル行とメニューを隠して、
                // つかんでいたタブがつかんだ位置のままカーソルの下に来る場所へ置く
                let geom = &geom_whole;
                let (_, x0, x1) = geom.tabs.iter().find(|(id, _, _)| *id == doc).copied().unwrap_or((
                    doc,
                    geom.bar.left(),
                    geom.bar.left(),
                ));
                let grab_x = (cursor.x - x0).clamp(0.0, (x1 - x0).min(base_inner.x - 8.0 * geom.ppp).max(0.0));
                let outer_min = egui::pos2(
                    cursor.x - grab_x - (x0 - geom.inner.left()),
                    cursor.y - (geom.bar.center().y - geom.inner.top() - menu_px),
                );
                let rect = egui::Rect::from_min_size(
                    outer_min,
                    egui::vec2(base_inner.x, (base_inner.y - menu_px).max(1.0)),
                );
                self.sh.sys.unmaximize(hwnd);
                self.sh.sys.set_window_outer(hwnd, rect);
                let w = &mut self.windows[fi];
                w.ui.chrome_hidden = Some(hidden_state);
                w.ui.maximized = false;
                (from, cursor - outer_min)
            } else if hwnd != 0 {
                // ドラッグの間、タイトル行とメニューを隠す。外枠は、タブの列がウィンドウの一番上に
                // 来て、つかんでいたタブがつかんだ位置のままカーソルの下に来る場所へ置く
                // (切り離しの判定が成り立った時点で、カーソルはタブの列から離れている)。
                // 枠は `flush_chrome` が外す。外枠は枠の変更で変わらない
                // 隠した瞬間は、タブの列を画面上で動かさない位置 (`hidden_chrome_rect`) に置き、
                // つかんだタブをカーソルの下へ持ってくる最終の位置へは、約 0.1 秒かけて滑らせる
                // (`drag_tick` が毎回 `grab` を補間する。その間は OS の移動ループを始めない:
                // 移動ループは、始めた時点のカーソルとの距離を保つので、補間が終わってから始める)
                let hidden = tabdrag::hidden_chrome_rect(&real_geom, menu_px);
                let start_grab = cursor - hidden.min;
                let final_grab = tabdrag::whole_window_placement_hidden(&geom_whole, cursor, doc, menu_px)
                    .map_or(start_grab, |p| p.grab);
                self.sh.sys.set_window_outer(hwnd, hidden);
                self.windows[fi].ui.chrome_hidden = Some(hidden_state);
                if (final_grab - start_grab).length() > 0.5 {
                    self.windows[fi].ui.glide = Some(Glide {
                        start: self.sh.clock(),
                        from: start_grab,
                        to: final_grab,
                    });
                }
                (from, start_grab)
            } else {
                (from, tabdrag::whole_window_grab(&geom_whole, cursor))
            }
        } else {
            let Some(pl) = tabdrag::tear_placement(&geom, cursor, doc) else {
                return TearOutcome::No;
            };
            let init = InitGeom {
                outer_min: pl.outer_min,
                inner_size: base_inner / geom.ppp,
                ppp: geom.ppp,
            };
            // 預かったウィンドウか予備がすぐ使えれば、それへ入れる (作る待ち時間が無い)。
            // まだなら、窓は作らず待つ (切り離せない状況なら、待たずに `No`)
            let Some(spare) = self.ready_spare() else {
                let blocked = !self.windows[fi].ui.modals.is_empty() || self.has_pending_input(fi);
                return if blocked { TearOutcome::No } else { TearOutcome::Wait };
            };
            self.sh.trace(&format!("tear-off: begin (window {from}, doc {doc}, reusing window {spare})"));
            let moved = if group.len() > 1 {
                self.move_group(&group, spare, 0, doc).then_some(spare)
            } else {
                self.detach_doc_via(doc, Some(init), Some(spare))
            };
            let Some(nid) = moved else {
                return TearOutcome::No;
            };
            // タイトル行とメニューを隠したウィンドウとして、置いてから表示する。タブの列が
            // ウィンドウの一番上に来て、1 つ目のタブがつかんだ位置のままカーソルの下に来る。
            // 大きさは、元の内側からメニューの高さを引いたもの (戻すと元の大きさになる)
            let mut hp = tabdrag::tear_placement_hidden(&geom, cursor, doc, menu_px).unwrap_or(pl);
            if lead_k > 0 {
                // つかんだタブの前に並ぶタブの分だけ左へ
                let shift = egui::vec2(lead_k as f32 * pitch, 0.0);
                hp.outer_min -= shift;
                hp.grab += shift;
            }
            let rect = egui::Rect::from_min_size(
                hp.outer_min,
                egui::vec2(base_inner.x, (base_inner.y - menu_px).max(1.0)),
            );
            self.show_spare_placed(nid, None, None, Some(rect));
            if let Some(w) = self.window_mut(nid) {
                w.ui.chrome_hidden = Some(hidden_state);
                w.ui.menu_h = menu_pt;
            }
            (nid, hp.grab)
        };
        if press_in_from {
            if let Some(w) = self.window_mut(from) {
                w.ui.synth_release = true;
            }
        }
        self.sh.esc_seen = false; // 前のドラッグの Esc を持ち越さない
        self.sh.drag = Some(tabdrag::DragSession {
            doc,
            phase: tabdrag::Phase::Carrying { win },
            grab,
            native_attempts: 0,
            last_attempt: f64::NEG_INFINITY,
            native_seen: false,
            origin: Some(origin),
            tab_grab,
            group: if group.len() > 1 { group.clone() } else { Vec::new() },
        });
        if self.sh.tear_wait == Some((from, doc)) {
            self.sh.tear_wait = None;
            self.sh.trace(&format!("pending tear-off: served (window {win}, doc {doc})"));
        }
        self.sh.ctx.request_repaint_of(egui::ViewportId::ROOT);
        TearOutcome::Done
    }

    /// 最大化しているウィンドウ (`hwnd`) を元に戻したときの、内側の大きさ (物理ピクセル)。
    /// OS から取れなければ、新しいウィンドウの既定の大きさ (1000x700 点)
    fn normal_inner_px(&self, hwnd: isize, geom: &tabdrag::WinGeom) -> egui::Vec2 {
        let ins = self
            .sh
            .sys
            .frame_insets(hwnd)
            .unwrap_or_else(|| tabdrag::Insets::from_offset(geom.outer_offset));
        match self.sh.sys.normal_rect(hwnd) {
            Some(r) => egui::vec2(
                (r.width() - ins.left - ins.right).max(100.0 * geom.ppp),
                (r.height() - ins.top - ins.bottom).max(100.0 * geom.ppp),
            ),
            None => egui::vec2(1000.0, 700.0) * geom.ppp,
        }
    }

    /// 切り離しを待たせる (一度だけ記録する)
    fn note_tear_wait(&mut self, from: WindowId, doc: u64) {
        if self.sh.tear_wait != Some((from, doc)) {
            self.sh.tear_wait = Some((from, doc));
            let why = self.spare_unready_reason();
            self.sh.trace(&format!("pending tear-off: waiting (window {from}, doc {doc}; {why})"));
        }
    }

    /// ウィンドウ `win` のタブの列の、見えている範囲の左右の端 (画面の物理ピクセル)。
    /// まだ描いていなければ、タブの列の範囲
    fn strip_range(&self, win: WindowId, g: &tabdrag::WinGeom) -> (f32, f32) {
        match self.window(win).and_then(|w| w.ui.strip_vis_local) {
            Some(v) => (g.inner.left() + v.left() * g.ppp, g.inner.left() + v.right() * g.ppp),
            None => (g.bar.left(), g.bar.right()),
        }
    }

    /// カーソルが、ウィンドウ `from` のタブの列の近く (列の周り `margin` 点の内側) に戻っているか
    fn cursor_back_in_bar(&self, from: WindowId, margin: f32) -> bool {
        let (Some(cursor), Some(g)) = (self.sh.sys.cursor_pos(), self.window(from).and_then(|w| w.ui.geom.clone()))
        else {
            return false;
        };
        tabdrag::near_strip(cursor, g.bar, margin * g.ppp)
    }


    /// 切り離しを待つ間にボタンが離された: カーソルがまだタブの列から離れていれば、離した位置で
    /// 普通の新しいウィンドウを開く予約をする (`serve_pending_open` が、元のウィンドウの入力の
    /// 反映が済んでから開く)。予約したら true
    /// `margin` は、その列で使う余白 (元の列は `STRIP_MARGIN`、運んで入れた別の列は `KEEP_MARGIN`)
    /// `grab` は、タブをカーソルに付けて描いていたときのつかんだ位置 (点。`PendingOpen::grab`)
    fn queue_open_released(&mut self, from: WindowId, doc: u64, margin: f32, grab: Option<f32>) -> bool {
        let Some(cursor) = self.sh.sys.cursor_pos() else {
            return false;
        };
        if self.cursor_back_in_bar(from, margin) {
            return false;
        }
        let group = self.window(from).map_or(vec![doc], |w| {
            let g = w.drag_group(doc);
            if g.is_empty() { vec![doc] } else { g }
        });
        self.sh.pending_open = Some(PendingOpen { from, doc, cursor, grab, group });
        self.sh.ctx.request_repaint_of(egui::ViewportId::ROOT);
        true
    }

    /// 離した位置 `cursor` に、文書 `doc` を普通の新しいウィンドウとして開く (ボタンは離れているので、
    /// 前面に出てよい)。開いたら true
    /// 複数選択の中のタブなら、選択したタブをまとめて開く (`tear_off` と同じ。全部なら何もしない)。
    /// 最大化しているウィンドウからは、元に戻したときの大きさで開く
        /// `group` は、予約した時点で運ぶことにしたタブ (空なら、いまの複数選択から決める)。
    /// いまも元のウィンドウにあるものだけを (並びの順に) 運ぶ: 欠けた分で中止すると、離した操作が
    /// 何も起きずに消えるため。つかんだタブが無ければ中止する
    fn open_released_at(
        &mut self,
        from: WindowId,
        doc: u64,
        cursor: egui::Pos2,
        grab: Option<f32>,
        group: Option<Vec<u64>>,
    ) -> bool {
        let Some(w) = self.window(from) else {
            return false;
        };
        let Some(mut geom) = w.ui.geom.clone() else {
            return false;
        };
        // タブの間隔は、つかんだタブの位置を書き換える前の並びで測る
        let pitch = geom.tabs.get(1).zip(geom.tabs.first()).map_or(0.0, |(b, a)| b.1 - a.1);
        // カーソルに付けて描いていたタブは、描いていた位置 (カーソルからつかんだ位置だけ左) から置く
        // (`tear_off` と同じ)
        if let Some(grab_pt) = grab {
            let ppp = geom.ppp;
            if let Some(t) = geom.tabs.iter_mut().find(|(id, _, _)| *id == doc) {
                let w = t.2 - t.1;
                t.1 = cursor.x - (grab_pt * ppp).clamp(0.0, w.max(0.0));
                t.2 = t.1 + w;
            }
        }
        let group: Vec<u64> = match group {
            // 予約した組み合わせだけを運ぶ (空なら、つかんだタブだけ。いまの複数選択は見ない)
            Some(g) => {
                if !w.tabs.contains(&doc) {
                    return false;
                }
                let g = if g.is_empty() { vec![doc] } else { g };
                w.tabs.iter().copied().filter(|d| g.contains(d)).collect()
            }
            None => w.drag_group(doc),
        };
        if w.tabs.len() <= group.len().max(1) {
            return false; // 全部のタブ: 切り離しても同じ
        }
        let (hwnd, maximized) = (w.ui.hwnd, w.ui.maximized);
        let Some(mut pl) = tabdrag::tear_placement(&geom, cursor, doc) else {
            return false;
        };
        // まとめて開くときは、つかんだタブがカーソルの下に来るよう、その前に並ぶタブの分だけ左へ
        let lead_k = group.iter().position(|d| *d == doc).unwrap_or(0);
        pl.grab.x += lead_k as f32 * pitch;
        pl.outer_min.x -= lead_k as f32 * pitch;
        let inner_px = if maximized { self.normal_inner_px(hwnd, &geom) } else { geom.inner.size() };
        let init = InitGeom {
            outer_min: pl.outer_min,
            inner_size: inner_px / geom.ppp,
            ppp: geom.ppp,
        };
        let spare = self.ready_fresh_spare();
        let nid = if group.len() > 1 {
            let (nid, fresh) = match spare {
                Some(sid) => (sid, false),
                None => (self.add_empty_window(Some(init)), true),
            };
            if !self.move_group(&group, nid, 0, doc) {
                if fresh {
                    self.windows.retain(|w| w.ui.id != nid);
                }
                return false;
            }
            nid
        } else {
            let Some(nid) = self.detach_doc_via(doc, Some(init), spare) else {
                return false;
            };
            nid
        };
        if spare == Some(nid) {
            self.show_spare(nid, cursor, pl.grab, Some(inner_px));
        }
        self.sh.trace(&format!(
            "pending tear-off: released before a window was ready, opened normally (window {nid}, doc {doc})"
        ));
        true
    }

    /// 運んでいたウィンドウ `win` の文書が別のウィンドウへ入って空になったとき: 壊さずに、
    /// 隠して預かる (`parked`)。同じドラッグの次の切り離しで使い回せるので、すばやく出し入れしても
    /// ウィンドウを作らない。ドラッグが終われば予備になる (`settle_parked`)。
    ///
    /// 隠すのは `Sys::hide_window` (アクティブにしない): アクティブなウィンドウを普通に隠すと、
    /// OS が重なり順で次のウィンドウ (切り離し元など) を前面に出してしまう。
    /// OS の移動ループの最中なら、先に取り消しを投函する (ループの最中に壊すわけではないので、
    /// 待つ必要はない)。預かれない (タブが残っている・ハンドルが不明・すでに預かっている・
    /// 終了の途中) ときは、従来どおり `retire_carried` で片付ける
    fn park_carried(&mut self, win: WindowId, ctx: &egui::Context) {
        let emptied = self.window(win).is_some_and(|w| w.tabs.is_empty());
        let native = self.sh.sys.in_move_size();
        let mut hwnd = self.window(win).map_or(0, |w| w.ui.hwnd);
        if hwnd == 0 && native {
            hwnd = self.sh.sys.focused_hwnd();
        }
        let can = emptied
            && hwnd != 0
            && self.sh.parked.is_none()
            && self.sh.exit.is_none()
            && !self.sh.root_close_sent;
        if !can {
            self.retire_carried(win, ctx);
            return;
        }
        if let Some(w) = self.window_mut(win) {
            // `move_doc` が空になったウィンドウに付けた「閉じる」を外す (同じロックの中なので、
            // ホストはまだ見ていない)
            w.ui.closing = false;
            w.ui.chrome_hidden = None; // 預ける間に枠を戻す (使い回すときに、また隠す)
            w.ui.glide = None;
            w.ui.hwnd = hwnd;
            w.ui.spare = true;
            w.ui.shown = false;
            w.ui.hidden_start = true;
            w.ui.place_at = None;
            // 隠れた間に古い入力・位置の情報が残らないようにする (予備と同じ状態へ)
            w.ui.geom = None;
            w.ui.bar_local = None;
            w.ui.strip_vis_local = None;
            w.ui.tab_rects_local.clear();
            w.ui.focused = false;
            w.ui.editor_focused = false;
            w.ui.pointer_down = false;
            w.ui.synth_release = false;
            // winit も隠れた状態にそろえる (この `pump` で先に表示した分の `Visible(true)` は、
            // 送る前に上書きされる: `flush_visibility`)
            w.ui.vis_sync = Some(false);
            w.ui.show_pending = false;
        }
        self.sh.chrome_restore.retain(|r| r.win != win);
        if native {
            self.sh.parked_cancel = self.sh.clock();
            self.sh.sys.cancel_move_loop(hwnd);
        }
        self.sh.sys.hide_window(hwnd);
        self.sh.parked = Some(win);
        self.sh.trace(&format!("parked: window {win} hidden and kept (hwnd {hwnd:#x}, move loop {native})"));
        ctx.request_repaint_of(egui::ViewportId::ROOT);
    }

    /// 動かしているウィンドウの `Phase::Carrying` を `Inserted` へ移すときの後始末:
    /// 空になったそのウィンドウを閉じる (タブが残っていれば閉じず、移動ループだけ終える)。OS の移動ループの最中なら、先にループを終わらせて
    /// (`WM_CANCELMODE`)、画面から隠し、ループが終わってから閉じる
    /// (ループの最中にウィンドウを壊さない)。ハンドルがまだ分からなくても、ループの最中なら
    /// 壊さずに待つ (動かしているウィンドウはフォーカスを持つので、そのハンドルを使う)
    fn retire_carried(&mut self, win: WindowId, ctx: &egui::Context) {
        let now = self.sh.clock();
        let native = self.sh.sys.in_move_size();
        let Some((mut hwnd, vp)) = self.window(win).map(|w| (w.ui.hwnd, w.ui.viewport)) else {
            return;
        };
        // 運んでいる間に読み込みが終わって別のタブが増えていたら、そのウィンドウは空ではない:
        // 隠さず・壊さず、移動ループだけを終わらせて、その場に残す
        if self.window(win).is_some_and(|w| !w.tabs.is_empty()) {
            if native {
                if hwnd == 0 {
                    hwnd = self.sh.sys.focused_hwnd();
                }
                if hwnd != 0 {
                    self.sh.sys.cancel_move_loop(hwnd);
                }
            }
            // その場に残すので、タイトル行とメニューも、タブの列をその場に残して戻す
            self.end_carry(win);
            ctx.request_repaint_of(egui::ViewportId::ROOT);
            return;
        }
        self.drop_chrome(win);
        if native {
            if hwnd == 0 {
                hwnd = self.sh.sys.focused_hwnd();
            }
            if let Some(w) = self.window_mut(win) {
                w.ui.closing = false; // ループが終わるまで壊さない
                if hwnd != 0 {
                    w.ui.hwnd = hwnd;
                }
            }
            ctx.send_viewport_cmd_to(vp, ViewportCommand::Visible(false));
            if hwnd != 0 {
                self.sh.sys.cancel_move_loop(hwnd);
            }
            self.sh.dying.push(Dying {
                win,
                last_cancel: now,
                since: now,
            });
        }
        ctx.request_repaint_of(egui::ViewportId::ROOT);
    }

    /// ドラッグの進行 (毎フレーム、どのウィンドウの描画の前後・ホストの更新からでも呼ぶ。冪等)。
    /// カーソルとボタンを `Sys` で調べて、次のように進める:
    /// - `Carrying`: カーソルが他のウィンドウのタブの列の上なら、そこへ文書を入れて `Inserted` へ。
    ///   そうでなければ、ウィンドウをカーソルに付けて動かす (OS の移動ループが動いていなければ)
    /// - `Inserted`: タブの列から離れたら、もう一度切り離す。上にあれば、カーソルの位置へ文書を並べ替える
    /// - ボタンが離されたら終わり (`Inserted` なら、そのウィンドウで文書を選択して前面へ)
    fn drag_tick(&mut self, ctx: &egui::Context) {
        let now = self.sh.clock();
        // OS の移動ループが終わるのを待っていたウィンドウを閉じる。
        // ループが終わるまでは壊さない (取り消しが効かなければ、1 秒おきに投函し直す)
        if !self.sh.dying.is_empty() {
            let in_loop = self.sh.sys.in_move_size();
            let mut still = Vec::new();
            for mut d in std::mem::take(&mut self.sh.dying) {
                let Some(w) = self.window(d.win) else {
                    continue; // もう無い
                };
                if !in_loop || now - d.since > DYING_TIMEOUT_SECS {
                    if let Some(w) = self.window_mut(d.win) {
                        w.ui.closing = true;
                    }
                    ctx.request_repaint_of(egui::ViewportId::ROOT);
                    continue;
                }
                if now - d.last_cancel > 1.0 {
                    d.last_cancel = now;
                    let mut hwnd = w.ui.hwnd;
                    if hwnd == 0 {
                        hwnd = self.sh.sys.focused_hwnd();
                        if hwnd != 0 {
                            if let Some(w) = self.window_mut(d.win) {
                                w.ui.hwnd = hwnd;
                            }
                        }
                    }
                    if hwnd != 0 {
                        self.sh.sys.cancel_move_loop(hwnd);
                    }
                }
                still.push(d);
            }
            // まだ待つものがあるときは、間を置いて確かめ直す (撤去が決まったときは上で即座に起こす。
            // 投函し直しは 1 秒おきなので、毎フレーム見張る必要はない)
            if !still.is_empty() {
                ctx.request_repaint_after_for(
                    std::time::Duration::from_millis(30),
                    egui::ViewportId::ROOT,
                );
            }
            self.sh.dying = still;
        }
        // 預かったウィンドウの移動ループの取り消しが効かなければ、投函し直す
        if let Some(pid) = self.sh.parked {
            if self.sh.sys.in_move_size() {
                self.nudge_parked_cancel(pid);
            }
        }
        if self.sh.drag.is_none() {
            return;
        }
        let Some(cursor) = self.sh.sys.cursor_pos() else {
            return;
        };
        let Some(mut s) = self.sh.drag.take() else {
            return;
        };
        let down = self.sh.sys.primary_down();
        let mut keep = true;
        // OS の移動ループが (Esc などで) 取り消され、ボタンはまだ押されている
        let mut os_cancelled = false;
        match s.phase {
            tabdrag::Phase::Carrying { win } => {
                // 移動ループをまだ観測していない間 (運び始めの補間の間と、移動ループを始めるまで)
                // は、OS の取り消しが届かない: Esc はドラッグ側で受け取り、結合せずにドラッグを終える。
                // 補間の完了・結合の判定・移動ループの開始のどれよりも先に調べる
                // (補間が終わる直前の Esc を取りこぼさない)
                // 記録された Esc (pump の間に押して離されたもの) は、条件にかかわらず一度で消費する
                let esc_event = std::mem::take(&mut self.sh.esc_seen);
                // 記録された Esc は、ボタンを放した後の tick でも取り消しとして確定する
                // (Esc を押してから放すまでが pump の間に収まっても、結合しない)
                if !s.native_seen
                    && !self.sh.sys.in_move_size()
                    && (esc_event || (down && self.sh.sys.escape_down()))
                    && self.window(win).is_some()
                {
                    os_cancelled = true;
                    if !esc_event {
                        // ポーリングで取り消した: 同じ Esc の押下イベントは、あとからエディタへ届いても渡さない
                        self.sh.esc_consumed = true;
                    }
                    self.sh.trace("drag: cancelled by Esc before the move loop");
                }
                // 運び始めの補間: つかんだ位置を、最終の位置へ近づける
                if let Some(g) = self.window(win).and_then(|w| w.ui.glide) {
                    let (grab, done) = tabdrag::glide_grab(g.from, g.to, now - g.start);
                    s.grab = grab;
                    if done {
                        if let Some(w) = self.window_mut(win) {
                            w.ui.glide = None;
                        }
                    }
                }
                let gliding = self.window(win).is_some_and(|w| w.ui.glide.is_some());
                // 動かしているウィンドウ・閉じる途中・タブの無いウィンドウは除く。
                // 重なっているときは、実際の重なり順 (Z オーダー) で手前のウィンドウを選ぶ
                // 一部のタブを切り離した元のウィンドウの列へは、列の周り (`STRIP_MARGIN`) まで来れば戻す
                let own = s.origin.as_ref().filter(|o| !o.whole).map(|o| o.win);
                let cands: Vec<tabdrag::Cand> = self
                    .windows
                    .iter()
                    .filter(|w| w.ui.id != win && !w.ui.closing && !w.tabs.is_empty())
                    .filter_map(|w| {
                        let g = w.ui.geom.as_ref()?;
                        let o = g.outer_min();
                        let body = egui::Rect::from_min_max(
                            o,
                            g.inner.max + egui::vec2(g.outer_offset.x, g.outer_offset.x),
                        );
                        let bar = if own == Some(w.ui.id) {
                            g.bar.expand(tabdrag::STRIP_MARGIN * g.ppp)
                        } else {
                            g.bar
                        };
                        Some(tabdrag::Cand {
                            id: w.ui.id,
                            hwnd: w.ui.hwnd,
                            bar,
                            body,
                        })
                    })
                    .collect();
                let stack = if cands.is_empty() {
                    Vec::new()
                } else {
                    self.sh.sys.window_stack()
                };
                // OS の移動ループが (Esc などで) 取り消された: 一度動いた移動ループが、ボタンを
                // 離さないまま終わった。結合の判定より先に調べる (取り消した瞬間にカーソルが
                // 別のウィンドウのタブの列の上にあっても、結合しない)。追従も再投函もせず、
                // ここでドラッグを終える (放したとき (何もない場所) と同じ後始末)
                if s.native_seen && down && !self.sh.sys.in_move_size() && self.window(win).is_some() {
                    os_cancelled = true;
                    self.sh.trace("drag: native move loop cancelled by the OS (button still down)");
                }
                // 結合できなかった (別のウィンドウに確認の画面が出ているなど) ときは、結合しなかったのと
                // 同じに、通常の追従へ進む (補間も追従も止めない)
                let mut want_follow = false;
                if self.window(win).is_none() {
                    keep = false;
                } else if os_cancelled {
                    // 何もしない (下の後始末へ)
                } else if let Some(target) = tabdrag::topmost_bar_hit(cursor, &cands, &stack)
                    .filter(|t| !self.bar_covered_by_other(cursor, win, *t))
                {
                    let members = s.members();
                    let idx = self
                        .window(target)
                        .and_then(|w| w.ui.geom.as_ref())
                        .map_or(0, |g| insert_index_for(cursor.x, &s, &members, g, false, (g.bar.left(), g.bar.right())));
                    if self.move_group(&members, target, idx, s.doc) {
                        self.cancel_pending_start(&s, win);
                        self.park_carried(win, ctx);
                        s.phase = tabdrag::Phase::Inserted { target };
                    } else if !down && self.move_must_wait(s.doc, target) {
                        // 放した瞬間に入力の反映待ちで断られた: セッションは終わるが、結合は
                        // 反映が済んでから実行する (これが無いと、独立したウィンドウが残る)
                        self.sh.pending_attach = Some(PendingAttach {
                            doc: s.doc,
                            group: s.group.clone(),
                            win,
                            target,
                            index: idx,
                        });
                    } else if down {
                        want_follow = true;
                    }
                } else {
                    want_follow = true;
                }
                // 本文の上で止めたら、後ろに隠れたウィンドウを前に出す (タブの列に入れられるように)
                if want_follow && down {
                    self.body_hover_step(cursor, win, &cands, &stack, now);
                } else {
                    self.sh.body_hover = None;
                }
                if want_follow && {
                    // 結合しないなら、表示を待たせていた運搬用のウィンドウを、いま表示する
                    // (このあとの移動ループの開始は、表示の後)
                    self.flush_visibility();
                    self.window(win).is_some()
                } {
                    let w = self.window(win).unwrap();
                    let (hwnd, vp, shown, show_pending) =
                        (w.ui.hwnd, w.ui.viewport, w.ui.shown, w.ui.show_pending);
                    let native = self.sh.sys.in_move_size();
                    if native {
                        if !s.native_seen {
                            self.sh.trace("drag: native move loop running");
                        }
                        s.native_seen = true;
                    } else if down && shown && hwnd != 0 {
                        // OS の移動ループが動いていなければ、こちらでカーソルに付ける。
                        // 表示された最初の 1 フレームから、毎回の進行で置き直す。
                        // 隠れているウィンドウは動かさない (表示するときにカーソルの位置へ置く:
                        // `Ctl::reveal_if_hidden`)。ハンドルは作った直後に分かる
                        // (`Core::note_frame`) ので、フォーカスを待たない
                        let (x, y) = tabdrag::follow_target(cursor, s.grab);
                        self.sh.sys.set_window_pos(hwnd, x, y);
                    }
                    // OS の移動ループ (滑らか) を始める。ハンドルが分かって表示されたらすぐ、
                    // 直接投函する (フォーカスも egui の命令の往復も待たない)。始まらなければ
                    // 50ms おきにやり直す (毎回、直接の投函。egui の `StartDrag` は、フレームの出力の段階で
                    // winit が投函するので、同じフレームの中の取り消し (`WM_CANCELMODE`) より後になりうる。
                    // 直接の投函はフォーカスを要さないので、`StartDrag` へ切り替える利点も無い)
                    if USE_NATIVE_MOVE_LOOP
                        && down
                        && !show_pending
                        && !gliding
                        && !native
                        && hwnd != 0
                        && shown
                        && s.native_attempts < 6
                        && now - s.last_attempt > 0.05
                    {
                        s.native_attempts += 1;
                        s.last_attempt = now;
                        self.sh.sys.start_move_loop(hwnd);
                        self.sh.trace(&format!("drag: start_move_loop #{}", s.native_attempts));
                    }
                    ctx.request_repaint_of(vp);
                }
            }
            tabdrag::Phase::Inserted { target } => {
                let geom = self
                    .window(target)
                    .filter(|w| !w.ui.closing)
                    .and_then(|w| w.ui.geom.clone());
                // Esc: ドラッグを取り消して、始めた場所へ戻す (並べ替えも切り離しもしない)
                let esc_event = std::mem::take(&mut self.sh.esc_seen);
                if esc_event || (down && self.sh.sys.escape_down()) {
                    os_cancelled = true;
                    if !esc_event {
                        self.sh.esc_consumed = true;
                    }
                    self.sh.trace("drag: cancelled by Esc while inserted");
                }
                match geom {
                    None => keep = false,
                    Some(_) if os_cancelled => {}
                    Some(g) => {
                        // 元のウィンドウの列なら `STRIP_MARGIN`、別のウィンドウの列なら `KEEP_MARGIN` だけ
                        // 外へ出たら、もう一度切り離す
                        let own = s.origin.as_ref().is_some_and(|o| o.win == target);
                        let margin = if own { tabdrag::STRIP_MARGIN } else { tabdrag::KEEP_MARGIN } * g.ppp;
                        if down && !tabdrag::near_strip(cursor, g.bar, margin) {
                            // タブの列から離れた: もう一度切り離す (Chrome と同じ)
                            self.tear_off_again(target, &mut s);
                        } else if down {
                            if self.sh.tear_wait.take().is_some() {
                                self.sh.trace("pending tear-off: cancelled (cursor is back in the tab bar)");
                            }
                            let members = s.members();
                            let strip = self.strip_range(target, &g);
                            let idx = insert_index_for(cursor.x, &s, &members, &g, true, strip);
                            self.move_group(&members, target, idx, s.doc);
                        }
                        let waiting = self.sh.tear_wait.is_some();
                        let d = std::time::Duration::from_millis(20);
                        // 切り離しを待つ間は、毎フレームすぐ再描画させず、短い間隔で見る
                        if waiting {
                            ctx.request_repaint_after_for(d, egui::ViewportId::ROOT);
                        } else {
                            ctx.request_repaint_of(egui::ViewportId::ROOT);
                        }
                        if let Some(w) = self.window(target) {
                            if waiting {
                                ctx.request_repaint_after_for(d, w.ui.viewport);
                            } else {
                                ctx.request_repaint_of(w.ui.viewport);
                            }
                        }
                    }
                }
            }
        }
        if !down || os_cancelled {
            // 切り離しを待たせたまま離された: 普通の新しいウィンドウとして開く
            // (開いたら、結合先を選択して前面へ出す後始末は要らない: 新しいウィンドウが前面)
            // (Esc で取り消したときは開かない: 始めた場所へ戻す)
            let waiting = !os_cancelled
                && matches!(s.phase, tabdrag::Phase::Inserted { target }
                    if self.sh.tear_wait == Some((target, s.doc)));
            if os_cancelled && self.sh.tear_wait.take().is_some() {
                self.sh.trace("pending tear-off: cancelled by Esc");
            }
            let opened = waiting && {
                self.sh.tear_wait = None;
                let target = match s.phase {
                    tabdrag::Phase::Inserted { target } => target,
                    _ => 0,
                };
                // 列から離れたかは、運んでいる間と同じ余白で見る
                let own = s.origin.as_ref().is_some_and(|o| o.win == target);
                let margin = if own { tabdrag::STRIP_MARGIN } else { tabdrag::KEEP_MARGIN };
                self.queue_open_released(target, s.doc, margin, Some(s.tab_grab))
            };
            if !opened {
                if !(os_cancelled && self.return_to_origin(&s, ctx)) {
                    self.finish_drag(&s, ctx);
                }
            }
            keep = false;
        }
        if keep {
            self.sh.drag = Some(s);
        } else {
            self.sh.esc_seen = false;
            self.sh.body_hover = None;
        }
    }

    /// 運んでいるタブを、ほかのウィンドウの本文の上でほぼ止めていれば、約 0.45 秒でそのウィンドウを
    /// 運んでいるウィンドウのすぐ後ろへ出す (アクティブにはしない)。前に出せば、隠れていた
    /// タブの列が見えるので、そこへ入れられる。出すのは、カーソルの真下に実際に見えている
    /// (`Sys::window_at` が同じハンドルを返す) ウィンドウだけ (関係のないウィンドウを出さない)
    fn body_hover_step(
        &mut self,
        cursor: egui::Pos2,
        carried: WindowId,
        cands: &[tabdrag::Cand],
        stack: &[isize],
        now: f64,
    ) {
        let carried_hwnd = self.window(carried).map_or(0, |w| w.ui.hwnd);
        if carried_hwnd == 0 {
            // 運んでいるウィンドウのハンドルが分からないと、そのすぐ後ろへ出せない
            // (フォーカスのあるウィンドウで代用すると、別のウィンドウを基準にしてしまう): 分かるまで待つ
            self.sh.body_hover = None;
            return;
        }
        let target = tabdrag::topmost_body_hit(cursor, cands, stack).filter(|t| {
            let h = self.window(*t).map_or(0, |w| w.ui.hwnd);
            h != 0 && self.sh.sys.window_at(cursor, carried_hwnd) == h
        });
        let Some(target) = target else {
            self.sh.body_hover = None;
            return;
        };
        let ppp = self
            .window(target)
            .and_then(|w| w.ui.geom.as_ref())
            .map_or(1.0, |g| g.ppp);
        let tol = tabdrag::BODY_HOVER_TOLERANCE * ppp;
        match &mut self.sh.body_hover {
            Some(h) if h.win == target => {
                if h.raised {
                    return;
                }
                if (cursor - h.at).length() > tol {
                    h.at = cursor;
                    h.since = now;
                } else if now - h.since >= tabdrag::BODY_HOVER_SECS {
                    h.raised = true;
                    let hwnd = self.window(target).map_or(0, |w| w.ui.hwnd);
                    self.sh.sys.raise_behind(hwnd, carried_hwnd);
                    self.sh.trace(&format!("drag: raised window {target} behind the carried window"));
                }
            }
            _ => {
                self.sh.body_hover = Some(BodyHover {
                    win: target,
                    at: cursor,
                    since: now,
                    raised: false,
                });
            }
        }
        // 止めている間も時間を計れるよう、間を置いて見直す
        self.sh
            .ctx
            .request_repaint_after_for(std::time::Duration::from_millis(50), egui::ViewportId::ROOT);
    }

    /// カーソルの真上を実際に覆っているウィンドウ (運んでいるウィンドウを除く、Z オーダーで
    /// 最も手前) が、結合先 `target` ではなく、別のアプリのウィンドウなどか。
    /// そうなら、`target` のタブの列は隠れているので、結合しない
    fn bar_covered_by_other(&self, cursor: egui::Pos2, carried: WindowId, target: WindowId) -> bool {
        let mut carried_hwnd = self.window(carried).map_or(0, |w| w.ui.hwnd);
        if carried_hwnd == 0 {
            carried_hwnd = self.sh.sys.focused_hwnd();
        }
        let top = self.sh.sys.window_at(cursor, carried_hwnd);
        let target_hwnd = self.window(target).map_or(0, |w| w.ui.hwnd);
        tabdrag::covered_by_other(top, target_hwnd)
    }

    /// `Inserted` のウィンドウ `target` から、もう一度切り離す。成功したら `s` を新しい
    /// `Carrying` に置き換える (失敗したら、そのまま `Inserted` を続ける)
    fn tear_off_again(&mut self, target: WindowId, s: &mut tabdrag::DragSession) {
        // `tear_off` は新しい状態を `sh.drag` に書くので、取り出して `s` へ移す
        match self.tear_off(target, s.doc, false, Some(s.tab_grab)) {
            TearOutcome::Done => {
                if let Some(mut new) = self.sh.drag.take() {
                    // 戻す先は、ドラッグを始めた最初の場所のまま
                    new.origin = s.origin.take().or(new.origin);
                    new.tab_grab = s.tab_grab;
                    *s = new;
                }
            }
            // 使えるウィンドウがまだ無い: タブは結合先に入れたまま、使えるようになるまで待つ
            TearOutcome::Wait => self.note_tear_wait(target, s.doc),
            TearOutcome::No => {}
        }
    }

    /// OS の移動ループの開始要求 (`start_move_loop`) を投函したが、まだ処理されていない
    /// (`in_move_size` が偽のまま = ループを観測していない) 可能性があるとき、同じウィンドウへ
    /// 取り消し (`WM_CANCELMODE`) を投函する。同じスレッドのメッセージキューは投函順に処理される
    /// ので、開始 → 取り消しの順に届き、開始されたループは直ちに終わる (取り消さないと、ドラッグを
    /// 終えた後で、OS の移動だけが始まってしまう)。ループが動いていて観測済みなら、呼び出し側が
    /// 取り消す。ループが観測済みで終わっている (`native_seen`) ときは、開始要求は残っていない。
    /// 取り消しを重ねて投函しても害はない (ループの外では何も起きない)
    fn cancel_pending_start(&self, s: &tabdrag::DragSession, win: WindowId) {
        if s.native_attempts == 0 || s.native_seen || self.sh.sys.in_move_size() {
            return;
        }
        if let Some(w) = self.window(win).filter(|w| w.ui.hwnd != 0) {
            self.sh.sys.cancel_move_loop(w.ui.hwnd);
        }
    }

    /// `return_to_origin` の、ウィンドウごと運んでいたときの版。運んでいるのが元のウィンドウなら、
    /// 元の位置・大きさへ戻す。別のウィンドウへ入れた (元のウィンドウは空になって預かっている)
    /// なら、預かっているそのウィンドウへタブを全部戻して、元の位置・大きさ・並びで表示し直す
    fn return_whole_window(&mut self, s: &tabdrag::DragSession, o: &tabdrag::Origin, ctx: &egui::Context) -> bool {
        if let tabdrag::Phase::Carrying { win } = s.phase {
            if win == o.win {
                // 選択を、ドラッグを始める前のタブへ戻す
                if let Some(w) = self.window_mut(win) {
                    if let Some(i) = o.active.and_then(|a| w.tabs.iter().position(|d| *d == a)) {
                        w.ui.active = i;
                    }
                }
                if o.rect.is_none() && !o.maximized {
                    return false;
                }
                self.stop_move_loop(s, win);
                self.end_carry_to(win, o.rect, o.maximized);
                self.sh.trace(&format!("drag: cancelled, window {win} goes back to the start"));
                ctx.request_repaint_of(egui::ViewportId::ROOT);
                return true;
            }
        }
        // 運んでいる間に元のウィンドウへタブが増えた (読み込みが終わったなど) ので、元のウィンドウは
        // 預からずに残っている: 運んだタブをそこへ戻し (元の並びで先頭に)、後から増えたタブは残す
        let live_origin = self.sh.parked != Some(o.win)
            && self.window(o.win).is_some_and(|w| {
                !w.ui.spare && !w.ui.closing && !w.tabs.is_empty() && w.ui.reshow.is_none() && w.ui.modals.is_empty()
            });
        if live_origin {
            let members: Vec<u64> = o.order.iter().copied().filter(|d| self.docs.contains_key(d)).collect();
            if members.is_empty() {
                return false;
            }
            let lead = o.active.filter(|a| members.contains(a)).unwrap_or(members[0]);
            if let tabdrag::Phase::Carrying { win } = s.phase {
                self.stop_move_loop(s, win);
            }
            if !self.move_group(&members, o.win, 0, lead) {
                return false;
            }
            if let Some(w) = self.window_mut(o.win) {
                let extra: Vec<u64> = w.tabs.iter().copied().filter(|d| !members.contains(d)).collect();
                w.tabs = members.iter().copied().chain(extra).collect();
                w.ui.tab_sel = if s.members().len() > 1 { members.clone() } else { Vec::new() };
                if let Some(i) = w.tabs.iter().position(|d| *d == lead) {
                    w.ui.active = i;
                }
            }
            if let tabdrag::Phase::Carrying { win } = s.phase {
                if win != o.win {
                    self.park_carried(win, ctx);
                }
            }
            // 元の位置・大きさへ (移動ループが終わってから: `serve_chrome_restore`)
            self.end_carry_to(o.win, o.rect, o.maximized);
            if let Some(w) = self.window(o.win) {
                let (vp, hwnd) = (w.ui.viewport, w.ui.hwnd);
                raise_window(&*self.sh.sys, ctx, vp, hwnd);
            }
            self.sh.trace(&format!("drag: cancelled, tabs go back to window {} (kept open)", o.win));
            ctx.request_repaint_of(egui::ViewportId::ROOT);
            return true;
        }
        // 元のウィンドウは、空になって預かっている間だけ使い直せる
        let kept = self.sh.parked == Some(o.win)
            && self
                .window(o.win)
                .is_some_and(|w| w.ui.spare && w.tabs.is_empty() && !w.ui.closing && w.ui.hwnd != 0);
        let members: Vec<u64> = o.order.iter().copied().filter(|d| self.docs.contains_key(d)).collect();
        if !kept || members.is_empty() {
            return false;
        }
        // 預かっているウィンドウは、まだ移動ループの取り消しを待っていることがある。
        // 運んでいる途中 (別のウィンドウ) なら、そのループも先に終える
        if let tabdrag::Phase::Carrying { win } = s.phase {
            self.stop_move_loop(s, win);
        }
        let lead = o.active.filter(|a| members.contains(a)).unwrap_or(members[0]);
        if !self.move_group(&members, o.win, 0, lead) {
            return false;
        }
        if let Some(w) = self.window_mut(o.win) {
            w.ui.tab_sel = if s.members().len() > 1 { members.clone() } else { Vec::new() };
            if let Some(i) = w.tabs.iter().position(|d| *d == lead) {
                w.ui.active = i;
            }
        }
        // もう預かりではない (使い回し・片付けの対象から外す)。タブを持つ普通のウィンドウとして
        // 数える (終了の判定・保存の確認・自動退避の対象) が、出し直すまでは隠れたまま
        self.sh.parked = None;
        let now = self.sh.clock();
        if let Some(w) = self.window_mut(o.win) {
            w.ui.spare = false;
            w.ui.reshow = Some(Reshow {
                to: o.rect,
                maximize: o.maximized,
                since: now,
                last_cancel: now,
            });
        }
        // 運んでいたウィンドウ (別のウィンドウへ入れた後にもう一度切り離した) は空になったので預かる
        if let tabdrag::Phase::Carrying { win } = s.phase {
            if win != o.win {
                self.park_carried(win, ctx);
            }
        }
        // 外枠を元の位置・大きさへ置いてから表示する (OS の移動ループが続いていれば、終わってから)
        self.serve_reshow();
        self.sh.trace(&format!("drag: cancelled, window {} comes back with its tabs", o.win));
        ctx.request_repaint_of(egui::ViewportId::ROOT);
        true
    }

    /// Esc (または OS の取り消し) でドラッグを取り消した: 文書を始めた場所へ戻す。
    /// - タブを切り離していた: 元のウィンドウの、始めたときの位置へ入れ直し、選択を始めたときの
    ///   タブへ戻して、元のウィンドウを前面へ。空になった運搬用のウィンドウは預かる
    /// - ウィンドウごと運んでいた: そのウィンドウを元の位置・大きさへ戻す (`return_whole_window`)
    ///
    /// 戻せない (元のウィンドウが無い・閉じる途中・確認の画面が出ているなど) ときは false
    /// (呼び出し側が、従来の終わり方 (`finish_drag`) をする)
    fn return_to_origin(&mut self, s: &tabdrag::DragSession, ctx: &egui::Context) -> bool {
        let Some(o) = s.origin.clone() else {
            return false;
        };
        if o.whole {
            return self.return_whole_window(s, &o, ctx);
        }
        let live = self
            .window(o.win)
            .is_some_and(|w| !w.ui.spare && !w.ui.closing && w.ui.modals.is_empty());
        if !live {
            return false;
        }
        let members = s.members();
        let cur: Vec<u64> = self
            .window(o.win)
            .map(|w| w.tabs.iter().copied().filter(|d| !members.contains(d)).collect())
            .unwrap_or_default();
        if let tabdrag::Phase::Carrying { win } = s.phase {
            self.stop_move_loop(s, win);
        }
        if members.len() > 1 {
            // まとめて運んでいたタブを、それぞれ始めたときの位置へ (離れて並んでいたタブも元どおり)
            let mut order = cur;
            let mut sorted = members.clone();
            sorted.sort_by_key(|d| o.order.iter().position(|x| x == d).unwrap_or(usize::MAX));
            for d in &sorted {
                let i = tabdrag::restore_index(&o.order, *d, &order);
                order.insert(i, *d);
            }
            // いったん元のウィンドウへまとめて入れ、並びを始めたときのとおりにする
            if !self.move_group(&members, o.win, 0, s.doc) {
                return false;
            }
            if let Some(w) = self.window_mut(o.win) {
                let present: Vec<u64> = order.iter().copied().filter(|d| w.tabs.contains(d)).collect();
                let extra: Vec<u64> = w.tabs.iter().copied().filter(|d| !present.contains(d)).collect();
                w.tabs = present.into_iter().chain(extra).collect();
                w.ui.tab_sel = members.clone();
            }
        } else {
            let idx = tabdrag::restore_index(&o.order, s.doc, &cur);
            if !self.move_doc(s.doc, o.win, idx) {
                return false;
            }
        }
        if let tabdrag::Phase::Carrying { win } = s.phase {
            if win != o.win {
                self.park_carried(win, ctx);
            }
        }
        if let Some(w) = self.window_mut(o.win) {
            if let Some(i) = o.active.and_then(|a| w.tabs.iter().position(|&t| t == a)) {
                w.ui.active = i;
            }
            // 複数選択も、始める前のものへ (運んだタブを含まない選択でも)
            let sel: Vec<u64> = o.sel.iter().copied().filter(|d| w.tabs.contains(d)).collect();
            if sel.len() > 1 {
                w.ui.tab_sel = sel;
            }
            w.ui.focus_editor = true;
            let (vp, hwnd) = (w.ui.viewport, w.ui.hwnd);
            raise_window(&*self.sh.sys, ctx, vp, hwnd);
            ctx.request_repaint_of(vp);
        }
        self.sh.trace(&format!("drag: cancelled, doc {} goes back to window {}", s.doc, o.win));
        ctx.request_repaint_of(egui::ViewportId::ROOT);
        true
    }

    /// 運んでいるウィンドウ `win` の OS の移動ループを終わらせる (動いていれば取り消し、
    /// 開始要求がまだ処理されていなければ、それも取り消す)
    fn stop_move_loop(&self, s: &tabdrag::DragSession, win: WindowId) {
        if self.sh.sys.in_move_size() {
            if let Some(w) = self.window(win).filter(|w| w.ui.hwnd != 0) {
                self.sh.sys.cancel_move_loop(w.ui.hwnd);
            }
        } else {
            self.cancel_pending_start(s, win);
        }
    }

    /// ボタンが離された。`Inserted` なら、文書を入れたウィンドウで選択して前面へ出す。
    /// OS の移動ループがまだ残っていたら終わらせる
    fn finish_drag(&mut self, s: &tabdrag::DragSession, ctx: &egui::Context) {
        match s.phase {
            tabdrag::Phase::Inserted { target } => {
                if let Some(w) = self.window_mut(target) {
                    if let Some(i) = w.tabs.iter().position(|&t| t == s.doc) {
                        w.ui.active = i;
                        w.ui.focus_editor = true;
                    }
                    let (vp, hwnd) = (w.ui.viewport, w.ui.hwnd);
                    raise_window(&*self.sh.sys, ctx, vp, hwnd);
                    ctx.request_repaint_of(vp);
                }
            }
            tabdrag::Phase::Carrying { win } => {
                if self.sh.sys.in_move_size() {
                    if let Some(w) = self.window(win).filter(|w| w.ui.hwnd != 0) {
                        self.sh.sys.cancel_move_loop(w.ui.hwnd);
                    }
                } else {
                    self.cancel_pending_start(s, win);
                }
                // 何もない場所で放した: 隠していたタイトル行とメニューを、タブの列をその場に残して戻す
                self.end_carry(win);
            }
        }
        ctx.request_repaint_of(egui::ViewportId::ROOT);
    }

    /// 全体の終了を始める。未保存の文書があるウィンドウだけを、順に確認する
    fn start_exit_all(&mut self, ctx: &egui::Context) {
        if self.sh.exit.is_some() {
            return;
        }
        // 運んでいる途中の終了: 終了を取り消されても、ウィンドウが隠れたまま残らないようにする
        if let Some(s) = self.sh.drag.clone() {
            if let tabdrag::Phase::Carrying { win } = s.phase {
                self.cancel_pending_start(&s, win);
                self.end_carry(win);
            }
        }
        self.sh.drag = None;
        self.sh.esc_seen = false;
        self.sh.tear_wait = None;
        self.sh.pending_open = None;
        self.discard_spare();
        let queue: VecDeque<WindowId> = self
            .windows
            .iter()
            .filter(|w| {
                !w.ui.closing
                    && w.tabs
                        .iter()
                        .any(|d| self.docs.get(d).is_some_and(|d| d.has_unsaved()))
            })
            .map(|w| w.ui.id)
            .collect();
        for w in &mut self.windows {
            w.ui.exit_ok = false;
            w.ui.in_exit_all = false;
        }
        self.sh.exit = Some(ExitAll {
            queue,
            asking: None,
            approved: HashMap::new(),
        });
        self.drive_exit(ctx);
    }

    /// 「すべて終了」を 1 歩進める。確認の答えを待っている間は何もしない。
    /// 全部のウィンドウが「閉じてよい」と答えたらすべて閉じ、途中で 1 つでも
    /// キャンセルされたら (確認の画面が答えなしで消えたら) 何も閉じずにやめる
    fn drive_exit(&mut self, ctx: &egui::Context) {
        loop {
            let Some(ex) = &mut self.sh.exit else {
                return;
            };
            if let Some(a) = ex.asking {
                match self.windows.iter().find(|w| w.ui.id == a && !w.ui.closing) {
                    Some(w) if w.ui.exit_ok => {
                        ex.asking = None;
                    }
                    Some(w) if w.ui.modals.is_empty() => {
                        // 答えを待つ確認が消えたのに、閉じてよいとは言われていない: キャンセル
                        self.sh.exit = None;
                        for w in &mut self.windows {
                            w.ui.exit_ok = false;
                            w.ui.in_exit_all = false;
                        }
                        return;
                    }
                    Some(_) => return, // 答えを待つ
                    None => ex.asking = None, // ウィンドウが無くなった
                }
            }
            let Some(next) = ex.queue.pop_front() else {
                // 全員そろった。閉じる直前に、すべてのウィンドウを調べ直す: 確認の間に編集された
                // 文書や、答えた後に編集し直した文書 (答え済みの世代と違う) があれば、改めて確認する
                let docs = &self.docs;
                let again: Vec<WindowId> = self
                    .windows
                    .iter()
                    .filter(|w| {
                        !w.ui.closing
                            && w.tabs.iter().any(|d| {
                                docs.get(d).is_some_and(|d| {
                                    d.has_unsaved() && ex.approved.get(&d.id) != Some(&d.generation)
                                })
                            })
                    })
                    .map(|w| w.ui.id)
                    .collect();
                if !again.is_empty() {
                    ex.queue.extend(again);
                    continue;
                }
                // 本当に全員そろった: すべて閉じる
                self.sh.exit = None;
                for w in &mut self.windows {
                    w.ui.allow_exit = true;
                    // 移動ループが終わるのを待っているウィンドウは、`dying` が閉じる
                    w.ui.closing = !self.sh.dying.iter().any(|d| d.win == w.ui.id);
                }
                ctx.request_repaint_of(egui::ViewportId::ROOT);
                return;
            };
            // 答え済みの世代のままの文書は、もう聞かない (確認の間に保存された文書も)
            let dirty = self.window(next).is_some_and(|w| {
                w.tabs.iter().any(|d| {
                    self.docs.get(d).is_some_and(|d| {
                        d.has_unsaved()
                            && self
                                .sh
                                .exit
                                .as_ref()
                                .is_some_and(|ex| ex.approved.get(&d.id) != Some(&d.generation))
                    })
                })
            });
            let Some(w) = self.window_mut(next) else {
                continue;
            };
            if !dirty {
                w.ui.exit_ok = true; // 確認の間に保存された
                continue;
            }
            w.ui.in_exit_all = true;
            w.ui.exit_ok = false;
            if !w.ui.modals.iter().any(|m| matches!(m, Modal::ConfirmExit)) {
                w.ui.modals.push_back(Modal::ConfirmExit);
            }
            let (vp, hwnd) = (w.ui.viewport, w.ui.hwnd);
            if let Some(ex) = &mut self.sh.exit {
                ex.asking = Some(next);
            }
            raise_window(&*self.sh.sys, ctx, vp, hwnd);
            ctx.request_repaint_of(vp);
            return;
        }
    }

    /// 実行中の読み込みの、いまの持ち主のウィンドウの viewport。読み込みのスレッドは、
    /// 頼んだウィンドウではなく ROOT を起こす (読み込みの途中でタブがウィンドウの間を動いても、
    /// 完了を伝え損なわないため)。ホストが、ここで返したウィンドウを起こして取り込ませる
    fn load_owner_viewports(&self) -> Vec<egui::ViewportId> {
        let mut v: Vec<egui::ViewportId> = Vec::new();
        for l in &self.sh.loads {
            if let Some(w) = self.window(l.window) {
                if !v.contains(&w.ui.viewport) {
                    v.push(w.ui.viewport);
                }
            }
        }
        v
    }

    /// `viewport` を描くウィンドウ
    fn window_of_viewport(&self, viewport: egui::ViewportId) -> Option<WindowId> {
        self.windows
            .iter()
            .find(|w| w.ui.viewport == viewport)
            .map(|w| w.ui.id)
    }

    /// ウィンドウ `id` に対する操作 (`Ctl`) を、`f` で実行する。ウィンドウが無ければ `None`。
    ///
    /// `f` の間、そのウィンドウは `windows` から取り出されている (代わりに空の仮の状態が入る)。
    /// そのため `f` の中では、ウィンドウを増やしたり減らしたりしない
    /// (閉じるときは `WinUi::closing` を立て、ホストが取り除く)
    fn with_window<R>(&mut self, id: WindowId, f: impl FnOnce(&mut Ctl<'_>) -> R) -> Option<R> {
        let idx = self.windows.iter().position(|w| w.ui.id == id)?;
        self.sh.live_windows = self
            .windows
            .iter()
            .filter(|w| !w.ui.closing && !w.tabs.is_empty())
            .count();
        let mut me = std::mem::replace(&mut self.windows[idx], WindowState::new(id));
        let r = {
            let mut ctl = Ctl {
                sh: &mut self.sh,
                docs: Tabs {
                    map: &mut self.docs,
                    order: &mut me.tabs,
                },
                w: &mut me.ui,
            };
            f(&mut ctl)
        };
        self.windows[idx] = me;
        Some(r)
    }

    /// 利用者に見える本物のエディタのウィンドウが 1 つでもあるか。
    /// 予備・タブの無いウィンドウ・閉じる途中・退役待ち (`dying`) は数えない。
    /// ハンドルが分からない (0) ウィンドウは、いつまでも見える扱いにする (見えないと判定して
    /// 捨てると、保存していない内容を失うおそれがあるため)。ハンドルが分かっていれば
    /// `IsWindowVisible` (最小化中も見える扱い)。作ってから `WATCHDOG_REVEAL_SECS` の間は、
    /// 隠して作ったウィンドウ (表示の途中かもしれない) も見える扱い
    fn has_visible_real_window(&self, now: f64) -> bool {
        self.windows.iter().any(|w| {
            let u = &w.ui;
            if u.spare || w.tabs.is_empty() || u.closing || self.sh.dying.iter().any(|d| d.win == u.id) {
                return false;
            }
            if u.hwnd == 0 {
                return true;
            }
            let young = now - u.created < WATCHDOG_REVEAL_SECS;
            young || self.sh.sys.is_visible(u.hwnd)
        })
    }

    /// ホストの見張り (毎回のホストの更新で呼ぶ): 見えるエディタのウィンドウが無い状態が
    /// `WATCHDOG_SECS` 続いたら、アプリを終える (見えないプロセスが残るのを防ぐ最後の安全網)。
    /// ドラッグ・「すべて終了」・確認の画面・ウィンドウの作成待ち・読み込み中は数えない。
    /// 保存していない内容 (予備を除く、どのウィンドウのどの文書でも) がある間も数えない
    /// (見えなくても、内容を失わないよう終えない)。
    /// 起動直後は、最初の本物のウィンドウが見えるまで、または起動から `WATCHDOG_STARTUP_SECS` 待つ。
    /// 終了する (予備・隠れたウィンドウを捨てて ROOT へ `Close` を一度送った) なら true
    fn watchdog_tick(&mut self, ctx: &egui::Context) -> bool {
        let now = self.sh.clock();
        let real = self.has_visible_real_window(now);
        if real {
            self.sh.wd_seen_real = true;
        }
        let busy = self.sh.drag.is_some()
            || self.sh.pending_open.is_some()
            || self.sh.exit.is_some()
            || !self.sh.requests.is_empty()
            || !self.sh.loads.is_empty()
            || self
                .windows
                .iter()
                .any(|w| w.ui.in_exit_all || !w.ui.modals.is_empty() || w.ui.reshow.is_some());
        // 未保存の文書があるあいだは終えない (理由: 保存していない内容を失わないため)
        let unsaved = self
            .windows
            .iter()
            .filter(|w| !w.ui.spare)
            .any(|w| w.tabs.iter().any(|id| self.docs.get(id).is_some_and(|d| d.has_unsaved())));
        let started = self.sh.wd_seen_real || now >= WATCHDOG_STARTUP_SECS;
        if real || busy || unsaved || !started {
            self.sh.wd_none_since = None;
            return false;
        }
        let since = *self.sh.wd_none_since.get_or_insert(now);
        if now - since < WATCHDOG_SECS {
            return false;
        }
        self.sh.trace("watchdog: no visible editor window, closing the app");
        for w in &mut self.windows {
            w.ui.closing = true;
        }
        self.sh.spare = None;
        self.sh.parked = None;
        self.reap_closed(ctx);
        if !self.sh.root_close_sent {
            self.sh.root_close_sent = true;
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
        ctx.request_repaint();
        true
    }

    /// 保存していない編集の自動退避 (ホストの更新ごとに呼ぶ)。
    ///
    /// 変更の世代が最後に変わってから `recovery::IDLE_SECS` たった文書を書く (打っている間は
    /// 書かない。打ち続けても `recovery::MAX_DELAY_SECS` を超えたら書く)。保存した・元に戻した・
    /// 閉じた (保存しないで閉じたも含む) 文書の退避分は消す。どの閉じ方・保存の仕方でも漏れないよう、
    /// 個別の操作ではなく、文書の今の状態と、書いた記録の違いで決める。
    /// 書くのは書き込みのスレッドで、ここでは本文を複製して渡すだけ
    fn recovery_tick(&mut self) {
        let Some(sess) = self.sh.recovery.as_ref() else {
            return;
        };
        let now = self.sh.clock();
        let docs = &self.docs;
        let track = &mut self.sh.rec_docs;
        // 済んだ書き込みの結果。書けなかった世代は、時間を置いて書き直す
        for (id, gen, ok) in sess.poll_results() {
            if let Some(t) = track.get_mut(&id) {
                if t.in_flight == Some(gen) {
                    t.in_flight = None;
                    // 書いた後に消すよう頼んだ (退避の対象から外れた) 文書は、書けても記録しない
                    if !t.has_file {
                        continue;
                    }
                    if ok {
                        t.written_gen = Some(gen);
                        t.retry_at = None;
                    } else {
                        t.retry_at = Some(now + RECOVERY_RETRY_SECS);
                    }
                }
            }
        }
        // 無くなった (閉じた) 文書
        track.retain(|id, t| {
            if docs.contains_key(id) {
                return true;
            }
            if t.has_file {
                sess.remove_doc(*id);
            }
            // 復元した文書を閉じた (保存しないで閉じたも含む): まだ移せていない元も片付ける
            if let Some((old, _)) = t.migrate.take() {
                sess.retire_origin(old);
            }
            false
        });
        for (id, d) in docs {
            let t = track.entry(*id).or_insert(RecTrack {
                seen_gen: d.generation,
                changed_at: now,
                ..RecTrack::default()
            });
            if t.seen_gen != d.generation {
                t.seen_gen = d.generation;
                t.changed_at = now;
            }
            if !recoverable(d) {
                if t.has_file {
                    sess.remove_doc(*id);
                }
                // 復元した文書を保存した: まだ移せていない元も片付ける (大きすぎて退避を
                // やめただけなら、元は残す: 落ちたときに、古くても取り戻せるように)
                if !d.has_unsaved() {
                    if let Some((old, _)) = t.migrate.take() {
                        sess.retire_origin(old);
                    }
                }
                // 消す仕事は、書いている途中の仕事の後に並ぶ。書いている途中 (`in_flight`) は
                // 覚えておき、その結果が届くまで次を渡さない (文書ごとに 1 件まで)
                *t = RecTrack {
                    seen_gen: t.seen_gen,
                    changed_at: t.changed_at,
                    in_flight: t.in_flight,
                    migrate: t.migrate.take(),
                    ..RecTrack::default()
                };
                continue;
            }
            if t.written_gen == Some(d.generation) {
                t.pending_since = None;
                continue;
            }
            // 退避していない変更が始まった時刻は、書いている途中でも記録する (待った分も上限に数える)
            if t.in_flight != Some(d.generation) {
                t.pending_since.get_or_insert(t.changed_at);
            }
            if t.in_flight.is_some() || t.retry_at.is_some_and(|r| now < r) {
                continue;
            }
            let since = t.pending_since.unwrap_or(t.changed_at);
            if now - t.changed_at >= recovery::IDLE_SECS || now - since >= recovery::MAX_DELAY_SECS {
                let rec = d.recovery_record();
                match &t.migrate {
                    Some((old, key)) => sess.write_restored(
                        recovery::Record {
                            restored_from: Some(key.clone()),
                            ..rec
                        },
                        d.generation,
                        old.clone(),
                    ),
                    None => sess.write_doc(rec, d.generation),
                }
                t.in_flight = Some(d.generation);
                t.has_file = true;
                t.retry_at = None;
                t.pending_since = None;
            }
        }
        // ウィンドウとタブの並び (退避した文書だけ)
        let groups: Vec<Vec<u64>> = self
            .windows
            .iter()
            .map(|w| {
                w.tabs
                    .iter()
                    .copied()
                    .filter(|id| track.get(id).is_some_and(|t| t.has_file))
                    .collect::<Vec<u64>>()
            })
            .filter(|g| !g.is_empty())
            .collect();
        if groups != self.sh.rec_layout {
            sess.write_layout(groups.clone());
            self.sh.rec_layout = groups;
        }
    }

    /// 起動時に別のスレッドで探した、復元できる文書の一覧を受け取る (ホストの更新ごとに呼ぶ)。
    /// あれば、本物のウィンドウに復元の一覧を出す
    fn poll_recovery_offer(&mut self) {
        let Some(rx) = &self.sh.offer_rx else {
            return;
        };
        let (claimed, unresolved) = match rx.try_recv() {
            Ok(c) => c,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => (Vec::new(), Vec::new()),
        };
        self.sh.offer_rx = None;
        // 移し終えたのに片付けられなかった元を、自分のフォルダに記録してもらう
        // (一覧の文書を復元して移す仕事より先に並ぶ)
        if let Some(s) = &self.sh.recovery {
            s.supersede(unresolved);
        }
        if claimed.is_empty() {
            return;
        }
        let target = self
            .sh
            .last_focused
            .filter(|id| self.window(*id).is_some_and(|w| !w.ui.spare && !w.ui.closing))
            .or_else(|| {
                self.windows
                    .iter()
                    .find(|w| !w.ui.spare && !w.ui.closing && !w.tabs.is_empty())
                    .map(|w| w.ui.id)
            });
        let Some(target) = target else {
            // 出す先が無い: 握りを放す (次の起動でまた出す)
            for c in claimed {
                self.close_claimed(c);
            }
            return;
        };
        self.sh.recovery_offer = Some(RecoveryOffer {
            sessions: claimed,
            confirm_discard_all: false,
        });
        self.with_window(target, |c| c.push_modal(Modal::Recovery));
        if let Some(w) = self.window(target) {
            self.sh.ctx.request_repaint_of(w.ui.viewport);
        }
    }

    /// 握った退避のフォルダを、書き込みのスレッドの仕事の後で片付ける
    fn close_claimed(&self, c: recovery::Claimed) {
        match &self.sh.recovery {
            Some(s) => s.close_claimed(c),
            None => c.close(),
        }
    }

    /// 普通に終わるとき (ウィンドウが無くなったとき) に、自動退避を終える。頼んだ書き込みを
    /// 済ませてから、自分の退避のフォルダを消す。保存していない文書が残ったまま終わる場合は消さない
    /// (次の起動で復元の一覧に出す)。復元の一覧に答えていない退避分は、握りを放すだけ
    fn end_recovery(&mut self) {
        // 閉じた文書の片付け (退避分を消す・復元した文書の元を片付ける) を、終える前に頼む
        self.recovery_tick();
        if let Some(offer) = self.sh.recovery_offer.take() {
            for c in offer.sessions {
                self.close_claimed(c);
            }
        }
        self.sh.offer_rx = None;
        if let Some(sess) = self.sh.recovery.take() {
            let keep = self.docs.values().any(recoverable);
            sess.finish(!keep);
        }
        self.sh.rec_docs.clear();
    }

    /// `closing` になったウィンドウを取り除く (そのタブの文書も、編集欄の状態ごと取り除く)
    fn reap_closed(&mut self, ctx: &egui::Context) {
        let mut i = 0;
        while i < self.windows.len() {
            if !self.windows[i].ui.closing {
                i += 1;
                continue;
            }
            let w = self.windows.remove(i);
            // ホストが宣言をやめて eframe が壊すまでの間に、黒い画面が見えないよう、先に隠す
            if !w.ui.spare && !w.ui.close_hidden && w.ui.hwnd != 0 {
                self.sh.sys.hide_closing_window(w.ui.hwnd);
            }
            for id in &w.tabs {
                forget_editor_state(ctx, editor_id(*id));
                self.docs.remove(id);
            }
            // そのウィンドウの頼みの読み込みの結果は、受け取る先が無いので捨てる
            self.sh.loads.retain(|l| l.window != w.ui.id);
        }
    }

    /// 閉じる途中 (`closing`) のウィンドウを、OS のウィンドウとして隠す。ホストの更新の中で、
    /// `closing` が立った直後 (eframe が壊すより前) に呼ぶ。隠れた予備・預かりのウィンドウは対象外
    fn hide_closing_windows(&mut self) {
        for w in &mut self.windows {
            if w.ui.closing && !w.ui.spare && !w.ui.close_hidden && w.ui.hwnd != 0 {
                w.ui.close_hidden = true;
                self.sh.sys.hide_closing_window(w.ui.hwnd);
            }
        }
    }

    /// 他のウィンドウで開いている文書を開こうとした要求を処理する
    /// (その文書を持つウィンドウで、そのタブを選択して前面に出す)
    fn serve_activate_requests(&mut self, ctx: &egui::Context) {
        for doc_id in std::mem::take(&mut self.sh.activate_requests) {
            for w in &mut self.windows {
                if let Some(i) = w.tabs.iter().position(|&t| t == doc_id) {
                    w.ui.active = i;
                    w.ui.focus_editor = true;
                    raise_window(&*self.sh.sys, ctx, w.ui.viewport, w.ui.hwnd);
                    ctx.request_repaint_of(w.ui.viewport);
                }
            }
        }
    }
}

/// 運んでいるタブ (`members`) を、ウィンドウ (位置の情報 `g`) のタブの列のどこへ入れるか (ほかのタブの
/// 間の位置)。`inserted` は、もうその列に入っている (いまの位置から動かす) か。
/// - 初めて入る: タブ 1 つでも複数でも、ほかのタブのうち中央がカーソルより左にあるものの数
/// `strip` は、タブの列の見えている範囲の左右の端 (画面の物理ピクセル)。
/// - 入った後: タブ 1 つなら、つかんだ位置のままカーソルに付けたタブ (列の中に収める) が隣のタブの
///   幅の 6 割まで重なったら入れ替わる (`tabdrag::overlap_reorder_index`)。複数なら初めて入るときと同じ
fn insert_index_for(
    cursor_x: f32,
    s: &tabdrag::DragSession,
    members: &[u64],
    g: &tabdrag::WinGeom,
    inserted: bool,
    strip: (f32, f32),
) -> usize {
    let others: Vec<(f32, f32)> = g
        .tabs
        .iter()
        .filter(|(id, _, _)| !members.contains(id))
        .map(|(_, a, b)| (*a, *b))
        .collect();
    let from = g.tabs.iter().position(|(id, _, _)| *id == s.doc);
    match from {
        Some(from) if inserted && members.len() <= 1 => {
            let (_, x0, x1) = g.tabs[from];
            let w = (x1 - x0).max(0.0);
            // 描くとき (`tab_bar`) と同じ: つかんだ位置はこのタブの幅に収め、左端はタブの列の見えている
            // 範囲 `strip` に収める
            let left = (cursor_x - (s.tab_grab * g.ppp).clamp(0.0, w)).clamp(strip.0, (strip.1 - w).max(strip.0));
            let slots: Vec<(f32, f32)> = g.tabs.iter().map(|(_, a, b)| (*a, *b)).collect();
            tabdrag::overlap_reorder_index(left, w, &slots, from)
        }
        _ => tabdrag::insertion_index(cursor_x, &others),
    }
}

/// タブがよけるときの、滑らせる秒数
const TAB_SLIDE_SECS: f32 = 0.12;

/// ポインタに付けて描く、まとめたタブ (`n` 個。つかんだタブはその `lk` 番目) の左端。`lead_left` は
/// つかんだタブの左端 (ポインタの位置から)。全体が列の見えている範囲 `vis` に収まるなら全体を収め、
/// 収まらない (まとめたタブが列より広い) なら、つかんだタブだけを収める
fn floating_block_left(lead_left: f32, lk: usize, n: usize, pitch: f32, tab_w: f32, vis: egui::Rect) -> f32 {
    let lead_off = lk as f32 * pitch;
    // 全体の幅 (最後のタブの右端まで。タブの後ろの間隔は入れない)
    let block_w = n.saturating_sub(1) as f32 * pitch + tab_w;
    if block_w <= vis.width() + 0.5 {
        (lead_left - lead_off).clamp(vis.left(), (vis.right() - block_w).max(vis.left()))
    } else {
        lead_left.clamp(vis.left(), (vis.right() - tab_w).max(vis.left())) - lead_off
    }
}

/// このウィンドウの層で、いま次に描かれる図形の番号
fn next_shape(ui: &egui::Ui) -> egui::layers::ShapeIdx {
    ui.ctx()
        .graphics(|g| g.get(ui.layer_id()).map_or(egui::layers::ShapeIdx(0), |l| l.next_idx()))
}

/// `start..end` に描いた図形を、横に `dx` だけずらして見せる (入力の位置は変えない)。
/// 切り抜きの範囲はそのまま (タブの列の外へははみ出さない)
fn shift_shapes(ui: &egui::Ui, start: egui::layers::ShapeIdx, end: egui::layers::ShapeIdx, dx: f32) {
    if dx == 0.0 {
        return;
    }
    let t = egui::emath::TSTransform::from_translation(egui::vec2(dx, 0.0));
    ui.ctx().graphics_mut(|g| {
        let list = g.entry(ui.layer_id());
        for i in start.0..end.0 {
            list.mutate_shape(egui::layers::ShapeIdx(i), |c| c.shape.transform(t));
        }
    });
}

/// `start..end` に描いた図形を取り出す (元の場所は空にする)。後で一番上に描き直すため
fn take_shapes(
    ui: &egui::Ui,
    start: egui::layers::ShapeIdx,
    end: egui::layers::ShapeIdx,
) -> Vec<egui::epaint::ClippedShape> {
    let mut out = Vec::new();
    ui.ctx().graphics_mut(|g| {
        let list = g.entry(ui.layer_id());
        for i in start.0..end.0 {
            list.mutate_shape(egui::layers::ShapeIdx(i), |c| {
                out.push(c.clone());
                c.shape = egui::Shape::Noop;
            });
        }
    });
    out
}

fn raise_window(sys: &dyn tabdrag::Sys, ctx: &egui::Context, viewport: egui::ViewportId, hwnd: isize) {
    if hwnd != 0 {
        sys.restore_window(hwnd);
    }
    ctx.send_viewport_cmd_to(viewport, ViewportCommand::Minimized(false));
    ctx.send_viewport_cmd_to(viewport, ViewportCommand::Focus);
}

/// 運んでいるタブを、後ろのウィンドウ `win` の本文の上で止めている状態
#[derive(Clone, Copy, Debug)]
struct BodyHover {
    win: WindowId,
    /// 止め始めた位置 (画面の物理ピクセル)
    at: egui::Pos2,
    since: f64,
    /// もう前に出した
    raised: bool,
}

/// 1 つのウィンドウに対する操作。共有の状態 (`sh`・文書) と、そのウィンドウの状態 (`w`・タブ) を
/// 同時に書き換えられるよう、借用を分けて持つ (`Core::with_window` で作る)
struct Ctl<'a> {
    sh: &'a mut Shared,
    docs: Tabs<'a>,
    w: &'a mut WinUi,
}

/// ホスト (ROOT の viewport)。画面には出ない。エディタのウィンドウをすべて宣言し、
/// 1 つも無くなったら ROOT を閉じてアプリを終える
struct Host {
    core: Arc<Mutex<Core>>,
}

/// ロックの取得 (別の処理が panic していても使い続ける。release は panic = abort)
fn lock_core(core: &Mutex<Core>) -> MutexGuard<'_, Core> {
    core.lock().unwrap_or_else(|e| e.into_inner())
}

/// `Host::raw_input_hook` の本体 (テストから、本番と同じ経路で呼べるように切り出してある)
fn core_raw_input_hook(core: &Mutex<Core>, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
    if raw_input.viewport_id == egui::ViewportId::ROOT {
        return; // ホストは入力を受けない
    }
    let mut core = lock_core(core);
    let Some(id) = core.window_of_viewport(raw_input.viewport_id) else {
        return;
    };
    core.with_window(id, |c| c.raw_input_hook(ctx, raw_input));
}

/// エディタのウィンドウ 1 つ分の描画 (deferred viewport の処理)
fn editor_window_frame(core: &Mutex<Core>, id: WindowId, ctx: &egui::Context) {
    let mut core = lock_core(core);
    core.sh.pass_epoch += 1;
    // このウィンドウにフォーカスがあるとき、`GetFocus` がこのウィンドウのハンドルを返す。
    // eframe はハンドルを渡してくれないので、フォーカスを得たときに控える (ウィンドウの移動・
    // 移動ループの取り消しに使う)。IME の入力先もフォーカスのあるウィンドウだけ。
    // `pump` は別のウィンドウを表示して前面に出すことがある (切り離し直し) ので、
    // フレームの最初の事実として、`pump` の前に読む
    let focused = ctx.input(|i| i.viewport().focused) == Some(true);
    let focus_hwnd = if focused { core.sh.sys.focused_hwnd() } else { 0 };
    core.pump(ctx);
    core.refresh_peers();
    // ハンドルは、作った直後の最初の描画で、タイトルの印から分かる (隠れていてフォーカスが
    // 無くても)。フォーカスを得たときの `GetFocus` は、その控えとして使う
    core.note_frame(id, focus_hwnd);
    if core
        .window(id)
        .is_some_and(|w| !w.ui.closing && !w.tabs.is_empty())
    {
        core.with_window(id, |c| {
            c.w.focused = focused;
            if focused && !c.w.spare {
                c.sh.last_focused = Some(c.w.id);
            }
            // 変換中は IME から文節を取得する
            let hwnd = if c.w.ime_guard.composing { focus_hwnd } else { 0 };
            c.update_ui(ctx, hwnd);
            c.sh.save_settings_if_changed();
            c.end_frame(ctx);
            c.publish_geom(ctx);
            // 隠して作ったウィンドウは、最初の描画 (中身が入った状態) の後に、置いてから表示する
            c.reveal_if_hidden(ctx);
        });
    } else {
        // タブの無い (予備の) ウィンドウ: 作った直後の 1 回だけ描かれる (隠れたウィンドウは
        // 再描画されない)。eframe の消去色 (濃い灰色) でなく、ふだんの背景で塗っておく。
        // 使うときに表示した直後の、中身が入る前の 1 フレームが、同じ背景で見える。
        // 閉じる途中のウィンドウ (ホストが宣言をやめるまでの間に、まれに描かれる) も、
        // 黒でなく同じ背景で塗る
        egui::CentralPanel::default().show(ctx, |_| {});
        // 予備は ROOT の宣言し直しを待つ: 待たせない (ホストを起こす)
        if core.window(id).is_some_and(|w| w.ui.spare && !w.ui.redeclared && w.tabs.is_empty()) {
            ctx.request_repaint_of(egui::ViewportId::ROOT);
        }
    }
    // このフレームの入力は反映された: ここから先 (次の `pump`) はタブを動かしてよい
    if let Some(w) = core.window_mut(id) {
        w.ui.in_flight = false;
    }
    core.pump(ctx);
    // 全体の終了・ドラッグの進行は、ホストの更新で進めるので、起こしておく
    if core.sh.exit.is_some() || core.sh.drag.is_some() {
        if core.sh.tear_wait.is_some() && core.sh.exit.is_none() {
            // 切り離しを待っている: 使えるようになったときは `trace_spare_ready` が起こす
            ctx.request_repaint_after_for(std::time::Duration::from_millis(20), egui::ViewportId::ROOT);
        } else {
            ctx.request_repaint_of(egui::ViewportId::ROOT);
        }
    }
}

/// このフレームで実際に描かれたメニュー・ポップアップなど (`Middle`・`Foreground` の層) の範囲。
/// egui 0.29 の `visible_layer_ids()` は前のフレームと今のフレームの可視の層の和で、閉じたばかりの
/// 層も 1 フレーム残る (今のフレームだけの集合は公開されていない)。そのため、フレームの最後に、
/// 今のパスで描いた図形のある層 (`ctx.graphics`) だけに絞る: 閉じた層は描かれない
fn overlay_layer_rects(ctx: &egui::Context) -> Vec<egui::Rect> {
    // `ctx.memory` と `ctx.graphics` は同じ錠を使うので、入れ子にしない
    let layers: Vec<egui::LayerId> = ctx.memory(|m| {
        m.areas()
            .visible_layer_ids()
            .into_iter()
            .filter(|l| matches!(l.order, egui::Order::Middle | egui::Order::Foreground))
            .collect()
    });
    let painted: Vec<egui::LayerId> =
        ctx.graphics(|g| layers.iter().copied().filter(|l| g.get(*l).is_some_and(|p| !p.is_empty())).collect());
    ctx.memory(|m| painted.iter().filter_map(|l| m.area_rect(l.id)).collect())
}

/// 予備を使う新しいウィンドウの置き場所 (`InitGeom` の外枠の左上。元の場所が不明なら None = 動かさない)
fn spare_place(init: Option<InitGeom>) -> Option<(i32, i32)> {
    init.map(|g| (g.outer_min.x.round() as i32, g.outer_min.y.round() as i32))
}

/// 予備を使う新しいウィンドウの内側の大きさ (物理ピクセル)
fn spare_size(g: InitGeom) -> egui::Vec2 {
    g.inner_size * g.ppp
}

/// ウィンドウのタイトルバーの文字列 (選択中の文書の名前。未保存なら先頭に `*`)
fn window_title(d: &Doc) -> String {
    format!(
        "{}{} - {} v{}",
        if d.has_unsaved() { "*" } else { "" },
        d.title(),
        APP_NAME,
        APP_VERSION
    )
}

/// ウィンドウ `id` を作るときのタイトル。ウィンドウごとに違う印で、`Sys::find_window_by_title` で
/// ハンドルを見つけるのに使う。最初の描画で、本当のタイトル (文書の名前) に置き換わる
fn window_title_marker(id: WindowId) -> String {
    tabdrag::title_marker(APP_NAME, APP_VERSION, id)
}

/// 下の状態表示の右側で、文字数と改行を表示するかを決める (`(文字数, 改行)`)。
/// `avail` は右側に使える幅、`base` は必須の項目 (行・列、文字コード、版と、その間の区切り) の幅、
/// `chars_cost`・`eol_cost` は各項目とその区切りの幅 (改行は改行混在の警告を含む)。
/// 入りきらないときは、優先度の低い順に文字数、改行を隠す。必須の項目は常に表示する
fn status_items_to_show(avail: f32, base: f32, chars_cost: f32, eol_cost: f32) -> (bool, bool) {
    if base + chars_cost + eol_cost <= avail {
        (true, true)
    } else if base + eol_cost <= avail {
        (false, true)
    } else {
        (false, false)
    }
}

/// エディタのウィンドウの初期設定 (大きさ・最小の大きさ・ファイルのドロップ・アイコン)。
/// `hidden` なら隠した状態で作る (置いてから `Sys::show_window` で表示する)
fn editor_viewport(
    icon: &Option<Arc<egui::IconData>>,
    id: WindowId,
    init: Option<InitGeom>,
    hidden: bool,
) -> egui::ViewportBuilder {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(window_title_marker(id))
        .with_inner_size([1000.0, 700.0])
        .with_min_inner_size([MIN_WINDOW_W, MIN_WINDOW_H])
        .with_drag_and_drop(true);
    // 隠して作る (最初の宣言にだけ付ける。毎回付けると egui は `Visible` の命令を出し続ける)
    if hidden {
        viewport = viewport.with_visible(false);
    }
    if let Some(icon) = icon {
        viewport = viewport.with_icon(icon.clone());
    }
    if let Some(g) = init {
        // 位置は、元のウィンドウの物理ピクセルを点へ直した仮のもの (egui-winit は主モニターの
        // 倍率で物理ピクセルに直すので、DPI の違うモニターでは外れる)。作った後、ハンドルが
        // 分かったら、物理ピクセルのまま置き直す (`WinUi::place_at`)
        viewport = viewport
            .with_position(egui::pos2(g.outer_min.x / g.ppp, g.outer_min.y / g.ppp))
            .with_inner_size(g.inner_size);
    }
    viewport
}

/// ROOT (ホスト) のウィンドウの設定。ホストは見えてはいけないが、隠す (`Visible(false)`)
/// と描画の要求を受けられなくなり、エディタのウィンドウの宣言・撤去ができなくなる
/// (実測)。そこで 1x1 の透明・マウス透過・枠なし・タスクバーなしで、画面の外に置く
///
/// アイコンも、エディタのウィンドウと同じものを付ける。eframe は起動直後に「ROOT のアイコン」を
/// その時点でアクティブなウィンドウ (= 最初のエディタのウィンドウ) へ `WM_SETICON` で付けるため、
/// ROOT にアイコンが無いと、最初のウィンドウだけ egui の既定のアイコンに置き換わってしまう
fn host_viewport(icon: &Option<Arc<egui::IconData>>) -> egui::ViewportBuilder {
    let viewport = egui::ViewportBuilder::default()
        .with_title(format!("{} host", APP_NAME))
        .with_inner_size([1.0, 1.0])
        .with_position([-32000.0, -32000.0])
        .with_decorations(false)
        .with_taskbar(false)
        .with_transparent(true)
        .with_mouse_passthrough(true);
    match icon {
        Some(icon) => viewport.with_icon(icon.clone()),
        None => viewport,
    }
}

/// 見張り: 見えるエディタのウィンドウが無い状態がこの秒数続いたら、アプリを終える
const WATCHDOG_SECS: f64 = 3.0;
/// 見張り: 起動からこの秒数までは、最初の本物のウィンドウが見えるのを待つ (計時を始めない)
const WATCHDOG_STARTUP_SECS: f64 = 5.0;
/// 見張り: 作ってからこの秒数までは、隠して作ったウィンドウ (表示の途中) も見える扱い
/// (ハンドルが分からないウィンドウは、この秒数に関係なくいつも見える扱い)
const WATCHDOG_REVEAL_SECS: f64 = 2.0;

/// ホストの更新の前半 (ウィンドウの撤去・終了要求の処理・ウィンドウをまたぐ処理)。
/// エディタのウィンドウがもう無くなったら false (アプリを終える: 以降の宣言はしない)。
///
/// ROOT の `Close` は eframe が次のフレームで `close_requested` として返してくる。
/// 自分で送った `Close` を取り消すとプロセスが終わらないので、エディタのウィンドウが
/// 残っているときだけ取り消す
fn host_frame(core: &mut Core, ctx: &egui::Context) -> bool {
    core.sh.pass_epoch += 1;
    let close_requested = ctx.input(|i| i.viewport().close_requested());
    core.reap_closed(ctx);
    // 予備 (隠れた先回りのウィンドウ) だけが残っているなら、実際のウィンドウは無い: 予備も片付ける
    if !core.windows.iter().any(|w| !w.ui.spare) {
        // 預かったウィンドウが移動ループの最中なら、取り消して `dying` へ (ループが終わる・
        // 時間切れまで壊さない)。予備はそのまま閉じる
        core.discard_spare();
        for w in &mut core.windows {
            // 移動ループが終わるのを待っているウィンドウは、`dying` が閉じる (時間切れもある)
            w.ui.closing = !core.sh.dying.iter().any(|d| d.win == w.ui.id);
        }
        core.reap_closed(ctx);
    }
    if core.windows.is_empty() {
        // ウィンドウが 1 つも無くなった: アプリを終える (閉じる要求は取り消さない)。
        // 普通の終了なので、自動退避のフォルダを片付ける。終了の要求は一度だけ送る
        core.end_recovery();
        if !core.sh.root_close_sent {
            core.sh.root_close_sent = true;
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
        ctx.request_repaint();
        return false;
    }
    // 見張り: 見えるウィンドウが無いまま残っていたら終える (取り消しは送らない)
    if core.watchdog_tick(ctx) {
        return false;
    }
    if close_requested {
        // OS からの終了要求 (セッションの終了など)。未保存の確認を飛ばして終わらないよう、
        // 取り消して、「すべて終了」として確認する
        ctx.send_viewport_cmd(ViewportCommand::CancelClose);
        core.sh.requests.push(Request::ExitAll);
    }
    // 他のプロセス (2 回目以降の起動) から届いたファイル
    core.serve_external_opens(ctx);
    core.pump(ctx);
    // 保存していない編集の自動退避 (打つ手が止まってから書く。書くのは別のスレッド)
    core.recovery_tick();
    core.poll_recovery_offer();
    // このフレームで閉じることになったウィンドウ (「すべて終了」など) は、eframe が壊す前に隠す
    core.hide_closing_windows();
    // 読み込みの完了は ROOT へ知らされる (読み込みの途中でウィンドウの間を動いた文書の
    // 持ち主は、いま持っているウィンドウ)。持ち主のウィンドウを起こして取り込ませる
    for vp in core.load_owner_viewports() {
        ctx.request_repaint_of(vp);
    }
    true
}

/// 閉じる途中でないエディタのウィンドウを、ROOT から宣言する (ホストの更新から)。
///
/// 隠して作る指定 (`with_visible(false)`) は最初の宣言にだけ付ける。egui は宣言を
/// viewport に保持し、**どの viewport の描画の終わりにも**、保持している宣言の `visible` を
/// 前回と比べずに命令へ直す (`ViewportBuilder::patch` は `active` と比べる)。そのため、
/// 表示した後も ROOT が宣言し直すまでは、保持された `visible: false` から `Visible(false)` が
/// 出続けて、表示したウィンドウが再び隠れる。そこで、隠して作ったウィンドウは、ROOT が
/// 指定なしで宣言し直した (保持された宣言から `visible` が消えた) 後で初めて表示する。
/// 表示は、そのウィンドウの描画 (隠れたウィンドウは再描画されないことがある) ではなく、
/// この宣言と同じ ROOT のフレームで行う
fn declare_editor_windows(core: &mut Core, shared: &Arc<Mutex<Core>>, ctx: &egui::Context) {
    let icon = core.sh.icon.clone();
    let now = core.sh.clock();
    let mut reveal = Vec::new();
    let mut fresh = Vec::new();
    let mut spare_ready = Vec::new();
    for w in core.windows.iter_mut().filter(|w| !w.ui.closing) {
        let shared = shared.clone();
        let id = w.ui.id;
        // 隠して作る指定は、最初の宣言にだけ付ける
        let first = !w.ui.declared;
        let hidden = w.ui.hidden_start && first;
        w.ui.declared = true;
        if first {
            w.ui.declared_at = now;
            fresh.push(format!(
                "window {id}{}{} ({:.0} ms after requested)",
                if hidden { " hidden" } else { "" },
                if w.ui.spare { " spare" } else { "" },
                (now - w.ui.created) * 1000.0
            ));
        }
        if !first && !w.ui.redeclared {
            spare_ready.push(id);
        }
        if !first {
            w.ui.redeclared = true;
        }
        ctx.show_viewport_deferred(
            w.ui.viewport,
            editor_viewport(&icon, id, w.ui.init_geom, hidden),
            move |ctx, _| editor_window_frame(&shared, id, ctx),
        );
        if w.ui.redeclared && w.ui.hidden_start && !w.ui.shown {
            reveal.push(id);
        }
    }
    for id in reveal {
        core.with_window(id, |c| c.reveal_if_hidden(ctx));
    }
    if !fresh.is_empty() {
        core.sh.trace(&format!("host: pass declares {}", fresh.join(", ")));
        // 隠して作ったウィンドウは、ROOT が指定なしで宣言し直すまで表示できない:
        // 次のホストの更新をすぐ起こす (250ms の間隔を待たせない)
        ctx.request_repaint_of(egui::ViewportId::ROOT);
    }
    for id in spare_ready {
        core.trace_spare_ready(id);
    }
}

impl eframe::App for Host {
    /// ROOT と、すべての deferred viewport で呼ばれる (`raw_input.viewport_id` で区別する)。
    /// ウィンドウごとに、IME の入力の整理と、持ち越した入力の復元を行う
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        core_raw_input_hook(&self.core, ctx, raw_input);
    }

    /// ホストの更新。ウィンドウの宣言・撤去と、ウィンドウをまたぐ処理だけを行う。
    /// 描画は、各ウィンドウの deferred viewport が自分で行う。
    /// 読み込みの取り込みと設定の保存は、ホストではなく、各ウィンドウのフレーム
    /// (`editor_window_frame`) で行う (取り込みは「そのウィンドウのフレームの最後」でなければ
    /// 入力の行き先がずれる。ホストの再描画は間引かれていて、当てにできない)
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let mut core = lock_core(&self.core);
        if !host_frame(&mut core, ctx) {
            return;
        }
        // 閉じる途中のウィンドウは宣言をやめる (eframe がウィンドウを壊す)。
        // 文書などの片付けは、次の更新の `reap_closed` で行う
        declare_editor_windows(&mut core, &self.core, ctx);
        // ウィンドウの増減・ドラッグの進行は `request_repaint_of(ROOT)` で即座に伝えるが、
        // 取りこぼしても高々この間隔で追いつく。タブのドラッグ中は、ボタンを離したことを
        // すばやく知るため (離した通知はどのウィンドウにも届かない) 短くする
        // ただし、予備のウィンドウの用意を待っている間と、移動ループの終わりを待って閉じる
        // ウィンドウだけが残る間は、それぞれの箇所で間を置いて (20〜30 ms) 確かめ直しているので、
        // ここで短い間隔を足さない (egui は最短の要求を採るため、8 ms が実質「即時」になって空回りする)
        let ms = if core.sh.drag.is_some() && core.sh.tear_wait.is_none() {
            8
        } else if core.sh.drag.is_some() || !core.sh.dying.is_empty() {
            30
        } else {
            250
        };
        ctx.request_repaint_after(std::time::Duration::from_millis(ms));
    }
}


impl Ctl<'_> {
    /// 確認・お知らせを待ち行列の後ろへ足す
    fn push_modal(&mut self, m: Modal) {
        self.w.modals.push_back(m);
    }

    /// 表示中の確認・お知らせを閉じる (次のものがあれば、それが表示される)
    fn pop_modal(&mut self) {
        self.w.modals.pop_front();
    }

    fn alloc_id(&mut self) -> u64 {
        self.sh.next_id += 1;
        self.sh.next_id
    }

    fn index_of(&self, id: u64) -> Option<usize> {
        self.docs.iter().position(|d| d.id == id)
    }

    /// 同じファイル (`fileio::FileKey` が同じ) を開いている文書 (他のウィンドウのタブも含む)
    fn find_doc_by_key(&self, key: &fileio::FileKey) -> Option<u64> {
        self.docs
            .all()
            .find(|d| {
                d.path
                    .as_deref()
                    .is_some_and(|p| fileio::FileKey::of(p).same_as(key))
            })
            .map(|d| d.id)
    }

    /// 文書 `id` を選択して、編集欄にフォーカスを移す。他のウィンドウのタブなら、
    /// そのウィンドウを選択・前面にするようホストに頼む (他のウィンドウの状態は触れない)
    fn activate_doc(&mut self, id: u64) {
        match self.index_of(id) {
            Some(i) => {
                self.w.active = i;
                self.w.focus_editor = true;
            }
            None => {
                self.sh.activate_requests.push(id);
                self.sh.ctx.request_repaint_of(egui::ViewportId::ROOT);
            }
        }
    }

    fn new_doc(&mut self) {
        self.sh.untitled_counter += 1;
        let id = self.alloc_id();
        self.docs.push(Doc::blank(id, self.sh.untitled_counter));
        self.w.active = self.docs.len() - 1;
        self.w.focus_editor = true;
    }

    fn open_dialog(&mut self) {
        let mut dlg = rfd::FileDialog::new()
            .add_filter(
                "テキストファイル",
                &[
                    "txt", "log", "csv", "md", "ini", "json", "xml", "html", "rs", "c", "h", "cpp",
                    "py", "js", "ts",
                ],
            )
            .add_filter("すべてのファイル", &["*"]);
        if let Some(dir) = self
            .docs
            .get(self.w.active)
            .and_then(|d| d.path.as_ref())
            .and_then(|p| p.parent())
        {
            dlg = dlg.set_directory(dir);
        }
        if let Some(paths) = dlg.pick_files() {
            for p in paths {
                self.open_path(p);
            }
        }
    }

    fn open_path(&mut self, path: PathBuf) {
        self.open_path_checked(path, false, None);
    }

    /// ファイルを開く。既に開いている (または読み込み中の) ファイルなら、そのタブに切り替えるだけ。
    /// 大きなファイルは `confirmed_large` でなければ、先に確認する。
    /// `forced` を指定すると、その文字コードで読む
    fn open_path_checked(&mut self, path: PathBuf, confirmed_large: bool, forced: Option<Enc>) {
        let key = fileio::FileKey::of(&path);
        if let Some(id) = self.find_doc_by_key(&key) {
            self.activate_doc(id);
            return;
        }
        if self.sh.loads.iter().any(|l| l.key.same_as(&key)) {
            self.w.status = format!("{} は読み込み中です", path.display());
            return;
        }
        if !confirmed_large {
            if let Ok(m) = std::fs::metadata(&path) {
                if m.len() > fileio::LARGE_FILE_BYTES {
                    self.push_modal(Modal::ConfirmLargeOpen { path, size: m.len() });
                    return;
                }
            }
        }
        self.start_load(path, key, LoadKind::Open, forced, false);
    }

    /// 読み込みをバックグラウンドのスレッドで始める (読み込み中も他のタブを操作できる)
    /// `known_encrypted` は、DataClasys で復号して開いた文書の開き直し (文字コードを指定していても、
    /// 先に復号する)
    fn start_load(
        &mut self,
        path: PathBuf,
        key: fileio::FileKey,
        kind: LoadKind,
        forced: Option<Enc>,
        known_encrypted: bool,
    ) {
        let (tx, rx) = mpsc::channel();
        let ctx = self.sh.ctx.clone();
        // 結果を取り込むのは、読み込みの持ち主のウィンドウのフレーム。持ち主は途中で変わりうる
        // (タブを別のウィンドウへ動かす) ので、スレッドは ROOT (ホスト) を起こし、
        // ホストがその時点の持ち主を起こす (`Core::load_owner_viewports`)。
        // (`request_repaint` は「いま処理中の viewport」を指すので、スレッドからは使えない)
        let p = path.clone();
        // DataClasys の復号の環境 (クライアントの場所など) は、UI のスレッドで決めて渡す
        let env = dataclasys::Env::system(dataclasys::LOAD_TIMEOUT);
        let spawned = std::thread::Builder::new()
            .name("load".into())
            .spawn(move || {
                let _ = tx.send(fileio::load_with(&p, forced, known_encrypted, &env));
                ctx.request_repaint_of(egui::ViewportId::ROOT);
            });
        if let Err(e) = spawned {
            self.push_modal(Modal::Info(format!(
                "ファイルを読み込めませんでした:\n{}\n\n{}",
                path.display(),
                e
            )));
            return;
        }
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        self.w.status = format!("読み込み中… {name}");
        let origin = LoadOrigin {
            active_doc: self.docs.get(self.w.active).map(|d| d.id),
            focus: self.sh.ctx.memory(|m| m.focused()),
            active_generation: self.docs.get(self.w.active).map(|d| d.generation),
        };
        self.sh.loads.push(PendingLoad {
            window: self.w.id,
            path,
            key,
            kind,
            origin,
            rx,
        });
    }

    /// 終わった読み込みを取り込む。
    ///
    /// 毎フレームの最後 (編集欄の処理の後) に呼ぶ。フレームの最初に呼ぶと、同じフレームの
    /// 入力 (キー入力・Ctrl+S など) が、取り込みで切り替わった新しいタブへ届いてしまう
    fn poll_loads(&mut self, ctx: &egui::Context) {
        let mut finished = Vec::new();
        let mut i = 0;
        while i < self.sh.loads.len() {
            // 他のウィンドウの頼みの読み込みは、そのウィンドウのフレームで取り込む
            if self.sh.loads[i].window != self.w.id {
                i += 1;
                continue;
            }
            match self.sh.loads[i].rx.try_recv() {
                Err(mpsc::TryRecvError::Empty) => i += 1,
                Ok(r) => finished.push((self.sh.loads.remove(i), r)),
                Err(mpsc::TryRecvError::Disconnected) => finished.push((
                    self.sh.loads.remove(i),
                    Err(fileio::LoadError::Message("読み込みが中断されました".into())),
                )),
            }
        }
        if !finished.is_empty() {
            ctx.request_repaint(); // 取り込んだ結果を、次のフレームで画面に出す
        }
        for (l, r) in finished {
            self.finish_load(ctx, l, r);
        }
    }

    /// 読み込みを頼んでから、ユーザーが選択中のタブ・フォーカスを変えていないか
    fn user_unchanged_since(&self, ctx: &egui::Context, o: &LoadOrigin) -> bool {
        let active = self.docs.get(self.w.active).map(|d| d.id);
        if active != o.active_doc {
            return false;
        }
        // 読み込みの間に、選択中の文書を編集していた (打ち続けている) なら、フォーカスが
        // 同じままでも、新しいタブへ切り替えない (以降の入力が新しいタブへ入ってしまう)
        if self.docs.get(self.w.active).map(|d| d.generation) != o.active_generation {
            return false;
        }
        let focus = ctx.memory(|m| m.focused());
        // 起動直後などフォーカスが無かったところから、選択中の編集欄へ移っただけなら、
        // ユーザーが変えたのではない
        focus == o.focus
            || (o.focus.is_none() && active.is_some_and(|id| focus == Some(editor_id(id))))
    }

    fn finish_load(
        &mut self,
        ctx: &egui::Context,
        l: PendingLoad,
        result: Result<fileio::Loaded, fileio::LoadError>,
    ) {
        let PendingLoad {
            path,
            key,
            kind,
            origin,
            ..
        } = l;
        // 選択・フォーカスを動かしてよいのは、ユーザーが読み込みの間に何も変えていないときだけ。
        // 自動インデントが入力を次のフレームへ持ち越している間は、その入力が選択中の文書へ
        // 届くよう、選択を動かさない (新しいタブは追加だけして、選択はしない)
        // 検索欄へフォーカスを移す途中 (`focus_query`) も動かさない (新しいタブの編集欄と
        // 検索欄の両方が、同じ入力を受け取ってしまう)
        let follow = self.w.deferred_events.is_none()
            && !self.w.find.focus_query
            && self.user_unchanged_since(ctx, &origin);
        // 文書は開いたうえで、知らせることがあれば知らせる (復号した一時ファイルを消せなかった、など)
        let mut result = result;
        if let Ok(l) = result.as_mut() {
            if let Some(n) = l.notice.take() {
                self.push_modal(Modal::Info(n));
            }
        }
        match (kind, result) {
            (LoadKind::Open, Err(fileio::LoadError::Utf32 { name, as_utf16 })) => {
                self.push_modal(Modal::Utf32 {
                    path,
                    name,
                    as_utf16,
                });
            }
            (LoadKind::Open, Err(e)) => {
                self.push_modal(Modal::Info(format!(
                    "ファイルを開けませんでした:\n{}\n\n{}",
                    path.display(),
                    e.message()
                )));
            }
            (LoadKind::Reload { .. }, Err(e)) => {
                self.push_modal(Modal::Info(format!(
                    "読み直せませんでした (文書はそのままです):\n{}\n\n{}",
                    path.display(),
                    e.message()
                )));
            }
            (LoadKind::Open, Ok(loaded)) => {
                // 読み込み中に、別の経路 (名前を付けて保存など) で同じファイルが開かれていたら切り替えるだけ
                if let Some(id) = self.find_doc_by_key(&key) {
                    if follow {
                        self.activate_doc(id);
                    }
                    return;
                }
                let notes = load_notes(loaded.lossy, loaded.mixed_eol, loaded.eol);
                let id = self.alloc_id();
                let doc = Doc::from_loaded(id, path, loaded, self.sh.markdown_view);
                // Undo 履歴の件数を、本文の大きさに合わせる
                reset_editor_state(ctx, editor_id(id), doc.text.len());
                self.w.status = if follow {
                    format!(
                        "{} を開きました ({} / {}){}",
                        doc.title(),
                        doc.enc.label(),
                        doc.eol.label(),
                        notes
                    )
                } else {
                    format!(
                        "「{}」を開きました ({} / {}){}",
                        doc.title(),
                        doc.enc.label(),
                        doc.eol.label(),
                        notes
                    )
                };
                // 未編集の空タブ1つだけなら置き換える。読み込みの間にそのタブへ入力した (そして
                // 消して空に戻した) ときは、Undo 履歴ごと消さないよう置き換えない (`follow` が偽)
                let replace = follow
                    && self.docs.len() == 1
                    && self.docs[0].path.is_none()
                    && !self.docs[0].has_unsaved()
                    && self.docs[0].text.is_empty();
                if replace {
                    let old_id = self.docs[0].id;
                    forget_editor_state(ctx, editor_id(old_id));
                    self.docs.replace(0, doc);
                    // 運んでいる (ドラッグ中の) タブなら、ドラッグ・保留中の結合を新しい文書へ付け替える
                    self.sh.repoint_doc(old_id, id);
                    if let Some((d, _)) = self.w.scroll_req.as_mut() {
                        if *d == old_id {
                            *d = id;
                        }
                    }
                    self.w.active = 0;
                } else {
                    self.docs.push(doc);
                    if follow {
                        self.w.active = self.docs.len() - 1;
                    }
                }
                if follow {
                    self.w.focus_editor = true;
                }
            }
            (LoadKind::Reload { doc_id, generation }, Ok(loaded)) => {
                let Some(i) = self.index_of(doc_id) else {
                    return; // 読み込み中にタブが閉じられた
                };
                // 読み込みを始めてから、文書が変わっていたら (編集・保存・保存先の変更・
                // 文字コードや改行コードの変更) 結果は捨てる。取り込むと、新しい編集が
                // Undo もできずに消えたり、別の保存先の文書に古い内容が入ったりする
                let d = &mut self.docs[i];
                let same_path = d
                    .path
                    .as_deref()
                    .is_some_and(|p| fileio::FileKey::of(p).same_as(&key));
                if d.generation != generation || !same_path {
                    self.w.status = "読み込み中に変更されたため、開き直しを中止しました".into();
                    return;
                }
                let notes = load_notes(loaded.lossy, loaded.mixed_eol, loaded.eol);
                // 読み直したときは、プレビューの画像も読み直す (画像のファイルが変わっているかもしれない)
                ctx.forget_all_images();
                d.text = loaded.text;
                d.enc = loaded.enc;
                d.eol = loaded.eol;
                d.lossy_load = loaded.lossy;
                d.mixed_eol = loaded.mixed_eol;
                d.fingerprint = loaded.fingerprint;
                d.plain_digest = Some(loaded.plain_digest);
                // 同じ場所では、一度でも復号して開いた履歴を保ちつづける (平文のまま開き直しても、
                // 次に暗号化し直されたときに、暗号文を本文として読み込まないため)。
                // 別の場所へ保存したときだけ、保存側でリセットする
                d.decrypted |= loaded.decrypted;
                d.disk_unverified = false;
                d.mark_saved();
                d.edited();
                d.cursor_idx = 0;
                d.line_col = (1, 1);
                // 読み直す前の Undo 履歴で、別の内容に戻ってしまわないようにする
                reset_editor_state(ctx, editor_id(d.id), d.text.len());
                self.w.status = format!("{} として再読み込みしました{}", d.enc.label(), notes);
                if follow && self.docs[self.w.active].id == doc_id {
                    self.w.focus_editor = true;
                }
            }
        }
    }

    /// 保存。成功 (または保存する変更がない) なら true。
    /// 確認の画面を出して中断したとき、保存に失敗したとき、キャンセルしたときは false
    fn try_save(&mut self, ctx: &egui::Context, idx: usize, save_as: bool, then: Then) -> bool {
        let d = &self.docs[idx];
        // 変更のない文書の上書き保存では何も書かない (デコードできなかったバイトや、
        // 混在していた改行コードを、意図せず書き換えてしまわないように)
        // (保存の直後に保存先を確かめられなかった文書は、変更がなくても確認つきで保存し直す)
        if !save_as && d.path.is_some() && !d.has_unsaved() {
            self.w.status = format!("{} に変更はありません", d.title());
            return true;
        }
        let path = match (&d.path, save_as) {
            (Some(p), false) => p.clone(),
            _ => {
                let name = if d.path.is_some() {
                    d.title()
                } else {
                    format!("{}.txt", d.title())
                };
                let mut dlg = rfd::FileDialog::new()
                    .set_file_name(name)
                    .add_filter("テキストファイル", &["txt"])
                    .add_filter("すべてのファイル", &["*"]);
                if let Some(dir) = d.path.as_ref().and_then(|p| p.parent()) {
                    dlg = dlg.set_directory(dir);
                }
                match dlg.save_file() {
                    Some(p) => p,
                    None => return false,
                }
            }
        };
        self.write_doc(ctx, idx, path, then, Confirmed::default())
    }

    /// 保存して、成功したら続きの操作 (`then`) を行う
    fn save_then(&mut self, ctx: &egui::Context, idx: usize, save_as: bool, then: Then) -> bool {
        let ok = self.try_save(ctx, idx, save_as, then);
        if ok {
            self.resume(ctx, then);
        }
        ok
    }

    /// 保存の後に続けてやることを行う
    fn resume(&mut self, ctx: &egui::Context, then: Then) {
        // 保存の途中で平文の削除失敗の通知を出したときは、続きを通知への応答後に回す
        if let Some(n) = self.w.save_notice.take() {
            if then != Then::None {
                self.w.after_info = Some((n, then));
                return;
            }
        }
        match then {
            Then::None => {}
            Then::Close(id) => {
                if let Some(i) = self.index_of(id) {
                    self.close_now(i);
                }
            }
            Then::SaveAll => self.save_all_and_exit(ctx),
        }
    }

    /// 未保存の文書をすべて保存して終了する。確認の画面で止まったときは、
    /// その確認に答えた後で (`Then::SaveAll`) ここへ戻って続きを行う
    fn save_all_and_exit(&mut self, ctx: &egui::Context) {
        let mut i = 0;
        while i < self.docs.len() {
            if self.docs[i].has_unsaved() {
                self.w.active = i;
                if !self.try_save(ctx, i, false, Then::SaveAll) {
                    return; // キャンセル・失敗・確認待ちのときは終了を中止
                }
                // 保存は成功したが通知を出した: 通知を閉じた後に、残りの保存と終了を続ける
                if let Some(n) = self.w.save_notice.take() {
                    self.w.after_info = Some((n, Then::SaveAll));
                    return;
                }
            }
            i += 1;
        }
        self.finish_exit(ctx);
    }

    /// 「終了してよい」と決まったときの後始末。ふだんは、このウィンドウを閉じる。
    /// 「すべて終了」の途中なら、閉じてよいと答えただけにする (全ウィンドウの確認がそろってから、
    /// ホストがまとめて閉じる。後のウィンドウでキャンセルされたら、何も閉じない)
    fn finish_exit(&mut self, ctx: &egui::Context) {
        if self.w.in_exit_all {
            self.w.exit_ok = true;
            // 答えた時点の、このウィンドウの未保存の文書の世代を控える (これ以降に編集されたら、
            // 閉じる直前の再走査で改めて確認する)
            if let Some(ex) = &mut self.sh.exit {
                for d in self.docs.iter().filter(|d| d.has_unsaved()) {
                    ex.approved.insert(d.id, d.generation);
                }
            }
            ctx.request_repaint_of(egui::ViewportId::ROOT);
        } else {
            self.w.allow_exit = true;
            self.close_window(ctx);
        }
    }

    /// 要求を積んで、ホストを起こす (`Core::pump` が処理する)
    fn request(&mut self, r: Request) {
        self.sh.requests.push(r);
        self.sh.ctx.request_repaint_of(egui::ViewportId::ROOT);
    }

    /// このウィンドウを閉じる。ウィンドウの撤去はホストの仕事 (ホストが宣言をやめると
    /// eframe がウィンドウを破棄する) なので、印を付けてホストを起こす
    fn close_window(&mut self, ctx: &egui::Context) {
        self.w.closing = true;
        // 閉じると決まったらすぐ画面から消す。ホストが宣言をやめて eframe が壊すまでの間、
        // 何も描かないウィンドウが黒く見え、閉じるのが遅く感じられる。隠すと Windows が
        // 次のウィンドウを自然にアクティブにする
        if self.w.hwnd != 0 && !self.w.close_hidden {
            self.w.close_hidden = true;
            self.sh.sys.hide_closing_window(self.w.hwnd);
        }
        ctx.request_repaint_of(egui::ViewportId::ROOT);
    }

    /// 文書を `path` に保存する。各種の確認 (`ok` で答え済みのものは省く) が必要なら、
    /// 確認の画面を設定して false を返す。保存できたら true。
    ///
    /// 失敗しうる準備 (文字コードの変換・画面の文字を保存内容にそろえるための複製) は、
    /// ディスクへ書く前にすべて済ませる。書いた後は失敗しない処理だけにして、
    /// 「ファイルは書けたのに画面が食い違ったまま、保存成功として閉じる・終了する」ことが
    /// ないようにする
    fn write_doc(
        &mut self,
        ctx: &egui::Context,
        idx: usize,
        path: PathBuf,
        then: Then,
        ok: Confirmed,
    ) -> bool {
        // 前回の保存の通知の持ち越しを捨てる (この保存で出した通知だけを、続きの判断に使う)
        self.w.save_notice = None;
        let key = fileio::FileKey::of(&path);
        // 別のタブで開いているファイルへは保存しない (同じファイルの二重管理になるため)
        let this_id = self.docs[idx].id;
        let open_elsewhere = self.docs.all().any(|d| {
            d.id != this_id
                && d.path
                    .as_deref()
                    .is_some_and(|p| fileio::FileKey::of(p).same_as(&key))
        }) || self
            .sh
            .loads
            .iter()
            .any(|l| matches!(l.kind, LoadKind::Open) && l.key.same_as(&key));
        if open_elsewhere {
            self.w.modals.push_back(Modal::Info(format!(
                "そのファイルは別のタブで開いています:
{}",
                path.display()
            )));
            return false;
        }

        let d = &self.docs[idx];
        let id = d.id;
        let same_file = d
            .path
            .as_deref()
            .is_some_and(|p| fileio::FileKey::of(p).same_as(&key));
        // 保存先が、ユーザーが承知した状態のままか。承知した状態 (`expected`) は:
        // - 外部の変更を承知した (`ok.conflict`) なら、そのとき見せた状態
        // - すでに保存を始めている (`ok.baseline`。確認の画面をはさんだ後) なら、始めたときの状態
        // - 開いたファイルへの上書きなら、読み込んだときの状態
        // - それ以外 (新規・名前を付けて保存) は、保存先を選んだときに見えている状態
        //   (保存先が無ければ「存在しない」。書くまでの間に作られていないこと)
        // 確認の画面 (文字コードの警告など) の後でも、この状態を取り直さずに持ち回る。
        // 取り直すと、確認を待っている間に他のプログラムが作った・変えたファイルを、
        // 気づかずに承知したことにして上書きしてしまう。
        // 違っていれば確認し直す。実際に置き換える直前にも `atomic_write` が確かめる
        let current = fileio::fingerprint(&path);
        // 内容を最後まで読む指紋は、この保存の間に 1 回だけ取る (大きなファイルで UI を止めない)
        let mut fresh: Option<Option<Fingerprint>> = None;
        let mut digested = || {
            fresh
                .get_or_insert_with(|| fileio::fingerprint_digested(&path))
                .clone()
        };
        // 前回の保存の直後に、保存先を確かめられなかった (指紋が当てにならない) とき
        let mut unverified =
            ok.conflict.is_none() && ok.baseline.is_none() && same_file && d.disk_unverified;
        let mut expected = if unverified {
            None // 使わない (確認の画面へ進む)
        } else {
            match (&ok.conflict, &ok.baseline) {
                (Some(seen), _) => seen.clone(),
                (None, Some(b)) => b.clone(),
                (None, None) => match (same_file, &d.fingerprint) {
                    (true, Some(fp)) => Some(fp.clone()),
                    // 保存先を選んだ時点の状態。内容の要約も付けて覚える (置き換えで退避した控えを
                    // 消してよいかの確認に使う。要約が無いと、控えを毎回残してしまう)
                    _ => digested(),
                },
            }
        };
        // DataClasys: 保存先が変わっていても、最後に知っていた内容 (平文) を暗号化し直しただけ
        // (サーバーの自動暗号化) なら、他のプログラムによる変更とはみなさず、確認せずに上書きする。
        // ディスクの内容は 1 回だけ読み、その内容から指紋も作る (調べた版と、上書きしてよいと認める
        // 版を同じにする)。復号の間にまた変わっていれば、書く直前の確認 (`atomic_write`) で
        // 衝突として扱われる。この復号は UI のスレッドで待つので、待ち時間は短くしてある
        // (復号できなければ、通常の「外部で変更された」確認へ進む)
        if (unverified || current != expected) && same_file && current.is_some() {
            if let Some(known) = d.plain_digest {
                let env = dataclasys::Env::system(dataclasys::SAVE_TIMEOUT);
                if env.available() {
                    if let Some((disk, seen)) = fileio::read_with_digest(&path) {
                        let name = path.file_name().unwrap_or_else(|| std::ffi::OsStr::new("file"));
                        let r = dataclasys::is_reencryption_of(&disk, name, known, &env);
                        // 復号の成否や一致とは独立に、平文の複写を消せなかったことは知らせる
                        if let Some(n) = r.notice {
                            self.w.save_notice = Some(n.clone());
                            self.w.modals.push_back(Modal::Info(n));
                        }
                        if r.matched {
                            expected = Some(seen);
                            unverified = false;
                        }
                    }
                }
            }
        }
        if unverified || current != expected {
            // 承知してもらう版には、内容の要約も付ける (退避した控えを消してよいかの確認用)
            let seen = digested().or(current);
            self.w.modals.push_back(Modal::Conflict {
                id,
                path,
                then,
                ok: Confirmed {
                    conflict: None,
                    baseline: None,
                    ..ok
                },
                seen,
            });
            return false;
        }
        let ok = Confirmed {
            baseline: Some(expected.clone()),
            ..ok
        };
        // 元のファイルへの上書きでは、デコードできなかったバイトが失われる
        if same_file && d.lossy_load && !ok.lossy_load {
            self.w.modals.push_back(Modal::LossyLoad {
                id,
                path,
                then,
                ok,
            });
            return false;
        }
        let expect = fileio::Expect::Is(expected);
        let out = encoding::apply_eol(&d.text, d.eol);
        let (bytes, lossy) = encoding::encode(&out, d.enc);
        drop(out);
        if lossy && !ok.lossy {
            self.w.modals.push_back(Modal::Lossy {
                id,
                path,
                then,
                ok,
                examples: encoding::lossy_examples(&d.text, d.enc, 5),
            });
            return false;
        }
        // 画面の文字を、実際に書き込む内容 (開き直したときに見える文字) にそろえる準備。
        // 履歴に積むので、Ctrl+Z で元の文字に戻せる。準備ができなければ保存しない
        let prepared = if lossy {
            let (back, _) = encoding::decode(&bytes, d.enc);
            let back = encoding::normalize_eol(back);
            if back != d.text {
                let cur = d.cursor_idx.min(back.chars().count());
                match prepare_replace(ctx, editor_id(id), &d.text, back, (cur, cur)) {
                    Some(p) => Some((p, cur)),
                    None => {
                        self.w.modals.push_back(Modal::Info(format!(
                            "メモリが足りないため、保存できませんでした:\n{}\n\n\
                             (文書も、保存先のファイルも変更していません)",
                            path.display()
                        )));
                        return false;
                    }
                }
            } else {
                None
            }
        } else {
            None
        };
        let written = match fileio::atomic_write(&path, &bytes, &expect) {
            Ok(w) => w,
            Err(fileio::WriteError::Conflict) => {
                // 確認してから書くまでの間に、保存先がまた変わった。何も書き換えていない
                self.w.modals.push_back(Modal::Conflict {
                    id,
                    path: path.clone(),
                    then,
                    ok: Confirmed {
                        conflict: None,
                        baseline: None,
                        ..ok
                    },
                    seen: fileio::fingerprint_digested(&path),
                });
                return false;
            }
            Err(fileio::WriteError::Failed(e)) => {
                // 元のファイルはそのまま。変更ありのままにする
                self.w.modals.push_back(Modal::Info(format!(
                    "保存に失敗しました:\n{}\n\n{}",
                    path.display(),
                    e
                )));
                return false;
            }
        };

        // ここから先は失敗しない処理だけ
        let md_view = self.sh.markdown_view;
        let d = &mut self.docs[idx];
        if d.path.as_deref() != Some(path.as_path()) {
            // 別の場所へ保存した: そこは復号して開いたファイルではない
            d.decrypted = false;
            // 表示モード: Markdown でなくなればソースへ。Markdown になったときは、最後に選んだモードへ
            // (すでに Markdown だったタブは、そのタブのモードを保つ)
            d.view_mode = if markdown::is_markdown(Some(&path)) {
                if markdown::is_markdown(d.path.as_deref()) {
                    d.view_mode
                } else {
                    md_view
                }
            } else {
                ViewMode::Source
            };
        }
        d.path = Some(path.clone());
        // ディスクに書いた内容 (平文)。次の保存で、暗号化し直されただけかの判定に使う
        d.plain_digest = Some(fileio::content_digest(&bytes));
        let mut note = String::new();
        // 保存を「成功」として続き (タブを閉じる・終了) へ進めてよいか。
        // 他のプログラムの版を退避したときは、利用者に知らせて止める
        let mut finished = true;
        // 保存先が書いた内容そのものだと確かめられなかったか
        let mut unverified = false;
        let mut preserved_at = None;
        match written {
            fileio::Written::Verified(fp) => {
                d.fingerprint = Some(fp);
                d.disk_unverified = false;
            }
            fileio::Written::Unverified => unverified = true,
            fileio::Written::Preserved { backup, fp } => {
                finished = false;
                unverified = fp.is_none();
                if let Some(fp) = fp {
                    d.fingerprint = Some(fp);
                    d.disk_unverified = false;
                }
                preserved_at = Some(backup);
            }
        }
        if unverified {
            // 他のプログラムが置き換えの直後に差し替えた可能性がある。その版の指紋を
            // 「自分が書いたもの」として覚えると、次の保存で気づかずに上書きしてしまう。
            // 編集中の内容はディスクに無いかもしれないので、保存済みにはしない
            d.fingerprint = None;
            d.disk_unverified = true;
            finished = false;
        }
        d.lossy_load = false;
        d.mixed_eol = false;
        if let Some((p, cur)) = prepared {
            p.apply(ctx, editor_id(d.id), &mut d.text);
            d.edited();
            d.cursor_idx = cur;
            d.line_col = line_col(&d.text, cur);
            note.push_str(" ※一部の文字は保存形式に合わせて変わりました (Ctrl+Z で戻せます)");
        }
        d.meta_changed();
        if unverified {
            // 保存済みにしない (変更ありのまま)。タブを閉じる・終了する操作で内容を失わないようにする
            d.dirty = true;
            self.w.status = format!(
                "{} を保存しましたが、保存先が書いた内容と一致するか確認できませんでした",
                d.title()
            );
            self.w.modals.push_back(Modal::Unverified {
                id,
                path: path.clone(),
                preserved: preserved_at,
            });
            return false;
        }
        d.mark_saved();
        self.w.status = format!(
            "{} を保存しました ({} / {}){}",
            d.title(),
            d.enc.label(),
            d.eol.label(),
            note
        );
        if let Some(backup) = preserved_at {
            self.w.modals.push_back(Modal::Info(format!(
                "保存の直前に、他のプログラムがこのファイルを書き換えていました:\n{}\n\n\
                 その版 (書き換えられた内容) は消さずに、次のファイルに残しました:\n{}\n\n\
                 保存先には、いま編集していた内容を書き込みました。\n\
                 (タブを閉じる・終了する操作は中止しました)",
                path.display(),
                backup.display()
            )));
        }
        finished
    }

    fn request_close(&mut self, idx: usize) {
        if self.docs[idx].has_unsaved() {
            self.w.active = idx;
            self.push_modal(Modal::ConfirmClose(self.docs[idx].id));
        } else {
            self.close_now(idx);
        }
    }

    fn close_now(&mut self, idx: usize) {
        // 閉じた文書の編集欄の状態 (Undo 履歴を含む) を、egui の記憶から取り除く
        forget_editor_state(&self.sh.ctx, editor_id(self.docs[idx].id));
        self.docs.remove(idx);
        if self.docs.is_empty() {
            if self.sh.live_windows > 1 {
                // 他のウィンドウがあるなら、最後のタブを閉じたウィンドウも閉じる
                self.w.active = 0;
                self.close_window(&self.sh.ctx.clone());
            } else {
                // 最後のウィンドウは、空のタブを 1 つ残す
                self.new_doc();
            }
            return;
        }
        if idx < self.w.active || self.w.active >= self.docs.len() {
            self.w.active = self.w.active.saturating_sub(1);
        }
        self.w.focus_editor = true;
    }

    /// 文字コードを指定してディスクから読み直す (文字化けの修正用)。
    /// 未保存の編集があるときは、捨ててよいか先に確認する
    fn request_reload(&mut self, enc: Enc) {
        let d = &self.docs[self.w.active];
        if d.path.is_none() {
            self.w.status = "保存されていない文書は再読み込みできません".into();
            return;
        }
        if d.has_unsaved() {
            let id = d.id;
            self.push_modal(Modal::ConfirmReload { id, enc });
        } else {
            self.start_reload(d.id, enc);
        }
    }

    /// ディスクのファイルをもう一度読み込んで、文書を置き換える (読み込み中の内容は変えない)
    fn start_reload(&mut self, id: u64, enc: Enc) {
        let Some(i) = self.index_of(id) else {
            return;
        };
        let Some(path) = self.docs[i].path.clone() else {
            return;
        };
        let pending = self
            .sh
            .loads
            .iter()
            .any(|l| matches!(l.kind, LoadKind::Reload { doc_id, .. } if doc_id == id));
        if pending {
            self.w.status = "読み込み中です".into();
            return;
        }
        let key = fileio::FileKey::of(&path);
        let generation = self.docs[i].generation;
        let known_encrypted = self.docs[i].decrypted;
        self.start_load(
            path,
            key,
            LoadKind::Reload {
                doc_id: id,
                generation,
            },
            Some(enc),
            known_encrypted,
        );
    }

    /// 保存時の文字コードを変更する (文字コード変換)
    fn convert_to(&mut self, enc: Enc) {
        let d = &mut self.docs[self.w.active];
        if d.enc == enc {
            return;
        }
        let from = d.enc.label();
        let (_, lossy) = encoding::encode(&d.text, enc);
        d.enc = enc;
        d.meta_changed();
        d.update_dirty();
        self.w.status = if lossy {
            format!(
                "⚠ {} → {} に変換: この文字コードで表現できない文字があります (保存時に確認します)",
                from,
                enc.label()
            )
        } else {
            format!(
                "{} → {} に変換しました。保存すると反映されます",
                from,
                enc.label()
            )
        };
    }

    fn set_eol(&mut self, eol: Eol) {
        let d = &mut self.docs[self.w.active];
        if d.eol != eol {
            d.eol = eol;
            d.meta_changed();
            d.update_dirty();
            self.w.status = format!(
                "改行コードを {} に変更しました。保存すると反映されます",
                eol.label()
            );
        }
    }

    /// 選択中の Markdown のタブの表示モードを変える。本文・変更あり・Undo の履歴は変えない。
    /// 最後に選んだモードとして設定にも覚える (次に開く Markdown のタブの初期モード)
    fn set_view_mode(&mut self, mode: ViewMode) {
        let d = &mut self.docs[self.w.active];
        if !markdown::is_markdown(d.path.as_deref()) {
            return;
        }
        let (os, op) = (d.shows_source(), d.shows_preview());
        d.view_mode = mode;
        let (ns, np) = (d.shows_source(), d.shows_preview());
        self.w.md_sync.mode_changed(os, op, ns, np);
        self.sh.markdown_view = mode;
        if mode != ViewMode::Preview {
            // ソースの欄を出すので、そこへフォーカスを戻す
            self.w.focus_editor = true;
        }
        self.sh.ctx.request_repaint();
    }

    /// 検索・置換でソースの一致を見せるため、プレビューだけのタブは分割にする
    fn reveal_source(&mut self) {
        let d = &mut self.docs[self.w.active];
        if d.view_mode == ViewMode::Preview && markdown::is_markdown(d.path.as_deref()) {
            d.view_mode = ViewMode::Split;
        }
    }

    /// 検索バーを開く。1行の選択範囲があれば検索語に入れる
    fn open_find(&mut self, ctx: &egui::Context, replace: bool) {
        let d = &self.docs[self.w.active];
        if let Some((s, e)) = editor_sel(ctx, editor_id(d.id)) {
            if s < e {
                let sel: String = d.text.chars().skip(s).take(e - s).collect();
                if !sel.contains('\n') {
                    self.w.find.query = sel;
                }
            }
        }
        if !self.w.find.open {
            self.w.find.show_replace = replace;
        } else if replace {
            self.w.find.show_replace = true;
        }
        self.w.find.open = true;
        self.w.find.focus_query = true;
    }

    /// 次 (forward) / 前の一致を選択し、画面内にスクロールする。
    ///
    /// カーソル位置から文書を直接探す (一致の一覧が上限で打ち切られていても使える)
    fn find_jump(&mut self, ctx: &egui::Context, forward: bool) {
        if self.w.find.query.is_empty() {
            self.open_find(ctx, false);
            self.w.status = "検索語を入力してください".into();
            return;
        }
        let cs = self.w.find.case_sensitive;
        let query = self.w.find.query.clone();
        let d = &mut self.docs[self.w.active];
        let id = editor_id(d.id);
        let (cur_s, cur_e) = editor_sel(ctx, id).unwrap_or((d.cursor_idx, d.cursor_idx));
        let found = if forward {
            search::find_next(&d.text, &query, cs, search::char_to_byte(&d.text, cur_e))
        } else {
            search::find_prev(&d.text, &query, cs, search::char_to_byte(&d.text, cur_s))
        };
        let Some((bs, be)) = found else {
            self.w.status = "見つかりません".into();
            return;
        };
        self.reveal_source();
        let d = &mut self.docs[self.w.active];
        let s = search::byte_to_char(&d.text, bs);
        let e = s + d.text[bs..be].chars().count();
        let doc_id = d.id;
        d.cursor_idx = e;
        d.line_col = line_col(&d.text, e);
        // 何件目かは、覚えている一覧から求める (上限を超える一致は番号を出さない)
        d.ensure_matches(&query, cs);
        let capped = d.find_cache.as_ref().is_some_and(|c| c.capped);
        let nth = search::exact_index(d.matches(), s, e);
        let total = d.matches().len();
        set_editor_sel(ctx, id, s, e);
        self.w.scroll_req = Some((doc_id, s));
        self.w.status = match (nth, capped) {
            (Some(i), false) => format!("{} 件中 {} 件目を選択しました", total, i + 1),
            (Some(i), true) => format!(
                "{} 件目を選択しました ({} 件以上)",
                i + 1,
                with_commas(search::MAX_STORED_MATCHES)
            ),
            (None, _) => "一致を選択しました".into(),
        };
        ctx.request_repaint();
    }

    /// 選択中の一致を置換して次へ進む。
    ///
    /// 仕様 (一致の件数にかかわらず同じ): 選択範囲の文字列そのものが検索語に一致する
    /// (大文字小文字の区別の設定に従う) なら、その選択範囲を置換する。そうでなければ、
    /// 置換せずに次の一致へ移動する。一致の一覧 (件数に上限がある) は参照しないので、
    /// 手で選択した範囲でも、上限を超える件数の文書でも、挙動は変わらない
    fn replace_one(&mut self, ctx: &egui::Context) {
        if self.w.find.query.is_empty() {
            self.w.status = "検索語を入力してください".into();
            return;
        }
        let cs = self.w.find.case_sensitive;
        let query = self.w.find.query.clone();
        let repl = self.w.find.replacement.clone();
        let d = &mut self.docs[self.w.active];
        let id = editor_id(d.id);
        let (sel_s, sel_e) = editor_sel(ctx, id).unwrap_or((d.cursor_idx, d.cursor_idx));
        let bs = search::char_to_byte(&d.text, sel_s);
        let be = search::char_to_byte(&d.text, sel_e);
        let is_match = search::is_exact_match(&d.text, bs, be, &query, cs);
        if !is_match {
            self.find_jump(ctx, true);
            return;
        }
        let new_text = match search::replace_ranges(
            &d.text,
            &[(bs, be)],
            &repl,
            search::MAX_REPLACE_RESULT,
        ) {
            Ok(t) => t,
            Err(e) => {
                self.push_modal(Modal::Info(replace_error_message(&e)));
                return;
            }
        };
        let cur = sel_s + repl.chars().count();
        // 置換後の本文で次の一致を探し、それを選択した状態にする
        let next = search::find_next(&new_text, &query, cs, bs + repl.len()).map(|(nb, ne)| {
            let ts = search::byte_to_char(&new_text, nb);
            (ts, ts + new_text[nb..ne].chars().count())
        });
        let (ts, te) = next.unwrap_or((cur, cur));
        if !replace_text_with_undo(ctx, id, &mut d.text, new_text, (ts, te)) {
            self.push_modal(Modal::Info(replace_error_message(
                &search::ReplaceError::OutOfMemory,
            )));
            return;
        }
        d.edited();
        d.update_dirty();
        d.cursor_idx = te;
        d.line_col = line_col(&d.text, te);
        let doc_id = d.id;
        // Ctrl+Z ですぐ取り消せるよう、編集欄にフォーカスを戻す
        self.w.focus_editor = true;
        self.reveal_source();
        if next.is_some() {
            self.w.scroll_req = Some((doc_id, ts));
        }
        self.w.status = if next.is_some() {
            "1 件置換しました".into()
        } else {
            "1 件置換しました (これ以上の一致はありません)".into()
        };
        ctx.request_repaint();
    }

    /// すべての一致を置換する。
    ///
    /// 一致の一覧は使わず、文書を 2 回走査する (1 回目は件数と置換後の大きさだけを数え、
    /// 上限を超えるときは何も作らずに断る。2 回目で結果を組み立てる)
    fn replace_all_matches(&mut self, ctx: &egui::Context) {
        if self.w.find.query.is_empty() {
            self.w.status = "検索語を入力してください".into();
            return;
        }
        let cs = self.w.find.case_sensitive;
        let (query, repl) = (self.w.find.query.clone(), self.w.find.replacement.clone());
        let d = &mut self.docs[self.w.active];
        let (new_text, n) = match search::replace_all_streaming(
            &d.text,
            &query,
            &repl,
            cs,
            search::MAX_REPLACE_RESULT,
        ) {
            Ok(r) => r,
            Err(e) => {
                self.push_modal(Modal::Info(replace_error_message(&e)));
                return;
            }
        };
        if n == 0 {
            self.w.status = "見つかりません".into();
            return;
        }
        let cur = d.cursor_idx.min(new_text.chars().count());
        if !replace_text_with_undo(ctx, editor_id(d.id), &mut d.text, new_text, (cur, cur)) {
            self.push_modal(Modal::Info(replace_error_message(
                &search::ReplaceError::OutOfMemory,
            )));
            return;
        }
        d.edited();
        d.update_dirty();
        d.cursor_idx = cur;
        d.line_col = line_col(&d.text, cur);
        self.w.focus_editor = true;
        self.reveal_source();
        self.w.status = format!("{} 件を置換しました (Ctrl+Z で元に戻せます)", n);
        ctx.request_repaint();
    }

    /// 文書 `doc` のタブを、並び `order` の中での位置 (いま残っている文書だけで数える) へ動かす。
    /// 選択中の文書は変えない (並びが変わった分だけ位置を直す)。
    ///
    /// 文書の位置 (添字) を持つ状態の扱い:
    /// - 確認の画面 (`Modal`/`Then`)・読み込み (`LoadOrigin`/`PendingLoad`)・`deferred_events`・
    ///   `tab_shown`・閉じる要求・検索の結果は、いずれも文書の id で持つので並べ替えの影響を受けない。
    /// - 念のため、確認の画面が出ている間は並べ替えない (確認の続きは添字を前提に動く保存処理へ
    ///   つながるため、位置が動かないことを保証して安全側に倒す)。
    /// Ctrl+クリック: タブ `id` を複数選択に加える (選択中にする) / 外す。初めての Ctrl+クリックは、
    /// いま選択中のタブも複数選択に入れる。外したのが選択中のタブなら、残りのうち近いタブを選択中にする
    fn toggle_tab_sel(&mut self, id: u64) {
        if !self.w.modals.is_empty() {
            return;
        }
        let Some(i) = self.index_of(id) else {
            return;
        };
        let active_id = self.docs[self.w.active].id;
        // 選択中のタブが複数選択の外なら (新しいタブを開いたなど)、そのタブから選び直す
        if !self.w.tab_sel.contains(&active_id) {
            self.w.tab_sel.clear();
        }
        if self.w.tab_sel.is_empty() {
            self.w.tab_sel.push(active_id);
        }
        if let Some(k) = self.w.tab_sel.iter().position(|d| *d == id) {
            if self.w.tab_sel.len() <= 1 {
                return; // 最後の 1 つは外さない
            }
            self.w.tab_sel.remove(k);
            if id == active_id {
                // 残りのうち、外したタブにいちばん近いもの
                let next = self
                    .w
                    .tab_sel
                    .iter()
                    .filter_map(|d| self.index_of(*d))
                    .min_by_key(|j| j.abs_diff(i));
                if let Some(j) = next {
                    self.w.active = j;
                }
            }
        } else {
            self.w.tab_sel.push(id);
            self.w.active = i;
        }
        if self.w.tab_sel.len() < 2 {
            self.w.tab_sel.clear();
        }
        self.w.focus_editor = true;
    }

    /// Shift+クリック: いま選択中のタブからタブ `id` までを複数選択にし、`id` を選択中にする
    fn range_tab_sel(&mut self, id: u64) {
        if !self.w.modals.is_empty() {
            return;
        }
        let Some(i) = self.index_of(id) else {
            return;
        };
        let a = self.w.active;
        let (lo, hi) = (a.min(i), a.max(i));
        self.w.tab_sel = (lo..=hi).map(|k| self.docs[k].id).collect();
        if self.w.tab_sel.len() < 2 {
            self.w.tab_sel.clear();
        }
        self.w.active = i;
        self.w.focus_editor = true;
    }

    /// タブを並び `order` にする (`Action::ReorderTabs`)
    fn reorder_tabs(&mut self, order: &[u64]) {
        if !self.w.modals.is_empty() {
            return;
        }
        let active_id = self.docs[self.w.active].id;
        let mut k = 0;
        for id in order {
            if let Some(from) = self.index_of(*id) {
                if from != k {
                    self.docs.move_to(from, k);
                }
                k += 1;
            }
        }
        if let Some(i) = self.index_of(active_id) {
            self.w.active = i;
        }
    }

    fn move_tab(&mut self, doc: u64, order: &[u64]) {
        if !self.w.modals.is_empty() {
            return;
        }
        let Some(from) = self.index_of(doc) else {
            return;
        };
        let to = order
            .iter()
            .filter(|d| **d == doc || self.index_of(**d).is_some())
            .position(|d| *d == doc);
        let Some(to) = to.map(|t| t.min(self.docs.len() - 1)) else {
            return;
        };
        if from == to {
            return;
        }
        let active_id = self.docs[self.w.active].id;
        self.docs.move_to(from, to);
        if let Some(i) = self.index_of(active_id) {
            self.w.active = i;
        }
    }

    /// 選択中の文書に対する操作か (宛先の文書を固定して実行するもの)
    fn targets_active(act: &Action) -> bool {
        matches!(
            act,
            Action::Save
                | Action::SaveAs
                | Action::CloseActive
                | Action::NextTab
                | Action::PrevTab
                | Action::Reload(_)
                | Action::Convert(_)
                | Action::SetEol(_)
                | Action::OpenFind(_)
                | Action::FindNext
                | Action::FindPrev
                | Action::ReplaceOne
                | Action::ReplaceAll
                | Action::SetView(_)
                | Action::CycleView
        )
    }

    /// 操作を `owner` (操作を集めた時点の選択中の文書) に対して実行する。
    /// その文書がもう無ければ (閉じられた) 何もしない
    fn run_for(&mut self, ctx: &egui::Context, owner: u64, act: Action) {
        if Self::targets_active(&act) {
            match self.index_of(owner) {
                Some(i) => self.w.active = i,
                None => return,
            }
        }
        self.run(ctx, act);
    }

    fn run(&mut self, ctx: &egui::Context, act: Action) {
        match act {
            Action::RecoverDoc(_)
            | Action::DiscardRecovered(_)
            | Action::RecoverAll
            | Action::DiscardAllRecovered(_)
            | Action::RecoverLater
            | Action::CancelDiscardAll => self.run_recovery(ctx, act),
            Action::OpenFind(replace) => self.open_find(ctx, replace),
            Action::CloseFind => {
                self.w.find.open = false;
                self.w.focus_editor = true;
            }
            Action::FindNext => self.find_jump(ctx, true),
            Action::FindPrev => self.find_jump(ctx, false),
            Action::ReplaceOne => self.replace_one(ctx),
            Action::ReplaceAll => self.replace_all_matches(ctx),
            Action::Format(c) => {
                self.w.format_cmd = Some(c);
                ctx.request_repaint();
            }
            Action::SetView(m) => self.set_view_mode(m),
            Action::CycleView => {
                let d = &self.docs[self.w.active];
                if markdown::is_markdown(d.path.as_deref()) {
                    self.set_view_mode(d.view_mode.next());
                }
            }
            Action::New => self.new_doc(),
            Action::Open => self.open_dialog(),
            Action::Save => {
                self.save_then(ctx, self.w.active, false, Then::None);
            }
            Action::SaveAs => {
                self.save_then(ctx, self.w.active, true, Then::None);
            }
            Action::SelectTab(id) => {
                if let Some(i) = self.index_of(id) {
                    self.w.active = i;
                    self.w.focus_editor = true;
                    self.w.tab_sel.clear();
                }
            }
            Action::ToggleTabSel(id) => self.toggle_tab_sel(id),
            Action::RangeTabSel(id) => self.range_tab_sel(id),
            Action::ReorderTabs(order) => self.reorder_tabs(&order),
            Action::RestoreTabs { order, active } => {
                let modals = std::mem::take(&mut self.w.modals);
                self.reorder_tabs(&order);
                self.w.modals = modals;
                if let Some(i) = active.and_then(|a| self.index_of(a)) {
                    self.w.active = i;
                }
            }
            Action::Close(i) => {
                if i < self.docs.len() {
                    self.request_close(i)
                }
            }
            Action::CloseActive => self.request_close(self.w.active),
            Action::NextTab => {
                self.w.active = (self.w.active + 1) % self.docs.len();
                self.w.focus_editor = true;
                self.w.tab_sel.clear();
            }
            Action::PrevTab => {
                self.w.active = (self.w.active + self.docs.len() - 1) % self.docs.len();
                self.w.focus_editor = true;
                self.w.tab_sel.clear();
            }
            Action::MoveTab { doc, order } => self.move_tab(doc, &order),
            Action::SelectDoc(id) => {
                // 確認の画面が出ている間は選択を変えない (並べ替えも断っている)
                if let Some(i) = self.index_of(id).filter(|_| self.w.modals.is_empty()) {
                    self.w.active = i;
                    self.w.focus_editor = true;
                }
            }
            Action::Exit => self.request(Request::ExitAll),
            Action::Reload(e) => self.request_reload(e),
            Action::Convert(e) => self.convert_to(e),
            Action::SetEol(e) => self.set_eol(e),
            Action::SaveAndClose(id) => {
                self.pop_modal();
                if let Some(i) = self.index_of(id) {
                    self.save_then(ctx, i, false, Then::Close(id));
                }
            }
            Action::DiscardAndClose(id) => {
                self.pop_modal();
                if let Some(i) = self.index_of(id) {
                    self.close_now(i);
                }
            }
            Action::SaveAllAndExit => {
                self.pop_modal();
                self.save_all_and_exit(ctx);
            }
            Action::ExitNow => {
                self.pop_modal();
                self.finish_exit(ctx);
            }
            Action::NewWindow => self.request(Request::NewWindow { from: self.w.id }),
            Action::MoveToNewWindow(doc) => self.request(Request::MoveToNewWindow {
                from: self.w.id,
                doc,
            }),
            Action::MoveToWindow { doc, to } => self.request(Request::MoveToWindow { doc, to }),
            Action::TearOff(doc) => {
                // 切り離しを待たせている間も毎フレーム来るので、同じ要求は重ねない
                let r = Request::TearOff {
                    from: self.w.id,
                    doc,
                };
                if self.sh.drag.is_none() && !self.sh.requests.contains(&r) {
                    self.request(r);
                }
            }
            Action::SaveConfirmed {
                id,
                path,
                then,
                ok,
            } => {
                self.pop_modal();
                if let Some(i) = self.index_of(id) {
                    if self.write_doc(ctx, i, path, then, ok) {
                        self.resume(ctx, then);
                    }
                }
            }
            Action::SaveAsFor(id, then) => {
                self.pop_modal();
                if let Some(i) = self.index_of(id) {
                    self.save_then(ctx, i, true, then);
                }
            }
            Action::ReloadNow(id, enc) => {
                self.pop_modal();
                self.start_reload(id, enc);
            }
            Action::OpenAnyway(path) => {
                self.pop_modal();
                self.open_path_checked(path, true, None);
            }
            Action::OpenAs(path, enc) => {
                self.pop_modal();
                self.open_path_checked(path, true, Some(enc));
            }
            Action::OpenLinkNow(target) => {
                self.pop_modal();
                self.shell_open_link(&target);
            }
            Action::DismissModal => {
                let popped = self.w.modals.pop_front();
                // 通知を閉じるのを待っていた保存の続きを再開する
                if let Some(Modal::Info(m)) = popped {
                    if self.w.after_info.as_ref().is_some_and(|(n, _)| *n == m) {
                        if let Some((_, then)) = self.w.after_info.take() {
                            self.resume(ctx, then);
                        }
                    }
                }
            }
        }
    }

    fn shortcuts(&self, ctx: &egui::Context, acts: &mut Vec<Action>) {
        let cs = Modifiers::COMMAND | Modifiers::SHIFT;
        let c = Modifiers::COMMAND;
        let sc = |m, k| KeyboardShortcut::new(m, k);
        let find_open = self.w.find.open;
        ctx.input_mut(|i| {
            // Shift付きを先に判定する (Ctrl+S が Ctrl+Shift+S にもマッチするため)
            if i.consume_shortcut(&sc(cs, Key::S)) {
                acts.push(Action::SaveAs);
            }
            if i.consume_shortcut(&sc(c, Key::S)) {
                acts.push(Action::Save);
            }
            // Ctrl+N が Ctrl+Shift+N にもマッチするので、Shift 付きを先に判定する
            if i.consume_shortcut(&sc(cs, Key::N)) {
                acts.push(Action::NewWindow);
            }
            if i.consume_shortcut(&sc(c, Key::N)) || i.consume_shortcut(&sc(c, Key::T)) {
                acts.push(Action::New);
            }
            if i.consume_shortcut(&sc(c, Key::O)) {
                acts.push(Action::Open);
            }
            if i.consume_shortcut(&sc(c, Key::W)) {
                acts.push(Action::CloseActive);
            }
            if i.consume_shortcut(&sc(c, Key::F)) {
                acts.push(Action::OpenFind(false));
            }
            if i.consume_shortcut(&sc(c, Key::H)) {
                acts.push(Action::OpenFind(true));
            }
            // Markdown の表示モードの切り替え (編集欄に渡る前に取り除く)
            if i.consume_shortcut(&sc(c, Key::E)) {
                acts.push(Action::CycleView);
            }
            // F3 も Shift 付きを先に判定する
            if i.consume_shortcut(&sc(Modifiers::SHIFT, Key::F3)) {
                acts.push(Action::FindPrev);
            }
            if i.consume_shortcut(&sc(Modifiers::NONE, Key::F3)) {
                acts.push(Action::FindNext);
            }
            if find_open && i.consume_key(Modifiers::NONE, Key::Escape) {
                acts.push(Action::CloseFind);
            }
            if i.consume_shortcut(&sc(Modifiers::CTRL | Modifiers::SHIFT, Key::Tab)) {
                acts.push(Action::PrevTab);
            }
            if i.consume_shortcut(&sc(Modifiers::CTRL, Key::Tab)) {
                acts.push(Action::NextTab);
            }
        });
    }

    fn menu_bar(&mut self, ui: &mut egui::Ui, acts: &mut Vec<Action>) {
        egui::menu::bar(ui, |ui| {
            ui.menu_button("ファイル", |ui| {
                let items: [(&str, &str, fn() -> Action); 7] = [
                    ("新規タブ", "Ctrl+N", || Action::New),
                    ("新しいウィンドウ", "Ctrl+Shift+N", || Action::NewWindow),
                    ("開く...", "Ctrl+O", || Action::Open),
                    ("上書き保存", "Ctrl+S", || Action::Save),
                    ("名前を付けて保存...", "Ctrl+Shift+S", || {
                        Action::SaveAs
                    }),
                    ("タブを閉じる", "Ctrl+W", || Action::CloseActive),
                    ("終了 (すべてのウィンドウ)", "", || Action::Exit),
                ];
                for (i, (label, key, act)) in items.into_iter().enumerate() {
                    if i == 6 {
                        ui.separator();
                    }
                    if ui
                        .add(egui::Button::new(label).shortcut_text(key))
                        .clicked()
                    {
                        acts.push(act());
                        ui.close_menu();
                    }
                }
            });

            let cur = self.docs[self.w.active].enc;
            let has_path = self.docs[self.w.active].path.is_some();
            ui.menu_button("文字コード", |ui| {
                ui.label(format!("現在: {}", cur.label()));
                ui.separator();
                ui.menu_button("文字コード変換 (保存時の文字コード)", |ui| {
                    ui.label("テキストを保ったまま、保存する文字コードを変更します");
                    ui.separator();
                    for e in Enc::all() {
                        if ui.radio(cur == e, e.label()).clicked() {
                            acts.push(Action::Convert(e));
                            ui.close_menu();
                        }
                    }
                });
                ui.add_enabled_ui(has_path, |ui| {
                    ui.menu_button("指定した文字コードで開き直す", |ui| {
                        ui.label("文字化けしたときに使います (ディスクから読み直します。未保存の編集は確認のうえ破棄)");
                        ui.separator();
                        for e in Enc::all() {
                            if ui.radio(cur == e, e.label()).clicked() {
                                acts.push(Action::Reload(e));
                                ui.close_menu();
                            }
                        }
                    });
                });
                ui.separator();
                let cur_eol = self.docs[self.w.active].eol;
                ui.menu_button("改行コード", |ui| {
                    for e in Eol::all() {
                        if ui.radio(cur_eol == e, e.label()).clicked() {
                            acts.push(Action::SetEol(e));
                            ui.close_menu();
                        }
                    }
                });
            });

            ui.menu_button("検索", |ui| {
                let items: [(&str, &str, fn() -> Action); 4] = [
                    ("検索", "Ctrl+F", || Action::OpenFind(false)),
                    ("置換", "Ctrl+H", || Action::OpenFind(true)),
                    ("次を検索", "F3", || Action::FindNext),
                    ("前を検索", "Shift+F3", || Action::FindPrev),
                ];
                for (label, key, act) in items {
                    if ui
                        .add(egui::Button::new(label).shortcut_text(key))
                        .clicked()
                    {
                        acts.push(act());
                        ui.close_menu();
                    }
                }
            });

            let (md_active, md_mode) = {
                let d = &self.docs[self.w.active];
                (markdown::is_markdown(d.path.as_deref()), d.view_mode)
            };
            ui.menu_button("表示", |ui| {
                ui.checkbox(&mut self.sh.wrap, "右端で折り返す");
                ui.checkbox(&mut self.sh.show_line_numbers, "行番号を表示");
                ui.checkbox(&mut self.sh.auto_indent, "自動インデント");
                ui.add_enabled(
                    self.sh.auto_indent,
                    egui::Checkbox::new(&mut self.sh.indent_fullwidth, "全角スペースもインデントにする"),
                );
                ui.checkbox(&mut self.sh.open_in_tab, "他から開いたファイルを今のウィンドウのタブで開く");
                ui.add(egui::Slider::new(&mut self.sh.font_size, 8.0..=40.0).text("文字サイズ"));
                ui.separator();
                let mut dark = ui.ctx().style().visuals.dark_mode;
                if ui.checkbox(&mut dark, "ダークテーマ").changed() {
                    ui.ctx().set_visuals(if dark {
                        egui::Visuals::dark()
                    } else {
                        egui::Visuals::light()
                    });
                }
                // Markdown のタブの表示モード (Markdown でないタブでは無効)
                ui.separator();
                ui.add_enabled_ui(md_active, |ui| {
                    ui.label(egui::RichText::new("Markdown の表示 (Ctrl+E で切り替え)").weak());
                    for m in ViewMode::ALL {
                        if ui.radio(md_active && md_mode == m, m.label()).clicked() {
                            acts.push(Action::SetView(m));
                            ui.close_menu();
                        }
                    }
                });
                // ソースの色分けは全タブ共通の設定 (すぐ反映される)
                ui.checkbox(&mut self.sh.markdown_source_color, "Markdown のソースを色分け");
            });
            self.format_menu(ui, acts);
        });
    }

    /// 「書式」メニュー (プレビューで段落・見出しを編集しているときだけ使える)
    fn format_menu(&mut self, ui: &mut egui::Ui, acts: &mut Vec<Action>) {
        let doc_id = self.docs[self.w.active].id;
        let enabled = self.w.md_edit_info.is_some_and(|(id, _)| id == doc_id);
        ui.menu_button("書式", |ui| {
            ui.add_enabled_ui(enabled, |ui| {
                let items: [(&str, &str, view::FormatCmd); 5] = [
                    ("太字", "Ctrl+B", view::FormatCmd::Bold),
                    ("斜体", "Ctrl+I", view::FormatCmd::Italic),
                    ("取り消し線", "Ctrl+Shift+X", view::FormatCmd::Strike),
                    ("コード", "Ctrl+Shift+C", view::FormatCmd::Code),
                    ("リンク...", "Ctrl+K", view::FormatCmd::Link),
                ];
                for (label, key, c) in items {
                    if ui.add(egui::Button::new(label).shortcut_text(key)).clicked() {
                        acts.push(Action::Format(c));
                        ui.close_menu();
                    }
                }
                ui.separator();
                for n in 0..=6u8 {
                    if ui.add(egui::Button::new(heading_label(n)).shortcut_text(format!("Ctrl+{n}"))).clicked() {
                        acts.push(Action::Format(view::FormatCmd::Heading(n)));
                        ui.close_menu();
                    }
                }
                ui.separator();
                let blocks: [(&str, view::FormatCmd); 6] = [
                    ("箇条書き", view::FormatCmd::Bullet),
                    ("番号付きリスト", view::FormatCmd::Numbered),
                    ("タスク", view::FormatCmd::Task),
                    ("引用", view::FormatCmd::Quote),
                    ("コードブロック", view::FormatCmd::CodeBlock),
                    ("水平線を挿入", view::FormatCmd::Rule),
                ];
                for (label, c) in blocks {
                    if ui.button(label).clicked() {
                        acts.push(Action::Format(c));
                        ui.close_menu();
                    }
                }
            });
        });
    }

    /// Markdown のタブの表示モードの切り替えの帯 (右端にボタンを 3 つ)
    fn mode_bar(&mut self, ui: &mut egui::Ui, acts: &mut Vec<Action>) {
        let cur = self.docs[self.w.active].view_mode;
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            // 右から並べるので、逆順に置く
            for m in ViewMode::ALL.into_iter().rev() {
                if ui.selectable_label(cur == m, m.label()).clicked() {
                    acts.push(Action::SetView(m));
                }
            }
        });
    }

    fn tab_bar(&mut self, ui: &mut egui::Ui, acts: &mut Vec<Action>) {
        // 選択が変わったときだけ、選択中のタブが見えるまでタブの列をスクロールする
        // (Ctrl+Tab でタブが多いとき、選択中のタブが画面の外に出てしまうため)
        let active_id = self.docs[self.w.active].id;
        let scroll_to_active = self.w.tab_shown != Some(active_id);
        // 複数選択 (閉じた・移ったタブは外す。1 つ以下なら選択していないのと同じ)
        {
            let docs = &self.docs;
            self.w.tab_sel.retain(|d| docs.iter().any(|x| x.id == *d));
        }
        // 選択中のタブが複数選択の外 (新しいタブを開いた・別の操作で選んだ) なら、複数選択を解く
        if self.w.tab_sel.len() < 2 || !self.w.tab_sel.contains(&active_id) {
            self.w.tab_sel.clear();
        }
        let multi = self.w.tab_sel.clone();
        // 他のウィンドウのタブをここへドラッグして入れている間、そのタブを枠で目立たせる
        let inserted_doc = self.sh.drag.as_ref().and_then(|s| match s.phase {
            tabdrag::Phase::Inserted { target } if target == self.w.id => Some(s.doc),
            _ => None,
        });
        let inserted_group: Vec<u64> = match (inserted_doc, self.sh.drag.as_ref()) {
            (Some(_), Some(s)) => s.members(),
            _ => Vec::new(),
        };
        // 同じウィンドウの中で並べ替えているタブも、同じ枠で目立たせる
        let reorder_group: Vec<u64> =
            self.w.tab_reorder.as_ref().filter(|r| !r.cancelled).map_or(Vec::new(), |r| r.members());
        // 並べ替えの途中で押された Esc (`Ctl::raw_input_hook` が記録する)
        let reorder_esc = std::mem::take(&mut self.w.reorder_esc);
        let esc_marks = std::mem::take(&mut self.w.esc_marks);
        // 確認の画面が出ているなどで、列が無効のとき: 描画と位置の記録だけ行い、入力から操作を作らない
        let enabled = ui.is_enabled();
        let mut reorder = self.w.tab_reorder.clone();
        let mut press: Option<(u64, usize)> = None;
        // このフレームの主ボタンとポインタの入力を、届いた順に控える (下で順に処理する:
        // 離した後に押し直しても、前の操作に後の押下の修飾・位置を使わない)
        let tab_events: Vec<TabEv> = ui.input(|i| {
            i.events
                .iter()
                .filter_map(|e| match e {
                    egui::Event::PointerMoved(p) => Some(TabEv::Move(*p)),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers,
                    } => Some(if *pressed {
                        TabEv::Press { pos: *pos, cmd: modifiers.command, shift: modifiers.shift }
                    } else {
                        TabEv::Release { pos: *pos, cmd: modifiers.command, shift: modifiers.shift }
                    }),
                    _ => None,
                })
                .collect()
        });
        // 各タブの題名ボタンの範囲と、キーボードなどで (押す・離すイベントなしに) クリックされたタブ
        let mut title_rects: Vec<(u64, egui::Rect)> = Vec::new();
        let mut kb_clicked: Vec<u64> = Vec::new();
        // 離した位置が列の外だったときの切り離しの材料と、並べ替えの操作 (切り離すなら使わない)
        let mut reorder_act: Option<Action> = None;
        let mut drop_open: Option<(u64, usize, usize, egui::Pos2, f32, Vec<u64>)> = None;
        // Esc で取り消した切り離しの待ち (`Request::TearOff`) を取り下げる文書
        let mut cancel_tear: Option<u64> = None;
        let mut restore_sel: Option<Vec<u64>> = None;
        // 右クリックメニューの「別のウィンドウへ移動」の行き先
        let peers: Vec<(WindowId, String)> = self
            .sh
            .peers
            .iter()
            .filter(|(id, _)| *id != self.w.id)
            .cloned()
            .collect();
        let can_split = self.docs.len() > 1;
        let bar_top_left = ui.available_rect_before_wrap();
        // タブの幅: 全タブ同じ。「+」ボタンと隙間を除いた残りを等分する (最大・最小あり)。
        // 横スクロールの中は幅が無限なので、外側の `ui` の幅から決める
        let n_tabs = self.docs.len();
        let spacing_x = ui.spacing().item_spacing.x;
        let button_pad_x = ui.spacing().button_padding.x;
        let text_w = |ui: &egui::Ui, t: &str| -> f32 {
            let font = egui::TextStyle::Button.resolve(ui.style());
            ui.fonts(|f| f.layout_no_wrap(t.to_owned(), font, egui::Color32::WHITE).size().x)
        };
        let plus_w = text_w(ui, " + ") + 2.0 * button_pad_x;
        let close_w = text_w(ui, "×") + 2.0 * button_pad_x;
        let reserved = plus_w + spacing_x * n_tabs as f32 + 2.0;
        let computed = tab_width(n_tabs, ui.available_width(), reserved, TAB_MAX_WIDTH, TAB_MIN_WIDTH);
        // ポインタ (ウィンドウの外では無し)。前のフレームのタブの列・各タブの範囲と突き合わせる
        let pointer = ui.ctx().input(|i| i.pointer.hover_pos());
        let hovering_bar = match (pointer, self.w.bar_local) {
            (Some(p), Some(b)) => b.contains(p),
            _ => false,
        };
        let hovered_tab = pointer.and_then(|p| {
            self.w
                .tab_rects_local
                .iter()
                .find(|(_, r)| r.contains(p))
                .map(|(id, _)| *id)
        });
        // マウスで閉じようとした文書が実際に取り除かれていたら、ここから据え置きを始める
        if self.w.tab_freeze_pending.is_some() {
            let pending = self.w.tab_freeze_pending;
            let present = pending.is_some_and(|(id, _)| self.docs.iter().any(|d| d.id == id));
            let (start, rest) =
                pending_close_step(pending, present, !self.w.modals.is_empty(), n_tabs);
            self.w.tab_freeze_pending = rest;
            if start.is_some() {
                self.w.tab_freeze = start;
            }
        }
        let (tab_w, freeze) = tab_freeze_step(self.w.tab_freeze, n_tabs, hovering_bar, computed);
        self.w.tab_freeze = freeze;
        // タブの列の表示幅が変わったか (ウィンドウの幅の変更など)
        let strip_w = ui.available_width();
        let strip_changed = (strip_w - self.w.tab_strip_w).abs() > 0.5;
        self.w.tab_strip_w = strip_w;
        // マウスで閉じようとした文書の id (× ボタン・中クリック)。あれば幅を据え置く準備をする
        let mut mouse_closed: Option<u64> = None;
        let mut tab_rects_out: Vec<(u64, egui::Rect)> = Vec::new();
        let mut down_out: Option<TabDown> = None;
        let mut title_rects_out: Vec<(u64, egui::Rect)> = Vec::new();
        let mut strip_vis_out: Option<egui::Rect> = None;
        let mut tear_candidate: Option<(u64, usize)> = None;
        // ポインタに付けて描くタブ (文書, つかんだ位置 (点), ポインタの x (点))。同じウィンドウの中の
        // 並べ替えと、別のウィンドウから入れたタブ
        let ppp = ui.ctx().pixels_per_point();
        // (動かしているタブ (並びの順), つかんだタブ, つかんだ位置 (点), ポインタの x (点))
        let drag_ptr: Option<(Vec<u64>, u64, f32, f32)> =
            if let Some(r) = self.w.tab_reorder.as_ref().filter(|r| !r.cancelled) {
                ui.input(|i| i.pointer.interact_pos()).map(|p| (r.members(), r.doc, r.grab_x, p.x))
            } else if let Some(doc) = inserted_doc {
                // つかんだ位置は、このウィンドウのタブの幅に収める (元のタブが広くても。`insert_index_for` と同じ)
                let grab = self.sh.drag.as_ref().map_or(0.0, |s| s.tab_grab).clamp(0.0, tab_w);
                let inner = ui.ctx().input(|i| i.viewport().inner_rect);
                self.sh
                    .sys
                    .cursor_pos()
                    .zip(inner)
                    .map(|(c, inner)| (inserted_group.clone(), doc, grab, c.x / ppp - inner.min.x))
            } else {
                None
            };
        // ポインタに付けて描くのは、タブ 1 つを動かすときだけ (ウィンドウにタブが 1 つしか無ければ、
        // 列の中では動かさない)。複数のタブは、付けて描かずに並びだけを変える
        let n_docs = self.docs.len();
        let float = drag_ptr.clone().filter(|(g, _, _, _)| g.len() == 1 && n_docs > 1);
        let now = ui.input(|i| i.time);
        if drag_ptr.is_some() {
            // 並べ替えの間と、終わった後しばらくは、よけるタブを滑らせる
            self.w.tab_anim_until = now + 0.3;
        }
        let animating = drag_ptr.is_some() || now < self.w.tab_anim_until;
        egui::ScrollArea::horizontal().show(ui, |ui| {
            ui.horizontal(|ui| {
                // タブの列の見えている範囲と、1 つ目のタブの左端 (よける位置の基準。スクロールしても変わらない)
                let vis = ui.clip_rect();
                let origin_x = ui.cursor().min.x;
                // ポインタに付けているタブを列の端で止めている間は、その先へ列をスクロールし続ける
                // (見えていないタブの間へも動かせるように。端より先が無ければ ScrollArea が止める)
                // (タブ 1 つはポインタに付けたタブの端、複数のタブはポインタそのもので見る)
                if let Some((g, _, grab, px)) = drag_ptr.as_ref().filter(|_| n_docs > 1) {
                    let (left, right) = if g.len() == 1 {
                        (px - grab, px - grab + tab_w)
                    } else {
                        (*px - TAB_EDGE_ZONE, *px + TAB_EDGE_ZONE)
                    };
                    let dt = ui.input(|i| i.stable_dt).clamp(0.001, 0.05);
                    let step = TAB_EDGE_SCROLL_SPEED * dt;
                    if right >= vis.right() - 1.0 {
                        ui.scroll_with_delta(egui::vec2(-step, 0.0));
                        ui.ctx().request_repaint();
                    } else if left <= vis.left() + 1.0 {
                        ui.scroll_with_delta(egui::vec2(step, 0.0));
                        ui.ctx().request_repaint();
                    }
                }
                let mut lifted: Vec<egui::epaint::ClippedShape> = Vec::new();
                // ドラッグ中のタブ (id と位置)・ドラッグが終わったか・各タブの範囲
                let mut dragging: Option<(u64, usize)> = None;
                let mut dropped = false;
                let mut tab_rects: Vec<(u64, egui::Rect)> = Vec::new();
                for (i, d) in self.docs.iter().enumerate() {
                    let selected = i == self.w.active;
                    let title = tab_title_job(ui, d.has_unsaved(), &d.title());
                    let stroke = if inserted_group.contains(&d.id) || reorder_group.contains(&d.id) {
                        egui::Stroke::new(2.0, ui.visuals().selection.bg_fill)
                    } else if selected {
                        ui.visuals().widgets.active.bg_stroke
                    } else {
                        egui::Stroke::NONE
                    };
                    let margin_x = 6.0;
                    let frame = egui::Frame::none()
                        .inner_margin(egui::Margin::symmetric(margin_x, 3.0))
                        .rounding(egui::Rounding {
                            nw: 6.0,
                            ne: 6.0,
                            sw: 0.0,
                            se: 0.0,
                        })
                        .fill(if selected {
                            ui.visuals().extreme_bg_color
                        } else if multi.contains(&d.id) {
                            // 複数選択しているタブ (選択中のタブ以外)
                            ui.visuals().selection.bg_fill.gamma_multiply(0.35)
                        } else {
                            ui.visuals().faint_bg_color
                        })
                        .stroke(stroke);
                    // egui の `Frame` は枠の線の太さを外側の幅に入れないので、余白だけを引く
                    let inner_w = (tab_w - 2.0 * margin_x).max(1.0);
                    // 幅が狭いときは、「×」を選択中のタブとポインタの下のタブだけに出す
                    let show_close =
                        tab_w >= TAB_CLOSE_ALWAYS_WIDTH || selected || hovered_tab == Some(d.id);
                    let title_w = if show_close {
                        (inner_w - close_w - spacing_x).max(1.0)
                    } else {
                        inner_w
                    };
                    // 各タブの部品の egui の id は、描く順ではなく文書の id で決める。
                    // 描く順で決まると、タブを取り除いたとき (切り離し・移動) に後ろのタブが
                    // 前のタブの id を引き継ぎ、前のタブの「ボタンを離した」がそのタブに当たって
                    // 並べ替え・選択が起きてしまう。ドラッグの途中で並べ替えたときも、ドラッグ中の
                    // タブの id が変わるとドラッグが途切れる (`keyed_child`)
                    // 見せる位置: ポインタに付けるタブはポインタの位置へ (列の中に収める)、
                    // ほかのタブは並びが変わった位置へ滑らせる
                    let slot_left = ui.cursor().min.x;
                    let anim_id = egui::Id::new(("tab_x", self.w.id, d.id));
                    let floating = float.as_ref().and_then(|(g, lead, grab, px): &(Vec<u64>, u64, f32, f32)| {
                        let k = g.iter().position(|x| *x == d.id)?;
                        let lk = g.iter().position(|x| x == lead).unwrap_or(0);
                        Some((k, lk, g.len(), *grab, *px))
                    });
                    let dx = if let Some((k, lk, n, grab, px)) = floating {
                        // まとめて動かすタブは、つかんだタブの前後に並べて付ける (全体を列の中に収める)
                        let pitch = tab_w + spacing_x;
                        let block_left = floating_block_left(px - grab, lk, n, pitch, tab_w, vis);
                        let left = block_left + k as f32 * pitch;
                        // 離した後は、いまの位置から並びの位置へ滑らせる
                        ui.ctx().animate_value_with_time(anim_id, left - origin_x, 0.0);
                        left - slot_left
                    } else {
                        let rel = slot_left - origin_x;
                        let shown_at =
                            ui.ctx().animate_value_with_time(anim_id, rel, if animating { TAB_SLIDE_SECS } else { 0.0 });
                        shown_at - rel
                    };
                    let shape_start = next_shape(ui);
                    let shown = keyed_child(ui, egui::Id::new(("tab", d.id)), tab_w, |ui| frame.show(ui, |ui| {
                        ui.set_width(inner_w);
                        ui.horizontal(|ui| {
                            // タブのどこをクリックしても選べるよう、題名のボタンを「×」を除いた
                            // 幅いっぱいにする。入りきらない題名は「…」で切る (折り返さない)。
                            // ドラッグで並べ替えるため、クリックとドラッグの両方を受ける
                            // (`selectable_label` はクリックだけ)。egui は少し動かしてから
                            // ドラッグとみなすので、ただのクリックは並べ替えにならない。
                            // 題名は左寄せ (ボタンは文字を囲みの配置 (左右の既定は中央) で置くので、
                            // 左右の配置を左にする)
                            let r = ui
                                .allocate_ui_with_layout(
                                    egui::vec2(title_w, ui.spacing().interact_size.y),
                                    egui::Layout::left_to_right(egui::Align::Center)
                                        .with_main_align(egui::Align::Min),
                                    |ui| {
                                        // 入りきらない題名を「…」で切る。切る幅は、先頭の空きの分を
                                        // 引いておく (egui の切り詰めは先頭の空きを数えないので、
                                        // そのままだとタブが空きの分だけ広がる)
                                        let mut job = title;
                                        job.wrap = egui::text::TextWrapping::truncate_at_width(
                                            (title_w - TAB_TITLE_PAD_X).max(1.0),
                                        );
                                        let galley = ui.fonts(|f| f.layout_job(job));
                                        ui.add(
                                            egui::Button::new(galley)
                                                .selected(selected)
                                                .frame(false)
                                                .min_size(egui::vec2(title_w, 0.0))
                                                .sense(egui::Sense::click_and_drag()),
                                        )
                                    },
                                )
                                .inner;
                            // 切れた題名も分かるよう、ホバーには全文 (無題は題名) を出す
                            let r = match &d.path {
                                Some(p) => r.on_hover_text(p.display().to_string()),
                                None => r.on_hover_text(d.title()),
                            };
                            // 右クリックメニュー: ウィンドウの間でタブを動かす
                            r.context_menu(|ui| {
                                if ui
                                    .add_enabled(can_split, egui::Button::new("新しいウィンドウで開く"))
                                    .clicked()
                                {
                                    acts.push(Action::MoveToNewWindow(d.id));
                                    ui.close_menu();
                                }
                                ui.add_enabled_ui(!peers.is_empty(), |ui| {
                                    ui.menu_button("別のウィンドウへ移動", |ui| {
                                        for (wid, name) in &peers {
                                            if ui.button(name).clicked() {
                                                acts.push(Action::MoveToWindow {
                                                    doc: d.id,
                                                    to: *wid,
                                                });
                                                ui.close_menu();
                                            }
                                        }
                                    });
                                });
                            });
                            // 押下がこの題名ボタンに当たったかは、下で範囲 (と重なった層) から決める。
                            // 押す・離すを伴わないクリック (キーボードの Space・Enter など) は別に控える
                            title_rects.push((d.id, r.rect));
                            // キーボード (フォーカスして Space・Enter) 由来のクリックだけ。
                            // マウスのクリックは、下で押す・離すイベントから処理する
                            if r.fake_primary_click {
                                kb_clicked.push(d.id);
                            }
                            if r.middle_clicked() {
                                acts.push(Action::Close(i));
                                mouse_closed = Some(d.id);
                            }
                            if show_close
                                && ui.small_button("×").on_hover_text("閉じる").clicked()
                            {
                                acts.push(Action::Close(i));
                                mouse_closed = Some(d.id);
                            }
                        });
                    }));
                    let shape_end = next_shape(ui);
                    shift_shapes(ui, shape_start, shape_end, dx);
                    if floating.is_some() {
                        // ポインタに付けるタブは、ほかのタブの上に描く
                        lifted.extend(take_shapes(ui, shape_start, shape_end));
                    }
                    tab_rects.push((d.id, shown.response.rect));
                    if float.as_ref().is_some_and(|f| f.1 == d.id) {
                        // ポインタに付けているタブの並びの位置が見える範囲の外へ出たら、そこまでスクロールする
                        // (列からはみ出すほどタブが多い・まとめたタブが列より広いときも、端まで動かせる)
                        let vis = ui.clip_rect();
                        let r = shown.response.rect;
                        if r.left() < vis.left() - 0.5 || r.right() > vis.right() + 0.5 {
                            shown.response.scroll_to_me(None);
                        }
                    }
                    if selected {
                        // 選択が変わったとき、または列の幅が変わって選択中のタブが見える範囲の
                        // 外に出たときだけスクロールする
                        let vis = ui.clip_rect();
                        let r = shown.response.rect;
                        let outside = r.left() < vis.left() - 0.5 || r.right() > vis.right() + 0.5;
                        if scroll_to_active || (strip_changed && outside) {
                            shown.response.scroll_to_me(None);
                        }
                    }
                }
                // ドラッグ中は、ポインタの位置に合わせてタブの並びをその場で変える (他のタブがよける)。
                // 判定は、他のウィンドウのタブを結合した後のドラッグ (`drag_tick` の `Inserted`) と
                // 同じ: ドラッグしているタブを除いたタブの中央との比較 (`tabdrag::insertion_index`)。
                // タブの幅はそろっているので、入れ替わった直後に同じポインタで元へ戻ることはない
                let present: Vec<u64> = tab_rects.iter().map(|(d, _)| *d).collect();
                // 主ボタンの押下・解放・ポインタの動きを、届いた順に処理する。
                // 解放でいまの押下を終え、押下で新しい押下を記録する (前の押下を終えてから)
                let mut down = self.w.tab_down.take().filter(|d| self.docs.iter().any(|x| x.id == d.doc));
                // Esc の取り消しは、その Esc の時点で押されていた押下 (前のフレームから持ち越した `down`) にだけ付ける。
                // 文書 id では持たない: 取り消した後に同じタブを押し直した新しい押下は、取り消し扱いにしない
                if reorder_esc {
                    if let Some(d) = down.as_mut() {
                        d.esc = true;
                        d.esc_new = true;
                    }
                }
                if let Some(d) = down.as_mut() {
                    if reorder.as_ref().is_some_and(|r| r.cancelled && r.doc == d.doc) {
                        d.esc = true;
                    }
                }
                let mut finished: Vec<(TabDown, egui::Pos2, bool, bool)> = Vec::new();
                let mut button_events = 0usize;
                let no_events: Vec<TabEv> = Vec::new();
                let events = if enabled { &tab_events } else { &no_events };
                for ev in events {
                    // 1 フレームで扱う押下は 1 つだけ (`tab_gesture_split` が、1 つ終わった後の押下から
                    // 後ろを次のフレームへ持ち越す)。万一続いても、終えた後の入力は処理しない
                    if !finished.is_empty() {
                        break;
                    }
                    // 押下の後・解放の前に届いた Esc は、いま押しているタブの取り消し
                    if matches!(ev, TabEv::Press { .. } | TabEv::Release { .. }) {
                        for _ in esc_marks.iter().filter(|m| **m == button_events) {
                            if let Some(d) = down.as_mut() {
                                d.esc = true;
                                d.esc_new = true;
                            }
                        }
                        button_events += 1;
                    }
                    match *ev {
                        TabEv::Move(p) => {
                            if let Some(d) = down.as_mut() {
                                d.moved |= d.pos.distance(p) >= TAB_DRAG_START;
                            }
                        }
                        TabEv::Release { pos, cmd, shift } => {
                            if let Some(mut d) = down.take() {
                                d.moved |= d.pos.distance(pos) >= TAB_DRAG_START;
                                // 取り消した押下の状態は、その押下を離したら終わり (後の押下に残さない)
                                if reorder.as_ref().is_some_and(|r| r.cancelled && r.doc == d.doc) {
                                    reorder = None;
                                }
                                finished.push((d, pos, cmd, shift));
                            }
                        }
                        TabEv::Press { pos, cmd, shift } => {
                            // メニューなど上の層の下・列の外のタブは押したことにしない
                            if reorder.as_ref().is_some_and(|r| r.cancelled) {
                                reorder = None;
                            }
                            let top = ui.ctx().layer_id_at(pos).map_or(true, |l| l == ui.layer_id());
                            down = title_rects
                                .iter()
                                .find(|(_, r)| top && ui.clip_rect().contains(pos) && r.contains(pos))
                                .map(|(doc, _)| TabDown { doc: *doc, pos, ctl: cmd || shift, cmd, moved: false, esc: false, esc_new: false });
                        }
                    }
                }
                if enabled {
                    for _ in esc_marks.iter().filter(|m| **m == button_events) {
                        if let Some(d) = down.as_mut() {
                            d.esc = true;
                            d.esc_new = true;
                        }
                    }
                } else {
                    // 無効になった (確認の画面が出た): 押している途中の操作は終える。
                    // 並べ替えの途中なら元の並びと選択へ戻す (Esc と同じ)
                    down = None;
                    if let Some(r) = reorder.take().filter(|r| !r.cancelled) {
                        acts.push(Action::RestoreTabs { order: r.orig_order.clone(), active: r.orig_active });
                        restore_sel = Some(r.orig_sel.clone());
                        cancel_tear = Some(r.doc);
                    }
                }
                // Esc は、取り消した押下ごとに見る (後の押下への Esc で、先に確定した操作を取り消さない)。
                // 前のフレームから押していたタブへの Esc は `reorder_esc`
                // (文書 id ではなく、押下 (`TabDown`) ごとに決める: 同じタブを押し直しても区別できる)
                let esc_of = |d: &TabDown| -> bool { d.esc_new };
                let mut drag_esc = false;
                if let Some(d) = down.as_mut() {
                    if !ui.input(|i| i.pointer.primary_down()) {
                        // 離したイベントが届かなかった (ウィンドウの外で離したなど): 押下は終わり
                        down = None;
                    } else if let Some(p) = ui.input(|i| i.pointer.latest_pos()) {
                        d.moved |= d.pos.distance(p) >= TAB_DRAG_START;
                    }
                }
                let docs_ref = &self.docs;
                let index_of_doc = |id: u64| docs_ref.iter().position(|x| x.id == id);
                // ドラッグを始めるのは、Ctrl・Shift を押さずに押したタブを、押した位置から
                // `TAB_DRAG_START` 以上動かしたときだけ (egui は長く押しただけでもドラッグとみなす)。
                // 離したときは (まだ始めていなければ) 動いたかどうかで、ドラッグかクリックかを決める
                let is_started = |reorder: &Option<TabReorder>, id: u64| reorder.as_ref().is_some_and(|r| r.doc == id);
                let mut drop_pos: Option<egui::Pos2> = None;
                // 完了した操作の選択は、入力の順に積む (後のクリックが、先のドラッグの選択に負けない)
                let mut pre_selected: Option<u64> = None;
                for (d, rel, rcmd, rshift) in &finished {
                    let Some(i) = index_of_doc(d.doc) else { continue };
                    let id = d.doc;
                    if !dropped && is_started(&reorder, id) {
                        // 始めていたドラッグの終わり
                        dragging = Some((id, i));
                        dropped = true;
                        drag_esc = esc_of(d);
                        drop_pos = Some(*rel);
                    } else if d.esc {
                        // Esc で取り消した押下は、離しても何もしない
                    } else if d.moved {
                        // 動かして離した: ドラッグ (Ctrl・Shift 付きで押したなら何もしない)
                        if !d.ctl && !dropped {
                            dragging = Some((id, i));
                            dropped = true;
                            drag_esc = esc_of(d);
                            drop_pos = Some(*rel);
                            if !is_started(&reorder, id) && active_id != id {
                                acts.push(Action::SelectDoc(id));
                                pre_selected = Some(id);
                            }
                        }
                    } else if *rcmd {
                        // 動かさずに離した: クリック (長く押していても)。Ctrl・Shift は離したときの状態で見る
                        acts.push(Action::ToggleTabSel(id));
                    } else if *rshift {
                        acts.push(Action::RangeTabSel(id));
                    } else {
                        acts.push(Action::SelectTab(id));
                    }
                }
                // 押す・離すを伴わないクリック (キーボード) は、ふつうの選択 (いまの修飾キーで)
                {
                    for id in &kb_clicked {
                        if index_of_doc(*id).is_none() {
                            continue;
                        }
                        let m = ui.input(|i| i.modifiers);
                        if m.command {
                            acts.push(Action::ToggleTabSel(*id));
                        } else if m.shift {
                            acts.push(Action::RangeTabSel(*id));
                        } else {
                            acts.push(Action::SelectTab(*id));
                        }
                    }
                }
                // 押している間: 押したタブ (Esc の取り消しに使う)。動かしたら (Ctrl・Shift なしなら) ドラッグ
                if let Some(d) = down {
                    if let Some(i) = index_of_doc(d.doc) {
                        press = Some((d.doc, i));
                        // 完了した操作 (上で `dragging` に入れたもの) とは別に、いま押している操作を扱う
                        if dragging.is_none() && (!d.esc || esc_of(&d)) {
                            if is_started(&reorder, d.doc) || (!d.ctl && d.moved) {
                                dragging = Some((d.doc, i));
                                drag_esc = esc_of(&d);
                            }
                        }
                    }
                }
                down_out = down.map(|mut d| {
                    d.esc_new = false;
                    d
                });
                let held_esc = down.is_some_and(|d| esc_of(&d));
                title_rects_out = title_rects.clone();
                match dragging {
                    Some((id, from)) => {
                        // ドラッグの始まり (または別のタブのドラッグ): 始めたときの並びを控える
                        if reorder.as_ref().map_or(true, |r| r.doc != id) {
                            // つかんだ位置: 押し始めた位置から、そのタブの左端まで
                            let grab_x = down
                                .filter(|d| d.doc == id)
                                .map(|d| d.pos)
                                .or_else(|| finished.iter().find(|f| f.0.doc == id).map(|f| f.0.pos))
                                .zip(tab_rects.iter().find(|(d, _)| *d == id).map(|(_, r)| *r))
                                .map_or(tab_w / 2.0, |(p, r)| (p.x - r.left()).clamp(0.0, tab_w));
                            // 複数選択の中のタブなら、選択したタブをまとめて動かす
                            let group: Vec<u64> = if multi.contains(&id) {
                                present.iter().copied().filter(|d| multi.contains(d)).collect()
                            } else {
                                Vec::new()
                            };
                            let orig_active = self.docs.get(self.w.active).map(|d| d.id);
                            reorder = Some(TabReorder {
                                doc: id,
                                orig_order: present.clone(),
                                cancelled: false,
                                grab_x,
                                group,
                                orig_active,
                                orig_sel: self.w.tab_sel.clone(),
                            });
                            // ドラッグを始めたら、つかんだタブを選択中にする (複数選択は解かない)
                            if orig_active != Some(id) && pre_selected != Some(id) {
                                acts.push(Action::SelectDoc(id));
                            }
                        }
                        let r = reorder.as_mut().unwrap();
                        let orig = r.orig_index(&present);
                        if drag_esc && !r.cancelled {
                            // Esc: 元の位置へ戻して取り消す (選択はもともと変えていない)。
                            // ボタンを離すまで、並べ替えも切り離しもしない (待たせている切り離しも取り下げる)
                            r.cancelled = true;
                            if r.group.len() > 1 {
                                acts.push(Action::ReorderTabs(r.orig_order.clone()));
                            } else if from != orig {
                                acts.push(Action::MoveTab { doc: id, order: r.orig_order.clone() });
                            }
                            // 選択も、ドラッグを始める前のタブへ
                            if let Some(a) = r.orig_active.filter(|a| *a != id) {
                                acts.push(Action::SelectDoc(a));
                            }
                            // 複数選択も、始める前のものへ (閉じたタブは次のフレームで外れる)
                            restore_sel = Some(r.orig_sel.clone());
                            cancel_tear = Some(id);
                        } else if r.cancelled {
                            // 取り消した後は何もしない
                        } else {
                            // 離したフレームも、離した位置まで並べ替える (離した後に同じ入力の中で
                            // ポインタが動いても、その動きは使わない)
                            let release_pos = if dropped { drop_pos } else { None };
                            let pos = release_pos.or_else(|| ui.input(|i| i.pointer.interact_pos()));
                            let grab_x = r.grab_x;
                            let members = r.members();
                            let n = members.len();
                            let lk = members.iter().position(|x| *x == id).unwrap_or(0);
                            let pitch = tab_w + spacing_x;
                            // 動かしているタブを除いたタブの並び
                            let rest: Vec<u64> = present.iter().copied().filter(|d| !members.contains(d)).collect();
                            let _ = (lk, pitch, origin_x);
                            let to = pos.filter(|_| present.len() > 1).map(|pos| {
                                if n > 1 {
                                    // 複数のタブ: ほかのタブのうち、中央がポインタより左にあるものの数
                                    let others: Vec<(f32, f32)> = tab_rects
                                        .iter()
                                        .filter(|(d, _)| !members.contains(d))
                                        .map(|(_, r)| (r.left(), r.right()))
                                        .collect();
                                    tabdrag::insertion_index(pos.x, &others)
                                } else {
                                    // タブ 1 つ: ポインタに付けて描いているタブ (列の中に収めた位置) が、
                                    // 隣のタブの幅の 6 割まで重なったら入れ替わる
                                    let slots: Vec<(f32, f32)> =
                                        tab_rects.iter().map(|(_, r)| (r.left(), r.right())).collect();
                                    let left = floating_block_left(pos.x - grab_x, 0, 1, pitch, tab_w, vis);
                                    tabdrag::overlap_reorder_index(left, tab_w, &slots, from)
                                }
                            });
                            // 動かした後の並び (他のタブの間の `to` 番目に、動かしているタブを並べて入れる)
                            let order: Vec<u64> = match to {
                                Some(to) => {
                                    let mut o = rest.clone();
                                    let at = to.min(o.len());
                                    o.splice(at..at, members.iter().copied());
                                    o
                                }
                                None => present.clone(),
                            };
                            if order != present {
                                reorder_act = Some(if n > 1 {
                                    Action::ReorderTabs(order.clone())
                                } else {
                                    Action::MoveTab { doc: id, order: order.clone() }
                                });
                            }
                            if dropped {
                                drop_open = drop_pos.map(|p| (id, n, present.len(), p, grab_x, members.clone()));
                            }
                            if !dropped {
                                tear_candidate = Some((id, from));
                            }
                        }
                        if dropped {
                            reorder = None;
                        }
                    }
                    None => {
                        if held_esc {
                            // egui がまだドラッグとみなす前 (押しただけ) の Esc: このタブのドラッグを
                            // 取り消したことにする (この後で動かしても並べ替えない)
                            // (同じ入力でボタンも離されたときは、そのクリックを止めるだけで、状態は残さない:
                            // `TabDown::esc`)
                            if let Some((id, _)) = press {
                                reorder = Some(TabReorder {
                                    doc: id,
                                    orig_order: present.clone(),
                                    cancelled: true,
                                    grab_x: 0.0,
                                    group: Vec::new(),
                                    orig_active: None,
                                    orig_sel: Vec::new(),
                                });
                            }
                        } else if press.map_or(true, |(p, _)| reorder.as_ref().map_or(true, |r| r.doc != p)) {
                            reorder = None;
                        }
                    }
                }
                if ui
                    .button(" + ")
                    .on_hover_text("新規タブ (Ctrl+N)")
                    .clicked()
                {
                    acts.push(Action::New);
                }
                if !lifted.is_empty() {
                    ui.ctx().graphics_mut(|g| {
                        let list = g.entry(ui.layer_id());
                        for c in lifted {
                            list.add(c.clip_rect, c.shape);
                        }
                    });
                }
                tab_rects_out = tab_rects;
                strip_vis_out = Some(vis);
            });
        });
        self.w.tab_shown = Some(active_id);
        self.w.tab_reorder = reorder;
        if let Some(sel) = restore_sel {
            self.w.tab_sel = sel;
        }
        self.w.tab_press = press;
        self.w.tab_down = down_out;
        if let Some(doc) = cancel_tear {
            let wid = self.w.id;
            if self.sh.tear_wait == Some((wid, doc)) {
                self.sh.tear_wait = None;
                self.sh.trace("pending tear-off: cancelled by Esc");
            }
            self.sh.requests.retain(|r| *r != Request::TearOff { from: wid, doc });
        }
        // マウスで閉じたら、ポインタが列から出るまで今の幅を保つ (閉じた後の枚数で比べる)
        // (未保存の確認の画面を経ることがあるので、実際に取り除かれてから始める)
        if let Some(id) = mouse_closed {
            self.w.tab_freeze_pending = Some((id, tab_w));
        }
        // 他のウィンドウとのドラッグ用に、タブの列と各タブの範囲 (点) を控える
        let bar = egui::Rect::from_min_max(
            bar_top_left.min,
            egui::pos2(bar_top_left.max.x, ui.min_rect().max.y),
        );
        self.w.bar_local = Some(bar);
        self.w.tab_rects_local = tab_rects_out;
        self.w.tab_title_rects = title_rects_out;
        self.w.tab_enabled = enabled;
        self.w.strip_vis_local = strip_vis_out;
        // 列の外へ動かして同じ入力で離した: 切り離しの途中を経ていないので、離した位置で新しい
        // ウィンドウに開く (運ぶのがウィンドウのタブの一部のときだけ。元の並びのまま)。
        // 全部のタブ・ほかの切り離しの最中は、並べ替えのまま
        if let Some((id, n, total, p, grab, group_ids)) = drop_open {
            let wid = self.w.id;
            let busy = self.sh.drag.is_some()
                || self.sh.pending_open.is_some()
                || self.sh.tear_wait == Some((wid, id))
                || self.sh.requests.iter().any(|r| matches!(r, Request::TearOff { .. }));
            if enabled && n < total && !busy && !tabdrag::near_strip(p, bar, tabdrag::STRIP_MARGIN) {
                if let Some(inner) = ui.ctx().input(|i| i.viewport().inner_rect) {
                    let cursor = egui::pos2((inner.min.x + p.x) * ppp, (inner.min.y + p.y) * ppp);
                    self.sh.pending_open = Some(PendingOpen { from: wid, doc: id, cursor, grab: Some(grab), group: group_ids });
                    self.sh.ctx.request_repaint_of(egui::ViewportId::ROOT);
                    reorder_act = None;
                }
            }
        }
        if let Some(a) = reorder_act.take() {
            acts.push(a);
        }
        // ドラッグ中のタブが、タブの列から縦に大きく離れた (またはウィンドウの外に出た) ら、
        // ウィンドウから切り離す。カーソルは画面の座標で OS から取る (ウィンドウの外では
        // egui のポインタの位置は当てにならない)
        if let Some((id, _)) = tear_candidate {
            if self.sh.drag.is_none() {
                if let (Some(cur), Some(inner)) = (
                    self.sh.sys.cursor_pos(),
                    ui.ctx().input(|i| i.viewport().inner_rect),
                ) {
                    let ppp = ui.ctx().pixels_per_point();
                    let p = egui::pos2(cur.x / ppp - inner.min.x, cur.y / ppp - inner.min.y);
                    if !tabdrag::near_strip(p, bar, tabdrag::STRIP_MARGIN) {
                        acts.push(Action::TearOff(id));
                    }
                }
            }
        }
    }

    /// 検索・置換バー (開いているときだけ表示)
    /// このフレームのフォーカスの行き先を、どの欄を描くよりも前に一度だけ決める。
    /// 検索欄へ移す指示 (`focus_query`) があれば検索欄 (編集欄への要求は取り下げる)、
    /// なければ編集欄への指示 (`focus_editor`) を選択中の編集欄へ。
    /// 描いている途中で移すと、先に描いた欄と後に描いた欄の両方が同じ入力を受け取ってしまう
    fn apply_focus(&mut self, ctx: &egui::Context) {
        if self.w.find.open && self.w.find.focus_query {
            self.w.find.focus_query = false;
            self.w.focus_editor = false;
            ctx.memory_mut(|m| m.request_focus(find_query_id(self.w.id)));
        } else if std::mem::take(&mut self.w.focus_editor) {
            let id = editor_id(self.docs[self.w.active].id);
            ctx.memory_mut(|m| m.request_focus(id));
        }
    }

    fn find_bar(&mut self, ui: &mut egui::Ui, acts: &mut Vec<Action>) {
        let qid = find_query_id(self.w.id);
        let composing = self.w.ime_guard.composing;
        let segs = self.w.ime_guard.segs.clone();
        // 検索欄にフォーカスがあるときの Enter / Shift+Enter。欄に入力させないよう先に取り除く
        // (Shift を含む組み合わせを先に判定する。consume_key は余分な Shift を無視するため)
        if ui.memory(|m| m.has_focus(qid)) {
            if ui.input_mut(|i| i.consume_key(Modifiers::SHIFT, Key::Enter)) {
                acts.push(Action::FindPrev);
            } else if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter)) {
                acts.push(Action::FindNext);
            }
        }

        // 件数の表示 (文書の検索結果キャッシュと、このフレームの現在位置を使う)
        let has_query = !self.w.find.query.is_empty();
        let label = if has_query {
            let d = &self.docs[self.w.active];
            let capped = d.find_cache.as_ref().is_some_and(|c| c.capped);
            let matches = d.matches();
            if matches.is_empty() {
                "見つかりません".to_owned()
            } else if capped {
                // 上限を超える一致は数えない
                format!("{} 件以上", with_commas(search::MAX_STORED_MATCHES))
            } else {
                let cur = self.w.find_pos.current.unwrap_or(0);
                format!("{} 件中 {} 件目", matches.len(), cur + 1)
            }
        } else {
            String::new()
        };

        // 幅が狭いときは折り返して、ボタンが欄の外に切れないようにする
        ui.horizontal_wrapped(|ui| {
            ui.label("検索:");
            singleline_with_preedit(ui, &mut self.w.find.query, Some(qid), composing, &segs);
            if ui
                .button("▲前")
                .on_hover_text("前を検索 (Shift+F3)")
                .clicked()
            {
                acts.push(Action::FindPrev);
            }
            if ui.button("▼次").on_hover_text("次を検索 (F3)").clicked() {
                acts.push(Action::FindNext);
            }
            ui.checkbox(&mut self.w.find.case_sensitive, "大文字/小文字を区別");
            ui.label(label);
            if ui.small_button("×").on_hover_text("閉じる (Esc)").clicked() {
                acts.push(Action::CloseFind);
            }
        });

        if self.w.find.show_replace {
            ui.horizontal_wrapped(|ui| {
                ui.label("置換:");
                singleline_with_preedit(ui, &mut self.w.find.replacement, None, composing, &segs);
                if ui
                    .button("置換")
                    .on_hover_text("現在の一致を置換して次へ")
                    .clicked()
                {
                    acts.push(Action::ReplaceOne);
                }
                if ui.button("すべて置換").clicked() {
                    acts.push(Action::ReplaceAll);
                }
            });
        }
    }

    fn status_bar(&self, ui: &mut egui::Ui) {
        let d = &self.docs[self.w.active];
        let chars = d.stats.as_ref().map_or(0, |s| s.chars);
        let ver_text = format!("{} v{}", APP_NAME, APP_VERSION);
        let enc_text = d.enc.label().to_string();
        let eol_text = d.eol.label().to_string();
        let mixed_text = format!("改行混在 → {} で保存", d.eol.label());
        let chars_text = format!("{} 文字", chars);
        let lc_text = format!("{} 行, {} 列", d.line_col.0, d.line_col.1);
        // 右側の項目の必要幅を測り、入りきらないときは優先度の低い順 (文字数 → 改行) に隠す
        // (行・列、文字コード、版は常に表示する)
        let font_id = egui::TextStyle::Body.resolve(ui.style());
        let color = ui.visuals().text_color();
        let measure = |text: &str| -> f32 {
            ui.fonts(|f| f.layout_no_wrap(text.to_owned(), font_id.clone(), color).size().x)
        };
        let spacing = ui.spacing().item_spacing.x;
        // 項目と項目の間 = 間隔 + 区切り線 (6px) + 間隔
        let gap = spacing * 2.0 + 6.0;
        let base = measure(&ver_text) + measure(&enc_text) + measure(&lc_text) + gap * 2.0;
        let chars_cost = measure(&chars_text) + gap;
        let mut eol_cost = measure(&eol_text) + gap;
        if d.mixed_eol {
            eol_cost += measure(&mixed_text) + gap;
        }
        // このウィンドウの読み込み中かどうか (左側のスピナーと「読み込み中…」の幅を確保するため、判定より前に求める)
        let loading = self.sh.loads.iter().any(|l| l.window == self.w.id);
        // 左側に確保する幅: 状態メッセージの「…」の分は常に、読み込み中はスピナーと「読み込み中…」の分も足す
        // (右側の項目だけを測って判定すると、狭いときに左側がその分だけ右側へ重なるため)
        let mut left_reserve = measure("…") + spacing;
        if loading {
            left_reserve += ui.spacing().interact_size.y + spacing + measure("読み込み中…") + spacing;
        }
        // 丸め誤差の分の余裕を少し持たせる
        let (show_chars, show_eol) = status_items_to_show(
            ui.available_width() - 4.0 - left_reserve,
            base,
            chars_cost,
            eol_cost,
        );
        // 右側の項目を先に並べ、残りの幅に左側の状態表示を入れる
        // (ウィンドウが狭いときに状態表示が右側へ重ならないよう、入りきらない分は「…」で省略する)
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.weak(ver_text);
            ui.separator();
            ui.label(enc_text);
            ui.separator();
            if show_eol {
                ui.label(eol_text);
                ui.separator();
                if d.mixed_eol {
                    // 読み込み時の改行コードの混在は、保存して統一するまで表示し続ける
                    // (状態表示は他のタブの読み込みなどで書き換わるため)
                    ui.colored_label(ui.visuals().warn_fg_color, mixed_text);
                    ui.separator();
                }
            }
            if show_chars {
                ui.label(chars_text);
                ui.separator();
            }
            ui.label(lc_text);
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                // 右側の項目に重ならないよう、左側は残りの領域で切り取る
                ui.set_clip_rect(ui.max_rect().intersect(ui.clip_rect()));
                // このウィンドウの頼みの読み込みだけを表示する
                if loading {
                    ui.spinner();
                    ui.label("読み込み中…");
                }
                ui.add(egui::Label::new(&self.w.status).truncate());
            });
        });
    }

    /// 中央の欄。Markdown のタブは表示モードに従い、ソース・プレビュー・左右に並べた分割を描く
    /// (Markdown でないタブは常にソースだけ)
    fn editor(&mut self, ui: &mut egui::Ui) {
        let (src, prev) = {
            let d = &mut self.docs[self.w.active];
            let (src, prev) = (d.shows_source(), d.shows_preview());
            if !prev {
                // プレビューを出さないタブは、解析結果を持たない (メモリを空ける)
                d.md = None;
            }
            (src, prev)
        };
        let mut jump = None;
        match (src, prev) {
            (true, true) => {
                // 左右半分ずつ (間に細い線)
                const GAP: f32 = 9.0;
                let full = ui.available_rect_before_wrap();
                let half = ((full.width() - GAP) / 2.0).floor().max(0.0);
                let left = egui::Rect::from_min_size(full.min, egui::vec2(half, full.height()));
                let right = egui::Rect::from_min_max(
                    egui::pos2(full.min.x + half + GAP, full.min.y),
                    full.max,
                );
                let line_x = full.min.x + half + GAP / 2.0;
                ui.painter().vline(
                    line_x,
                    full.y_range(),
                    ui.visuals().widgets.noninteractive.bg_stroke,
                );
                ui.allocate_new_ui(egui::UiBuilder::new().max_rect(left), |ui| {
                    ui.set_clip_rect(left.intersect(ui.clip_rect()));
                    self.source_editor(ui);
                });
                // プレビューは、ソースの編集の後に描く (このフレームの入力を反映した版で解析する)
                ui.allocate_new_ui(egui::UiBuilder::new().max_rect(right), |ui| {
                    ui.set_clip_rect(right.intersect(ui.clip_rect()));
                    jump = self.preview_pane(ui);
                });
            }
            (false, true) => jump = self.preview_pane(ui),
            _ => self.source_editor(ui),
        }
        // 主の側に合わせて、もう一方のスクロール位置を決める (次のフレームで反映する)
        {
            let d = &self.docs[self.w.active];
            if self.w.md_sync.step(&d.text, d.rev, src && prev) {
                ui.ctx().request_repaint();
            }
        }
        if let Some(byte) = jump {
            self.jump_from_preview(ui.ctx(), byte);
        }
    }

    /// プレビューを描く。ブロックがダブルクリックされたら、その原文のバイト位置を返す
    fn preview_pane(&mut self, ui: &mut egui::Ui) -> Option<usize> {
        let now = ui.input(|i| i.time);
        let win = self.w.id;
        let scroll_to = self.w.md_scroll_to.take();
        // 書式の帯 (プレビューの上)。帯がどうなっても、本文は見えている列の幅で組む
        let col_w = ui.available_width();
        self.format_bar(ui);
        ui.set_max_width(col_w);
        let composing = self.w.ime_guard.composing;
        let segs = self.w.ime_guard.segs.clone();
        let format_cmd = self.w.format_cmd.take();
        let d = &mut self.docs[self.w.active];
        let opts = view::ViewOpts {
            font_size: self.sh.font_size,
            base_dir: md_base_dir(d.path.as_deref()),
            scroll_to: scroll_to.clone(),
            set_scroll_y: self.w.md_sync.take_prev_set(d.id),
        };
        // 入力の途中は古い解析結果のまま描き、入力が止まる頃に描き直す
        if let Some(wait) = d.md_refresh(now) {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_secs_f64(wait + 0.01));
        }
        let salt = egui::Id::new(("md_preview", win, d.id));
        let md = d.md.as_ref()?;
        // 本文と解析結果が食い違っている間 (ソースを編集した直後) は、プレビューでは編集しない
        let edit_in = view::EditIn {
            text: &d.text,
            editable: md.rev == d.rev,
            composing,
            segs: &segs,
            format_cmd,
        };
        let out = view::show_edit(ui, &md.doc, &opts, &edit_in, salt);
        self.w.md_sync.note_prev(
            d.id,
            markdown::sync::PrevSnap {
                blocks: out.block_pos.clone(),
                off: out.scroll_y,
                view_h: out.view_h,
                content_h: out.content_h,
                rev: md.rev,
            },
            opts.set_scroll_y.is_some() && scroll_to.is_none(),
        );
        let doc_id = d.id;
        self.w.md_edit_info = out.edit_info.map(|i| (doc_id, i));
        if let Some(line) = out.active_src_line {
            let d = &mut self.docs[self.w.active];
            if d.line_col.0 != line {
                d.line_col = (line, 1);
            }
        }
        if let Some(commit) = out.edit {
            self.apply_preview_edit(ui.ctx(), now, commit);
        }
        if let Some(req) = out.undo_req {
            self.apply_preview_undo(ui.ctx(), now, req);
        }
        if scroll_to.is_some() && !out.scrolled {
            self.w.status = "リンク先の見出しが見つかりません".into();
        }
        if let Some(dest) = out.open_link {
            self.open_md_link(ui.ctx(), &dest);
        }
        out.dblclick_src
    }

    /// プレビューの編集 (段落・見出しの書き換え) を本文へ反映する。
    /// ソースの編集欄の履歴 (Undo) に入れる: 続けて打った文字は 1 つにまとめ、それ以外は区切りにする
    fn apply_preview_edit(&mut self, ctx: &egui::Context, now: f64, commit: view::EditCommit) {
        let d = &mut self.docs[self.w.active];
        if commit.text == d.text {
            return;
        }
        let id = editor_id(d.id);
        let at = commit.at.min(commit.text.len());
        let caret = search::byte_to_char(&commit.text, at);
        let new_range = CCursorRange::one(CCursor::new(caret));
        match commit.kind {
            view::CommitKind::Point => {
                if !replace_text_with_undo(ctx, id, &mut d.text, commit.text, (caret, caret)) {
                    return;
                }
                self.w.md_typing = None;
            }
            view::CommitKind::Typing => {
                let continuing = matches!(self.w.md_typing,
                    Some((doc, rev, t)) if doc == d.id && rev == d.rev && now - t < 1.0);
                let mut state = TextEditState::load(ctx, id).unwrap_or_default();
                if !continuing {
                    // 打ち始めの前の状態を履歴の区切りにする (履歴の中に既にあれば何も足さない)
                    let Some(old) = try_clone(&d.text) else { return };
                    let old_range = state.cursor.char_range().unwrap_or_else(|| CCursorRange::one(CCursor::new(0)));
                    let mut undoer = state.undoer();
                    undoer.add_undo(&(old_range, old));
                    // 新しい編集なので、Undo の後に残っている Redo を捨てる
                    let _ = undoer.redo(&(new_range, String::new()));
                    state.set_undoer(undoer);
                }
                state.cursor.set_char_range(Some(new_range));
                state.store(ctx, id);
                d.text = commit.text;
                let limit = undo_limit(d.text.len());
                ctx.data_mut(|m| {
                    if m.get_temp::<UndoLimit>(id).is_none() {
                        m.insert_temp(id, UndoLimit(limit));
                    }
                });
            }
        }
        self.after_preview_change(ctx, now, caret);
        let d = &self.docs[self.w.active];
        if commit.kind == view::CommitKind::Typing {
            self.w.md_typing = Some((d.id, d.rev, now));
        }
    }

    /// プレビューの Ctrl+Z / Ctrl+Y: ソースの編集欄と同じ履歴で戻す・進める
    fn apply_preview_undo(&mut self, ctx: &egui::Context, now: f64, req: view::UndoReq) {
        let d = &mut self.docs[self.w.active];
        let id = editor_id(d.id);
        let mut state = TextEditState::load(ctx, id).unwrap_or_default();
        let range = state.cursor.char_range().unwrap_or_else(|| CCursorRange::one(CCursor::new(0)));
        let Some(copy) = try_clone(&d.text) else { return };
        let mut undoer = state.undoer();
        let cur = (range, copy);
        let res = match req {
            view::UndoReq::Undo => undoer.undo(&cur).cloned(),
            view::UndoReq::Redo => undoer.redo(&cur).cloned(),
        };
        let Some((r, text)) = res else { return };
        let caret = r.primary.index;
        d.text = text;
        state.set_undoer(undoer);
        state.cursor.set_char_range(Some(r));
        state.store(ctx, id);
        self.w.md_typing = None;
        self.after_preview_change(ctx, now, caret);
    }

    /// プレビューの操作で本文が変わった後の処理 (ソースの編集欄で変わったときと同じ)。
    /// 次のフレームで解析結果が本文に合っているよう、解析し直しを待たずにここで解析する
    fn after_preview_change(&mut self, ctx: &egui::Context, now: f64, caret: usize) {
        let d = &mut self.docs[self.w.active];
        d.edited();
        d.last_edit_at = Some(now);
        d.update_dirty();
        d.cursor_idx = caret;
        d.line_col = line_col(&d.text, caret);
        let id = editor_id(d.id);
        let want = undo_limit(d.text.len());
        if want < recorded_undo_limit(ctx, id) {
            shrink_undo_history(ctx, id, &d.text, want);
        }
        d.md = Some(MdCache { rev: d.rev, doc: markdown::parse(&d.text) });
        ctx.request_repaint();
    }

    /// プレビューの上の書式の帯 (太字・斜体・取り消し線・コード・リンク・段落の種類)。
    /// 列の幅に応じて 3 段階: 全部入る → 文字を外して記号だけ → 入る分だけ並べて残りは「…」の一覧へ
    fn format_bar(&mut self, ui: &mut egui::Ui) {
        let doc_id = self.docs[self.w.active].id;
        let info = self.w.md_edit_info.filter(|(id, _)| *id == doc_id).map(|(_, i)| i);
        let mut pick: Option<u8> = None;
        let mut cmd = None;
        let i = info.unwrap_or_default();
        let cur = i.level.unwrap_or(0);
        // 帯の各項目の幅を測り、どの段階にするかを決める
        let pad_x = ui.spacing().button_padding.x;
        let spacing_x = ui.spacing().item_spacing.x;
        let sep_w = ui.spacing().item_spacing.x * 2.0 + 1.0;
        let measure = |ui: &egui::Ui, idx: usize, t: &str| -> f32 {
            let font = if idx == 3 {
                egui::TextStyle::Monospace.resolve(ui.style())
            } else {
                egui::TextStyle::Button.resolve(ui.style())
            };
            ui.fonts(|f| f.layout_no_wrap(t.to_owned(), font, egui::Color32::WHITE).size().x) + 2.0 * pad_x + 2.0
        };
        let mut full = [0.0f32; BAR_ITEMS];
        let mut compact = [0.0f32; BAR_ITEMS];
        for idx in 0..BAR_ITEMS {
            if idx == BAR_HEADING {
                // コンボは指定の幅に、左右の余白と ▼ の分が足される
                let extra = 2.0 * pad_x + ui.spacing().icon_width + ui.spacing().icon_spacing;
                full[idx] = BAR_COMBO_W_FULL + extra + sep_w;
                compact[idx] = BAR_COMBO_W_COMPACT + extra + sep_w;
            } else {
                let sep = if idx == BAR_HEADING + 1 { sep_w } else { 0.0 };
                full[idx] = measure(ui, idx, bar_label(idx, false)) + sep;
                compact[idx] = measure(ui, idx, bar_label(idx, true)) + sep;
            }
        }
        let more_w = measure(ui, usize::MAX, "…");
        let avail = ui.available_width();
        let (compact_mode, visible) = format_bar_layout(avail, &full, &compact, more_w, spacing_x);
        ui.horizontal(|ui| {
            ui.add_enabled_ui(info.is_some(), |ui| {
                let mut btn = |ui: &mut egui::Ui, label: egui::RichText, on: bool, tip: &str, c: view::FormatCmd| {
                    if ui.add(egui::SelectableLabel::new(on, label)).on_hover_text(tip).clicked() {
                        cmd = Some(c);
                    }
                };
                for idx in 0..visible {
                    if idx == BAR_HEADING {
                        ui.separator();
                        egui::ComboBox::from_id_salt("md_block_kind")
                            .selected_text(if compact_mode { heading_short(cur) } else { heading_label(cur) })
                            .width(if compact_mode { BAR_COMBO_W_COMPACT } else { BAR_COMBO_W_FULL })
                            .show_ui(ui, |ui| {
                                for n in 0..=6u8 {
                                    if ui.selectable_label(cur == n, heading_label(n)).clicked() {
                                        pick = Some(n);
                                    }
                                }
                            });
                        continue;
                    }
                    if idx == BAR_HEADING + 1 {
                        ui.separator();
                    }
                    let label = bar_rich(idx, bar_label(idx, compact_mode));
                    let (on, tip, c) = bar_item(idx, &i);
                    if idx < BAR_HEADING {
                        // コードブロックの編集中は、文字の書式は使えない
                        ui.add_enabled_ui(!i.code_block, |ui| btn(ui, label, on, tip, c));
                    } else {
                        btn(ui, label, on, tip, c);
                    }
                }
                if visible < BAR_ITEMS {
                    ui.menu_button("…", |ui| {
                        for idx in visible..BAR_ITEMS {
                            if idx == BAR_HEADING {
                                ui.menu_button(format!("見出し ({})", heading_label(cur)), |ui| {
                                    for n in 0..=6u8 {
                                        if ui.selectable_label(cur == n, heading_label(n)).clicked() {
                                            pick = Some(n);
                                            ui.close_menu();
                                        }
                                    }
                                });
                                continue;
                            }
                            let (on, tip, c) = bar_item(idx, &i);
                            let enabled = idx >= BAR_HEADING || !i.code_block;
                            let r = ui
                                .add_enabled(enabled, egui::SelectableLabel::new(on, bar_label(idx, false)))
                                .on_hover_text(tip);
                            if r.clicked() {
                                cmd = Some(c);
                                ui.close_menu();
                            }
                        }
                    });
                }
            });
        });
        if let Some(n) = pick {
            cmd = Some(view::FormatCmd::Heading(n));
        }
        if let Some(c) = cmd {
            self.w.format_cmd = Some(c);
            ui.ctx().request_repaint();
        }
    }

    /// プレビューのリンクを Ctrl+クリックで開く。行き先の種類ごとの扱いは `markdown::link::classify`
    fn open_md_link(&mut self, ctx: &egui::Context, dest: &str) {
        use markdown::link::{self, Link};
        let base = md_base_dir(self.docs[self.w.active].path.as_deref());
        let missing = |p: &Path| format!("リンク先が見つかりません: {}", p.display());
        match link::classify(dest, base.as_deref()) {
            Link::Empty => {}
            Link::Web(u) => self.shell_open_link(std::ffi::OsStr::new(&u)),
            Link::Anchor(name) => {
                self.w.md_scroll_to = Some(name);
                ctx.request_repaint();
            }
            Link::Markdown(p) => {
                if p.exists() {
                    self.open_path(p);
                } else {
                    self.w.status = missing(&p);
                }
            }
            Link::Local(p) => {
                if p.exists() {
                    // 相対パスの `/` 区切りが残ると、フォルダーを開けないことがあるので `\` にそろえる
                    let p = std::path::PathBuf::from(p.to_string_lossy().replace('/', "\\"));
                    self.shell_open_link(p.as_os_str());
                } else {
                    self.w.status = missing(&p);
                }
            }
            Link::Executable(p) => {
                if p.exists() {
                    self.push_modal(Modal::ConfirmOpenLink { target: p.into_os_string(), exec: true });
                } else {
                    self.w.status = missing(&p);
                }
            }
            Link::Other(u) => self.push_modal(Modal::ConfirmOpenLink { target: u.into(), exec: false }),
            Link::NeedsBase => {
                self.w.status = "保存していない文書からは、相対パスのリンクを開けません。先に保存してください".into();
            }
        }
    }

    /// Windows の関連付けで開く。失敗したら状態表示に出す
    fn shell_open_link(&mut self, target: &std::ffi::OsStr) {
        if let Err(e) = markdown::link::shell_open(target) {
            self.w.status = format!("{}: {}", target.to_string_lossy(), e);
        }
    }

    /// プレビューのダブルクリック: 原文のその位置へカーソルを移し、ソースの欄で見せる
    /// (プレビューだけのタブは分割にする)
    fn jump_from_preview(&mut self, ctx: &egui::Context, byte: usize) {
        let d = &mut self.docs[self.w.active];
        let mut b = byte.min(d.text.len());
        while !d.text.is_char_boundary(b) {
            b -= 1;
        }
        let c = search::byte_to_char(&d.text, b);
        if d.view_mode == ViewMode::Preview {
            d.view_mode = ViewMode::Split;
        }
        d.cursor_idx = c;
        d.line_col = line_col(&d.text, c);
        let (id, doc_id) = (editor_id(d.id), d.id);
        set_editor_sel(ctx, id, c, c);
        self.w.focus_editor = true;
        self.w.scroll_req = Some((doc_id, c));
        ctx.request_repaint();
    }

    /// ソースの編集欄 (行番号・折り返し・検索の強調・IME・自動インデント)
    fn source_editor(&mut self, ui: &mut egui::Ui) {
        let font = egui::FontId::monospace(self.sh.font_size);
        let wrap = self.sh.wrap;
        let show_ln = self.sh.show_line_numbers;
        let scroll_req = self.w.scroll_req.take();
        // 検索バーが開いていて検索語があるときだけ一致を強調する
        let find_on = self.w.find.open && !self.w.find.query.is_empty();
        let cs = self.w.find.case_sensitive;
        let dark = ui.visuals().dark_mode;
        let composing = self.w.ime_guard.composing;
        let segs = self.w.ime_guard.segs.clone();
        let auto_indent = self.sh.auto_indent;
        let indent_fullwidth = self.sh.indent_fullwidth;
        let d = &mut self.docs[self.w.active];
        let id = editor_id(d.id);
        // 自動インデント付きの改行 (egui の TextEdit が処理する前に Enter を取り除いて挿入する)
        if auto_indent && !composing {
            let deferred = apply_auto_indent(ui.ctx(), id, &d.text, indent_fullwidth, markdown::is_markdown(d.path.as_deref()));
            if !deferred.is_empty() {
                // 本文を書き換える入力の後ろの Enter は、次のフレームで (更新後の本文で) 処理する。
                // (`raw_input_hook` がすでに持ち越していれば、その前に処理する分として前へ足す)
                let mut deferred = deferred;
                if let Some((_, later)) = self.w.deferred_events.take() {
                    deferred.extend(later);
                }
                self.w.deferred_events = Some((Some(d.id), deferred));
                ui.ctx().request_repaint();
            }
        }
        if find_on {
            // 文書や検索語が変わったときだけ一致を数え直す
            d.ensure_matches(&self.w.find.query, cs);
        }
        // 行数は版が変わったときだけ数え直す
        let (_, line_count) = d.stats();
        // 以降は欄ごとに独立して借りる (本文を TextEdit に渡しながら、キャッシュも更新するため)
        let Doc {
            text,
            find_cache,
            row_lines,
            cursor_idx,
            line_col: line_col_pos,
            id: doc_id,
            path: doc_path,
            rev: doc_rev,
            ..
        } = &mut *d;
        let doc_id = *doc_id;
        let doc_rev = *doc_rev;
        // Markdown のソースの色分け (設定が有効な Markdown のタブだけ)
        let md_color_on = self.sh.markdown_source_color && markdown::is_markdown(doc_path.as_deref());
        let is_md = markdown::is_markdown(doc_path.as_deref());
        let md_cache = &mut self.w.md_src_color;
        let find_cache = if find_on { find_cache.as_ref() } else { None };
        let byte_ranges: &[(usize, usize)] = find_cache.map_or(&[], |c| c.byte_ranges.as_slice());
        // 選択がちょうど一致箇所と同じなら、それを「現在の一致」として濃く表示する
        // (このフレームの最初に求めた値。件数の表示と共有する)
        let exact = if find_on { self.w.find_pos.exact } else { None };
        let colors = match_colors(dark);

        // 行番号の桁数 (行数は改行の数から求める)
        let digits = line_count.to_string().len();
        let cur_line = line_col_pos.0;

        let mut scroll = if wrap {
            egui::ScrollArea::vertical()
        } else {
            egui::ScrollArea::both()
        };
        // 分割のスクロール位置の同期 (一致箇所へのスクロールの要求があるときは、そちらを優先する)
        let src_set = self.w.md_sync.take_src_set(doc_id).filter(|_| scroll_req.is_none_or(|(r, _)| r != doc_id));
        if let Some(y) = src_set {
            scroll = scroll.vertical_scroll_offset(y);
        }
        let mut caret_state = (0usize, false);
        let changed = ui.horizontal_top(|ui| {
            // 行番号の欄はスクロール領域の「外」に置く。横スクロールしても左端に固定され、
            // 縦位置だけを本文 (galley) の位置に合わせて描く
            let gutter = if show_ln {
                let char_w = ui.fonts(|f| f.glyph_width(&font, '0'));
                let width = char_w * digits as f32 + GUTTER_PAD;
                let height = ui.available_height();
                Some(
                    ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover())
                        .0,
                )
            } else {
                None
            };
            let shown = scroll
                .id_salt(("scroll", doc_id))
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    // この描画で何回目のレイアウトか。egui の TextEdit は、描画の最初に 1 回
                    // (編集前の本文で) レイアウトし、入力で本文が変わった場合だけもう一度
                    // (編集後の本文で) レイアウトする。版番号 (rev) は描画の後で上げるので、
                    // 検索結果 (編集前の本文の位置) の強調ができるのは 1 回目だけ。
                    // 2 回目は本文が変わっているため、強調しない。
                    //
                    // 結果 (galley) は自前で使い回さず、毎回 egui の `Fonts::layout_job` に任せる。
                    // egui は文字の描画用の画像 (フォントアトラス) を作り直すことがあり、その後は
                    // 古い galley の文字の位置情報が無効になる。egui 自身のキャッシュは
                    // それを考慮しているので、そちらに任せる
                    let calls = std::cell::Cell::new(0u32);
                    let mut layouter = |ui: &egui::Ui, s: &str, wrap_width: f32| {
                        let first = calls.get() == 0;
                        calls.set(calls.get() + 1);
                        let text_color = ui.visuals().text_color();
                        let mut job = egui::text::LayoutJob::simple(
                            s.to_owned(),
                            font.clone(),
                            text_color,
                            if wrap { wrap_width } else { f32::INFINITY },
                        );
                        // Markdown の色 (文字色だけ。字体・大きさは変えない)。版番号は描画の後で
                        // 上げるので、使い回せるのは 1 回目だけ (2 回目は編集後の本文でその場で求める)
                        let md_fg = if md_color_on {
                            md_source_colors(
                                md_cache,
                                ui.ctx(),
                                doc_id,
                                first.then_some(doc_rev),
                                s,
                                ui.visuals(),
                            )
                        } else {
                            None
                        };
                        let search = first && !byte_ranges.is_empty();
                        if let Some(fg) = md_fg.as_deref().filter(|v| !v.is_empty() || search) {
                            // 検索の一致の背景は、そのまま重ねる
                            let bg: Vec<(std::ops::Range<usize>, egui::Color32)> = if search {
                                byte_ranges
                                    .iter()
                                    .enumerate()
                                    .map(|(i, &(a, b))| (a..b, if Some(i) == exact { colors.1 } else { colors.0 }))
                                    .collect()
                            } else {
                                Vec::new()
                            };
                            job.sections = merge_color_sections(s, &font, text_color, fg, &bg);
                        } else if search {
                            let sections = highlight_sections(
                                s, &font, text_color, byte_ranges, exact, colors,
                            );
                            if !sections.is_empty() {
                                job.sections = sections;
                            }
                        }
                        // 折り返しの 2 行目以降は、行頭のインデントの幅だけ右へずらして描く
                        ui.fonts(|f| if wrap { hang_wrapped_lines(f, job, is_md) } else { f.layout_job(job) })
                    };
                    let old_fill = hide_selection_fill(ui, composing);
                    let fill_slot = reserve_preedit_slot(ui);
                    let out = egui::TextEdit::multiline(&mut *text)
                        .id(id)
                        .frame(false)
                        .lock_focus(true)
                        .desired_width(if wrap {
                            ui.available_width()
                        } else {
                            f32::INFINITY
                        })
                        .min_size(ui.available_size())
                        .layouter(&mut layouter)
                        .show(ui);
                    ui.visuals_mut().selection.bg_fill = old_fill;
                    paint_preedit_for(ui, &out, composing, &segs, old_fill, fill_slot);
                    let changed = out.response.changed();
                    let gy0 = out.galley_pos.y - ui.max_rect().min.y;
                    if let Some(cr) = out.cursor_range {
                        let idx = cr.primary.ccursor.index;
                        caret_state = (idx, idx != *cursor_idx || changed);
                        if idx != *cursor_idx || changed {
                            *cursor_idx = idx;
                            *line_col_pos = line_col(text, idx);
                        }
                    }

                    // 一致箇所を画面内に表示する (折り返し後の位置を含めて galley から求める)
                    if let Some((req_id, idx)) = scroll_req {
                        if req_id == doc_id {
                            let rect = out
                                .galley
                                .pos_from_ccursor(CCursor::new(idx))
                                .translate(out.galley_pos.to_vec2());
                            ui.scroll_to_rect(rect, Some(egui::Align::Center));
                        }
                    }

                    (out.galley.clone(), out.galley_pos, changed, gy0)
                });
            let (galley, galley_pos, changed, gy0) = shown.inner;
            self.w.md_sync.note_src(
                doc_id,
                markdown::sync::SrcSnap {
                    galley: galley.clone(),
                    gy0,
                    off: shown.state.offset.y,
                    view_h: shown.inner_rect.height(),
                    content_h: shown.content_size.y,
                    caret: caret_state.0,
                },
                src_set.is_some(),
                caret_state.1,
            );

            // 行番号: 論理行の先頭の行 (折り返しの 2 行目以降は番号を付けない) にだけ描く。
            // 見えている行から描く (表示行の先頭からたどらない)
            if let Some(g) = gutter {
                let painter = ui.painter_at(g);
                painter.rect_filled(g, 0.0, ui.visuals().faint_bg_color);
                let weak = ui.visuals().weak_text_color();
                let strong = ui.visuals().strong_text_color();
                let lines = row_lines_for(row_lines, &galley);
                let first = first_visible_row(&galley, galley_pos.y, g.top());
                for i in first..galley.rows.len() {
                    let row = &galley.rows[i];
                    let y = galley_pos.y + row.rect.min.y;
                    if y > g.bottom() {
                        break; // 以降は画面の下 (描く必要なし)
                    }
                    let line_no = lines[i];
                    let line_start = i == 0 || lines[i - 1] != line_no;
                    if line_start {
                        let color = if line_no as usize == cur_line {
                            strong
                        } else {
                            weak
                        };
                        painter.text(
                            egui::pos2(g.right() - GUTTER_PAD / 2.0, y),
                            egui::Align2::RIGHT_TOP,
                            line_no.to_string(),
                            font.clone(),
                            color,
                        );
                    }
                }
            }
            changed
        })
        .inner;
        if changed {
            // 版を上げ、保存済みの内容と比べて変更あり (dirty) を更新する。
            // キャッシュは版で判定するので、次の描画で作り直される
            d.edited();
            d.last_edit_at = Some(ui.input(|i| i.time));
            d.update_dirty();
            // 文書が大きくなって履歴の件数の段階が下がったら、履歴を作り直す
            let want = undo_limit(d.text.len());
            if want < recorded_undo_limit(ui.ctx(), id) {
                shrink_undo_history(ui.ctx(), id, &d.text, want);
            }
            ui.ctx().request_repaint();
        }
    }
}

/// 書式の帯の項目の数。0..=4 が文字の書式 (B / I / S / <> / リンク)、5 が見出しのコンボ、6.. がブロックのボタン
const BAR_ITEMS: usize = 12;
const BAR_HEADING: usize = 5;
const BAR_COMBO_W_FULL: f32 = 80.0;
const BAR_COMBO_W_COMPACT: f32 = 56.0;

/// 書式の帯の項目の表記。`compact` は記号だけの表記
fn bar_label(idx: usize, compact: bool) -> &'static str {
    const FULL: [&str; BAR_ITEMS] =
        ["B", "I", "S", "<>", "リンク", "", "• 箇条書き", "1. 番号付き", "☑ タスク", "❝ 引用", "{ } コード", "― 水平線"];
    const SHORT: [&str; BAR_ITEMS] = ["B", "I", "S", "<>", "リンク", "", "•", "1.", "☑", "❝", "{ }", "―"];
    if compact { SHORT[idx] } else { FULL[idx] }
}

fn bar_rich(idx: usize, t: &str) -> egui::RichText {
    let r = egui::RichText::new(t);
    match idx {
        0 => r.strong(),
        1 => r.italics(),
        2 => r.strikethrough(),
        3 => r.monospace(),
        _ => r,
    }
}

/// 書式の帯の項目の (選択中か, ホバーの説明, 出す指示)
fn bar_item(idx: usize, i: &view::EditInfo) -> (bool, &'static str, view::FormatCmd) {
    use view::FormatCmd as C;
    match idx {
        0 => (i.strong, "太字 (Ctrl+B)", C::Bold),
        1 => (i.emph, "斜体 (Ctrl+I)", C::Italic),
        2 => (i.strike, "取り消し線 (Ctrl+Shift+X)", C::Strike),
        3 => (i.code, "コード (Ctrl+Shift+C)", C::Code),
        4 => (i.link, "リンク (Ctrl+K)", C::Link),
        6 => (i.list == Some(false) && !i.task, "箇条書き (もう一度押すと本文に戻る)", C::Bullet),
        7 => (i.list == Some(true), "番号付きリスト (もう一度押すと本文に戻る)", C::Numbered),
        8 => (i.task, "タスク (チェックボックスつきの項目)", C::Task),
        9 => (i.quote, "引用 (もう一度押すと本文に戻る)", C::Quote),
        10 => (i.code_block, "コードブロック (もう一度押すと本文に戻る)", C::CodeBlock),
        _ => (false, "水平線を挿入", C::Rule),
    }
}

/// 書式の帯の段階を決める。戻り値は (記号だけにするか, 並べる項目の数)。
/// `full` / `compact` は各項目 (区切り線の分を含む) の幅、`more_w` は「…」ボタンの幅、`spacing` は項目の間隔。
/// 全部入るなら (false, 全部)、記号だけなら入るなら (true, 全部)、入らなければ (true, 入る分)
/// で、残りは「…」の一覧に回す (右の項目から順に)
fn format_bar_layout(avail: f32, full: &[f32], compact: &[f32], more_w: f32, spacing: f32) -> (bool, usize) {
    let total = |w: &[f32]| w.iter().map(|x| x + spacing).sum::<f32>();
    if total(full) <= avail {
        return (false, full.len());
    }
    if total(compact) <= avail {
        return (true, compact.len());
    }
    let mut used = more_w + spacing;
    let mut n = 0;
    for w in compact {
        if used + w + spacing > avail {
            break;
        }
        used += w + spacing;
        n += 1;
    }
    (true, n)
}

/// 見出しの種類の短い表記 (コンボの幅が狭いとき)
fn heading_short(level: u8) -> String {
    if level == 0 {
        "本文".to_string()
    } else {
        format!("H{level}")
    }
}

/// 段落の種類の表示名 (0 は本文)
fn heading_label(level: u8) -> String {
    if level == 0 {
        "本文".to_string()
    } else {
        format!("見出し {level}")
    }
}

/// 3 桁ごとにカンマで区切った数 (例: 100000 → "100,000")
fn with_commas(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// 置換できなかった理由の説明
fn replace_error_message(e: &search::ReplaceError) -> String {
    match e {
        search::ReplaceError::TooLarge => format!(
            "置換後のサイズが上限 ({} MiB) を超えるため、置換できません。
(文書は変更されていません)",
            search::MAX_REPLACE_RESULT / (1024 * 1024)
        ),
        search::ReplaceError::OutOfMemory => {
            "メモリが足りないため、置換できません。
(文書は変更されていません)".to_string()
        }
    }
}

/// galley の各表示行の論理行番号。galley が変わったときだけ作り直す
fn row_lines_for<'a>(cache: &'a mut Option<RowLines>, galley: &Arc<egui::Galley>) -> &'a [u32] {
    let fresh = matches!(cache, Some(c) if Weak::ptr_eq(&c.galley, &Arc::downgrade(galley)));
    if !fresh {
        *cache = Some(RowLines {
            galley: Arc::downgrade(galley),
            lines: row_line_numbers(galley.rows.iter().map(|r| r.ends_with_newline)),
        });
    }
    cache.as_ref().map_or(&[], |c| c.lines.as_slice())
}

/// 入力された文字列・貼り付けた文字列の改行を LF に統一する。
///
/// egui-winit は貼り付けの CRLF だけを LF にするため、単独の CR (古い Mac 形式など) が
/// 本文に入り込むことがある。本文の内部表現は LF だけなので、入り口で揃える
fn normalize_text_events(events: &mut [egui::Event]) {
    for e in events {
        if let egui::Event::Text(s) | egui::Event::Paste(s) = e {
            if s.contains('\r') {
                *s = encoding::normalize_eol(std::mem::take(s));
            }
        }
    }
}

fn line_col(text: &str, char_idx: usize) -> (usize, usize) {
    let mut line = 1;
    let mut col = 1;
    for c in text.chars().take(char_idx) {
        if c == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

impl Ctl<'_> {
    /// このウィンドウの入力 (`raw_input`) をフレームの前に整える (`Host::raw_input_hook` から)
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        // 運搬中の Esc の押下を、ドラッグ単位で記録する (運搬ウィンドウがフォーカスを持たなくても、
        // フォーカスのあるどのウィンドウが受け取ってもよい)
        // ドラッグの取り消しとして使う Esc (移動ループがまだ無い間のもの) は、通常のショートカット
        // (検索バーを閉じるなど) には渡さない。移動ループが動いている間の Esc は OS が取り消すので、
        // 従来どおり
        let is_esc_press = |e: &egui::Event| matches!(e, egui::Event::Key { key: Key::Escape, pressed: true, .. });
        self.w.esc_marks.clear();
        let is_esc_release = |e: &egui::Event| matches!(e, egui::Event::Key { key: Key::Escape, pressed: false, .. });
        // ポーリングで取り消した Esc の、離されるまでの押下イベントは渡さない (次の独立した Esc は通す)
        if self.sh.esc_consumed {
            let mut dropped = false;
            let mut consumed = true;
            raw_input.events.retain(|e| {
                if is_esc_press(e) {
                    if consumed {
                        dropped = true;
                        return false;
                    }
                } else if is_esc_release(e) {
                    consumed = false;
                }
                true
            });
            // 離された (イベントを見た・押下の無い入力で、キーがもう押されていない)
            if !consumed || (!dropped && !self.sh.sys.escape_down()) {
                self.sh.esc_consumed = false;
            }
        }
        // ドラッグを取り消す Esc: その時点で主ボタンを押している間に届いた Esc 押下だけ
        // (解放が先なら、ドロップが先に確定したので、その後の Esc は取り消しではない)。
        // 押している状態は、その Esc の前に届いた最後の主ボタンのイベントで決める
        // (無ければ、前のフレームから押している状態)。同じ入力の中で押されたタブも含める
        let primary: Vec<Option<(bool, egui::Pos2)>> = raw_input
            .events
            .iter()
            .map(|e| match e {
                egui::Event::PointerButton { button: egui::PointerButton::Primary, pressed, pos, .. } => {
                    Some((*pressed, *pos))
                }
                _ => None,
            })
            .collect();
        // タブが受け付ける押下か (`tab_bar` の押下の判定と同じ条件: 列が有効・列の表示範囲の内・
        // その位置の最前面の層が列の層 (メニューなどが重なっていない))
        let in_title = |p: egui::Pos2| {
            self.w.tab_enabled
                && self.w.strip_vis_local.is_some_and(|v| v.contains(p))
                && !self.w.tab_covers.iter().any(|r| r.contains(p))
                && self.w.tab_title_rects.iter().any(|(_, r)| r.contains(p))
        };
        let carrying = matches!(self.sh.drag.as_ref().map(|d| d.phase), Some(tabdrag::Phase::Carrying { .. }))
            && !self.sh.drag.as_ref().is_some_and(|d| d.native_seen)
            && !self.sh.sys.in_move_size();
        // 同じウィンドウの中でタブを並べ替えている途中の Esc: 元の位置へ戻して取り消す (`tab_bar`)。
        // 切り離しの取り消しと同じく、取り消しに使った Esc は検索バーなどへ渡さない
        // (egui がまだドラッグとみなす前の、タブを押しているだけの間の Esc も含める。ドラッグの成立と
        // Esc が同じ入力に届くことがある)
        let reordering_prior = self.sh.drag.is_none()
            && match &self.w.tab_reorder {
                Some(r) => !r.cancelled && self.index_of(r.doc).is_some(),
                None => self.w.tab_press.is_some_and(|(d, _)| self.index_of(d).is_some()),
            };
        let prior = self.sh.drag.is_some() || reordering_prior;
        // 前のフレームから持ち越した入力 (この後で、今回の入力の前へ戻される) の中の、最後の主ボタンの
        // イベント。今回の Esc は、これより後に届いたものとして判定する
        let deferred_last: Option<(bool, egui::Pos2)> = self
            .w
            .deferred_events
            .as_ref()
            .filter(|(doc_id, _)| {
                doc_id.map_or(true, |id| {
                    self.docs.get(self.w.active).is_some_and(|d| d.id == id) && self.w.editor_focused
                })
            })
            .and_then(|(_, ev)| {
                ev.iter().rev().find_map(|e| match e {
                    egui::Event::PointerButton { button: egui::PointerButton::Primary, pressed, pos, .. } => {
                        Some((*pressed, *pos))
                    }
                    _ => None,
                })
            });
        // 各 Esc 押下について、(取り消しか, その前の主ボタンのイベントの数)
        let mut esc_info: Vec<(usize, bool, usize)> = Vec::new();
        for (k, e) in raw_input.events.iter().enumerate() {
            if !is_esc_press(e) {
                continue;
            }
            let before: Vec<(bool, egui::Pos2)> = primary[..k].iter().flatten().copied().collect();
            let held = match before.last() {
                // 同じ入力の中で押した: ドラッグの運搬中か、タブの題名の上で押したとき
                Some((true, pos)) => self.sh.drag.is_some() || (self.sh.drag.is_none() && in_title(*pos)),
                Some((false, _)) => false,
                None => match deferred_last {
                    Some((pressed, pos)) => pressed && (self.sh.drag.is_some() || in_title(pos)),
                    None => prior,
                },
            };
            esc_info.push((k, held, before.len()));
        }
        let cancel_esc = |k: usize, _e: &egui::Event| esc_info.iter().any(|(i, held, _)| *i == k && *held);
        let has_cancel_esc = esc_info.iter().any(|(_, held, _)| *held);
        let reordering = reordering_prior
            || (self.sh.drag.is_none()
                && esc_info.iter().any(|(_, held, n)| *held && (*n > 0 || deferred_last.is_some())));
        if has_cancel_esc && reordering {
            for (_, held, n) in &esc_info {
                if *held {
                    if *n == 0 && deferred_last.is_none() {
                        self.w.reorder_esc = true;
                    } else {
                        self.w.esc_marks.push(*n);
                    }
                }
            }
        }
        if has_cancel_esc && (self.sh.drag.is_some() || reordering) {
            if self.sh.drag.is_some() {
                self.sh.esc_seen = true;
            }
            if carrying || reordering {
                let mut k = 0;
                raw_input.events.retain(|e| {
                    let keep = !cancel_esc(k, e);
                    k += 1;
                    keep
                });
                // 取り消しに使った Esc を押し続けても (キーリピート)、離されるまでは渡さない
                // (ポーリングで取り消した場合と同じ仕組み)。同じ入力に解放が続いていれば、残さない
                if !raw_input.events.iter().any(is_esc_release) {
                    self.sh.esc_consumed = true;
                }
            }
        }
        // タブを切り離すと、このウィンドウはマウスの取り込みを失い、ボタンを離した通知が
        // 来なくなる。egui の「押されたまま」の状態を、離した通知で終わらせる
        if std::mem::take(&mut self.w.synth_release) {
            raw_input.events.push(egui::Event::PointerButton {
                pos: self.w.pointer_pos.unwrap_or(egui::Pos2::ZERO),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: raw_input.modifiers,
            });
            ctx.request_repaint_of(self.w.viewport);
        }
        normalize_text_events(&mut raw_input.events);
        // このフレームで届いた入力はすべて未整理 (`ImeGuard` を通していない)。持ち越した入力のうち、
        // タブの操作の区切りで持ち越した分 (`deferred_raw`) も未整理。それ以外 (自動インデントなどで
        // 持ち越した分) は、届いたときに整理済み
        let mut raw_tail = raw_input.events.len();
        // 前のフレームで持ち越した入力 (自動インデントの Enter など) を先頭へ戻す。
        // 宛先の文書がもう選択中・フォーカス中でなければ (タブの切り替えなど)、
        // 別の文書へ入力が流れ込むのを避けて捨てる
        if let Some((doc_id, deferred)) = self.w.deferred_events.take() {
            let still_target = doc_id.map_or(true, |doc_id| {
                self.docs.get(self.w.active).is_some_and(|d| d.id == doc_id) && self.w.editor_focused
            });
            if still_target {
                // 持ち越した入力の主ボタンのイベントの分だけ、今回の Esc の印は後ろへずれ、
                // 持ち越した入力の印は先頭へ付く
                let d0 = deferred.iter().filter(|e| is_primary_button(e)).count();
                for m in self.w.esc_marks.iter_mut() {
                    *m += d0;
                }
                let carried = std::mem::take(&mut self.w.deferred_marks);
                self.w.esc_marks.splice(0..0, carried);
                raw_tail += self.w.deferred_raw.min(deferred.len());
                raw_input.events.splice(0..0, deferred);
            }
        }
        self.w.deferred_raw = 0;
        self.w.deferred_marks.clear();
        // タブの操作 (押して離すまで) の区切り: 1 つ終わった後の押下 (文書へ届く入力を含む) から後ろは、
        // 次のフレームで処理する。宛先は持たない (タブの操作の結果で、選択中の文書が変わりうる)。
        // 切り替え先が決まる前なので、持ち越す分は `ImeGuard` を通さない (次のフレームで、
        // `note_active` の後に通す)。残る分は、下で (dev31 までと同じく) 整理してから、ほかの区切りを決める
        let in_tab = |p: egui::Pos2| {
            self.w.tab_enabled
                && self.w.strip_vis_local.is_some_and(|v| v.contains(p))
                && !self.w.tab_covers.iter().any(|r| r.contains(p))
                && self.w.tab_title_rects.iter().any(|(_, r)| r.contains(p))
        };
        let tab_at = tab_gesture_split(&raw_input.events, self.w.tab_down.is_some(), in_tab);
        // 文書を切り替えるショートカット (Ctrl+Tab など)・Esc で検索を閉じる操作の区切りも、同じく
        // 整理前の入力で先に決める (後ろの IME の通知を、切り替え前の文書の変換として記録しない)。
        // この判定は入力の種類と画面の状態だけを見るので、整理の前後で結果は変わらない
        let esc_closes = self.w.find.open && self.w.modals.is_empty() && !self.w.ime_guard.composing;
        let target_at = target_change_split(&raw_input.events, esc_closes).map(|(_, at)| at);
        let tab_at = match (tab_at, target_at) {
            (Some(t), Some(g)) => Some(t.min(g)),
            (t, g) => t.or(g),
        };
        let total = raw_input.events.len();
        let raw_start = total - raw_tail.min(total);
        let mut tab_tail: Vec<egui::Event> = Vec::new();
        let mut tab_tail_raw = 0;
        if let Some(t) = tab_at {
            tab_tail = raw_input.events.split_off(t);
            tab_tail_raw = total - t.max(raw_start);
        }
        // 残る入力のうち、未整理の分だけを整理する (整理済みの分は二度通さない)
        {
            let time = raw_input.time.unwrap_or(0.0);
            let active_doc = self.docs.get(self.w.active).map(|d| d.id);
            self.w.ime_guard.note_active(active_doc);
            let mut raw_part = raw_input.events.split_off(raw_start.min(raw_input.events.len()));
            // 変換中のまま固まっていないかを見分けるため、Enter が来たときだけ OS の IME の状態を調べる
            let enter_down = raw_part
                .iter()
                .any(|e| matches!(e, egui::Event::Key { key: Key::Enter, pressed: true, .. }));
            self.w.ime_guard.os_composing = (enter_down && self.w.ime_guard.composing)
                .then(|| ime::os_composing(self.w.hwnd))
                .flatten();
            self.w.ime_guard.filter(time, &mut raw_part);
            if std::mem::take(&mut self.w.ime_guard.released) {
                self.sh.trace(&format!(
                    "window {}: IME 変換中のまま {} 秒以上 Ime イベントが無いときに Enter が来たので、変換中の状態を解除した (OS の IME: {:?})",
                    self.w.id,
                    ImeGuard::STUCK_SECS,
                    self.w.ime_guard.os_composing
                ));
            }
            raw_input.events.extend(raw_part);
        }
        // 自動インデントなどの区切りで持ち越す入力 (整理済み)
        let mut carry_c: Vec<egui::Event> = Vec::new();
        let mut carry_addr: Option<u64> = None;
        // 自動インデントの Enter と、それ以降の入力を次のフレームへ持ち越すかを、ここで
        // (update の中のショートカットの処理より前に) 決める。ショートカットの Ctrl+S などが
        // 改行より先に処理されて、保存やタブの切り替えが入力の順序と食い違うのを防ぐ
        // タブ・フォーカスを変えるショートカットでの切れ目は、自動インデントの設定や
        // 編集欄のフォーカスに関係なく行う (後ろの入力を、切り替え後の行き先へ届けるため)
        if let Some(d) = self.docs.get(self.w.active) {
            let id = editor_id(d.id);
            let focused = self.w.focus_editor || self.w.editor_focused;
            // 検索欄へフォーカスを移す途中 (`focus_query`) は、入力は編集欄ではなく検索欄へ届く。
            // 編集欄の自動インデントの切れ目や宛先 (編集欄の文書) は付けない
            let indent = self.sh.auto_indent
                && !self.w.find.focus_query
                && !self.w.ime_guard.composing
                && focused
                && TextEditState::load(ctx, id).is_some();
            let esc_closes =
                self.w.find.open && self.w.modals.is_empty() && !self.w.ime_guard.composing;
            let split = if indent {
                let mut down = self.w.pointer_down;
                for e in &raw_input.events {
                    if let egui::Event::PointerButton { pressed, .. } = e {
                        down = *pressed;
                    }
                }
                input_split(&raw_input.events, down, esc_closes)
            } else {
                target_change_split(&raw_input.events, esc_closes).map(|(_, at)| (at, false))
            };
            if let Some((n, addressed)) = split {
                carry_c = raw_input.events.split_off(n);
                carry_addr = addressed.then_some(d.id);
            }
        }
        if !carry_c.is_empty() || !tab_tail.is_empty() {
            // 持ち越す入力に属する Esc の印は、持ち越し先の数え方にして一緒に持ち越す
            let kept = raw_input.events.iter().filter(|e| is_primary_button(e)).count();
            let (keep, later): (Vec<usize>, Vec<usize>) =
                std::mem::take(&mut self.w.esc_marks).into_iter().partition(|m| *m <= kept);
            self.w.esc_marks = keep;
            self.w.deferred_marks = later.into_iter().map(|m| m - kept).collect();
            // 先に持ち越す分 (整理済み) の後ろへ、タブの区切りで持ち越す分 (未整理) を続ける
            let mut all = carry_c;
            all.extend(tab_tail);
            self.w.deferred_events = Some((carry_addr, all));
            self.w.deferred_raw = tab_tail_raw;
            ctx.request_repaint_of(self.w.viewport);
        }
        // 戻した入力・これから処理する入力は、このフレームの描画 (`update_ui`) が終わるまで宙に浮く。
        // その間に、フレームの前の `pump` がタブを動かすと、入力が別の文書へ届く。
        // ポインタの移動だけなら、タブを動かしても入力は失われないので数えない
        self.w.in_flight = raw_input.events.iter().any(|e| {
            !matches!(
                e,
                egui::Event::PointerMoved(_)
                    | egui::Event::PointerGone
                    | egui::Event::MouseMoved(_)
                    | egui::Event::WindowFocused(_)
            )
        });
    }

    /// フレームの最後に、次の `raw_input_hook` (フレームの外) が使う状態を控える。
    /// フックの時点の `ctx.memory`・`ctx.input` は、最後に処理した viewport のものなので、
    /// このウィンドウのものを、自分のフレームの中で控えておく
    fn end_frame(&mut self, ctx: &egui::Context) {
        self.w.editor_focused = self
            .docs
            .get(self.w.active)
            .is_some_and(|d| ctx.memory(|m| m.has_focus(editor_id(d.id))));
        // 列より上にある層 (メニュー・ポップアップなど、押下を受ける層) の範囲。`raw_input_hook` は
        // 別のウィンドウの層を見てしまうので、そのウィンドウのフレームの最後に控える
        self.w.tab_covers = overlay_layer_rects(ctx);
        self.w.pointer_down = ctx.input(|i| i.pointer.any_down());
        if let Some(p) = ctx.input(|i| i.pointer.latest_pos()) {
            self.w.pointer_pos = Some(p);
        }
    }

    /// 隠して作ったウィンドウ (`hidden_start`) を、最初の描画の後に、置いてから表示する。
    /// 置く先は、切り離したウィンドウならいまのカーソルからつかんだ距離を引いた位置
    /// (作った待ち時間のぶん、カーソルは進んでいる)、そうでなければ作るときの目標 (`place_at`)。
    /// ハンドルが分からなければ、egui の `Visible(true)` で表示する (隠れたままにしない)
    fn reveal_if_hidden(&mut self, ctx: &egui::Context) {
        // 出し直しの予約があるウィンドウは、`Core::serve_reshow` が置いてから出す
        if self.w.shown || !self.w.hidden_start || self.w.spare || self.w.reshow.is_some() || self.docs.len() == 0 {
            return;
        }
        // ROOT が指定なしで宣言し直すまでは表示しない (`declare_editor_windows`)。
        // 宣言し直すのは ROOT なので、起こしておく (その更新で表示する)
        if !self.w.redeclared {
            ctx.request_repaint_of(egui::ViewportId::ROOT);
            return;
        }
        if !self.w.ready {
            return;
        }
        let carried = self.sh.drag.as_ref().and_then(|s| match s.phase {
            tabdrag::Phase::Carrying { win } if win == self.w.id => {
                self.sh.sys.cursor_pos().map(|c| tabdrag::follow_target(c, s.grab))
            }
            _ => None,
        });
        let target = carried.or(self.w.place_at);
        let hwnd = self.w.hwnd;
        if hwnd != 0 {
            if let Some((x, y)) = target {
                self.sh.sys.set_window_pos(hwnd, x, y);
            }
            // 表示する前に、本当のタイトルへ (内部の識別用の印を見せない)
            if !self.w.last_title.is_empty() {
                self.sh.sys.set_title(hwnd, &self.w.last_title);
            }
            self.sh.sys.show_window(hwnd);
        }
        // winit の内部の可視状態も合わせる (`SetWindowPos` だけでは「非表示」のままで、
        // `Focus` が無視され、後の `Visible(false)` も効かない)。ハンドルが分からなければ、これが表示そのもの
        ctx.send_viewport_cmd_to(self.w.viewport, ViewportCommand::Visible(true));
        self.w.place_at = None;
        self.w.shown = true;
        // この描画で公開した位置は、移す前のもの。次の描画で公開し直す
        self.w.geom = None;
        self.sh
            .trace(&format!("window {}: revealed at {:?} (hwnd {:#x})", self.w.id, target, hwnd));
        ctx.request_repaint_of(self.w.viewport);
    }

    /// このウィンドウの、画面上の位置の情報を公開する (他のウィンドウとのタブのドラッグ用)。
    /// egui の矩形 (点) を、画面の物理ピクセルに直す。ウィンドウごとに DPI が違っても比べられる
    fn publish_geom(&mut self, ctx: &egui::Context) {
        let (inner, outer, ppp, maximized) = ctx.input(|i| {
            let v = i.viewport();
            (
                v.inner_rect,
                v.outer_rect,
                i.pixels_per_point(),
                v.maximized.unwrap_or(false) || v.fullscreen.unwrap_or(false),
            )
        });
        self.w.maximized = maximized;
        let (Some(inner), Some(bar)) = (inner, self.w.bar_local) else {
            self.w.geom = None;
            return;
        };
        // 外枠 (タイトルバー・枠) の分。取れなければ Windows 10/11 の標準的な値
        let outer_offset = match outer {
            Some(o) => (inner.min - o.min) * ppp,
            None => egui::vec2(8.0, 31.0) * ppp,
        };
        let tabs = self
            .w
            .tab_rects_local
            .iter()
            .map(|(id, r)| {
                let s = tabdrag::to_screen(inner, ppp, *r);
                (*id, s.left(), s.right())
            })
            .collect();
        self.w.geom = Some(tabdrag::WinGeom {
            inner: egui::Rect::from_min_size(inner.min * ppp, inner.size() * ppp),
            outer_offset,
            ppp,
            bar: tabdrag::to_screen(inner, ppp, bar),
            tabs,
        });
    }

    /// 1 フレーム分の画面の更新。`hwnd` は IME の文節の取得に使うウィンドウハンドル
    /// (取得できなければ 0)。eframe に依存しないので、テストから直接呼べる
    fn update_ui(&mut self, ctx: &egui::Context, hwnd: isize) {
        self.update_ui_with(ctx, hwnd, Vec::new());
    }

    /// このフレームの検索の現在位置を求める (選択範囲から 1 回だけ。件数の表示と、
    /// 現在の一致の強調で共有する。一覧は昇順なので二分探索)
    fn update_find_pos(&mut self, ctx: &egui::Context) {
        self.w.find_pos = FindPos::default();
        if !self.w.find.open || self.w.find.query.is_empty() {
            return;
        }
        let cs = self.w.find.case_sensitive;
        self.docs[self.w.active].ensure_matches(&self.w.find.query, cs);
        let d = &self.docs[self.w.active];
        let (s, e) = editor_sel(ctx, editor_id(d.id)).unwrap_or((d.cursor_idx, d.cursor_idx));
        let m = d.matches();
        let exact = search::exact_index(m, s, e);
        self.w.find_pos = FindPos {
            exact,
            current: exact.or_else(|| search::next_index(m, e)),
        };
    }

    /// `update_ui` の本体。`extra` は、画面の操作のほかに、このフレームで実行する操作
    /// (テストで、ボタンを押したのと同じ状況を作るために使う)
    fn update_ui_with(&mut self, ctx: &egui::Context, hwnd: isize, extra: Vec<Action>) {
        // 変換中は IME から文節 (どれが変換対象か) を取得する。失敗時は空 (全体表示)
        if self.w.ime_guard.composing {
            self.w.ime_guard.segs = ime::query(hwnd, &self.w.ime_guard.preedit);
        } else if !self.w.ime_guard.segs.is_empty() {
            self.w.ime_guard.segs.clear();
        }
        let mut acts = extra;
        // このフレームで集める操作 (保存・置換・文字コードの変更など、選択中の文書に対する操作)
        // の宛先は、フレームの最初に選択していた文書。操作を実行するときに、
        // 「そのときの選択中」ではなく、この文書へ向ける (`run_for`)
        let owner = self.docs[self.w.active].id;

        // ウィンドウへのドラッグ&ドロップで開く
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        for p in dropped {
            self.open_path(p);
        }
        // フォーカスの行き先は、このフレームでタブを切り替えうる処理 (上のドロップ) の後に、
        // 一度だけ決める (ショートカットの処理・欄の描画より前)
        self.apply_focus(ctx);

        // ウィンドウを閉じる要求。未保存の文書があるかの判断は、この描画の編集欄の処理と、
        // 画面の操作 (「すべて置換」など本文や保存形式を変える操作) がすべて終わった後で行う
        // (同じ描画で入力や操作と閉じる要求が届くと、先に判断すると変更を見逃してしまうため)
        let close_requested =
            ctx.input(|i| i.viewport().close_requested()) | std::mem::take(&mut self.w.close_asked);

        let enabled = self.w.modals.is_empty();
        if enabled {
            self.shortcuts(ctx, &mut acts);
        }

        // 文字数・行数 (版が変わったときだけ数え直す)
        self.docs[self.w.active].stats();

        // ウィンドウタイトル
        let title = window_title(&self.docs[self.w.active]);
        if title != self.w.last_title {
            ctx.send_viewport_cmd(ViewportCommand::Title(title.clone()));
            self.w.last_title = title;
        }

        self.update_find_pos(ctx);
        // タブをドラッグして運んでいる間は、メニューを描かない (タブの列がウィンドウの一番上に来る)
        if self.w.chrome_hidden.is_none() {
            let menu = egui::TopBottomPanel::top(egui::Id::new(("menu", self.w.id))).show(ctx, |ui| {
                ui.add_enabled_ui(enabled, |ui| self.menu_bar(ui, &mut acts));
            });
            self.w.menu_h = menu.response.rect.height();
        }
        egui::TopBottomPanel::top(egui::Id::new(("tabs", self.w.id))).show(ctx, |ui| {
            ui.add_enabled_ui(enabled, |ui| self.tab_bar(ui, &mut acts));
        });
        if markdown::is_markdown(self.docs[self.w.active].path.as_deref()) {
            egui::TopBottomPanel::top(egui::Id::new(("mdbar", self.w.id))).show(ctx, |ui| {
                ui.add_enabled_ui(enabled, |ui| self.mode_bar(ui, &mut acts));
            });
        }
        if self.w.find.open {
            egui::TopBottomPanel::top(egui::Id::new(("find", self.w.id))).show(ctx, |ui| {
                ui.add_enabled_ui(enabled, |ui| self.find_bar(ui, &mut acts));
            });
        }
        egui::TopBottomPanel::bottom(egui::Id::new(("status", self.w.id))).show(ctx, |ui| self.status_bar(ui));
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.add_enabled_ui(enabled, |ui| self.editor(ui));
        });

        // 画面の操作・ショートカットは、読み込みの取り込みより先に実行する。取り込みで選択中の
        // タブが切り替わると、同じフレームの Ctrl+S や「すべて置換」が、新しく開いたタブへ
        // 向いてしまうため (宛先もフレームの最初の文書に固定してある)
        for a in acts {
            self.run_for(ctx, owner, a);
        }
        // 最後のタブを閉じて、このウィンドウ自体が閉じる (タブが 0 個): 以降は描くものが無い
        if self.docs.is_empty() {
            return;
        }

        // バックグラウンドの読み込みが終わっていれば取り込む。編集欄の処理の後に行う
        // (フレームの最初に行うと、このフレームの入力が、取り込みで切り替わった新しいタブへ届く)
        self.poll_loads(ctx);

        // 確認の画面の答えは、文書の id を持っているので、取り込みの後でよい
        if let Some(m) = self.w.modals.front().cloned() {
            let mut modal_acts = Vec::new();
            self.show_modal(ctx, m, &mut modal_acts);
            for a in modal_acts {
                self.run(ctx, a);
            }
        }

        // 本文や保存形式を変える操作がすべて終わったので、未保存の文書があるか確かめる。
        // あれば閉じるのを取り消して確認する (なければ、閉じる要求をそのまま通す)
        if close_requested {
            if !self.w.allow_exit && self.docs.iter().any(|d| d.has_unsaved()) {
                ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                if !self.w.modals.iter().any(|m| matches!(m, Modal::ConfirmExit)) {
                    self.push_modal(Modal::ConfirmExit);
                }
                ctx.request_repaint(); // 確認の画面を、次のフレームで出す
            } else {
                self.close_window(ctx);
            }
        }
        self.record_ime_diag(ctx);
    }

    /// 変換中に、IME の欄の出力が無くなった・ソースの編集欄がフォーカスを失った、という
    /// 異常を、状態が変わったときだけ記録する (原因調査用。`RSE_TRACE` が無ければ何も書かない)
    fn record_ime_diag(&mut self, ctx: &egui::Context) {
        let Some(d) = self.docs.get(self.w.active) else {
            return;
        };
        let now = ImeDiag {
            no_ime_output: ctx.output(|o| o.ime.is_none()),
            source_unfocused: !ctx.memory(|m| m.has_focus(editor_id(d.id))),
        };
        let focused = ctx.memory(|m| m.focused());
        let composing = self.w.ime_guard.composing;
        if let Some(line) = ime_diag_line(&mut self.w.ime_diag, composing, now, focused) {
            self.sh.trace(&format!("window {}: {}", self.w.id, line));
        }
    }

    fn show_modal(&self, ctx: &egui::Context, m: Modal, acts: &mut Vec<Action>) {
        let win = |title: &str| {
            egui::Window::new(title.to_owned())
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        };
        match m {
            Modal::Recovery => self.show_recovery(ctx, acts),
            Modal::ConfirmClose(id) => {
                let name = self
                    .index_of(id)
                    .map(|i| self.docs[i].title())
                    .unwrap_or_default();
                win("確認").show(ctx, |ui| {
                    ui.label(format!("「{}」は変更されています。保存しますか?", name));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("保存して閉じる").clicked() {
                            acts.push(Action::SaveAndClose(id));
                        }
                        if ui.button("保存せずに閉じる").clicked() {
                            acts.push(Action::DiscardAndClose(id));
                        }
                        if ui.button("キャンセル").clicked() {
                            acts.push(Action::DismissModal);
                        }
                    });
                });
            }
            Modal::ConfirmExit => {
                // このウィンドウのタブだけを数える (他のウィンドウのことは、そのウィンドウで確認する)
                let n = self.docs.iter().filter(|d| d.has_unsaved()).count();
                // 「すべて終了」の途中か、このウィンドウだけを閉じるのか
                let all = self.w.in_exit_all;
                let (title, verb) = if all {
                    ("終了の確認", "終了")
                } else {
                    ("ウィンドウを閉じる確認", "閉じる")
                };
                win(title).show(ctx, |ui| {
                    ui.label(if all {
                        format!(
                            "終了します。このウィンドウに未保存の文書が {} 個あります。",
                            n
                        )
                    } else {
                        format!(
                            "このウィンドウを閉じます。このウィンドウに未保存の文書が {} 個あります。",
                            n
                        )
                    });
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button(format!("すべて保存して{}", verb)).clicked() {
                            acts.push(Action::SaveAllAndExit);
                        }
                        if ui.button(format!("保存せずに{}", verb)).clicked() {
                            acts.push(Action::ExitNow);
                        }
                        if ui.button("キャンセル").clicked() {
                            acts.push(Action::DismissModal);
                        }
                    });
                });
            }
            Modal::Lossy {
                id,
                path,
                then,
                ok,
                examples,
            } => {
                let enc = self
                    .index_of(id)
                    .map(|i| self.docs[i].enc.label())
                    .unwrap_or_default();
                win("文字コードの警告").show(ctx, |ui| {
                    ui.label(format!(
                        "{} では正しく保存できない文字が含まれています。\n\
                         そのまま保存すると、表現できない文字は「&#数値;」形式に、\n\
                         別の文字と同じ符号になる文字 (例: ¥ → \\) はその文字に変わります。",
                        enc
                    ));
                    if !examples.is_empty() {
                        ui.add_space(4.0);
                        ui.label(format!("変わる文字の例: {}", examples.join("、")));
                    }
                    ui.label("保存すると、画面の文字も保存した内容に置き換わります (Ctrl+Z で戻せます)。");
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("それでも保存").clicked() {
                            acts.push(Action::SaveConfirmed {
                                id,
                                path: path.clone(),
                                then,
                                ok: Confirmed {
                                    lossy: true,
                                    ..ok.clone()
                                },
                            });
                        }
                        if ui.button("キャンセル").clicked() {
                            acts.push(Action::DismissModal);
                        }
                    });
                });
            }
            Modal::LossyLoad {
                id,
                path,
                then,
                ok,
            } => {
                win("上書き保存の確認").show(ctx, |ui| {
                    ui.label(
                        "このファイルには、文字コードとして読めないバイトが含まれていました。\n\
                         上書き保存すると、その元のバイトは失われ、別の文字 (U+FFFD) に置き換わります。",
                    );
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("保存").clicked() {
                            acts.push(Action::SaveConfirmed {
                                id,
                                path: path.clone(),
                                then,
                                ok: Confirmed {
                                    lossy_load: true,
                                    ..ok.clone()
                                },
                            });
                        }
                        if ui.button("名前を付けて保存").clicked() {
                            acts.push(Action::SaveAsFor(id, then));
                        }
                        if ui.button("キャンセル").clicked() {
                            acts.push(Action::DismissModal);
                        }
                    });
                });
            }
            Modal::Conflict {
                id,
                path,
                then,
                ok,
                seen,
            } => {
                win("ファイルが変更されています").show(ctx, |ui| {
                    ui.label(format!(
                        "このファイルは、開いた後に他のプログラムで変更・削除・作成されています:\n{}\n\n\
                         上書きすると、その変更は失われます。",
                        path.display()
                    ));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("上書きする").clicked() {
                            // いま見えている状態を承知したものとして、保存の直前にもう一度確かめる
                            acts.push(Action::SaveConfirmed {
                                id,
                                path: path.clone(),
                                then,
                                ok: Confirmed {
                                    conflict: Some(seen.clone()),
                                    ..ok.clone()
                                },
                            });
                        }
                        if ui.button("キャンセル").clicked() {
                            acts.push(Action::DismissModal);
                        }
                    });
                });
            }
            Modal::Unverified {
                id,
                path,
                preserved,
            } => {
                win("保存先を確認できませんでした").show(ctx, |ui| {
                    ui.label(format!(
                        "保存した直後に、このファイルが他のプログラム (同期ツールなど) に\n\
                         変更された可能性があります:\n{}\n\n\
                         編集中の内容はディスクに無いかもしれないので、タブは保存済みにせず、\n\
                         閉じる・終了する操作は中止しました。",
                        path.display()
                    ));
                    if let Some(p) = &preserved {
                        ui.add_space(4.0);
                        ui.label(format!(
                            "また、置き換えの直前に他のプログラムが書いていた版は、次のファイルに残しました:\n{}",
                            p.display()
                        ));
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("名前を付けて保存").clicked() {
                            acts.push(Action::SaveAsFor(id, Then::None));
                        }
                        if ui.button("閉じる (タブはそのまま)").clicked() {
                            acts.push(Action::DismissModal);
                        }
                    });
                });
            }
            Modal::ConfirmReload { id, enc } => {
                let name = self
                    .index_of(id)
                    .map(|i| self.docs[i].title())
                    .unwrap_or_default();
                win("確認").show(ctx, |ui| {
                    ui.label(format!(
                        "「{}」の未保存の編集は破棄されます。\n{} でディスクから読み直しますか?",
                        name,
                        enc.label()
                    ));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("破棄して読み直す").clicked() {
                            acts.push(Action::ReloadNow(id, enc));
                        }
                        if ui.button("キャンセル").clicked() {
                            acts.push(Action::DismissModal);
                        }
                    });
                });
            }
            Modal::ConfirmLargeOpen { path, size } => {
                win("大きなファイル").show(ctx, |ui| {
                    ui.label(format!(
                        "{}\nのサイズは約 {} MB です。開くのに時間とメモリがかかります。\n開きますか?",
                        path.display(),
                        size / (1024 * 1024)
                    ));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("開く").clicked() {
                            acts.push(Action::OpenAnyway(path.clone()));
                        }
                        if ui.button("キャンセル").clicked() {
                            acts.push(Action::DismissModal);
                        }
                    });
                });
            }
            Modal::ConfirmOpenLink { target, exec } => {
                win("リンクを開く").show(ctx, |ui| {
                    let t = target.to_string_lossy();
                    ui.label(if exec {
                        format!("{}\nは、実行する可能性のあるファイルです。開きますか?", t)
                    } else {
                        format!("次の行き先を開きますか?\n{}", t)
                    });
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("開く").clicked() {
                            acts.push(Action::OpenLinkNow(target.clone()));
                        }
                        if ui.button("キャンセル").clicked() {
                            acts.push(Action::DismissModal);
                        }
                    });
                });
            }
            Modal::Utf32 {
                path,
                name,
                as_utf16,
            } => {
                win("対応していない形式").show(ctx, |ui| {
                    ui.label(format!(
                        "{}\nは {} の BOM で始まっています。UTF-32 には対応していません。\n\
                         UTF-16 / UTF-8 / Shift_JIS などに変換してから開いてください。",
                        path.display(),
                        name
                    ));
                    if as_utf16.is_some() {
                        ui.add_space(4.0);
                        ui.label(
                            "先頭が U+0000 の UTF-16 LE (BOM 付き) のファイルである可能性もあります。",
                        );
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if let Some(enc) = as_utf16 {
                            if ui.button("UTF-16 として開く").clicked() {
                                acts.push(Action::OpenAs(path.clone(), enc));
                            }
                        }
                        if ui.button("閉じる").clicked() {
                            acts.push(Action::DismissModal);
                        }
                    });
                });
            }
            Modal::Info(msg) => {
                win("お知らせ").show(ctx, |ui| {
                    ui.label(msg);
                    ui.add_space(8.0);
                    if ui.button("OK").clicked() {
                        acts.push(Action::DismissModal);
                    }
                });
            }
        }
    }
}

/// Markdown のあるフォルダー (相対リンク・相対の画像パスの基準)。無題なら `None`
fn md_base_dir(path: Option<&Path>) -> Option<PathBuf> {
    path.and_then(|p| p.parent()).filter(|d| !d.as_os_str().is_empty()).map(Path::to_path_buf)
}

impl Ctl<'_> {
    /// 自動退避の文書から、復元した文書を作る。すぐに自分の退避のフォルダへ書き、書けたら元の
    /// 退避のファイルを消す (どちらかが必ず残る)
    fn make_restored(&mut self, found: recovery::Found) -> Doc {
        let id = self.alloc_id();
        let untitled_no = if found.rec.path.is_none() {
            self.sh.untitled_counter += 1;
            self.sh.untitled_counter
        } else {
            0
        };
        let doc = Doc::from_recovered(id, untitled_no, found.rec);
        let now = self.sh.clock();
        if let Some(sess) = &self.sh.recovery {
            // 元のファイルを書いておく: 移した後、元を消す前に落ちても、次の起動で見分けて消す
            let key = recovery::file_key(&found.file);
            let rec = recovery::Record {
                restored_from: Some(key.clone()),
                ..doc.recovery_record()
            };
            sess.write_restored(rec, doc.generation, found.file.clone());
            self.sh.rec_docs.insert(
                id,
                RecTrack {
                    seen_gen: doc.generation,
                    changed_at: now,
                    in_flight: Some(doc.generation),
                    has_file: true,
                    migrate: Some((found.file, key)),
                    ..RecTrack::default()
                },
            );
        }
        doc
    }

    /// 復元した文書を、このウィンドウのタブとして加えて選択する。起動したままの空のタブ 1 つ
    /// だけなら、それと置き換える
    fn place_restored(&mut self, ctx: &egui::Context, doc: Doc) {
        reset_editor_state(ctx, editor_id(doc.id), doc.text.len());
        // 退避したときのカーソルの位置へ (見えるようにスクロールする)
        set_editor_sel(ctx, editor_id(doc.id), doc.cursor_idx, doc.cursor_idx);
        self.w.scroll_req = Some((doc.id, doc.cursor_idx));
        let id = doc.id;
        let replace = self.docs.len() == 1
            && self.docs[0].path.is_none()
            && !self.docs[0].has_unsaved()
            && self.docs[0].text.is_empty()
            && self.docs[0].rev == 0;
        if replace {
            let old_id = self.docs[0].id;
            forget_editor_state(ctx, editor_id(old_id));
            self.docs.replace(0, doc);
            self.sh.repoint_doc(old_id, id);
            if let Some((d, _)) = self.w.scroll_req.as_mut() {
                if *d == old_id {
                    *d = id;
                }
            }
            self.w.active = 0;
        } else {
            self.docs.push(doc);
            self.w.active = self.docs.len() - 1;
        }
    }

    /// 新しく作ったウィンドウ (空のタブ 1 つ) に、復元した文書のグループを入れる
    fn fill_restored(&mut self, ctx: &egui::Context, group: Vec<Doc>) {
        for doc in group {
            self.place_restored(ctx, doc);
        }
        self.w.active = 0;
        if let Some(d) = self.docs.get(0) {
            self.w.scroll_req = Some((d.id, d.cursor_idx));
        }
    }

    /// 復元の一覧が空になったら、片付けて画面を閉じる
    fn finish_offer_if_empty(&mut self) {
        if self.sh.recovery_offer.as_ref().is_some_and(|o| o.count() == 0) {
            self.close_offer();
        }
    }

    /// 復元の一覧を閉じる。復元した文書の元の退避のファイルを書き込みのスレッドが消し終えるのを
    /// 待ってから、握った退避のフォルダを放す (文書が残っていないフォルダは消す)
    fn close_offer(&mut self) {
        if let Some(offer) = self.sh.recovery_offer.take() {
            for c in offer.sessions {
                // 復元した文書の移し (書き込みのスレッドの仕事) が済んでから片付ける。UI は待たない
                match &self.sh.recovery {
                    Some(s) => s.close_claimed(c),
                    None => c.close(),
                }
            }
        }
        if matches!(self.w.modals.front(), Some(Modal::Recovery)) {
            self.pop_modal();
        }
    }

    /// 復元の一覧の操作
    fn run_recovery(&mut self, ctx: &egui::Context, act: Action) {
        match act {
            Action::RecoverDoc(file) => {
                let Some(found) = self.sh.recovery_offer.as_mut().and_then(|o| o.take(&file)) else {
                    return;
                };
                let doc = self.make_restored(found);
                self.w.status = format!("「{}」を復元しました", doc.title());
                self.place_restored(ctx, doc);
                self.w.focus_editor = true;
                self.finish_offer_if_empty();
            }
            Action::DiscardRecovered(file) => {
                if let Some(o) = self.sh.recovery_offer.as_mut() {
                    if !o.discard(&file) {
                        self.w.status = "退避のファイルを消せませんでした (一覧に残しました)".into();
                    }
                }
                self.finish_offer_if_empty();
            }
            Action::RecoverAll => {
                let Some(offer) = self.sh.recovery_offer.as_mut() else {
                    return;
                };
                // 退避した時のウィンドウごとのグループ (並びに無い文書は、そのプロセスの最後のグループへ)
                let mut groups: Vec<Vec<recovery::Found>> = Vec::new();
                for c in &mut offer.sessions {
                    // 移しが済むまで握るよう、取り出したことを覚えさせる
                    let docs = c.take_all();
                    let mut gs: Vec<Vec<recovery::Found>> = c.layout.iter().map(|_| Vec::new()).collect();
                    let mut rest = Vec::new();
                    for f in docs {
                        match c.layout.iter().position(|g| g.contains(&f.rec.doc_id)) {
                            Some(i) => gs[i].push(f),
                            None => rest.push(f),
                        }
                    }
                    gs.retain(|g| !g.is_empty());
                    match gs.last_mut() {
                        Some(last) => last.extend(rest),
                        None if !rest.is_empty() => gs.push(rest),
                        None => {}
                    }
                    groups.extend(gs);
                }
                let n: usize = groups.iter().map(|g| g.len()).sum();
                let mut groups = groups.into_iter();
                // 最初のグループはこのウィンドウへ、ほかは新しいウィンドウへ
                if let Some(first) = groups.next() {
                    let mut sel = None;
                    for f in first {
                        let doc = self.make_restored(f);
                        let id = doc.id;
                        self.place_restored(ctx, doc);
                        sel.get_or_insert(id);
                    }
                    if let Some(i) = sel.and_then(|id| self.index_of(id)) {
                        self.w.active = i;
                        // 選んだタブを、カーソルの位置までスクロールする
                        let d = &self.docs[i];
                        self.w.scroll_req = Some((d.id, d.cursor_idx));
                    }
                }
                let rest: Vec<Vec<Doc>> = groups
                    .map(|g| g.into_iter().map(|f| self.make_restored(f)).collect())
                    .collect();
                if !rest.is_empty() {
                    self.sh.restore_groups.extend(rest);
                    self.request(Request::OpenRestored { from: self.w.id });
                }
                self.w.status = format!("{} 個の文書を復元しました", n);
                self.w.focus_editor = true;
                self.close_offer();
            }
            Action::DiscardAllRecovered(sure) => {
                let Some(o) = self.sh.recovery_offer.as_mut() else {
                    return;
                };
                if !sure {
                    o.confirm_discard_all = true;
                    return;
                }
                let files: Vec<PathBuf> = o.entries().map(|f| f.file.clone()).collect();
                let mut failed = 0;
                for f in files {
                    if !o.discard(&f) {
                        failed += 1;
                    }
                }
                if failed > 0 {
                    // 消せなかったものは一覧に残す
                    o.confirm_discard_all = false;
                    self.w.status = format!("{} 個の退避のファイルを消せませんでした (一覧に残しました)", failed);
                } else {
                    self.close_offer();
                }
            }
            Action::RecoverLater => self.close_offer(),
            Action::CancelDiscardAll => {
                if let Some(o) = self.sh.recovery_offer.as_mut() {
                    o.confirm_discard_all = false;
                }
            }
            _ => {}
        }
    }

    /// 復元の一覧の画面
    fn show_recovery(&self, ctx: &egui::Context, acts: &mut Vec<Action>) {
        let Some(offer) = self.sh.recovery_offer.as_ref() else {
            // 一覧が無い (もう片付けた): 画面を閉じる
            acts.push(Action::RecoverLater);
            return;
        };
        let now = recovery::now_secs();
        egui::Window::new("復元できる文書があります")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_max_width(560.0);
                ui.label(
                    "前回、RsEditor が正しく終了しなかったため、保存していない編集が残っています。\n\
                     復元した文書は「変更あり」のタブとして開きます。元のファイルは、保存するまで書き換えません。",
                );
                ui.add_space(8.0);
                egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                    for f in offer.entries() {
                        ui.separator();
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.strong(&f.rec.title);
                                if let Some(p) = &f.rec.path {
                                    ui.weak(p.display().to_string());
                                }
                                ui.weak(format!(
                                    "{} 文字・{} に退避",
                                    with_commas(f.chars),
                                    ago(now, f.rec.saved_at)
                                ));
                                let warn = match f.disk {
                                    recovery::DiskState::Same => None,
                                    recovery::DiskState::Changed => {
                                        Some("注意: 元のファイルが、退避の後にほかで書き換えられています")
                                    }
                                    recovery::DiskState::Missing => Some("注意: 元のファイルが見つかりません"),
                                };
                                if let Some(w) = warn {
                                    ui.colored_label(ui.visuals().warn_fg_color, w);
                                }
                            });
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.button("破棄").clicked() {
                                    acts.push(Action::DiscardRecovered(f.file.clone()));
                                }
                                if ui.button("復元").clicked() {
                                    acts.push(Action::RecoverDoc(f.file.clone()));
                                }
                            });
                        });
                    }
                });
                ui.separator();
                ui.add_space(4.0);
                if offer.confirm_discard_all {
                    ui.label(format!(
                        "{} 個の文書をすべて破棄します。破棄した内容は元に戻せません。",
                        offer.count()
                    ));
                    ui.horizontal(|ui| {
                        if ui.button("すべて破棄する").clicked() {
                            acts.push(Action::DiscardAllRecovered(true));
                        }
                        if ui.button("やめる").clicked() {
                            acts.push(Action::CancelDiscardAll);
                        }
                    });
                } else {
                    ui.horizontal(|ui| {
                        if ui.button("すべて復元").clicked() {
                            acts.push(Action::RecoverAll);
                        }
                        if ui.button("すべて破棄").clicked() {
                            acts.push(Action::DiscardAllRecovered(false));
                        }
                        if ui.button("あとで").clicked() {
                            acts.push(Action::RecoverLater);
                        }
                    });
                    ui.weak("「あとで」を選ぶと、何も消さずに閉じます。次に起動したときに、もう一度この一覧を出します。");
                }
            });
    }
}

/// 退避した時刻を「〜前」で表す
fn ago(now: u64, then: u64) -> String {
    let s = now.saturating_sub(then);
    if s < 60 {
        "1 分以内".into()
    } else if s < 3600 {
        format!("{} 分前", s / 60)
    } else if s < 86400 {
        format!("{} 時間前", s / 3600)
    } else {
        format!("{} 日前", s / 86400)
    }
}

/// egui の既定フォントには日本語が含まれないので、Windows のフォントを読み込む
fn setup_fonts(ctx: &egui::Context) {
    ctx.set_fonts(build_font_definitions());
}

/// 太字 (`view::BOLD_FAMILY`) と通常の文字 (Proportional) を同じ行に混ぜたときの、
/// ラテン文字の基準線 (glyph.pos.y) の差 (太字 − 通常)。`sizes` の各文字サイズで測る。
/// 太字のフォントが無ければ `None`。
/// 太字用フォントの行の高さ・ascent が Proportional の先頭 (Ubuntu) と違うと、太字だけ下がる
fn bold_baseline_diffs(defs: &egui::FontDefinitions, sizes: &[f32], ppp: f32) -> Option<Vec<f32>> {
    let bold = egui::FontFamily::Name(view::BOLD_FAMILY.into());
    if !defs.families.contains_key(&bold) {
        return None;
    }
    let fonts = egui::epaint::text::Fonts::new(ppp, 4096, defs.clone());
    sizes
        .iter()
        .map(|&size| {
            let mut job = egui::text::LayoutJob::default();
            job.wrap.max_width = f32::INFINITY;
            for family in [egui::FontFamily::Proportional, bold.clone()] {
                job.append(
                    "A",
                    0.0,
                    egui::TextFormat {
                        font_id: egui::FontId::new(size, family),
                        line_height: Some(size * 1.45),
                        ..Default::default()
                    },
                );
            }
            let galley = fonts.layout_job(job);
            let g = &galley.rows.first()?.glyphs;
            Some(g.get(1)?.pos.y - g.first()?.pos.y)
        })
        .collect()
}

/// 太字用フォントの基準線を通常の文字に合わせる補正 (`baseline_offset_factor`)。
/// フォントごとに違う (meiryob / YuGothB) ので、実際にレイアウトして測る。
/// 基準線は画素に丸められるので、丸めの誤差が無視できる大きな文字 (`MEASURE`) で測り、
/// 補正 0 と補正 `PROBE` の 2 回の差から、差が 0 になる補正を直線で求める。
/// 補正は文字サイズに比例してずらすので、どのサイズ・拡大率でも同じ値で揃う。
/// 測るときは、通常の文字の先頭のフォント (ラテン文字) と太字のフォントだけで組み立てる (軽くするため)
fn bold_baseline_tweak(defs: &mut egui::FontDefinitions) {
    const MEASURE: f32 = 400.0;
    const PROBE: f32 = -0.1;
    let bold = egui::FontFamily::Name(view::BOLD_FAMILY.into());
    let Some(latin) = defs
        .families
        .get(&egui::FontFamily::Proportional)
        .and_then(|l| l.first())
        .cloned()
    else {
        return;
    };
    let (Some(latin_data), Some(bold_data)) =
        (defs.font_data.get(&latin).cloned(), defs.font_data.get("jp_bold").cloned())
    else {
        return;
    };
    if !defs.families.contains_key(&bold) {
        return;
    }
    let mut small = egui::FontDefinitions::empty();
    small.font_data.insert(latin.clone(), latin_data);
    small.font_data.insert("jp_bold".into(), bold_data);
    small.families.insert(egui::FontFamily::Proportional, vec![latin]);
    small.families.insert(bold, vec!["jp_bold".into()]);
    let measure = |small: &mut egui::FontDefinitions, f: f32| {
        if let Some(data) = small.font_data.get_mut("jp_bold") {
            data.tweak.baseline_offset_factor = f;
        }
        bold_baseline_diffs(small, &[MEASURE], 1.0).and_then(|v| v.first().copied())
    };
    let (Some(d0), Some(d1)) = (measure(&mut small, 0.0), measure(&mut small, PROBE)) else {
        return;
    };
    // 補正を変えても差が変わらなければ (想定外のフォント)、何もしない
    if (d1 - d0).abs() < 1.0 {
        return;
    }
    let f = -d0 * PROBE / (d1 - d0);
    if f.is_finite() && f.abs() < 0.5 {
        if let Some(data) = defs.font_data.get_mut("jp_bold") {
            data.tweak.baseline_offset_factor = f;
        }
    }
}

/// 英字 (Proportional の先頭のフォント) と日本語の本文のフォント (`jp_ui`) を同じ行に並べたときの、
/// 「国」と「H」の字形の上下の中心の差 (国 − H、下向きが正)。
/// 戻り値は (混ぜたとき, 日本語のフォントだけのとき)。フォントが無ければ `None`
fn cjk_center_diffs(defs: &egui::FontDefinitions, size: f32, ppp: f32) -> Option<(f32, f32)> {
    let latin = defs.families.get(&egui::FontFamily::Proportional)?.first()?.clone();
    if latin == "jp_ui" || !defs.font_data.contains_key("jp_ui") {
        return None;
    }
    let mut small = egui::FontDefinitions::empty();
    small.font_data.insert(latin.clone(), defs.font_data.get(&latin)?.clone());
    small.font_data.insert("jp_ui".into(), defs.font_data.get("jp_ui")?.clone());
    let native = egui::FontFamily::Name("jp_only".into());
    small.families.insert(egui::FontFamily::Proportional, vec![latin, "jp_ui".into()]);
    small.families.insert(native.clone(), vec!["jp_ui".into()]);
    let fonts = egui::epaint::text::Fonts::new(ppp, 8192, small);
    let diff = |family: egui::FontFamily| -> Option<f32> {
        let g = fonts.layout_no_wrap("H国".into(), egui::FontId::new(size, family), egui::Color32::WHITE);
        let glyphs = &g.rows.first()?.glyphs;
        let c = |i: usize| -> Option<f32> {
            let gl = glyphs.get(i)?;
            Some(gl.pos.y + gl.uv_rect.offset.y + gl.uv_rect.size.y / 2.0)
        };
        Some(c(1)? - c(0)?)
    };
    Some((diff(egui::FontFamily::Proportional)?, diff(native)?))
}

/// 日本語の本文のフォント (`jp_ui`) の字形を下げる補正 (`y_offset_factor`)。
/// 英字と同じ行に並べると、日本語の字形が英字より上に描かれる (フォントごとの行の高さ・ascent の違い)。
/// 日本語のフォントだけで書いたときと同じ「国」と「H」の上下の関係になるように、字形だけを下げる
/// (行の高さ・基準線の値は変わらない)。丸めの誤差が無視できる大きな文字で測り、文字サイズに比例してずらす。
/// 補正の効き方はフォントの寸法で変わるので、補正 0 と補正 `PROBE` の 2 回の差から、差が 0 になる補正を直線で求める
fn cjk_offset_tweak(defs: &mut egui::FontDefinitions) {
    const MEASURE: f32 = 400.0;
    const PROBE: f32 = 0.1;
    let mut measure = |f: f32| -> Option<f32> {
        defs.font_data.get_mut("jp_ui")?.tweak.y_offset_factor = f;
        let (mix, native) = cjk_center_diffs(defs, MEASURE, 1.0)?;
        Some(mix - native)
    };
    let (d0, d1) = (measure(0.0), measure(PROBE));
    let f = match (d0, d1) {
        // 補正を変えても差が変わらなければ (想定外のフォント)、補正しない
        (Some(d0), Some(d1)) if (d1 - d0).abs() >= 1.0 => -d0 * PROBE / (d1 - d0),
        _ => 0.0,
    };
    let f = if f.is_finite() && f.abs() < 0.2 { f } else { 0.0 };
    if let Some(data) = defs.font_data.get_mut("jp_ui") {
        data.tweak.y_offset_factor = f;
    }
}

/// 日本語の本文のフォント (メイリオなど) のバイト列。数 MB あり起動中ずっと使うので、1 回だけ読み込んで
/// 共有する (`Vec::leak`。プログラムの終わりまで使うので漏れではない)。
/// 数式の `\text{日本語}` が同じフォントで描けるよう、読み込んだときに `math` にも渡す
fn jp_ui_bytes(load: &dyn Fn(&[&str]) -> Option<Vec<u8>>) -> Option<&'static [u8]> {
    static BYTES: std::sync::OnceLock<Option<&'static [u8]>> = std::sync::OnceLock::new();
    *BYTES.get_or_init(|| {
        let b: &'static [u8] = load(&["meiryo.ttc", "YuGothM.ttc", "msgothic.ttc"])?.leak();
        math::set_fallback_font(b, 0);
        Some(b)
    })
}

fn build_font_definitions() -> egui::FontDefinitions {
    let mut fonts = egui::FontDefinitions::default();
    let dir = PathBuf::from(std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into()))
        .join("Fonts");
    let load = |names: &[&str]| names.iter().find_map(|n| std::fs::read(dir.join(n)).ok());

    if let Some(b) = jp_ui_bytes(&load) {
        fonts
            .font_data
            .insert("jp_ui".into(), egui::FontData::from_static(b));
        fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default()
            .push("jp_ui".into());
        fonts
            .families
            .entry(egui::FontFamily::Monospace)
            .or_default()
            .push("jp_ui".into());
        // 日本語が英字より上に描かれないように、日本語のフォントの字形を下げる
        cjk_offset_tweak(&mut fonts);
    }
    // 等幅は MS ゴシック / BIZ UDゴシック を優先 (半角:全角 = 1:2 で揃う)
    if let Some(b) = load(&["msgothic.ttc", "BIZ-UDGothicR.ttc"]) {
        fonts
            .font_data
            .insert("jp_mono".into(), egui::FontData::from_owned(b));
        fonts
            .families
            .entry(egui::FontFamily::Monospace)
            .or_default()
            .insert(0, "jp_mono".into());
    }
    // 日本語フォントに無い文字 (ハングル・簡体字など) のフォールバック
    for (name, file) in [("ko", "malgun.ttf"), ("zh", "msyh.ttc")] {
        if let Some(b) = load(&[file]) {
            fonts
                .font_data
                .insert(name.into(), egui::FontData::from_owned(b));
            for fam in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
                fonts.families.entry(fam).or_default().push(name.into());
            }
        }
    }
    // Markdown のプレビューの太字用。太字のフォントがあるときだけ登録する
    // (無ければ、プレビューは強調色で代用する)。続きの字形は Proportional と同じ
    if let Some(b) = load(&["meiryob.ttc", "YuGothB.ttc"]) {
        fonts
            .font_data
            .insert("jp_bold".into(), egui::FontData::from_owned(b));
        let mut list = vec!["jp_bold".to_owned()];
        list.extend(
            fonts
                .families
                .get(&egui::FontFamily::Proportional)
                .cloned()
                .unwrap_or_default(),
        );
        fonts
            .families
            .insert(egui::FontFamily::Name(view::BOLD_FAMILY.into()), list);
        // 太字だけ下がらないように、基準線を通常の文字に合わせる (jp_ui など他のフォントは変えない)
        bold_baseline_tweak(&mut fonts);
    }
    fonts
}

fn main() -> eframe::Result<()> {
    // ROOT は、画面に出ないホスト。エディタのウィンドウは、すべてホストが宣言する
    // (deferred viewport)。最初のウィンドウの大きさ・アイコンも、そちらで設定する
    // ウィンドウ/タスクバーのアイコン。読み込みに失敗してもアイコン無しで起動する
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png"))
        .ok()
        .map(Arc::new);
    let options = eframe::NativeOptions {
        viewport: host_viewport(&icon),
        ..Default::default()
    };
    // 引数 (「プログラムから開く」やexeへのドラッグ&ドロップのファイル) は、絶対パスにする。
    // 2 回目以降の起動は、動いている RsEditor へ渡して終わる (Windows のみ。失敗したら単独で起動する)
    #[cfg(windows)]
    let args = instance::args_absolute();
    #[cfg(not(windows))]
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    #[cfg(windows)]
    let mut server = None;
    #[cfg(windows)]
    match instance::claim() {
        instance::Role::Primary(s) => server = Some(s),
        instance::Role::Secondary => {
            if instance::forward(&args) {
                std::process::exit(0);
            }
        }
        instance::Role::Standalone => {}
    }
    // 前回までに取り残された DataClasys の作業フォルダを消す (起動を待たせない)
    let _ = std::thread::Builder::new()
        .name("dataclasys-cleanup".into())
        .spawn(dataclasys::cleanup_stale);
    let result = eframe::run_native(
        APP_NAME,
        options,
        Box::new(|cc| {
            setup_fonts(&cc.egui_ctx);
            // Markdown のプレビューのローカル画像 (ファイルの読み込みと画像の復号。全ウィンドウで共有)
            egui_extras::install_image_loaders(&cc.egui_ctx);
            let mut core = Core::new(cc.egui_ctx.clone());
            core.sh.icon = icon;
            // 「表示」の設定を復元する (ファイルが無ければ既定のまま)
            core.sh.settings_path = settings::Settings::default_path();
            if let Some(st) = core
                .sh
                .settings_path
                .as_deref()
                .and_then(settings::Settings::load_from)
            {
                core.sh.apply_settings(&st);
                core.sh.saved_settings = st;
            }
            // 2 回目以降の起動から届くファイルを受け取る (待ち受けのスレッドは UI を止めない)
            #[cfg(windows)]
            if let Some(s) = server {
                let (tx, rx) = mpsc::channel();
                core.sh.ext_rx = Some(rx);
                let ctx = cc.egui_ctx.clone();
                s.run(tx, move || ctx.request_repaint_of(egui::ViewportId::ROOT));
            }
            let first = core.add_window();
            // 保存していない編集の自動退避を始める。前回までに正しく終わらなかったプロセスの
            // 退避分 (動いているプロセスの分は除く) があれば、復元の一覧を出す
            // (探すのは別のスレッド。本文を読むので、起動を待たせない)
            if let Some(root) = recovery::default_root() {
                if let Ok(sess) = recovery::Session::create(&root) {
                    let own = sess.dir().to_path_buf();
                    core.sh.recovery = Some(sess);
                    let (tx, rx) = mpsc::channel();
                    let ctx = cc.egui_ctx.clone();
                    let spawned = std::thread::Builder::new()
                        .name("recovery-scan".into())
                        .spawn(move || {
                            let _ = tx.send(recovery::claim_orphans_full(&root, &own));
                            ctx.request_repaint_of(egui::ViewportId::ROOT);
                        });
                    if spawned.is_ok() {
                        core.sh.offer_rx = Some(rx);
                    }
                }
            }
            // コマンドライン引数 (「プログラムから開く」やexeへのドラッグ&ドロップ) のファイルは、
            // 最初のウィンドウで開く
            core.with_window(first, |c| {
                for p in args {
                    c.open_path(p);
                }
            });
            Ok(Box::new(Host {
                core: Arc::new(Mutex::new(core)),
            }))
        }),
    );
    // 終了するとき、削除できなかった DataClasys の作業フォルダを、最後にもう一度消す
    dataclasys::retry_pending_removals();
    result
}

/// 置換の取り消し (Undo) を、画面を出さずに egui を動かして確かめるテスト
#[cfg(test)]
mod undo_tests {
    use super::*;

    /// 検索欄 + 本文の 2 つの TextEdit だけを持つ最小の画面
    struct Harness {
        ctx: egui::Context,
        text: String,
        field: String,
        t: f64,
        /// 自動インデントを有効にするか (アプリの `editor` と同じ呼び出しを再現する)
        auto_indent: bool,
        /// 全角スペースも引き継ぐか (アプリの `indent_fullwidth` と同じ)
        indent_fullwidth: bool,
        /// Markdown の文書として扱うか (強制改行の行の続きの字下げ)
        markdown: bool,
        /// 自動インデントが次のフレームへ持ち越した入力 (アプリの `deferred_events` と同じ)
        deferred: Vec<egui::Event>,
    }

    fn ed() -> egui::Id {
        editor_id(1)
    }
    fn enter() -> egui::Event {
        egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }
    fn field() -> egui::Id {
        egui::Id::new("field")
    }

    impl Harness {
        fn new(text: &str) -> Self {
            Harness {
                ctx: egui::Context::default(),
                text: text.into(),
                field: String::new(),
                t: 0.0,
                auto_indent: false,
                indent_fullwidth: false,
                markdown: false,
                deferred: Vec::new(),
            }
        }
        fn with_indent(text: &str) -> Self {
            Harness {
                auto_indent: true,
                ..Harness::new(text)
            }
        }
        /// 本文にフォーカスを置き、選択範囲を設定して反映させる
        fn select(&mut self, a: usize, b: usize) {
            self.focus(ed());
            set_editor_sel(&self.ctx, ed(), a, b);
            self.frame(0.05, vec![]);
        }
        fn frame(&mut self, dt: f64, mut events: Vec<egui::Event>) {
            self.t += dt;
            // 前のフレームで持ち越した入力を先頭へ戻す (アプリの `raw_input_hook` と同じ)
            events.splice(0..0, std::mem::take(&mut self.deferred));
            let raw = egui::RawInput {
                time: Some(self.t),
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                ..Default::default()
            };
            let (text, fld, ai, fw, md) = (
                &mut self.text,
                &mut self.field,
                self.auto_indent,
                self.indent_fullwidth,
                self.markdown,
            );
            let deferred = &mut self.deferred;
            let _ = self.ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.add(egui::TextEdit::singleline(fld).id(field()));
                    if ai {
                        *deferred = apply_auto_indent(ctx, ed(), text, fw, md);
                    }
                    ui.add(egui::TextEdit::multiline(text).id(ed()));
                });
            });
        }
        fn focus(&mut self, id: egui::Id) {
            self.ctx.memory_mut(|m| m.request_focus(id));
            self.frame(0.05, vec![]);
        }
        fn key(&mut self, key: Key, modifiers: Modifiers) {
            let ev = egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            };
            self.frame(0.05, vec![ev]);
            self.frame(0.05, vec![]);
        }
        fn guarded(&mut self, g: &mut ImeGuard, dt: f64, mut events: Vec<egui::Event>) {
            g.filter(self.t + dt, &mut events);
            self.frame(dt, events);
        }
        fn type_text(&mut self, s: &str) {
            self.frame(0.05, vec![egui::Event::Text(s.into())]);
        }
    }

    /// 入力 → 置換 → Ctrl+Z で、置換だけが取り消され、直前の入力は残る
    #[test]
    fn undo_replace_all_keeps_typed_text() {
        let mut h = Harness::new("abc abc");
        h.focus(ed());
        h.frame(2.0, vec![]);
        h.type_text("X");
        let typed = h.text.clone();
        h.focus(field()); // 置換バーへ移動 (入力の直後、1 秒以内)
        let new_text = search::replace_all(&h.text, "abc", "Z", true).unwrap().0;
        replace_text_with_undo(&h.ctx, ed(), &mut h.text, new_text, (0, 0));
        assert_eq!(h.text, typed.replace("abc", "Z"));
        h.focus(ed()); // アプリは置換後に編集欄へフォーカスを戻す
        h.key(Key::Z, Modifiers::COMMAND);
        assert_eq!(h.text, typed, "1 回目の Ctrl+Z で置換前に戻る");
        h.key(Key::Z, Modifiers::COMMAND);
        assert_eq!(h.text, "abc abc", "2 回目の Ctrl+Z で入力も取り消される");
        h.key(Key::Y, Modifiers::COMMAND);
        assert_eq!(h.text, typed, "Ctrl+Y でやり直せる");
    }

    /// 1 件ずつの置換は、Ctrl+Z 1 回で 1 件ずつ戻る
    #[test]
    fn undo_replace_one_step_by_step() {
        let mut h = Harness::new("a a a");
        h.focus(ed());
        h.frame(2.0, vec![]);
        h.focus(field());
        for (s, e) in [(0, 1), (2, 3)] {
            let bs = search::char_to_byte(&h.text, s);
            let be = search::char_to_byte(&h.text, e);
            let mut t = h.text.clone();
            t.replace_range(bs..be, "b");
            replace_text_with_undo(&h.ctx, ed(), &mut h.text, t, (e, e));
        }
        assert_eq!(h.text, "b b a");
        h.focus(ed());
        h.key(Key::Z, Modifiers::COMMAND);
        assert_eq!(h.text, "b a a");
        h.key(Key::Z, Modifiers::COMMAND);
        assert_eq!(h.text, "a a a");
    }

    /// IME: 変換 → 確定の Enter (同フレーム、Enter が先) は改行を入れない
    #[test]
    fn ime_confirm_enter_same_frame_no_newline() {
        let mut h = Harness::new("");
        let mut g = ImeGuard::default();
        h.focus(ed());
        h.guarded(
            &mut g,
            0.05,
            vec![egui::Event::Ime(egui::ImeEvent::Enabled)],
        );
        h.guarded(
            &mut g,
            0.05,
            vec![egui::Event::Ime(egui::ImeEvent::Preedit("あ".into()))],
        );
        h.guarded(
            &mut g,
            0.05,
            vec![
                enter(),
                egui::Event::Ime(egui::ImeEvent::Commit("あ".into())),
            ],
        );
        assert_eq!(h.text, "あ");
    }

    /// Commit の後に同フレームで Enter が来ても改行を入れない
    #[test]
    fn ime_confirm_enter_after_commit_same_frame() {
        let mut h = Harness::new("");
        let mut g = ImeGuard::default();
        h.focus(ed());
        h.guarded(
            &mut g,
            0.05,
            vec![egui::Event::Ime(egui::ImeEvent::Enabled)],
        );
        h.guarded(
            &mut g,
            0.05,
            vec![egui::Event::Ime(egui::ImeEvent::Preedit("い".into()))],
        );
        h.guarded(
            &mut g,
            0.05,
            vec![
                egui::Event::Ime(egui::ImeEvent::Commit("い".into())),
                enter(),
            ],
        );
        assert_eq!(h.text, "い");
    }

    /// Backspace で未確定文字列を消し切ったとき、winit が送る偽の確定 (古い確定文字列) は
    /// 挿入しない。winit の送り方 (空の Preedit / Disabled の後に Disabled + Commit) を再現する
    #[test]
    fn ime_fake_commit_after_backspace_ignored() {
        use egui::ImeEvent::*;
        let ime = |e: egui::ImeEvent| egui::Event::Ime(e);
        // 消した通知が空の Preedit の場合と、Disabled の場合
        for cleared in [Preedit(String::new()), Disabled] {
            let mut h = Harness::new("x");
            let mut g = ImeGuard::default();
            h.focus(ed());
            h.guarded(&mut g, 0.05, vec![ime(Enabled), ime(Preedit("あい".into()))]);
            h.guarded(&mut g, 0.05, vec![ime(Preedit("あ".into()))]);
            h.guarded(&mut g, 0.05, vec![ime(cleared.clone())]);
            h.guarded(
                &mut g,
                0.05,
                vec![ime(Disabled), ime(Commit("あ".into())), ime(Disabled), ime(Disabled)],
            );
            assert_eq!(h.text, "x", "{cleared:?}");
            // その後の通常の変換・確定は効く
            h.guarded(&mut g, 0.05, vec![ime(Enabled), ime(Preedit("かんじ".into()))]);
            h.guarded(
                &mut g,
                0.05,
                vec![ime(Disabled), ime(Commit("漢字".into())), ime(Disabled)],
            );
            h.guarded(&mut g, 0.05, vec![ime(Disabled)]);
            assert_eq!(h.text, "x漢字", "{cleared:?}");
        }
    }

    /// 変換を取り消した (確定が続かずに Disabled だけが来た) とき、egui が本文へ挿入した
    /// 未確定文字列を残さない
    #[test]
    fn ime_cancel_removes_preedit_text() {
        use egui::ImeEvent::*;
        let ime = |e: egui::ImeEvent| egui::Event::Ime(e);
        let mut h = Harness::new("x");
        let mut g = ImeGuard::default();
        h.select(1, 1);
        h.guarded(&mut g, 0.05, vec![ime(Enabled), ime(Preedit("あ".into()))]);
        assert_eq!(h.text, "xあ", "変換中は未確定文字列が本文に入っている");
        h.guarded(&mut g, 0.05, vec![ime(Disabled), ime(Disabled)]);
        assert_eq!(h.text, "x", "取り消しで未確定文字列が消える");
        assert_eq!(editor_sel(&h.ctx, ed()), Some((1, 1)));
        // 取り消しの後の通常の変換・確定は効く
        h.guarded(&mut g, 0.05, vec![ime(Enabled), ime(Preedit("かんじ".into()))]);
        h.guarded(
            &mut g,
            0.05,
            vec![ime(Disabled), ime(Commit("漢字".into())), ime(Disabled)],
        );
        assert_eq!(h.text, "x漢字", "本物の確定は、挿入した空の Preedit の後でも入る");
    }

    /// 挿入した空の Preedit は、偽の確定の判定に数えない (確定の前に Disabled が 1 つ来る
    /// ふつうの確定を、偽物として捨てない)
    #[test]
    fn ime_injected_preedit_is_not_counted_as_fake_commit_evidence() {
        use egui::ImeEvent::*;
        let ime = |e: egui::ImeEvent| egui::Event::Ime(e);
        let mut g = ImeGuard::default();
        let mut evs = vec![ime(Enabled), ime(Preedit("あ".into())), ime(Disabled)];
        g.filter(0.0, &mut evs);
        assert_eq!(
            evs,
            vec![
                ime(Enabled),
                ime(Preedit("あ".into())),
                ime(Preedit(String::new())),
                ime(Disabled)
            ]
        );
        let mut evs = vec![ime(Commit("あ".into())), ime(Disabled)];
        g.filter(0.01, &mut evs);
        assert_eq!(evs[0], ime(Commit("あ".into())), "確定は捨てない");
        // 変換中でない Disabled には何も足さない
        let mut evs = vec![ime(Disabled)];
        g.filter(0.02, &mut evs);
        assert_eq!(evs, vec![ime(Disabled)]);
    }

    fn enter_release() -> egui::Event {
        egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }

    fn count_enter_presses(evs: &[egui::Event]) -> usize {
        evs.iter()
            .filter(|e| matches!(e, egui::Event::Key { key: Key::Enter, pressed: true, .. }))
            .count()
    }

    /// 変換中の Enter → 確定 → Enter の離した通知 → 次の Enter: 最後の Enter は本物の改行
    #[test]
    fn ime_enter_release_ends_the_dropped_press() {
        use egui::ImeEvent::*;
        let ime = |e: egui::ImeEvent| egui::Event::Ime(e);
        let mut g = ImeGuard::default();
        g.filter(1.0, &mut vec![ime(Enabled), ime(Preedit("あ".into()))]);
        let mut evs = vec![enter()]; // 変換中: 確定の Enter (取り除く)
        g.filter(1.01, &mut evs);
        assert_eq!(count_enter_presses(&evs), 0);
        g.filter(1.02, &mut vec![ime(Disabled), ime(Commit("あ".into()))]);
        // 離した通知
        let mut evs = vec![enter_release()];
        g.filter(1.03, &mut evs);
        assert_eq!(evs.len(), 1, "離した通知は通す");
        // 確定の直後 (猶予の間) でも、離した後の押下は本物の Enter
        let mut evs = vec![enter()];
        g.filter(1.04, &mut evs);
        assert_eq!(count_enter_presses(&evs), 1);
    }

    /// 確定 → Enter の離した通知 (確定の Enter の押下はアプリに届かなかった) → 次の Enter:
    /// 離した通知で、確定の後の Enter 用に残っていた取り除く権利が使い切られるので、
    /// 次の Enter (猶予の間でも、同じフレームでも) は本物の改行
    #[test]
    fn ime_release_expires_unused_post_commit_budget() {
        use egui::ImeEvent::*;
        let ime = |e: egui::ImeEvent| egui::Event::Ime(e);
        // 離した通知の後の別のフレームの Enter
        let mut g = ImeGuard::default();
        g.filter(1.0, &mut vec![ime(Enabled), ime(Preedit("あ".into()))]);
        g.filter(1.01, &mut vec![ime(Disabled), ime(Commit("あ".into()))]);
        let mut evs = vec![enter_release()];
        g.filter(1.02, &mut evs);
        assert_eq!(evs.len(), 1, "離した通知は通す");
        let mut evs = vec![enter()];
        g.filter(1.03, &mut evs);
        assert_eq!(count_enter_presses(&evs), 1, "次の Enter は本物");
        // 離した通知と Enter が同じフレーム
        let mut g = ImeGuard::default();
        g.filter(2.0, &mut vec![ime(Enabled), ime(Preedit("あ".into()))]);
        g.filter(2.01, &mut vec![ime(Disabled), ime(Commit("あ".into()))]);
        let mut evs = vec![enter_release(), enter()];
        g.filter(2.02, &mut evs);
        assert_eq!(count_enter_presses(&evs), 1);
        // 離した通知が無ければ、従来どおり確定の直後の Enter を 1 回だけ取り除く
        let mut g = ImeGuard::default();
        g.filter(3.0, &mut vec![ime(Enabled), ime(Preedit("あ".into()))]);
        g.filter(3.01, &mut vec![ime(Disabled), ime(Commit("あ".into()))]);
        let mut evs = vec![enter()];
        g.filter(3.02, &mut evs);
        assert_eq!(count_enter_presses(&evs), 0);
    }

    /// 確定 → (遅れて届く) Enter → 離した通知 → 次の Enter: 最後の Enter は本物の改行
    #[test]
    fn ime_late_confirm_enter_then_release_then_real_enter() {
        use egui::ImeEvent::*;
        let ime = |e: egui::ImeEvent| egui::Event::Ime(e);
        let mut g = ImeGuard::default();
        g.filter(1.0, &mut vec![ime(Enabled), ime(Preedit("あ".into()))]);
        g.filter(1.01, &mut vec![ime(Disabled), ime(Commit("あ".into()))]);
        let mut evs = vec![enter()];
        g.filter(1.02, &mut evs);
        assert_eq!(count_enter_presses(&evs), 0, "遅れて届いた確定の Enter");
        let mut evs = vec![enter_release(), enter()];
        g.filter(1.03, &mut evs);
        assert_eq!(count_enter_presses(&evs), 1, "離した後の Enter は本物");
    }

    /// 変換中の Enter → 確定 → 離した通知が来ないまま Enter: 同じ押下の続きとして取り除くが、
    /// 猶予を過ぎれば通す (離した通知が届かなくても、Enter が効かなくなり続けない)
    #[test]
    fn ime_enter_without_release_times_out() {
        use egui::ImeEvent::*;
        let ime = |e: egui::ImeEvent| egui::Event::Ime(e);
        let mut g = ImeGuard::default();
        g.filter(1.0, &mut vec![ime(Enabled), ime(Preedit("あ".into()))]);
        g.filter(1.01, &mut vec![enter()]);
        g.filter(1.02, &mut vec![ime(Disabled), ime(Commit("あ".into()))]);
        let mut evs = vec![enter()];
        g.filter(1.03, &mut evs);
        assert_eq!(count_enter_presses(&evs), 0, "同じ押下の続き");
        let mut evs = vec![enter()];
        g.filter(1.2, &mut evs);
        assert_eq!(count_enter_presses(&evs), 1, "猶予を過ぎたら通す");
    }

    /// 変換中の文字列なしに来る確定 (全角スペースなど) はそのまま入る
    #[test]
    fn ime_direct_commit_kept() {
        use egui::ImeEvent::*;
        let ime = |e: egui::ImeEvent| egui::Event::Ime(e);
        let mut h = Harness::new("");
        let mut g = ImeGuard::default();
        h.focus(ed());
        h.guarded(&mut g, 0.05, vec![ime(Enabled), ime(Preedit("あ".into()))]);
        h.guarded(&mut g, 0.05, vec![ime(Disabled), ime(Commit("あ".into())), ime(Disabled)]);
        h.guarded(&mut g, 0.05, vec![ime(Disabled)]);
        assert_eq!(h.text, "あ");
        // ImeGuard が Commit をそのまま通すことを確かめる (TextEdit への反映は egui 次第)
        let mut evs = vec![ime(Disabled), ime(Commit("\u{3000}".into())), ime(Disabled)];
        g.filter(h.t + 0.05, &mut evs);
        assert!(evs.contains(&ime(Commit("\u{3000}".into()))));
    }

    /// 確定せずに終わった変換の後、次の変換 (Enabled から始まる) の確定は捨てない
    #[test]
    fn ime_fake_commit_check_resets_on_enabled() {
        use egui::ImeEvent::*;
        let ime = |e: egui::ImeEvent| egui::Event::Ime(e);
        let mut g = ImeGuard::default();
        let mut evs = vec![ime(Enabled), ime(Preedit("あ".into())), ime(Disabled), ime(Disabled)];
        g.filter(0.0, &mut evs);
        let mut evs = vec![ime(Enabled), ime(Disabled), ime(Commit("\u{3000}".into())), ime(Disabled)];
        g.filter(1.0, &mut evs);
        assert!(evs.contains(&ime(Commit("\u{3000}".into()))));
    }

    /// Enter が次のフレームに来ても (直後なら) 改行を入れない。変換中の Enter も同様
    #[test]
    fn ime_confirm_enter_next_frame_suppressed() {
        let mut h = Harness::new("");
        let mut g = ImeGuard::default();
        h.focus(ed());
        h.guarded(
            &mut g,
            0.05,
            vec![egui::Event::Ime(egui::ImeEvent::Preedit("う".into()))],
        );
        // 変換中に Enter だけのフレーム、その次に Commit
        h.guarded(&mut g, 0.01, vec![enter()]);
        h.guarded(
            &mut g,
            0.01,
            vec![egui::Event::Ime(egui::ImeEvent::Commit("う".into()))],
        );
        // Commit の直後のフレームに Enter
        h.guarded(&mut g, 0.01, vec![enter()]);
        assert_eq!(h.text, "う");
    }

    /// IME を使わない Enter は改行になり、確定から時間が経った Enter も改行になる
    #[test]
    fn plain_enter_inserts_newline() {
        let mut h = Harness::new("");
        let mut g = ImeGuard::default();
        h.focus(ed());
        h.guarded(&mut g, 0.05, vec![enter()]);
        assert_eq!(h.text, "\n");
        h.guarded(
            &mut g,
            0.05,
            vec![egui::Event::Ime(egui::ImeEvent::Preedit("え".into()))],
        );
        h.guarded(
            &mut g,
            0.05,
            vec![egui::Event::Ime(egui::ImeEvent::Commit("え".into()))],
        );
        h.guarded(&mut g, 0.5, vec![enter()]);
        assert_eq!(h.text, "\nえ\n");
    }

    fn shift_enter() -> egui::Event {
        egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::SHIFT,
        }
    }

    /// 空白でインデントされた行の末尾で Enter: 同じ空白が次の行に入り、キャレットはその末尾
    #[test]
    fn auto_indent_spaces() {
        let mut h = Harness::with_indent("    abc");
        h.select(7, 7);
        h.frame(0.05, vec![enter()]);
        assert_eq!(h.text, "    abc\n    ");
        assert_eq!(editor_sel(&h.ctx, ed()), Some((12, 12)));
        // 続けて入力すると、インデントの後ろに入る
        h.type_text("x");
        assert_eq!(h.text, "    abc\n    x");
    }

    /// タブと空白の混在もそのまま写す
    #[test]
    fn auto_indent_tabs() {
        let mut h = Harness::with_indent("\t \tfoo");
        h.select(6, 6);
        h.frame(0.05, vec![enter()]);
        assert_eq!(h.text, "\t \tfoo\n\t \t");
        assert_eq!(editor_sel(&h.ctx, ed()), Some((10, 10)));
    }

    /// インデントの無い行では普通の改行
    #[test]
    fn auto_indent_none() {
        let mut h = Harness::with_indent("abc");
        h.select(3, 3);
        h.frame(0.05, vec![enter()]);
        assert_eq!(h.text, "abc\n");
        assert_eq!(editor_sel(&h.ctx, ed()), Some((4, 4)));
    }

    /// 2 行目以降でも、その行のインデントを使う
    #[test]
    fn auto_indent_uses_current_line() {
        let mut h = Harness::with_indent("a\n  b\nc");
        h.select(5, 5); // "  b" の末尾
        h.frame(0.05, vec![enter()]);
        assert_eq!(h.text, "a\n  b\n  \nc");
        assert_eq!(editor_sel(&h.ctx, ed()), Some((8, 8)));
    }

    /// キャレットがインデントの途中にあるときは、キャレットより前の空白だけを写す
    #[test]
    fn auto_indent_caret_inside_indent() {
        let mut h = Harness::with_indent("    abc");
        h.select(2, 2);
        h.frame(0.05, vec![enter()]);
        assert_eq!(h.text, "  \n    abc");
        assert_eq!(editor_sel(&h.ctx, ed()), Some((5, 5)));
    }

    /// 選択範囲は「改行 + インデント」に置き換わる
    #[test]
    fn auto_indent_replaces_selection() {
        let mut h = Harness::with_indent("  abcdef");
        h.select(4, 6); // "cd"
        h.frame(0.05, vec![enter()]);
        assert_eq!(h.text, "  ab\n  ef");
        assert_eq!(editor_sel(&h.ctx, ed()), Some((7, 7)));
    }

    /// Shift+Enter も Enter と同じ
    #[test]
    fn auto_indent_shift_enter() {
        let mut h = Harness::with_indent("  abc");
        h.select(5, 5);
        h.frame(0.05, vec![shift_enter()]);
        assert_eq!(h.text, "  abc\n  ");
    }

    /// 自動インデントが無効なら普通の改行
    #[test]
    fn auto_indent_off_plain_newline() {
        let mut h = Harness::new("    abc");
        h.select(7, 7);
        h.frame(0.05, vec![enter()]);
        assert_eq!(h.text, "    abc\n");
    }

    /// Ctrl+Z 1 回で改行とインデントが一緒に戻り、Ctrl+Y でやり直せる
    #[test]
    fn auto_indent_undo_redo_one_step() {
        let mut h = Harness::with_indent("    abc");
        h.select(7, 7);
        h.type_text("d");
        h.frame(2.0, vec![]); // 入力が落ち着いて履歴に区切りが入る (egui の通常の入力と同じ)
        h.frame(0.05, vec![enter()]);
        h.frame(0.05, vec![]);
        assert_eq!(h.text, "    abcd\n    ");
        h.key(Key::Z, Modifiers::COMMAND);
        assert_eq!(h.text, "    abcd");
        h.key(Key::Y, Modifiers::COMMAND);
        assert_eq!(h.text, "    abcd\n    ");
    }

    /// 同じフレームの入力の順序を保つ (先に来た文字の後ろで改行する)。
    /// Enter より前に本文を書き換える入力があるときは、その Enter を次のフレームへ持ち越して、
    /// 更新後の本文でインデントを求める
    #[test]
    fn auto_indent_keeps_event_order() {
        let mut h = Harness::with_indent("  a");
        h.select(3, 3);
        h.frame(0.05, vec![egui::Event::Text("b".into()), enter()]);
        assert_eq!(h.text, "  ab", "Enter は次のフレームへ持ち越される");
        assert_eq!(h.deferred.len(), 1);
        h.frame(0.05, vec![]);
        assert_eq!(h.text, "  ab\n  ");
        assert!(h.deferred.is_empty());
    }

    /// 同じフレームで、空白を入力してから Enter: 入力した空白がインデントとして引き継がれる
    #[test]
    fn auto_indent_sees_text_typed_earlier_in_the_frame() {
        let mut h = Harness::with_indent("");
        h.select(0, 0);
        h.frame(0.05, vec![egui::Event::Text("  ".into()), enter()]);
        h.frame(0.05, vec![]);
        assert_eq!(h.text, "  \n  ");
    }

    fn key_down(key: Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }

    /// 同じフレームで、キャレットを動かす入力 (矢印キー) の後に Enter が来ても、
    /// 動いた後の行のインデントを使う (Enter とその後ろは次のフレームへ持ち越される)
    #[test]
    fn auto_indent_sees_caret_moved_earlier_in_the_frame() {
        let mut h = Harness::with_indent("  a\nb");
        h.select(5, 5); // 2 行目 "b" の末尾 (インデントなし)
        h.frame(0.05, vec![key_down(Key::ArrowUp), enter()]);
        assert_eq!(h.deferred.len(), 1, "Enter は持ち越される");
        h.frame(0.05, vec![]);
        // 1 行目 ("  a") の、キャレットの位置までのインデント (空白 1 つ) が引き継がれる
        assert_eq!(h.text, " \n  a\nb");
        assert!(h.deferred.is_empty());
        // Home → Enter も同様 (Home 後の位置は行頭 = インデントなし)
        let mut h = Harness::with_indent("  a");
        h.select(3, 3);
        h.frame(0.05, vec![key_down(Key::Home), enter()]);
        h.frame(0.05, vec![]);
        assert_eq!(h.text, "\n  a");
        // 矢印キーだけの後ろの Enter でなければ、これまでどおり同じフレームで処理される
        let mut h = Harness::with_indent("  a");
        h.select(3, 3);
        h.frame(0.05, vec![enter()]);
        assert!(h.deferred.is_empty());
        assert_eq!(h.text, "  a\n  ");
    }

    /// 複数行を貼り付けた直後の Enter は、貼り付けた最後の行のインデントを使う
    #[test]
    fn auto_indent_after_multiline_paste_uses_pasted_last_line() {
        let mut h = Harness::with_indent("    old");
        h.select(7, 7);
        h.frame(0.05, vec![egui::Event::Paste("\n\t\tx".into()), enter()]);
        h.frame(0.05, vec![]);
        assert_eq!(h.text, "    old\n\t\tx\n\t\t");
    }

    /// Enter が 2 回あるときも、2 回目は 1 回目の結果の本文で処理される (順序も保たれる)
    #[test]
    fn auto_indent_two_enters_in_one_frame() {
        let mut h = Harness::with_indent("  a");
        h.select(3, 3);
        h.frame(0.05, vec![enter(), enter(), egui::Event::Text("z".into())]);
        h.frame(0.05, vec![]);
        h.frame(0.05, vec![]);
        assert_eq!(h.text, "  a\n  \n  z");
    }

    /// インデントは本文を複製せずに、キャレットから行頭へバイト列をたどって求める
    #[test]
    fn line_indent_scans_bytes_back_from_caret() {
        assert_eq!(line_indent("  \tabc", 6, false), "  \t");
        assert_eq!(line_indent("a\n  b", 5, false), "  ");
        assert_eq!(line_indent("a\n  b", 3, false), " ");
        assert_eq!(line_indent("abc", 3, false), "");
        assert_eq!(line_indent("あ\n  い", search::char_to_byte("あ\n  い", 4), false), "  ");
        assert_eq!(line_indent("  ", 100, false), "  ", "範囲外は末尾にそろえる");
        assert_eq!(line_indent("\u{3000}\u{3000}abc", 6, true), "\u{3000}\u{3000}");
        assert_eq!(line_indent(" \u{3000}\tx", 5, true), " \u{3000}\t");
        assert_eq!(line_indent("a\n\u{3000}b", 5, true), "\u{3000}");
        assert_eq!(line_indent("\u{3000}", 2, true), "", "全角スペースの途中では止まる");
        assert_eq!(line_indent("\u{3000}a", 3, false), "", "切のときは全角スペースを引き継がない");
        assert_eq!(line_indent(" \u{3000}x", 4, false), " ");
    }

    /// Markdown の強制改行の行の、次の行の行頭 (同じ段落の続き)
    #[test]
    fn md_hard_break_indent_rules() {
        let at_end = |t: &str| md_hard_break_indent(t, t.len());
        assert_eq!(at_end("- 項目  ").as_deref(), Some("  "));
        assert_eq!(at_end("  * abc   ").as_deref(), Some("    "));
        assert_eq!(at_end("12. abc  ").as_deref(), Some("    "));
        assert_eq!(at_end("1)  abc  ").as_deref(), Some("    "), "印の後ろの空白の数も幅に入れる");
        assert_eq!(at_end("> 引用  ").as_deref(), Some("> "));
        assert_eq!(at_end("> - 引用の項目\\").as_deref(), Some(">   "));
        assert_eq!(at_end("    続きの行  ").as_deref(), Some("    "));
        assert_eq!(at_end("- [ ] タスク  ").as_deref(), Some("  "));
        assert_eq!(at_end("x\r\n- a  ").as_deref(), Some("  "));
        assert_eq!(at_end("- 2024. 年  ").as_deref(), Some("  "), "項目の本文の数字は印にしない");
        // 強制改行でない行
        assert_eq!(at_end("- 項目 "), None, "空白 1 つは強制改行ではない");
        assert_eq!(at_end("- 項目"), None);
        assert_eq!(at_end("a\\\\"), None, "`\\\\` は文字の `\\`");
        assert_eq!(at_end("    "), None, "空白だけの行");
        // キャレットより後ろは見ない
        assert_eq!(md_hard_break_indent("- a  b", 5).as_deref(), Some("  "));
    }

    /// Markdown では、強制改行の行で Enter を押すと、同じ項目の続きの位置から始める。
    /// Markdown でない文書と、強制改行でない行は今までどおり
    #[test]
    fn auto_indent_after_md_hard_break() {
        for (md, src, want) in [
            (true, "- 項目  ", "- 項目  \n  "),
            (true, "> 引用  ", "> 引用  \n> "),
            (true, "- 項目", "- 項目\n"),
            (false, "- 項目  ", "- 項目  \n"),
        ] {
            let mut h = Harness::with_indent(src);
            h.markdown = md;
            let n = src.chars().count();
            h.select(n, n);
            h.frame(0.05, vec![enter()]);
            h.frame(0.05, vec![]);
            assert_eq!(h.text, want, "md = {md}, {src:?}");
        }
    }

    /// 全角スペースのインデントも、改行後に引き継ぐ
    #[test]
    fn auto_indent_carries_ideographic_space() {
        for (on, want) in [(false, "\u{3000}a\n"), (true, "\u{3000}a\n\u{3000}")] {
            let mut h = Harness::with_indent("\u{3000}a");
            h.indent_fullwidth = on;
            h.select(2, 2);
            h.frame(2.0, vec![]);
            h.frame(0.05, vec![enter()]);
            h.frame(0.05, vec![]);
            assert_eq!(h.text, want, "indent_fullwidth = {on}");
        }
    }

    /// Undo 後に改行すると、古い Redo は使えなくなる
    #[test]
    fn auto_indent_after_undo_clears_redo() {
        let mut h = Harness::with_indent("  a");
        h.select(3, 3);
        h.frame(2.0, vec![]);
        h.type_text("b");
        h.frame(2.0, vec![]);
        h.key(Key::Z, Modifiers::COMMAND);
        assert_eq!(h.text, "  a");
        h.frame(0.05, vec![enter()]);
        h.frame(0.05, vec![]);
        assert_eq!(h.text, "  a\n  ");
        h.key(Key::Y, Modifiers::COMMAND);
        assert_eq!(h.text, "  a\n  ");
    }

    /// IME の確定 Enter (ImeGuard が取り除く) は、インデントも含め何も挿入しない
    #[test]
    fn auto_indent_ime_confirm_enter_inserts_nothing() {
        let mut h = Harness::with_indent("  ");
        let mut g = ImeGuard::default();
        h.select(2, 2);
        h.guarded(
            &mut g,
            0.05,
            vec![egui::Event::Ime(egui::ImeEvent::Preedit("あ".into()))],
        );
        h.guarded(
            &mut g,
            0.05,
            vec![
                enter(),
                egui::Event::Ime(egui::ImeEvent::Commit("あ".into())),
            ],
        );
        h.guarded(&mut g, 0.01, vec![enter()]); // 確定直後の遅れた Enter
        assert_eq!(h.text, "  あ");
        // 時間が経てば通常の Enter としてインデント付きの改行になる
        h.guarded(&mut g, 0.5, vec![enter()]);
        assert_eq!(h.text, "  あ\n  ");
    }

    /// Ctrl+Enter ではインデント処理をしない (イベントを取り除かない)
    #[test]
    fn auto_indent_ignores_ctrl_enter() {
        let mut h = Harness::with_indent("  a");
        h.select(3, 3);
        let ev = egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::COMMAND,
        };
        h.frame(0.05, vec![ev]);
        assert!(!h.text.ends_with("\n  "));
    }

    /// Shift+Enter など Enter 以外・修飾付きの扱いは変えない (変換中でなければ素通し)
    #[test]
    fn guard_passes_other_events() {
        let mut g = ImeGuard::default();
        let mut ev = vec![enter(), egui::Event::Text("a".into())];
        g.filter(1.0, &mut ev);
        assert_eq!(ev.len(), 2);
    }

    /// 変換中の範囲: Preedit で未確定文字列の範囲になり、Commit / 空 Preedit / Disabled で消える
    #[test]
    fn preedit_range_tracks_composition() {
        let mut h = Harness::new("ab");
        let mut g = ImeGuard::default();
        h.focus(ed());
        let base = editor_sel(&h.ctx, ed()).map_or(0, |s| s.1);
        let range =
            |h: &Harness, g: &ImeGuard| preedit_range(g.composing, editor_sel(&h.ctx, ed()));
        let ime = |e: egui::ImeEvent| vec![egui::Event::Ime(e)];
        assert_eq!(range(&h, &g), None, "変換前は範囲なし");
        h.guarded(&mut g, 0.05, ime(egui::ImeEvent::Enabled));
        h.guarded(&mut g, 0.05, ime(egui::ImeEvent::Preedit("か".into())));
        assert_eq!(range(&h, &g), Some((base, base + 1)));
        h.guarded(&mut g, 0.05, ime(egui::ImeEvent::Preedit("かん".into())));
        assert_eq!(
            range(&h, &g),
            Some((base, base + 2)),
            "伸びても開始位置は同じ"
        );
        h.guarded(&mut g, 0.05, ime(egui::ImeEvent::Preedit(String::new())));
        assert_eq!(range(&h, &g), None, "取り消し (空 Preedit)");
        assert!(!h.text.contains('か'));
        h.guarded(&mut g, 0.05, ime(egui::ImeEvent::Preedit("字".into())));
        assert_eq!(range(&h, &g), Some((base, base + 1)));
        h.guarded(&mut g, 0.05, ime(egui::ImeEvent::Commit("字".into())));
        assert_eq!(range(&h, &g), None, "確定後は範囲なし");
        assert!(h.text.contains('字'));
        h.guarded(&mut g, 0.05, ime(egui::ImeEvent::Preedit("あ".into())));
        h.guarded(&mut g, 0.05, ime(egui::ImeEvent::Disabled));
        assert_eq!(range(&h, &g), None, "Disabled でも消える");
    }

    /// 改行をまたぐ未確定範囲が、行ごとの矩形に分割される
    #[test]
    fn preedit_rects_split_by_row() {
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |_| {}); // フォントを初期化
        let font = egui::FontId::monospace(14.0);
        let galley = ctx.fonts(|f| {
            f.layout(
                "abcd\nefgh".into(),
                font.clone(),
                egui::Color32::WHITE,
                f32::INFINITY,
            )
        });
        assert_eq!(preedit_rects(&galley, (1, 3)).len(), 1);
        let r = preedit_rects(&galley, (3, 7)); // "d" + 改行 + "ef"
        assert_eq!(r.len(), 2);
        assert!(r[0].min.y < r[1].min.y);
        assert!(r[0].width() > 0.0 && r[1].width() > 0.0);
        assert!(
            preedit_rects(&galley, (4, 5)).is_empty(),
            "改行だけは描かない"
        );
    }
}

/// アプリ全体の動き (開く・保存・閉じる) を、画面を出さずに確かめるテスト
#[cfg(test)]
mod app_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn status_items_hide_in_priority_order() {
        // base=300, 文字数=60, 改行=50
        // 全部入る
        assert_eq!(status_items_to_show(410.0, 300.0, 60.0, 50.0), (true, true));
        // 文字数だけ隠す
        assert_eq!(status_items_to_show(409.0, 300.0, 60.0, 50.0), (false, true));
        assert_eq!(status_items_to_show(350.0, 300.0, 60.0, 50.0), (false, true));
        // 改行も隠す
        assert_eq!(status_items_to_show(349.0, 300.0, 60.0, 50.0), (false, false));
        // それでも入らなくても、必須の 3 項目だけは (はみ出しても) 残る
        assert_eq!(status_items_to_show(100.0, 300.0, 60.0, 50.0), (false, false));
        // 改行混在の警告で改行の幅が大きいと、文字数より先に改行を隠すことはない
        assert_eq!(status_items_to_show(500.0, 300.0, 60.0, 190.0), (false, true));
    }

    #[test]
    fn 太字の基準線が通常の文字と揃う() {
        let t0 = std::time::Instant::now();
        let defs = build_font_definitions();
        eprintln!("build_font_definitions: {:?}", t0.elapsed());
        let bold = egui::FontFamily::Name(view::BOLD_FAMILY.into());
        if !defs.families.contains_key(&bold) {
            eprintln!("太字のフォントが無いので省略");
            return;
        }
        let sizes = [12.0, 14.0, 16.0, 20.0, 24.0, 28.0];
        for ppp in [1.0, 1.25, 1.5, 1.75, 2.0] {
            let diffs = bold_baseline_diffs(&defs, &sizes, ppp).expect("測れる");
            eprintln!("ppp {ppp}: {diffs:?}");
            for (size, d) in sizes.iter().zip(&diffs) {
                // 基準線は物理画素に丸められるので、1 画素 (論理では 1/ppp) までの差は残りうる
                assert!(d.abs() <= 1.0 / ppp + 0.01, "size {size} ppp {ppp}: 太字との差 {d}");
            }
        }
        // 補正なしでは、大きな文字ほど太字が下がる (補正が効いていることの確認)
        let mut raw = defs.clone();
        raw.font_data.get_mut("jp_bold").unwrap().tweak.baseline_offset_factor = 0.0;
        let before = bold_baseline_diffs(&raw, &[28.0], 1.0).unwrap()[0];
        let after = bold_baseline_diffs(&defs, &[28.0], 1.0).unwrap()[0];
        assert!(after.abs() < before.abs() || before.abs() < 1.0, "補正前 {before} 補正後 {after}");
        // 補正は太字用のフォントだけ (本文・UI のフォントは変えない)
        for (name, data) in &defs.font_data {
            if name != "jp_bold" {
                assert_eq!(data.tweak.baseline_offset_factor, 0.0, "{name}");
            }
        }
    }

    #[test]
    fn 日本語と英字の字形の上下がそろう() {
        let defs = build_font_definitions();
        let Some(data) = defs.font_data.get("jp_ui") else {
            eprintln!("日本語のフォントが無いので省略");
            return;
        };
        let f = data.tweak.y_offset_factor;
        eprintln!("y_offset_factor = {f}");
        assert!(f > 0.0 && f < 0.2, "日本語の字形を下げる補正 {f}");
        // 混ぜたときの「国」と「H」の中心の差が、日本語のフォントだけのときと
        // (物理画素の丸めの誤差を除いて) 同じになる
        for ppp in [1.0, 1.25, 1.5, 1.75, 1.76, 2.0, 2.5] {
            for size in [12.0, 14.0, 16.0, 20.0, 24.0, 28.0] {
                let (mix, native) = cjk_center_diffs(&defs, size, ppp).expect("測れる");
                assert!((mix - native).abs() <= 1.0 / ppp + 0.01, "ppp {ppp} size {size}: 混ぜたとき {mix} 日本語だけ {native}");
            }
        }
        // 補正なしでは、大きな文字で日本語が上にずれる (補正が効いていることの確認)
        let mut raw = defs.clone();
        raw.font_data.get_mut("jp_ui").unwrap().tweak.y_offset_factor = 0.0;
        let (mix, native) = cjk_center_diffs(&raw, 28.0, 2.0).unwrap();
        assert!(mix - native < -1.0, "補正なし: 混ぜたとき {mix} 日本語だけ {native}");
    }

    #[test]
    fn 色の範囲と検索の背景を重ねる() {
        use egui::Color32 as C;
        let font = egui::FontId::monospace(14.0);
        let text = "ab日本cd";
        let (red, blue, base, yellow) = (C::RED, C::BLUE, C::WHITE, C::YELLOW);
        let fg = vec![(0..2, red), (2..8, blue)];
        // 一致は「本」(5..8) と範囲外・文字の途中 (無視される)
        let bg = vec![(5..8, yellow), (3..4, yellow), (9..12, yellow)];
        let secs = merge_color_sections(text, &font, base, &fg, &bg);
        // 全体を隙間なく覆い、文字の境界で区切る
        let mut pos = 0;
        for s in &secs {
            assert_eq!(s.byte_range.start, pos);
            assert!(text.is_char_boundary(s.byte_range.end));
            pos = s.byte_range.end;
        }
        assert_eq!(pos, text.len());
        let at = |b: usize| secs.iter().find(|s| s.byte_range.contains(&b)).unwrap();
        assert_eq!(at(0).format.color, red);
        assert_eq!(at(0).format.background, C::TRANSPARENT);
        assert_eq!(at(2).format.color, blue);
        assert_eq!(at(5).format.color, blue, "一致の中でも文字色は Markdown の色");
        assert_eq!(at(5).format.background, yellow, "一致の背景は残る");
        assert_eq!(at(8).format.color, base, "色の範囲の外は基本色");
        // 色の範囲が無くても全体を覆う
        let only_bg = merge_color_sections(text, &font, base, &[], &[(2..5, yellow)]);
        assert_eq!(only_bg.iter().map(|s| s.byte_range.len()).sum::<usize>(), text.len());
        assert_eq!(only_bg[1].format.background, yellow);
        assert_eq!(only_bg[1].format.color, base);
    }

    #[test]
    fn markdown_の色のキャッシュ() {
        let ctx = egui::Context::default();
        let vis = egui::Visuals::dark();
        let mut cache = None;
        let t = "# a

**b**
";
        let c1 = md_source_colors(&mut cache, &ctx, 1, Some(5), t, &vis).unwrap();
        assert!(!c1.is_empty());
        let c2 = md_source_colors(&mut cache, &ctx, 1, Some(5), t, &vis).unwrap();
        assert!(Arc::ptr_eq(&c1, &c2), "同じ版は使い回す");
        // 2 回目のレイアウト (版を渡さない) は、覚えずにその場で求める
        let t2 = "# a

**bb**
";
        let c3 = md_source_colors(&mut cache, &ctx, 1, None, t2, &vis).unwrap();
        assert!(!Arc::ptr_eq(&c1, &c3));
        let c4 = md_source_colors(&mut cache, &ctx, 1, Some(5), t, &vis).unwrap();
        assert!(Arc::ptr_eq(&c1, &c4), "覚えているものは壊さない");
        // 版・配色が変われば作り直す
        let c5 = md_source_colors(&mut cache, &ctx, 1, Some(6), t, &vis).unwrap();
        assert!(!Arc::ptr_eq(&c1, &c5));
        let c6 = md_source_colors(&mut cache, &ctx, 1, Some(6), t, &egui::Visuals::light()).unwrap();
        assert!(!Arc::ptr_eq(&c5, &c6));
        assert!(md_source_colors(&mut cache, &ctx, 1, Some(7), "", &vis).is_none());
    }

    /// テストごとの作業フォルダ (終わると削除)
    struct Tmp(PathBuf);
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    impl Tmp {
        fn new() -> Self {
            let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let d =
                std::env::temp_dir().join(format!("rs_editor_app_{}_{}", std::process::id(), n));
            std::fs::create_dir_all(&d).unwrap();
            Tmp(d)
        }
        fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let p = self.0.join(name);
            std::fs::write(&p, bytes).unwrap();
            p
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 1 つのウィンドウだけを持つ `Core` (以前の `App` と同じ見た目で、テストから操作する)。
    /// ウィンドウ固有の状態 (`status`・`find`・`modals`・`active` など) は `Deref` でそのまま
    /// 見え、タブ番号での文書の参照は `app[i]`、共有の状態は `app.core.sh` から参照する
    struct TestApp {
        core: Core,
        wid: WindowId,
    }

    impl TestApp {
        fn blank(ctx: egui::Context) -> Self {
            let mut core = Core::new(ctx);
            let wid = core.add_window();
            TestApp { core, wid }
        }

        fn window(&self) -> &WindowState {
            self.core
                .windows
                .iter()
                .find(|w| w.ui.id == self.wid)
                .unwrap()
        }

        fn window_mut(&mut self) -> &mut WindowState {
            let wid = self.wid;
            self.core
                .windows
                .iter_mut()
                .find(|w| w.ui.id == wid)
                .unwrap()
        }

        /// このウィンドウに対する操作を実行する
        fn ctl<R>(&mut self, f: impl FnOnce(&mut Ctl<'_>) -> R) -> R {
            self.core.with_window(self.wid, f).unwrap()
        }

        fn n_tabs(&self) -> usize {
            self.window().tabs.len()
        }

        /// タブの並びの順の文書
        fn tabs_iter(&self) -> impl Iterator<Item = &Doc> + '_ {
            self.window().tabs.iter().map(|id| &self.core.docs[id])
        }

        fn modal(&self) -> Option<&Modal> {
            self.window().ui.modals.front()
        }

        fn run(&mut self, ctx: &egui::Context, act: Action) {
            self.ctl(|c| c.run(ctx, act));
        }

        fn open_path(&mut self, p: PathBuf) {
            self.ctl(|c| c.open_path(p));
        }

        fn new_doc(&mut self) {
            self.ctl(|c| c.new_doc());
        }

        fn write_doc(
            &mut self,
            ctx: &egui::Context,
            idx: usize,
            path: PathBuf,
            then: Then,
            ok: Confirmed,
        ) -> bool {
            self.ctl(|c| c.write_doc(ctx, idx, path, then, ok))
        }

        /// ウィンドウのフレーム (`editor_window_frame`) と同じ手順 (設定の保存は除く)
        fn update_ui(&mut self, ctx: &egui::Context, hwnd: isize) {
            self.update_ui_with(ctx, hwnd, Vec::new());
        }

        fn update_ui_with(&mut self, ctx: &egui::Context, hwnd: isize, extra: Vec<Action>) {
            self.ctl(|c| {
                c.update_ui_with(ctx, hwnd, extra);
                c.end_frame(ctx);
            });
        }

        /// `Host::raw_input_hook` と同じ (ウィンドウの入力の整理)
        fn hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
            self.ctl(|c| c.raw_input_hook(ctx, raw));
        }

        fn push_modal(&mut self, m: Modal) {
            self.ctl(|c| c.push_modal(m));
        }

        fn poll_loads(&mut self, ctx: &egui::Context) {
            self.ctl(|c| c.poll_loads(ctx));
        }

        fn close_now(&mut self, idx: usize) {
            self.ctl(|c| c.close_now(idx));
        }
    }

    impl std::ops::Deref for TestApp {
        type Target = WinUi;
        fn deref(&self) -> &WinUi {
            &self.window().ui
        }
    }

    impl std::ops::DerefMut for TestApp {
        fn deref_mut(&mut self) -> &mut WinUi {
            &mut self.window_mut().ui
        }
    }

    impl std::ops::Index<usize> for TestApp {
        type Output = Doc;
        fn index(&self, i: usize) -> &Doc {
            &self.core.docs[&self.window().tabs[i]]
        }
    }

    impl std::ops::IndexMut<usize> for TestApp {
        fn index_mut(&mut self, i: usize) -> &mut Doc {
            let id = self.window().tabs[i];
            self.core.docs.get_mut(&id).unwrap()
        }
    }

    fn app() -> TestApp {
        TestApp::blank(egui::Context::default())
    }

    /// バックグラウンドの読み込みがすべて終わるまで待つ
    fn wait_loads(app: &mut TestApp) {
        let ctx = app.core.sh.ctx.clone();
        for _ in 0..1000 {
            app.poll_loads(&ctx);
            if app.core.sh.loads.is_empty() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("読み込みが終わらない");
    }

    /// 実行中の読み込みを、スレッドの終了まで待って、結果を取り込む直前の状態にそろえる
    /// (結果は取り込まずに、次の `poll_loads` で必ず取り込まれるようにする。待ち時間に頼らない)
    fn settle_loads(app: &mut TestApp) {
        for l in app.core.sh.loads.iter_mut() {
            let r = l.rx.recv().unwrap_or_else(|_| {
                Err(fileio::LoadError::Message("読み込みが中断されました".into()))
            });
            let (tx, rx) = mpsc::channel();
            tx.send(r).unwrap();
            l.rx = rx;
        }
    }

    fn open(app: &mut TestApp, p: &Path) {
        app.open_path(p.to_path_buf());
        wait_loads(app);
    }

    /// 解析をやり直すかの判定: 最初は即、版が同じなら不要、版が違えば入力が止まってから
    #[test]
    fn md_reparse_gating() {
        assert!(should_reparse(None, 5, 0.0), "キャッシュが無ければ待たずに解析する");
        assert!(!should_reparse(Some(5), 5, 10.0), "版が同じなら解析しない");
        assert!(!should_reparse(Some(4), 5, 0.05), "入力の途中は待つ");
        assert!(should_reparse(Some(4), 5, MD_DEBOUNCE_SECS), "入力が止まったら解析する");
        assert!(should_reparse(Some(4), 5, f64::INFINITY));
        // Doc 経由: 版が変わるまで解析し直さず、入力の途中は待ち時間を返す
        let mut d = Doc::blank(1, 1);
        d.text = "# a".into();
        assert_eq!(d.md_refresh(0.0), None);
        assert_eq!(d.md.as_ref().map(|c| c.rev), Some(0));
        d.text.push('b');
        d.edited();
        d.last_edit_at = Some(1.0);
        let wait = d.md_refresh(1.05).expect("入力の途中は待つ");
        assert!(wait > 0.0 && wait <= MD_DEBOUNCE_SECS);
        assert_eq!(d.md.as_ref().map(|c| c.rev), Some(0), "まだ古いまま");
        assert_eq!(d.md_refresh(1.3), None);
        assert_eq!(d.md.as_ref().map(|c| c.rev), Some(d.rev));
    }

    /// 表示モードの切り替えは、本文・変更あり・版を変えない。Ctrl+E は Markdown のタブだけ
    #[test]
    fn md_view_mode_switch_keeps_document() {
        let t = Tmp::new();
        let md = t.file("a.md", b"# t

body
");
        let txt = t.file("b.txt", b"plain");
        let mut app = app();
        open(&mut app, &md);
        open(&mut app, &txt);
        let ctx = app.core.sh.ctx.clone();
        let md_idx = app.tabs_iter().position(|d| d.path.as_deref() == Some(md.as_path())).unwrap();
        let txt_idx = 1 - md_idx;
        assert_eq!(app[md_idx].view_mode, ViewMode::Split, "初回の既定は分割");
        assert_eq!(app[txt_idx].view_mode, ViewMode::Source);
        edit(&mut app, md_idx, |s| s.push('x'));
        let (text, rev, dirty) = (app[md_idx].text.clone(), app[md_idx].rev, app[md_idx].dirty);
        assert!(dirty);
        app.active = md_idx;
        let mut modes = Vec::new();
        for _ in 0..3 {
            app.run(&ctx, Action::CycleView);
            modes.push(app[md_idx].view_mode);
        }
        assert_eq!(modes, [ViewMode::Preview, ViewMode::Source, ViewMode::Split]);
        for m in ViewMode::ALL {
            app.run(&ctx, Action::SetView(m));
            assert_eq!(app[md_idx].view_mode, m);
            assert_eq!(app.core.sh.markdown_view, m, "最後に選んだモードを覚える");
        }
        assert_eq!((app[md_idx].text.as_str(), app[md_idx].rev, app[md_idx].dirty), (text.as_str(), rev, dirty));
        // Markdown でないタブでは、何も起きない
        app.active = txt_idx;
        app.run(&ctx, Action::CycleView);
        app.run(&ctx, Action::SetView(ViewMode::Preview));
        assert_eq!(app[txt_idx].view_mode, ViewMode::Source);
        assert!(!app[txt_idx].dirty);
        // 新しく開く .md は、最後に選んだモード
        app.run(&ctx, Action::SetView(ViewMode::Split)); // 無効 (最後に選んだモードは変わらない)
        app.active = md_idx;
        app.run(&ctx, Action::SetView(ViewMode::Preview));
        let md2 = t.file("c.md", b"x");
        open(&mut app, &md2);
        let i2 = app.tabs_iter().position(|d| d.path.as_deref() == Some(md2.as_path())).unwrap();
        assert_eq!(app[i2].view_mode, ViewMode::Preview);
    }

    /// 名前を付けて保存で拡張子が変わると、モードも変わる
    #[test]
    fn md_save_as_updates_view_mode() {
        let t = Tmp::new();
        let mut app = app();
        app.core.sh.markdown_view = ViewMode::Preview;
        let ctx = app.core.sh.ctx.clone();
        assert_eq!(app[0].view_mode, ViewMode::Source);
        let md = t.0.join("n.md");
        assert!(app.write_doc(&ctx, 0, md.clone(), Then::None, Confirmed::default()));
        assert_eq!(app[0].view_mode, ViewMode::Preview, ".md になったら最後に選んだモード");
        app[0].view_mode = ViewMode::Source;
        assert!(app.write_doc(&ctx, 0, md, Then::None, Confirmed::default()));
        assert_eq!(app[0].view_mode, ViewMode::Source, "同じ場所への保存では変えない");
        assert!(app.write_doc(&ctx, 0, t.0.join("n.txt"), Then::None, Confirmed::default()));
        assert_eq!(app[0].view_mode, ViewMode::Source, ".md でなくなったらソース");
        app[0].view_mode = ViewMode::Split; // (あり得ない状態でも .md 以外ならソースとして扱う)
        assert!(!app[0].shows_preview() && app[0].shows_source());
    }

    // ---- 書式の帯の段階 (dev14) ----

    #[test]
    fn format_bar_layout_stages() {
        let full = [50.0, 30.0, 30.0, 40.0, 40.0, 100.0, 40.0, 40.0];
        let compact = [20.0, 20.0, 20.0, 20.0, 20.0, 70.0, 20.0, 20.0];
        let sp = 4.0;
        let tot = |w: &[f32]| w.iter().map(|x| x + sp).sum::<f32>();
        // 広い: 全部・文字つき
        assert_eq!(format_bar_layout(tot(&full), &full, &compact, 20.0, sp), (false, 8));
        assert_eq!(format_bar_layout(2000.0, &full, &compact, 20.0, sp), (false, 8));
        // 中くらい: 全部・記号だけ
        let mid = tot(&full) - 1.0;
        assert_eq!(format_bar_layout(mid, &full, &compact, 20.0, sp), (true, 8));
        assert_eq!(format_bar_layout(tot(&compact), &full, &compact, 20.0, sp), (true, 8));
        // 狭い: 入る分だけ (右から順に「…」へ)
        let narrow = tot(&compact) - 1.0;
        let (c, n) = format_bar_layout(narrow, &full, &compact, 20.0, sp);
        assert!(c && n < 8);
        let (_, n2) = format_bar_layout(100.0, &full, &compact, 20.0, sp);
        assert!(n2 < n);
        // 並べた分と「…」が幅に収まる
        let used: f32 = compact[..n2].iter().map(|x| x + sp).sum::<f32>() + 20.0 + sp;
        assert!(used <= 100.0);
        // 極端に狭くても落ちない
        for a in [0.0, -5.0, 1.0, f32::NAN] {
            let (_, n) = format_bar_layout(a, &full, &compact, 20.0, sp);
            assert!(n <= 8);
        }
        assert_eq!(format_bar_layout(10.0, &[], &[], 20.0, sp).1, 0);
    }

    #[test]
    fn format_bar_labels_match() {
        for idx in 0..BAR_ITEMS {
            if idx == BAR_HEADING {
                continue;
            }
            assert!(!bar_label(idx, false).is_empty() && !bar_label(idx, true).is_empty());
            let _ = bar_item(idx, &Default::default());
        }
        assert_eq!(heading_short(0), "本文");
        assert_eq!(heading_short(2), "H2");
    }

    /// 狭い列でも、書式の帯とプレビュー本文が列の幅をはみ出さない
    #[test]
    fn md_preview_stays_within_narrow_column() {
        let t = Tmp::new();
        let long = "Alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigma tau
";
        let md = t.file("a.md", format!("# Title

{long}
- item
").as_bytes());
        let mut app = app();
        open(&mut app, &md);
        let ctx = app.core.sh.ctx.clone();
        app.run(&ctx, Action::SetView(ViewMode::Preview));
        let mut time = 0.0;
        for w in [800.0f32, 400.0, 260.0, 150.0, 80.0] {
            let mut last = 0.0;
            for _ in 0..4 {
                time += 0.05;
                let raw = egui::RawInput {
                    time: Some(time),
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, 600.0))),
                    ..Default::default()
                };
                let _ = ctx.run(raw, |ctx| app.update_ui(ctx, 0));
                last = ctx.used_rect().max.x;
            }
            // 画面の幅が約 263 より狭いときは、他の部品 (タブの列など) の最小幅で決まる
            assert!(last <= w.max(264.0) + 1.0, "幅 {w} の画面で {last} まで使っている");
        }
    }

    // ---- プレビューでの段落・見出しの直接編集 (dev8) ----

    /// プレビューだけのタブで、段落 (見出しでない) をクリックして編集に入る。
    /// 画面の位置は決め打ちせず、上から順にクリックして探す
    fn enter_paragraph_edit(ctx: &egui::Context, app: &mut TestApp, t: &mut f64) {
        let ptr = |y: f32, p: Option<bool>| {
            let pos = egui::pos2(30.0, y);
            let mut v = vec![egui::Event::PointerMoved(pos)];
            if let Some(pressed) = p {
                v.push(egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Modifiers::NONE,
                });
            }
            v
        };
        let mut y = 60.0;
        while y < 400.0 {
            for ev in [ptr(y, None), ptr(y, Some(true)), ptr(y, Some(false)), vec![], vec![]] {
                frame(ctx, app, t, ev, false);
            }
            if app.md_edit_info.is_some_and(|(_, i)| i.level.is_none()) {
                return;
            }
            y += 8.0;
        }
        panic!("段落をクリックできなかった");
    }

    fn key_ev(key: Key, modifiers: Modifiers) -> egui::Event {
        egui::Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers }
    }

    const CTRL_MOD: Modifiers = Modifiers { alt: false, ctrl: true, shift: false, mac_cmd: false, command: true };

    /// プレビューでの編集が本文に入り、ソースの履歴で Undo / Redo できる (続けて打った文字は 1 つにまとまる)
    #[test]
    fn md_preview_edit_goes_through_source_history() {
        let t = Tmp::new();
        let src = "# 見出し\n\nAlpha beta\n\nGamma\n";
        let md = t.file("a.md", src.as_bytes());
        let mut app = app();
        open(&mut app, &md);
        let ctx = app.core.sh.ctx.clone();
        app.run(&ctx, Action::SetView(ViewMode::Preview));
        let mut time = 0.0;
        for _ in 0..3 {
            frame(&ctx, &mut app, &mut time, vec![], false);
        }
        enter_paragraph_edit(&ctx, &mut app, &mut time);
        assert!(!app[0].dirty);
        // 続けて打った 2 文字
        frame(&ctx, &mut app, &mut time, vec![key_ev(Key::End, Modifiers::NONE)], false);
        frame(&ctx, &mut app, &mut time, vec![egui::Event::Text("!".into())], false);
        frame(&ctx, &mut app, &mut time, vec![egui::Event::Text("?".into())], false);
        assert_eq!(app[0].text, "# 見出し\n\nAlpha beta!?\n\nGamma\n");
        assert!(app[0].dirty);
        assert_eq!(app[0].md.as_ref().map(|m| m.rev), Some(app[0].rev), "すぐ解析し直す");
        // 太字 (区切り)
        frame(&ctx, &mut app, &mut time, vec![key_ev(Key::A, CTRL_MOD)], false);
        frame(&ctx, &mut app, &mut time, vec![key_ev(Key::B, CTRL_MOD)], false);
        assert_eq!(app[0].text, "# 見出し\n\n**Alpha beta!?**\n\nGamma\n");
        // Undo: 太字 → 打った文字 → 元
        frame(&ctx, &mut app, &mut time, vec![key_ev(Key::Z, CTRL_MOD)], false);
        assert_eq!(app[0].text, "# 見出し\n\nAlpha beta!?\n\nGamma\n");
        frame(&ctx, &mut app, &mut time, vec![key_ev(Key::Z, CTRL_MOD)], false);
        assert_eq!(app[0].text, src);
        assert!(!app[0].dirty, "元に戻れば変更なし");
        // 編集は続けられる (編集中のブロックは作り直される)
        frame(&ctx, &mut app, &mut time, vec![], false);
        // Redo
        frame(&ctx, &mut app, &mut time, vec![key_ev(Key::Y, CTRL_MOD)], false);
        assert_eq!(app[0].text, "# 見出し\n\nAlpha beta!?\n\nGamma\n");
        frame(&ctx, &mut app, &mut time, vec![key_ev(Key::Z, Modifiers { shift: true, ..CTRL_MOD })], false);
        assert_eq!(app[0].text, "# 見出し\n\n**Alpha beta!?**\n\nGamma\n");
    }

    /// 書式メニュー・ツールバーの指示 (`Action::Format`) が編集中のブロックに届く。編集中でなければ何も起きない
    #[test]
    fn md_preview_format_action_applies() {
        let t = Tmp::new();
        let md = t.file("a.md", "Alpha beta\n".as_bytes());
        let mut app = app();
        open(&mut app, &md);
        let ctx = app.core.sh.ctx.clone();
        app.run(&ctx, Action::SetView(ViewMode::Preview));
        let mut time = 0.0;
        for _ in 0..3 {
            frame(&ctx, &mut app, &mut time, vec![], false);
        }
        app.run(&ctx, Action::Format(view::FormatCmd::Heading(2)));
        frame(&ctx, &mut app, &mut time, vec![], false);
        assert_eq!(app[0].text, "Alpha beta\n", "編集中でなければ何もしない");
        enter_paragraph_edit(&ctx, &mut app, &mut time);
        app.run(&ctx, Action::Format(view::FormatCmd::Heading(2)));
        frame(&ctx, &mut app, &mut time, vec![], false);
        assert_eq!(app[0].text, "## Alpha beta\n");
        assert_eq!(app.md_edit_info.map(|(_, i)| i.level), Some(Some(2)));
        assert!(app[0].dirty);
    }

    /// 分割表示で、ソースを編集した直後 (解析結果が古い間) は、プレビューから書き換えない
    #[test]
    fn md_preview_does_not_edit_with_stale_parse() {
        let t = Tmp::new();
        let md = t.file("a.md", "Alpha beta\n".as_bytes());
        let mut app = app();
        open(&mut app, &md);
        let ctx = app.core.sh.ctx.clone();
        app.run(&ctx, Action::SetView(ViewMode::Preview));
        let mut time = 0.0;
        for _ in 0..3 {
            frame(&ctx, &mut app, &mut time, vec![], false);
        }
        enter_paragraph_edit(&ctx, &mut app, &mut time);
        // 本文だけ変えて版を上げる (解析結果は古いまま)
        app[0].text.push_str("\nZ\n");
        app[0].edited();
        app[0].last_edit_at = Some(time);
        frame(&ctx, &mut app, &mut time, vec![egui::Event::Text("x".into())], false);
        assert_eq!(app[0].text, "Alpha beta\n\nZ\n");
    }

    /// プレビューだけのタブで検索・置換すると分割に切り替わる。描画しても本文は変わらない
    #[test]
    fn md_find_switches_preview_to_split_and_frames_run() {
        let t = Tmp::new();
        let md = t.file("a.md", "# 見出し\n\nabc abc\n".as_bytes());
        let mut app = app();
        open(&mut app, &md);
        let ctx = app.core.sh.ctx.clone();
        let mut time = 0.0;
        for m in ViewMode::ALL {
            app.run(&ctx, Action::SetView(m));
            let _ = frame(&ctx, &mut app, &mut time, vec![], false);
            assert!(!app[0].dirty);
        }
        assert!(app[0].md.is_none() || app[0].view_mode != ViewMode::Source);
        app.find.query = "abc".into();
        app.run(&ctx, Action::SetView(ViewMode::Preview));
        app.run(&ctx, Action::FindNext);
        assert_eq!(app[0].view_mode, ViewMode::Split);
        app.run(&ctx, Action::SetView(ViewMode::Preview));
        app.find.replacement = "z".into();
        app.run(&ctx, Action::ReplaceAll);
        assert_eq!(app[0].view_mode, ViewMode::Split);
        assert!(app[0].text.contains("z z"));
        // プレビューのダブルクリック: 原文の位置へカーソルを移して分割にする (全角は文字位置に直す)
        app.run(&ctx, Action::SetView(ViewMode::Preview));
        let byte = app[0].text.find("z z").unwrap();
        app.ctl(|c| c.jump_from_preview(&ctx, byte));
        assert_eq!(app[0].view_mode, ViewMode::Split);
        assert_eq!(app[0].cursor_idx, "# 見出し\n\n".chars().count());
        assert_eq!(app.scroll_req, Some((app[0].id, app[0].cursor_idx)));
        assert!(app.focus_editor);
    }

    /// 文書を編集した状態にする (編集欄の変更と同じ手順)
    fn edit(app: &mut TestApp, idx: usize, f: impl FnOnce(&mut String)) {
        let d = &mut app[idx];
        f(&mut d.text);
        d.edited();
        d.update_dirty();
    }

    fn frame(
        ctx: &egui::Context,
        app: &mut TestApp,
        t: &mut f64,
        events: Vec<egui::Event>,
        close: bool,
    ) -> egui::FullOutput {
        *t += 0.05;
        let mut raw = egui::RawInput {
            time: Some(*t),
            events,
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        if close {
            raw.viewports
                .get_mut(&egui::ViewportId::ROOT)
                .unwrap()
                .events
                .push(egui::ViewportEvent::Close);
        }
        ctx.run(raw, |ctx| app.update_ui(ctx, 0))
    }

    fn cancels_close(out: &egui::FullOutput) -> bool {
        out.viewport_output
            .get(&egui::ViewportId::ROOT)
            .is_some_and(|v| {
                v.commands
                    .iter()
                    .any(|c| matches!(c, ViewportCommand::CancelClose))
            })
    }

    /// 現在の確認の画面で「保存する側」の答えを選んで実行する
    fn confirm(app: &mut TestApp) {
        let ctx = app.core.sh.ctx.clone();
        let act = match app.modal().cloned() {
            Some(Modal::Lossy {
                id,
                path,
                then,
                ok,
                ..
            }) => Action::SaveConfirmed {
                id,
                path,
                then,
                ok: Confirmed { lossy: true, ..ok },
            },
            Some(Modal::LossyLoad {
                id,
                path,
                then,
                ok,
            }) => Action::SaveConfirmed {
                id,
                path,
                then,
                ok: Confirmed {
                    lossy_load: true,
                    ..ok
                },
            },
            Some(Modal::Conflict {
                id,
                path,
                then,
                ok,
                seen,
            }) => Action::SaveConfirmed {
                id,
                path,
                then,
                ok: Confirmed {
                    conflict: Some(seen),
                    ..ok
                },
            },
            _ => panic!("確認の画面ではない"),
        };
        app.run(&ctx, act);
    }

    /// 同じファイルを開き直しても、新しいタブは増えず、既存のタブに切り替わる
    #[test]
    fn opening_same_file_activates_existing_tab() {
        let t = Tmp::new();
        let a = t.file("a.txt", b"aaa");
        let b = t.file("b.txt", b"bbb");
        let mut app = app();
        // 読み込み中に同じファイルを 2 回頼んでも、読み込みは 1 つだけ
        app.open_path(a.clone());
        app.open_path(a.clone());
        assert_eq!(app.core.sh.loads.len(), 1);
        wait_loads(&mut app);
        open(&mut app, &b);
        assert_eq!(app.n_tabs(), 2);
        assert_eq!(app.active, 1);
        // 別の書き方 (./ を挟む、大文字小文字違い) でも同じファイル
        open(&mut app, &t.0.join(".").join("a.txt"));
        assert_eq!(app.n_tabs(), 2);
        assert_eq!(app.active, 0);
        if cfg!(windows) {
            app.active = 1;
            open(&mut app, &t.0.join("A.TXT"));
            assert_eq!(app.n_tabs(), 2);
            assert_eq!(app.active, 0);
        }
    }

    /// 開けなかったファイルは、エラーを表示する (タブは増えない)
    #[test]
    fn open_failure_shows_error() {
        let t = Tmp::new();
        let mut app = app();
        open(&mut app, &t.0.join("none.txt"));
        assert!(matches!(app.modal(), Some(Modal::Info(_))));
        assert_eq!(app.n_tabs(), 1);
        assert!(app[0].path.is_none());
        // UTF-32 は未対応として開かない (UTF-16 としても読める形なので、その選択肢を出す)
        let u32p = t.file("u32.txt", &[0xFF, 0xFE, 0, 0, b'a', 0, 0, 0]);
        app.modals.clear();
        open(&mut app, &u32p);
        assert!(matches!(
            app.modal(),
            Some(Modal::Utf32 { name: "UTF-32 LE", as_utf16: Some(Enc::Utf16Le), .. })
        ));
        assert!(app[0].path.is_none());
        // 「UTF-16 として開く」を選ぶと、UTF-16 LE (BOM 付き) で開く
        let ctx = app.core.sh.ctx.clone();
        app.run(&ctx, Action::OpenAs(u32p.clone(), Enc::Utf16Le));
        wait_loads(&mut app);
        assert!(app.modal().is_none());
        assert_eq!(app[0].path.as_deref(), Some(u32p.as_path()));
        assert_eq!(app[0].enc, Enc::Utf16Le);
        assert_eq!(app[0].text, "\u{0}a\u{0}");
        // UTF-32 BE は UTF-16 としては読めないので、選択肢は出さない
        let be = t.file("u32be.txt", &[0, 0, 0xFE, 0xFF, 0, 0, 0, b'a']);
        open(&mut app, &be);
        assert!(matches!(
            app.modal(),
            Some(Modal::Utf32 { name: "UTF-32 BE", as_utf16: None, .. })
        ));
    }

    /// 先頭が U+0000 の UTF-16 LE は、UTF-32 として断らずに UTF-16 で開く
    #[test]
    fn utf16_starting_with_nul_opens_as_utf16() {
        let t = Tmp::new();
        let p = t.file("nul.txt", &[0xFF, 0xFE, 0x00, 0x00, 0x41, 0x00]);
        let mut app = app();
        open(&mut app, &p);
        assert!(app.modal().is_none());
        assert_eq!(app[0].enc, Enc::Utf16Le);
        assert_eq!(app[0].text, "\u{0}A");
    }

    /// 大きなファイルは、読み込む前に確認する
    #[test]
    fn large_file_asks_before_loading() {
        let t = Tmp::new();
        let p = t.0.join("big.bin");
        let f = std::fs::File::create(&p).unwrap();
        f.set_len(fileio::LARGE_FILE_BYTES + 1).unwrap();
        drop(f);
        let mut app = app();
        app.open_path(p);
        assert!(matches!(app.modal(), Some(Modal::ConfirmLargeOpen { .. })));
        assert!(app.core.sh.loads.is_empty());
    }

    /// 変更のない文書の上書き保存は何も書かない (デコードできなかったバイト・混在した改行を保つ)
    #[test]
    fn unmodified_save_writes_nothing() {
        let t = Tmp::new();
        let bad = [
            0xEF, 0xBB, 0xBF, b'a', 0xFF, b'b', b'\r', b'\n', b'c', b'\n', b'd', b'\r',
        ];
        let p = t.file("bad.txt", &bad);
        let mut app = app();
        open(&mut app, &p);
        assert!(app[0].lossy_load);
        assert!(app.status.contains("デコード"));
        assert!(app.status.contains("混在"), "{}", app.status);
        assert!(app.status.contains("CRLF"));
        let ctx = app.core.sh.ctx.clone();
        app.run(&ctx, Action::Save);
        assert!(app.status.contains("変更はありません"));
        assert!(app.modal().is_none());
        assert_eq!(std::fs::read(&p).unwrap(), bad);
    }

    /// 読み込み時にデコードできなかったバイトがあるファイルへの上書きは、確認する
    #[test]
    fn lossy_load_overwrite_asks_first() {
        let t = Tmp::new();
        let bad = [0xEF, 0xBB, 0xBF, b'a', 0xFF, b'b'];
        let p = t.file("bad.txt", &bad);
        let mut app = app();
        open(&mut app, &p);
        let ctx = app.core.sh.ctx.clone();
        app.run(&ctx, Action::SetEol(Eol::Lf));
        assert!(app[0].dirty);
        app.run(&ctx, Action::Save);
        assert!(matches!(app.modal(), Some(Modal::LossyLoad { .. })));
        assert_eq!(std::fs::read(&p).unwrap(), bad, "確認の前には書かない");
        confirm(&mut app);
        assert_eq!(
            std::fs::read(&p).unwrap(),
            [0xEF, 0xBB, 0xBF, b'a', 0xEF, 0xBF, 0xBD, b'b']
        );
        assert!(!app[0].lossy_load);
        assert!(!app[0].dirty);
        assert!(app.modal().is_none());
    }

    /// 別の名前への保存は、元のバイトを壊さないので確認しない
    #[test]
    fn lossy_load_save_as_other_path_needs_no_confirmation() {
        let t = Tmp::new();
        let p = t.file("bad.txt", &[0xEF, 0xBB, 0xBF, b'a', 0xFF, b'b']);
        let mut app = app();
        open(&mut app, &p);
        let ctx = app.core.sh.ctx.clone();
        let other = t.0.join("other.txt");
        assert!(app.write_doc(&ctx, 0, other.clone(), Then::None, Confirmed::default()));
        assert!(other.exists());
        assert_eq!(std::fs::read(&p).unwrap(), [0xEF, 0xBB, 0xBF, b'a', 0xFF, b'b']);
    }

    /// 開いた後に外部で変更されたファイルへの上書きは確認し、確認後は閉じる操作も再開する
    #[test]
    fn external_change_asks_and_resumes_close() {
        let t = Tmp::new();
        let p = t.file("f.txt", b"one");
        let mut app = app();
        open(&mut app, &p);
        std::fs::write(&p, b"changed elsewhere").unwrap();
        edit(&mut app, 0, |s| s.push_str("-mine"));
        let ctx = app.core.sh.ctx.clone();
        let id = app[0].id;
        app.run(&ctx, Action::SaveAndClose(id));
        assert!(matches!(
            app.modal(),
            Some(Modal::Conflict {
                then: Then::Close(_),
                ..
            })
        ));
        assert_eq!(std::fs::read(&p).unwrap(), b"changed elsewhere");
        confirm(&mut app);
        assert_eq!(std::fs::read(&p).unwrap(), b"one-mine");
        assert!(app.tabs_iter().all(|d| d.id != id), "保存して閉じた");
    }

    // ---- DataClasys (暗号化されたファイルの復号) ----

    mod dc {
        use super::*;
        use crate::dataclasys::test_support::{encrypt, install, sync_runner};
        use crate::dataclasys::Runner;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        /// 復号の作業フォルダに何も残っていないこと
        fn no_leftovers() {
            let root = crate::dataclasys::test_support::current().unwrap().root;
            if let Ok(rd) = std::fs::read_dir(&root) {
                assert_eq!(rd.count(), 0, "作業フォルダが残っている");
            }
        }

        fn mtime_gap() {
            std::thread::sleep(std::time::Duration::from_millis(30));
        }

        #[test]
        fn encrypted_file_opens_decrypted_and_disk_is_untouched() {
            let _g = install(sync_runner());
            let t = Tmp::new();
            let cipher = encrypt("あいう\r\n二行目\r\n".as_bytes());
            let p = t.file("secret.txt", &cipher);
            let mut app = app();
            open(&mut app, &p);
            assert_eq!(app.n_tabs(), 1);
            assert_eq!(app[0].text, "あいう\n二行目\n");
            assert_eq!(app[0].path.as_deref(), Some(p.as_path()));
            assert!(!app[0].dirty);
            assert_eq!(std::fs::read(&p).unwrap(), cipher, "元のファイルは書き換えない");
            assert!(app.modal().is_none());
            no_leftovers();
            // 文字コードを指定して開き直しても、復号して読む
            let id = app[0].id;
            app.ctl(|c| c.start_reload(id, Enc::Utf8));
            wait_loads(&mut app);
            assert_eq!(app[0].text, "あいう\n二行目\n");
            assert_eq!(std::fs::read(&p).unwrap(), cipher);
            no_leftovers();
        }

        #[test]
        fn plain_text_file_is_not_sent_to_the_client() {
            let called = Arc::new(AtomicUsize::new(0));
            let c2 = called.clone();
            let runner: Arc<Runner> = Arc::new(move |_c, _f, _t| {
                c2.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });
            let _g = install(runner);
            let t = Tmp::new();
            let p = t.file("plain.txt", "平文です\n".as_bytes());
            let mut app = app();
            open(&mut app, &p);
            assert_eq!(app[0].text, "平文です\n");
            assert_eq!(called.load(Ordering::SeqCst), 0);
        }

        /// NUL を多く含む BOM なしの UTF-16 (ASCII 中心) は、暗号文と取り違えてクライアントへ送らない。
        /// 文字コードを UTF-16 と指定して開き直すときも同じ
        #[test]
        fn bomless_utf16_is_not_sent_to_the_client() {
            let called = Arc::new(AtomicUsize::new(0));
            let c2 = called.clone();
            let runner: Arc<Runner> = Arc::new(move |_c, _f, _t| {
                c2.fetch_add(1, Ordering::SeqCst);
                Err("呼ばれてはならない".into())
            });
            let _g = install(runner);
            let t = Tmp::new();
            let mut le = Vec::new();
            for u in "Hello world\r\nplain ascii line\r\n".encode_utf16() {
                le.extend(u.to_le_bytes());
            }
            let p = t.file("u16.txt", &le);
            let mut app = app();
            open(&mut app, &p);
            assert_eq!(app[0].text, "Hello world\nplain ascii line\n");
            assert!(app.modal().is_none());
            let id = app[0].id;
            app.ctl(|c| c.start_reload(id, Enc::Utf16LeNoBom));
            wait_loads(&mut app);
            assert_eq!(app[0].text, "Hello world\nplain ascii line\n");
            assert_eq!(called.load(Ordering::SeqCst), 0);
        }

        /// 復号した一時ファイルを消せなかったときは、文書は開いたうえで、そのことを知らせる
        #[cfg(windows)]
        #[test]
        fn undeletable_work_copy_opens_the_document_and_shows_a_notice() {
            use std::os::windows::fs::OpenOptionsExt;
            let held: Arc<Mutex<Option<std::fs::File>>> = Arc::new(Mutex::new(None));
            let h2 = held.clone();
            let runner: Arc<Runner> = Arc::new(move |_c, f, _t| {
                let b = std::fs::read(f).map_err(|e| e.to_string())?;
                std::fs::write(f, crate::dataclasys::test_support::decrypt(&b).unwrap()).map_err(|e| e.to_string())?;
                let file = std::fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .share_mode(0)
                    .open(f.parent().unwrap().join("held.lock"))
                    .map_err(|e| e.to_string())?;
                *h2.lock().unwrap() = Some(file);
                Ok(())
            });
            let _g = install(runner);
            let t = Tmp::new();
            let p = t.file("n.txt", &encrypt(b"opened anyway\n"));
            let mut app = app();
            open(&mut app, &p);
            assert_eq!(app[0].text, "opened anyway\n");
            match app.modal() {
                Some(Modal::Info(m)) => {
                    assert!(m.contains("復号した一時ファイルを削除できませんでした"), "{m}");
                }
                other => panic!("通知が出ない (modal あり: {})", other.is_some()),
            }
            held.lock().unwrap().take();
            crate::dataclasys::retry_pending_removals();
            no_leftovers();
        }

        /// 保存時の再暗号化の確認で、平文の削除失敗の通知が出ても、保存は成功として記録する。
        /// 「すべて保存して終了」の終了は、通知を閉じた後まで待つ
        #[cfg(windows)]
        #[test]
        fn save_all_and_exit_waits_for_removal_notice() {
            use std::os::windows::fs::OpenOptionsExt;
            use std::sync::atomic::AtomicBool;
            let hold = Arc::new(AtomicBool::new(false));
            let held: Arc<Mutex<Option<std::fs::File>>> = Arc::new(Mutex::new(None));
            let (hold2, held2) = (hold.clone(), held.clone());
            let runner: Arc<Runner> = Arc::new(move |_c, f, _t| {
                let b = std::fs::read(f).map_err(|e| e.to_string())?;
                if let Some(p) = crate::dataclasys::test_support::decrypt(&b) {
                    std::fs::write(f, p).map_err(|e| e.to_string())?;
                }
                if hold2.load(Ordering::SeqCst) {
                    let file = std::fs::OpenOptions::new()
                        .create(true)
                        .write(true)
                        .share_mode(0)
                        .open(f.parent().unwrap().join("held.lock"))
                        .map_err(|e| e.to_string())?;
                    *held2.lock().unwrap() = Some(file);
                }
                Ok(())
            });
            let _g = install(runner);
            let t = Tmp::new();
            let p = t.file("n.txt", &encrypt(b"same\r\n"));
            let mut app = app();
            open(&mut app, &p);
            mtime_gap();
            std::fs::write(&p, encrypt(b"same\r\n")).unwrap(); // 暗号化し直し
            hold.store(true, Ordering::SeqCst);
            edit(&mut app, 0, |s| s.push_str("mine\n"));
            let ctx = app.core.sh.ctx.clone();
            app.run(&ctx, Action::SaveAllAndExit);
            assert_eq!(std::fs::read(&p).unwrap(), b"same\r\nmine\r\n", "保存は成功している");
            assert!(!app[0].dirty);
            assert!(matches!(
                app.modal(),
                Some(Modal::Info(m)) if m.contains("復号した一時ファイルを削除できませんでした")
            ));
            assert!(!app.allow_exit, "通知を閉じるまでは終了しない");
            app.run(&ctx, Action::DismissModal);
            assert!(app.modal().is_none());
            assert!(app.allow_exit, "通知を閉じた後に終了する");
            held.lock().unwrap().take();
            crate::dataclasys::retry_pending_removals();
        }

        /// 同じ場所では「復号して開いた」履歴を保つ (平文で開き直しても)。別の場所へ保存したらリセットする
        #[test]
        fn decrypted_flag_survives_plain_reload_at_same_path() {
            let _g = install(sync_runner());
            let t = Tmp::new();
            let p = t.file("k.txt", &encrypt(b"abc\r\n"));
            let mut app = app();
            open(&mut app, &p);
            assert!(app[0].decrypted);
            let id = app[0].id;
            std::fs::write(&p, b"abc\r\n").unwrap(); // 平文のまま
            app.ctl(|c| c.start_reload(id, Enc::Utf8));
            wait_loads(&mut app);
            assert!(app[0].decrypted, "平文で開き直しても履歴は残る");
            // 別の場所へ保存すると、復号して開いたファイルではなくなる
            let q = t.0.join("other.txt");
            let ctx = app.core.sh.ctx.clone();
            assert!(app.write_doc(&ctx, 0, q, Then::None, Confirmed::default()));
            assert!(!app[0].decrypted);
        }

        #[test]
        fn decrypt_failure_shows_notice_and_opens_nothing() {
            let runner: Arc<Runner> = Arc::new(|_c, _f, _t| Err("終了コード 1".into()));
            let _g = install(runner);
            let t = Tmp::new();
            let p = t.file("bin.dat", &encrypt(b"x"));
            let mut app = app();
            open(&mut app, &p);
            match app.modal() {
                Some(Modal::Info(m)) => {
                    assert!(m.contains("DataClasys の復号に失敗しました"), "{m}");
                    assert!(m.contains("終了コード 1"), "{m}");
                    assert!(m.contains("bin.dat"), "{m}");
                }
                other => panic!("通知が出ない (modal あり: {})", other.is_some()),
            }
            assert!(app[0].path.is_none(), "開かない (空のタブのまま)");
            no_leftovers();
        }

        #[test]
        fn async_decrypt_is_waited_for() {
            let runner: Arc<Runner> = Arc::new(|_c, f, _t| {
                let f = f.to_path_buf();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(150));
                    let b = std::fs::read(&f).unwrap();
                    std::fs::write(&f, crate::dataclasys::test_support::decrypt(&b).unwrap()).unwrap();
                });
                Ok(())
            });
            let _g = install(runner);
            let t = Tmp::new();
            let p = t.file("a.txt", &encrypt(b"later plain\n"));
            let mut app = app();
            open(&mut app, &p);
            assert_eq!(app[0].text, "later plain\n");
        }

        #[test]
        fn save_overwrites_with_plaintext() {
            let _g = install(sync_runner());
            let t = Tmp::new();
            let p = t.file("s.txt", &encrypt(b"one\r\n"));
            let mut app = app();
            open(&mut app, &p);
            edit(&mut app, 0, |s| s.push_str("two\n"));
            let ctx = app.core.sh.ctx.clone();
            app.run(&ctx, Action::Save);
            assert!(app.modal().is_none());
            assert_eq!(std::fs::read(&p).unwrap(), b"one\r\ntwo\r\n");
            assert!(!app[0].dirty);
            // 続けてもう一度保存しても確認は出ない (自分が書いた内容が、期待する状態)
            edit(&mut app, 0, |s| s.push_str("three\n"));
            app.run(&ctx, Action::Save);
            assert!(app.modal().is_none());
            assert_eq!(std::fs::read(&p).unwrap(), b"one\r\ntwo\r\nthree\r\n");
        }

        /// 復号して開いた後、サーバーが暗号化し直した (平文は同じ) ときは、確認せずに上書きする
        #[test]
        fn reencryption_of_same_plaintext_does_not_conflict() {
            let _g = install(sync_runner());
            let t = Tmp::new();
            let p = t.file("r.txt", &encrypt(b"same\r\n"));
            let mut app = app();
            open(&mut app, &p);
            mtime_gap();
            std::fs::write(&p, encrypt(b"same\r\n")).unwrap(); // 暗号化し直し (更新日時だけ変わる)
            edit(&mut app, 0, |s| s.push_str("mine\n"));
            let ctx = app.core.sh.ctx.clone();
            app.run(&ctx, Action::Save);
            assert!(app.modal().is_none(), "確認は出ない");
            assert_eq!(std::fs::read(&p).unwrap(), b"same\r\nmine\r\n");
            assert!(!app[0].dirty);
            no_leftovers();
        }

        /// 平文のまま開いたファイルを、サーバーが後から暗号化した場合も同じ
        #[test]
        fn plain_open_then_server_encrypts_does_not_conflict() {
            let _g = install(sync_runner());
            let t = Tmp::new();
            let p = t.file("pe.txt", b"hello\r\n");
            let mut app = app();
            open(&mut app, &p);
            mtime_gap();
            std::fs::write(&p, encrypt(b"hello\r\n")).unwrap();
            edit(&mut app, 0, |s| s.push_str("more\n"));
            let ctx = app.core.sh.ctx.clone();
            app.run(&ctx, Action::Save);
            assert!(app.modal().is_none());
            assert_eq!(std::fs::read(&p).unwrap(), b"hello\r\nmore\r\n");
            no_leftovers();
        }

        /// 保存した内容が暗号化された後の保存 (保存で覚える内容が更新されている)
        #[test]
        fn second_save_after_reencryption_still_works() {
            let _g = install(sync_runner());
            let t = Tmp::new();
            let p = t.file("two.txt", &encrypt(b"a\r\n"));
            let mut app = app();
            open(&mut app, &p);
            let ctx = app.core.sh.ctx.clone();
            edit(&mut app, 0, |s| s.push_str("b\n"));
            app.run(&ctx, Action::Save);
            mtime_gap();
            std::fs::write(&p, encrypt(b"a\r\nb\r\n")).unwrap(); // 保存した内容が暗号化された
            edit(&mut app, 0, |s| s.push_str("c\n"));
            app.run(&ctx, Action::Save);
            assert!(app.modal().is_none());
            assert_eq!(std::fs::read(&p).unwrap(), b"a\r\nb\r\nc\r\n");
        }

        /// 平文が違う暗号化ファイルへ置き換わっていたら、これまでどおり確認する
        #[test]
        fn different_plaintext_still_conflicts() {
            let _g = install(sync_runner());
            let t = Tmp::new();
            let p = t.file("d.txt", &encrypt(b"orig\r\n"));
            let mut app = app();
            open(&mut app, &p);
            mtime_gap();
            let other = encrypt(b"someone else wrote this\r\n");
            std::fs::write(&p, &other).unwrap();
            edit(&mut app, 0, |s| s.push_str("mine\n"));
            let ctx = app.core.sh.ctx.clone();
            app.run(&ctx, Action::Save);
            assert!(matches!(app.modal(), Some(Modal::Conflict { .. })));
            assert_eq!(std::fs::read(&p).unwrap(), other, "確認の前には書かない");
            no_leftovers();
            confirm(&mut app);
            assert_eq!(std::fs::read(&p).unwrap(), b"orig\r\nmine\r\n");
        }

        /// 文字のまま (暗号化されていない) 別の内容に変えられたときは、復号を試さず確認する
        #[test]
        fn plaintext_change_conflicts_without_decrypting() {
            let called = Arc::new(AtomicUsize::new(0));
            let c2 = called.clone();
            let inner = sync_runner();
            let runner: Arc<Runner> = Arc::new(move |c, f, t| {
                c2.fetch_add(1, Ordering::SeqCst);
                inner(c, f, t)
            });
            let _g = install(runner);
            let t = Tmp::new();
            let p = t.file("pc.txt", &encrypt(b"orig\r\n"));
            let mut app = app();
            open(&mut app, &p);
            assert_eq!(called.load(Ordering::SeqCst), 1);
            mtime_gap();
            std::fs::write(&p, b"changed elsewhere").unwrap();
            edit(&mut app, 0, |s| s.push_str("mine\n"));
            let ctx = app.core.sh.ctx.clone();
            app.run(&ctx, Action::Save);
            assert!(matches!(app.modal(), Some(Modal::Conflict { .. })));
            assert_eq!(called.load(Ordering::SeqCst), 1, "復号は試さない");
        }

        /// 保存の途中の復号が失敗したときも、これまでどおり確認する
        #[test]
        fn failed_decrypt_at_save_falls_back_to_conflict() {
            // 開くときだけ成功する代役 (保存の途中では失敗する)
            let n = Arc::new(AtomicUsize::new(0));
            let n2 = n.clone();
            let inner = sync_runner();
            let runner: Arc<Runner> = Arc::new(move |c, f, t| {
                if n2.fetch_add(1, Ordering::SeqCst) == 0 {
                    inner(c, f, t)
                } else {
                    Err("失敗".into())
                }
            });
            let _g = install(runner);
            let t = Tmp::new();
            let p = t.file("fl.txt", &encrypt(b"x\r\n"));
            let mut app = app();
            open(&mut app, &p);
            mtime_gap();
            std::fs::write(&p, encrypt(b"x\r\n")).unwrap();
            edit(&mut app, 0, |s| s.push_str("mine\n"));
            let ctx = app.core.sh.ctx.clone();
            app.run(&ctx, Action::Save);
            assert!(matches!(app.modal(), Some(Modal::Conflict { .. })));
            no_leftovers();
        }

        /// クライアントが無い環境では、暗号文のようなバイナリも、これまでどおりそのまま開く
        #[test]
        fn without_client_binary_opens_as_before() {
            let t = Tmp::new();
            let p = t.file("b.bin", &encrypt(b"abc"));
            let mut app = app();
            open(&mut app, &p);
            assert!(app.modal().is_none());
            assert_eq!(app[0].path.as_deref(), Some(p.as_path()));
        }
    }

    /// 開いた後に削除されたファイルへの保存も、確認する
    #[test]
    fn deleted_file_asks_before_save() {
        let t = Tmp::new();
        let p = t.file("f.txt", b"one");
        let mut app = app();
        open(&mut app, &p);
        std::fs::remove_file(&p).unwrap();
        edit(&mut app, 0, |s| s.push('x'));
        let ctx = app.core.sh.ctx.clone();
        app.run(&ctx, Action::Save);
        assert!(matches!(app.modal(), Some(Modal::Conflict { .. })));
        assert!(!p.exists());
        confirm(&mut app);
        assert!(p.exists());
        assert!(!app[0].dirty);
    }

    /// 「すべて保存して終了」は、競合の確認で止まり、確認後に続きを行って終了する
    #[test]
    fn save_all_and_exit_stops_at_conflict_then_continues() {
        let t = Tmp::new();
        let a = t.file("a.txt", b"a");
        let b = t.file("b.txt", b"b");
        let mut app = app();
        open(&mut app, &a);
        open(&mut app, &b);
        std::fs::write(&a, b"external").unwrap();
        edit(&mut app, 0, |s| s.push('1'));
        edit(&mut app, 1, |s| s.push('2'));
        let ctx = app.core.sh.ctx.clone();
        app.run(&ctx, Action::SaveAllAndExit);
        assert!(matches!(
            app.modal(),
            Some(Modal::Conflict {
                then: Then::SaveAll,
                ..
            })
        ));
        assert!(!app.allow_exit);
        assert_eq!(std::fs::read(&a).unwrap(), b"external");
        confirm(&mut app);
        assert!(app.modal().is_none());
        assert!(app.allow_exit, "確認の後に続きを行い、終了できる");
        assert!(app.tabs_iter().all(|d| !d.dirty));
        assert_eq!(std::fs::read(&a).unwrap(), b"a1");
        assert_eq!(std::fs::read(&b).unwrap(), b"b2");
    }

    /// 別のタブで開いているファイルへは保存できない
    #[test]
    fn save_to_file_open_in_other_tab_is_refused() {
        let t = Tmp::new();
        let a = t.file("a.txt", b"a");
        let b = t.file("b.txt", b"b");
        let mut app = app();
        open(&mut app, &a);
        open(&mut app, &b);
        edit(&mut app, 1, |s| s.push('!'));
        let ctx = app.core.sh.ctx.clone();
        assert!(!app.write_doc(&ctx, 1, a.clone(), Then::None, Confirmed::default()));
        assert!(
            matches!(app.modal(), Some(Modal::Info(m)) if m.contains("別のタブで開いています"))
        );
        assert_eq!(std::fs::read(&a).unwrap(), b"a");
        assert!(app[1].dirty);
    }

    /// 設定の保存に失敗したら `saved_settings` を更新せず、一定時間後に再試行する
    #[test]
    fn settings_save_failure_is_retried_later() {
        let t = Tmp::new();
        let path = t.0.join("settings.ini");
        // 他のプロセスが保存中 (ロック中) のつもり
        let held = settings::SaveLock::acquire(&path);
        let mut app = app();
        app.core.sh.settings_path = Some(path.clone());
        app.core.sh.saved_settings = app.core.sh.current_settings();
        let base = app.core.sh.saved_settings.clone();
        app.core.sh.wrap = !base.wrap;
        let cur = app.core.sh.current_settings();
        app.core.sh.try_save_settings(&path, cur.clone());
        assert_eq!(app.core.sh.saved_settings, base, "失敗したので保存済みにしない");
        assert!(app.core.sh.settings_retry_at.is_some());
        assert!(!path.exists());
        // ロックが外れても、待ち時間の間は試さない
        drop(held);
        app.core.sh.try_save_settings(&path, cur.clone());
        assert!(!path.exists());
        // 時刻が来たら保存され、保存済みになる
        app.core.sh.settings_retry_at = Some(std::time::Instant::now() - std::time::Duration::from_secs(1));
        app.core.sh.try_save_settings(&path, cur.clone());
        assert_eq!(app.core.sh.saved_settings, cur);
        assert!(app.core.sh.settings_retry_at.is_none());
        assert_eq!(settings::Settings::load_from(&path), Some(cur));
    }

    /// ユーザーの操作でウィンドウを前面に出すときは、最小化されていれば先に戻してから `Focus` する
    #[test]
    fn raising_a_window_restores_it_before_focus() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let doc = win(&core, w1).tabs[0];
        core.window_mut(w1).unwrap().ui.hwnd = 41;
        core.window_mut(w2).unwrap().ui.hwnd = 42;
        let run_in = |ctx: &egui::Context, wid: WindowId, f: &mut dyn FnMut(&egui::Context)| {
            let vid = window_viewport_id(wid);
            let mut raw = egui::RawInput {
                viewport_id: vid,
                time: Some(1.0),
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 100.0))),
                ..Default::default()
            };
            raw.viewports.clear();
            raw.viewports.insert(vid, egui::ViewportInfo::default());
            ctx.run(raw, |c| f(c))
        };
        let check = |out: &egui::FullOutput, wid: WindowId| {
            let cmds = cmds_of(out, wid);
            let m = cmds.iter().position(|c| matches!(c, ViewportCommand::Minimized(false)));
            let f = cmds.iter().position(|c| matches!(c, ViewportCommand::Focus));
            assert!(m.is_some() && f.is_some() && m < f, "{cmds:?}");
        };
        // 他のウィンドウで開いているファイルを開き直そうとした
        core.sh.activate_requests.push(doc);
        let out = run_in(&ctx, w1, &mut |c| core.serve_activate_requests(c));
        check(&out, w1);
        assert_eq!(sys.0.lock().unwrap().restores, vec![41]);
        // 「別のウィンドウへ移動」
        core.sh.requests.push(Request::MoveToWindow { doc, to: w2 });
        let out = run_in(&ctx, w2, &mut |c| core.pump(c));
        check(&out, w2);
        assert_eq!(sys.0.lock().unwrap().restores, vec![41, 42]);
    }

    /// 「すべて終了」の確認は、最小化されたウィンドウに出すときも、先にウィンドウを戻す
    #[test]
    fn exit_all_restores_minimized_window_that_asks() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let _w2 = core.add_window();
        core.window_mut(w1).unwrap().ui.hwnd = 41;
        core.with_window(w1, |c| {
            c.docs[0].text.push('x');
            c.docs[0].edited();
            c.docs[0].update_dirty();
        });
        core.sh.requests.push(Request::ExitAll);
        let vid = window_viewport_id(w1);
        let mut raw = egui::RawInput {
            viewport_id: vid,
            time: Some(1.0),
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 100.0))),
            ..Default::default()
        };
        raw.viewports.clear();
        raw.viewports.insert(vid, egui::ViewportInfo::default());
        let out = ctx.run(raw, |c| core.pump(c));
        assert!(matches!(win(&core, w1).ui.modals.front(), Some(Modal::ConfirmExit)));
        assert_eq!(sys.0.lock().unwrap().restores, vec![41]);
        let cmds = cmds_of(&out, w1);
        assert!(cmds.iter().any(|c| matches!(c, ViewportCommand::Minimized(false))), "{cmds:?}");
        assert!(cmds.iter().any(|c| matches!(c, ViewportCommand::Focus)), "{cmds:?}");
    }

    /// 書き込みに失敗したら、エラーを表示して変更ありのまま (元のファイルも無事)
    #[test]
    fn write_failure_keeps_dirty_and_original() {
        let t = Tmp::new();
        let p = t.file("f.txt", b"orig");
        let mut perm = std::fs::metadata(&p).unwrap().permissions();
        perm.set_readonly(true);
        std::fs::set_permissions(&p, perm.clone()).unwrap();
        let mut app = app();
        open(&mut app, &p);
        edit(&mut app, 0, |s| s.push('x'));
        let ctx = app.core.sh.ctx.clone();
        app.run(&ctx, Action::Save);
        assert!(matches!(app.modal(), Some(Modal::Info(m)) if m.contains("保存に失敗")));
        assert!(app[0].dirty);
        assert_eq!(std::fs::read(&p).unwrap(), b"orig");
        perm.set_readonly(false);
        std::fs::set_permissions(&p, perm).unwrap();
    }

    /// Shift_JIS で別の文字になる文字 (¥) は警告し、保存後は画面の文字を保存内容にそろえる。
    /// 保存して閉じる操作も、確認の後に再開する
    #[test]
    fn lossy_save_warns_syncs_text_and_resumes() {
        let t = Tmp::new();
        let sjis = Enc::Legacy(encoding_rs::SHIFT_JIS);
        for close in [false, true] {
            let p = t.0.join(format!("sjis{close}.txt"));
            let mut app = app();
            let ctx = app.core.sh.ctx.clone();
            let id = app[0].id;
            app[0].path = Some(p.clone());
            app[0].enc = sjis;
            app[0].eol = Eol::Lf;
            edit(&mut app, 0, |s| s.push_str("a\u{a5}b"));
            app.run(
                &ctx,
                if close {
                    Action::SaveAndClose(id)
                } else {
                    Action::Save
                },
            );
            match app.modal() {
                Some(Modal::Lossy { examples, then, .. }) => {
                    assert_eq!(examples, &vec!["\u{a5} → \\".to_string()]);
                    assert_eq!(*then == Then::Close(id), close);
                }
                m => panic!("警告が出ない: {}", m.is_some()),
            }
            assert!(!p.exists(), "確認の前には書かない");
            confirm(&mut app);
            assert_eq!(std::fs::read(&p).unwrap(), [b'a', 0x5C, b'b']);
            if close {
                assert!(app.tabs_iter().all(|d| d.id != id), "保存して閉じる");
            } else {
                assert_eq!(app[0].text, "a\\b", "画面の文字も保存内容に");
                assert!(!app[0].dirty);
                // Ctrl+Z で ¥ に戻せるよう、履歴に積んである
                let state = TextEditState::load(&ctx, editor_id(id)).unwrap();
                let mut u = state.undoer();
                let cur = (CCursorRange::default(), app[0].text.clone());
                assert!(u.undo(&cur).is_some_and(|(_, s)| s == "a\u{a5}b"));
            }
        }
    }

    /// 文字コードを指定した読み直し: 未保存の編集があれば確認し、ディスクから読み直す
    #[test]
    fn reload_confirms_when_dirty_and_rereads_disk() {
        let t = Tmp::new();
        let p = t.file("f.txt", b"disk v1");
        let mut app = app();
        open(&mut app, &p);
        edit(&mut app, 0, |s| s.push_str(" + edit"));
        let ctx = app.core.sh.ctx.clone();
        app.run(&ctx, Action::Reload(Enc::Utf8));
        assert!(matches!(app.modal(), Some(Modal::ConfirmReload { .. })));
        assert!(app[0].dirty);
        assert!(app.core.sh.loads.is_empty());
        // ディスクのファイルが変わっていたら、それを読む (メモリ上の古いバイトではなく)
        std::fs::write(&p, b"disk v2").unwrap();
        let id = app[0].id;
        app.run(&ctx, Action::ReloadNow(id, Enc::Utf8));
        wait_loads(&mut app);
        assert_eq!(app[0].text, "disk v2");
        assert!(!app[0].dirty);
        // 読み直した後は、その状態が保存済みの基準になり、競合も起きない
        edit(&mut app, 0, |s| s.push('!'));
        app.run(&ctx, Action::Save);
        assert!(app.modal().is_none(), "{:?}", app.status);
        assert_eq!(std::fs::read(&p).unwrap(), b"disk v2!");
    }

    /// 読み直しに失敗したら、エラーを表示して文書はそのまま
    #[test]
    fn reload_failure_keeps_document() {
        let t = Tmp::new();
        let p = t.file("f.txt", b"abc");
        let mut app = app();
        open(&mut app, &p);
        std::fs::remove_file(&p).unwrap();
        let ctx = app.core.sh.ctx.clone();
        app.run(&ctx, Action::Reload(Enc::Utf8));
        wait_loads(&mut app);
        assert!(matches!(app.modal(), Some(Modal::Info(_))));
        assert_eq!(app[0].text, "abc");
    }

    /// 読み直しで Undo 履歴が初期化される (読み直す前の履歴で別の内容に戻らない)
    #[test]
    fn reset_editor_state_clears_undo() {
        let ctx = egui::Context::default();
        let id = editor_id(7);
        let mut text = "abc".to_string();
        assert!(replace_text_with_undo(
            &ctx,
            id,
            &mut text,
            "xyz".into(),
            (0, 0)
        ));
        reset_editor_state(&ctx, id, text.len());
        let mut u = TextEditState::load(&ctx, id).unwrap().undoer();
        assert!(u.undo(&(CCursorRange::default(), text)).is_none());
    }

    /// 閉じる要求と最初の入力が同じ描画に届いても、未保存として確認する
    #[test]
    fn close_in_same_frame_as_first_edit_is_confirmed() {
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        let mut t = 0.0;
        frame(&ctx, &mut app, &mut t, vec![], false);
        frame(&ctx, &mut app, &mut t, vec![], false);
        assert!(!app[0].dirty);
        let out = frame(
            &ctx,
            &mut app,
            &mut t,
            vec![egui::Event::Text("x".into())],
            true,
        );
        assert_eq!(app[0].text, "x");
        assert!(app[0].dirty);
        assert!(cancels_close(&out), "閉じるのを取り消す");
        assert!(matches!(app.modal(), Some(Modal::ConfirmExit)));
    }

    /// 未保存の文書がなければ、閉じる要求は取り消さない
    #[test]
    fn close_without_changes_is_not_cancelled() {
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        let mut t = 0.0;
        frame(&ctx, &mut app, &mut t, vec![], false);
        let out = frame(&ctx, &mut app, &mut t, vec![], true);
        assert!(!cancels_close(&out));
        assert!(app.modal().is_none());
    }

    /// 元の内容に戻したら、変更ありは解除される (Undo・改行コードの往復)
    #[test]
    fn dirty_clears_when_content_returns_to_saved() {
        let mut d = Doc::blank(1, 1);
        d.text = "hello".into();
        d.mark_saved();
        d.text.push('!');
        d.update_dirty();
        assert!(d.dirty);
        d.text.pop();
        d.update_dirty();
        assert!(!d.dirty, "Undo で保存時の内容に戻った");
        // 同じ長さで中身が違う
        d.text = "hellp".into();
        d.update_dirty();
        assert!(d.dirty);
        d.text = "hello".into();
        d.eol = Eol::Lf;
        d.update_dirty();
        assert!(d.dirty);
        d.eol = Eol::CrLf; // 初期値は CRLF
        d.update_dirty();
        assert!(!d.dirty, "CRLF → LF → CRLF で元に戻った");
        d.enc = Enc::Utf8Bom;
        d.update_dirty();
        assert!(d.dirty);
        d.enc = Enc::Utf8;
        d.update_dirty();
        assert!(!d.dirty);
    }

    /// 大きな文書は完全な比較をせず、編集したら変更ありのまま
    #[test]
    fn huge_documents_stay_dirty() {
        let mut d = Doc::blank(1, 1);
        d.text = "a".repeat(EXACT_DIRTY_LIMIT + 1);
        d.mark_saved();
        assert!(!d.saved.exact);
        d.update_dirty();
        assert!(d.dirty);
    }

    /// 文字数・行数は版が変わったときだけ数え直す
    #[test]
    fn stats_cached_per_revision() {
        let mut d = Doc::blank(1, 1);
        d.text = "あい\nう\n".into();
        assert_eq!(d.stats(), (5, 3));
        d.text.push_str("えお"); // 版を上げていないので、まだ古い値
        assert_eq!(d.stats(), (5, 3));
        d.rev += 1;
        assert_eq!(d.stats(), (7, 3));
    }

    /// 行番号用: 折り返した表示行も、論理行の番号を持つ
    #[test]
    fn row_line_numbers_follow_logical_lines() {
        assert_eq!(
            row_line_numbers([false, true, true, false, false, true].into_iter()),
            vec![1, 1, 2, 3, 3, 3]
        );
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |_| {});
        let font = egui::FontId::monospace(14.0);
        let galley = ctx.fonts(|f| {
            f.layout(
                "aaaa bbbb cccc\nd\n\ne".into(),
                font,
                egui::Color32::WHITE,
                30.0, // 狭くして折り返させる
            )
        });
        let lines = row_line_numbers(galley.rows.iter().map(|r| r.ends_with_newline));
        assert!(galley.rows.len() > 4, "折り返している");
        assert_eq!(*lines.first().unwrap(), 1);
        assert_eq!(*lines.last().unwrap(), 4);
        // 見える範囲の先頭行を二分探索で求める
        let y0 = 100.0;
        assert_eq!(first_visible_row(&galley, y0, 0.0), 0);
        let second = &galley.rows[1].rect;
        let top = y0 + (second.min.y + second.max.y) / 2.0;
        assert_eq!(first_visible_row(&galley, y0, top), 1);
        assert_eq!(first_visible_row(&galley, y0, 1.0e6), galley.rows.len());
        // 同じ galley (Arc) なら作り直さない
        let mut cache = None;
        let p1 = row_lines_for(&mut cache, &galley).as_ptr();
        let p2 = row_lines_for(&mut cache, &galley).as_ptr();
        assert_eq!(p1, p2);
    }

    /// 貼り付け・入力の改行は LF にそろえる (単独の CR が本文に入らない)
    #[test]
    fn pasted_and_typed_text_newlines_are_normalized() {
        let mut evs = vec![
            egui::Event::Paste("a\r\nb\rc\nd".into()),
            egui::Event::Text("x\ry".into()),
            egui::Event::Text("plain".into()),
        ];
        normalize_text_events(&mut evs);
        assert_eq!(evs[0], egui::Event::Paste("a\nb\nc\nd".into()));
        assert_eq!(evs[1], egui::Event::Text("x\ny".into()));
        assert_eq!(evs[2], egui::Event::Text("plain".into()));
    }

    /// 変換中のまま固まった (Ime イベントが 3 秒以上来ない) ときの Enter は、変換を解除して通す
    #[test]
    fn ime_guard_releases_stuck_composition_on_idle_enter() {
        let preedit = |t: &str| egui::Event::Ime(egui::ImeEvent::Preedit(t.into()));
        let is_enter = |e: &egui::Event| matches!(e, egui::Event::Key { key: Key::Enter, pressed: true, .. });
        // 3 秒以上たってからの Enter: 解除する (未確定文字列は消さず、Disabled で egui の状態を戻す)。
        // その Enter は確定のつもりなので、改行としては通さない
        let mut g = ImeGuard::default();
        g.filter(1.0, &mut vec![preedit("ながい")]);
        assert!(g.composing);
        let mut ev = vec![enter_ev()];
        g.filter(4.5, &mut ev);
        assert!(!g.composing, "解除される");
        assert!(g.released);
        assert!(!ev.iter().any(is_enter), "確定のつもりの Enter で改行しない");
        assert!(ev.contains(&egui::Event::Ime(egui::ImeEvent::Disabled)));
        assert!(!ev.contains(&preedit("")), "未確定文字列は消さない");
        // 時間が短いと解除しない (変換中の Enter は取り除く)
        let mut g = ImeGuard::default();
        g.filter(1.0, &mut vec![preedit("ながい")]);
        let mut ev = vec![enter_ev()];
        g.filter(3.9, &mut ev);
        assert!(g.composing && !g.released);
        assert!(ev.is_empty(), "Enter は取り除く");
        // 間に Preedit が来ていれば (時間が経っていても) 解除しない
        let mut g = ImeGuard::default();
        g.filter(1.0, &mut vec![preedit("ながい")]);
        g.filter(5.0, &mut vec![preedit("長い")]);
        let mut ev = vec![enter_ev()];
        g.filter(5.5, &mut ev);
        assert!(g.composing && !g.released && ev.is_empty());
        // OS の IME がまだ変換中なら、考え込んでいるだけなので解除しない
        let mut g = ImeGuard::default();
        g.filter(1.0, &mut vec![preedit("ながい")]);
        g.os_composing = Some(true);
        let mut ev = vec![enter_ev()];
        g.filter(10.0, &mut ev);
        assert!(g.composing && !g.released && ev.is_empty());
        // OS が変換中でない (または取得できない) なら解除する
        for os in [Some(false), None] {
            let mut g = ImeGuard::default();
            g.filter(1.0, &mut vec![preedit("ながい")]);
            g.os_composing = os;
            let mut ev = vec![enter_ev()];
            g.filter(10.0, &mut ev);
            assert!(!g.composing && g.released && !ev.iter().any(is_enter), "{os:?}");
        }
        // 解除の後、押し直した本物の Enter は通る
        let mut g = ImeGuard::default();
        g.filter(1.0, &mut vec![preedit("ながい")]);
        g.filter(10.0, &mut vec![enter_ev()]);
        g.filter(10.1, &mut vec![egui::Event::Key { key: Key::Enter, physical_key: None, pressed: false, repeat: false, modifiers: egui::Modifiers::NONE }]);
        let mut ev = vec![enter_ev()];
        g.filter(12.0, &mut ev);
        assert!(ev.iter().any(is_enter), "押し直した Enter は改行になる");
        // 変換中でなければ何もしない
        let mut g = ImeGuard::default();
        let mut ev = vec![enter_ev()];
        g.filter(100.0, &mut ev);
        assert!(!g.released && ev.iter().any(is_enter));
    }

    /// 変換中の異常の記録は、状態が変わったときだけ 1 行書く
    #[test]
    fn ime_diag_line_only_on_change() {
        let id = Some(egui::Id::new("x"));
        let ok = ImeDiag::default();
        let bad = ImeDiag { no_ime_output: true, source_unfocused: true };
        let mut prev = ImeDiag::default();
        assert_eq!(ime_diag_line(&mut prev, true, ok.clone(), id), None, "正常なら書かない");
        let l = ime_diag_line(&mut prev, true, bad.clone(), id).expect("変わったので書く");
        assert!(l.contains("なし"));
        assert_eq!(ime_diag_line(&mut prev, true, bad, id), None, "同じ状態は続けて書かない");
        assert!(ime_diag_line(&mut prev, false, ok.clone(), id).is_some(), "異常のまま終わったら書く");
        assert_eq!(ime_diag_line(&mut prev, false, ok, id), None);
    }

    /// 変換中にソースの編集欄がフォーカスを失うと、記録のファイルに書かれる
    #[test]
    fn ime_diag_is_traced_when_source_loses_focus_while_composing() {
        let t = Tmp::new();
        let log = t.0.join("trace.log");
        let p = t.file("a.txt", b"abc");
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        app.core.sh.trace_path = Some(log.clone());
        let mut clock = 0.0;
        app.open_path(p);
        wait_loads(&mut app);
        for _ in 0..3 {
            frame_hooked(&ctx, &mut app, &mut clock, vec![]);
        }
        let eid = editor_id(app[0].id);
        let ime = |e: egui::ImeEvent| egui::Event::Ime(e);
        frame_hooked(&ctx, &mut app, &mut clock, vec![ime(egui::ImeEvent::Enabled)]);
        frame_hooked(&ctx, &mut app, &mut clock, vec![ime(egui::ImeEvent::Preedit("あ".into()))]);
        frame_hooked(&ctx, &mut app, &mut clock, vec![]);
        assert!(!log.exists() || !std::fs::read_to_string(&log).unwrap().contains("IME 変換中"), "正常な間は書かない");
        ctx.memory_mut(|m| m.surrender_focus(eid));
        for _ in 0..3 {
            frame_hooked(&ctx, &mut app, &mut clock, vec![]);
        }
        let text = std::fs::read_to_string(&log).expect("記録が書かれる");
        assert!(text.contains("IME 変換中"), "{text}");
        assert_eq!(text.matches("IME 変換中").count(), 1, "状態が変わったときだけ: {text}");
    }

    /// 確定の Enter を取り除くのは 1 回だけ。猶予の間でも、続けて来た Enter は本物の改行にする
    #[test]
    fn ime_guard_drops_only_one_enter_after_commit() {
        let mut g = ImeGuard::default();
        let ev = |e| egui::Event::Ime(e);
        let enter = || egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        g.filter(
            0.0,
            &mut vec![
                ev(egui::ImeEvent::Enabled),
                ev(egui::ImeEvent::Preedit("あ".into())),
            ],
        );
        let mut evs = vec![ev(egui::ImeEvent::Commit("あ".into())), enter(), enter()];
        g.filter(0.01, &mut evs);
        let enters = evs
            .iter()
            .filter(|e| matches!(e, egui::Event::Key { .. }))
            .count();
        assert_eq!(enters, 1, "1 回目だけ取り除く");
        // 次のフレームでも (猶予の間に) 来た Enter は通る
        let mut evs = vec![enter()];
        g.filter(0.02, &mut evs);
        assert_eq!(evs.len(), 1);
        // 新しい確定のたびに、また 1 回取り除ける
        g.filter(1.0, &mut vec![ev(egui::ImeEvent::Preedit("い".into()))]);
        let mut evs = vec![ev(egui::ImeEvent::Commit("い".into()))];
        g.filter(1.01, &mut evs);
        let mut evs = vec![enter()];
        g.filter(1.02, &mut evs);
        assert!(evs.is_empty());
    }

    /// タブの列は、選択が変わったときだけ選択中のタブへスクロールする
    #[test]
    fn tab_bar_scroll_target_follows_selection() {
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        for _ in 0..30 {
            app.new_doc();
        }
        let mut t = 0.0;
        frame(&ctx, &mut app, &mut t, vec![], false);
        assert_eq!(app.tab_shown, Some(app[app.active].id));
        app.active = 0;
        frame(&ctx, &mut app, &mut t, vec![], false);
        assert_eq!(app.tab_shown, Some(app[0].id));
    }

    /// タブの幅: 収まるなら最大、収まらなければ等分に縮め、最小で止まる
    #[test]
    fn tab_width_fits_shrinks_and_clamps() {
        // 3 枚 (最大 240) と「+」などの 60 が 1000 に収まる
        assert_eq!(tab_width(3, 1000.0, 60.0, 240.0, 80.0), 240.0);
        // 10 枚は収まらない: (1000 - 60) / 10 = 94 に全タブそろって縮む
        assert_eq!(tab_width(10, 1000.0, 60.0, 240.0, 80.0), 94.0);
        // とても多いと最小で止まる (はみ出しは横スクロール)
        assert_eq!(tab_width(50, 1000.0, 60.0, 240.0, 80.0), 80.0);
        // 幅が足りない・0 枚でも壊れない
        assert_eq!(tab_width(2, 10.0, 60.0, 240.0, 80.0), 80.0);
        assert_eq!(tab_width(0, 1000.0, 60.0, 240.0, 80.0), 240.0);
    }

    /// マウスで閉じた後の据え置き: 列の上にいる間は保ち、出たら外し、枚数が変われば外す
    #[test]
    fn tab_freeze_kept_while_hovering_then_released() {
        let f = TabFreeze { width: 100.0, n_tabs: 5 };
        // 閉じた直後 (枚数が一致・ポインタは列の上): 広がる通常の幅 (120) でも 100 を保つ
        assert_eq!(tab_freeze_step(Some(f), 5, true, 120.0), (100.0, Some(f)));
        // ポインタが列から出たら、通常の幅に戻して据え置きを外す
        assert_eq!(tab_freeze_step(Some(f), 5, false, 120.0), (120.0, None));
        // 新しいタブ (枚数が増えた)・ショートカットで閉じた (減った) ときも外す
        assert_eq!(tab_freeze_step(Some(f), 6, true, 90.0), (90.0, None));
        assert_eq!(tab_freeze_step(Some(f), 4, true, 120.0), (120.0, None));
        // 据え置いた幅が通常の幅より広い (ウィンドウを狭めた) ときは、はみ出さないよう外す
        assert_eq!(tab_freeze_step(Some(f), 5, true, 80.0), (80.0, None));
        // 据え置きが無ければ通常の幅
        assert_eq!(tab_freeze_step(None, 5, true, 120.0), (120.0, None));
    }

    /// マウスで閉じようとした文書の据え置き: 実際に取り除かれてから始め、取り消されたら捨てる
    #[test]
    fn pending_close_starts_freeze_only_when_doc_removed() {
        let p = Some((7u64, 100.0f32));
        // 確認中 (文書はまだある・確認の画面が出ている): 予約を保つ
        assert_eq!(pending_close_step(p, true, true, 5), (None, p));
        // 取り除かれた: 残りの枚数で据え置きを始める
        assert_eq!(
            pending_close_step(p, false, false, 4),
            (Some(TabFreeze { width: 100.0, n_tabs: 4 }), None)
        );
        // 取り消された (文書が残り、確認の画面も無い): 予約を捨てる
        assert_eq!(pending_close_step(p, true, false, 5), (None, None));
        assert_eq!(pending_close_step(None, true, false, 5), (None, None));
    }

    /// 未保存のタブをマウスで閉じる確認を経ても据え置きが始まり、取り消すと始まらない
    #[test]
    fn mouse_close_of_unsaved_tab_freezes_after_confirm() {
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        for _ in 0..3 {
            app.new_doc();
        }
        app.active = 1;
        edit(&mut app, 1, |s| *s = "x".into());
        let id = app[1].id;
        let mut t = 0.0;
        frame(&ctx, &mut app, &mut t, vec![], false);
        // クリックの代わりに、閉じる操作と据え置きの予約を直接入れる
        app.run(&ctx, Action::Close(1));
        app.tab_freeze_pending = Some((id, 150.0));
        assert!(matches!(app.modal(), Some(Modal::ConfirmClose(i)) if *i == id));
        frame(&ctx, &mut app, &mut t, vec![], false);
        assert!(app.tab_freeze_pending.is_some(), "確認中は予約を保つ");
        assert!(app.tab_freeze.is_none());
        // 破棄して閉じる → 次のフレームで据え置きが始まる (残り 3 枚)
        app.run(&ctx, Action::DiscardAndClose(id));
        let over_bar = egui::Event::PointerMoved(app.bar_local.unwrap().center());
        frame(&ctx, &mut app, &mut t, vec![over_bar], false);
        assert!(app.tab_freeze_pending.is_none());
        let f = app.tab_freeze.expect("据え置きが始まる");
        assert_eq!(f.n_tabs, app.n_tabs());
        // 取り消した場合は始まらない
        let mut app = TestApp::blank(ctx.clone());
        app.new_doc();
        edit(&mut app, 0, |s| *s = "x".into());
        let id = app[0].id;
        frame(&ctx, &mut app, &mut t, vec![], false);
        app.run(&ctx, Action::Close(0));
        app.tab_freeze_pending = Some((id, 150.0));
        app.run(&ctx, Action::DismissModal);
        frame(&ctx, &mut app, &mut t, vec![], false);
        assert!(app.tab_freeze_pending.is_none());
        assert!(app.tab_freeze.is_none());
    }

    /// ウィンドウを狭めて選択中のタブが見える範囲の外に出たら、見える所までスクロールする
    #[test]
    fn tab_bar_rescrolls_selected_tab_when_strip_narrows() {
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        for _ in 0..19 {
            app.new_doc();
        }
        let n = app.n_tabs();
        app.active = n - 1;
        let mut t = 0.0;
        let run = |app: &mut TestApp, w: f32, t: &mut f64| {
            *t += 0.05;
            let raw = egui::RawInput {
                time: Some(*t),
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(w, 600.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| app.update_ui(ctx, 0));
        };
        for _ in 0..3 {
            run(&mut app, 1600.0, &mut t);
        }
        // 20 枚が 1600 に収まる (最小幅 80 で足りる) 幅から、収まらない 500 へ狭める
        for _ in 0..4 {
            run(&mut app, 500.0, &mut t);
        }
        let last = app.tab_rects_local.last().unwrap().1;
        assert!(
            last.right() <= 500.0 + 1.0,
            "選択中 (右端) のタブが見える範囲に入る: {last:?}"
        );
    }

    /// 多数のタブでも、描画してタブの幅がそろい、上限・下限の中に収まる
    /// 変更ありの印だけがオレンジ色で、題名はボタンの状態の色 (PLACEHOLDER) で描く
    #[test]
    fn tab_title_marks_modified_in_orange() {
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let job = tab_title_job(ui, true, "a.txt");
                assert_eq!(job.text, "● a.txt");
                assert_eq!(job.sections.len(), 2);
                assert_eq!(job.sections[0].format.color, modified_mark_color(ui.visuals().dark_mode));
                assert_eq!(job.sections[1].format.color, egui::Color32::PLACEHOLDER);
                let job = tab_title_job(ui, false, "a.txt");
                assert_eq!(job.text, "a.txt");
                assert_eq!(job.sections.len(), 1);
                assert_eq!(job.sections[0].format.color, egui::Color32::PLACEHOLDER);
            });
        });
    }

    #[test]
    fn tab_bar_tabs_share_one_width() {
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        for _ in 0..9 {
            app.new_doc();
        }
        let mut t = 0.0;
        frame(&ctx, &mut app, &mut t, vec![], false);
        frame(&ctx, &mut app, &mut t, vec![], false);
        let rects = &app.tab_rects_local;
        assert_eq!(rects.len(), 10);
        let w0 = rects[0].1.width();
        assert!(rects.iter().all(|(_, r)| (r.width() - w0).abs() < 0.5), "{rects:?}");
        assert!(w0 <= TAB_MAX_WIDTH + 0.5 && w0 >= TAB_MIN_WIDTH - 0.5);
    }

    /// 選択中のタブの題名は、選択の背景 (青) の左端から離して書く
    #[test]
    fn selected_tab_title_is_inset_from_selection_background() {
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        app.new_doc();
        edit(&mut app, 1, |s| s.push('x'));
        let mut t = 0.0;
        frame(&ctx, &mut app, &mut t, vec![], false);
        let out = frame(&ctx, &mut app, &mut t, vec![], false);
        let sel = ctx.style().visuals.selection.bg_fill;
        let mut bg = None;
        let mut text = None;
        fn walk(s: &egui::Shape, sel: egui::Color32, bg: &mut Option<egui::Rect>, text: &mut Option<egui::Pos2>) {
            match s {
                egui::Shape::Vec(v) => v.iter().for_each(|x| walk(x, sel, bg, text)),
                egui::Shape::Rect(r) if r.fill == sel => *bg = Some(r.rect),
                egui::Shape::Text(tx) if tx.galley.text().contains("無題 2") => {
                    let first = tx.galley.rows[0].glyphs[0].pos.x;
                    *text = Some(tx.pos + egui::vec2(first, 0.0));
                }
                _ => {}
            }
        }
        for cs in &out.shapes {
            walk(&cs.shape, sel, &mut bg, &mut text);
        }
        let (bg, text) = (bg.expect("選択の背景"), text.expect("題名"));
        assert!(
            text.x - bg.min.x >= TAB_TITLE_PAD_X - 0.5,
            "背景の左端 {} と題名の最初の文字 {} が近すぎる",
            bg.min.x,
            text.x
        );
    }

    fn tab_ids(app: &TestApp) -> Vec<u64> {
        app.tabs_iter().map(|d| d.id).collect()
    }

    /// Ctrl+クリックで複数選択に加える・外す。Shift+クリックで範囲。普通のクリックで解く
    #[test]
    fn tab_multi_selection_with_ctrl_and_shift_click() {
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        app.new_doc();
        app.new_doc();
        app.new_doc();
        let ids = tab_ids(&app);
        app.active = 0;
        // Ctrl+クリック: 選択中のタブ (0) とクリックしたタブ (2)。クリックしたタブが選択中になる
        app.run(&ctx, Action::ToggleTabSel(ids[2]));
        assert_eq!(app.tab_sel, vec![ids[0], ids[2]]);
        assert_eq!(app.active, 2);
        app.run(&ctx, Action::ToggleTabSel(ids[3]));
        assert_eq!(app.tab_sel, vec![ids[0], ids[2], ids[3]]);
        // 選択中のタブを外すと、残りのうち近いタブが選択中に
        app.run(&ctx, Action::ToggleTabSel(ids[3]));
        assert_eq!(app.tab_sel, vec![ids[0], ids[2]]);
        assert_eq!(app.active, 2);
        // 1 つだけ残るなら、複数選択ではない
        app.run(&ctx, Action::ToggleTabSel(ids[0]));
        assert!(app.tab_sel.is_empty());
        assert_eq!(app.active, 2);
        // Shift+クリック: 選択中のタブ (2) から 0 まで
        app.run(&ctx, Action::RangeTabSel(ids[0]));
        assert_eq!(app.tab_sel, vec![ids[0], ids[1], ids[2]]);
        assert_eq!(app.active, 0);
        // 普通のクリックで解く
        app.run(&ctx, Action::SelectTab(ids[3]));
        assert!(app.tab_sel.is_empty());
        // 並び替えの一括
        app.run(&ctx, Action::ReorderTabs(vec![ids[2], ids[0], ids[3], ids[1]]));
        assert_eq!(tab_ids(&app), vec![ids[2], ids[0], ids[3], ids[1]]);
        assert_eq!(app[app.active].id, ids[3], "選択中の文書は変えない");
    }

    /// 複数選択の外のタブを新しく開いて選択中になったら、次の Ctrl+クリックはそのタブから選び直す
    #[test]
    fn new_tab_outside_the_selection_starts_a_fresh_multi_selection() {
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        app.new_doc();
        app.new_doc();
        let ids = tab_ids(&app);
        app.active = 0;
        app.run(&ctx, Action::ToggleTabSel(ids[1]));
        assert_eq!(app.tab_sel, vec![ids[0], ids[1]]);
        app.new_doc();
        let c = tab_ids(&app)[app.active];
        app.run(&ctx, Action::ToggleTabSel(ids[2]));
        assert_eq!(app.tab_sel, vec![c, ids[2]]);
    }

    /// タブを右へ・左へ動かすと並びが変わり、選択中の文書は変わらない
    #[test]
    fn move_tab_reorders_and_keeps_selection() {
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        app.new_doc();
        app.new_doc();
        app.new_doc();
        let ids = tab_ids(&app);
        app.active = 3;
        app.run(&ctx, Action::MoveTab { doc: ids[0], order: vec![ids[1], ids[2], ids[0], ids[3]] });
        assert_eq!(tab_ids(&app), vec![ids[1], ids[2], ids[0], ids[3]]);
        assert_eq!(app[app.active].id, ids[3]);
        app.run(&ctx, Action::MoveTab { doc: ids[3], order: vec![ids[3], ids[1], ids[2], ids[0]] });
        assert_eq!(tab_ids(&app), vec![ids[3], ids[1], ids[2], ids[0]]);
        assert_eq!(app[app.active].id, ids[3], "動かしたのが選択中の文書でも、そのまま選択");
    }

    /// 同じ位置への移動・存在しない id・並びに無い文書は、何も変えない
    #[test]
    fn move_tab_same_position_is_noop() {
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        app.new_doc();
        app.new_doc();
        let ids = tab_ids(&app);
        app.active = 2;
        app.run(&ctx, Action::MoveTab { doc: ids[1], order: ids.clone() });
        assert_eq!(tab_ids(&app), ids);
        assert_eq!(app.active, 2);
        app.run(&ctx, Action::MoveTab { doc: 9999, order: vec![9999] });
        assert_eq!(tab_ids(&app), ids);
        app.run(&ctx, Action::MoveTab { doc: ids[0], order: vec![ids[1]] });
        assert_eq!(tab_ids(&app), ids);
    }

    /// 位置は実行するときに、残っている文書だけで数え直す: 同じフレームの先の操作で並びの中の
    /// タブが閉じられても、前後のタブとの関係を保つ
    #[test]
    fn move_tab_resolves_position_after_a_close() {
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        app.new_doc();
        app.new_doc();
        app.new_doc();
        let ids = tab_ids(&app); // a b c d
        app.active = 0;
        app.run(&ctx, Action::Close(0)); // a を閉じる: b c d
        app.run(&ctx, Action::MoveTab { doc: ids[3], order: vec![ids[0], ids[1], ids[3], ids[2]] });
        assert_eq!(tab_ids(&app), vec![ids[1], ids[3], ids[2]], "d は b と c の間");
    }

    /// 確認の画面が出ている間は並べ替えない
    #[test]
    fn move_tab_refused_while_modal_pending() {
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        app.new_doc();
        let ids = tab_ids(&app);
        app.active = 1;
        app.push_modal(Modal::Info("x".into()));
        app.run(&ctx, Action::MoveTab { doc: ids[0], order: vec![ids[1], ids[0]] });
        assert_eq!(tab_ids(&app), ids);
        assert_eq!(app.active, 1);
    }

    /// 並べ替えの後も、画面を描ける (フレームの操作として実行される)
    #[test]
    fn move_tab_through_frame() {
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        app.new_doc();
        let ids = tab_ids(&app);
        let mut t = 0.0;
        frame(&ctx, &mut app, &mut t, vec![], false);
        let _ = ctx.run(
            egui::RawInput {
                time: Some(1.0),
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                ..Default::default()
            },
            |ctx| app.update_ui_with(ctx, 0, vec![Action::MoveTab { doc: ids[1], order: vec![ids[1], ids[0]] }]),
        );
        assert_eq!(tab_ids(&app), vec![ids[1], ids[0]]);
    }

    /// 検索の強調付き・検索バー (折り返し付き) を開いたままでも描画でき、本文が変わると
    /// 強調と一致の一覧が新しい本文に追従する。galley は自前で使い回さず、egui のキャッシュに任せる
    #[test]
    fn highlight_follows_text_without_own_galley_cache() {
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        app[0].text = "abc abc\nxyz abc".into();
        app[0].edited();
        app.find.open = true;
        app.find.show_replace = true;
        app.find.query = "abc".into();
        let mut t = 0.0;
        frame(&ctx, &mut app, &mut t, vec![], false);
        frame(&ctx, &mut app, &mut t, vec![], false);
        assert_eq!(app[0].matches().len(), 3);
        // 入力で本文が変わると、次の描画で一致の一覧も作り直される
        frame(&ctx, &mut app, &mut t, vec![egui::Event::Text("abc".into())], false);
        frame(&ctx, &mut app, &mut t, vec![], false);
        assert!(app[0].text.contains("abc") && app[0].text.len() > 15);
        assert_eq!(
            app[0].matches().len(),
            search::find_all(&app[0].text, "abc", false).len()
        );
        assert_eq!(app[0].rev, 2);
        // 自前の galley キャッシュは持たない (メモリ・フォントアトラス作り直しの問題を避ける)
        assert!(app[0].row_lines.is_some());
    }

    /// 行番号用の表は、同じ galley のときだけ使い回し、galley が変われば (フォントアトラスの
    /// 作り直しや本文の変更で egui が新しい galley を作れば) 作り直す。galley 自体は持たない
    #[test]
    fn row_lines_do_not_keep_galley_alive() {
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |_| {});
        let font = egui::FontId::monospace(14.0);
        let mut cache = None;
        let lay = |text: &str| {
            ctx.fonts(|f| f.layout(text.into(), font.clone(), egui::Color32::WHITE, 100.0))
        };
        let g1 = lay("a\nb\nc");
        assert_eq!(row_lines_for(&mut cache, &g1), &[1, 2, 3]);
        // 表が持つのは Weak だけ (galley の寿命は egui のキャッシュが決める)
        assert!(cache.as_ref().is_some_and(|c| c.galley.strong_count() >= 1));
        let g2 = lay("a\nb");
        assert_eq!(row_lines_for(&mut cache, &g2), &[1, 2], "別の galley なら作り直す");
    }

    // ---- 読み直し (項目 1)

    /// 読み込み中に編集した文書へ、読み直しの結果を上書きしない
    #[test]
    fn reload_result_discarded_if_edited_while_loading() {
        let t = Tmp::new();
        let p = t.file("f.txt", b"disk v1");
        let mut app = app();
        open(&mut app, &p);
        let ctx = app.core.sh.ctx.clone();
        app.run(&ctx, Action::Reload(Enc::Utf8)); // 未保存の編集は無いので、そのまま始まる
        assert_eq!(app.core.sh.loads.len(), 1);
        edit(&mut app, 0, |s| s.push_str(" + typing"));
        wait_loads(&mut app);
        assert_eq!(app[0].text, "disk v1 + typing", "編集は消えない");
        assert!(app[0].dirty);
        assert!(app.status.contains("読み込み中に変更されたため、開き直しを中止しました"));
    }

    /// 読み込み中に名前を付けて保存した文書へ、元のファイルの内容と指紋を入れない
    #[test]
    fn reload_result_discarded_if_saved_as_elsewhere_while_loading() {
        let t = Tmp::new();
        let a = t.file("a.txt", b"from A");
        let mut app = app();
        open(&mut app, &a);
        let ctx = app.core.sh.ctx.clone();
        app.run(&ctx, Action::Reload(Enc::Utf8));
        edit(&mut app, 0, |s| s.push_str("!"));
        let b = t.0.join("b.txt");
        assert!(app.write_doc(&ctx, 0, b.clone(), Then::None, Confirmed::default()));
        let fp_b = app[0].fingerprint.clone();
        wait_loads(&mut app);
        assert_eq!(app[0].path.as_deref(), Some(b.as_path()));
        assert_eq!(app[0].text, "from A!");
        assert_eq!(app[0].fingerprint, fp_b, "B の指紋のまま");
        assert!(!app[0].dirty);
        assert!(app.status.contains("中止"));
    }

    /// 文字コード・改行コードを変えた場合も、読み込み中の結果は捨てる
    #[test]
    fn reload_result_discarded_if_encoding_changed_while_loading() {
        let t = Tmp::new();
        let p = t.file("f.txt", b"abc");
        let mut app = app();
        open(&mut app, &p);
        let ctx = app.core.sh.ctx.clone();
        app.run(&ctx, Action::Reload(Enc::Utf8));
        app.run(&ctx, Action::SetEol(Eol::Lf));
        wait_loads(&mut app);
        assert_eq!(app[0].eol, Eol::Lf);
        assert!(app[0].dirty);
        // 何も変わっていなければ取り込まれる
        app.run(&ctx, Action::SetEol(Eol::CrLf));
        app.run(&ctx, Action::Reload(Enc::Legacy(encoding_rs::SHIFT_JIS)));
        wait_loads(&mut app);
        assert!(app.status.contains("再読み込み"), "{}", app.status);
    }

    // ---- 外部変更の承知 (項目 3)

    /// 「上書きする」と答えた後、別の確認を出している間にファイルがもう一度変わったら、
    /// 気づかずに上書きせず、もう一度確認する
    #[test]
    fn second_external_change_after_approval_asks_again() {
        let t = Tmp::new();
        let p = t.file("f.txt", b"one");
        let mut app = app();
        open(&mut app, &p);
        let sjis = Enc::Legacy(encoding_rs::SHIFT_JIS);
        app[0].enc = sjis;
        app[0].eol = Eol::Lf;
        edit(&mut app, 0, |s| s.push('\u{a5}'));
        std::fs::write(&p, b"first external change").unwrap();
        let ctx = app.core.sh.ctx.clone();
        app.run(&ctx, Action::Save);
        assert!(matches!(app.modal(), Some(Modal::Conflict { .. })));
        confirm(&mut app); // 1 回目の変更は承知。次に文字コードの警告が出る
        assert!(matches!(app.modal(), Some(Modal::Lossy { .. })), "{:?}", app.status);
        // 警告を出している間に、ファイルが 2 回目の変更を受ける
        std::fs::write(&p, b"second, different external change").unwrap();
        confirm(&mut app);
        assert!(
            matches!(app.modal(), Some(Modal::Conflict { .. })),
            "もう一度確認する"
        );
        assert_eq!(std::fs::read(&p).unwrap(), b"second, different external change");
        assert!(app[0].dirty);
        // 新しい状態を承知して上書きすれば保存できる (文字コードの警告には答え済み)
        confirm(&mut app);
        assert!(app.modal().is_none(), "{:?}", app.status);
        assert_eq!(std::fs::read(&p).unwrap(), [b'o', b'n', b'e', 0x5C]);
    }

    /// 新しいファイルの保存先に、確認の後で同じ名前のファイルができていたら、上書きせず確認する
    #[test]
    fn late_created_file_is_not_overwritten() {
        let t = Tmp::new();
        let mut app = app();
        let ctx = app.core.sh.ctx.clone();
        let target = t.0.join("new.txt");
        edit(&mut app, 0, |s| s.push_str("mine"));
        // 保存先は存在しない → そのつもりで書き始めるが、直前に他のプログラムが作る
        // (write_doc の途中は割り込めないので、期待が崩れた状況を直接 fileio で再現する)
        std::fs::write(&target, b"theirs").unwrap();
        let r = fileio::atomic_write(&target, b"mine", &fileio::Expect::Is(None));
        assert_eq!(r, Err(fileio::WriteError::Conflict));
        assert_eq!(std::fs::read(&target).unwrap(), b"theirs");
        // アプリ経由でも、今ある状態を見て確認なしに上書きすることはない
        // (名前を付けて保存で既存ファイルを選んだときは、OS のダイアログが確認済み)
        assert!(app.write_doc(&ctx, 0, target.clone(), Then::None, Confirmed::default()));
        assert_eq!(std::fs::read(&target).unwrap(), b"mine");
    }

    // ---- フォーカス・取り込みの順序 (項目 7)

    /// 読み込み中にユーザーが別のタブへ移っていたら、開いたタブを選択しない
    #[test]
    fn finished_open_does_not_steal_active_tab() {
        let t = Tmp::new();
        let a = t.file("a.txt", b"aaa");
        let b = t.file("b.txt", b"bbb");
        let mut app = app();
        open(&mut app, &a);
        app.open_path(b.clone());
        let ctx = app.core.sh.ctx.clone();
        app.run(&ctx, Action::New); // 読み込み中に、新しいタブへ移った
        let before = app.active;
        wait_loads(&mut app);
        assert_eq!(app.n_tabs(), 3, "タブは追加される");
        assert_eq!(app.active, before, "選択は動かない");
        assert!(app[app.active].path.is_none());
        assert!(app.status.contains("「b.txt」を開きました"), "{}", app.status);
        // 何も変えなければ、従来どおり開いたタブを選択する
        let c = t.file("c.txt", b"ccc");
        open(&mut app, &c);
        assert_eq!(app[app.active].title(), "c.txt");
    }

    /// 読み込みが終わるのと同じフレームのキー入力は、元のタブへ届く (取り込みは編集欄の後)。
    /// そのフレームで元のタブを編集した (打ち続けている) ので、新しいタブは選択せず、
    /// 背景で開く (以降の入力が新しいタブへ入らない)
    #[test]
    fn completion_in_same_frame_does_not_retarget_input() {
        let t = Tmp::new();
        let a = t.file("a.txt", b"aaa");
        let b = t.file("b.txt", b"bbb");
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        let mut clock = 0.0;
        app.open_path(a);
        wait_loads(&mut app);
        for _ in 0..3 {
            frame(&ctx, &mut app, &mut clock, vec![], false); // 編集欄にフォーカスが付く
        }
        app.open_path(b);
        // 読み込みのスレッドが終わるまで待つ (結果の取り込みは、次のフレームの最後に行われる)
        settle_loads(&mut app);
        frame(
            &ctx,
            &mut app,
            &mut clock,
            vec![egui::Event::Text("x".into())],
            false,
        );
        let a_idx = app
            .tabs_iter()
            .position(|d| d.title() == "a.txt")
            .expect("a が開いている");
        let b_idx = app
            .tabs_iter()
            .position(|d| d.title() == "b.txt")
            .expect("b も取り込まれている");
        assert!(app[a_idx].text.contains('x'), "入力は元のタブへ: {:?}", app[a_idx].text);
        assert_eq!(app[b_idx].text, "bbb", "新しいタブには入らない");
        assert_eq!(app.active, a_idx, "打っている最中なので、新しいタブは選択しない");
        assert!(app.status.contains("「b.txt」を開きました"), "{}", app.status);
    }

    // ---- 確認の待ち行列 (項目 8)

    /// 大きなファイルを 2 つ続けて開こうとしても、確認はどちらも残る
    #[test]
    fn two_large_open_confirmations_are_both_kept() {
        let t = Tmp::new();
        let mk = |name: &str| {
            let p = t.0.join(name);
            let f = std::fs::File::create(&p).unwrap();
            f.set_len(fileio::LARGE_FILE_BYTES + 1).unwrap();
            p
        };
        let (a, b) = (mk("big_a.bin"), mk("big_b.bin"));
        let mut app = app();
        app.open_path(a.clone());
        app.open_path(b.clone());
        assert_eq!(app.modals.len(), 2);
        assert!(matches!(app.modal(), Some(Modal::ConfirmLargeOpen { path, .. }) if *path == a));
        let ctx = app.core.sh.ctx.clone();
        app.run(&ctx, Action::DismissModal);
        assert!(matches!(app.modal(), Some(Modal::ConfirmLargeOpen { path, .. }) if *path == b));
    }

    /// 保存の途中の確認 (続きの操作つき) は、バックグラウンドの読み込みの失敗の通知で消えない
    #[test]
    fn background_failure_does_not_replace_save_flow_modal() {
        let t = Tmp::new();
        let p = t.file("f.txt", b"one");
        let mut app = app();
        open(&mut app, &p);
        std::fs::write(&p, b"changed elsewhere").unwrap();
        edit(&mut app, 0, |s| s.push_str("-mine"));
        let ctx = app.core.sh.ctx.clone();
        let id = app[0].id;
        app.run(&ctx, Action::SaveAndClose(id));
        assert!(matches!(app.modal(), Some(Modal::Conflict { then: Then::Close(_), .. })));
        // 読み込みの失敗が届く
        open(&mut app, &t.0.join("missing.txt"));
        assert_eq!(app.modals.len(), 2);
        assert!(
            matches!(app.modal(), Some(Modal::Conflict { then: Then::Close(_), .. })),
            "保存の確認が先頭のまま"
        );
        confirm(&mut app);
        assert!(app.tabs_iter().all(|d| d.id != id), "続きの操作 (閉じる) が行われた");
        assert!(matches!(app.modal(), Some(Modal::Info(_))), "通知はその後で出る");
    }

    // ---- 閉じる要求と画面の操作 (項目 9)

    /// 「すべて置換」と閉じる要求が同じフレームに来ても、置換後の未保存の変更を確認する
    #[test]
    fn replace_all_and_close_in_same_frame_is_confirmed() {
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        app[0].text = "abc abc".into();
        app[0].mark_saved();
        app[0].edited();
        app.find.open = true;
        app.find.show_replace = true;
        app.find.query = "abc".into();
        app.find.replacement = "x".into();
        let mut t = 0.0;
        frame(&ctx, &mut app, &mut t, vec![], false);
        assert!(!app[0].dirty);
        // 閉じる要求と、「すべて置換」のクリックが同じフレームに来る
        t += 0.05;
        let mut raw = egui::RawInput {
            time: Some(t),
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        raw.viewports
            .get_mut(&egui::ViewportId::ROOT)
            .unwrap()
            .events
            .push(egui::ViewportEvent::Close);
        let out = ctx.run(raw, |ctx| {
            app.update_ui_with(ctx, 0, vec![Action::ReplaceAll]);
        });
        assert_eq!(app[0].text, "x x");
        assert!(app[0].dirty);
        assert!(cancels_close(&out), "閉じるのを取り消す");
        assert!(matches!(app.modal(), Some(Modal::ConfirmExit)));
        // 確認が重複して積まれない
        let mut raw = egui::RawInput {
            time: Some(t + 0.05),
            ..Default::default()
        };
        raw.viewports
            .get_mut(&egui::ViewportId::ROOT)
            .unwrap()
            .events
            .push(egui::ViewportEvent::Close);
        let _ = ctx.run(raw, |ctx| app.update_ui(ctx, 0));
        assert_eq!(app.modals.len(), 1);
    }

    // ---- Undo 履歴のメモリ (項目 10)

    /// タブを閉じると、編集欄の状態 (Undo 履歴) も egui の記憶から取り除く
    #[test]
    fn closing_tab_forgets_editor_state() {
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        app.new_doc();
        let id = app[1].id;
        let mut text = "abc".to_string();
        assert!(replace_text_with_undo(
            &ctx,
            editor_id(id),
            &mut text,
            "xyz".into(),
            (0, 0)
        ));
        assert!(TextEditState::load(&ctx, editor_id(id)).is_some());
        assert_eq!(recorded_undo_limit(&ctx, editor_id(id)), 100);
        app.close_now(1);
        assert!(TextEditState::load(&ctx, editor_id(id)).is_none());
        // 置き換えられた (空のタブ → 開いたファイル) 文書の状態も残さない
        let t = Tmp::new();
        let p = t.file("a.txt", b"aaa");
        let blank_id = app[0].id;
        let mut s = String::new();
        assert!(replace_text_with_undo(&ctx, editor_id(blank_id), &mut s, "".into(), (0, 0)));
        open(&mut app, &p);
        assert!(TextEditState::load(&ctx, editor_id(blank_id)).is_none());
    }

    /// 大きな文書ほど履歴の件数を絞る (全体で約 256 MiB に収める)
    #[test]
    fn undo_history_is_bounded_by_document_size() {
        assert_eq!(undo_limit(0), 100);
        assert_eq!(undo_limit(1024 * 1024), 100);
        assert_eq!(undo_limit(10 * 1024 * 1024), 25);
        assert_eq!(undo_limit(64 * 1024 * 1024), 4);
        assert_eq!(undo_limit(1024 * 1024 * 1024), 2, "最小 2 件");
        let ctx = egui::Context::default();
        let id = editor_id(11);
        reset_editor_state(&ctx, id, 64 * 1024 * 1024);
        assert_eq!(recorded_undo_limit(&ctx, id), 4);
        // 実際に、件数を超えた古い履歴は捨てられる
        let mut u = bounded_undoer(2);
        for i in 0..6 {
            u.add_undo(&(CCursorRange::default(), format!("state {i}")));
        }
        let mut cur = (CCursorRange::default(), "state 6".to_string());
        let mut steps = 0;
        while let Some(prev) = u.undo(&cur).cloned() {
            cur = prev;
            steps += 1;
            assert!(steps < 10);
        }
        assert!(steps <= 2, "{steps}");
        // 大きな文書の置換では、履歴を絞った新しい履歴にする
        let id2 = editor_id(12);
        let mut text = "a".repeat(8 * 1024 * 1024);
        let new_text = "b".repeat(8 * 1024 * 1024);
        assert!(replace_text_with_undo(&ctx, id2, &mut text, new_text, (0, 0)));
        assert_eq!(recorded_undo_limit(&ctx, id2), undo_limit(8 * 1024 * 1024));
        assert_eq!(text.as_bytes()[0], b'b');
    }

    // ---- 保存の安全 (項目 11)

    /// 保存に失敗したら、画面の文字も Undo 履歴も変えない (準備は書き込みの前に済ませるが、
    /// 反映は書き込みの成功の後だけ)
    #[test]
    fn failed_lossy_save_leaves_text_and_history_untouched() {
        let t = Tmp::new();
        let p = t.file("f.txt", b"x");
        let mut perm = std::fs::metadata(&p).unwrap().permissions();
        perm.set_readonly(true);
        std::fs::set_permissions(&p, perm.clone()).unwrap();
        let mut app = app();
        open(&mut app, &p);
        let ctx = app.core.sh.ctx.clone();
        let id = app[0].id;
        app[0].enc = Enc::Legacy(encoding_rs::SHIFT_JIS);
        edit(&mut app, 0, |s| s.push('\u{a5}'));
        app.run(&ctx, Action::Save);
        confirm(&mut app); // 文字コードの警告に「それでも保存」
        assert!(matches!(app.modal(), Some(Modal::Info(m)) if m.contains("保存に失敗")));
        assert_eq!(app[0].text, "x\u{a5}", "画面の文字はそのまま");
        assert!(app[0].dirty);
        // Undo 履歴も触らない (開いたときの空の履歴のまま)
        let mut u = TextEditState::load(&ctx, editor_id(id)).unwrap().undoer();
        let cur = (CCursorRange::default(), app[0].text.clone());
        assert!(u.undo(&cur).is_none(), "履歴も触らない");
        perm.set_readonly(false);
        std::fs::set_permissions(&p, perm).unwrap();
    }

    /// 準備した置換は、反映するまで本文も履歴も変えず、反映後は 1 回の Ctrl+Z で戻せる
    #[test]
    fn prepared_replace_applies_only_on_apply() {
        let ctx = egui::Context::default();
        let id = editor_id(21);
        let mut text = "a\u{a5}b".to_string();
        let p = prepare_replace(&ctx, id, &text, "a\\b".into(), (0, 0)).unwrap();
        assert_eq!(text, "a\u{a5}b");
        assert!(TextEditState::load(&ctx, id).is_none());
        p.apply(&ctx, id, &mut text);
        assert_eq!(text, "a\\b");
        let mut u = TextEditState::load(&ctx, id).unwrap().undoer();
        let cur = (CCursorRange::default(), text.clone());
        assert!(u.undo(&cur).is_some_and(|(_, s)| s == "a\u{a5}b"));
    }

    // ---- 検索 (項目 5 / 16)

    /// 短い検索語を大きな文書で探しても、保存する一致は上限まで。
    /// カーソルが一覧の外 (上限より後ろ) にあっても、次・前へ移動できる
    #[test]
    fn find_navigation_works_beyond_stored_matches() {
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        let n = search::MAX_STORED_MATCHES + 50_000;
        app[0].text = "a".repeat(n);
        app[0].edited();
        app.find.query = "a".into();
        app[0].ensure_matches("a", false);
        let c = app[0].find_cache.as_ref().unwrap();
        assert_eq!(c.matches.len(), search::MAX_STORED_MATCHES);
        assert_eq!(c.byte_ranges.len(), search::MAX_STORED_MATCHES);
        assert!(c.capped);
        let id = editor_id(app[0].id);
        let far = search::MAX_STORED_MATCHES + 1_000;
        set_editor_sel(&ctx, id, far, far);
        app.run(&ctx, Action::FindNext);
        assert_eq!(editor_sel(&ctx, id), Some((far, far + 1)));
        app.run(&ctx, Action::FindNext);
        assert_eq!(editor_sel(&ctx, id), Some((far + 1, far + 2)));
        app.run(&ctx, Action::FindPrev);
        assert_eq!(editor_sel(&ctx, id), Some((far, far + 1)));
        assert!(app.status.contains("選択しました"), "{}", app.status);
        // 末尾から次へ進むと、先頭へ折り返す
        set_editor_sel(&ctx, id, n, n);
        app.run(&ctx, Action::FindNext);
        assert_eq!(editor_sel(&ctx, id), Some((0, 1)));
        assert!(app.status.contains("100,000 件以上"), "{}", app.status);
    }

    /// 「すべて置換」は一致の一覧を作らずに走査し、置換後の大きさの上限は先に判定する
    #[test]
    fn replace_all_streams_without_match_list() {
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        app[0].text = "a".repeat(500_000);
        app[0].edited();
        app.find.query = "a".into();
        app.find.replacement = "bb".into();
        app.run(&ctx, Action::ReplaceAll);
        assert_eq!(app[0].text.len(), 1_000_000);
        assert!(app[0].text.bytes().all(|b| b == b'b'));
        assert!(app[0].find_cache.is_none(), "一覧は作らない");
        assert!(app.status.contains("500000 件"), "{}", app.status);
        // Ctrl+Z 相当で元に戻せる
        let mut u = TextEditState::load(&ctx, editor_id(app[0].id)).unwrap().undoer();
        let cur = (CCursorRange::default(), app[0].text.clone());
        assert!(u.undo(&cur).is_some_and(|(_, s)| s.len() == 500_000));
        // 上限を超える置換は、何も変えずに断る
        let mut app = TestApp::blank(egui::Context::default());
        app[0].text = "a".repeat(2000);
        app.find.query = "a".into();
        app.find.replacement = "x".repeat(300_000);
        let ctx = app.core.sh.ctx.clone();
        app.run(&ctx, Action::ReplaceAll);
        assert_eq!(app[0].text.len(), 2000);
        assert!(matches!(app.modal(), Some(Modal::Info(m)) if m.contains("上限")));
    }

    /// 1 件ずつの置換は、一覧の外 (上限より後ろ) の一致も置換できる
    #[test]
    fn replace_one_works_beyond_stored_matches() {
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        let n = search::MAX_STORED_MATCHES + 10;
        app[0].text = "a".repeat(n);
        app[0].edited();
        app.find.query = "a".into();
        app.find.replacement = "Z".into();
        let id = editor_id(app[0].id);
        set_editor_sel(&ctx, id, n - 3, n - 2);
        app.run(&ctx, Action::ReplaceOne);
        assert_eq!(app[0].text.chars().nth(n - 3), Some('Z'));
        assert_eq!(app[0].text.matches('Z').count(), 1);
        // 次の一致が選択されている
        assert_eq!(editor_sel(&ctx, id), Some((n - 2, n - 1)));
    }

    /// 現在位置は 1 フレームに 1 回求め、一覧が昇順なので二分探索で引く
    #[test]
    fn find_position_is_computed_once_per_frame() {
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        app[0].text = "ab ab ab".into();
        app[0].edited();
        app.find.open = true;
        app.find.query = "ab".into();
        let id = editor_id(app[0].id);
        let mut t = 0.0;
        frame(&ctx, &mut app, &mut t, vec![], false);
        set_editor_sel(&ctx, id, 3, 5);
        frame(&ctx, &mut app, &mut t, vec![], false);
        assert_eq!(app.find_pos.exact, Some(1));
        assert_eq!(app.find_pos.current, Some(1));
        set_editor_sel(&ctx, id, 5, 5);
        frame(&ctx, &mut app, &mut t, vec![], false);
        assert_eq!(app.find_pos.exact, None);
        assert_eq!(app.find_pos.current, Some(2), "選択の後ろの次の一致");
        assert_eq!(with_commas(100_000), "100,000");
        assert_eq!(with_commas(999), "999");
        assert_eq!(with_commas(1_234_567), "1,234,567");
    }

    // ---- 改行混在の表示 (項目 19)

    /// 改行コードの混在は、保存して統一するまで文書ごとに覚えておく
    /// (他のタブの読み込みなどで状態表示が変わっても消えない)
    #[test]
    fn mixed_eol_is_kept_per_document_until_saved() {
        let t = Tmp::new();
        let m = t.file("mixed.txt", b"a\r\nb\nc\r");
        let other = t.file("other.txt", b"plain");
        let mut app = app();
        open(&mut app, &m);
        assert!(app[0].mixed_eol);
        open(&mut app, &other);
        assert!(!app[1].mixed_eol);
        assert!(app[0].mixed_eol, "他のタブを開いても残る");
        assert!(!app.status.contains("混在"), "状態表示からは消える");
        // 描画できる (状態表示に、タブごとの表示が出る)
        let ctx = app.core.sh.ctx.clone();
        app.active = 0;
        let mut clock = 0.0;
        frame(&ctx, &mut app, &mut clock, vec![], false);
        // 保存すると解除される
        edit(&mut app, 0, |s| s.push('!'));
        app.run(&ctx, Action::Save);
        assert!(!app[0].mixed_eol);
        // 読み直しで改行が混在していれば、また立つ
        std::fs::write(&m, b"x\r\ny\n").unwrap();
        app.run(&ctx, Action::Reload(Enc::Utf8));
        wait_loads(&mut app);
        assert!(app[0].mixed_eol);
    }

    /// 変更の世代: 本文の編集・保存・文字コード/改行コードの変更で進む
    #[test]
    fn document_generation_tracks_every_change() {
        let t = Tmp::new();
        let p = t.file("g.txt", b"abc");
        let mut app = app();
        open(&mut app, &p);
        let ctx = app.core.sh.ctx.clone();
        let g0 = app[0].generation;
        edit(&mut app, 0, |s| s.push('x'));
        let g1 = app[0].generation;
        assert!(g1 > g0);
        app.run(&ctx, Action::SetEol(Eol::Lf));
        let g2 = app[0].generation;
        assert!(g2 > g1);
        app.run(&ctx, Action::Convert(Enc::Utf8Bom));
        let g3 = app[0].generation;
        assert!(g3 > g2);
        app.run(&ctx, Action::Save);
        assert!(app[0].generation > g3);
    }

    // ---- 第 3 回レビュー

    /// 名前を付けて保存で、文字コードの警告を出している間に他のプログラムが保存先を作ったら、
    /// 警告に答えた後でも気づかずに上書きせず、確認する (保存先を選んだ時点の状態を持ち回る)
    #[test]
    fn save_as_expectation_survives_lossy_warning() {
        let t = Tmp::new();
        let mut app = app();
        let ctx = app.core.sh.ctx.clone();
        app[0].enc = Enc::Legacy(encoding_rs::SHIFT_JIS);
        edit(&mut app, 0, |s| s.push('\u{a5}'));
        let target = t.0.join("B.txt");
        // 保存先は存在しない。文字コードの警告が出る
        assert!(!app.write_doc(&ctx, 0, target.clone(), Then::None, Confirmed::default()));
        assert!(matches!(app.modal(), Some(Modal::Lossy { .. })));
        // 警告を出している間に、他のプログラムが保存先を作る
        std::fs::write(&target, b"theirs").unwrap();
        confirm(&mut app); // 「それでも保存」
        assert!(
            matches!(app.modal(), Some(Modal::Conflict { .. })),
            "確認し直す: {:?}",
            app.status
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"theirs", "上書きしない");
        assert!(app[0].dirty);
        // 新しい状態を承知して上書きすれば保存できる (文字コードの警告には答え済み)
        confirm(&mut app);
        assert!(app.modal().is_none(), "{:?}", app.status);
        assert_eq!(std::fs::read(&target).unwrap(), [0x5C]);
        assert!(!app[0].dirty);
    }

    /// 同じく、他のプログラムが保存先を更新した場合 (すでにある保存先を選んだとき)
    #[test]
    fn save_as_existing_target_updated_during_warning_asks_again() {
        let t = Tmp::new();
        let target = t.file("B.txt", b"old");
        let mut app = app();
        let ctx = app.core.sh.ctx.clone();
        app[0].enc = Enc::Legacy(encoding_rs::SHIFT_JIS);
        edit(&mut app, 0, |s| s.push('\u{a5}'));
        assert!(!app.write_doc(&ctx, 0, target.clone(), Then::None, Confirmed::default()));
        assert!(matches!(app.modal(), Some(Modal::Lossy { .. })));
        std::fs::write(&target, b"updated by another program").unwrap();
        confirm(&mut app);
        assert!(matches!(app.modal(), Some(Modal::Conflict { .. })));
        assert_eq!(std::fs::read(&target).unwrap(), b"updated by another program");
    }

    /// 保存の直後に保存先を確かめられなかったとき (`disk_unverified`) は、次の保存の前に確認する
    #[test]
    fn unverified_disk_state_asks_before_next_save() {
        let t = Tmp::new();
        let p = t.file("f.txt", b"one");
        let mut app = app();
        open(&mut app, &p);
        let ctx = app.core.sh.ctx.clone();
        edit(&mut app, 0, |s| s.push('!'));
        app[0].fingerprint = None;
        app[0].disk_unverified = true;
        app.run(&ctx, Action::Save);
        assert!(matches!(app.modal(), Some(Modal::Conflict { .. })));
        assert_eq!(std::fs::read(&p).unwrap(), b"one");
        confirm(&mut app);
        assert_eq!(std::fs::read(&p).unwrap(), b"one!");
        assert!(!app[0].disk_unverified, "確認して保存すれば元に戻る");
        assert!(app[0].fingerprint.is_some());
        // 通常の保存では、保存先の指紋は書いた内容そのもの (確かめられた状態)
        edit(&mut app, 0, |s| s.push('?'));
        app.run(&ctx, Action::Save);
        assert!(app.modal().is_none());
        assert_eq!(std::fs::read(&p).unwrap(), b"one!?");
        assert_eq!(app[0].fingerprint, fileio::fingerprint(&p));
    }

    /// 実際の保存で、置き換えの直後に保存先が差し替わった (`Written::Unverified`) とき:
    /// 保存済みにせず (変更ありのまま)、タブを閉じる・終了する操作を止めて、確認の画面を出す。
    /// 変更がなくても、次の保存は (「変更はありません」で終わらず) 確認に進む
    #[test]
    fn unverified_save_keeps_tab_dirty_and_stops_close_and_exit() {
        let t = Tmp::new();
        let p = t.file("f.txt", b"one");
        let mut app = app();
        open(&mut app, &p);
        let ctx = app.core.sh.ctx.clone();
        let id = app[0].id;
        edit(&mut app, 0, |s| s.push_str("-mine"));
        fileio::test_hooks::after_replace(|t| std::fs::write(t, b"synced elsewhere").unwrap());
        app.run(&ctx, Action::SaveAndClose(id));
        assert_eq!(std::fs::read(&p).unwrap(), b"synced elsewhere");
        assert!(matches!(app.modal(), Some(Modal::Unverified { preserved: None, .. })));
        assert_eq!(app.n_tabs(), 1);
        assert_eq!(app[0].id, id, "保存して閉じる、は閉じない");
        assert!(app[0].dirty, "保存済みにしない");
        assert!(app[0].disk_unverified);
        assert_eq!(app[0].text, "one-mine", "編集内容は残っている");
        // 確認の画面を閉じた後、変更がなくても次の保存は確認に進む
        app.run(&ctx, Action::DismissModal);
        app.run(&ctx, Action::Save);
        assert!(matches!(app.modal(), Some(Modal::Conflict { .. })));
        assert!(!app.status.contains("変更はありません"));
        assert_eq!(std::fs::read(&p).unwrap(), b"synced elsewhere");
        app.run(&ctx, Action::DismissModal);
        // すべて保存して終了、も止まる
        fileio::test_hooks::after_replace(|t| std::fs::write(t, b"synced again").unwrap());
        app[0].disk_unverified = false;
        app[0].fingerprint = fileio::fingerprint(&p);
        app.run(&ctx, Action::SaveAllAndExit);
        assert!(!app.allow_exit, "終了しない");
        assert!(matches!(app.modal(), Some(Modal::Unverified { .. })));
        assert!(app[0].dirty);
    }

    /// 保存の直後に保存先を確かめられなかった文書は、保存済みの版へ Undo で戻しても、
    /// 変更ありのまま。タブを閉じる・終了する操作は、確認なしに内容を捨てない
    #[test]
    fn undo_to_old_snapshot_after_unverified_save_still_asks_before_close() {
        let t = Tmp::new();
        let p = t.file("f.txt", b"one");
        let mut app = app();
        open(&mut app, &p);
        let ctx = app.core.sh.ctx.clone();
        let id = app[0].id;
        edit(&mut app, 0, |s| s.push_str("-mine"));
        fileio::test_hooks::after_replace(|t| std::fs::write(t, b"synced elsewhere").unwrap());
        app.run(&ctx, Action::Save);
        assert!(matches!(app.modal(), Some(Modal::Unverified { .. })));
        app.run(&ctx, Action::DismissModal);
        // 古い保存済みの版 (保存前の内容) まで戻す
        edit(&mut app, 0, |s| *s = "one".into());
        assert!(app[0].dirty, "Undo で戻しても変更ありのまま");
        assert!(app[0].has_unsaved());
        // Ctrl+W は確認を出し、閉じない
        app.run(&ctx, Action::CloseActive);
        assert!(matches!(app.modal(), Some(Modal::ConfirmClose(i)) if *i == id));
        assert_eq!(app.n_tabs(), 1);
        assert_eq!(app[0].id, id);
        app.run(&ctx, Action::DismissModal);
        // ウィンドウを閉じる要求も取り消して、確認する
        let mut clock = 0.0;
        let out = frame(&ctx, &mut app, &mut clock, vec![], true);
        assert!(cancels_close(&out));
        assert!(matches!(app.modal(), Some(Modal::ConfirmExit)));
        app.run(&ctx, Action::DismissModal);
        // 保存し直す (確認して上書き) と、元に戻る
        app.run(&ctx, Action::Save);
        confirm(&mut app);
        assert!(!app[0].disk_unverified);
        assert!(!app[0].has_unsaved());
    }

    /// 外部の変更を承知して上書きしたときも、承知した版の内容の要約を持ち回るので、
    /// 置き換えで退避した控えは (他に何も無ければ) 残らない
    #[test]
    fn approved_conflict_overwrite_leaves_no_backup_behind() {
        let t = Tmp::new();
        let p = t.file("f.txt", b"one");
        let mut app = app();
        open(&mut app, &p);
        let ctx = app.core.sh.ctx.clone();
        edit(&mut app, 0, |s| s.push('!'));
        std::fs::write(&p, b"changed by another program").unwrap();
        app.run(&ctx, Action::Save);
        assert!(matches!(app.modal(), Some(Modal::Conflict { .. })));
        let n = std::fs::read_dir(&t.0).unwrap().count();
        confirm(&mut app);
        assert!(app.modal().is_none(), "知らせる画面は出ない");
        assert_eq!(std::fs::read(&p).unwrap(), b"one!");
        assert_eq!(std::fs::read_dir(&t.0).unwrap().count(), n, "控えは残らない");
        assert!(!app[0].dirty);
    }

    /// 読み込みの間に、最初の空のタブへ入力して空に戻した (読み込み前と同じ見た目の) ときは、
    /// その空のタブを (Undo 履歴ごと) 消さずに、新しいタブを追加する。
    /// 何も触っていない最初の空のタブは、従来どおり置き換える
    #[test]
    fn edited_blank_tab_is_not_replaced_by_finished_load() {
        let t = Tmp::new();
        let b = t.file("b.txt", b"bbb");
        // 触っていない: 置き換える
        let mut app = app();
        open(&mut app, &b);
        assert_eq!(app.n_tabs(), 1);
        assert_eq!(app[0].path.as_deref(), Some(b.as_path()));
        // 読み込みの間に入力して、空に戻した: 置き換えない
        let mut app = self::app();
        let blank_id = app[0].id;
        app.open_path(b.clone());
        edit(&mut app, 0, |s| s.push('x'));
        edit(&mut app, 0, |s| s.clear());
        assert!(!app[0].dirty && app[0].text.is_empty());
        wait_loads(&mut app);
        assert_eq!(app.n_tabs(), 2, "編集した空のタブは残る");
        assert_eq!(app[0].id, blank_id);
        assert!(app[0].path.is_none());
        assert_eq!(app[1].path.as_deref(), Some(b.as_path()));
        assert_eq!(app[app.active].id, blank_id, "選択も動かさない");
    }

    /// 置き換えの直後に、他のプログラムが同じ長さの内容で上書きして更新日時を戻しても、
    /// 「保存して閉じる」は閉じない (保存済みとは扱わない)
    #[test]
    fn same_length_overwrite_after_replace_does_not_close_tab() {
        let t = Tmp::new();
        let p = t.file("f.txt", b"one");
        let mut app = app();
        open(&mut app, &p);
        let ctx = app.core.sh.ctx.clone();
        let id = app[0].id;
        edit(&mut app, 0, |s| s.push_str("-mine"));
        fileio::test_hooks::after_replace(|t| {
            let mtime = std::fs::metadata(t).unwrap().modified().unwrap();
            let f = std::fs::OpenOptions::new().write(true).open(t).unwrap();
            std::io::Write::write_all(&mut &f, b"EXT!!!!!").unwrap();
            f.set_modified(mtime).unwrap();
        });
        app.run(&ctx, Action::SaveAndClose(id));
        assert_eq!(std::fs::read(&p).unwrap(), b"EXT!!!!!");
        assert!(matches!(app.modal(), Some(Modal::Unverified { .. })));
        assert_eq!(app.n_tabs(), 1, "閉じない");
        assert!(app[0].dirty && app[0].disk_unverified);
    }

    /// 保存の直後に確かめられなかった文書の保存し直しでは、保存先を最後まで読むのは 1 回だけ
    #[test]
    fn unverified_retry_reads_the_file_once() {
        let t = Tmp::new();
        let p = t.file("f.txt", b"one");
        let mut app = app();
        open(&mut app, &p);
        let ctx = app.core.sh.ctx.clone();
        edit(&mut app, 0, |s| s.push('!'));
        app[0].fingerprint = None;
        app[0].disk_unverified = true;
        let reads = || fileio::test_hooks::DIGESTED_READS.with(|c| c.get());
        let before = reads();
        app.run(&ctx, Action::Save);
        assert!(matches!(app.modal(), Some(Modal::Conflict { .. })));
        assert_eq!(reads() - before, 1);
        // 外部の変更の確認の画面でも 1 回
        app.run(&ctx, Action::DismissModal);
        app[0].disk_unverified = false;
        app[0].fingerprint = fileio::fingerprint_digested(&p);
        std::fs::write(&p, b"changed by another program").unwrap();
        let before = reads();
        app.run(&ctx, Action::Save);
        assert!(matches!(app.modal(), Some(Modal::Conflict { .. })));
        assert_eq!(reads() - before, 1);
    }

    /// 自動インデントを切っていても、Ctrl+Tab → Enter → 文字 は切り替え後のタブへ入る
    /// (インデントは付かない)
    #[test]
    fn ctrl_tab_enter_text_goes_to_new_tab_without_auto_indent() {
        let t = Tmp::new();
        let (ctx, mut app, mut clock, _p) = indented_app(&t, "a.txt");
        app.core.sh.auto_indent = false;
        let b = t.file("b.txt", b"    b");
        open(&mut app, &b);
        app.active = 0;
        app.focus_editor = true;
        for _ in 0..3 {
            frame_hooked(&ctx, &mut app, &mut clock, vec![]);
        }
        let (a_id, b_id) = (app[0].id, app[1].id);
        set_editor_sel(&ctx, editor_id(a_id), 3, 3);
        set_editor_sel(&ctx, editor_id(b_id), 5, 5);
        frame_hooked(&ctx, &mut app, &mut clock, vec![]);
        frame_hooked(
            &ctx,
            &mut app,
            &mut clock,
            vec![ctrl_key(Key::Tab), enter_ev(), egui::Event::Text("x".into())],
        );
        for _ in 0..6 {
            frame_hooked(&ctx, &mut app, &mut clock, vec![]);
        }
        assert_eq!(app[0].text, "  a");
        assert_eq!(app.active, 1);
        assert_eq!(app[1].text, "    b
x");
    }

    /// Ctrl+F / Ctrl+H の直後の文字は、検索欄へ入る (自動インデントの有無によらない)
    #[test]
    fn text_after_ctrl_f_or_ctrl_h_reaches_the_query_field() {
        for key in [Key::F, Key::H] {
            for auto in [true, false] {
                let t = Tmp::new();
                let (ctx, mut app, mut clock, _p) = indented_app(&t, "a.txt");
                app.core.sh.auto_indent = auto;
                frame_hooked(
                    &ctx,
                    &mut app,
                    &mut clock,
                    vec![ctrl_key(key), egui::Event::Text("x".into())],
                );
                for _ in 0..4 {
                    frame_hooked(&ctx, &mut app, &mut clock, vec![]);
                }
                assert_eq!(app.find.query, "x", "{key:?} auto={auto}");
                assert_eq!(app[0].text, "  a", "{key:?} auto={auto}");
            }
        }
    }

    /// Ctrl+F / Ctrl+H → 文字 → Enter が同じフレームに届いたら、文字は検索欄へ入り、
    /// Enter は検索欄の Enter (次を検索) として働く。編集欄は変わらない
    #[test]
    fn ctrl_f_text_enter_in_one_frame_searches() {
        for key in [Key::F, Key::H] {
            for auto in [true, false] {
                let t = Tmp::new();
                let p = t.file("a.txt", b"  a x");
                let ctx = egui::Context::default();
                let mut app = TestApp::blank(ctx.clone());
                let mut clock = 0.0;
                app.open_path(p.clone());
                wait_loads(&mut app);
                for _ in 0..3 {
                    frame(&ctx, &mut app, &mut clock, vec![], false);
                }
                app.core.sh.auto_indent = auto;
                let ed = editor_id(app[0].id);
                set_editor_sel(&ctx, ed, 3, 3);
                frame_hooked(&ctx, &mut app, &mut clock, vec![]);
                frame_hooked(
                    &ctx,
                    &mut app,
                    &mut clock,
                    vec![ctrl_key(key), egui::Event::Text("x".into()), enter_ev()],
                );
                for _ in 0..6 {
                    frame_hooked(&ctx, &mut app, &mut clock, vec![]);
                }
                let tag = format!("{key:?} auto={auto}");
                assert_eq!(app.find.query, "x", "{tag}");
                assert_eq!(app[0].text, "  a x", "{tag}");
                assert_eq!(editor_sel(&ctx, ed), Some((4, 5)), "最初の一致を選ぶ: {tag}");
            }
        }
    }

    /// 読み込みの結果を取り込むのと同じフレームに Ctrl+F / Ctrl+H が来たら、新しいタブは
    /// 背景で開く。次のフレームの文字は検索欄だけに入り、新しいタブは変わらない
    #[test]
    fn load_completion_with_ctrl_f_does_not_leak_text_into_new_tab() {
        for key in [Key::F, Key::H] {
            let t = Tmp::new();
            let a = t.file("a.txt", b"aaa");
            let b = t.file("b.txt", b"bbb");
            let ctx = egui::Context::default();
            let mut app = TestApp::blank(ctx.clone());
            let mut clock = 0.0;
            app.open_path(a);
            wait_loads(&mut app);
            for _ in 0..3 {
                frame_hooked(&ctx, &mut app, &mut clock, vec![]);
            }
            let a_id = app[0].id;
            app.open_path(b);
            settle_loads(&mut app);
            frame_hooked(&ctx, &mut app, &mut clock, vec![ctrl_key(key)]);
            assert_eq!(app.n_tabs(), 2, "B も取り込まれた");
            frame_hooked(&ctx, &mut app, &mut clock, vec![egui::Event::Text("x".into())]);
            for _ in 0..3 {
                frame_hooked(&ctx, &mut app, &mut clock, vec![]);
            }
            let bi = app.tabs_iter().position(|d| d.id != a_id).unwrap();
            assert_eq!(app.find.query, "x", "{key:?}");
            assert_eq!(app[app.active].id, a_id, "{key:?}");
            assert_eq!(app[bi].text, "bbb", "{key:?}");
            assert!(!app[bi].dirty, "{key:?}");
        }
    }

    /// 検索欄にフォーカスがあるとき、Ctrl+N → 文字 が同じフレームに届いたら、文字は新しいタブへ
    /// だけ入り、検索語は変わらない
    #[test]
    fn ctrl_n_then_text_does_not_change_the_query() {
        let t = Tmp::new();
        let (ctx, mut app, mut clock, _p) = indented_app(&t, "a.txt");
        app.run(&ctx, Action::OpenFind(false));
        app.find.query = "abc".into();
        for _ in 0..3 {
            frame_hooked(&ctx, &mut app, &mut clock, vec![]);
        }
        assert!(ctx.memory(|m| m.has_focus(find_query_id(app.wid))), "検索欄にフォーカス");
        frame_hooked(
            &ctx,
            &mut app,
            &mut clock,
            vec![ctrl_key(Key::N), egui::Event::Text("x".into())],
        );
        for _ in 0..4 {
            frame_hooked(&ctx, &mut app, &mut clock, vec![]);
        }
        assert_eq!(app.find.query, "abc");
        assert_eq!(app.n_tabs(), 2);
        assert_eq!(app[app.active].text, "x");
    }

    /// 検索欄にフォーカスがあるとき、Esc → 文字 が同じフレームに届いたら、検索バーは閉じ、
    /// 文字は (フォーカスが戻った) 編集欄へ入る。検索語は変わらない
    #[test]
    fn esc_then_text_goes_to_the_editor() {
        let t = Tmp::new();
        let (ctx, mut app, mut clock, _p) = indented_app(&t, "a.txt");
        app.run(&ctx, Action::OpenFind(false));
        app.find.query = "abc".into();
        for _ in 0..3 {
            frame_hooked(&ctx, &mut app, &mut clock, vec![]);
        }
        assert!(ctx.memory(|m| m.has_focus(find_query_id(app.wid))));
        let esc = egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        frame_hooked(&ctx, &mut app, &mut clock, vec![esc, egui::Event::Text("x".into())]);
        for _ in 0..4 {
            frame_hooked(&ctx, &mut app, &mut clock, vec![]);
        }
        assert!(!app.find.open, "検索バーは閉じる");
        assert_eq!(app.find.query, "abc");
        assert!(app[0].text.contains('x'), "{:?}", app[0].text);
    }

    /// すでに開いているファイルをドロップして (そのタブへ切り替わる) 同じフレームに来た文字は、
    /// 切り替わったタブへ入る。検索欄にフォーカスがあっても、検索語には入らない
    #[test]
    fn drop_of_open_file_then_text_goes_to_that_tab() {
        for in_query in [false, true] {
            let t = Tmp::new();
            let a = t.file("a.txt", b"aaa");
            let b = t.file("b.txt", b"bbb");
            let ctx = egui::Context::default();
            let mut app = TestApp::blank(ctx.clone());
            let mut clock = 0.0;
            open(&mut app, &a);
            open(&mut app, &b);
            app.active = 0;
            app.focus_editor = true;
            if in_query {
                app.run(&ctx, Action::OpenFind(false));
                app.find.query = "abc".into();
            }
            for _ in 0..4 {
                frame_hooked(&ctx, &mut app, &mut clock, vec![]);
            }
            let (a_id, b_id) = (app[0].id, app[1].id);
            set_editor_sel(&ctx, editor_id(b_id), 3, 3);
            clock += 0.05;
            let raw = egui::RawInput {
                time: Some(clock),
                events: vec![egui::Event::Text("x".into())],
                dropped_files: vec![egui::DroppedFile {
                    path: Some(b.clone()),
                    ..Default::default()
                }],
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| app.update_ui(ctx, 0));
            for _ in 0..3 {
                frame_hooked(&ctx, &mut app, &mut clock, vec![]);
            }
            assert_eq!(app[app.active].id, b_id, "in_query={in_query}");
            assert_eq!(app[1].text, "bbbx", "in_query={in_query}");
            assert_eq!(app[0].text, "aaa");
            let _ = a_id;
            if in_query {
                assert_eq!(app.find.query, "abc");
            }
        }
    }

    /// 最後の確認と置き換えの間に他のプログラムが書いた版は、消さずに見つけやすい名前で残し、
    /// 知らせて、閉じる・終了する操作を止める。何も無ければ控えは残らない
    #[test]
    fn version_written_before_replace_is_preserved_and_reported() {
        let t = Tmp::new();
        let p = t.file("f.txt", b"one");
        let mut app = app();
        open(&mut app, &p);
        let ctx = app.core.sh.ctx.clone();
        let id = app[0].id;
        edit(&mut app, 0, |s| s.push_str("-mine"));
        fileio::test_hooks::before_replace(|t| std::fs::write(t, b"external version").unwrap());
        app.run(&ctx, Action::SaveAndClose(id));
        assert_eq!(std::fs::read(&p).unwrap(), b"one-mine");
        assert_eq!(app.n_tabs(), 1, "閉じない");
        let Some(Modal::Info(msg)) = app.modal() else {
            panic!("退避を知らせる画面のはず");
        };
        let kept: Vec<_> = std::fs::read_dir(&t.0)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|f| {
                f.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("f (RsEditor 退避 ")
            })
            .collect();
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(std::fs::read(&kept[0]).unwrap(), b"external version");
        assert!(msg.contains(&kept[0].display().to_string()), "{msg}");
        assert!(!app[0].dirty, "保存先には書けている");
        // 何も起きなければ、控えを残さずに普通に閉じる
        app.run(&ctx, Action::DismissModal);
        edit(&mut app, 0, |s| s.push('!'));
        let n = std::fs::read_dir(&t.0).unwrap().count();
        app.run(&ctx, Action::SaveAndClose(id));
        assert_eq!(std::fs::read_dir(&t.0).unwrap().count(), n, "控えは残らない");
        assert!(app.tabs_iter().all(|d| d.id != id));
    }

    /// 読み込みが終わるのと同じフレームの Ctrl+S / すべて置換は、元のタブに対して行われる
    #[test]
    fn actions_in_completion_frame_target_original_tab() {
        let t = Tmp::new();
        let a = t.file("a.txt", b"abc");
        let b = t.file("b.txt", b"abc");
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        app.open_path(a.clone());
        wait_loads(&mut app);
        edit(&mut app, 0, |s| s.push('!'));
        app.find.query = "b".into();
        app.find.replacement = "X".into();
        app.open_path(b.clone());
        // 読み込みのスレッドが終わるまで待つ (結果の取り込みは、次のフレームの最後に行われる)
        settle_loads(&mut app);
        let raw = egui::RawInput {
            time: Some(1.0),
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| {
            app.update_ui_with(ctx, 0, vec![Action::ReplaceAll, Action::Save]);
        });
        assert_eq!(std::fs::read(&a).unwrap(), b"aXc!", "A が保存された");
        assert_eq!(std::fs::read(&b).unwrap(), b"abc", "B は変わらない");
        assert_eq!(app.n_tabs(), 2, "B も取り込まれた");
        let bi = app.tabs_iter().position(|d| d.title() == "b.txt").unwrap();
        assert_eq!(app[bi].text, "abc");
        assert!(!app[bi].dirty);
        assert!(!app[1 - bi].dirty, "A は保存済み");
    }

    /// 入力を 1 フレーム持ち越す間に読み込みが終わっても、その入力は元のタブへ届く
    /// (新しいタブは追加だけして、選択しない)
    #[test]
    fn deferred_auto_indent_stays_with_its_tab() {
        let t = Tmp::new();
        let a = t.file("a.txt", b"  a");
        let b = t.file("b.txt", b"bbb");
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        let mut clock = 0.0;
        app.open_path(a);
        wait_loads(&mut app);
        for _ in 0..3 {
            frame(&ctx, &mut app, &mut clock, vec![], false);
        }
        let a_id = app[0].id;
        set_editor_sel(&ctx, editor_id(a_id), 3, 3);
        frame(&ctx, &mut app, &mut clock, vec![], false);
        app.open_path(b);
        settle_loads(&mut app);
        // 文字入力の後ろの Enter は、次のフレームへ持ち越される。同じフレームで B の読み込みが終わる
        frame_hooked(
            &ctx,
            &mut app,
            &mut clock,
            vec![egui::Event::Text("b".into()), enter_ev()],
        );
        assert_eq!(app.n_tabs(), 2, "B も取り込まれた");
        assert!(matches!(&app.deferred_events, Some((Some(id), _)) if *id == a_id));
        assert_eq!(app[app.active].id, a_id, "持ち越し中は選択を動かさない");
        frame_hooked(&ctx, &mut app, &mut clock, vec![]);
        let ai = app.tabs_iter().position(|d| d.id == a_id).unwrap();
        assert_eq!(app[ai].text, "  ab\n  ", "持ち越した Enter は A へ届く");
        let bi = 1 - ai;
        assert_eq!(app[bi].text, "bbb", "B には入らない");
        // タブが切り替わっていれば、持ち越した入力は捨てる
        app.deferred_events = Some((Some(a_id), vec![enter_ev()]));
        app.active = bi;
        frame_hooked(&ctx, &mut app, &mut clock, vec![]);
        assert!(app.deferred_events.is_none());
        assert_eq!(app[bi].text, "bbb");
        assert_eq!(app[ai].text, "  ab\n  ");
    }

    fn ctrl_key(key: Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: if key == Key::Tab { Modifiers::CTRL } else { Modifiers::COMMAND },
        }
    }

    /// 編集欄にフォーカスがあり、キャレットが末尾にある状態の (インデント 2 つの 1 行) アプリ
    fn indented_app(t: &Tmp, name: &str) -> (egui::Context, TestApp, f64, PathBuf) {
        let p = t.file(name, b"  a");
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        let mut clock = 0.0;
        app.open_path(p.clone());
        wait_loads(&mut app);
        for _ in 0..3 {
            frame(&ctx, &mut app, &mut clock, vec![], false);
        }
        set_editor_sel(&ctx, editor_id(app[0].id), 3, 3);
        frame(&ctx, &mut app, &mut clock, vec![], false);
        (ctx, app, clock, p)
    }

    /// 文字入力 → Enter → Ctrl+S が同じフレームに届いても、保存は改行より後 (入力の順序どおり)
    #[test]
    fn text_enter_save_in_one_frame_saves_the_newline() {
        let t = Tmp::new();
        let (ctx, mut app, mut clock, p) = indented_app(&t, "a.txt");
        frame_hooked(
            &ctx,
            &mut app,
            &mut clock,
            vec![egui::Event::Text("b".into()), enter_ev(), ctrl_key(Key::S)],
        );
        for _ in 0..4 {
            frame_hooked(&ctx, &mut app, &mut clock, vec![]);
        }
        assert_eq!(app[0].text, "  ab\n  ");
        assert_eq!(std::fs::read(&p).unwrap(), b"  ab\r\n  ", "改行とインデントも保存される");
        assert!(!app[0].dirty);
        // Enter が先頭でも、後ろのショートカットは Enter の処理より後
        let q = t.file("c.txt", b"  c");
        open(&mut app, &q);
        for _ in 0..3 {
            frame_hooked(&ctx, &mut app, &mut clock, vec![]);
        }
        let ci = app.active;
        set_editor_sel(&ctx, editor_id(app[ci].id), 3, 3);
        frame_hooked(&ctx, &mut app, &mut clock, vec![]);
        frame_hooked(&ctx, &mut app, &mut clock, vec![enter_ev(), ctrl_key(Key::S)]);
        for _ in 0..4 {
            frame_hooked(&ctx, &mut app, &mut clock, vec![]);
        }
        assert_eq!(std::fs::read(&q).unwrap(), b"  c\r\n  ");
    }

    /// 文字入力 → Enter → Ctrl+Tab: 改行は元のタブへ入り、タブの切り替えはその後
    #[test]
    fn text_enter_ctrl_tab_in_one_frame_keeps_text_in_original_tab() {
        let t = Tmp::new();
        let (ctx, mut app, mut clock, _p) = indented_app(&t, "a.txt");
        let b = t.file("b.txt", b"bbb");
        open(&mut app, &b);
        app.active = 0;
        app.focus_editor = true;
        for _ in 0..3 {
            frame_hooked(&ctx, &mut app, &mut clock, vec![]);
        }
        let a_id = app[0].id;
        set_editor_sel(&ctx, editor_id(a_id), 3, 3);
        frame_hooked(&ctx, &mut app, &mut clock, vec![]);
        frame_hooked(
            &ctx,
            &mut app,
            &mut clock,
            vec![
                egui::Event::Text("b".into()),
                enter_ev(),
                egui::Event::Text("Z".into()),
                ctrl_key(Key::Tab),
            ],
        );
        for _ in 0..5 {
            frame_hooked(&ctx, &mut app, &mut clock, vec![]);
        }
        assert_eq!(app[0].text, "  ab\n  Z", "元のタブに改行と、その後の文字が入る");
        assert_eq!(app.active, 1, "切り替えは入力の後");
        assert_eq!(app[1].text, "bbb");
    }

    /// `tab_gesture_split` の切り方: タブの押下が 1 つ終わった後の、次の主ボタンの押下から切る
    #[test]
    fn tab_gesture_split_points() {
        let btn = |x: f32, pressed: bool| egui::Event::PointerButton {
            pos: egui::pos2(x, 10.0),
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        let key = egui::Event::Text("x".into());
        // x < 100 がタブの題名の上
        let in_tab = |p: egui::Pos2| p.x < 100.0;
        // 押す・離す・(キー)・押す: 2 つ目の押下から
        let ev = vec![btn(10.0, true), btn(10.0, false), key.clone(), btn(20.0, true), btn(20.0, false)];
        assert_eq!(tab_gesture_split(&ev, false, in_tab), Some(2), "離した後の文字から切る");
        // 押して離すだけなら切らない
        assert_eq!(tab_gesture_split(&ev[..2], false, in_tab), None);
        // 押したままの押下 (まだ終わらない) の後は切らない
        assert_eq!(tab_gesture_split(&[btn(10.0, true), key.clone()], false, in_tab), None);
        // 前のフレームから持ち越した押下の解放の後の押下から
        let ev = vec![btn(10.0, false), btn(20.0, true), btn(20.0, false)];
        assert_eq!(tab_gesture_split(&ev, true, in_tab), Some(1));
        assert_eq!(tab_gesture_split(&ev, false, in_tab), None, "持ち越しが無く、列の外の離しは区切りではない");
        // 編集欄 (列の外) のふつうのクリックの繰り返しは切らない
        let ev = vec![btn(300.0, true), btn(300.0, false), btn(300.0, true), btn(300.0, false)];
        assert_eq!(tab_gesture_split(&ev, false, in_tab), None);
        // 編集欄でクリックした後のタブの押下は、まだ終わっていなければ切らない
        let ev = vec![btn(300.0, true), btn(300.0, false), btn(10.0, true)];
        assert_eq!(tab_gesture_split(&ev, false, in_tab), None);
        // 離した後のキー・文字・貼り付けなどは、その手前から (Ctrl+S が選択の前に処理されない)
        let ctrl_s = egui::Event::Key {
            key: Key::S,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::COMMAND,
        };
        let ev = vec![btn(10.0, true), btn(10.0, false), ctrl_s.clone()];
        assert_eq!(tab_gesture_split(&ev, false, in_tab), Some(2));
        assert_eq!(tab_gesture_split(&[btn(10.0, false), ctrl_s.clone()], true, in_tab), Some(1));
        assert_eq!(tab_gesture_split(&[btn(10.0, true), btn(10.0, false), key.clone()], false, in_tab), Some(2));
        assert_eq!(
            tab_gesture_split(&[btn(10.0, true), btn(10.0, false), egui::Event::Paste("p".into())], false, in_tab),
            Some(2)
        );
        // 押している途中 (解放より前) のキー・Esc は切らない
        assert_eq!(tab_gesture_split(&[btn(10.0, true), ctrl_s.clone(), key.clone(), btn(10.0, false)], false, in_tab), None);
        // ポインタの移動・キーを離す通知は切らない
        let mut up = ctrl_s.clone();
        if let egui::Event::Key { pressed, .. } = &mut up {
            *pressed = false;
        }
        let ev = vec![btn(10.0, true), btn(10.0, false), egui::Event::PointerMoved(egui::pos2(5.0, 5.0)), up];
        assert_eq!(tab_gesture_split(&ev, false, in_tab), None);
        // 3 つの操作: 最初の切れ目だけ (続きは次のフレームでまた切る)
        let ev = vec![btn(10.0, true), btn(10.0, false), btn(20.0, true), btn(20.0, false), btn(30.0, true), btn(30.0, false)];
        assert_eq!(tab_gesture_split(&ev, false, in_tab), Some(2));
        assert_eq!(tab_gesture_split(&ev[2..], false, in_tab), Some(2));
    }

    /// 本番のフックで: 1 フレームに並んだ複数のタブの操作は、1 つずつ処理される (残りは持ち越す)。
    /// 編集欄の中の複数のクリックは、持ち越さない
    #[test]
    fn hook_splits_tab_gestures_but_not_editor_clicks() {
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        let n = Modifiers::NONE;
        let pa = tab_center(&shared, w1, ids[0]);
        let pc = tab_center(&shared, w1, ids[2]);
        prod_frame(
            &ctx,
            &shared,
            w1,
            vec![press_with(pa, n), release_with(pa, n), press_with(pc, n), release_with(pc, n), press_with(pa, n), release_with(pa, n)],
            n,
            true,
            &mut t,
        );
        {
            let g = shared.lock().unwrap();
            let (_, rest) = win(&g, w1).ui.deferred_events.as_ref().expect("2 つ目の押下から持ち越す");
            assert_eq!(rest.len(), 4);
            assert!(matches!(rest[0], egui::Event::PointerButton { pressed: true, .. }));
            assert_eq!(win(&g, w1).tabs[win(&g, w1).ui.active], ids[0], "1 つ目だけ処理した");
        }
        // 次のフレームでは 2 つ目だけ処理して、3 つ目をまた持ち越す
        prod_frame(&ctx, &shared, w1, vec![], n, true, &mut t);
        {
            let g = shared.lock().unwrap();
            assert_eq!(win(&g, w1).ui.deferred_events.as_ref().map(|d| d.1.len()), Some(2));
            assert_eq!(win(&g, w1).tabs[win(&g, w1).ui.active], ids[2]);
        }
        prod_frame(&ctx, &shared, w1, vec![], n, true, &mut t);
        {
            let g = shared.lock().unwrap();
            assert!(win(&g, w1).ui.deferred_events.is_none());
            assert_eq!(win(&g, w1).tabs[win(&g, w1).ui.active], ids[0]);
        }
        // 編集欄の中のクリックは区切らない
        let e = egui::pos2(300.0, 300.0);
        prod_frame(&ctx, &shared, w1, vec![press_with(e, n), release_with(e, n), press_with(e, n), release_with(e, n)], n, true, &mut t);
        assert!(win(&shared.lock().unwrap(), w1).ui.deferred_events.is_none(), "編集欄のクリックは持ち越さない");
    }

    /// 名前付きの A・B を、どちらも未保存の変更ありにして A を選んだ状態
    fn two_dirty_named_tabs(t: &Tmp) -> (Mutex<Core>, egui::Context, WindowId, Vec<u64>, f64, Vec<PathBuf>) {
        let (mut core, _sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let pa = t.file("a.txt", b"aaa");
        let pb = t.file("b.txt", b"bbb");
        core_open(&mut core, w1, &pa);
        core_open(&mut core, w1, &pb);
        let ids = win(&core, w1).tabs.clone();
        assert_eq!(ids.len(), 2);
        for (k, tag) in [(0usize, "A2"), (1, "B2")] {
            let d = core.docs.get_mut(&ids[k]).unwrap();
            d.text = tag.to_string();
            d.dirty = true;
        }
        core.window_mut(w1).unwrap().ui.active = 0;
        let shared = Mutex::new(core);
        let mut t0 = 0.0;
        for _ in 0..3 {
            prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t0);
        }
        (shared, ctx, w1, ids, t0, vec![pa, pb])
    }

    /// タブをクリックしてすぐ Ctrl+S: 選んだ (B の) 文書が保存され、A は未保存のまま
    /// (ショートカットは、タブの選択が終わった後の次のフレームで、選んだ文書へ届く)
    #[test]
    fn ctrl_s_right_after_a_tab_click_saves_the_clicked_document() {
        let t = Tmp::new();
        let (shared, ctx, w1, ids, mut tm, paths) = two_dirty_named_tabs(&t);
        let n = Modifiers::NONE;
        let pb = tab_center(&shared, w1, ids[1]);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(pb), press_with(pb, n)], n, true, &mut tm);
        let ctrl_s = egui::Event::Key {
            key: Key::S,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::COMMAND,
        };
        prod_frame(&ctx, &shared, w1, vec![release_with(pb, n), ctrl_s], Modifiers::COMMAND, true, &mut tm);
        for _ in 0..4 {
            prod_frame(&ctx, &shared, w1, vec![], n, true, &mut tm);
        }
        let g = shared.lock().unwrap();
        assert_eq!(win(&g, w1).tabs[win(&g, w1).ui.active], ids[1], "B が選択中");
        assert!(String::from_utf8_lossy(&std::fs::read(&paths[1]).unwrap()).contains("B2"), "B のファイルに保存される");
        assert_eq!(std::fs::read(&paths[0]).unwrap(), b"aaa", "A は保存されない");
        assert!(g.docs[&ids[0]].dirty, "A は未保存のまま");
        assert!(!g.docs[&ids[1]].dirty);
    }

    /// 自動インデントが有効で、タブを切り替えてすぐ Enter を押しても、改行・インデント・後続の文字は
    /// 選んだ文書へ届く (区切りの位置が自動インデントの Enter と同じでも、宛先は切り替え後の文書)
    #[test]
    fn enter_right_after_a_tab_click_with_auto_indent_goes_to_the_clicked_document() {
        let (mut core, _sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        assert!(core.sh.auto_indent);
        core.docs.get_mut(&a).unwrap().text = "  a".to_string();
        core.docs.get_mut(&b).unwrap().text = "  b".to_string();
        core.window_mut(w1).unwrap().ui.active = 0;
        let shared = Mutex::new(core);
        let mut tm = 0.0;
        let n = Modifiers::NONE;
        for _ in 0..3 {
            prod_frame(&ctx, &shared, w1, vec![], n, true, &mut tm);
        }
        set_editor_sel(&ctx, editor_id(a), 3, 3);
        set_editor_sel(&ctx, editor_id(b), 3, 3);
        prod_frame(&ctx, &shared, w1, vec![], n, true, &mut tm);
        assert!(win(&shared.lock().unwrap(), w1).ui.editor_focused, "編集欄にフォーカスがある");
        let pb = tab_center(&shared, w1, b);
        let enter = egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        prod_frame(
            &ctx,
            &shared,
            w1,
            vec![reorder_ptr(pb), press_with(pb, n), release_with(pb, n), enter, egui::Event::Text("x".into())],
            n,
            true,
            &mut tm,
        );
        assert!(matches!(&win(&shared.lock().unwrap(), w1).ui.deferred_events, Some((None, _))), "宛先なしで持ち越す");
        for _ in 0..4 {
            prod_frame(&ctx, &shared, w1, vec![], n, true, &mut tm);
        }
        let g = shared.lock().unwrap();
        assert_eq!(win(&g, w1).tabs[win(&g, w1).ui.active], b, "B が選択中");
        assert_eq!(g.docs[&b].text, "  b
  x", "B に改行・インデント・文字が一度ずつ入る");
        assert_eq!(g.docs[&a].text, "  a", "A は変わらない");
    }

    /// 変換中にタブを切り替えたら、その変換は確定したものとして終える。切り替え前の変換に属する遅れた
    /// IME の通知 (空の Preedit・Disabled) は、切り替え先の文書の本文・選択を変えない。
    /// 切り替え先で新しく始めた変換は、その文書へ入る
    #[test]
    fn late_ime_end_after_tab_switch_does_not_touch_the_new_document() {
        let (mut core, _sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        core.docs.get_mut(&b).unwrap().text = "bbbbb".to_string();
        core.window_mut(w1).unwrap().ui.active = 0;
        let shared = Mutex::new(core);
        let mut tm = 0.0;
        let n = Modifiers::NONE;
        for _ in 0..3 {
            prod_frame(&ctx, &shared, w1, vec![], n, true, &mut tm);
        }
        assert_eq!(active_doc(&shared, w1), a, "A から始める");
        let ime = |e: egui::ImeEvent| egui::Event::Ime(e);
        // A で変換を始める
        prod_frame(&ctx, &shared, w1, vec![ime(egui::ImeEvent::Enabled), ime(egui::ImeEvent::Preedit("あ".into()))], n, true, &mut tm);
        assert!(win(&shared.lock().unwrap(), w1).ui.ime_guard.composing);
        // 変換中に B のタブをクリックして切り替える
        let pb = tab_center(&shared, w1, b);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(pb), press_with(pb, n), release_with(pb, n)], n, true, &mut tm);
        for _ in 0..3 {
            prod_frame(&ctx, &shared, w1, vec![], n, true, &mut tm);
        }
        assert_eq!(active_doc(&shared, w1), b, "B に切り替わった");
        set_editor_sel(&ctx, editor_id(b), 1, 3);
        prod_frame(&ctx, &shared, w1, vec![], n, true, &mut tm);
        let before = shared.lock().unwrap().docs[&b].text.clone();
        // 遅れた変換の終了の通知
        prod_frame(
            &ctx,
            &shared,
            w1,
            vec![ime(egui::ImeEvent::Preedit(String::new())), ime(egui::ImeEvent::Disabled)],
            n,
            true,
            &mut tm,
        );
        prod_frame(&ctx, &shared, w1, vec![], n, true, &mut tm);
        let g = shared.lock().unwrap();
        assert_eq!(g.docs[&b].text, before, "B の本文は変わらない");
        let r = TextEditState::load(&ctx, editor_id(b)).and_then(|s| s.cursor.char_range()).map(|r| r.sorted().map(|c| c.index));
        assert_eq!(r, Some([1, 3]), "B の選択範囲は変わらない");
        drop(g);
        // B で新しく始めた変換は、B へ入る
        prod_frame(
            &ctx,
            &shared,
            w1,
            vec![ime(egui::ImeEvent::Enabled), ime(egui::ImeEvent::Preedit("い".into())), ime(egui::ImeEvent::Disabled), ime(egui::ImeEvent::Commit("い".into()))],
            n,
            true,
            &mut tm,
        );
        prod_frame(&ctx, &shared, w1, vec![], n, true, &mut tm);
        assert!(shared.lock().unwrap().docs[&b].text.contains('い'), "新しい変換は B に入る");
    }

    /// タブの解放と同じ入力に届いた IME の通知は、切り替え後の文書の状態で整える
    /// (入力の区切りの後に `ImeGuard` を通す)。
    /// (1) A で変換中に「B のタブの解放 → Disabled」: A の終わりの通知が B の本文・選択を変えない
    /// (2) A は未変換で「B のタブの解放 → Enabled → Preedit」: B の変換として扱い、後の Commit が B に入る
    fn ime_with_tab_release(case: u8) {
        let (mut core, _sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        core.docs.get_mut(&b).unwrap().text = "bbbbb".to_string();
        core.window_mut(w1).unwrap().ui.active = 0;
        let shared = Mutex::new(core);
        let mut tm = 0.0;
        let n = Modifiers::NONE;
        for _ in 0..3 {
            prod_frame(&ctx, &shared, w1, vec![], n, true, &mut tm);
        }
        assert_eq!(active_doc(&shared, w1), a, "A から始める");
        let ime = |e: egui::ImeEvent| egui::Event::Ime(e);
        set_editor_sel(&ctx, editor_id(b), 1, 3);
        if case == 1 {
            prod_frame(&ctx, &shared, w1, vec![ime(egui::ImeEvent::Enabled), ime(egui::ImeEvent::Preedit("あ".into()))], n, true, &mut tm);
        }
        let pb = tab_center(&shared, w1, b);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(pb), press_with(pb, n)], n, true, &mut tm);
        let late = if case == 1 {
            vec![release_with(pb, n), ime(egui::ImeEvent::Disabled)]
        } else {
            vec![release_with(pb, n), ime(egui::ImeEvent::Enabled), ime(egui::ImeEvent::Preedit("かん".into()))]
        };
        prod_frame(&ctx, &shared, w1, late, n, true, &mut tm);
        for _ in 0..3 {
            prod_frame(&ctx, &shared, w1, vec![], n, true, &mut tm);
        }
        assert_eq!(active_doc(&shared, w1), b, "B に切り替わった");
        if case == 1 {
            let g = shared.lock().unwrap();
            assert_eq!(g.docs[&b].text, "bbbbb", "B の本文は変わらない");
            let r = TextEditState::load(&ctx, editor_id(b)).and_then(|s| s.cursor.char_range()).map(|r| r.sorted().map(|c| c.index));
            assert_eq!(r, Some([1, 3]), "B の選択範囲は変わらない");
        } else {
            prod_frame(
                &ctx,
                &shared,
                w1,
                vec![ime(egui::ImeEvent::Disabled), ime(egui::ImeEvent::Commit("漢".into()))],
                n,
                true,
                &mut tm,
            );
            prod_frame(&ctx, &shared, w1, vec![], n, true, &mut tm);
            assert!(shared.lock().unwrap().docs[&b].text.contains('漢'), "B の変換の確定が B に入る");
        }
    }

    #[test]
    fn late_ime_end_in_the_same_input_as_the_tab_release_keeps_the_new_document() {
        ime_with_tab_release(1);
    }

    #[test]
    fn ime_start_in_the_same_input_as_the_tab_release_belongs_to_the_new_document() {
        ime_with_tab_release(2);
    }

    /// 確定に使った Enter (同じ入力で Commit の直後に届く) は、再描画が遅れても改行にならない。
    /// 自動インデントの区切りで持ち越した Enter も、届いたときの時刻で整理される (`dt` 秒後に再生)
    fn commit_enter_after_delay(dt: f64) {
        let (mut core, _sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let a = win(&core, w1).tabs[0];
        core.docs.get_mut(&a).unwrap().text = "  a".to_string();
        assert!(core.sh.auto_indent);
        let shared = Mutex::new(core);
        let mut tm = 0.0;
        let n = Modifiers::NONE;
        for _ in 0..3 {
            prod_frame(&ctx, &shared, w1, vec![], n, true, &mut tm);
        }
        set_editor_sel(&ctx, editor_id(a), 3, 3);
        prod_frame(&ctx, &shared, w1, vec![], n, true, &mut tm);
        let ime = |e: egui::ImeEvent| egui::Event::Ime(e);
        prod_frame(&ctx, &shared, w1, vec![ime(egui::ImeEvent::Enabled), ime(egui::ImeEvent::Preedit("かん".into()))], n, true, &mut tm);
        prod_frame(&ctx, &shared, w1, vec![ime(egui::ImeEvent::Disabled)], n, true, &mut tm);
        let enter = egui::Event::Key { key: Key::Enter, physical_key: None, pressed: true, repeat: false, modifiers: n };
        prod_frame(&ctx, &shared, w1, vec![ime(egui::ImeEvent::Commit("漢".into())), enter], n, true, &mut tm);
        // 保留された Enter を、遅れて再生する (`prod_frame` は 1 フレーム 50 ms 進めるので、差を引く)
        tm += dt - 0.05;
        prod_frame(&ctx, &shared, w1, vec![], n, true, &mut tm);
        for _ in 0..3 {
            prod_frame(&ctx, &shared, w1, vec![], n, true, &mut tm);
        }
        let g = shared.lock().unwrap();
        assert!(g.docs[&a].text.contains('漢'), "確定した文字が入る: {:?}", g.docs[&a].text);
        assert!(!g.docs[&a].text.contains('\n'), "確定の Enter は改行にならない ({dt} 秒後): {:?}", g.docs[&a].text);
    }

    #[test]
    fn commit_enter_does_not_insert_newline_when_replayed_after_16ms() {
        commit_enter_after_delay(0.016);
    }

    #[test]
    fn commit_enter_does_not_insert_newline_when_replayed_after_60ms() {
        commit_enter_after_delay(0.060);
    }

    /// 文書を切り替えるショートカット (Ctrl+Tab) と同じ入力で始めた変換は、切り替え後の文書の変換になる
    /// (整理は区切りの後。切り替え前の文書の変換として記録しない)。後の Commit は切り替え後の文書へ入る
    #[test]
    fn ime_start_in_the_same_input_as_ctrl_tab_belongs_to_the_new_document() {
        let (mut core, _sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        core.window_mut(w1).unwrap().ui.active = 0;
        let shared = Mutex::new(core);
        let mut tm = 0.0;
        let n = Modifiers::NONE;
        for _ in 0..3 {
            prod_frame(&ctx, &shared, w1, vec![], n, true, &mut tm);
        }
        assert_eq!(active_doc(&shared, w1), a);
        let ime = |e: egui::ImeEvent| egui::Event::Ime(e);
        let mods = Modifiers { ctrl: true, command: true, ..Modifiers::NONE };
        let ctrl_tab = egui::Event::Key { key: Key::Tab, physical_key: None, pressed: true, repeat: false, modifiers: mods };
        prod_frame(
            &ctx,
            &shared,
            w1,
            vec![ctrl_tab, ime(egui::ImeEvent::Enabled), ime(egui::ImeEvent::Preedit("かん".into()))],
            mods,
            true,
            &mut tm,
        );
        for _ in 0..3 {
            prod_frame(&ctx, &shared, w1, vec![], n, true, &mut tm);
        }
        assert_eq!(active_doc(&shared, w1), b, "B に切り替わった");
        prod_frame(
            &ctx,
            &shared,
            w1,
            vec![ime(egui::ImeEvent::Disabled), ime(egui::ImeEvent::Commit("漢".into()))],
            n,
            true,
            &mut tm,
        );
        prod_frame(&ctx, &shared, w1, vec![], n, true, &mut tm);
        assert!(shared.lock().unwrap().docs[&b].text.contains('漢'), "B の変換の確定が B に入る");
    }

    /// 持ち越しの連結: 整理済みの先頭 + 未整理の末尾 + 次のフレームの新着の入力が、順序どおりに
    /// (未整理の分だけを一度整理して) 処理される。実際のフックを通す
    #[test]
    fn deferred_filtered_head_raw_tail_and_new_input_keep_their_order() {
        let (mut core, _sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let a = win(&core, w1).tabs[0];
        core.docs.get_mut(&a).unwrap().text = String::new();
        let shared = Mutex::new(core);
        let mut tm = 0.0;
        let n = Modifiers::NONE;
        for _ in 0..3 {
            prod_frame(&ctx, &shared, w1, vec![], n, true, &mut tm);
        }
        {
            let mut g = shared.lock().unwrap();
            let ui = &mut g.window_mut(w1).unwrap().ui;
            ui.deferred_events = Some((None, vec![egui::Event::Text("p".into()), egui::Event::Ime(egui::ImeEvent::Preedit("あ".into()))]));
            ui.deferred_raw = 1;
        }
        prod_frame(
            &ctx,
            &shared,
            w1,
            vec![egui::Event::Ime(egui::ImeEvent::Commit("漢".into())), egui::Event::Text("q".into())],
            n,
            true,
            &mut tm,
        );
        prod_frame(&ctx, &shared, w1, vec![], n, true, &mut tm);
        let g = shared.lock().unwrap();
        assert_eq!(g.docs[&a].text, "p漢q", "先頭 (整理済み) → 末尾 (未整理) → 新着の順");
        assert!(!win(&g, w1).ui.ime_guard.composing);
        assert_eq!(win(&g, w1).ui.deferred_raw, 0);
    }

    /// 整理済みの持ち越し (`deferred_raw` が 0) は二度整理しない。タブの区切りで持ち越した未整理の分
    /// (`deferred_raw`) だけを、次のフレームで整理する (安全網が戻す入力も、整理済みとして扱う)
    #[test]
    fn deferred_input_is_filtered_only_when_it_is_raw() {
        let (core, _sys, ctx) = core_with_sys();
        let mut core = core;
        let w1 = core.add_window();
        let shared = Mutex::new(core);
        let mut tm = 0.0;
        let n = Modifiers::NONE;
        for _ in 0..3 {
            prod_frame(&ctx, &shared, w1, vec![], n, true, &mut tm);
        }
        let pre = || egui::Event::Ime(egui::ImeEvent::Preedit("あ".into()));
        // 整理済みとして持ち越した入力は、通さない (変換中の状態にならない)
        {
            let mut g = shared.lock().unwrap();
            let ui = &mut g.window_mut(w1).unwrap().ui;
            ui.deferred_events = Some((None, vec![pre()]));
            ui.deferred_raw = 0;
        }
        prod_frame(&ctx, &shared, w1, vec![], n, true, &mut tm);
        assert!(!win(&shared.lock().unwrap(), w1).ui.ime_guard.composing, "整理済みは二度通さない");
        // 未整理の分は、一度通す
        {
            let mut g = shared.lock().unwrap();
            let ui = &mut g.window_mut(w1).unwrap().ui;
            ui.deferred_events = Some((None, vec![pre()]));
            ui.deferred_raw = 1;
        }
        prod_frame(&ctx, &shared, w1, vec![], n, true, &mut tm);
        assert!(win(&shared.lock().unwrap(), w1).ui.ime_guard.composing, "未整理の分は通す");
        assert_eq!(win(&shared.lock().unwrap(), w1).ui.deferred_raw, 0);
    }

    /// タブをクリックした直後に打った文字は、選んだ文書へ入る
    #[test]
    fn text_right_after_a_tab_click_goes_to_the_clicked_document() {
        let t = Tmp::new();
        let (shared, ctx, w1, ids, mut tm, _paths) = two_dirty_named_tabs(&t);
        let n = Modifiers::NONE;
        let pb = tab_center(&shared, w1, ids[1]);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(pb), press_with(pb, n)], n, true, &mut tm);
        prod_frame(&ctx, &shared, w1, vec![release_with(pb, n), egui::Event::Text("z".into())], n, true, &mut tm);
        for _ in 0..4 {
            prod_frame(&ctx, &shared, w1, vec![], n, true, &mut tm);
        }
        let g = shared.lock().unwrap();
        assert_eq!(win(&g, w1).tabs[win(&g, w1).ui.active], ids[1]);
        assert!(g.docs[&ids[1]].text.contains('z'), "B に入る: {:?}", g.docs[&ids[1]].text);
        assert_eq!(g.docs[&ids[0]].text, "A2", "A には入らない");
    }

    /// 並べ替え → Shift+クリック → 範囲内のタブのドラッグを同じ入力に並べても、1 つずつ処理されて、
    /// Shift+クリックは確定後の並びで範囲を選び、続くドラッグは複数選択のタブとして動く (並びは保たれる)
    #[test]
    fn shift_click_then_drag_of_a_selected_tab_in_one_input() {
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        shared.lock().unwrap().window_mut(w1).unwrap().ui.tab_sel.clear();
        let n = Modifiers::NONE;
        let sh = Modifiers::SHIFT;
        let pa = tab_center(&shared, w1, ids[0]);
        let pb = tab_center(&shared, w1, ids[1]);
        let pc = tab_center(&shared, w1, ids[2]);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(pb), press_with(pb, n)], n, true, &mut t);
        let q = egui::pos2(pc.x + 30.0, pc.y);
        let head = egui::pos2(pa.x - 10.0, pa.y);
        // 並べ替えの後 (A・C・B) の C の位置 (B が元いた位置) を押す
        prod_frame(
            &ctx,
            &shared,
            w1,
            vec![
                reorder_ptr(q),
                release_with(q, n),
                reorder_ptr(pa),
                press_with(pa, sh),
                release_with(pa, sh),
                reorder_ptr(pb),
                press_with(pb, n),
                reorder_ptr(head),
                release_with(head, n),
            ],
            n,
            true,
            &mut t,
        );
        for _ in 0..4 {
            prod_frame(&ctx, &shared, w1, vec![], n, true, &mut t);
        }
        let g = shared.lock().unwrap();
        assert_eq!(tabs_of(&g, w1), vec![ids[0], ids[2], ids[1]], "選択した 3 枚がまとめて動くので並びは変わらない");
        assert_eq!(win(&g, w1).tabs[win(&g, w1).ui.active], ids[2], "最後につかんだ C が選択中");
        assert_eq!(win(&g, w1).ui.tab_sel.len(), 3, "範囲の複数選択は保たれる");
    }

    /// 先のドロップで位置が変わったタブの 2 回目のドラッグは、いまの位置からつかむ:
    /// 「B を C の右へ放す → (A・C・B の) C を先頭へドラッグ」で、C・A・B になる
    #[test]
    fn second_drag_grabs_the_tab_at_its_new_position() {
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        shared.lock().unwrap().window_mut(w1).unwrap().ui.tab_sel.clear();
        let n = Modifiers::NONE;
        let pa = tab_center(&shared, w1, ids[0]);
        let pb = tab_center(&shared, w1, ids[1]);
        let pc = tab_center(&shared, w1, ids[2]);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(pb), press_with(pb, n)], n, true, &mut t);
        let q = egui::pos2(pc.x + 30.0, pc.y);
        // 並べ替えの後、C は B がいた位置 (pb) にいる
        let head = egui::pos2(pa.x - 10.0, pa.y);
        prod_frame(
            &ctx,
            &shared,
            w1,
            vec![reorder_ptr(q), release_with(q, n), reorder_ptr(pb), press_with(pb, n), reorder_ptr(head), release_with(head, n)],
            n,
            true,
            &mut t,
        );
        for _ in 0..3 {
            prod_frame(&ctx, &shared, w1, vec![], n, true, &mut t);
        }
        let g = shared.lock().unwrap();
        assert_eq!(tabs_of(&g, w1), vec![ids[2], ids[0], ids[1]], "C が先頭へ動く");
        assert_eq!(win(&g, w1).tabs[win(&g, w1).ui.active], ids[2]);
    }

    /// `auto_indent_split` の切り方: Enter が先頭ならその次から、後ろにあれば Enter から
    #[test]
    fn auto_indent_split_points() {
        let s = ctrl_key(Key::S);
        let txt = || egui::Event::Text("x".into());
        assert_eq!(auto_indent_split(&[enter_ev()], false), None);
        assert_eq!(auto_indent_split(&[enter_ev(), s.clone()], false), Some(1));
        assert_eq!(auto_indent_split(&[txt(), enter_ev(), s.clone()], false), Some(1));
        assert_eq!(auto_indent_split(&[txt(), s], false), None);
    }

    /// Ctrl+Tab → Enter → 文字 が同じフレームに届いても、Ctrl+Tab より後の入力は、切り替わった後の
    /// タブへ (そのタブのインデントで) 入る。切り替え前のタブは変わらない
    #[test]
    fn ctrl_tab_enter_text_in_one_frame_goes_to_the_new_tab() {
        let t = Tmp::new();
        let (ctx, mut app, mut clock, _p) = indented_app(&t, "a.txt");
        let b = t.file("b.txt", b"    b");
        open(&mut app, &b);
        app.active = 0;
        app.focus_editor = true;
        for _ in 0..3 {
            frame_hooked(&ctx, &mut app, &mut clock, vec![]);
        }
        let (a_id, b_id) = (app[0].id, app[1].id);
        set_editor_sel(&ctx, editor_id(a_id), 3, 3);
        set_editor_sel(&ctx, editor_id(b_id), 5, 5);
        frame_hooked(&ctx, &mut app, &mut clock, vec![]);
        frame_hooked(
            &ctx,
            &mut app,
            &mut clock,
            vec![ctrl_key(Key::Tab), enter_ev(), egui::Event::Text("x".into())],
        );
        for _ in 0..6 {
            frame_hooked(&ctx, &mut app, &mut clock, vec![]);
        }
        assert_eq!(app[0].text, "  a", "切り替え前のタブは変わらない");
        assert_eq!(app.active, 1);
        assert_eq!(app[1].text, "    b
    x", "新しいタブのインデントで改行され、文字が入る");
    }

    /// 行き先を変えるショートカット (Ctrl+Tab など) は、持ち越しの切れ目: それ以降をすべて持ち越し、
    /// 持ち越した入力は宛先を持たない。ショートカットが先頭なら、それだけを処理する
    #[test]
    fn target_changing_shortcut_is_a_split_point() {
        let tab = ctrl_key(Key::Tab);
        let w = ctrl_key(Key::W);
        let s = ctrl_key(Key::S);
        let txt = || egui::Event::Text("x".into());
        assert_eq!(input_split(&[tab.clone(), enter_ev(), txt()], false, false), Some((1, false)));
        assert_eq!(input_split(&[txt(), tab.clone(), enter_ev()], false, false), Some((1, false)));
        assert_eq!(input_split(&[txt(), w, txt()], false, false), Some((1, false)));
        assert_eq!(input_split(&[tab.clone()], false, false), None);
        // Enter が先にあれば、従来どおり Enter の側で切る (宛先あり)
        assert_eq!(input_split(&[enter_ev(), tab.clone(), txt()], false, false), Some((1, true)));
        assert_eq!(input_split(&[txt(), enter_ev(), tab], false, false), Some((1, true)));
        // Ctrl+S は行き先を変えない
        assert_eq!(input_split(&[txt(), s], false, false), None);
    }

    /// 読み込みの間に同じタブへ入力を続けていたら、読み込みが終わっても新しいタブを
    /// 選択しない (以降の入力が新しいタブへ入らない)。背景で開く
    #[test]
    fn load_completion_does_not_steal_typing_focus() {
        let t = Tmp::new();
        let a = t.file("a.txt", b"abc");
        let b = t.file("b.txt", b"bbb");
        let mut app = app();
        open(&mut app, &a);
        let a_id = app[0].id;
        app.open_path(b);
        // 読み込みの間に、同じタブへ打ち続ける
        edit(&mut app, 0, |s| s.push('x'));
        wait_loads(&mut app);
        assert_eq!(app.n_tabs(), 2, "B は開く");
        assert_eq!(app[app.active].id, a_id, "選択は A のまま");
        assert!(app.status.contains("「b.txt」を開きました"), "{}", app.status);
        // 打っていなければ、従来どおり新しいタブを選択する
        let c = t.file("c.txt", b"ccc");
        open(&mut app, &c);
        assert_eq!(app[app.active].title(), "c.txt");
    }

    fn enter_ev() -> egui::Event {
        egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }

    /// `Ctl::raw_input_hook` (持ち越した入力の戻しを含む) を通して 1 フレーム進める
    fn frame_hooked(
        ctx: &egui::Context,
        app: &mut TestApp,
        t: &mut f64,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        *t += 0.05;
        let mut raw = egui::RawInput {
            time: Some(*t),
            events,
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        app.hook(ctx, &mut raw);
        ctx.run(raw, |ctx| app.update_ui(ctx, 0))
    }

    /// 編集や貼り付けで文書が大きくなったら、Undo 履歴の件数の段階を下げる。
    /// 貼り付け直前までの最近の履歴は残り、貼り付けは Ctrl+Z で戻せる
    #[test]
    fn growing_document_shrinks_undo_limit_and_keeps_recent_history() {
        // テストでは予算を小さくして、小さな文書で件数が絞られる状況を作る
        TEST_UNDO_BUDGET.with(|b| b.set(Some(4500)));
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        let id = editor_id(app[0].id);
        let mut t = 0.0;
        for _ in 0..3 {
            frame(&ctx, &mut app, &mut t, vec![], false);
        }
        let settle = |ctx: &egui::Context, app: &mut TestApp, t: &mut f64| {
            for _ in 0..25 {
                frame(ctx, app, t, vec![], false);
            }
        };
        frame(&ctx, &mut app, &mut t, vec![egui::Event::Text("ab".into())], false);
        settle(&ctx, &mut app, &mut t);
        frame(&ctx, &mut app, &mut t, vec![egui::Event::Text(" more".into())], false);
        settle(&ctx, &mut app, &mut t);
        assert_eq!(app[0].text, "ab more");
        assert_eq!(recorded_undo_limit(&ctx, id), 100, "小さな文書は既定の件数");
        // 大きな文章を貼り付ける
        let big = "x".repeat(1000);
        frame(&ctx, &mut app, &mut t, vec![egui::Event::Paste(big.clone())], false);
        assert_eq!(app[0].text, format!("ab more{big}"));
        let want = undo_limit(app[0].text.len());
        assert!(want < 100);
        assert_eq!(recorded_undo_limit(&ctx, id), want, "段階が下がった");
        // 履歴の件数は新しい上限以内。貼り付けは 1 回の Ctrl+Z で戻り、その前の状態も残っている
        let z = || egui::Event::Key {
            key: Key::Z,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::COMMAND,
        };
        frame(&ctx, &mut app, &mut t, vec![z()], false);
        assert_eq!(app[0].text, "ab more", "貼り付けが取り消される");
        frame(&ctx, &mut app, &mut t, vec![z()], false);
        assert_eq!(app[0].text, "ab", "その前の履歴も残っている");
        // 履歴の長さは新しい上限を超えない (これ以上遡ると上限で打ち切られる)
        let mut steps = 2;
        loop {
            let before = app[0].text.clone();
            frame(&ctx, &mut app, &mut t, vec![z()], false);
            if app[0].text == before {
                break;
            }
            steps += 1;
            assert!(steps <= want, "{steps} > {want}");
        }
        TEST_UNDO_BUDGET.with(|b| b.set(None));
    }

    /// 履歴を作り直す関数そのもの: 古い状態を新しい上限の件数だけ残す
    #[test]
    fn shrink_undo_history_keeps_newest_states() {
        let ctx = egui::Context::default();
        let id = editor_id(31);
        let mut state = TextEditState::default();
        let mut u = bounded_undoer(100);
        for i in 0..10 {
            u.add_undo(&(CCursorRange::one(CCursor::new(0)), format!("state {i}")));
        }
        state.set_undoer(u);
        state.store(&ctx, id);
        shrink_undo_history(&ctx, id, "current text", 4);
        assert_eq!(recorded_undo_limit(&ctx, id), 4);
        let mut u = TextEditState::load(&ctx, id).unwrap().undoer();
        let mut cur = (CCursorRange::one(CCursor::new(0)), "current text".to_string());
        let mut seen = Vec::new();
        while let Some(prev) = u.undo(&cur).cloned() {
            seen.push(prev.1.clone());
            cur = prev;
            assert!(seen.len() < 10);
        }
        assert_eq!(seen, ["state 9", "state 8", "state 7"], "最近の 3 件 + 現在の状態");
    }

    /// 「置換」は、選択範囲の文字列そのものが検索語に一致するなら、その選択範囲を置換する。
    /// 一致の件数 (一覧の上限) には左右されない
    #[test]
    fn replace_one_semantics_do_not_depend_on_match_count() {
        for n in [6usize, search::MAX_STORED_MATCHES * 2 + 10] {
            let ctx = egui::Context::default();
            let mut app = TestApp::blank(ctx.clone());
            // "aa" は重なって現れる ("aaa" の (1,3) は一覧の (0,2) とは別だが、選択範囲そのものが一致)
            app[0].text = "a".repeat(n);
            app[0].edited();
            app.find.query = "AA".into();
            app.find.replacement = "Z".into();
            app.find.case_sensitive = false; // 大文字小文字は区別しない
            let id = editor_id(app[0].id);
            set_editor_sel(&ctx, id, 1, 3);
            app.run(&ctx, Action::ReplaceOne);
            assert!(app[0].text.starts_with("aZ"), "n = {n}: {}", &app[0].text[..4]);
            assert_eq!(app[0].text.matches('Z').count(), 1);
            assert_eq!(app[0].text.len(), n - 1);
            // 選択が検索語と一致しないときは、置換せずに次の一致へ移動する
            let before = app[0].text.clone();
            set_editor_sel(&ctx, id, 0, 1);
            app.run(&ctx, Action::ReplaceOne);
            assert_eq!(app[0].text, before, "n = {n}: 置換されない");
            assert_eq!(editor_sel(&ctx, id), Some((2, 4)), "n = {n}: 次の一致へ移動");
            // 大文字小文字を区別するときは、一致しない
            app.find.case_sensitive = true;
            set_editor_sel(&ctx, id, 2, 4);
            app.run(&ctx, Action::ReplaceOne);
            assert_eq!(app[0].text, before, "n = {n}: 区別すれば一致しない");
        }
    }
    // ---- 複数のウィンドウ ----

    /// ウィンドウ `wid` の viewport で 1 フレーム進める (閉じる要求を付けられる)
    fn window_frame(
        ctx: &egui::Context,
        core: &mut Core,
        wid: WindowId,
        t: &mut f64,
        close: bool,
    ) -> egui::FullOutput {
        *t += 0.05;
        let vid = window_viewport_id(wid);
        let mut raw = egui::RawInput {
            viewport_id: vid,
            time: Some(*t),
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        };
        raw.viewports.clear();
        let mut info = egui::ViewportInfo::default();
        if close {
            info.events.push(egui::ViewportEvent::Close);
        }
        raw.viewports.insert(vid, info);
        ctx.run(raw, |ctx| {
            core.with_window(wid, |c| {
                c.update_ui(ctx, 0);
                c.end_frame(ctx);
            });
        })
    }

    fn core_open(core: &mut Core, wid: WindowId, p: &Path) {
        let ctx = core.sh.ctx.clone();
        core.with_window(wid, |c| c.open_path(p.to_path_buf()));
        for _ in 0..1000 {
            core.with_window(wid, |c| c.poll_loads(&ctx));
            if core.sh.loads.is_empty() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("読み込みが終わらない");
    }

    fn win(core: &Core, wid: WindowId) -> &WindowState {
        core.windows.iter().find(|w| w.ui.id == wid).unwrap()
    }

    /// 2 つのウィンドウは、タブの列・選択・検索バー・確認の画面を別々に持つ。
    /// 文書は共有の表にあり、どれかのウィンドウのタブに属する
    #[test]
    fn two_windows_keep_independent_state() {
        let t = Tmp::new();
        let a = t.file("a.txt", b"aaa");
        let b = t.file("b.txt", b"bbb");
        let ctx = egui::Context::default();
        let mut core = Core::new(ctx.clone());
        let w1 = core.add_window();
        let w2 = core.add_window();
        assert_ne!(window_viewport_id(w1), window_viewport_id(w2));
        assert_eq!(core.window_of_viewport(window_viewport_id(w2)), Some(w2));
        // 各ウィンドウは空のタブを 1 つ持つ。それぞれのウィンドウで別のファイルを開く
        core_open(&mut core, w1, &a);
        core_open(&mut core, w2, &b);
        assert_eq!(win(&core, w1).tabs.len(), 1);
        assert_eq!(win(&core, w2).tabs.len(), 1);
        assert_eq!(core.docs.len(), 2, "文書は共有の表に 1 つずつ");
        assert_eq!(core.docs[&win(&core, w1).tabs[0]].text, "aaa");
        assert_eq!(core.docs[&win(&core, w2).tabs[0]].text, "bbb");
        // ウィンドウ 2 にだけタブを足して、検索バーを開く
        core.with_window(w2, |c| {
            c.new_doc();
            c.run(&ctx, Action::OpenFind(true));
            c.w.find.query = "bb".into();
        });
        assert_eq!(win(&core, w1).tabs.len(), 1, "ウィンドウ 1 のタブは増えない");
        assert_eq!(win(&core, w2).tabs.len(), 2);
        assert_eq!(win(&core, w1).ui.active, 0);
        assert_eq!(win(&core, w2).ui.active, 1);
        assert!(!win(&core, w1).ui.find.open);
        assert!(win(&core, w2).ui.find.open && win(&core, w2).ui.find.show_replace);
        assert!(win(&core, w1).ui.find.query.is_empty());
        // 確認の画面もウィンドウごと
        core.with_window(w1, |c| c.push_modal(Modal::Info("w1".into())));
        assert!(win(&core, w2).ui.modals.is_empty());
        core.with_window(w1, |c| c.pop_modal());
        // 各ウィンドウのフレームを、それぞれの viewport で描ける
        let mut clock = 0.0;
        for _ in 0..3 {
            window_frame(&ctx, &mut core, w1, &mut clock, false);
            window_frame(&ctx, &mut core, w2, &mut clock, false);
        }
        assert_eq!(win(&core, w1).ui.active, 0);
        assert_eq!(win(&core, w2).ui.active, 1);
        // ウィンドウ 1 でウィンドウ 2 のファイルを開こうとしても、タブは増えず、
        // ウィンドウ 2 を選択するようホストに頼む (他のウィンドウの状態は触れない)
        core.with_window(w2, |c| c.w.active = 1);
        core.with_window(w1, |c| c.open_path(b.clone()));
        assert_eq!(win(&core, w1).tabs.len(), 1);
        assert_eq!(core.sh.activate_requests.len(), 1);
        assert_eq!(win(&core, w2).ui.active, 1, "頼んだだけで、まだ動かない");
        core.serve_activate_requests(&ctx);
        assert!(core.sh.activate_requests.is_empty());
        assert_eq!(win(&core, w2).ui.active, 0, "ウィンドウ 2 の b.txt のタブが選択される");
        // 読み込みは、頼んだウィンドウに入る
        let c = t.file("c.txt", b"ccc");
        core_open(&mut core, w1, &c);
        assert_eq!(win(&core, w1).tabs.len(), 2);
        assert_eq!(win(&core, w2).tabs.len(), 2);
        assert_eq!(core.docs.len(), 4);
    }

    /// 未保存のタブがあるウィンドウを閉じると、そのウィンドウで確認する (他のウィンドウは
    /// 影響を受けない)。確認に答えるとそのウィンドウだけが閉じ、文書も取り除かれる。
    /// 最後のウィンドウが閉じると、ウィンドウが 1 つも無くなる (ホストはアプリを終える)
    #[test]
    fn closing_window_with_unsaved_tab_asks_in_that_window() {
        let ctx = egui::Context::default();
        let mut core = Core::new(ctx.clone());
        let w1 = core.add_window();
        let w2 = core.add_window();
        let mut clock = 0.0;
        for _ in 0..2 {
            window_frame(&ctx, &mut core, w1, &mut clock, false);
            window_frame(&ctx, &mut core, w2, &mut clock, false);
        }
        // ウィンドウ 2 のタブを編集する
        core.with_window(w2, |c| {
            c.docs[0].text.push_str("edit");
            c.docs[0].edited();
            c.docs[0].update_dirty();
        });
        let out = window_frame(&ctx, &mut core, w2, &mut clock, true);
        let vid2 = window_viewport_id(w2);
        assert!(
            out.viewport_output[&vid2]
                .commands
                .iter()
                .any(|c| matches!(c, ViewportCommand::CancelClose)),
            "閉じるのを取り消す"
        );
        assert!(matches!(win(&core, w2).ui.modals.front(), Some(Modal::ConfirmExit)));
        assert!(win(&core, w1).ui.modals.is_empty(), "ウィンドウ 1 には出ない");
        assert!(!win(&core, w2).ui.closing);
        // ウィンドウ 1 (未保存なし) は、閉じる要求でそのまま閉じる
        window_frame(&ctx, &mut core, w1, &mut clock, true);
        assert!(win(&core, w1).ui.closing);
        assert!(win(&core, w1).ui.modals.is_empty());
        core.reap_closed(&ctx);
        assert_eq!(core.windows.len(), 1);
        assert_eq!(core.docs.len(), 1, "閉じたウィンドウの文書は取り除かれる");
        // ウィンドウ 2 は「保存せずに終了」で閉じ、ウィンドウが無くなる
        core.with_window(w2, |c| c.run(&ctx, Action::ExitNow));
        assert!(win(&core, w2).ui.closing);
        core.reap_closed(&ctx);
        assert!(core.windows.is_empty());
        assert!(core.docs.is_empty(), "どのウィンドウにも属さない文書は残らない");
    }

    // ---- ウィンドウの間のタブの移動・ドラッグ・終了 ----

    use crate::tabdrag::fake::{FakeSys, Op};

    /// 偽の `Sys` を持つ `Core` (ウィンドウはまだ無い)
    fn core_with_sys() -> (Core, FakeSys, egui::Context) {
        let ctx = egui::Context::default();
        let mut core = Core::new(ctx.clone());
        let sys = FakeSys::default();
        core.sh.sys = Box::new(sys.clone());
        (core, sys, ctx)
    }

    fn tabs_of(core: &Core, wid: WindowId) -> Vec<u64> {
        win(core, wid).tabs.clone()
    }

    /// ウィンドウ `wid` に空のタブを足して、その文書の id を返す
    fn add_tab(core: &mut Core, wid: WindowId) -> u64 {
        core.with_window(wid, |c| {
            c.new_doc();
            c.docs[c.docs.len() - 1].id
        })
        .unwrap()
    }

    /// ウィンドウ `wid` が (画面の左上 (x, y) に、DPI 100% で) 描かれた状態にする。
    /// タブの列は内側の上から 28px の所に高さ 28px、タブは 100px 幅で左端から 4px ずつ
    fn publish(core: &mut Core, wid: WindowId, x: f32, y: f32) {
        let w = core.window_mut(wid).unwrap();
        let inner = egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(800.0, 600.0));
        let bar = egui::Rect::from_min_size(egui::pos2(x, y + 28.0), egui::vec2(800.0, 28.0));
        let tabs = w
            .tabs
            .iter()
            .enumerate()
            .map(|(k, id)| (*id, x + 4.0 + 100.0 * k as f32, x + 104.0 + 100.0 * k as f32))
            .collect();
        w.ui.geom = Some(tabdrag::WinGeom {
            inner,
            outer_offset: egui::vec2(8.0, 31.0),
            ppp: 1.0,
            bar,
            tabs,
        });
        w.ui.menu_h = 28.0; // メニューは内側の上から 28px (タブの列はその下)
    }

    /// 文書を別のウィンドウへ移しても、文書・編集欄の状態 (選択範囲) は付いてくる。
    /// 元のウィンドウの、その文書に向いた記憶は捨てられ、選択は隣へ移る
    #[test]
    fn move_doc_between_windows_keeps_document_and_editor_state() {
        let (mut core, _, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        core.docs.get_mut(&b).unwrap().text = "hello".into();
        set_editor_sel(&ctx, editor_id(b), 2, 4);
        {
            let ui = &mut core.window_mut(w1).unwrap().ui;
            ui.active = 1;
            ui.tab_shown = Some(b);
            ui.deferred_events = Some((Some(b), vec![]));
            ui.scroll_req = Some((b, 3));
        }
        let c = win(&core, w2).tabs[0];
        assert!(core.move_doc(b, w2, 1));
        assert_eq!(tabs_of(&core, w1), vec![a]);
        assert_eq!(tabs_of(&core, w2), vec![c, b]);
        assert_eq!(win(&core, w1).ui.active, 0, "元のウィンドウは隣のタブを選ぶ");
        assert_eq!(win(&core, w2).ui.active, 1, "移した文書が選択される");
        let ui1 = &win(&core, w1).ui;
        assert!(ui1.deferred_events.is_none() && ui1.scroll_req.is_none() && ui1.tab_shown.is_none());
        assert!(!ui1.closing, "タブが残るので閉じない");
        assert_eq!(core.docs[&b].text, "hello");
        assert_eq!(core.docs.len(), 3);
        assert_eq!(editor_sel(&ctx, editor_id(b)), Some((2, 4)), "編集欄の状態は文書に付いてくる");
    }

    /// 最後のタブを他のウィンドウへ移すと、元のウィンドウは (空のタブを作らずに) 閉じる。
    /// 閉じるウィンドウの頼みの読み込みは、移し先のウィンドウが引き継ぐ
    #[test]
    fn moving_last_tab_closes_the_source_window() {
        let t = Tmp::new();
        let p = t.file("x.txt", b"x");
        let (mut core, _, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let (_tx, rx) = mpsc::channel();
        core.sh.loads.push(PendingLoad {
            window: w1,
            path: p.clone(),
            key: fileio::FileKey::of(&p),
            kind: LoadKind::Open,
            origin: LoadOrigin {
                active_doc: None,
                focus: None,
                active_generation: None,
            },
            rx,
        });
        assert!(core.move_doc(a, w2, 99), "範囲外の位置は最後に入る");
        assert!(win(&core, w1).tabs.is_empty());
        assert!(win(&core, w1).ui.closing, "最後のタブが無くなったウィンドウは閉じる");
        assert_eq!(tabs_of(&core, w2).last(), Some(&a));
        assert_eq!(core.sh.loads[0].window, w2, "読み込みは移し先が引き継ぐ");
        core.reap_closed(&ctx);
        assert_eq!(core.windows.len(), 1);
        assert_eq!(core.docs.len(), 2, "移した文書は閉じるウィンドウと一緒に消えない");
        assert_eq!(core.sh.loads.len(), 1);
    }

    #[test]
    fn move_doc_within_window_reorders_and_refuses_with_modal() {
        let (mut core, _, _) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        let c = add_tab(&mut core, w1);
        assert!(core.move_doc(a, w1, 2));
        assert_eq!(tabs_of(&core, w1), vec![b, c, a]);
        assert_eq!(win(&core, w1).ui.active, 2);
        // 確認の画面が出ているウィンドウが絡むときは動かさない
        core.with_window(w2, |c| c.push_modal(Modal::Info("x".into())));
        assert!(!core.move_doc(a, w2, 0));
        assert_eq!(tabs_of(&core, w1), vec![b, c, a]);
        core.with_window(w2, |c| c.pop_modal());
        core.with_window(w1, |c| c.push_modal(Modal::Info("x".into())));
        assert!(!core.move_doc(a, w2, 0));
        assert!(!core.move_doc(a, 999, 0), "宛先が無い");
        assert!(!core.move_doc(12345, w2, 0), "文書が無い");
    }

    #[test]
    fn detach_doc_makes_a_window_unless_it_is_the_only_tab() {
        let (mut core, _, _) = core_with_sys();
        let w1 = core.add_window();
        let a = win(&core, w1).tabs[0];
        assert_eq!(core.detach_doc(a, None), None, "唯一のタブは切り離せない");
        let b = add_tab(&mut core, w1);
        let init = InitGeom {
            outer_min: egui::pos2(300.0, 200.0),
            inner_size: egui::vec2(800.0, 600.0),
            ppp: 1.0,
        };
        let w2 = core.detach_doc(b, Some(init)).unwrap();
        assert_eq!(tabs_of(&core, w1), vec![a]);
        assert_eq!(tabs_of(&core, w2), vec![b]);
        assert_eq!(win(&core, w2).ui.init_geom, Some(init));
        assert!(!win(&core, w2).ui.closing && !win(&core, w1).ui.closing);
        // 作られたウィンドウの viewport は、ホストが宣言する (位置・大きさが付く)
        let vb = editor_viewport(&None, 7, Some(init), true);
        assert_eq!(vb.visible, Some(false), "隠して作る");
        assert_eq!(editor_viewport(&None, 7, Some(init), false).visible, None);
        assert_eq!(vb.position, Some(egui::pos2(300.0, 200.0)));
        assert_eq!(vb.inner_size, Some(egui::vec2(800.0, 600.0)));
    }

    /// 最後のタブを閉じたとき: 他のウィンドウがあればウィンドウを閉じ、
    /// 最後のウィンドウなら空のタブを 1 つ残す
    #[test]
    fn closing_last_tab_closes_window_only_if_others_exist() {
        let (mut core, _, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        core.with_window(w1, |c| c.close_now(0));
        assert!(win(&core, w1).ui.closing);
        assert!(win(&core, w1).tabs.is_empty(), "空のタブは作らない");
        core.reap_closed(&ctx);
        assert_eq!(core.windows.len(), 1);
        // 最後のウィンドウ: 空のタブが残る
        let before = win(&core, w2).tabs[0];
        core.with_window(w2, |c| c.close_now(0));
        assert!(!win(&core, w2).ui.closing);
        assert_eq!(win(&core, w2).tabs.len(), 1);
        assert_ne!(win(&core, w2).tabs[0], before);
        // Ctrl+W (確認なしで閉じられるとき) も同じ
        let w3 = core.add_window();
        core.with_window(w3, |c| c.run(&ctx, Action::CloseActive));
        assert!(win(&core, w3).ui.closing);
    }

    /// 右クリックメニューの操作 (Action) は、要求になって、ホスト側 (`pump`) で実行される
    #[test]
    fn context_menu_actions_are_served_by_pump() {
        let (mut core, _, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        publish(&mut core, w1, 100.0, 100.0);
        // 「新しいウィンドウで開く」: 元の位置から 30px ずらして、同じ大きさ
        core.with_window(w1, |c| c.run(&ctx, Action::MoveToNewWindow(b)));
        assert_eq!(core.windows.len(), 2, "要求を積んだだけで、まだ作らない");
        core.pump(&ctx);
        assert_eq!(core.windows.len(), 3);
        let w3 = core.windows[2].ui.id;
        assert_eq!(tabs_of(&core, w1), vec![a]);
        assert_eq!(tabs_of(&core, w3), vec![b]);
        let g = win(&core, w3).ui.init_geom.unwrap();
        assert_eq!(g.outer_min, egui::pos2(100.0 - 8.0 + 30.0, 100.0 - 31.0 + 30.0));
        assert_eq!(g.inner_size, egui::vec2(800.0, 600.0));
        // 「別のウィンドウへ移動」: 行き先の最後に入る
        core.with_window(w3, |c| c.run(&ctx, Action::MoveToWindow { doc: b, to: w2 }));
        core.pump(&ctx);
        assert_eq!(tabs_of(&core, w2).last(), Some(&b));
        assert!(win(&core, w3).ui.closing, "最後のタブを移したウィンドウは閉じる");
        // 唯一のタブは「新しいウィンドウ」にできない
        let before = core.windows.len();
        core.with_window(w1, |c| c.run(&ctx, Action::MoveToNewWindow(a)));
        core.pump(&ctx);
        assert_eq!(core.windows.len(), before);
        // 「新しいウィンドウ」(Ctrl+Shift+N): 空のタブが 1 つ
        core.with_window(w1, |c| c.run(&ctx, Action::NewWindow));
        core.pump(&ctx);
        let w4 = core.windows.last().unwrap().ui.id;
        assert_eq!(win(&core, w4).tabs.len(), 1);
        assert!(win(&core, w4).ui.init_geom.is_some());
    }

    /// Ctrl+Shift+N は新しいウィンドウ、Ctrl+N は新しいタブ
    #[test]
    fn ctrl_shift_n_requests_a_new_window() {
        let (mut core, _, ctx) = core_with_sys();
        let w1 = core.add_window();
        let key = |mods: Modifiers| egui::Event::Key {
            key: Key::N,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: mods,
        };
        let frame = |core: &mut Core, ev: egui::Event| {
            let vid = window_viewport_id(w1);
            let mut raw = egui::RawInput {
                viewport_id: vid,
                time: Some(1.0),
                events: vec![ev],
                modifiers: Modifiers::COMMAND,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                ..Default::default()
            };
            raw.viewports.clear();
            raw.viewports.insert(vid, egui::ViewportInfo::default());
            let _ = ctx.run(raw, |ctx| {
                core.with_window(w1, |c| c.update_ui(ctx, 0));
            });
        };
        frame(&mut core, key(Modifiers::COMMAND | Modifiers::SHIFT));
        assert_eq!(
            core.sh.requests,
            vec![Request::NewWindow { from: w1 }]
        );
        assert_eq!(win(&core, w1).tabs.len(), 1, "新しいタブは作らない");
        core.sh.requests.clear();
        frame(&mut core, key(Modifiers::COMMAND));
        assert!(core.sh.requests.is_empty());
        assert_eq!(win(&core, w1).tabs.len(), 2, "Ctrl+N は新しいタブ");
    }

    /// 「すべて終了」: 未保存の文書があるウィンドウを 1 つずつ確認し、全員が「閉じてよい」と
    /// 答えてから、すべて閉じる。途中のキャンセルでは何も閉じない
    #[test]
    fn exit_all_asks_every_window_with_unsaved_tabs_then_closes_all() {
        let (mut core, _, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let w3 = core.add_window(); // 未保存なし
        for w in [w1, w2] {
            core.with_window(w, |c| {
                c.docs[0].text.push_str("edit");
                c.docs[0].edited();
                c.docs[0].update_dirty();
            });
        }
        core.with_window(w3, |c| c.run(&ctx, Action::Exit));
        assert!(win(&core, w1).ui.modals.is_empty(), "要求を積んだだけ");
        core.pump(&ctx);
        // 最初のウィンドウだけが聞かれる
        assert!(matches!(win(&core, w1).ui.modals.front(), Some(Modal::ConfirmExit)));
        assert!(win(&core, w1).ui.in_exit_all);
        assert!(win(&core, w2).ui.modals.is_empty());
        assert!(core.windows.iter().all(|w| !w.ui.closing), "まだ閉じない");
        core.pump(&ctx);
        assert!(win(&core, w2).ui.modals.is_empty(), "答えを待つ間は次へ進まない");
        // ウィンドウ 1: 保存せずに終了 -> まだ閉じず、次のウィンドウを聞く
        core.with_window(w1, |c| c.run(&ctx, Action::ExitNow));
        assert!(win(&core, w1).ui.exit_ok && !win(&core, w1).ui.closing);
        core.pump(&ctx);
        assert!(matches!(win(&core, w2).ui.modals.front(), Some(Modal::ConfirmExit)));
        assert!(core.windows.iter().all(|w| !w.ui.closing));
        // ウィンドウ 2: 保存せずに終了 -> 全員そろったので、すべて閉じる
        core.with_window(w2, |c| c.run(&ctx, Action::ExitNow));
        core.pump(&ctx);
        assert!(core.windows.iter().all(|w| w.ui.closing && w.ui.allow_exit));
        assert!(core.sh.exit.is_none());
        core.reap_closed(&ctx);
        assert!(core.windows.is_empty() && core.docs.is_empty());
    }

    #[test]
    fn exit_all_cancel_in_second_window_closes_nothing() {
        let (mut core, _, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        for w in [w1, w2] {
            core.with_window(w, |c| {
                c.docs[0].text.push_str("edit");
                c.docs[0].edited();
                c.docs[0].update_dirty();
            });
        }
        core.with_window(w1, |c| c.run(&ctx, Action::Exit));
        core.pump(&ctx);
        core.with_window(w1, |c| c.run(&ctx, Action::ExitNow));
        core.pump(&ctx);
        assert!(matches!(win(&core, w2).ui.modals.front(), Some(Modal::ConfirmExit)));
        // ウィンドウ 2 でキャンセル
        core.with_window(w2, |c| c.run(&ctx, Action::DismissModal));
        core.pump(&ctx);
        assert!(core.sh.exit.is_none());
        assert!(core.windows.iter().all(|w| !w.ui.closing && !w.ui.exit_ok && !w.ui.in_exit_all));
        // その後、ウィンドウ 1 を × で閉じるときは、「ウィンドウを閉じる」の確認 (すべて終了ではない)
        assert!(!win(&core, w1).ui.in_exit_all);
    }

    #[test]
    fn exit_all_without_unsaved_closes_everything_at_once() {
        let (mut core, _, ctx) = core_with_sys();
        core.add_window();
        core.add_window();
        core.sh.requests.push(Request::ExitAll);
        core.pump(&ctx);
        assert!(core.windows.iter().all(|w| w.ui.closing));
    }

    /// 運んでいるタブを、後ろに隠れたウィンドウの本文の上で止めると、そのウィンドウが運んでいる
    /// ウィンドウのすぐ後ろへ出て (アクティブにはしない)、隠れていたタブの列へ入れられる
    #[test]
    fn drag_body_hover_raises_hidden_target_window() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let b = add_tab(&mut core, w1);
        add_tab(&mut core, w1);
        let d = win(&core, w2).tabs[0];
        core.window_mut(w2).unwrap().ui.hwnd = 22;
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        let (mut core, w3) = ready_spare_window(core, &sys, &ctx, w1, 77);
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(150.0, 120.0));
            s.down = true;
            // 別のアプリのウィンドウ (99) が、ウィンドウ 2 のタブの列の辺りを覆っている
            let w2_body = egui::Rect::from_min_max(egui::pos2(992.0, -31.0), egui::pos2(1808.0, 608.0));
            let cover = egui::Rect::from_min_max(egui::pos2(900.0, -40.0), egui::pos2(1900.0, 70.0));
            s.rects = vec![(99, cover), (22, w2_body)];
            s.stack = vec![77, 99, 22];
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(b)));
        core.pump(&ctx);
        assert_eq!(core.sh.drag.as_ref().unwrap().phase, tabdrag::Phase::Carrying { win: w3 });
        // 隠れたタブの列の上へ行っても、入れない (手前のウィンドウに隠れている)
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1100.0, 40.0));
        core.pump(&ctx);
        assert_eq!(core.sh.drag.as_ref().unwrap().phase, tabdrag::Phase::Carrying { win: w3 });
        // 本文の上で動かしている間は前に出さない
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1300.0, 300.0));
        core.pump(&ctx);
        advance(&mut core, 0.3);
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1330.0, 300.0));
        core.pump(&ctx);
        advance(&mut core, 0.3);
        core.pump(&ctx);
        assert!(sys.0.lock().unwrap().raises.is_empty(), "動かしたので、計り直し");
        // 少しの揺れ (8px 以内) で止めておくと、前に出る (運んでいるウィンドウのすぐ後ろへ)
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1334.0, 303.0));
        advance(&mut core, 0.2);
        core.pump(&ctx);
        assert_eq!(sys.0.lock().unwrap().raises, vec![(22, 77)]);
        advance(&mut core, 1.0);
        core.pump(&ctx);
        assert_eq!(sys.0.lock().unwrap().raises.len(), 1, "一度だけ");
        // 見えるようになったタブの列へ入れられる
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1100.0, 40.0));
        core.pump(&ctx);
        assert_eq!(core.sh.drag.as_ref().unwrap().phase, tabdrag::Phase::Inserted { target: w2 });
        assert_eq!(tabs_of(&core, w2), vec![d, b]);
        assert!(core.sh.body_hover.is_none());
    }

    /// 運んでいるウィンドウのハンドルが分からないうちは、前に出さない (一番前へ出してしまうので)
    #[test]
    fn drag_body_hover_waits_for_the_carried_window_handle() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let b = add_tab(&mut core, w1);
        add_tab(&mut core, w1);
        core.window_mut(w2).unwrap().ui.hwnd = 22;
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        let (mut core, w3) = ready_spare_window(core, &sys, &ctx, w1, 77);
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(150.0, 120.0));
            s.down = true;
            let w2_body = egui::Rect::from_min_max(egui::pos2(992.0, -31.0), egui::pos2(1808.0, 608.0));
            s.rects = vec![(22, w2_body)];
            s.stack = vec![77, 22];
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(b)));
        core.pump(&ctx);
        core.window_mut(w3).unwrap().ui.hwnd = 0;
        // フォーカスは別のウィンドウ (33) にある: それを運んでいるウィンドウの代わりにしない
        sys.0.lock().unwrap().focused = 33;
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1300.0, 300.0));
        core.pump(&ctx);
        advance(&mut core, 1.0);
        core.pump(&ctx);
        assert!(sys.0.lock().unwrap().raises.is_empty());
    }

    /// 関係のないウィンドウ (カーソルの真下に見えていないもの) は前に出さない
    #[test]
    fn drag_body_hover_ignores_window_covered_by_another_app() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let b = add_tab(&mut core, w1);
        add_tab(&mut core, w1);
        core.window_mut(w2).unwrap().ui.hwnd = 22;
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        let (mut core, _w3) = ready_spare_window(core, &sys, &ctx, w1, 77);
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(150.0, 120.0));
            s.down = true;
            let w2_body = egui::Rect::from_min_max(egui::pos2(992.0, -31.0), egui::pos2(1808.0, 608.0));
            s.rects = vec![(99, w2_body), (22, w2_body)];
            s.stack = vec![77, 99, 22];
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(b)));
        core.pump(&ctx);
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1300.0, 300.0));
        core.pump(&ctx);
        advance(&mut core, 1.0);
        core.pump(&ctx);
        assert!(sys.0.lock().unwrap().raises.is_empty());
    }

    /// 複数選択したタブ (離れていてもよい) をまとめて切り離し、別のウィンドウへまとめて入れ、
    /// Esc でそれぞれ始めたときの位置へ戻す
    #[test]
    fn multi_selected_tabs_tear_off_merge_and_return_together() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        let c = add_tab(&mut core, w1);
        let e = add_tab(&mut core, w1);
        let d = win(&core, w2).tabs[0];
        core.window_mut(w1).unwrap().ui.tab_sel = vec![b, e];
        core.window_mut(w1).unwrap().ui.active = 1;
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        let (mut core, w3) = ready_spare_window(core, &sys, &ctx, w1, 77);
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(150.0, 120.0)); // b (104..204) の 46 の所
            s.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(b)));
        core.pump(&ctx);
        assert_eq!(tabs_of(&core, w1), vec![a, c]);
        assert_eq!(tabs_of(&core, w3), vec![b, e], "まとめて、並びの順に");
        let drag = core.sh.drag.clone().unwrap();
        assert_eq!(drag.members(), vec![b, e]);
        assert_eq!(win(&core, w3).ui.tab_sel, vec![b, e]);
        assert!(win(&core, w1).ui.tab_sel.is_empty());
        // ウィンドウ 2 の列の右寄り: d の後ろへ、まとめて入る
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1150.0, 40.0));
        core.pump(&ctx);
        assert_eq!(tabs_of(&core, w2), vec![d, b, e]);
        assert_eq!(win(&core, w2).tabs[win(&core, w2).ui.active], b, "つかんだタブが選択中");
        assert!(win(&core, w3).tabs.is_empty());
        // 列の左へ: まとめて d の前へ
        publish(&mut core, w2, 1000.0, 0.0);
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1010.0, 40.0));
        core.pump(&ctx);
        assert_eq!(tabs_of(&core, w2), vec![b, e, d]);
        // Esc: それぞれ始めたときの位置へ (a b c e)
        sys.0.lock().unwrap().esc = true;
        core.pump(&ctx);
        assert!(core.sh.drag.is_none());
        assert_eq!(tabs_of(&core, w2), vec![d]);
        assert_eq!(tabs_of(&core, w1), vec![a, b, c, e]);
        assert_eq!(win(&core, w1).ui.tab_sel, vec![b, e], "複数選択も戻る");
    }

    /// 全部のタブを複数選択して運ぶと、ウィンドウごと運ぶ
    #[test]
    fn all_tabs_selected_carries_the_whole_window() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        core.window_mut(w1).unwrap().ui.tab_sel = vec![a, b];
        core.window_mut(w1).unwrap().ui.hwnd = 55;
        publish(&mut core, w1, 0.0, 0.0);
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(150.0, 120.0));
            s.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(b)));
        core.pump(&ctx);
        assert_eq!(core.sh.drag.as_ref().unwrap().phase, tabdrag::Phase::Carrying { win: w1 });
        assert_eq!(tabs_of(&core, w1), vec![a, b]);
        assert_eq!(core.windows.len(), 1, "新しいウィンドウへ切り離さない");
    }

    /// まとめて動かせないタブがあれば (確認の画面が出ている)、どれも動かさない
    #[test]
    fn move_group_is_all_or_nothing() {
        let (mut core, _sys, _ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        let d = win(&core, w2).tabs[0];
        core.window_mut(w2).unwrap().ui.modals.push_back(Modal::ConfirmExit);
        assert!(!core.move_group(&[a, b], w2, 0, a));
        assert_eq!(tabs_of(&core, w1), vec![a, b]);
        assert_eq!(tabs_of(&core, w2), vec![d]);
        core.window_mut(w2).unwrap().ui.modals.clear();
        assert!(core.move_group(&[a, b], w2, 1, b));
        assert_eq!(tabs_of(&core, w2), vec![d, a, b]);
        assert_eq!(win(&core, w2).tabs[win(&core, w2).ui.active], b);
    }

    /// 切り離して運んでいる途中の Esc: タブを元のウィンドウの元の位置へ戻し、選択も始めたときの
    /// タブへ戻す。空になった運搬用のウィンドウは預かる
    #[test]
    fn esc_while_carrying_returns_the_tab_to_its_origin() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        let c = add_tab(&mut core, w1);
        core.window_mut(w1).unwrap().ui.active = 2; // c を選択していた
        publish(&mut core, w1, 0.0, 0.0);
        let (mut core, w3) = ready_spare_window(core, &sys, &ctx, w1, 77);
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(150.0, 120.0));
            s.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(b)));
        core.pump(&ctx);
        assert_eq!(tabs_of(&core, w1), vec![a, c]);
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(500.0, 400.0));
            s.esc = true;
        }
        core.pump(&ctx);
        assert!(core.sh.drag.is_none());
        assert_eq!(tabs_of(&core, w1), vec![a, b, c], "元の位置へ");
        assert_eq!(win(&core, w1).ui.active, 2, "選択は始めたときの c");
        assert!(win(&core, w3).tabs.is_empty());
        assert!(win(&core, w3).ui.spare && !win(&core, w3).ui.closing, "壊さずに預かり、予備に戻す");
        assert_eq!(sys.0.lock().unwrap().hides, vec![77]);
    }

    /// 別のウィンドウのタブの列へ入れた後の Esc も、元のウィンドウの元の位置へ戻す
    #[test]
    fn esc_while_inserted_returns_the_tab_to_its_origin() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        let c = add_tab(&mut core, w1);
        let d = win(&core, w2).tabs[0];
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        let (mut core, _w3) = ready_spare_window(core, &sys, &ctx, w1, 77);
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(150.0, 120.0));
            s.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(b)));
        core.pump(&ctx);
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1100.0, 40.0));
        core.pump(&ctx);
        assert_eq!(tabs_of(&core, w2), vec![d, b]);
        // もう一度切り離して、また入れても、戻す先は最初の場所
        publish(&mut core, w2, 1000.0, 0.0);
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1100.0, 200.0));
        core.pump(&ctx);
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1100.0, 40.0));
        core.pump(&ctx);
        assert!(matches!(core.sh.drag.as_ref().unwrap().phase, tabdrag::Phase::Inserted { target } if target == w2));
        sys.0.lock().unwrap().esc = true;
        core.pump(&ctx);
        assert!(core.sh.drag.is_none());
        assert_eq!(tabs_of(&core, w2), vec![d]);
        assert_eq!(tabs_of(&core, w1), vec![a, b, c]);
        assert!(core.sh.esc_consumed, "同じ Esc はエディタへ渡さない");
    }

    /// ウィンドウごと運んで別のウィンドウの列へ入れた後の Esc: 預かっている元のウィンドウへ
    /// タブを全部戻し、元の並び・位置・大きさで表示し直す (最大化していたら最大化し直す)
    #[test]
    fn esc_after_merging_a_whole_window_brings_the_window_back() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        let d = win(&core, w2).tabs[0];
        core.window_mut(w1).unwrap().ui.tab_sel = vec![a, b];
        core.window_mut(w1).unwrap().ui.active = 0;
        core.window_mut(w1).unwrap().ui.hwnd = 55;
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        let start = egui::Rect::from_min_size(egui::pos2(-8.0, -31.0), egui::vec2(816.0, 639.0));
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(150.0, 120.0));
            s.down = true;
            s.window_rects = vec![(55, start)];
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(b)));
        core.pump(&ctx);
        assert_eq!(core.sh.drag.as_ref().unwrap().phase, tabdrag::Phase::Carrying { win: w1 });
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1250.0, 40.0));
        core.pump(&ctx);
        assert_eq!(tabs_of(&core, w2), vec![d, a, b]);
        assert_eq!(core.sh.parked, Some(w1), "空になった元のウィンドウは預かる");
        // OS の移動ループの取り消しがまだ届かないうちの Esc: タブは戻すが、出し直すのはループが終わってから
        {
            let mut s = sys.0.lock().unwrap();
            s.esc = true;
            s.in_move = true;
        }
        core.pump(&ctx);
        assert!(core.sh.drag.is_none());
        assert_eq!(tabs_of(&core, w1), vec![a, b]);
        assert!(!win(&core, w1).ui.shown && win(&core, w1).ui.reshow.is_some(), "まだ隠れたまま");
        assert!(!win(&core, w1).ui.spare, "タブを持つ普通のウィンドウとして数える (終了の判定・保存の確認)");
        assert!(core.sh.parked.is_none(), "使い回し・片付けの対象から外す");
        sys.0.lock().unwrap().in_move = false;
        core.pump(&ctx);
        assert_eq!(tabs_of(&core, w2), vec![d]);
        assert_eq!(tabs_of(&core, w1), vec![a, b], "元の並びで戻る");
        let w = win(&core, w1);
        assert!(!w.ui.spare && !w.ui.closing && w.ui.shown);
        assert_eq!(w.tabs[w.ui.active], a, "選択も始めたときのタブ");
        assert_eq!(w.ui.tab_sel, vec![a, b]);
        assert_eq!(sys.0.lock().unwrap().outers.last().unwrap().1, start, "元の位置・大きさへ");
    }

    /// 複数選択の外のタブを列の中で動かしてから切り離し、別のウィンドウへ入れてから Esc: タブも、
    /// 選択中のタブも、複数選択も、始める前のとおりに戻る
    #[test]
    fn esc_after_tearing_a_tab_outside_the_multi_selection_restores_the_selection() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        let c = add_tab(&mut core, w1);
        let d = win(&core, w2).tabs[0];
        {
            let w = core.window_mut(w1).unwrap();
            // a・b を複数選択して b が選択中。c を押してドラッグを始めた (c が選択中になり、複数選択は解けた)
            w.ui.active = 2;
            w.ui.tab_sel = Vec::new();
            w.ui.tab_reorder = Some(TabReorder {
                doc: c,
                orig_order: vec![a, b, c],
                cancelled: false,
                grab_x: 46.0,
                group: Vec::new(),
                orig_active: Some(b),
                orig_sel: vec![a, b],
            });
        }
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        let (mut core, _w3) = ready_spare_window(core, &sys, &ctx, w1, 77);
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(250.0, 120.0));
            s.down = true;
        }
        core.with_window(w1, |cw| cw.run(&ctx, Action::TearOff(c)));
        core.pump(&ctx);
        assert_eq!(tabs_of(&core, w1), vec![a, b]);
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1250.0, 40.0));
        core.pump(&ctx);
        assert_eq!(tabs_of(&core, w2), vec![d, c]);
        sys.0.lock().unwrap().esc = true;
        core.pump(&ctx);
        assert!(core.sh.drag.is_none());
        let w = win(&core, w1);
        assert_eq!(w.tabs, vec![a, b, c]);
        assert_eq!(w.tabs[w.ui.active], b);
        assert_eq!(w.ui.tab_sel, vec![a, b]);
    }

    /// 全部のタブを選んで、選択中でないタブをつかんでウィンドウごと運んだ: 結合する前の Esc でも、
    /// 結合した後の Esc でも、選択はドラッグを始める前のタブへ戻る
    #[test]
    fn esc_after_carrying_a_whole_window_restores_the_tab_selected_before_the_drag() {
        for merge in [false, true] {
            let (mut core, sys, ctx) = core_with_sys();
            let w1 = core.add_window();
            let w2 = core.add_window();
            let a = win(&core, w1).tabs[0];
            let b = add_tab(&mut core, w1);
            {
                let w = core.window_mut(w1).unwrap();
                w.ui.tab_sel = vec![a, b];
                w.ui.hwnd = 55;
                // b を押してドラッグを始めた (始めると b を選択中にする。始める前は a)
                w.ui.active = 1;
                w.ui.tab_reorder = Some(TabReorder {
                    doc: b,
                    orig_order: vec![a, b],
                    cancelled: false,
                    grab_x: 46.0,
                    group: vec![a, b],
                    orig_active: Some(a),
                    orig_sel: vec![a, b],
                });
            }
            publish(&mut core, w1, 0.0, 0.0);
            publish(&mut core, w2, 1000.0, 0.0);
            let start = egui::Rect::from_min_size(egui::pos2(-8.0, -31.0), egui::vec2(816.0, 639.0));
            {
                let mut s = sys.0.lock().unwrap();
                s.cursor = Some(egui::pos2(150.0, 120.0));
                s.down = true;
                s.window_rects = vec![(55, start)];
            }
            core.with_window(w1, |c| c.run(&ctx, Action::TearOff(b)));
            core.pump(&ctx);
            assert_eq!(core.sh.drag.as_ref().unwrap().phase, tabdrag::Phase::Carrying { win: w1 });
            if merge {
                sys.0.lock().unwrap().cursor = Some(egui::pos2(1250.0, 40.0));
                core.pump(&ctx);
                assert_eq!(tabs_of(&core, w2).len(), 3);
            }
            sys.0.lock().unwrap().esc = true;
            core.pump(&ctx);
            sys.0.lock().unwrap().esc = false;
            core.pump(&ctx);
            assert!(core.sh.drag.is_none());
            let w = win(&core, w1);
            assert_eq!(w.tabs, vec![a, b]);
            assert_eq!(w.tabs[w.ui.active], a, "merge = {merge}");
        }
    }

    /// 列の中でドラッグしてから切り離すと、押し始めたときにつかんだ位置を保つ
    /// (並べ替えでタブの並びの位置が動いていても)
    #[test]
    fn tear_off_after_reordering_keeps_the_press_grab() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        let c = add_tab(&mut core, w1);
        publish(&mut core, w1, 0.0, 0.0);
        let (mut core, w3) = ready_spare_window(core, &sys, &ctx, w1, 77);
        core.window_mut(w1).unwrap().ui.tab_reorder = Some(TabReorder {
            doc: b,
            orig_order: vec![a, b, c],
            cancelled: false,
            grab_x: 10.0,
            group: Vec::new(),
            orig_active: None,
            orig_sel: Vec::new(),
        });
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(150.0, 120.0)); // 並びの位置 (104..204) なら 46 の所
            s.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(b)));
        core.pump(&ctx);
        assert_eq!(tabs_of(&core, w3), vec![b]);
        assert_eq!(core.sh.drag.as_ref().unwrap().tab_grab, 10.0);
    }

    /// タブ 1 つのウィンドウを、列の中で横へ動かしてから引き出す: 押し始めたときにつかんだ位置のまま、
    /// タブがカーソルの下に来る場所へウィンドウを置く (タブとウィンドウの位置関係は変えない)
    #[test]
    fn whole_window_pulled_out_diagonally_keeps_the_press_grab() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let a = win(&core, w1).tabs[0];
        publish(&mut core, w1, 0.0, 0.0);
        core.window_mut(w1).unwrap().ui.hwnd = 55;
        core.window_mut(w1).unwrap().ui.tab_reorder = Some(TabReorder {
            doc: a,
            orig_order: vec![a],
            cancelled: false,
            grab_x: 10.0,
            group: Vec::new(),
            orig_active: None,
            orig_sel: Vec::new(),
        });
        let geom = win(&core, w1).ui.geom.clone().unwrap();
        let x0 = geom.tabs[0].1;
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(x0 + 60.0, 120.0)); // 押し始めから右へ 50 動いた
            s.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
        core.pump(&ctx);
        let menu_px = win(&core, w1).ui.menu_h * geom.ppp;
        let hidden = tabdrag::hidden_chrome_rect(&geom, menu_px);
        let to = win(&core, w1).ui.glide.as_ref().map(|g| g.to).unwrap();
        // カーソル − 外枠の左端 = (ウィンドウの中のタブの位置) + つかんだ位置
        assert!((to.x - ((x0 - hidden.min.x) + 10.0)).abs() < 0.01, "{to:?}");
        assert_eq!(core.sh.drag.as_ref().unwrap().tab_grab, 10.0);
    }

    /// ウィンドウごと運んでいる間に、元のウィンドウへタブが増えた (読み込みが終わったなど) ので、
    /// 結合しても元のウィンドウは残る: Esc で、運んだタブをそこへ戻す (増えたタブは残す)
    #[test]
    fn esc_after_merging_returns_tabs_to_an_origin_that_gained_a_tab() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let d = win(&core, w2).tabs[0];
        core.window_mut(w1).unwrap().ui.hwnd = 55;
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        let start = egui::Rect::from_min_size(egui::pos2(-8.0, -31.0), egui::vec2(816.0, 639.0));
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(60.0, 120.0));
            s.down = true;
            s.window_rects = vec![(55, start)];
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
        core.pump(&ctx);
        assert_eq!(core.sh.drag.as_ref().unwrap().phase, tabdrag::Phase::Carrying { win: w1 });
        // 運んでいる間に、元のウィンドウへタブが増えた
        let c = add_tab(&mut core, w1);
        core.window_mut(w1).unwrap().ui.active = 0;
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1250.0, 40.0));
        core.pump(&ctx);
        assert_eq!(tabs_of(&core, w2), vec![d, a]);
        assert_eq!(tabs_of(&core, w1), vec![c], "元のウィンドウは残る");
        sys.0.lock().unwrap().esc = true;
        core.pump(&ctx);
        assert!(core.sh.drag.is_none());
        assert_eq!(tabs_of(&core, w2), vec![d]);
        assert_eq!(tabs_of(&core, w1), vec![a, c], "運んだタブは元の並びで先頭に、増えたタブは残す");
        assert_eq!(win(&core, w1).tabs[win(&core, w1).ui.active], a);
        core.pump(&ctx);
        assert_eq!(sys.0.lock().unwrap().outers.last().unwrap().1, start, "元の位置・大きさへ");
    }

    /// 出し直しを待っている元のウィンドウはタブを持つ普通のウィンドウとして数える: 待つ間に
    /// 最後に見えていたウィンドウが閉じても、予備だけが残ったとみなして終了しない (文書を失わない)
    #[test]
    fn window_waiting_to_be_shown_again_keeps_the_app_alive() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        {
            let d = core.docs.get_mut(&a).unwrap();
            d.text = "unsaved".into();
            d.dirty = true;
        }
        assert!(core.docs[&a].has_unsaved());
        core.window_mut(w1).unwrap().ui.hwnd = 55;
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(60.0, 120.0));
            s.down = true;
            s.window_rects = vec![(55, egui::Rect::from_min_size(egui::pos2(-8.0, -31.0), egui::vec2(816.0, 639.0)))];
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
        core.pump(&ctx);
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1250.0, 40.0));
        core.pump(&ctx);
        assert_eq!(core.sh.parked, Some(w1));
        {
            let mut s = sys.0.lock().unwrap();
            s.esc = true;
            s.in_move = true;
        }
        core.pump(&ctx);
        assert!(win(&core, w1).ui.reshow.is_some());
        // 待つ間に、見えていたウィンドウ 2 が閉じた
        core.window_mut(w2).unwrap().ui.closing = true;
        let (out, alive) = host_run(&ctx, &mut core, false);
        assert!(alive, "終了しない");
        assert_eq!(root_close_count(&out), 0);
        assert_eq!(tabs_of(&core, w1), vec![a]);
        assert_eq!(core.docs[&a].text, "unsaved", "文書は残る");
        // 待っている間の「すべて終了」: 待たずに出し直して、そのウィンドウで保存を確かめる
        core.sh.requests.push(Request::ExitAll);
        core.pump(&ctx);
        assert!(win(&core, w1).ui.shown && win(&core, w1).ui.reshow.is_none(), "出し直す");
        assert!(win(&core, w1).ui.modals.iter().any(|m| matches!(m, Modal::ConfirmExit)), "保存の確認");
        assert!(core.docs.contains_key(&a));
    }

    /// 終了の途中に出し直したウィンドウが、保存の確認を出しているウィンドウより前に出ない
    #[test]
    fn reshown_window_does_not_cover_the_exit_confirmation() {
        let (mut core, sys, ctx) = core_with_sys();
        let wa = core.add_window();
        let wb = core.add_window();
        let b = win(&core, wb).tabs[0];
        core.docs.get_mut(&b).unwrap().dirty = true;
        {
            let u = &mut core.window_mut(wa).unwrap().ui;
            u.hwnd = 11;
            u.shown = false;
            u.hidden_start = true;
            u.reshow = Some(Reshow { to: None, maximize: false, since: 0.0, last_cancel: 0.0 });
        }
        core.window_mut(wb).unwrap().ui.hwnd = 22;
        sys.0.lock().unwrap().in_move = true;
        core.sh.requests.push(Request::ExitAll);
        core.pump(&ctx);
        assert_eq!(core.sh.exit.as_ref().and_then(|e| e.asking), Some(wb));
        assert!(win(&core, wa).ui.shown, "終了の途中は待たずに出す");
        let ops = sys.0.lock().unwrap().ops.clone();
        let shown_a = ops.iter().rposition(|o| *o == Op::Show(11)).expect("A を表示");
        let raised_b = ops.iter().rposition(|o| *o == Op::Restore(22)).expect("B を前面へ");
        assert!(raised_b > shown_a, "確認のウィンドウを後から前面へ: {ops:?}");
        assert!(!ops.contains(&Op::Restore(11)), "出し直したウィンドウは前面化しない");
        // 表示・最大化の反映の後で、もう一度だけ前面へ (命令の反映の順序に頼らない)
        let n = |sys: &FakeSys| sys.0.lock().unwrap().ops.iter().filter(|o| **o == Op::Restore(22)).count();
        let before = n(&sys);
        core.pump(&ctx);
        assert_eq!(n(&sys), before, "すぐには繰り返さない");
        advance(&mut core, 0.3);
        core.pump(&ctx);
        assert_eq!(n(&sys), before + 1);
        advance(&mut core, 0.3);
        core.pump(&ctx);
        assert_eq!(n(&sys), before + 1, "一度だけ");
    }

    /// 出し直しを待っている (まだ見えない) ウィンドウは、右クリックの移動先にも、ほかのプロセスから
    /// 頼まれたファイルを開く先にも選ばない (見えているウィンドウがあれば)
    #[test]
    fn window_waiting_to_be_shown_again_is_not_a_destination() {
        let (mut core, _sys, _ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        {
            let u = &mut core.window_mut(w1).unwrap().ui;
            u.shown = false;
            u.reshow = Some(Reshow { to: None, maximize: false, since: 0.0, last_cancel: 0.0 });
        }
        core.sh.last_focused = Some(w1);
        core.refresh_peers();
        assert_eq!(core.sh.peers.iter().map(|p| p.0).collect::<Vec<_>>(), vec![w2]);
        assert_eq!(core.external_target(), Some(w2), "見えているウィンドウを先に");
        core.window_mut(w2).unwrap().ui.closing = true;
        assert_eq!(core.external_target(), Some(w1), "ほかに無ければ");
    }

    /// 出し直しの予約はウィンドウごと: 2 つ続いても、どちらも出す
    #[test]
    fn two_windows_waiting_to_be_shown_again_are_both_shown() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let w3 = core.add_window();
        for (w, h) in [(w2, 22), (w3, 33)] {
            let u = &mut core.window_mut(w).unwrap().ui;
            u.hwnd = h;
            u.shown = false;
            u.hidden_start = true;
            u.reshow = Some(Reshow { to: None, maximize: false, since: 0.0, last_cancel: 0.0 });
        }
        sys.0.lock().unwrap().in_move = true;
        core.pump(&ctx);
        assert!(!win(&core, w2).ui.shown && !win(&core, w3).ui.shown, "ループの間は待つ");
        sys.0.lock().unwrap().in_move = false;
        core.pump(&ctx);
        assert!(win(&core, w2).ui.shown && win(&core, w3).ui.shown);
        assert!(win(&core, w1).ui.shown);
    }

    /// 一部のタブを切り離して運んでいる途中、元のウィンドウのタブの列の周り (24 点) まで戻ると、元の列へ戻す
    #[test]
    fn carried_tab_returns_to_its_own_strip_within_the_margin() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        let c = add_tab(&mut core, w1);
        publish(&mut core, w1, 0.0, 0.0);
        let (mut core, w3) = ready_spare_window(core, &sys, &ctx, w1, 77);
        let bar = win(&core, w1).ui.geom.as_ref().unwrap().bar;
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(150.0, bar.bottom() + 40.0));
            s.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(b)));
        core.pump(&ctx);
        assert_eq!(core.sh.drag.as_ref().unwrap().phase, tabdrag::Phase::Carrying { win: w3 });
        // 列の下 30: まだ戻さない
        sys.0.lock().unwrap().cursor = Some(egui::pos2(150.0, bar.bottom() + 30.0));
        core.pump(&ctx);
        assert_eq!(core.sh.drag.as_ref().unwrap().phase, tabdrag::Phase::Carrying { win: w3 });
        // 列の下 20 (24 の内側): 元の列へ戻す
        sys.0.lock().unwrap().cursor = Some(egui::pos2(150.0, bar.bottom() + 20.0));
        core.pump(&ctx);
        assert_eq!(core.sh.drag.as_ref().unwrap().phase, tabdrag::Phase::Inserted { target: w1 });
        assert_eq!(tabs_of(&core, w1), vec![a, b, c]);
        // 元の列の周り (24) の中にいる間は、そのまま
        sys.0.lock().unwrap().cursor = Some(egui::pos2(150.0, bar.bottom() + 22.0));
        core.pump(&ctx);
        assert_eq!(core.sh.drag.as_ref().unwrap().phase, tabdrag::Phase::Inserted { target: w1 });
    }

    /// 別のウィンドウの列へ入れたタブは、列から 4 点を越えて出たら、もう一度切り離す
    #[test]
    fn tab_inserted_into_another_window_is_kept_within_four_points() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let b = add_tab(&mut core, w1);
        add_tab(&mut core, w1);
        let d = win(&core, w2).tabs[0];
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        let (mut core, _w3) = ready_spare_window(core, &sys, &ctx, w1, 77);
        let bar2 = win(&core, w2).ui.geom.as_ref().unwrap().bar;
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(150.0, 120.0));
            s.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(b)));
        core.pump(&ctx);
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1250.0, bar2.center().y));
        core.pump(&ctx);
        assert_eq!(tabs_of(&core, w2), vec![d, b]);
        publish(&mut core, w2, 1000.0, 0.0);
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1250.0, bar2.bottom() + 3.0));
        core.pump(&ctx);
        assert_eq!(core.sh.drag.as_ref().unwrap().phase, tabdrag::Phase::Inserted { target: w2 }, "4 の内側");
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1250.0, bar2.bottom() + 6.0));
        core.pump(&ctx);
        assert!(
            matches!(core.sh.drag.as_ref().unwrap().phase, tabdrag::Phase::Carrying { .. }),
            "4 を越えたら切り離す"
        );
        assert_eq!(tabs_of(&core, w2), vec![d]);
    }

    /// ウィンドウごと運んでいる途中の Esc (OS の取り消し): 元の位置・大きさへ戻す
    #[test]
    fn esc_while_carrying_a_whole_window_puts_it_back() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let a = win(&core, w1).tabs[0];
        publish(&mut core, w1, 0.0, 0.0);
        core.window_mut(w1).unwrap().ui.hwnd = 55;
        let start = egui::Rect::from_min_size(egui::pos2(-8.0, -31.0), egui::vec2(816.0, 639.0));
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(60.0, 120.0));
            s.down = true;
            s.window_rects = vec![(55, start)];
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
        core.pump(&ctx);
        {
            let mut s = sys.0.lock().unwrap();
            s.in_move = true;
            s.cursor = Some(egui::pos2(300.0, 300.0));
        }
        core.pump(&ctx);
        {
            let mut s = sys.0.lock().unwrap();
            s.in_move = false;
            s.window_rects = vec![(55, egui::Rect::from_min_size(egui::pos2(240.0, 286.0), egui::vec2(800.0, 572.0)))];
        }
        core.pump(&ctx);
        assert!(core.sh.drag.is_none());
        assert_eq!(tabs_of(&core, w1), vec![a]);
        assert!(win(&core, w1).ui.chrome_hidden.is_none());
        assert_eq!(sys.0.lock().unwrap().outers.last().unwrap().1, start, "元の位置・大きさへ");
    }

    #[test]
    fn drag_tear_off_follow_reattach_tear_again_release() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        let c = add_tab(&mut core, w1);
        let d = win(&core, w2).tabs[0];
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        // 予備 (ハンドル 77) がすぐ使える
        let (mut core, w3) = ready_spare_window(core, &sys, &ctx, w1, 77);
        // タブ b (104..204) をつかんで、列の下 (y=120 > 56 + 30) まで引き出した
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(150.0, 120.0));
            s.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(b)));
        core.pump(&ctx);
        assert_eq!(core.windows.len(), 2 + 1, "新しいウィンドウは作らず、予備を使う");
        assert_eq!(tabs_of(&core, w1), vec![a, c]);
        assert_eq!(tabs_of(&core, w3), vec![b]);
        let drag = core.sh.drag.clone().unwrap();
        assert_eq!(drag.phase, tabdrag::Phase::Carrying { win: w3 });
        assert!(win(&core, w1).ui.synth_release, "元のウィンドウには離した通知が来ない");
        // 新しいウィンドウの 1 つ目のタブが、つかんだ位置のままカーソルの下に来る
        // (置いてから表示する: 外枠 → タイトル → 表示)。ドラッグの間は、タイトル行とメニューを隠す
        // ので、外枠 = 内側で、タブの列 (高さ 28) がウィンドウの一番上。高さはメニュー (28) の分だけ低い
        let want = ((150.0 - drag.grab.x).round() as i32, (120.0 - drag.grab.y).round() as i32);
        assert_eq!(
            sys.0.lock().unwrap().ops[..2],
            [Op::Outer(77, want.0, want.1, 800, 572), Op::Title(77)],
            "表示は、枠を外す命令が反映される次の pump で"
        );
        assert_eq!(150.0 - want.0 as f32, 4.0 + (150.0 - 104.0));
        assert_eq!(120.0 - want.1 as f32, 14.0, "列の中央にカーソル");
        assert!(win(&core, w3).ui.chrome_hidden.is_some(), "運んでいる間はメニューを隠す");
        assert!(!win(&core, w3).ui.deco_sent, "枠を外す命令を送る");
        assert!(win(&core, w1).ui.chrome_hidden.is_none(), "元のウィンドウはそのまま");
        // 作らないので、予備の作り直しは、ドラッグが終わるまで先送り
        assert_eq!(core.sh.spare, None);
        // カーソルに付いてくる
        sys.0.lock().unwrap().cursor = Some(egui::pos2(400.0, 300.0));
        core.pump(&ctx);
        let moved = sys.0.lock().unwrap().moves.last().copied().unwrap();
        assert_eq!(moved, (77, (400.0 - drag.grab.x).round() as i32, (300.0 - drag.grab.y).round() as i32));
        // ウィンドウ 2 のタブの列の上 (他のタブ d の中心 1054 より右) に来た: 取り込まれる
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1100.0, 40.0));
        core.pump(&ctx);
        assert_eq!(tabs_of(&core, w2), vec![d, b]);
        assert_eq!(core.sh.drag.as_ref().unwrap().phase, tabdrag::Phase::Inserted { target: w2 });
        // 空になったウィンドウは、壊さずに隠して預かる
        assert!(!win(&core, w3).ui.closing, "壊さない");
        assert!(win(&core, w3).ui.spare && win(&core, w3).tabs.is_empty());
        assert_eq!(core.sh.parked, Some(w3));
        assert_eq!(sys.0.lock().unwrap().hides, vec![77]);
        // 列の中で左へ動かすと、その場で並べ替わる
        publish(&mut core, w2, 1000.0, 0.0);
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1020.0, 40.0));
        core.pump(&ctx);
        assert_eq!(tabs_of(&core, w2), vec![b, d]);
        assert_eq!(win(&core, w2).ui.active, 0);
        // 列から縦に離れると、また切り離される: 預かったウィンドウを使い回す (作らない)
        publish(&mut core, w2, 1000.0, 0.0);
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1020.0, 200.0));
        core.pump(&ctx);
        assert_eq!(tabs_of(&core, w2), vec![d]);
        assert_eq!(core.windows.len(), 3, "同じウィンドウを使い回す");
        assert_eq!(tabs_of(&core, w3), vec![b]);
        assert_eq!(core.sh.drag.as_ref().unwrap().phase, tabdrag::Phase::Carrying { win: w3 });
        assert_eq!(
            core.sh.drag.as_ref().unwrap().grab.x,
            drag.grab.x,
            "タブの中のつかんだ位置は、最初につかんだ位置のまま (列の中の並びの位置からではない)"
        );
        assert_eq!(core.sh.parked, None);
        assert!(win(&core, w3).ui.shown && !win(&core, w3).ui.spare);
        assert!(!win(&core, w2).ui.synth_release, "w2 はボタンを押された側ではない");
        // どのタブの列の上でもない所でボタンを離す: ウィンドウはそこに残る
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(500.0, 900.0));
            s.down = false;
        }
        core.pump(&ctx);
        assert!(core.sh.drag.is_none());
        assert!(!win(&core, w3).ui.closing);
        assert_eq!(tabs_of(&core, w3), vec![b]);
        // ドラッグが終わったので、予備を 1 つだけ作り直す
        assert_eq!(core.windows.len(), 4);
        assert!(core.sh.spare.is_some());
    }

    /// 運んでいる間だけタイトル行とメニューを隠す: 切り離して隠す → 結合 (預けるので、枠を戻す。
    /// 結合先は動かさない) → 再び運ぶ (また隠す) → 何もない場所で放す (タブの列をその場に残して
    /// 上へ広げ、枠とメニューを戻す)
    #[test]
    fn chrome_hidden_insert_restores_state_and_release_expands_upward() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let _a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        let _c = add_tab(&mut core, w1);
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        core.window_mut(w2).unwrap().ui.hwnd = 20;
        let (mut core, sp) = ready_spare_window(core, &sys, &ctx, w1, 88);
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(150.0, 120.0));
            s.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(b)));
        core.pump(&ctx);
        assert_eq!(core.sh.drag.as_ref().unwrap().phase, tabdrag::Phase::Carrying { win: sp });
        assert_eq!(
            win(&core, sp).ui.chrome_hidden,
            Some(HiddenChrome { menu_pt: 28.0, inner_pt: egui::vec2(800.0, 600.0), ppp: 1.0, offset: egui::vec2(8.0, 31.0) })
        );
        assert!(!win(&core, sp).ui.deco_sent);
        // 結合する: 預けるので、枠は戻す。結合先 (w2) の位置・表示は変えない
        let n_ops = sys.0.lock().unwrap().ops.len();
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1100.0, 40.0));
        core.pump(&ctx);
        assert_eq!(core.sh.drag.as_ref().unwrap().phase, tabdrag::Phase::Inserted { target: w2 });
        assert_eq!(core.sh.parked, Some(sp));
        assert!(win(&core, sp).ui.chrome_hidden.is_none());
        assert!(win(&core, sp).ui.deco_sent, "預けたウィンドウは、枠を戻す命令を送る");
        assert!(core.sh.chrome_restore.is_empty(), "位置は戻さない (隠れるウィンドウ)");
        assert!(win(&core, w2).ui.chrome_hidden.is_none() && win(&core, w2).ui.deco_sent);
        assert!(
            !sys.0.lock().unwrap().ops[n_ops..].iter().any(|o| matches!(o, Op::Outer(..))),
            "結合では外枠を動かさない"
        );
        // 再び運ぶ (預けたウィンドウを使い回す): また隠したまま
        publish(&mut core, w2, 1000.0, 0.0);
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1020.0, 200.0));
        core.pump(&ctx);
        assert_eq!(core.sh.drag.as_ref().unwrap().phase, tabdrag::Phase::Carrying { win: sp });
        assert!(win(&core, sp).ui.chrome_hidden.is_some());
        assert!(!win(&core, sp).ui.deco_sent, "また枠を外す");
        // 何もない場所で放す。ウィンドウはいま、(900, 150)-(1700, 722) にある
        {
            let mut s = sys.0.lock().unwrap();
            s.window_rects = vec![(88, egui::Rect::from_min_max(egui::pos2(900.0, 150.0), egui::pos2(1700.0, 722.0)))];
            s.cursor = Some(egui::pos2(1300.0, 400.0));
            s.down = false;
        }
        core.pump(&ctx);
        assert!(core.sh.drag.is_none());
        assert!(win(&core, sp).ui.chrome_hidden.is_none());
        assert!(win(&core, sp).ui.deco_sent, "枠を戻す");
        assert_eq!(tabs_of(&core, sp), vec![b]);
        assert!(!win(&core, sp).ui.closing && win(&core, sp).ui.shown);
        // 上端はタイトル行 (31) とメニュー (28) のぶん上へ、下端は枠 (8) のぶんだけ下へ、左右は枠のぶん広がる
        let last = *sys.0.lock().unwrap().outers.last().unwrap();
        assert_eq!(
            last,
            (88, egui::Rect::from_min_max(egui::pos2(892.0, 91.0), egui::pos2(1708.0, 730.0)))
        );
    }

    /// 放した瞬間に OS の移動ループがまだ続いているときは、終わるまで位置を変えず待つ。
    /// 画面の作業領域の上端からはみ出すなら、大きさを変えずに下へずらして収める
    #[test]
    fn chrome_restore_waits_for_the_move_loop_and_stays_in_the_work_area() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let a = win(&core, w1).tabs[0];
        publish(&mut core, w1, 0.0, 0.0);
        core.window_mut(w1).unwrap().ui.hwnd = 55;
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(60.0, 120.0));
            s.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
        core.pump(&ctx);
        assert!(win(&core, w1).ui.chrome_hidden.is_some());
        assert_eq!(sys.0.lock().unwrap().outers.len(), 1, "隠すときの 1 回だけ");
        {
            let mut s = sys.0.lock().unwrap();
            s.in_move = true;
            s.ignore_cancel = true;
            s.window_rects = vec![(55, egui::Rect::from_min_max(egui::pos2(100.0, 20.0), egui::pos2(900.0, 592.0)))];
            s.work = Some(egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1920.0, 1040.0)));
            s.down = false;
        }
        core.pump(&ctx);
        assert!(core.sh.drag.is_none());
        assert!(win(&core, w1).ui.chrome_hidden.is_some(), "ループが終わるまで戻さない");
        assert_eq!(sys.0.lock().unwrap().outers.len(), 1);
        assert!(!sys.0.lock().unwrap().cancels.is_empty(), "取り消しを投函する");
        sys.0.lock().unwrap().in_move = false;
        core.pump(&ctx);
        assert!(win(&core, w1).ui.chrome_hidden.is_none() && win(&core, w1).ui.deco_sent);
        // 上端 20 - 28 - 31 = -39 が画面の上端 0 からはみ出す: 39 下へずらす (高さ 572 + 67 = 639 は同じ)
        let last = *sys.0.lock().unwrap().outers.last().unwrap();
        assert_eq!(
            last,
            (55, egui::Rect::from_min_max(egui::pos2(92.0, 0.0), egui::pos2(908.0, 639.0)))
        );
    }

    /// 移動ループが動いた後、ボタンを押したまま OS に取り消された (Esc): 追従も再投函もせず、
    /// その場でドラッグを終えて、枠とメニューを戻す
    #[test]
    fn os_cancelled_move_loop_with_button_down_ends_the_drag_and_restores() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let a = win(&core, w1).tabs[0];
        publish(&mut core, w1, 0.0, 0.0);
        core.window_mut(w1).unwrap().ui.hwnd = 55;
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(60.0, 120.0));
            s.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
        core.pump(&ctx);
        // 移動ループが動いた
        {
            let mut s = sys.0.lock().unwrap();
            s.in_move = true;
            s.cursor = Some(egui::pos2(300.0, 300.0));
        }
        core.pump(&ctx);
        assert!(core.sh.drag.as_ref().unwrap().native_seen);
        assert!(win(&core, w1).ui.chrome_hidden.is_some());
        // Esc で OS が取り消した (ボタンは押されたまま。ウィンドウは動き始めた場所へ戻っている)
        let (starts, moves) = {
            let mut s = sys.0.lock().unwrap();
            s.in_move = false;
            s.window_rects =
                vec![(55, egui::Rect::from_min_size(egui::pos2(0.0, 106.0), egui::vec2(800.0, 572.0)))];
            (s.starts.len(), s.moves.len())
        };
        core.pump(&ctx);
        assert!(core.sh.drag.is_none(), "ドラッグは終わる");
        assert!(win(&core, w1).ui.chrome_hidden.is_none() && win(&core, w1).ui.deco_sent);
        let s = sys.0.lock().unwrap();
        assert_eq!(s.starts.len(), starts, "再投函しない");
        assert_eq!(s.moves.len(), moves, "追従しない");
        // タブの列はその場: 内側の上端 = 隠していた上端 (106) - メニュー (28) = 78、外枠は 31 上
        assert_eq!(
            s.outers.last().unwrap().1,
            egui::Rect::from_min_max(egui::pos2(-8.0, 47.0), egui::pos2(808.0, 686.0))
        );
    }

    /// 別の DPI のモニターで放したとき: メニューの高さ・内側の大きさ・枠の太さは、
    /// 放したウィンドウのその時の DPI で求める (隠す前の内側の大きさ 800x600 点へ戻す)
    #[test]
    fn restore_uses_the_dpi_of_the_monitor_where_it_is_released() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let a = win(&core, w1).tabs[0];
        publish(&mut core, w1, 0.0, 0.0);
        core.window_mut(w1).unwrap().ui.hwnd = 55;
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(60.0, 120.0));
            s.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
        core.pump(&ctx);
        {
            let mut s = sys.0.lock().unwrap();
            // 150% のモニターへ移り、最小サイズで高さが 560 のまま縮められなかったウィンドウ
            s.window_rects =
                vec![(55, egui::Rect::from_min_size(egui::pos2(2000.0, 300.0), egui::vec2(1200.0, 560.0)))];
            s.scales = vec![(55, 1.5)];
            s.insets = vec![(55, tabdrag::Insets { left: 12.0, top: 46.0, right: 12.0, bottom: 12.0 })];
            s.down = false;
        }
        core.pump(&ctx);
        assert!(core.sh.drag.is_none() && win(&core, w1).ui.chrome_hidden.is_none());
        // 内側 1200x900、メニュー 42: 内側の上端 258、外枠の上端 212。高さは 46 + 900 + 12
        assert_eq!(
            sys.0.lock().unwrap().outers.last().unwrap().1,
            egui::Rect::from_min_size(egui::pos2(1988.0, 212.0), egui::vec2(1224.0, 958.0))
        );
    }

    /// 取り消した瞬間にカーソルが別のウィンドウのタブの列の上にあっても、結合しない
    #[test]
    fn os_cancel_over_another_windows_tab_bar_does_not_attach() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let d = win(&core, w2).tabs[0];
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 500.0);
        core.window_mut(w1).unwrap().ui.hwnd = 55;
        core.window_mut(w2).unwrap().ui.hwnd = 20;
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(60.0, 120.0));
            s.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
        core.pump(&ctx);
        {
            let mut s = sys.0.lock().unwrap();
            s.in_move = true;
            s.cursor = Some(egui::pos2(300.0, 300.0));
        }
        core.pump(&ctx);
        assert!(core.sh.drag.as_ref().unwrap().native_seen);
        // 取り消された。カーソルは w2 のタブの列 (y = 528..556) の上 (ボタンは押されたまま)
        {
            let mut s = sys.0.lock().unwrap();
            s.in_move = false;
            s.cursor = Some(egui::pos2(1100.0, 540.0));
            s.window_rects =
                vec![(55, egui::Rect::from_min_size(egui::pos2(0.0, 106.0), egui::vec2(800.0, 572.0)))];
        }
        core.pump(&ctx);
        assert!(core.sh.drag.is_none());
        assert_eq!(tabs_of(&core, w1), vec![a], "結合しない");
        assert_eq!(tabs_of(&core, w2), vec![d]);
        assert!(win(&core, w1).ui.chrome_hidden.is_none());
    }

    /// egui の表示倍率 (ズーム 1.25) を変えていても、同じモニターで放して、内側の大きさと
    /// メニューの高さ・タブの列の位置が変わらない (点 → 物理ピクセルは OS の DPI × ズーム、
    /// 枠だけ OS の DPI)
    #[test]
    fn restore_keeps_size_and_bar_with_egui_zoom() {
        let (mut core, sys, ctx) = core_with_sys();
        ctx.options_mut(|o| o.zoom_factor = 1.25);
        let w1 = core.add_window();
        let a = win(&core, w1).tabs[0];
        publish(&mut core, w1, 0.0, 0.0);
        {
            // 実効の倍率 1.25 (OS は 100%): 内側 800x600 px = 640x480 点、メニュー 28 点 = 35 px
            let w = core.window_mut(w1).unwrap();
            w.ui.hwnd = 55;
            w.ui.menu_h = 28.0;
            let g = w.ui.geom.as_mut().unwrap();
            g.ppp = 1.25;
        }
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(60.0, 120.0));
            s.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
        core.pump(&ctx);
        let h = win(&core, w1).ui.chrome_hidden.unwrap();
        assert_eq!((h.menu_pt, h.inner_pt, h.ppp), (28.0, egui::vec2(640.0, 480.0), 1.25));
        let hidden = egui::Rect::from_min_size(egui::pos2(300.0, 400.0), egui::vec2(800.0, 565.0));
        {
            let mut s = sys.0.lock().unwrap();
            s.window_rects = vec![(55, hidden)];
            s.insets = vec![(55, tabdrag::Insets { left: 8.0, top: 31.0, right: 8.0, bottom: 8.0 })];
            s.scales = vec![(55, 1.0)];
            s.down = false;
        }
        core.pump(&ctx);
        // 内側は 800x600 px (640x480 点 × 1.25)、メニューは 35 px: 内側の上端 365、外枠の上端 334
        assert_eq!(
            sys.0.lock().unwrap().outers.last().unwrap().1,
            egui::Rect::from_min_size(egui::pos2(292.0, 334.0), egui::vec2(816.0, 639.0))
        );
    }

    /// 本番と同じく、1 つのフレームの最初と最後に `pump` を呼んでも、枠を外す命令を送った
    /// フレームの中では表示しない (命令はフレームが終わってから winit に渡る)。次のフレームで表示する
    #[test]
    fn show_waits_for_the_frame_that_sent_the_decorations_command() {
        let (mut core, sys, ctx, w1, ids) = drag_ready(3);
        warm(&mut core, &ctx, w1);
        let sp = spare_of(&core).unwrap();
        sys.0.lock().unwrap().titles = vec![(88, window_title_marker(sp))];
        redeclare(&mut core, sp);
        let shared = Mutex::new(core);
        frame_of(&ctx, &shared, sp, false);
        let mut core = shared.into_inner().unwrap();
        sys.0.lock().unwrap().cursor = Some(egui::pos2(150.0, 120.0));
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(ids[1])));
        // フレームの最初の pump (切り離しが実行され、枠を外す命令が出る) と、最後の pump
        core.sh.pass_epoch += 1;
        core.pump(&ctx);
        core.pump(&ctx);
        assert!(!sys.0.lock().unwrap().ops.contains(&Op::Show(88)), "同じフレームでは表示しない");
        assert!(win(&core, sp).ui.show_pending);
        core.sh.pass_epoch += 1;
        core.pump(&ctx);
        assert!(sys.0.lock().unwrap().ops.contains(&Op::Show(88)));
        assert!(!win(&core, sp).ui.show_pending);
    }

    /// 補間 (つかんだタブをカーソルの下へ滑らせる) の途中で放したら、既存どおり、枠とメニューを
    /// タブの列をその場に残して戻す。補間は残らない
    #[test]
    fn release_during_the_glide_restores_as_usual() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let a = win(&core, w1).tabs[0];
        publish(&mut core, w1, 0.0, 0.0);
        core.window_mut(w1).unwrap().ui.hwnd = 55;
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(60.0, 120.0));
            s.down = true;
        }
        core.sh.fake_clock = Some(10.0);
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
        core.pump(&ctx);
        core.sh.fake_clock = Some(10.05); // 補間の途中
        assert!(win(&core, w1).ui.glide.is_some());
        {
            let mut s = sys.0.lock().unwrap();
            s.window_rects =
                vec![(55, egui::Rect::from_min_size(egui::pos2(100.0, 200.0), egui::vec2(800.0, 572.0)))];
            s.down = false;
        }
        core.pump(&ctx);
        assert!(core.sh.drag.is_none());
        assert!(win(&core, w1).ui.chrome_hidden.is_none() && win(&core, w1).ui.glide.is_none());
        assert!(win(&core, w1).ui.deco_sent);
        assert!(sys.0.lock().unwrap().starts.is_empty());
        assert_eq!(
            sys.0.lock().unwrap().outers.last().unwrap().1,
            egui::Rect::from_min_size(egui::pos2(92.0, 141.0), egui::vec2(816.0, 639.0))
        );
    }

    /// 補間の間 (移動ループの前) に Esc を押したら、移動ループの取り消しと同じに、結合せずに
    /// ドラッグを終えて、枠とメニューを戻す。移動ループは始めない
    #[test]
    fn esc_during_the_glide_cancels_the_drag() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let d = win(&core, w2).tabs[0];
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 500.0);
        core.window_mut(w1).unwrap().ui.hwnd = 55;
        core.window_mut(w2).unwrap().ui.hwnd = 20;
        core.sh.fake_clock = Some(10.0);
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(60.0, 120.0));
            s.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
        core.pump(&ctx);
        assert!(win(&core, w1).ui.glide.is_some());
        {
            let mut s = sys.0.lock().unwrap();
            s.esc = true; // 移動ループは無いまま
            s.cursor = Some(egui::pos2(1100.0, 540.0)); // w2 のタブの列の上
            s.window_rects =
                vec![(55, egui::Rect::from_min_size(egui::pos2(100.0, 200.0), egui::vec2(800.0, 572.0)))];
        }
        core.sh.fake_clock = Some(10.03);
        core.pump(&ctx);
        assert!(core.sh.drag.is_none(), "ドラッグは終わる");
        assert_eq!(tabs_of(&core, w1), vec![a]);
        assert_eq!(tabs_of(&core, w2), vec![d], "結合しない");
        assert!(win(&core, w1).ui.chrome_hidden.is_none() && win(&core, w1).ui.deco_sent);
        assert!(sys.0.lock().unwrap().starts.is_empty());
    }

    /// 補間が終わる直前に押した Esc も取りこぼさない: 最後の pump (95ms) の後、次の pump (103ms =
    /// 補間の完了) の時点で Esc が押されていれば、補間の完了・結合の判定より先に取り消す
    #[test]
    fn esc_just_before_the_glide_ends_still_cancels_without_attaching() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let d = win(&core, w2).tabs[0];
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 500.0);
        core.window_mut(w1).unwrap().ui.hwnd = 55;
        core.window_mut(w2).unwrap().ui.hwnd = 20;
        core.sh.fake_clock = Some(10.0);
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(60.0, 120.0));
            s.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
        core.pump(&ctx);
        core.sh.fake_clock = Some(10.095);
        core.pump(&ctx);
        assert!(core.sh.drag.is_some() && win(&core, w1).ui.glide.is_some());
        {
            let mut s = sys.0.lock().unwrap();
            s.esc = true;
            s.cursor = Some(egui::pos2(1100.0, 540.0)); // w2 のタブの列の上
            s.window_rects =
                vec![(55, egui::Rect::from_min_size(egui::pos2(100.0, 200.0), egui::vec2(800.0, 572.0)))];
        }
        core.sh.fake_clock = Some(10.103);
        core.pump(&ctx);
        assert!(core.sh.drag.is_none());
        assert_eq!(tabs_of(&core, w1), vec![a]);
        assert_eq!(tabs_of(&core, w2), vec![d], "結合しない");
        assert!(win(&core, w1).ui.chrome_hidden.is_none());
        assert!(sys.0.lock().unwrap().starts.is_empty());
    }

    /// 運搬ウィンドウを 1 枚つかんで、補間が終わるまで進めた状態 (移動ループは始まる前)。
    /// `w2` のタブの列は y = 528..556 (x = 1000 から)
    fn carrying_whole_window() -> (Core, FakeSys, egui::Context, WindowId, WindowId, u64, u64) {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let d = win(&core, w2).tabs[0];
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 500.0);
        core.window_mut(w1).unwrap().ui.hwnd = 55;
        core.window_mut(w2).unwrap().ui.hwnd = 20;
        core.sh.fake_clock = Some(10.0);
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(60.0, 120.0));
            s.down = true;
            s.window_rects =
                vec![(55, egui::Rect::from_min_size(egui::pos2(100.0, 200.0), egui::vec2(800.0, 572.0)))];
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
        core.pump(&ctx);
        (core, sys, ctx, w1, w2, a, d)
    }

    fn esc_event_input() -> egui::RawInput {
        egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        }
    }

    /// pump の間に押して離された Esc (`escape_down` は偽) も、入力イベントとして記録され、
    /// 次の tick で一度だけ消費されて、結合せずに取り消す。前のドラッグの Esc は持ち越さない
    #[test]
    fn esc_event_between_pumps_cancels_without_attaching() {
        let (mut core, sys, ctx, w1, w2, a, d) = carrying_whole_window();
        // w2 (運搬ウィンドウ以外) が Esc を受け取った
        core.with_window(w2, |c| c.raw_input_hook(&ctx, &mut esc_event_input()));
        assert!(core.sh.esc_seen);
        {
            let mut s = sys.0.lock().unwrap();
            s.esc = false;
            s.cursor = Some(egui::pos2(1100.0, 540.0)); // w2 のタブの列の上
        }
        core.sh.fake_clock = Some(10.2); // 補間は終わっている
        core.pump(&ctx);
        assert!(core.sh.drag.is_none() && !core.sh.esc_seen);
        assert_eq!(tabs_of(&core, w1), vec![a]);
        assert_eq!(tabs_of(&core, w2), vec![d], "結合しない");
        assert!(win(&core, w1).ui.chrome_hidden.is_none());
        // ドラッグが無いときの Esc は記録しない。新しいドラッグの開始でも消える
        core.with_window(w2, |c| c.raw_input_hook(&ctx, &mut esc_event_input()));
        assert!(!core.sh.esc_seen);
        core.sh.esc_seen = true;
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(60.0, 120.0));
            s.down = true;
        }
        let a2 = win(&core, w1).tabs[0];
        core.pump(&ctx); // 復元を済ませる
        publish(&mut core, w1, 0.0, 0.0);
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a2)));
        core.pump(&ctx);
        assert!(core.sh.drag.is_some(), "前の Esc は持ち越さない");
    }

    /// 移動ループの開始を投函した直後 (まだ観測していない) に Esc で取り消すと、同じウィンドウへ
    /// 取り消しを投函して、後から OS の移動だけが始まらないようにする
    #[test]
    fn esc_after_posting_the_move_loop_start_cancels_it() {
        let (mut core, sys, ctx, w1, _w2, _a, _d) = carrying_whole_window();
        core.sh.fake_clock = Some(10.2);
        core.pump(&ctx); // 補間が終わり、移動ループの開始を投函する
        assert_eq!(sys.0.lock().unwrap().starts, vec![55]);
        assert!(!core.sh.drag.as_ref().unwrap().native_seen);
        assert!(sys.0.lock().unwrap().cancels.is_empty());
        sys.0.lock().unwrap().esc = true;
        core.pump(&ctx);
        assert!(core.sh.drag.is_none());
        assert_eq!(sys.0.lock().unwrap().cancels, vec![55], "開始 → 取り消しの順に投函する");
        assert!(win(&core, w1).ui.chrome_hidden.is_none());
    }

    fn primary_release_event() -> egui::Event {
        egui::Event::PointerButton {
            pos: egui::Pos2::ZERO,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        }
    }

    /// 同じ入力に「ボタンの解放 → Esc」の順で届いたら、ドロップが先に確定する (Esc は取り消しでない)。
    /// 「Esc → 解放」なら取り消し
    #[test]
    fn esc_after_the_release_in_the_same_input_does_not_cancel_the_drop() {
        let (mut core, sys, ctx, w1, w2, a, _d) = carrying_whole_window();
        let mut raw = esc_event_input();
        raw.events.insert(0, primary_release_event());
        core.with_window(w2, |c| c.raw_input_hook(&ctx, &mut raw));
        assert!(!core.sh.esc_seen, "解放が先: 取り消しとして記録しない");
        assert_eq!(raw.events.len(), 2, "Esc は通常どおり渡す");
        {
            let mut s = sys.0.lock().unwrap();
            s.down = false;
            s.cursor = Some(egui::pos2(1100.0, 540.0)); // w2 のタブの列の上
        }
        core.sh.fake_clock = Some(10.2);
        core.pump(&ctx);
        assert!(core.sh.drag.is_none());
        // 入力の反映待ち (in_flight) で断られた結合は、反映が済んでから実行される
        core.window_mut(w2).unwrap().ui.in_flight = false;
        core.pump(&ctx);
        assert_eq!(tabs_of(&core, w2).len(), 2, "ドロップは成立する: {a}");
        assert!(tabs_of(&core, w1).is_empty());
        // Esc → 解放 は、取り消し
        let (mut core, _sys, ctx, _w1, w2, _a, _d) = carrying_whole_window();
        let mut raw = esc_event_input();
        raw.events.push(primary_release_event());
        core.with_window(w2, |c| c.raw_input_hook(&ctx, &mut raw));
        assert!(core.sh.esc_seen);
        assert_eq!(raw.events.len(), 1, "取り消しに使った Esc は渡さない");
    }

    /// ポーリングで取り消した Esc の押下イベントが、あとからエディタに届いても渡さない。
    /// Esc が離されたら、次の独立した Esc は通常どおり渡す
    #[test]
    fn polled_cancel_consumes_the_same_esc_press() {
        let (mut core, sys, ctx, _w1, w2, _a, _d) = carrying_whole_window();
        core.sh.fake_clock = Some(10.2);
        sys.0.lock().unwrap().esc = true;
        core.pump(&ctx);
        assert!(core.sh.drag.is_none() && core.sh.esc_consumed);
        // 同じ Esc (押しっぱなしの繰り返しも) は渡さない
        let mut raw = esc_event_input();
        raw.events.push(raw.events[0].clone());
        core.with_window(w2, |c| c.raw_input_hook(&ctx, &mut raw));
        assert!(raw.events.is_empty());
        assert!(core.sh.esc_consumed, "まだ押されている");
        // 離された: 解放を見て消費済みを解く。その後の Esc は渡す
        sys.0.lock().unwrap().esc = false;
        let mut raw = egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        };
        core.with_window(w2, |c| c.raw_input_hook(&ctx, &mut raw));
        assert!(!core.sh.esc_consumed);
        let mut raw = esc_event_input();
        core.with_window(w2, |c| c.raw_input_hook(&ctx, &mut raw));
        assert_eq!(raw.events.len(), 1, "独立した Esc は通す");
        // 解放のイベントが来なくても、押されていない入力で解ける
        core.sh.esc_consumed = true;
        let mut raw = egui::RawInput::default();
        core.with_window(w2, |c| c.raw_input_hook(&ctx, &mut raw));
        assert!(!core.sh.esc_consumed);
    }

    /// 入力イベントで取り消した Esc を押し続けても (キーリピート)、離されるまで渡さない。
    /// 離された (解放のイベント) あとの、独立した Esc は通常どおり渡す
    #[test]
    fn event_cancelled_esc_repeats_are_not_passed_until_release() {
        let (mut core, sys, ctx, _w1, w2, _a, _d) = carrying_whole_window();
        sys.0.lock().unwrap().esc = true; // まだ押されている
        let mut raw = esc_event_input();
        core.with_window(w2, |c| c.raw_input_hook(&ctx, &mut raw));
        assert!(raw.events.is_empty() && core.sh.esc_consumed);
        core.sh.drag = None; // 取り消しでドラッグは終わった
        let mut raw = esc_event_input();
        core.with_window(w2, |c| c.raw_input_hook(&ctx, &mut raw));
        assert!(raw.events.is_empty(), "リピートは渡さない");
        let mut raw = egui::RawInput {
            events: vec![egui::Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        };
        core.with_window(w2, |c| c.raw_input_hook(&ctx, &mut raw));
        assert!(!core.sh.esc_consumed);
        let mut raw = esc_event_input();
        core.with_window(w2, |c| c.raw_input_hook(&ctx, &mut raw));
        assert_eq!(raw.events.len(), 1, "独立した Esc は通す");
        // 押して離すまでが同じ入力なら、抑止は残さない
        let (mut core, _sys, ctx, _w1, w2, _a, _d) = carrying_whole_window();
        let mut raw = esc_event_input();
        raw.events.push(egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: false,
            repeat: false,
            modifiers: Modifiers::NONE,
        });
        core.with_window(w2, |c| c.raw_input_hook(&ctx, &mut raw));
        assert!(core.sh.esc_seen && !core.sh.esc_consumed);
    }

    /// 再試行 (偶数回目) も、直接の `start_move_loop` を投函する (egui の `StartDrag` は使わない)。
    /// その直後に Esc で取り消すと、取り消しを投函する
    #[test]
    fn retried_move_loop_start_is_direct_and_cancellable() {
        let (mut core, sys, ctx, _w1, _w2, _a, _d) = carrying_whole_window();
        core.sh.fake_clock = Some(10.2);
        core.pump(&ctx);
        core.sh.fake_clock = Some(10.3); // 50ms 以上たった: 2 回目の試行
        core.pump(&ctx);
        assert_eq!(core.sh.drag.as_ref().unwrap().native_attempts, 2);
        assert_eq!(sys.0.lock().unwrap().starts, vec![55, 55], "2 回目も直接の投函");
        sys.0.lock().unwrap().esc = true;
        core.pump(&ctx);
        assert!(core.sh.drag.is_none());
        assert_eq!(sys.0.lock().unwrap().cancels, vec![55]);
    }

    /// Esc を押してからボタンを放すまでが、同じ pump の間に収まっても、結合せずに取り消す
    #[test]
    fn esc_event_and_button_release_in_the_same_gap_does_not_attach() {
        let (mut core, sys, ctx, w1, w2, a, d) = carrying_whole_window();
        core.sh.fake_clock = Some(10.2);
        core.with_window(w2, |c| c.raw_input_hook(&ctx, &mut esc_event_input()));
        {
            let mut s = sys.0.lock().unwrap();
            s.esc = false;
            s.down = false; // 放した
            s.cursor = Some(egui::pos2(1100.0, 540.0)); // w2 のタブの列の上
        }
        core.pump(&ctx);
        assert!(core.sh.drag.is_none());
        assert_eq!(tabs_of(&core, w1), vec![a]);
        assert_eq!(tabs_of(&core, w2), vec![d], "結合しない");
        assert!(win(&core, w1).ui.chrome_hidden.is_none());
    }

    /// ドラッグを取り消す Esc は、通常のショートカット (検索バーを閉じる) には渡さない。
    /// ドラッグが無いとき・移動ループが動いているときは、従来どおり渡す
    #[test]
    fn esc_that_cancels_the_drag_is_not_passed_on() {
        let (mut core, sys, ctx, _w1, w2, _a, _d) = carrying_whole_window();
        let mut raw = esc_event_input();
        core.with_window(w2, |c| c.raw_input_hook(&ctx, &mut raw));
        assert!(raw.events.is_empty(), "取り消しに使った Esc は渡さない");
        assert!(core.sh.esc_seen);
        // 移動ループが動いている間の Esc は、OS が取り消す: 渡す
        // (押しっぱなしのリピートの抑止は、いったん解く)
        core.sh.esc_consumed = false;
        sys.0.lock().unwrap().in_move = true;
        let mut raw = esc_event_input();
        core.with_window(w2, |c| c.raw_input_hook(&ctx, &mut raw));
        assert_eq!(raw.events.len(), 1);
        // ドラッグが無いとき
        core.sh.drag = None;
        sys.0.lock().unwrap().in_move = false;
        let mut raw = esc_event_input();
        core.with_window(w2, |c| c.raw_input_hook(&ctx, &mut raw));
        assert_eq!(raw.events.len(), 1);
    }

    /// 開始を投函した直後に別のウィンドウへ結合したときも、取り消しを投函する。
    /// 放したときも同じ。開始が観測済みで終わっているときは投函しない
    #[test]
    fn pending_move_loop_start_is_cancelled_on_attach_and_release() {
        let (mut core, sys, ctx, _w1, w2, a, _d) = carrying_whole_window();
        core.sh.fake_clock = Some(10.2);
        core.pump(&ctx);
        assert_eq!(sys.0.lock().unwrap().starts, vec![55]);
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1100.0, 540.0));
        core.pump(&ctx);
        assert_eq!(tabs_of(&core, w2).len(), 2, "結合した: {:?}", a);
        assert_eq!(sys.0.lock().unwrap().cancels, vec![55]);
        // 放したとき (別のドラッグ)
        let (mut core, sys, ctx, _w1, _w2, _a, _d) = carrying_whole_window();
        core.sh.fake_clock = Some(10.2);
        core.pump(&ctx);
        sys.0.lock().unwrap().down = false;
        core.pump(&ctx);
        assert_eq!(sys.0.lock().unwrap().cancels, vec![55]);
        // 開始が観測され、ループが終わってから放した: 投函しない
        let (mut core, sys, ctx, _w1, _w2, _a, _d) = carrying_whole_window();
        core.sh.fake_clock = Some(10.2);
        core.pump(&ctx);
        sys.0.lock().unwrap().in_move = true;
        core.pump(&ctx);
        {
            let mut s = sys.0.lock().unwrap();
            s.in_move = false;
            s.down = false;
        }
        core.pump(&ctx);
        assert!(sys.0.lock().unwrap().cancels.is_empty());
    }

    /// 結合できないタブの列 (別のウィンドウに確認の画面が出ている) の上でも、補間中のウィンドウは
    /// カーソルに追従し続ける (列を出た瞬間に跳ばない)。ドラッグは続く
    #[test]
    fn glide_keeps_following_over_a_bar_that_cannot_accept() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 500.0);
        core.window_mut(w1).unwrap().ui.hwnd = 55;
        core.window_mut(w2).unwrap().ui.hwnd = 20;
        core.window_mut(w2).unwrap().ui.modals.push_back(Modal::ConfirmExit);
        core.sh.fake_clock = Some(10.0);
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(60.0, 120.0));
            s.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
        core.pump(&ctx);
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1100.0, 540.0)); // w2 のタブの列の上
        core.sh.fake_clock = Some(10.05);
        core.pump(&ctx);
        assert!(core.sh.drag.is_some(), "結合できないので、ドラッグは続く");
        assert_eq!(tabs_of(&core, w1), vec![a]);
        let grab = core.sh.drag.as_ref().unwrap().grab;
        assert!((grab.y - (92.0 - 78.0 * 0.875)).abs() < 0.01, "補間は進む");
        assert_eq!(
            sys.0.lock().unwrap().moves.last(),
            Some(&(55, (1100.0 - grab.x).round() as i32, (540.0 - grab.y).round() as i32)),
            "同じフレームでも追従する"
        );
        assert!(sys.0.lock().unwrap().starts.is_empty());
    }

    /// 運んでいる途中の終了は、枠とメニューを戻す (終了が取り消されても、隠れたまま残らない)
    #[test]
    fn exit_all_while_carrying_restores_the_chrome() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let a = win(&core, w1).tabs[0];
        publish(&mut core, w1, 0.0, 0.0);
        core.window_mut(w1).unwrap().ui.hwnd = 55;
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(60.0, 120.0));
            s.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
        core.pump(&ctx);
        assert!(win(&core, w1).ui.chrome_hidden.is_some());
        core.sh.requests.push(Request::ExitAll);
        core.pump(&ctx);
        assert!(core.sh.drag.is_none());
        assert!(win(&core, w1).ui.chrome_hidden.is_none());
    }

    /// 最大化したウィンドウをタブごと運ぶときは、元に戻したときの大きさにして、タイトル行と
    /// メニューを隠し、つかんだタブがカーソルの下に来るように置く
    #[test]
    fn maximized_window_is_unmaximized_and_carried() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let a = win(&core, w1).tabs[0];
        publish(&mut core, w1, 0.0, 0.0);
        core.window_mut(w1).unwrap().ui.hwnd = 55;
        core.window_mut(w1).unwrap().ui.maximized = true;
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(60.0, 120.0));
            s.down = true;
        }
        sys.0.lock().unwrap().normal_rects =
            vec![(55, egui::Rect::from_min_size(egui::pos2(300.0, 200.0), egui::vec2(616.0, 439.0)))];
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
        core.pump(&ctx);
        assert!(win(&core, w1).ui.chrome_hidden.is_some());
        let s = sys.0.lock().unwrap();
        assert_eq!(s.unmaximized, vec![55]);
        // 内側 600x400 (外枠 616x439 から枠 8+8・31+8 を引く)、メニュー 28 を除いた高さ
        // 1 つ目のタブ (4..104) の 56 の位置をつかんで、タブの列 (28..56 の中央 42 = 隠すと 14) にカーソル
        let want = egui::Rect::from_min_size(egui::pos2(60.0 - 56.0 - 4.0, 120.0 - 14.0), egui::vec2(600.0, 372.0));
        assert_eq!(s.outers.last().unwrap().1, want);
        assert_eq!(s.ops.iter().position(|o| *o == Op::Unmaximize(55)), Some(0), "先に元に戻す");
        drop(s);
        assert_eq!(core.sh.drag.as_ref().unwrap().grab, egui::vec2(60.0, 14.0));
        assert!(!win(&core, w1).ui.maximized);
        // Esc で取り消すと、元に戻した大きさへ置き、枠を戻してから最大化し直す
        sys.0.lock().unwrap().esc = true;
        core.pump(&ctx);
        assert!(core.sh.drag.is_none());
        assert!(win(&core, w1).ui.chrome_hidden.is_none());
        assert_eq!(
            sys.0.lock().unwrap().outers.last().unwrap().1,
            egui::Rect::from_min_size(egui::pos2(300.0, 200.0), egui::vec2(616.0, 439.0)),
            "元に戻したときの位置・大きさへ置いてから"
        );
        assert!(win(&core, w1).ui.deco_sent);
        assert!(!win(&core, w1).ui.maximize_pending, "枠を戻す命令の後に最大化を送った");
    }

    /// 最大化しているウィンドウからタブを切り離すと、新しいウィンドウは標準の大きさ
    #[test]
    fn tab_torn_from_maximized_window_gets_the_normal_size() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let b = add_tab(&mut core, w1);
        publish(&mut core, w1, 0.0, 0.0);
        core.window_mut(w1).unwrap().ui.hwnd = 55;
        core.window_mut(w1).unwrap().ui.maximized = true;
        let (mut core, _w3) = ready_spare_window(core, &sys, &ctx, w1, 77);
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(150.0, 120.0));
            s.down = true;
            s.normal_rects = vec![(55, egui::Rect::from_min_size(egui::pos2(300.0, 200.0), egui::vec2(616.0, 439.0)))];
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(b)));
        core.pump(&ctx);
        let s = sys.0.lock().unwrap();
        let (h, r) = *s.outers.last().unwrap();
        assert_eq!(h, 77);
        assert_eq!(r.size(), egui::vec2(600.0, 372.0), "最大化した大きさ (800x600) ではない");
        assert!(s.unmaximized.is_empty(), "元のウィンドウは最大化のまま");
    }

    /// メニューを描かないと、タブの列は、メニューの高さのぶん上へ上がる
    /// (隠したウィンドウのタブの列がウィンドウの一番上に来る)
    #[test]
    fn hiding_the_menu_moves_the_tab_bar_up_by_the_menu_height() {
        let (mut core, _, ctx) = core_with_sys();
        let w1 = core.add_window();
        let frame = |core: &mut Core| {
            let vid = window_viewport_id(w1);
            for t in 0..3 {
                let mut raw = egui::RawInput {
                    viewport_id: vid,
                    time: Some(1.0 + t as f64),
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
                    ..Default::default()
                };
                raw.viewports.clear();
                raw.viewports.insert(vid, egui::ViewportInfo::default());
                let _ = ctx.run(raw, |ctx| {
                    core.with_window(w1, |c| c.update_ui(ctx, 0));
                });
            }
        };
        frame(&mut core);
        let shown = win(&core, w1).ui.bar_local.unwrap();
        let menu_h = win(&core, w1).ui.menu_h;
        assert!(menu_h > 10.0, "メニューの高さを測っている: {menu_h}");
        core.window_mut(w1).unwrap().ui.chrome_hidden =
            Some(HiddenChrome { menu_pt: menu_h, inner_pt: egui::vec2(800.0, 600.0), ppp: 1.0, offset: egui::vec2(8.0, 31.0) });
        frame(&mut core);
        let hidden = win(&core, w1).ui.bar_local.unwrap();
        assert!((shown.top() - hidden.top() - menu_h).abs() < 0.01, "{shown:?} {hidden:?} {menu_h}");
        assert_eq!(win(&core, w1).ui.menu_h, menu_h, "隠している間は測り直さない");
    }

    #[test]
    fn drag_single_tab_window_moves_whole_window_and_reattaches_on_release() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let d = win(&core, w2).tabs[0];
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        core.window_mut(w1).unwrap().ui.hwnd = 55;
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(60.0, 120.0));
            s.down = true;
        }
        core.sh.fake_clock = Some(10.0); // 補間の時刻を固定する
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
        core.pump(&ctx);
        assert_eq!(core.windows.len(), 2, "新しいウィンドウは作らない");
        assert_eq!(
            core.sh.drag.as_ref().unwrap().phase,
            tabdrag::Phase::Carrying { win: w1 }
        );
        // タイトル行とメニューを隠す: 外枠は、タブの列を画面上で動かさない位置 (内側の上端 + メニュー 28)
        // から始まる。つかんだタブ (x = 4..104、タブの中の 56 の所) が、列の中央 (高さ 14) で
        // カーソルの下に来る最終の位置へは、約 0.1 秒かけて滑らせる
        assert_eq!(
            sys.0.lock().unwrap().ops[0],
            Op::Outer(55, 0, 28, 800, 572)
        );
        assert_eq!(core.sh.drag.as_ref().unwrap().grab, egui::vec2(60.0, 92.0), "始めは動かさない位置");
        assert!(win(&core, w1).ui.glide.is_some());
        assert!(win(&core, w1).ui.chrome_hidden.is_some());
        // 補間の間も、カーソルには付いてくる。移動ループは始めない (50ms: イーズアウトで 87.5% 進む)
        sys.0.lock().unwrap().cursor = Some(egui::pos2(500.0, 500.0));
        core.sh.fake_clock = Some(10.05);
        core.pump(&ctx);
        let mid = core.sh.drag.as_ref().unwrap().grab;
        assert!((mid.y - (92.0 - 78.0 * 0.875)).abs() < 0.01, "{mid:?}");
        assert_eq!(
            sys.0.lock().unwrap().moves.last(),
            Some(&(55, (500.0 - mid.x).round() as i32, (500.0 - mid.y).round() as i32))
        );
        assert!(sys.0.lock().unwrap().starts.is_empty(), "補間の間は移動ループを始めない");
        // 補間が終わった: つかんだタブがカーソルの下に来て、移動ループを始める
        core.sh.fake_clock = Some(10.1); // 100ms
        core.pump(&ctx);
        assert_eq!(core.sh.drag.as_ref().unwrap().grab, egui::vec2(60.0, 14.0));
        assert!(win(&core, w1).ui.glide.is_none());
        {
            // 追従した後のタブの矩形が、カーソルを含む
            let g = tabdrag::follow_target(egui::pos2(500.0, 500.0), core.sh.drag.as_ref().unwrap().grab);
            let tab = egui::Rect::from_min_size(
                egui::pos2(g.0 as f32 + 4.0, g.1 as f32),
                egui::vec2(100.0, 28.0),
            );
            assert!(tab.contains(egui::pos2(500.0, 500.0)), "{tab:?}");
        }
        assert_eq!(sys.0.lock().unwrap().moves.last(), Some(&(55, 500 - 60, 500 - 14)));
        assert_eq!(sys.0.lock().unwrap().starts, vec![55], "補間の後に移動ループを始める");
        // ウィンドウ 2 のタブの列の上でボタンを離す: 取り込まれる (離した瞬間も判定する)
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(1020.0, 40.0));
            s.down = false;
        }
        core.pump(&ctx);
        assert!(core.sh.drag.is_none());
        assert_eq!(tabs_of(&core, w2), vec![a, d]);
        assert_eq!(win(&core, w2).ui.active, 0, "離したら、そのタブが選択される");
        // 元のウィンドウは、壊さずに隠して、予備になる (予備が他に無いので)
        assert!(!win(&core, w1).ui.closing);
        assert!(win(&core, w1).ui.spare && win(&core, w1).tabs.is_empty());
        assert_eq!(core.sh.spare, Some(w1));
        assert_eq!(core.sh.parked, None);
        assert_eq!(sys.0.lock().unwrap().hides, vec![55]);
    }

    #[test]
    fn reattach_during_native_move_loop_cancels_it_and_parks_the_window() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        core.window_mut(w1).unwrap().ui.hwnd = 55;
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(60.0, 120.0));
            s.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
        core.pump(&ctx);
        sys.0.lock().unwrap().in_move = true; // OS の移動ループが動いている
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1020.0, 40.0));
        core.pump(&ctx);
        assert_eq!(tabs_of(&core, w2).len(), 2);
        // 先にループを終わらせて (取り消しを投函して)、アクティブにせずに隠す。壊さない
        assert_eq!(sys.0.lock().unwrap().cancels, vec![55]);
        assert_eq!(sys.0.lock().unwrap().hides, vec![55]);
        let ops = sys.0.lock().unwrap().ops.clone();
        let pos = |op: Op| ops.iter().position(|o| *o == op).unwrap();
        assert!(ops.contains(&Op::Hide(55)));
        assert!(pos(Op::Hide(55)) > 0);
        assert!(!win(&core, w1).ui.closing);
        assert_eq!(core.sh.parked, Some(w1));
        assert!(core.sh.dying.is_empty());
        // ボタンを離して、ドラッグが終わるまでは、預かったまま
        core.pump(&ctx);
        assert_eq!(core.sh.parked, Some(w1));
        sys.0.lock().unwrap().down = false;
        core.pump(&ctx);
        assert!(core.sh.drag.is_none());
        assert_eq!(core.sh.parked, None);
        assert_eq!(core.sh.spare, Some(w1), "予備になる");
        assert!(!win(&core, w1).ui.closing);
    }

    /// 切り離したウィンドウ (ボタンを押された側) の egui へ、離した通知を 1 回だけ差し込む
    #[test]
    fn synth_release_is_injected_once() {
        let (mut core, _, ctx) = core_with_sys();
        let w1 = core.add_window();
        core.window_mut(w1).unwrap().ui.synth_release = true;
        core.window_mut(w1).unwrap().ui.pointer_pos = Some(egui::pos2(12.0, 34.0));
        let released = |raw: &egui::RawInput| {
            raw.events.iter().any(|e| {
                matches!(
                    e,
                    egui::Event::PointerButton {
                        pressed: false,
                        pos,
                        ..
                    } if *pos == egui::pos2(12.0, 34.0)
                )
            })
        };
        let mut raw = egui::RawInput::default();
        core.with_window(w1, |c| c.raw_input_hook(&ctx, &mut raw));
        assert!(released(&raw));
        let mut raw = egui::RawInput::default();
        core.with_window(w1, |c| c.raw_input_hook(&ctx, &mut raw));
        assert!(!released(&raw), "2 回目は差し込まない");
    }

    /// 切り離しは、ボタンがもう離されている・カーソルが取れないときは何もしない
    #[test]
    fn tear_off_needs_a_pressed_button() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let _ = add_tab(&mut core, w1);
        let b = win(&core, w1).tabs[1];
        publish(&mut core, w1, 0.0, 0.0);
        sys.0.lock().unwrap().cursor = Some(egui::pos2(150.0, 120.0));
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(b)));
        core.pump(&ctx);
        assert_eq!(core.windows.len(), 1);
        assert!(core.sh.drag.is_none());
    }

    // ---- レビュー指摘の修正の確認 ----

    /// 文書を 1 文字編集して未保存にする (ウィンドウの先頭のタブ)
    fn dirty_edit(core: &mut Core, wid: WindowId) {
        core.with_window(wid, |c| {
            c.docs[0].text.push('x');
            c.docs[0].edited();
            c.docs[0].update_dirty();
        });
    }

    /// 「すべて終了」の確認の間に、確認されていないウィンドウで編集した文書も、閉じる前に確認する
    #[test]
    fn exit_all_asks_window_edited_during_confirmation() {
        let (mut core, _, ctx) = core_with_sys();
        let w1 = core.add_window(); // 未保存
        let w2 = core.add_window(); // 開始時は保存済み
        dirty_edit(&mut core, w1);
        core.with_window(w1, |c| c.run(&ctx, Action::Exit));
        core.pump(&ctx);
        assert!(matches!(win(&core, w1).ui.modals.front(), Some(Modal::ConfirmExit)));
        assert!(win(&core, w2).ui.modals.is_empty());
        // 確認を開いたまま、ウィンドウ 2 を編集する
        dirty_edit(&mut core, w2);
        core.with_window(w1, |c| c.run(&ctx, Action::ExitNow));
        core.pump(&ctx);
        assert!(core.windows.iter().all(|w| !w.ui.closing), "確認なしでは閉じない");
        assert!(matches!(win(&core, w2).ui.modals.front(), Some(Modal::ConfirmExit)));
        // ウィンドウ 2 のキャンセル: 何も閉じない
        core.with_window(w2, |c| c.run(&ctx, Action::DismissModal));
        core.pump(&ctx);
        assert!(core.sh.exit.is_none());
        assert!(core.windows.iter().all(|w| !w.ui.closing));
        // もう一度: 今度は両方「保存せずに終了」
        core.with_window(w1, |c| c.run(&ctx, Action::Exit));
        core.pump(&ctx);
        core.with_window(w1, |c| c.run(&ctx, Action::ExitNow));
        core.pump(&ctx);
        core.with_window(w2, |c| c.run(&ctx, Action::ExitNow));
        core.pump(&ctx);
        assert!(core.windows.iter().all(|w| w.ui.closing && w.ui.allow_exit));
    }

    /// 答え済みの文書を、答えた後に編集し直したら、改めて確認する
    #[test]
    fn exit_all_asks_again_for_document_edited_after_approval() {
        let (mut core, _, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        dirty_edit(&mut core, w1);
        dirty_edit(&mut core, w2);
        core.with_window(w1, |c| c.run(&ctx, Action::Exit));
        core.pump(&ctx);
        core.with_window(w1, |c| c.run(&ctx, Action::ExitNow)); // ウィンドウ 1: 答え済み
        core.pump(&ctx);
        assert!(matches!(win(&core, w2).ui.modals.front(), Some(Modal::ConfirmExit)));
        dirty_edit(&mut core, w1); // 答えた後に編集し直す
        core.with_window(w2, |c| c.run(&ctx, Action::ExitNow));
        core.pump(&ctx);
        assert!(core.windows.iter().all(|w| !w.ui.closing), "まだ閉じない");
        assert!(matches!(win(&core, w1).ui.modals.front(), Some(Modal::ConfirmExit)));
        assert!(!win(&core, w1).ui.exit_ok);
        core.with_window(w1, |c| c.run(&ctx, Action::ExitNow));
        core.pump(&ctx);
        assert!(core.windows.iter().all(|w| w.ui.closing));
    }

    /// ホストの 1 フレーム (ROOT の viewport)。`close` は ROOT の閉じる通知を付ける
    fn host_run(ctx: &egui::Context, core: &mut Core, close: bool) -> (egui::FullOutput, bool) {
        let mut raw = egui::RawInput {
            viewport_id: egui::ViewportId::ROOT,
            time: Some(1.0),
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1.0, 1.0))),
            ..Default::default()
        };
        raw.viewports.clear();
        let mut info = egui::ViewportInfo::default();
        if close {
            info.events.push(egui::ViewportEvent::Close);
        }
        raw.viewports.insert(egui::ViewportId::ROOT, info);
        let mut alive = true;
        let out = ctx.run(raw, |ctx| alive = host_frame(core, ctx));
        (out, alive)
    }

    fn root_cmds(out: &egui::FullOutput) -> Vec<&ViewportCommand> {
        out.viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|o| o.commands.iter().collect())
            .unwrap_or_default()
    }

    /// 最後のエディタのウィンドウを閉じた後、ROOT の閉じる通知を取り消さない (プロセスが終わる)
    #[test]
    fn host_does_not_cancel_its_own_close_after_last_window() {
        let (mut core, _, ctx) = core_with_sys();
        let w1 = core.add_window();
        let (out, alive) = host_run(&ctx, &mut core, false);
        assert!(alive && !root_cmds(&out).iter().any(|c| matches!(c, ViewportCommand::Close)));
        // 未編集の最後のウィンドウを閉じる
        core.with_window(w1, |c| c.close_window(&ctx));
        let (out, alive) = host_run(&ctx, &mut core, false);
        assert!(!alive && core.windows.is_empty());
        let cmds = root_cmds(&out);
        assert_eq!(cmds.iter().filter(|c| matches!(c, ViewportCommand::Close)).count(), 1);
        assert!(!cmds.iter().any(|c| matches!(c, ViewportCommand::CancelClose)));
        // eframe が返す、ROOT の閉じる通知: 取り消さず、もう一度 Close も送らない
        let (out, alive) = host_run(&ctx, &mut core, true);
        assert!(!alive);
        let cmds = root_cmds(&out);
        assert!(!cmds.iter().any(|c| matches!(c, ViewportCommand::CancelClose)), "{cmds:?}");
        assert!(!cmds.iter().any(|c| matches!(c, ViewportCommand::Close)));
    }

    // ---- 見張り (見えるウィンドウが無いまま残らない) ----

    /// 時計を `secs` 秒進める (起動時刻を過去へずらす)
    fn advance(core: &mut Core, secs: f64) {
        core.sh.t0 -= std::time::Duration::from_secs_f64(secs);
    }

    /// ハンドル (77) が分かっている、タブのある本物のウィンドウ
    fn real_window(core: &mut Core) -> WindowId {
        let w = core.add_window();
        core.window_mut(w).unwrap().ui.hwnd = 77;
        w
    }

    /// ROOT へ送った `Close` の数 (`CancelClose` は決して送らないことも確かめる)
    fn root_close_count(out: &egui::FullOutput) -> usize {
        let cmds = root_cmds(out);
        assert!(!cmds.iter().any(|c| matches!(c, ViewportCommand::CancelClose)), "{cmds:?}");
        cmds.iter().filter(|c| matches!(c, ViewportCommand::Close)).count()
    }

    /// 見えていたウィンドウが見えなくなり (猶予も過ぎ)、3 秒続くと終わる
    #[test]
    fn watchdog_fires_after_3s_when_no_window_is_visible() {
        let (mut core, sys, ctx) = core_with_sys();
        sys.0.lock().unwrap().visible = vec![77];
        real_window(&mut core);
        let (_, alive) = host_run(&ctx, &mut core, false);
        assert!(alive && core.sh.wd_seen_real);
        sys.0.lock().unwrap().visible.clear();
        advance(&mut core, 2.5);
        assert!(host_run(&ctx, &mut core, false).1, "ここから計時");
        advance(&mut core, 2.9);
        let (out, alive) = host_run(&ctx, &mut core, false);
        assert!(alive, "3 秒に満たない");
        assert_eq!(root_close_count(&out), 0);
        advance(&mut core, 0.2);
        let (out, alive) = host_run(&ctx, &mut core, false);
        assert!(!alive && core.windows.is_empty() && core.docs.is_empty());
        assert_eq!(root_close_count(&out), 1);
        // eframe が返す閉じる通知は取り消さず、Close も重ねて送らない
        let (out, alive) = host_run(&ctx, &mut core, true);
        assert!(!alive);
        assert_eq!(root_close_count(&out), 0);
    }

    /// 予備と、見えないままの隠れたウィンドウが残っていても、同じく終わる (予備は捨てる)
    #[test]
    fn watchdog_discards_spare_and_hidden_windows() {
        let (mut core, _, ctx) = core_with_sys();
        let w = real_window(&mut core);
        let sp = core.add_empty_window(None);
        core.window_mut(sp).unwrap().ui.spare = true;
        core.sh.spare = Some(sp);
        core.window_mut(w).unwrap().ui.hidden_start = true;
        core.window_mut(w).unwrap().ui.shown = false;
        advance(&mut core, 6.0); // 起動の猶予・作ってからの猶予を過ぎる (FakeSys は何も見えない)
        assert!(host_run(&ctx, &mut core, false).1);
        advance(&mut core, 3.1);
        let (out, alive) = host_run(&ctx, &mut core, false);
        assert!(!alive && core.windows.is_empty());
        assert_eq!(core.sh.spare, None);
        assert_eq!(root_close_count(&out), 1);
    }

    /// 見えているウィンドウ (最小化中も `IsWindowVisible` は true) がある限り、終わらない
    #[test]
    fn watchdog_does_not_fire_with_visible_or_minimized_window() {
        let (mut core, sys, ctx) = core_with_sys();
        sys.0.lock().unwrap().visible = vec![77];
        real_window(&mut core);
        for _ in 0..4 {
            advance(&mut core, 3.0);
            let (out, alive) = host_run(&ctx, &mut core, false);
            assert!(alive);
            assert_eq!(root_close_count(&out), 0);
        }
        assert_eq!(core.sh.wd_none_since, None);
    }

    /// 作ったばかりの隠れたウィンドウ (ハンドルが分かっていて、まだ見えない) は、2 秒の間は見える扱い
    /// (ハンドルが未定 (0) のウィンドウは `watchdog_treats_unknown_hwnd_as_alive` で確かめる)
    #[test]
    fn watchdog_counts_young_windows_as_alive() {
        let (mut core, _, ctx) = core_with_sys();
        real_window(&mut core); // ハンドル 77・見えていない
        advance(&mut core, 1.9);
        assert!(host_run(&ctx, &mut core, false).1);
        assert!(core.sh.wd_seen_real);
        assert_eq!(core.sh.wd_none_since, None);
    }

    /// ハンドルが未定 (0) のウィンドウは、作ってから何秒たっても見える扱い (保存していない内容を
    /// 失わないため、見えないと判定して捨てない)。計時も始まらない
    #[test]
    fn watchdog_treats_unknown_hwnd_as_alive() {
        let (mut core, _, ctx) = core_with_sys();
        core.add_window(); // ハンドル 0 のまま
        for _ in 0..4 {
            advance(&mut core, 10.0);
            let (out, alive) = host_run(&ctx, &mut core, false);
            assert!(alive);
            assert_eq!(root_close_count(&out), 0);
            assert_eq!(core.sh.wd_none_since, None);
        }
        assert!(!core.windows.is_empty());
    }

    /// 保存していない文書がある間は、見えるウィンドウが無くても終えない (計時もやり直す)。
    /// 保存して未保存が無くなれば、通常どおり 3 秒で終わる
    #[test]
    fn watchdog_never_fires_with_unsaved_docs() {
        let (mut core, sys, ctx) = core_with_sys();
        let w = real_window(&mut core); // ハンドル 77・見えていない
        dirty_edit(&mut core, w);
        advance(&mut core, 6.0);
        assert!(host_run(&ctx, &mut core, false).1);
        advance(&mut core, 10.0);
        let (out, alive) = host_run(&ctx, &mut core, false);
        assert!(alive, "未保存の文書があるので終えない");
        assert_eq!(root_close_count(&out), 0);
        assert_eq!(core.sh.wd_none_since, None);
        assert!(!core.windows.is_empty());
        // 保存すると、見えないまま 3 秒で終わる
        core.with_window(w, |c| c.docs[0].mark_saved());
        assert!(!core.docs[&core.window(w).unwrap().tabs[0]].has_unsaved());
        sys.0.lock().unwrap().visible.clear();
        assert!(host_run(&ctx, &mut core, false).1, "ここから計時");
        advance(&mut core, 3.1);
        let (out, alive) = host_run(&ctx, &mut core, false);
        assert!(!alive);
        assert_eq!(root_close_count(&out), 1);
    }

    /// 起動の猶予: 最初の本物のウィンドウが見えないまま、起動から 5 秒たつまでは計時しない
    #[test]
    fn watchdog_waits_during_startup_grace() {
        let (mut core, _, ctx) = core_with_sys();
        real_window(&mut core); // 見えるようにならない
        advance(&mut core, 2.5); // 作ってからの猶予は過ぎた
        assert!(host_run(&ctx, &mut core, false).1);
        assert_eq!(core.sh.wd_none_since, None);
        advance(&mut core, 2.0); // 4.5 秒: まだ
        assert!(host_run(&ctx, &mut core, false).1);
        assert_eq!(core.sh.wd_none_since, None);
        advance(&mut core, 1.0); // 5.5 秒: ここから計時
        assert!(host_run(&ctx, &mut core, false).1);
        assert!(core.sh.wd_none_since.is_some());
        advance(&mut core, 3.1);
        let (out, alive) = host_run(&ctx, &mut core, false);
        assert!(!alive);
        assert_eq!(root_close_count(&out), 1);
    }

    /// ドラッグ・「すべて終了」・確認の画面・作成待ちの要求・読み込みの間は、計時を止める
    #[test]
    fn watchdog_is_suspended_while_busy() {
        type Setup = fn(&mut Core, WindowId);
        let setups: Vec<(&str, Setup)> = vec![
            ("drag", |c, _| {
                c.sh.drag = Some(tabdrag::DragSession {
                    doc: 1,
                    phase: tabdrag::Phase::Carrying { win: 99 },
                    grab: egui::vec2(0.0, 0.0),
                    native_attempts: 0,
                    last_attempt: 0.0,
                    native_seen: false,
                    origin: None,
                    tab_grab: 0.0,
                    group: Vec::new(),
                });
            }),
            ("exit-all", |c, _| {
                c.sh.exit = Some(ExitAll {
                    queue: VecDeque::new(),
                    asking: None,
                    approved: HashMap::new(),
                });
            }),
            ("modal", |c, w| {
                c.window_mut(w).unwrap().ui.modals.push_back(Modal::ConfirmExit);
            }),
            ("request", |c, w| {
                c.sh.requests.push(Request::TearOff { from: w, doc: 0 });
            }),
            ("load", |c, w| {
                let (_tx, rx) = mpsc::channel();
                let p = PathBuf::from("watchdog-test-missing.txt");
                c.sh.loads.push(PendingLoad {
                    window: w,
                    key: fileio::FileKey::of(&p),
                    path: p,
                    kind: LoadKind::Open,
                    origin: LoadOrigin {
                        active_doc: None,
                        focus: None,
                        active_generation: None,
                    },
                    rx,
                });
            }),
        ];
        for (name, setup) in setups {
            let (mut core, _, ctx) = core_with_sys();
            let w = real_window(&mut core);
            advance(&mut core, 6.0);
            assert!(!core.watchdog_tick(&ctx));
            assert!(core.sh.wd_none_since.is_some(), "{name}: 計時が始まっている");
            setup(&mut core, w);
            advance(&mut core, 10.0);
            assert!(!core.watchdog_tick(&ctx), "{name}");
            assert_eq!(core.sh.wd_none_since, None, "{name}: 計時はやり直し");
            assert!(!core.windows.is_empty(), "{name}");
        }
    }

    /// OS からの終了要求 (ウィンドウが残っているとき) は、取り消して「すべて終了」の確認にする
    #[test]
    fn host_close_request_with_windows_is_cancelled_and_confirmed() {
        let (mut core, _, ctx) = core_with_sys();
        let w1 = core.add_window();
        dirty_edit(&mut core, w1);
        let (out, alive) = host_run(&ctx, &mut core, true);
        assert!(alive);
        assert!(root_cmds(&out).iter().any(|c| matches!(c, ViewportCommand::CancelClose)));
        assert!(matches!(win(&core, w1).ui.modals.front(), Some(Modal::ConfirmExit)));
    }

    /// 1 フレーム: 入力のフック (`raw_input_hook`) を通してから、そのウィンドウを描く
    fn hooked_frame(
        ctx: &egui::Context,
        core: &mut Core,
        wid: WindowId,
        events: Vec<egui::Event>,
        mods: Modifiers,
        t: f64,
    ) {
        let vid = window_viewport_id(wid);
        let mut raw = egui::RawInput {
            viewport_id: vid,
            time: Some(t),
            events,
            modifiers: mods,
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
            ..Default::default()
        };
        raw.viewports.clear();
        raw.viewports.insert(vid, egui::ViewportInfo::default());
        core.with_window(wid, |c| c.raw_input_hook(ctx, &mut raw));
        let _ = ctx.run(raw, |ctx| {
            core.with_window(wid, |c| {
                c.update_ui(ctx, 0);
                c.end_frame(ctx);
            });
        });
    }

    /// Ctrl+Shift+N と同じフレームで打った文字は、元のウィンドウの本文に残る
    /// (新しいウィンドウへは何も渡さない。失われもしない)
    #[test]
    fn text_typed_after_ctrl_shift_n_stays_in_the_same_window() {
        let (mut core, _, ctx) = core_with_sys();
        let a = core.add_window();
        let mut t = 0.0;
        for _ in 0..2 {
            t += 0.05;
            hooked_frame(&ctx, &mut core, a, vec![], Modifiers::NONE, t);
        }
        t += 0.05;
        hooked_frame(
            &ctx,
            &mut core,
            a,
            vec![key_n_ev(), egui::Event::Text("x".into())],
            Modifiers::COMMAND | Modifiers::SHIFT,
            t,
        );
        assert_eq!(core.sh.requests, vec![Request::NewWindow { from: a }]);
        core.pump(&ctx);
        let b = core.windows.last().unwrap().ui.id;
        assert_ne!(a, b);
        // 次のフレームで、文字は元のウィンドウの本文へ入る
        t += 0.05;
        hooked_frame(&ctx, &mut core, a, vec![], Modifiers::NONE, t);
        let (da, db) = (win(&core, a).tabs[0], win(&core, b).tabs[0]);
        assert_eq!(core.docs[&da].text, "x");
        // 新しいウィンドウへは何も渡らない
        t += 0.05;
        hooked_frame(&ctx, &mut core, b, vec![], Modifiers::NONE, t);
        assert_eq!(core.docs[&db].text, "");
        assert_eq!(core.docs[&da].text, "x");
    }

    fn text_ev(s: &str) -> egui::Event {
        egui::Event::Text(s.into())
    }

    /// 持ち越しの入力が残っているウィンドウが絡むタブの移動は、入力が反映されるまで待つ
    /// (入力を消さない)。反映された後に移る
    #[test]
    fn move_waits_for_pending_input_instead_of_dropping_it() {
        let (mut core, _, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let b = add_tab(&mut core, w1);
        let d = win(&core, w2).tabs[0];
        let enter = egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        {
            let ui = &mut core.window_mut(w2).unwrap().ui;
            ui.editor_focused = true;
            ui.deferred_events = Some((Some(d), vec![enter.clone(), text_ev("a")]));
        }
        // 移動先に持ち越しの入力がある: 断る。入力はそのまま
        assert!(!core.move_doc(b, w2, 1));
        assert_eq!(tabs_of(&core, w1).len(), 2);
        assert!(matches!(
            &win(&core, w2).ui.deferred_events,
            Some((Some(id), ev)) if *id == d && ev.len() == 2
        ));
        // 要求は、積み直されて待つ
        core.sh.requests.push(Request::MoveToWindow { doc: b, to: w2 });
        core.pump(&ctx);
        assert_eq!(tabs_of(&core, w2), vec![d]);
        assert_eq!(core.sh.requests, vec![Request::MoveToWindow { doc: b, to: w2 }]);
        // 移動元に持ち越しの入力がある場合も同じ
        let saved = core.window_mut(w2).unwrap().ui.deferred_events.take();
        core.window_mut(w1).unwrap().ui.deferred_events = Some((None, vec![text_ev("z")]));
        assert!(!core.move_doc(b, w2, 1));
        core.window_mut(w1).unwrap().ui.deferred_events = None;
        core.window_mut(w2).unwrap().ui.deferred_events = saved;
        // 次のフレームの入力のフックが、入力を取り出して先頭へ戻す
        let mut raw = egui::RawInput::default();
        core.with_window(w2, |c| c.raw_input_hook(&ctx, &mut raw));
        assert_eq!(raw.events, vec![enter, text_ev("a")], "入力は失われない");
        assert!(win(&core, w2).ui.deferred_events.is_none());
        // 取り出した入力は、描画が終わるまで宙に浮いている: まだ移らない
        core.pump(&ctx);
        assert_eq!(tabs_of(&core, w2), vec![d]);
        assert_eq!(core.sh.requests.len(), 1);
        // 描画が終わった (入力が反映された) 後は移る (積んであった要求が処理される)
        core.window_mut(w2).unwrap().ui.in_flight = false;
        core.pump(&ctx);
        assert!(core.sh.requests.is_empty());
        assert_eq!(tabs_of(&core, w2), vec![d, b]);
    }

    /// 読み込みの完了は、いまの持ち主のウィンドウを起こす。タブを動かすと持ち主が変わる
    #[test]
    fn load_owner_follows_the_moved_tab() {
        let t = Tmp::new();
        let p = t.file("x.txt", b"x");
        let (mut core, _, _) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        let (_tx, rx) = mpsc::channel();
        core.sh.loads.push(PendingLoad {
            window: w1,
            path: p.clone(),
            key: fileio::FileKey::of(&p),
            kind: LoadKind::Reload { doc_id: b, generation: 0 },
            origin: LoadOrigin { active_doc: None, focus: None, active_generation: None },
            rx,
        });
        assert_eq!(core.load_owner_viewports(), vec![window_viewport_id(w1)]);
        // 読み直し中のタブを動かす: 持ち主は移動先
        assert!(core.move_doc(b, w2, 1));
        assert_eq!(core.load_owner_viewports(), vec![window_viewport_id(w2)]);
        // 元のウィンドウの最後のタブを動かすと、元のウィンドウは消える。持ち主は移動先のまま
        assert!(core.move_doc(a, w2, 0));
        assert_eq!(core.load_owner_viewports(), vec![window_viewport_id(w2)]);
        // 持ち主が無い読み込みは起こす先が無い
        core.sh.loads[0].window = 999;
        assert!(core.load_owner_viewports().is_empty());
    }

    /// タブの列が重なっているとき、本物の重なり順で手前のウィンドウに入る
    #[test]
    fn reattach_picks_the_window_on_top_of_overlapping_bars() {
        // (手前から奥の並び, 期待するウィンドウ: 0 = w2, 1 = w3)
        let cases: [(Vec<isize>, Option<usize>); 4] = [
            (vec![30, 20], Some(1)),
            (vec![20, 30], Some(0)),
            (vec![20], Some(0)), // w3 は最小化・非表示
            (vec![30], Some(1)),
        ];
        for (stack, want) in cases {
            let (mut core, sys, ctx) = core_with_sys();
            let w1 = core.add_window();
            let w2 = core.add_window();
            let w3 = core.add_window();
            let a = win(&core, w1).tabs[0];
            publish(&mut core, w1, 0.0, 0.0);
            publish(&mut core, w2, 1000.0, 0.0);
            publish(&mut core, w3, 1100.0, 0.0);
            core.window_mut(w1).unwrap().ui.hwnd = 55;
            core.window_mut(w2).unwrap().ui.hwnd = 20;
            core.window_mut(w3).unwrap().ui.hwnd = 30;
            {
                let mut s = sys.0.lock().unwrap();
                s.cursor = Some(egui::pos2(60.0, 120.0));
                s.down = true;
                s.stack = stack.clone();
            }
            core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
            core.pump(&ctx);
            // どちらの列にも重なる所へ
            sys.0.lock().unwrap().cursor = Some(egui::pos2(1300.0, 40.0));
            core.pump(&ctx);
            let got = [w2, w3].iter().position(|w| tabs_of(&core, *w).contains(&a));
            assert_eq!(got, want, "stack = {stack:?}");
        }
    }

    #[test]
    fn carried_window_is_not_destroyed_while_move_loop_runs() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        core.window_mut(w1).unwrap().ui.hwnd = 55;
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(60.0, 120.0));
            s.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
        core.pump(&ctx);
        {
            let mut s = sys.0.lock().unwrap();
            s.in_move = true;
            s.ignore_cancel = true; // 取り消しが効かない
            s.cursor = Some(egui::pos2(1020.0, 40.0));
        }
        core.pump(&ctx);
        assert_eq!(sys.0.lock().unwrap().cancels, vec![55]);
        assert!(!win(&core, w1).ui.closing);
        // 1 秒以上たっても、ループが続いていれば壊さない。取り消しを投函し直す
        core.sh.t0 -= std::time::Duration::from_secs(2);
        core.pump(&ctx);
        assert!(!win(&core, w1).ui.closing, "ループの最中は壊さない");
        assert_eq!(sys.0.lock().unwrap().cancels, vec![55, 55]);
        assert_eq!(core.sh.parked, Some(w1));
        // ボタンを離しても、ループが続いている間は、預かったまま (予備にも捨てにもしない)
        sys.0.lock().unwrap().down = false;
        core.pump(&ctx);
        assert!(core.sh.drag.is_none());
        assert_eq!(core.sh.parked, Some(w1));
        assert!(!win(&core, w1).ui.closing);
        // ループが終わったら、予備になる
        sys.0.lock().unwrap().in_move = false;
        core.pump(&ctx);
        assert_eq!(core.sh.parked, None);
        assert_eq!(core.sh.spare, Some(w1));
        assert!(!win(&core, w1).ui.closing);
        assert!(core.sh.dying.is_empty());
    }

    #[test]
    fn carried_window_without_hwnd_waits_for_move_loop() {
        for focused in [55isize, 0] {
            let (mut core, sys, ctx) = core_with_sys();
            let w1 = core.add_window();
            let w2 = core.add_window();
            let a = win(&core, w1).tabs[0];
            publish(&mut core, w1, 0.0, 0.0);
            publish(&mut core, w2, 1000.0, 0.0);
            {
                let mut s = sys.0.lock().unwrap();
                s.cursor = Some(egui::pos2(60.0, 120.0));
                s.down = true;
            }
            core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
            core.pump(&ctx);
            {
                let mut s = sys.0.lock().unwrap();
                s.in_move = true;
                s.ignore_cancel = true;
                s.focused = focused;
                s.cursor = Some(egui::pos2(1020.0, 40.0));
            }
            core.pump(&ctx);
            assert!(!win(&core, w1).ui.closing, "ハンドルが無くても、ループの最中は壊さない");
            let cancels = sys.0.lock().unwrap().cancels.clone();
            assert_eq!(cancels, if focused != 0 { vec![55] } else { vec![] });
            sys.0.lock().unwrap().in_move = false;
            core.pump(&ctx);
            if focused != 0 {
                // フォーカスのハンドルが分かれば、預かる (壊さない)
                assert_eq!(core.sh.parked, Some(w1));
                assert!(!win(&core, w1).ui.closing);
            } else {
                // ハンドルがまったく分からなければ預けられない: 従来どおり、ループが終わってから閉じる
                assert!(win(&core, w1).ui.closing);
            }
        }
    }

    /// 異なる DPI のモニターから作る新しいウィンドウは、物理ピクセルのまま `SetWindowPos` で一度だけ置く
    #[test]
    fn new_window_is_placed_once_in_physical_pixels() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let _a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        // 150% のモニターの、物理 x = 2100 にある外枠 (内側の左上 = 外枠の左上 + (12, 46))
        core.window_mut(w1).unwrap().ui.geom = Some(tabdrag::WinGeom {
            inner: egui::Rect::from_min_size(egui::pos2(2112.0, 146.0), egui::vec2(1200.0, 900.0)),
            outer_offset: egui::vec2(12.0, 46.0),
            ppp: 1.5,
            bar: egui::Rect::from_min_size(egui::pos2(2112.0, 188.0), egui::vec2(1200.0, 42.0)),
            tabs: vec![],
        });
        core.with_window(w1, |c| c.run(&ctx, Action::MoveToNewWindow(b)));
        core.pump(&ctx);
        let w2 = core.windows.last().unwrap().ui.id;
        // 作るときの点への変換 (主モニターの倍率で解釈される) とは別に、物理の目標を持つ
        assert_eq!(win(&core, w2).ui.place_at, Some((2130, 130)));
        // ハンドルが分かる (フォーカスを得た) 最初のフレームで、一度だけ置く
        sys.0.lock().unwrap().focused = 99;
        redeclare(&mut core, w2);
        let shared = Mutex::new(core);
        let vid = window_viewport_id(w2);
        for _ in 0..3 {
            let mut raw = egui::RawInput {
                viewport_id: vid,
                time: Some(1.0),
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
                ..Default::default()
            };
            raw.viewports.clear();
            raw.viewports.insert(
                vid,
                egui::ViewportInfo {
                    focused: Some(true),
                    ..Default::default()
                },
            );
            let _ = ctx.run(raw, |ctx| editor_window_frame(&shared, w2, ctx));
        }
        let moves = sys.0.lock().unwrap().moves.clone();
        assert_eq!(moves, vec![(99, 2130, 130)]);
        // 隠して作ったので、置いてから表示する (表示してから置くと、仮の位置が一瞬見える)
        assert_eq!(
            sys.0.lock().unwrap().ops,
            vec![Op::Move(99, 2130, 130), Op::Title(99), Op::Show(99)]
        );
        assert!(win(&shared.lock().unwrap(), w2).ui.shown);
    }

    /// エディタのウィンドウの描画を 1 回実行する (ホストが呼ぶ deferred viewport の処理)
    fn frame_of(ctx: &egui::Context, shared: &Mutex<Core>, wid: WindowId, focused: bool) {
        let vid = window_viewport_id(wid);
        let mut raw = egui::RawInput {
            viewport_id: vid,
            time: Some(1.0),
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
            ..Default::default()
        };
        raw.viewports.clear();
        raw.viewports.insert(
            vid,
            egui::ViewportInfo {
                focused: Some(focused),
                ..Default::default()
            },
        );
        let _ = ctx.run(raw, |ctx| editor_window_frame(shared, wid, ctx));
    }

    /// タブが `n` 個あるウィンドウを描いた状態にして、ボタンを押したカーソルを置く
    fn drag_ready(n: usize) -> (Core, FakeSys, egui::Context, WindowId, Vec<u64>) {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let mut ids = vec![win(&core, w1).tabs[0]];
        for _ in 1..n {
            ids.push(add_tab(&mut core, w1));
        }
        publish(&mut core, w1, 0.0, 0.0);
        core.window_mut(w1).unwrap().ui.hwnd = 55;
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(150.0, 70.0));
            s.down = true;
        }
        (core, sys, ctx, w1, ids)
    }

    /// ROOT が、このウィンドウを指定なしで宣言し直した状態にする (表示してよい: `declare_editor_windows`)
    fn redeclare(core: &mut Core, wid: WindowId) {
        core.window_mut(wid).unwrap().ui.redeclared = true;
    }

    /// 実ウィンドウ `real` が描かれた状態にして予備を作らせ、その予備を (ハンドル `hwnd` で)
    /// すぐ使える状態にする。`Core` を作り直して返す (描画の経路を通すため)
    fn ready_spare_window(
        mut core: Core,
        sys: &FakeSys,
        ctx: &egui::Context,
        real: WindowId,
        hwnd: isize,
    ) -> (Core, WindowId) {
        warm(&mut core, ctx, real);
        let sp = spare_of(&core).expect("予備ができる");
        sys.0.lock().unwrap().titles = vec![(hwnd, window_title_marker(sp))];
        redeclare(&mut core, sp);
        let shared = Mutex::new(core);
        frame_of(ctx, &shared, sp, false);
        let core = shared.into_inner().unwrap();
        assert_eq!(core.ready_spare(), Some(sp));
        (core, sp)
    }

    /// 最初の本物のウィンドウが表示され、最初の描画が済んだ状態にして、予備を作らせる
    fn warm(core: &mut Core, ctx: &egui::Context, wid: WindowId) {
        core.window_mut(wid).unwrap().ui.ready = true;
        core.pump(ctx);
    }

    fn spare_of(core: &Core) -> Option<WindowId> {
        core.windows.iter().find(|w| w.ui.spare).map(|w| w.ui.id)
    }

    /// 予備のウィンドウ: 最初の本物のウィンドウが表示され描画された後は、いつも 1 つ、隠れて作られる。
    /// ドラッグが切り離しなしで終わっても捨てない。本物のウィンドウとしては数えられない
    #[test]
    fn spare_is_created_after_first_window_and_kept_after_drag_ends() {
        let (mut core, sys, ctx, w1, _) = drag_ready(1);
        // 本物のウィンドウがまだ描かれていない間は作らない
        core.pump(&ctx);
        assert_eq!(core.windows.len(), 1);
        assert!(spare_of(&core).is_none());
        // 描かれた (タブが 1 つだけでもよい): 予備ができる
        warm(&mut core, &ctx, w1);
        let sp = spare_of(&core).expect("予備ができる");
        assert_eq!(core.sh.spare, Some(sp));
        {
            let w = win(&core, sp);
            assert!(w.tabs.is_empty() && w.ui.hidden_start && !w.ui.shown && !w.ui.closing);
            // 元と同じ大きさ
            assert_eq!(w.ui.init_geom.unwrap().inner_size, egui::vec2(800.0, 600.0));
        }
        // 何度 pump しても 1 つだけ
        core.pump(&ctx);
        core.pump(&ctx);
        assert_eq!(core.windows.len(), 2);
        // 本物のウィンドウとして数えない: ウィンドウの数・別のウィンドウへの移動先
        core.refresh_peers();
        assert!(core.sh.peers.iter().all(|(id, _)| *id != sp));
        core.with_window(w1, |_| ());
        assert_eq!(core.sh.live_windows, 1, "予備は数えない");
        // ドラッグして切り離さずにボタンを離した: 予備は残る
        sys.0.lock().unwrap().down = true;
        core.pump(&ctx);
        sys.0.lock().unwrap().down = false;
        core.pump(&ctx);
        core.pump(&ctx);
        assert!(!win(&core, sp).ui.closing);
        assert_eq!(core.sh.spare, Some(sp));
        core.reap_closed(&ctx);
        assert_eq!(core.windows.len(), 2);
    }

    /// 予備を作らない場合: 本物のウィンドウが描かれていない・隠れている・閉じる途中、
    /// 「すべて終了」の途中、アプリを終える途中
    #[test]
    fn spare_is_not_created_when_pointless() {
        let (mut core, _, ctx, w1, _) = drag_ready(2);
        core.pump(&ctx);
        assert_eq!(core.windows.len(), 1, "最初の描画の前は作らない");
        core.window_mut(w1).unwrap().ui.ready = true;
        core.window_mut(w1).unwrap().ui.shown = false;
        core.pump(&ctx);
        assert_eq!(core.windows.len(), 1, "まだ表示されていない");
        core.window_mut(w1).unwrap().ui.shown = true;
        core.window_mut(w1).unwrap().ui.closing = true;
        core.pump(&ctx);
        assert_eq!(core.windows.len(), 1, "閉じる途中");
        core.window_mut(w1).unwrap().ui.closing = false;
        core.sh.exit = Some(ExitAll {
            queue: VecDeque::new(),
            asking: None,
            approved: HashMap::new(),
        });
        core.warm_spare();
        assert!(spare_of(&core).is_none(), "「すべて終了」の途中");
        core.sh.exit = None;
        core.sh.root_close_sent = true;
        core.warm_spare();
        assert!(spare_of(&core).is_none(), "アプリを終える途中");
        core.sh.root_close_sent = false;
        core.warm_spare();
        assert!(spare_of(&core).is_some(), "条件がそろえば作る");
        // 大きさの元 (位置の情報) が無くても作る (既定の大きさで)
        let (mut core, _, ctx, w1, _) = drag_ready(1);
        core.window_mut(w1).unwrap().ui.geom = None;
        warm(&mut core, &ctx, w1);
        let sp = spare_of(&core).expect("位置の情報が無くても作る");
        assert!(win(&core, sp).ui.hidden_start && !win(&core, sp).ui.shown);
        assert!(win(&core, sp).ui.init_geom.is_none());
    }

    /// 予備だけが残ったら、実質ウィンドウは無い: 予備も片付けて終了する。
    /// 「すべて終了」でも予備は閉じる (確認の対象にはならない)
    #[test]
    fn spare_does_not_keep_app_alive_and_closes_on_exit() {
        let (mut core, _, ctx, w1, _) = drag_ready(2);
        warm(&mut core, &ctx, w1);
        assert!(spare_of(&core).is_some());
        // 実際のウィンドウが閉じた
        core.window_mut(w1).unwrap().ui.closing = true;
        let (out, alive) = host_run(&ctx, &mut core, false);
        assert!(!alive && core.windows.is_empty(), "予備だけでは終わらない");
        assert_eq!(core.sh.spare, None);
        assert_eq!(root_close_count(&out), 1, "ROOT へ終了を一度送る");
        // 終わる途中で予備を作り直さない
        core.pump(&ctx);
        assert!(core.windows.is_empty());
        // 「すべて終了」
        let (mut core, _, ctx, w1, _) = drag_ready(2);
        warm(&mut core, &ctx, w1);
        let sp2 = spare_of(&core).unwrap();
        core.sh.requests.push(Request::ExitAll);
        core.pump(&ctx);
        assert!(win(&core, sp2).ui.closing);
        assert_eq!(core.sh.spare, None);
        // 閉じる途中の間 (ウィンドウが片付くまで) に、次の予備は作らない
        core.pump(&ctx);
        assert!(core.windows.iter().all(|w| !w.ui.spare || w.ui.closing));
        // 全員が閉じると、ホストが片付けて終わる
        let (out, alive) = host_run(&ctx, &mut core, false);
        assert!(!alive, "予備も閉じて、プロセスが終わる");
        assert_eq!(root_close_count(&out), 1);
    }

    /// ハンドルの発見: 作った直後の最初の描画 (隠れていてフォーカスも無い) で、タイトルの印から分かる。
    /// 印が見つからなければ、フォーカスを得たときの `GetFocus` (控え)
    #[test]
    fn hwnd_is_discovered_by_title_marker_without_focus() {
        let (mut core, sys, ctx, w1, _) = drag_ready(2);
        warm(&mut core, &ctx, w1);
        let sp = spare_of(&core).unwrap();
        sys.0.lock().unwrap().titles = vec![
            (11, "RsEditor".into()),
            (12, window_title_marker(sp + 100)), // 別のウィンドウの印
            (88, window_title_marker(sp)),
        ];
        assert_eq!(win(&core, sp).ui.hwnd, 0);
        assert!(core.ready_spare().is_none(), "最初の描画の前は使えない");
        redeclare(&mut core, sp);
        let shared = Mutex::new(core);
        frame_of(&ctx, &shared, sp, false);
        let core = shared.into_inner().unwrap();
        assert_eq!(win(&core, sp).ui.hwnd, 88);
        assert!(win(&core, sp).ui.ready);
        assert_eq!(core.ready_spare(), Some(sp));
        assert!(!win(&core, sp).ui.shown, "描いても表示はしない");
        assert!(sys.0.lock().unwrap().shows.is_empty());
        // 印が見つからないときは、フォーカスのハンドル (控え)
        let (mut core, sys, ctx, _, _) = drag_ready(2);
        let w2 = core.add_window();
        sys.0.lock().unwrap().focused = 66;
        let shared = Mutex::new(core);
        frame_of(&ctx, &shared, w2, true);
        assert_eq!(win(&shared.into_inner().unwrap(), w2).ui.hwnd, 66);
    }

    /// 印で分かったハンドルは、後の `GetFocus` (別のウィンドウを返しうる) で上書きしない
    #[test]
    fn hwnd_found_by_title_is_not_overwritten_by_focus() {
        let (mut core, sys, ctx, w1, _) = drag_ready(2);
        warm(&mut core, &ctx, w1);
        let sp = spare_of(&core).unwrap();
        sys.0.lock().unwrap().titles = vec![(88, window_title_marker(sp))];
        core.note_frame(sp, 0);
        assert_eq!(win(&core, sp).ui.hwnd, 88);
        core.note_frame(sp, 66);
        assert_eq!(win(&core, sp).ui.hwnd, 88);
    }

    /// 予備の「使える」記録は、`ready_spare` と同じ条件 (ハンドルを含む) で、一度だけ
    #[test]
    fn spare_ready_trace_uses_same_predicate_and_fires_once() {
        let (mut core, sys, ctx, w1, _) = drag_ready(2);
        warm(&mut core, &ctx, w1);
        let sp = spare_of(&core).unwrap();
        core.window_mut(sp).unwrap().ui.ready = true;
        core.window_mut(sp).unwrap().ui.redeclared = true;
        core.trace_spare_ready(sp);
        assert!(!win(&core, sp).ui.spare_ready_traced, "ハンドルが無いうちは記録しない");
        assert!(core.ready_spare().is_none());
        sys.0.lock().unwrap().titles = vec![(88, window_title_marker(sp))];
        core.note_frame(sp, 0);
        assert!(win(&core, sp).ui.spare_ready_traced);
        assert_eq!(core.ready_spare(), Some(sp));
    }

    /// 元のウィンドウの場所が分からない (最小化中など) とき、予備は動かさずに表示する
    #[test]
    fn new_window_with_unknown_source_geometry_does_not_move_spare() {
        let (mut core, sys, ctx, w1, _) = drag_ready(2);
        warm(&mut core, &ctx, w1);
        let sp = spare_of(&core).unwrap();
        sys.0.lock().unwrap().titles = vec![(88, window_title_marker(sp))];
        redeclare(&mut core, sp);
        let shared = Mutex::new(core);
        frame_of(&ctx, &shared, sp, false);
        let mut core = shared.into_inner().unwrap();
        core.window_mut(w1).unwrap().ui.geom = None;
        core.sh.requests.push(Request::NewWindow { from: w1 });
        core.serve_requests(&ctx);
        core.flush_visibility();
        let ops = sys.0.lock().unwrap().ops.clone();
        assert!(ops.iter().all(|o| !matches!(o, Op::Move(..) | Op::Rect(..))), "{ops:?}");
        assert!(ops.contains(&Op::Show(88)), "{ops:?}");
    }

    #[test]
    fn tear_off_uses_ready_spare_places_before_showing_and_starts_drag_at_once() {
        let (mut core, sys, ctx, w1, ids) = drag_ready(3);
        warm(&mut core, &ctx, w1);
        let sp = spare_of(&core).unwrap();
        sys.0.lock().unwrap().titles = vec![(88, window_title_marker(sp))];
        redeclare(&mut core, sp);
        let shared = Mutex::new(core);
        frame_of(&ctx, &shared, sp, false);
        let mut core = shared.into_inner().unwrap();
        let before = win(&core, sp).ui.init_geom;
        // 列の下まで引き出した (y = 120 > 56 + 30)。タブ ids[1] (104..204) をつかんでいる
        sys.0.lock().unwrap().cursor = Some(egui::pos2(150.0, 120.0));
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(ids[1])));
        core.pump(&ctx);
        // 新しいウィンドウを作らず予備を使う。使った分の次の予備は、ドラッグが終わるまで作らない
        assert_eq!(core.windows.len(), 2);
        assert_eq!(tabs_of(&core, sp), vec![ids[1]]);
        assert_eq!(tabs_of(&core, w1), vec![ids[0], ids[2]]);
        {
            let w = win(&core, sp);
            assert!(!w.ui.spare && w.ui.shown);
            assert_eq!(w.ui.init_geom, before, "作ったときの指定は変えない (egui が位置を送り直さない)");
        }
        assert!(spare_of(&core).is_none() && core.sh.spare.is_none(), "ドラッグ中は作らない");
        let drag = core.sh.drag.clone().unwrap();
        assert_eq!(drag.phase, tabdrag::Phase::Carrying { win: sp });
        let want = (
            (150.0 - drag.grab.x).round() as i32,
            (120.0 - drag.grab.y).round() as i32,
        );
        // 外枠 (隠すのでメニューの高さのぶん低い) → タイトル。枠を外す命令が反映される次の pump で、
        // 表示 → (同じ進行の中で) 置き直し・移動ループの開始。表示の前に仮の位置・大きさは無い
        core.pump(&ctx);
        assert!(!sys.0.lock().unwrap().ops.contains(&Op::Show(88)), "同じフレームの中では表示しない");
        core.sh.pass_epoch += 1; // 次のフレーム
        core.pump(&ctx);
        let ops = sys.0.lock().unwrap().ops.clone();
        assert_eq!(
            ops,
            vec![
                Op::Outer(88, want.0, want.1, 800, 572),
                Op::Title(88),
                Op::Move(88, want.0, want.1),
                Op::Move(88, want.0, want.1),
                Op::Show(88),
                Op::Move(88, want.0, want.1),
                Op::Start(88),
            ]
        );
        // ボタンを離す: ドラッグが終わったので、次の予備を 1 つ作る
        {
            let mut s = sys.0.lock().unwrap();
            s.down = false;
            s.cursor = Some(egui::pos2(500.0, 900.0));
        }
        core.pump(&ctx);
        assert_eq!(core.windows.len(), 3);
        let next = spare_of(&core).expect("次の予備");
        assert_ne!(next, sp);
        assert_eq!(core.sh.spare, Some(next));
        assert!(tabs_of(&core, next).is_empty() && !win(&core, next).ui.shown);
    }

    /// 表示された最初のフレームから、毎回カーソルに付ける (フォーカスを待たない)。
    /// 移動ループが動き出したら置き直しをやめ、始まらなければ 50ms おきに投函し直す
    #[test]
    fn carried_window_follows_every_tick_until_native_loop_runs() {
        let (mut core, sys, ctx, w1, ids) = drag_ready(2);
        warm(&mut core, &ctx, w1);
        let sp = spare_of(&core).unwrap();
        sys.0.lock().unwrap().titles = vec![(88, window_title_marker(sp))];
        redeclare(&mut core, sp);
        let shared = Mutex::new(core);
        frame_of(&ctx, &shared, sp, false);
        let mut core = shared.into_inner().unwrap();
        sys.0.lock().unwrap().cursor = Some(egui::pos2(150.0, 120.0));
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(ids[1])));
        core.pump(&ctx);
        let grab = core.sh.drag.as_ref().unwrap().grab;
        assert!(!win(&core, sp).ui.focused, "まだフォーカスを得ていない");
        let n0 = sys.0.lock().unwrap().moves.len();
        // 移動ループが始まらない間は、毎回の進行で置き直す (次のフレームから。枠を外す命令が反映された後)
        core.sh.pass_epoch += 1;
        for (i, (x, y)) in [(200.0f32, 150.0f32), (230.0, 170.0), (260.0, 200.0)].into_iter().enumerate() {
            sys.0.lock().unwrap().cursor = Some(egui::pos2(x, y));
            core.pump(&ctx);
            let last = *sys.0.lock().unwrap().moves.last().unwrap();
            assert_eq!(last, (88, (x - grab.x).round() as i32, (y - grab.y).round() as i32));
            assert_eq!(sys.0.lock().unwrap().moves.len(), n0 + i + 1);
        }
        // 投函は 50ms おき: 1 回目は表示と同時。2 回目以降も直接の投函 (egui の StartDrag は使わない)
        assert_eq!(sys.0.lock().unwrap().starts.len(), 1);
        core.sh.t0 -= std::time::Duration::from_millis(80);
        core.pump(&ctx);
        core.sh.t0 -= std::time::Duration::from_millis(80);
        core.pump(&ctx);
        assert_eq!(sys.0.lock().unwrap().starts.len(), 3, "毎回、直接の投函");
        // 移動ループが動き出したら、こちらでは動かさない
        sys.0.lock().unwrap().in_move = true;
        let n1 = sys.0.lock().unwrap().moves.len();
        sys.0.lock().unwrap().cursor = Some(egui::pos2(400.0, 300.0));
        core.pump(&ctx);
        assert_eq!(sys.0.lock().unwrap().moves.len(), n1);
        assert!(core.sh.drag.as_ref().unwrap().native_seen);
    }

    #[test]
    fn tear_off_waits_without_creating_a_window_when_spare_not_ready() {
        let (mut core, sys, ctx, w1, ids) = drag_ready(3);
        warm(&mut core, &ctx, w1);
        let sp = spare_of(&core).unwrap();
        sys.0.lock().unwrap().cursor = Some(egui::pos2(150.0, 120.0));
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(ids[1])));
        core.pump(&ctx);
        // 予備はまだ使えない: 窓は作らず、タブは元のウィンドウに残したまま待つ
        assert_eq!(core.windows.len(), 2, "新しいウィンドウは作らない");
        assert_eq!(tabs_of(&core, w1), vec![ids[0], ids[1], ids[2]]);
        assert!(core.sh.drag.is_none());
        assert_eq!(core.sh.tear_wait, Some((w1, ids[1])));
        assert_eq!(core.sh.requests, vec![Request::TearOff { from: w1, doc: ids[1] }]);
        assert!(sys.0.lock().unwrap().ops.is_empty(), "何も表示しない・動かさない");
        // 何度 pump しても、要求は 1 つのまま (積み増さない)
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(ids[1])));
        core.pump(&ctx);
        core.pump(&ctx);
        assert_eq!(core.sh.requests.len(), 1);
        assert_eq!(core.windows.len(), 2);
        // 予備が使えるようになった (最初の描画・ROOT の宣言し直し)。カーソルはその間に進んでいる
        sys.0.lock().unwrap().titles = vec![(77, window_title_marker(sp))];
        sys.0.lock().unwrap().cursor = Some(egui::pos2(300.0, 260.0));
        redeclare(&mut core, sp);
        let shared = Mutex::new(core);
        frame_of(&ctx, &shared, sp, false);
        let core = shared.into_inner().unwrap();
        // いまのカーソルの下へ、置いてから表示する
        let drag = core.sh.drag.clone().expect("待っていた切り離しが実行された");
        assert_eq!(drag.phase, tabdrag::Phase::Carrying { win: sp });
        assert_eq!(tabs_of(&core, sp), vec![ids[1]]);
        assert!(core.sh.tear_wait.is_none() && core.sh.requests.is_empty());
        let want = ((300.0 - drag.grab.x).round() as i32, (260.0 - drag.grab.y).round() as i32);
        assert_eq!(
            sys.0.lock().unwrap().ops[..2],
            [Op::Outer(77, want.0, want.1, 800, 572), Op::Title(77)]
        );
        assert_eq!(core.windows.len(), 2);
    }

    /// 待つ間にボタンが離された: 普通の新しいウィンドウとして、カーソルの位置に開く。
    /// タブの列の近くへ戻して離したなら、何も開かない
    #[test]
    fn pending_tear_off_released_before_ready_opens_normally() {
        for back_in_bar in [false, true] {
            let (mut core, sys, ctx, w1, ids) = drag_ready(3);
            warm(&mut core, &ctx, w1);
            sys.0.lock().unwrap().cursor = Some(egui::pos2(150.0, 120.0));
            core.with_window(w1, |c| c.run(&ctx, Action::TearOff(ids[1])));
            core.pump(&ctx);
            assert_eq!(core.sh.tear_wait, Some((w1, ids[1])));
            {
                let mut s = sys.0.lock().unwrap();
                s.down = false;
                s.cursor = Some(if back_in_bar { egui::pos2(150.0, 40.0) } else { egui::pos2(300.0, 260.0) });
            }
            core.pump(&ctx);
            assert!(core.sh.tear_wait.is_none() && core.sh.requests.is_empty());
            assert!(core.sh.drag.is_none());
            if back_in_bar {
                assert_eq!(tabs_of(&core, w1).len(), 3, "列の近くで離した: そのまま");
            } else {
                let nw = core.windows.last().unwrap().ui.id;
                assert_eq!(tabs_of(&core, w1), vec![ids[0], ids[2]]);
                assert_eq!(tabs_of(&core, nw), vec![ids[1]]);
                // カーソルの下に、普通に作る (隠して作り、最初の描画で置いて表示する)
                assert!(win(&core, nw).ui.hidden_start && !win(&core, nw).ui.shown);
                assert!(win(&core, nw).ui.place_at.is_some());
            }
        }
    }

    /// 待つ間にボタンが離された (複数選択・最大化中のウィンドウ): 選んだタブをまとめて、
    /// 元に戻したときの大きさの新しいウィンドウで開く
    #[test]
    fn pending_tear_off_released_opens_the_whole_selection_at_the_normal_size() {
        let (mut core, sys, ctx, w1, ids) = drag_ready(4);
        warm(&mut core, &ctx, w1);
        {
            let w = core.window_mut(w1).unwrap();
            w.ui.tab_sel = vec![ids[1], ids[3]];
            w.ui.hwnd = 55;
            w.ui.maximized = true;
        }
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(150.0, 120.0));
            s.normal_rects = vec![(55, egui::Rect::from_min_size(egui::pos2(300.0, 200.0), egui::vec2(616.0, 439.0)))];
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(ids[1])));
        core.pump(&ctx);
        assert_eq!(core.sh.tear_wait, Some((w1, ids[1])));
        {
            let mut s = sys.0.lock().unwrap();
            s.down = false;
            s.cursor = Some(egui::pos2(300.0, 260.0));
        }
        core.pump(&ctx);
        assert!(core.sh.drag.is_none() && core.sh.tear_wait.is_none());
        let nw = core.windows.last().unwrap().ui.id;
        assert_eq!(tabs_of(&core, w1), vec![ids[0], ids[2]]);
        assert_eq!(tabs_of(&core, nw), vec![ids[1], ids[3]], "選んだタブをまとめて");
        assert_eq!(win(&core, nw).ui.tab_sel, vec![ids[1], ids[3]]);
        let g = win(&core, nw).ui.init_geom.unwrap();
        assert_eq!(g.inner_size * g.ppp, egui::vec2(600.0, 400.0), "元に戻したときの大きさ (枠を除く)");
    }

    /// 予備がまったく無い (待っても来ない) ときだけ、待たせた切り離しのために作る
    #[test]
    fn pending_tear_off_with_no_spare_at_all_creates_one() {
        let (mut core, sys, ctx, w1, ids) = drag_ready(3);
        core.window_mut(w1).unwrap().ui.ready = true;
        sys.0.lock().unwrap().cursor = Some(egui::pos2(150.0, 120.0));
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(ids[1])));
        core.pump(&ctx);
        assert_eq!(core.windows.len(), 2);
        assert!(core.sh.spare.is_some());
        assert!(core.sh.drag.is_none() && core.sh.tear_wait.is_some());
    }

    /// 予備が使えるとき、右クリックの「新しいウィンドウで開く」と Ctrl+Shift+N は、新しいウィンドウを
    /// 作らず予備を使う: 大きさと位置 → タイトル → 表示 の順。使った分の次の予備をすぐ作る
    #[test]
    fn context_menu_and_new_window_use_ready_spare() {
        let (mut core, sys, ctx, w1, ids) = drag_ready(3);
        warm(&mut core, &ctx, w1);
        let sp = spare_of(&core).unwrap();
        sys.0.lock().unwrap().titles = vec![(88, window_title_marker(sp))];
        redeclare(&mut core, sp);
        let shared = Mutex::new(core);
        frame_of(&ctx, &shared, sp, false);
        let mut core = shared.into_inner().unwrap();
        // 元の位置 (0, 0) から (30, 30) ずらした所・内側 800x600
        core.with_window(w1, |c| c.run(&ctx, Action::MoveToNewWindow(ids[1])));
        core.pump(&ctx);
        assert_eq!(tabs_of(&core, sp), vec![ids[1]]);
        assert!(win(&core, sp).ui.shown && !win(&core, sp).ui.spare);
        let next = spare_of(&core).expect("次の予備");
        assert_ne!(next, sp);
        assert_eq!(core.windows.len(), 3);
        {
            let s = sys.0.lock().unwrap();
            assert_eq!(s.ops.len(), 3, "{:?}", s.ops);
            assert!(matches!(s.ops[0], Op::Rect(88, _, _, 800, 600)), "{:?}", s.ops);
            assert_eq!(s.ops[1], Op::Title(88));
            assert_eq!(s.ops[2], Op::Show(88));
        }
        // Ctrl+Shift+N (新しいウィンドウ): 次の予備が使えるようになってから
        sys.0.lock().unwrap().ops.clear();
        sys.0.lock().unwrap().titles = vec![(89, window_title_marker(next))];
        redeclare(&mut core, next);
        let shared = Mutex::new(core);
        frame_of(&ctx, &shared, next, false);
        let mut core = shared.into_inner().unwrap();
        core.with_window(w1, |c| c.run(&ctx, Action::NewWindow));
        core.pump(&ctx);
        assert_eq!(tabs_of(&core, next).len(), 1, "空のタブ 1 つ");
        assert!(win(&core, next).ui.shown && !win(&core, next).ui.spare);
        assert_eq!(core.windows.len(), 4, "新しいウィンドウは作らず、次の予備ができる");
        let s = sys.0.lock().unwrap();
        assert!(matches!(s.ops[0], Op::Rect(89, _, _, 800, 600)), "{:?}", s.ops);
        assert_eq!(s.ops[1..], [Op::Title(89), Op::Show(89)]);
    }

    /// 右クリックの「新しいウィンドウで開く」も、隠して作り、置いてから表示する
    #[test]
    fn context_menu_new_window_is_hidden_until_placed() {
        let (mut core, sys, ctx, w1, ids) = drag_ready(2);
        core.with_window(w1, |c| c.run(&ctx, Action::MoveToNewWindow(ids[1])));
        core.pump(&ctx);
        let w2 = core.windows.last().unwrap().ui.id;
        assert!(win(&core, w2).ui.hidden_start && !win(&core, w2).ui.shown);
        let (x, y) = win(&core, w2).ui.place_at.unwrap();
        sys.0.lock().unwrap().titles = vec![(31, window_title_marker(w2))];
        redeclare(&mut core, w2);
        let shared = Mutex::new(core);
        frame_of(&ctx, &shared, w2, false);
        assert_eq!(sys.0.lock().unwrap().ops, vec![Op::Move(31, x, y), Op::Title(31), Op::Show(31)]);
        // 2 回目の描画では、もう動かさない
        frame_of(&ctx, &shared, w2, false);
        assert_eq!(sys.0.lock().unwrap().ops.len(), 3);
    }

    /// ハンドルが全く分からないときも、隠れたままにはしない (egui の `Visible(true)`)
    #[test]
    fn hidden_window_without_hwnd_is_shown_by_egui_command() {
        let (mut core, sys, ctx, w1, ids) = drag_ready(2);
        core.with_window(w1, |c| c.run(&ctx, Action::MoveToNewWindow(ids[1])));
        core.pump(&ctx);
        let w2 = core.windows.last().unwrap().ui.id;
        redeclare(&mut core, w2);
        let shared = Mutex::new(core);
        frame_of(&ctx, &shared, w2, false);
        assert!(sys.0.lock().unwrap().shows.is_empty());
        assert!(win(&shared.lock().unwrap(), w2).ui.shown);
    }

    // ---- 再レビューの指摘への回帰テスト ----

    /// 本番と同じ経路で 1 フレーム: ホストの入力のフック (`core_raw_input_hook`) → `editor_window_frame`
    fn prod_frame(
        ctx: &egui::Context,
        shared: &Mutex<Core>,
        wid: WindowId,
        events: Vec<egui::Event>,
        mods: Modifiers,
        focused: bool,
        t: &mut f64,
    ) -> egui::FullOutput {
        prod_frame_in(ctx, shared, wid, events, mods, focused, t, None)
    }

    /// `prod_frame` に、ウィンドウの内側の位置 (画面の点) も渡せる版
    #[allow(clippy::too_many_arguments)]
    fn prod_frame_in(
        ctx: &egui::Context,
        shared: &Mutex<Core>,
        wid: WindowId,
        events: Vec<egui::Event>,
        mods: Modifiers,
        focused: bool,
        t: &mut f64,
        inner: Option<egui::Rect>,
    ) -> egui::FullOutput {
        *t += 0.05;
        let vid = window_viewport_id(wid);
        let mut raw = egui::RawInput {
            viewport_id: vid,
            time: Some(*t),
            events,
            modifiers: mods,
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
            ..Default::default()
        };
        raw.viewports.clear();
        raw.viewports.insert(
            vid,
            egui::ViewportInfo {
                focused: Some(focused),
                inner_rect: inner,
                ..Default::default()
            },
        );
        core_raw_input_hook(shared, ctx, &mut raw);
        ctx.run(raw, |ctx| editor_window_frame(shared, wid, ctx))
    }

    /// 取り出した持ち越しの入力が本文へ届く前に、保留中のタブの移動が選択を切り替えない
    /// (本番の `editor_window_frame` は、描画の前に `pump` を呼ぶ)
    #[test]
    fn pending_move_waits_until_hooked_input_is_applied_in_real_frame() {
        let (mut core, _, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let b = add_tab(&mut core, w1);
        let d = win(&core, w2).tabs[0];
        let shared = Mutex::new(core);
        let mut t = 0.0;
        for _ in 0..3 {
            prod_frame(&ctx, &shared, w2, vec![], Modifiers::NONE, true, &mut t);
        }
        {
            let mut c = shared.lock().unwrap();
            assert!(win(&c, w2).ui.editor_focused, "編集欄にフォーカスがある");
            c.window_mut(w2).unwrap().ui.deferred_events = Some((Some(d), vec![text_ev("a")]));
            c.sh.requests.push(Request::MoveToWindow { doc: b, to: w2 });
        }
        prod_frame(&ctx, &shared, w2, vec![], Modifiers::NONE, true, &mut t);
        let c = shared.lock().unwrap();
        assert_eq!(c.docs[&d].text, "a", "入力は移る前の文書へ入る");
        assert_eq!(c.docs[&b].text, "", "移ってきた文書には入らない");
        // 入力が反映された後のフレームの最後の `pump` で移る
        assert_eq!(tabs_of(&c, w2), vec![d, b]);
        assert!(c.sh.requests.is_empty());
        assert!(!win(&c, w2).ui.in_flight);
        drop(c);
        // 以後の入力は、移ってきた文書へ入る
        prod_frame(&ctx, &shared, w2, vec![text_ev("z")], Modifiers::NONE, true, &mut t);
        prod_frame(&ctx, &shared, w2, vec![], Modifiers::NONE, true, &mut t);
        let c = shared.lock().unwrap();
        assert_eq!(c.docs[&d].text, "a");
        assert_eq!(c.docs[&b].text, "z");
    }

    /// タブを切り離した後、元のウィンドウに差し込む「ボタンを離した」通知が、残ったタブ
    /// (取り除いたタブの後ろにいたタブ) に当たって、並べ替え・選択を起こさない
    /// (タブの部品の egui の id を、描く順ではなく文書の id で決める)
    #[test]
    fn tear_off_release_does_not_reorder_or_select_neighbours() {
        let (mut core, _, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        let c = add_tab(&mut core, w1);
        core.window_mut(w1).unwrap().ui.active = 0;
        let shared = Mutex::new(core);
        let mut t = 0.0;
        for _ in 0..3 {
            prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        }
        let center = {
            let g = shared.lock().unwrap();
            let r = win(&g, w1).ui.tab_rects_local.iter().find(|(id, _)| *id == b).unwrap().1;
            r.center()
        };
        let ptr = |p: egui::Pos2| egui::Event::PointerMoved(p);
        let press = |p: egui::Pos2, pressed: bool| egui::Event::PointerButton {
            pos: p,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        prod_frame(&ctx, &shared, w1, vec![ptr(center), press(center, true)], Modifiers::NONE, true, &mut t);
        // 実際に描いた A の矩形から、A の中心より左の解放位置を決める (タブ幅が変わっても成り立つ)
        let a_center = {
            let g = shared.lock().unwrap();
            let r = win(&g, w1).ui.tab_rects_local.iter().find(|(id, _)| *id == a).unwrap().1;
            r.center()
        };
        let moved = egui::pos2(a_center.x - 20.0, center.y);
        assert!(moved.x < a_center.x && moved.x < center.x, "解放位置は A の中心より左");
        prod_frame(&ctx, &shared, w1, vec![ptr(moved)], Modifiers::NONE, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![ptr(moved - egui::vec2(1.0, 0.0))], Modifiers::NONE, true, &mut t);
        assert!(
            ctx.input_for(window_viewport_id(w1), |i| i.pointer.is_decidedly_dragging()),
            "B がドラッグされている"
        );
        {
            let mut g = shared.lock().unwrap();
            // 切り離し: B は別のウィンドウへ行き、元のウィンドウには離した通知が差し込まれる
            assert!(g.move_doc(b, w2, 0));
            g.window_mut(w1).unwrap().ui.synth_release = true;
            g.window_mut(w1).unwrap().ui.pointer_pos = Some(moved);
            assert_eq!(tabs_of(&g, w1), vec![a, c]);
        }
        for _ in 0..3 {
            prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        }
        let g = shared.lock().unwrap();
        assert_eq!(tabs_of(&g, w1), vec![a, c], "残ったタブの順序は変わらない");
        assert_eq!(win(&g, w1).ui.active, 0, "残ったタブが選択されない");
    }

    /// 同じウィンドウの中のタブの並べ替えの準備: タブ 3 つ (a, b, c)、c を選択し、a を押して
    /// ドラッグを始めた状態。検索バーは開いておく (Esc が渡ったかを見るため)
    fn reorder_ready() -> (Mutex<Core>, FakeSys, egui::Context, WindowId, [u64; 3], f64) {
        let (shared, sys, ctx, w1, ids, t) = reorder_ready_with(3, 0);
        (shared, sys, ctx, w1, [ids[0], ids[1], ids[2]], t)
    }

    /// タブ `n` 個、最後のタブを選択し、`drag` 番目のタブを押してドラッグを始めた状態
    fn reorder_ready_with(n: usize, drag: usize) -> (Mutex<Core>, FakeSys, egui::Context, WindowId, Vec<u64>, f64) {
        let (shared, sys, ctx, w1, ids, mut t) = reorder_pressed(n, drag);
        let p = tab_center(&shared, w1, ids[drag]);
        // egui がドラッグとみなすまで少し動かす (まだ隣のタブの中央は越えない)
        let q = p + egui::vec2(8.0, 0.0);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(q)], Modifiers::NONE, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(q + egui::vec2(1.0, 0.0))], Modifiers::NONE, true, &mut t);
        assert!(ctx.input_for(window_viewport_id(w1), |i| i.pointer.is_decidedly_dragging()));
        (shared, sys, ctx, w1, ids, t)
    }

    /// タブ `n` 個、最後のタブを選択し、`drag` 番目のタブの上でボタンを押しただけ (まだ動かしていない) の状態
    fn reorder_pressed(n: usize, drag: usize) -> (Mutex<Core>, FakeSys, egui::Context, WindowId, Vec<u64>, f64) {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let mut ids = vec![win(&core, w1).tabs[0]];
        for _ in 1..n {
            ids.push(add_tab(&mut core, w1));
        }
        core.window_mut(w1).unwrap().ui.active = n - 1;
        core.window_mut(w1).unwrap().ui.find.open = true;
        let shared = Mutex::new(core);
        let mut t = 0.0;
        for _ in 0..3 {
            prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        }
        let p = tab_center(&shared, w1, ids[drag]);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(p), reorder_press(p, true)], Modifiers::NONE, true, &mut t);
        (shared, sys, ctx, w1, ids, t)
    }

    fn tab_center(shared: &Mutex<Core>, wid: WindowId, doc: u64) -> egui::Pos2 {
        let g = shared.lock().unwrap();
        win(&g, wid).ui.tab_rects_local.iter().find(|(id, _)| *id == doc).unwrap().1.center()
    }

    fn reorder_ptr(p: egui::Pos2) -> egui::Event {
        egui::Event::PointerMoved(p)
    }

    fn reorder_press(p: egui::Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos: p,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        }
    }

    fn esc_key(pressed: bool) -> egui::Event {
        egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }

    fn active_doc(shared: &Mutex<Core>, wid: WindowId) -> u64 {
        let g = shared.lock().unwrap();
        let w = win(&g, wid);
        w.tabs[w.ui.active]
    }

    /// まとめたタブが列の見えている範囲より広くても、端まで並べ替えられる
    #[test]
    fn drag_reorder_moves_a_block_wider_than_the_bar() {
        let (mut core, _sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let mut ids = vec![win(&core, w1).tabs[0]];
        for _ in 1..14 {
            ids.push(add_tab(&mut core, w1));
        }
        core.window_mut(w1).unwrap().ui.active = 0;
        core.window_mut(w1).unwrap().ui.tab_sel = ids[..10].to_vec();
        let shared = Mutex::new(core);
        let mut t = 0.0;
        let fr = |ev: Vec<egui::Event>, t: &mut f64| {
            prod_frame(&ctx, &shared, w1, ev, Modifiers::NONE, true, t);
        };
        for _ in 0..3 {
            fr(vec![], &mut t);
        }
        let p = tab_center(&shared, w1, ids[0]);
        fr(vec![reorder_ptr(p), reorder_press(p, true)], &mut t);
        fr(vec![reorder_ptr(p + egui::vec2(8.0, 0.0))], &mut t);
        fr(vec![reorder_ptr(p + egui::vec2(9.0, 0.0))], &mut t);
        // 右端へ: まとめて末尾へ (列の端で止めている間にスクロールで進む)
        for _ in 0..200 {
            fr(vec![reorder_ptr(egui::pos2(790.0, p.y))], &mut t);
        }
        let want: Vec<u64> = ids[10..].iter().chain(ids[..10].iter()).copied().collect();
        assert_eq!(tabs_of(&shared.lock().unwrap(), w1), want);
        // 左端へ: まとめて先頭へ (列の端で止めている間にスクロールで戻る)
        for _ in 0..200 {
            fr(vec![reorder_ptr(egui::pos2(5.0, p.y))], &mut t);
        }
        assert_eq!(tabs_of(&shared.lock().unwrap(), w1), ids);
    }

    /// 列からはみ出すほどタブが多いときも、列の端で止めておけば、見えていないタブの間へ進める
    #[test]
    fn drag_reorder_scrolls_at_the_edge_of_a_long_bar() {
        let (mut core, _sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let mut ids = vec![win(&core, w1).tabs[0]];
        for _ in 1..30 {
            ids.push(add_tab(&mut core, w1));
        }
        core.window_mut(w1).unwrap().ui.active = 0;
        core.window_mut(w1).unwrap().ui.tab_sel = ids[..10].to_vec();
        let shared = Mutex::new(core);
        let mut t = 0.0;
        let fr = |ev: Vec<egui::Event>, t: &mut f64| {
            prod_frame(&ctx, &shared, w1, ev, Modifiers::NONE, true, t);
        };
        for _ in 0..3 {
            fr(vec![], &mut t);
        }
        let p = tab_center(&shared, w1, ids[0]);
        fr(vec![reorder_ptr(p), reorder_press(p, true)], &mut t);
        fr(vec![reorder_ptr(p + egui::vec2(8.0, 0.0))], &mut t);
        fr(vec![reorder_ptr(p + egui::vec2(9.0, 0.0))], &mut t);
        for _ in 0..400 {
            fr(vec![reorder_ptr(egui::pos2(790.0, p.y))], &mut t);
        }
        let want: Vec<u64> = ids[10..].iter().chain(ids[..10].iter()).copied().collect();
        assert_eq!(tabs_of(&shared.lock().unwrap(), w1), want, "末尾まで");
        for _ in 0..400 {
            fr(vec![reorder_ptr(egui::pos2(5.0, p.y))], &mut t);
        }
        assert_eq!(tabs_of(&shared.lock().unwrap(), w1), ids, "先頭まで");
    }

    /// 複数選択したタブの 1 つをドラッグすると、選択したタブがまとめて並んで動く
    /// (離れていたタブは、つかんだタブのところへ集まる)。Esc で元の並びへ戻る
    #[test]
    fn drag_reorder_moves_multi_selected_tabs_as_a_block() {
        let (shared, _sys, ctx, w1, ids, mut t) = reorder_pressed(4, 0);
        let (a, b, c, d) = (ids[0], ids[1], ids[2], ids[3]);
        {
            let mut g = shared.lock().unwrap();
            let w = g.window_mut(w1).unwrap();
            w.ui.tab_sel = vec![a, c];
            w.ui.active = 0; // 選択中のタブは複数選択の中
        }
        let fr = |ev: Vec<egui::Event>, t: &mut f64| {
            prod_frame(&ctx, &shared, w1, ev, Modifiers::NONE, true, t);
        };
        let p = tab_center(&shared, w1, a);
        fr(vec![reorder_ptr(p + egui::vec2(8.0, 0.0))], &mut t);
        fr(vec![reorder_ptr(p + egui::vec2(9.0, 0.0))], &mut t);
        fr(vec![], &mut t);
        let r = shared.lock().unwrap().window(w1).unwrap().ui.tab_reorder.clone().unwrap();
        assert_eq!(r.members(), vec![a, c]);
        // 動かし始めた位置のまま: a と c が先頭に集まる
        assert_eq!(tabs_of(&shared.lock().unwrap(), w1), vec![a, c, b, d]);
        // 右端まで: まとめて末尾へ
        let dc = tab_center(&shared, w1, d);
        fr(vec![reorder_ptr(egui::pos2(dc.x + 400.0, dc.y))], &mut t);
        fr(vec![], &mut t);
        assert_eq!(tabs_of(&shared.lock().unwrap(), w1), vec![b, d, a, c]);
        // Esc: 始めたときの並びへ
        fr(vec![esc_key(true)], &mut t);
        fr(vec![esc_key(false)], &mut t);
        assert_eq!(tabs_of(&shared.lock().unwrap(), w1), vec![a, b, c, d]);
    }

    /// タブ 1 つを動かすときは、つかんだ位置のままポインタに付けて描いたタブが、隣のタブの幅の
    /// 6 割まで重なったら入れ替わる (PDF手書きと同じ)
    #[test]
    fn drag_reorder_swaps_at_sixty_percent_of_the_neighbour() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        let c = add_tab(&mut core, w1);
        let shared = Mutex::new(core);
        let mut t = 0.0;
        let fr = |ev: Vec<egui::Event>, t: &mut f64| {
            prod_frame(&ctx, &shared, w1, ev, Modifiers::NONE, true, t);
        };
        for _ in 0..3 {
            fr(vec![], &mut t);
        }
        let ra = shared.lock().unwrap().window(w1).unwrap().ui.tab_rects_local[0].1;
        let w = ra.width();
        // a の左端から幅の 6 割の所 (題名の上。右端には「×」がある) を押してドラッグを始める
        let p = egui::pos2(ra.left() + w * 0.6, ra.center().y);
        fr(vec![reorder_ptr(p), reorder_press(p, true)], &mut t);
        fr(vec![reorder_ptr(p + egui::vec2(8.0, 0.0))], &mut t);
        fr(vec![reorder_ptr(p + egui::vec2(9.0, 0.0))], &mut t);
        let grab = shared.lock().unwrap().window(w1).unwrap().ui.tab_reorder.clone().unwrap().grab_x;
        assert!((grab - w * 0.6).abs() < 1.0, "{grab}");
        let rb = shared.lock().unwrap().window(w1).unwrap().ui.tab_rects_local[1].1;
        // a の右端 (ポインタ - 幅の 6 割 + 幅) が、b の左端から b の幅の 6 割の所に届くポインタの位置
        let edge = rb.left() + rb.width() * 0.6 - w * 0.4;
        let q = egui::pos2(edge - 3.0, rb.center().y);
        fr(vec![reorder_ptr(q)], &mut t);
        fr(vec![], &mut t);
        assert_eq!(tabs_of(&shared.lock().unwrap(), w1), vec![a, b, c], "b の 6 割まではまだ入っていない");
        let q = egui::pos2(edge + 3.0, rb.center().y);
        fr(vec![reorder_ptr(q)], &mut t);
        fr(vec![], &mut t);
        assert_eq!(tabs_of(&shared.lock().unwrap(), w1), vec![b, a, c]);
        drop(sys);
    }

    /// 同じウィンドウの中のドラッグ: タブの並びがポインタに合わせてその場で変わり (縦線を出して
    /// 離したときに動かすのではない)、ドラッグ中のタブは枠で目立たせる。ドラッグを始めたら
    /// つかんだタブを選択中にする。同じ位置に留まっても行き来しない
    #[test]
    fn drag_reorder_within_window_moves_tabs_live() {
        let (shared, _sys, ctx, w1, [a, b, c], mut t) = reorder_ready();
        let fr = |ev: Vec<egui::Event>, t: &mut f64| {
            prod_frame(&ctx, &shared, w1, ev, Modifiers::NONE, true, t);
        };
        {
            let g = shared.lock().unwrap();
            assert_eq!(tabs_of(&g, w1), vec![a, b, c], "b の中央はまだ越えていない");
            let r = win(&g, w1).ui.tab_reorder.clone().expect("ドラッグ中のタブを控える (枠を付ける)");
            assert_eq!((r.doc, r.orig_order, r.cancelled), (a, vec![a, b, c], false));
            // タブの中央を押してつかんだ (つかんだ位置 = タブの幅の半分)
            let w = win(&g, w1).ui.tab_rects_local[0].1.width();
            assert!((r.grab_x - w / 2.0).abs() < 1.0, "{} vs {}", r.grab_x, w / 2.0);
        }
        // b の中央を越えた: 離す前に並びが変わる
        let bc = tab_center(&shared, w1, b);
        let p = egui::pos2(bc.x + 10.0, bc.y);
        fr(vec![reorder_ptr(p)], &mut t);
        fr(vec![], &mut t);
        assert_eq!(tabs_of(&shared.lock().unwrap(), w1), vec![b, a, c]);
        assert_eq!(active_doc(&shared, w1), a, "ドラッグを始めたら、つかんだタブを選択中にする");
        // 同じ位置のまま何フレームか: 元へ戻らない (ちらつかない)
        for k in 0..4 {
            fr(vec![reorder_ptr(p + egui::vec2(k as f32 * 0.5, 0.0))], &mut t);
            assert_eq!(tabs_of(&shared.lock().unwrap(), w1), vec![b, a, c], "frame {k}");
        }
        // c の中央も越えた
        let cc = tab_center(&shared, w1, c);
        let p = egui::pos2(cc.x + 10.0, cc.y);
        fr(vec![reorder_ptr(p)], &mut t);
        fr(vec![], &mut t);
        assert_eq!(tabs_of(&shared.lock().unwrap(), w1), vec![b, c, a]);
        // 左へ戻る: b の中央より左まで
        let bc = tab_center(&shared, w1, b);
        let p = egui::pos2(bc.x - 10.0, bc.y);
        fr(vec![reorder_ptr(p)], &mut t);
        fr(vec![], &mut t);
        assert_eq!(tabs_of(&shared.lock().unwrap(), w1), vec![a, b, c]);
        let cc = tab_center(&shared, w1, c);
        let p = egui::pos2(cc.x + 10.0, cc.y);
        fr(vec![reorder_ptr(p)], &mut t);
        fr(vec![], &mut t);
        assert_eq!(tabs_of(&shared.lock().unwrap(), w1), vec![b, c, a]);
        // 離す: 並びはそのまま、動かしたタブが選択される
        fr(vec![reorder_press(p, false)], &mut t);
        for _ in 0..2 {
            fr(vec![], &mut t);
        }
        let g = shared.lock().unwrap();
        assert_eq!(tabs_of(&g, w1), vec![b, c, a]);
        assert_eq!(win(&g, w1).ui.active, 2, "動かしたタブを選択");
        assert_eq!(win(&g, w1).ui.tab_reorder, None);
        assert!(g.sh.drag.is_none(), "切り離していない");
        assert_eq!(win(&g, w1).ui.find.open, true);
    }

    /// 並べ替えの途中の Esc: 元の位置へ戻して取り消す。選択は変えず、Esc は検索バーへ渡さない
    /// (押し続けても離すまで渡さない)。取り消した後は、動かしても並べ替えず、離しても選択しない
    #[test]
    fn drag_reorder_within_window_cancelled_by_esc() {
        let (shared, sys, ctx, w1, [a, b, c], mut t) = reorder_ready();
        let fr = |ev: Vec<egui::Event>, t: &mut f64| {
            prod_frame(&ctx, &shared, w1, ev, Modifiers::NONE, true, t);
        };
        let cc = tab_center(&shared, w1, c);
        let p = egui::pos2(cc.x + 10.0, cc.y);
        fr(vec![reorder_ptr(p)], &mut t);
        fr(vec![], &mut t);
        assert_eq!(tabs_of(&shared.lock().unwrap(), w1), vec![b, c, a]);
        // Esc (ボタンは押したまま)
        sys.0.lock().unwrap().esc = true;
        fr(vec![esc_key(true)], &mut t);
        fr(vec![], &mut t);
        {
            let g = shared.lock().unwrap();
            assert_eq!(tabs_of(&g, w1), vec![a, b, c], "元の位置へ戻る");
            assert_eq!(win(&g, w1).ui.tab_reorder.as_ref().map(|r| r.cancelled), Some(true));
            assert!(win(&g, w1).ui.find.open, "取り消しの Esc で検索バーを閉じない");
            assert!(g.sh.esc_consumed, "押し続けている間も渡さない");
        }
        assert_eq!(active_doc(&shared, w1), c, "選択は変わらない");
        // 押し続け (キーリピート) も渡さない
        fr(vec![esc_key(true)], &mut t);
        assert!(win(&shared.lock().unwrap(), w1).ui.find.open);
        // 取り消した後は動かしても並べ替えない
        let bc = tab_center(&shared, w1, b);
        fr(vec![reorder_ptr(egui::pos2(bc.x + 10.0, bc.y))], &mut t);
        fr(vec![], &mut t);
        assert_eq!(tabs_of(&shared.lock().unwrap(), w1), vec![a, b, c]);
        // 離す: 並びも選択も変わらない
        sys.0.lock().unwrap().esc = false;
        fr(vec![esc_key(false), reorder_press(egui::pos2(bc.x + 10.0, bc.y), false)], &mut t);
        for _ in 0..2 {
            fr(vec![], &mut t);
        }
        {
            let g = shared.lock().unwrap();
            assert_eq!(tabs_of(&g, w1), vec![a, b, c]);
            assert_eq!(win(&g, w1).ui.active, 2);
            assert_eq!(win(&g, w1).ui.tab_reorder, None);
            assert!(!g.sh.esc_consumed);
            assert!(win(&g, w1).ui.find.open);
        }
        // その後の独立した Esc は、従来どおり検索バーを閉じる
        fr(vec![esc_key(true), esc_key(false)], &mut t);
        fr(vec![], &mut t);
        assert!(!win(&shared.lock().unwrap(), w1).ui.find.open);
    }

    /// 並べ替えの途中のタブを動かさないうちの Esc も取り消し (並びはそのまま) で、検索バーへ渡さない。
    /// ドラッグしていないときの Esc は検索バーを閉じる
    #[test]
    fn drag_reorder_esc_without_move_is_swallowed() {
        let (shared, _sys, ctx, w1, [a, b, c], mut t) = reorder_ready();
        let fr = |ev: Vec<egui::Event>, t: &mut f64| {
            prod_frame(&ctx, &shared, w1, ev, Modifiers::NONE, true, t);
        };
        fr(vec![esc_key(true), esc_key(false)], &mut t);
        fr(vec![], &mut t);
        {
            let g = shared.lock().unwrap();
            assert_eq!(tabs_of(&g, w1), vec![a, b, c]);
            assert!(win(&g, w1).ui.find.open);
            assert!(!g.sh.esc_consumed, "同じ入力で離された: 抑止は残さない");
        }
        // 離した後と同じ入力の Esc (解放が先) は取り消しではない
        let p = tab_center(&shared, w1, a);
        fr(vec![reorder_press(p, false), esc_key(true), esc_key(false)], &mut t);
        fr(vec![], &mut t);
        assert!(!win(&shared.lock().unwrap(), w1).ui.find.open, "ドラッグの後の Esc は渡す");
    }

    /// 隣のタブの中央を越える動きと、ボタンの解放が同じ入力に届いても、離した位置まで並べ替えて
    /// 動かしたタブを選択する
    #[test]
    fn drag_reorder_applies_the_release_position() {
        let (shared, _sys, ctx, w1, [a, b, c], mut t) = reorder_ready();
        let cc = tab_center(&shared, w1, c);
        let p = egui::pos2(cc.x + 10.0, cc.y);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(p), reorder_press(p, false)], Modifiers::NONE, true, &mut t);
        for _ in 0..2 {
            prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        }
        let g = shared.lock().unwrap();
        assert_eq!(tabs_of(&g, w1), vec![b, c, a]);
        assert_eq!(win(&g, w1).ui.active, 2, "動かしたタブを選択");
    }

    /// 離した後に同じ入力の中でポインタが動いても、行き先は離した位置で決める
    #[test]
    fn drag_reorder_uses_the_release_event_position() {
        let (shared, _sys, ctx, w1, [a, b, c], mut t) = reorder_ready();
        let bc = tab_center(&shared, w1, b);
        let cc = tab_center(&shared, w1, c);
        let at = egui::pos2(bc.x + 10.0, bc.y); // b と c の間 (c の中央より左)
        let after = egui::pos2(cc.x + 10.0, cc.y); // c の中央より右
        prod_frame(
            &ctx,
            &shared,
            w1,
            vec![reorder_ptr(at), reorder_press(at, false), reorder_ptr(after)],
            Modifiers::NONE,
            true,
            &mut t,
        );
        for _ in 0..2 {
            prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        }
        let g = shared.lock().unwrap();
        assert_eq!(tabs_of(&g, w1), vec![b, a, c]);
        assert_eq!(win(&g, w1).ui.active, 1, "動かしたタブを選択");
    }

    /// egui がドラッグとみなすのと同じ入力に届いた Esc も、並べ替えの取り消しになる
    /// (検索バーへ渡さず、その後で動かしても並べ替えない)
    #[test]
    fn drag_reorder_esc_in_the_same_input_as_the_drag_start() {
        let (shared, _sys, ctx, w1, ids, mut t) = reorder_pressed(3, 0);
        let p = tab_center(&shared, w1, ids[0]);
        prod_frame(
            &ctx,
            &shared,
            w1,
            vec![reorder_ptr(p + egui::vec2(20.0, 0.0)), esc_key(true), esc_key(false)],
            Modifiers::NONE,
            true,
            &mut t,
        );
        let cc = tab_center(&shared, w1, ids[2]);
        let q = egui::pos2(cc.x + 10.0, cc.y);
        for _ in 0..3 {
            prod_frame(&ctx, &shared, w1, vec![reorder_ptr(q)], Modifiers::NONE, true, &mut t);
        }
        {
            let g = shared.lock().unwrap();
            assert_eq!(tabs_of(&g, w1), ids, "取り消したので並べ替えない");
            assert!(win(&g, w1).ui.find.open, "Esc は検索バーへ渡さない");
        }
        prod_frame(&ctx, &shared, w1, vec![reorder_press(q, false)], Modifiers::NONE, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        let g = shared.lock().unwrap();
        assert_eq!(tabs_of(&g, w1), ids);
        assert_eq!(win(&g, w1).ui.active, 2, "選択は変わらない");
        assert_eq!(win(&g, w1).ui.tab_reorder, None);
    }

    /// ドラッグの途中で他のタブが閉じられても、Esc では残ったタブとの前後関係で元へ戻す
    #[test]
    fn drag_reorder_esc_restores_relative_order_after_a_close() {
        // a, b, c, d の c をドラッグ
        let (shared, sys, ctx, w1, ids, mut t) = reorder_ready_with(4, 2);
        let (a, b, c, d) = (ids[0], ids[1], ids[2], ids[3]);
        let ac = tab_center(&shared, w1, a);
        let p = egui::pos2(ac.x - 10.0, ac.y);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(p)], Modifiers::NONE, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        assert_eq!(tabs_of(&shared.lock().unwrap(), w1), vec![c, a, b, d]);
        {
            // a を閉じる (未保存の変更は無いので、そのまま閉じる)
            let mut g = shared.lock().unwrap();
            let ctx2 = ctx.clone();
            g.with_window(w1, |cw| cw.run(&ctx2, Action::Close(1)));
            assert_eq!(tabs_of(&g, w1), vec![c, b, d]);
        }
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(p)], Modifiers::NONE, true, &mut t);
        sys.0.lock().unwrap().esc = true;
        prod_frame(&ctx, &shared, w1, vec![esc_key(true)], Modifiers::NONE, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        assert_eq!(tabs_of(&shared.lock().unwrap(), w1), vec![b, c, d], "b の後ろ・d の前へ戻る");
    }

    /// 複数選択の外のタブをドラッグすると複数選択が解けて見えるが、Esc で選択中のタブも
    /// 複数選択も始める前のものへ戻る
    #[test]
    fn drag_reorder_esc_restores_the_multi_selection() {
        let (shared, _sys, ctx, w1, ids, mut t) = reorder_pressed(4, 0);
        let (a, c, d) = (ids[0], ids[2], ids[3]);
        shared.lock().unwrap().window_mut(w1).unwrap().ui.tab_sel = vec![c, d];
        let fr = |ev: Vec<egui::Event>, t: &mut f64| {
            prod_frame(&ctx, &shared, w1, ev, Modifiers::NONE, true, t);
        };
        let p = tab_center(&shared, w1, a);
        fr(vec![reorder_ptr(p + egui::vec2(8.0, 0.0))], &mut t);
        fr(vec![reorder_ptr(p + egui::vec2(9.0, 0.0))], &mut t);
        fr(vec![], &mut t);
        {
            let g = shared.lock().unwrap();
            let w = win(&g, w1);
            assert_eq!(w.tabs[w.ui.active], a, "つかんだタブが選択中");
            assert!(w.ui.tab_sel.is_empty(), "選択中のタブが外に出たので、複数選択は解けて見える");
        }
        fr(vec![esc_key(true)], &mut t);
        fr(vec![esc_key(false)], &mut t);
        fr(vec![], &mut t);
        let g = shared.lock().unwrap();
        let w = win(&g, w1);
        assert_eq!(w.tabs[w.ui.active], d, "選択中のタブが戻る");
        assert_eq!(w.ui.tab_sel, vec![c, d], "複数選択も戻る");
    }

    /// 切り離しを待たせている間 (使えるウィンドウがまだ無い) の Esc: 並べ替えを取り消し、
    /// 待たせている切り離しも取り下げる
    #[test]
    fn drag_reorder_esc_cancels_a_pending_tear_off() {
        let (shared, sys, ctx, w1, [a, b, c], mut t) = reorder_ready();
        let cc = tab_center(&shared, w1, c);
        let p = egui::pos2(cc.x + 10.0, cc.y);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(p)], Modifiers::NONE, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        {
            let mut g = shared.lock().unwrap();
            assert_eq!(tabs_of(&g, w1), vec![b, c, a]);
            // 列の外へ出して切り離しを頼んだが、使えるウィンドウがまだ無くて待っている
            g.sh.tear_wait = Some((w1, a));
            g.sh.requests.push(Request::TearOff { from: w1, doc: a });
        }
        sys.0.lock().unwrap().esc = true;
        prod_frame(&ctx, &shared, w1, vec![esc_key(true)], Modifiers::NONE, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        let g = shared.lock().unwrap();
        assert_eq!(tabs_of(&g, w1), vec![a, b, c]);
        assert_eq!(win(&g, w1).tabs[win(&g, w1).ui.active], c, "選択もドラッグを始める前のタブへ");
        assert_eq!(g.sh.tear_wait, None);
        assert!(!g.sh.requests.contains(&Request::TearOff { from: w1, doc: a }));
        assert!(win(&g, w1).ui.find.open);
    }

    /// Ctrl・Shift を押しながら押したタブは、動かしてもドラッグを始めない (複数選択のクリック)
    #[test]
    fn tab_pressed_with_ctrl_or_shift_does_not_start_a_drag() {
        for mods in [Modifiers::COMMAND, Modifiers::SHIFT] {
            let (mut core, _sys, ctx) = core_with_sys();
            let w1 = core.add_window();
            let a = win(&core, w1).tabs[0];
            let b = add_tab(&mut core, w1);
            let c = add_tab(&mut core, w1);
            let shared = Mutex::new(core);
            let mut t = 0.0;
            for _ in 0..3 {
                prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
            }
            let p = tab_center(&shared, w1, a);
            // 押した入力には Ctrl・Shift が付いている。同じフレームのうちに離した (フレームの修飾キーは無し)
            // ときも、押したときの状態で見る
            let press = egui::Event::PointerButton {
                pos: p,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: mods,
            };
            // 同じフレームに、修飾キーなしで押して離した後の押下 (最後の押下の状態で見る)
            let plain = |pressed| egui::Event::PointerButton {
                pos: p,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            };
            prod_frame(&ctx, &shared, w1, vec![reorder_ptr(p), plain(true), plain(false), press], Modifiers::NONE, true, &mut t);
            for k in 1..6 {
                let q = p + egui::vec2(k as f32 * 20.0, 0.0);
                prod_frame(&ctx, &shared, w1, vec![reorder_ptr(q)], Modifiers::NONE, true, &mut t);
            }
            let g = shared.lock().unwrap();
            assert_eq!(win(&g, w1).ui.tab_reorder, None, "{mods:?}");
            assert_eq!(tabs_of(&g, w1), vec![a, b, c]);
        }
    }

    /// 動かさずに長く押しただけでは、ドラッグを始めない (選択も変えない)
    #[test]
    fn long_press_without_moving_does_not_start_a_drag() {
        let (shared, _sys, ctx, w1, ids, mut t) = reorder_pressed(3, 0);
        let p = tab_center(&shared, w1, ids[0]);
        for _ in 0..30 {
            prod_frame(&ctx, &shared, w1, vec![reorder_ptr(p + egui::vec2(1.0, 0.0))], Modifiers::NONE, true, &mut t);
        }
        let g = shared.lock().unwrap();
        assert_eq!(win(&g, w1).ui.tab_reorder, None);
        assert_eq!(win(&g, w1).ui.active, 2);
    }

    /// タブ 3 つ (a・b・c)、a・b を複数選択 (選択中 a) にして、フレームを回した状態
    fn multi_sel_ready() -> (Mutex<Core>, egui::Context, WindowId, Vec<u64>, f64) {
        let (mut core, _sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let mut ids = vec![win(&core, w1).tabs[0]];
        for _ in 1..3 {
            ids.push(add_tab(&mut core, w1));
        }
        {
            let ui = &mut core.window_mut(w1).unwrap().ui;
            ui.active = 0;
            ui.tab_sel = vec![ids[0], ids[1]];
        }
        let shared = Mutex::new(core);
        let mut t = 0.0;
        for _ in 0..3 {
            prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        }
        (shared, ctx, w1, ids, t)
    }

    fn press_with(p: egui::Pos2, mods: Modifiers) -> egui::Event {
        egui::Event::PointerButton {
            pos: p,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: mods,
        }
    }

    fn release_with(p: egui::Pos2, mods: Modifiers) -> egui::Event {
        egui::Event::PointerButton {
            pos: p,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: mods,
        }
    }

    /// 押した直後の次のフレームに「7 点動く → その位置で離す」が一緒に届いても、ドラッグになる
    #[test]
    fn move_and_release_in_one_frame_is_a_drag() {
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        let p = tab_center(&shared, w1, ids[1]);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(p), press_with(p, Modifiers::NONE)], Modifiers::NONE, true, &mut t);
        let q = p + egui::vec2(7.0, 0.0);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(q), release_with(q, Modifiers::NONE)], Modifiers::NONE, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        let g = shared.lock().unwrap();
        assert_eq!(win(&g, w1).ui.tab_sel, vec![ids[0], ids[1]]);
        assert_eq!(win(&g, w1).ui.active, 1);
        assert_eq!(win(&g, w1).ui.tab_down, None);
        assert_eq!(win(&g, w1).ui.tab_reorder, None);
    }

    /// 7 点動いた後に押した位置へ戻して離しても、クリックには戻らない
    #[test]
    fn move_away_and_back_then_release_stays_a_drag() {
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        let p = tab_center(&shared, w1, ids[1]);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(p), press_with(p, Modifiers::NONE)], Modifiers::NONE, true, &mut t);
        let q = p + egui::vec2(7.0, 0.0);
        prod_frame(
            &ctx,
            &shared,
            w1,
            vec![reorder_ptr(q), reorder_ptr(p), release_with(p, Modifiers::NONE)],
            Modifiers::NONE,
            true,
            &mut t,
        );
        prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        let g = shared.lock().unwrap();
        assert_eq!(win(&g, w1).ui.tab_sel, vec![ids[0], ids[1]]);
        assert_eq!(win(&g, w1).ui.active, 1);
    }

    /// 同じフレームの「離す → 押し直す」: 最初の解放は、最初の押下の操作として終わる
    /// (Ctrl 付きで押して Ctrl 付きで離す → 切り替え。押し直しの修飾は使わない)
    #[test]
    fn release_then_repress_in_one_frame_ends_the_first_press_first() {
        // Ctrl 付きで押す → 解放 (Ctrl 付き) → Ctrl なしで再押下: 切り替え (b が外れる)
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        let p = tab_center(&shared, w1, ids[1]);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(p), press_with(p, Modifiers::COMMAND)], Modifiers::COMMAND, true, &mut t);
        prod_frame(
            &ctx,
            &shared,
            w1,
            vec![release_with(p, Modifiers::COMMAND), press_with(p, Modifiers::NONE)],
            Modifiers::NONE,
            true,
            &mut t,
        );
        prod_frame(&ctx, &shared, w1, vec![release_with(p, Modifiers::NONE)], Modifiers::NONE, true, &mut t);
        {
            let g = shared.lock().unwrap();
            // 最初は Toggle (b が外れて複数選択が解ける)、次の押して離しは Select (b)
            assert!(win(&g, w1).ui.tab_sel.is_empty());
            assert_eq!(win(&g, w1).ui.tab_down, None);
        }
        // Ctrl なしで押す → 解放 (Ctrl なし) → Ctrl 付きで再押下: 最初は Select
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        let p = tab_center(&shared, w1, ids[1]);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(p), press_with(p, Modifiers::NONE)], Modifiers::NONE, true, &mut t);
        prod_frame(
            &ctx,
            &shared,
            w1,
            vec![release_with(p, Modifiers::NONE), press_with(p, Modifiers::COMMAND)],
            Modifiers::COMMAND,
            true,
            &mut t,
        );
        // 押し直しは次のフレームで処理される (タブの操作は 1 フレームに 1 つ)
        prod_frame(&ctx, &shared, w1, vec![], Modifiers::COMMAND, true, &mut t);
        let g = shared.lock().unwrap();
        assert!(win(&g, w1).ui.tab_sel.is_empty(), "Select で複数選択が解ける");
        assert_eq!(win(&g, w1).ui.active, 1);
        assert_eq!(win(&g, w1).ui.tab_down.map(|d| (d.doc, d.cmd)), Some((ids[1], true)), "押し直しは新しい押下");
    }

    /// クリックの Ctrl・Shift は離したときの状態で見る
    #[test]
    fn click_modifiers_are_read_at_release() {
        // Ctrl 付きで押し、Ctrl を離してから離す → Select
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        let p = tab_center(&shared, w1, ids[1]);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(p), press_with(p, Modifiers::COMMAND)], Modifiers::COMMAND, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![release_with(p, Modifiers::NONE)], Modifiers::NONE, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        {
            let g = shared.lock().unwrap();
            assert!(win(&g, w1).ui.tab_sel.is_empty());
            assert_eq!(win(&g, w1).ui.active, 1, "Select");
        }
        // Ctrl なしで押し、Ctrl を押しながら離す → ToggleTabSel (b が外れ、選択中は a のまま)
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        let p = tab_center(&shared, w1, ids[1]);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(p), press_with(p, Modifiers::NONE)], Modifiers::NONE, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![release_with(p, Modifiers::COMMAND)], Modifiers::COMMAND, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        let g = shared.lock().unwrap();
        assert_eq!(win(&g, w1).ui.active, 0, "Toggle");
        assert!(win(&g, w1).ui.tab_sel.is_empty());
    }

    /// 確認の画面が出ている間は、タブを押しても動かしても、選択も並びも変わらない。
    /// 押している途中で出たら、並べ替えは元へ戻して押下を終える
    #[test]
    fn tab_strip_ignores_pointer_while_a_modal_is_open() {
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        shared.lock().unwrap().window_mut(w1).unwrap().ui.modals.push_back(Modal::Info("x".into()));
        let p = tab_center(&shared, w1, ids[1]);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(p), press_with(p, Modifiers::NONE)], Modifiers::NONE, true, &mut t);
        let q = p + egui::vec2(7.0, 0.0);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(q), release_with(q, Modifiers::NONE)], Modifiers::NONE, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(p), press_with(p, Modifiers::NONE)], Modifiers::NONE, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(p), release_with(p, Modifiers::NONE)], Modifiers::NONE, true, &mut t);
        {
            let g = shared.lock().unwrap();
            assert_eq!(win(&g, w1).ui.active, 0);
            assert_eq!(win(&g, w1).ui.tab_sel, vec![ids[0], ids[1]]);
            assert_eq!(tabs_of(&g, w1), ids);
            assert_eq!(win(&g, w1).ui.tab_down, None);
            assert_eq!(win(&g, w1).ui.modals.len(), 1);
        }
        // 押している途中で確認の画面が出た: 並べ替えは元へ戻る
        shared.lock().unwrap().window_mut(w1).unwrap().ui.modals.clear();
        prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        let pa = tab_center(&shared, w1, ids[0]);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(pa), press_with(pa, Modifiers::NONE)], Modifiers::NONE, true, &mut t);
        let cc = tab_center(&shared, w1, ids[2]);
        for x in [pa.x + 20.0, cc.x + 10.0] {
            prod_frame(&ctx, &shared, w1, vec![reorder_ptr(egui::pos2(x, pa.y))], Modifiers::NONE, true, &mut t);
        }
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(egui::pos2(cc.x + 10.0, pa.y))], Modifiers::NONE, true, &mut t);
        assert_ne!(tabs_of(&shared.lock().unwrap(), w1), ids, "並べ替えが始まっている");
        shared.lock().unwrap().window_mut(w1).unwrap().ui.modals.push_back(Modal::Info("x".into()));
        prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        let g = shared.lock().unwrap();
        assert_eq!(tabs_of(&g, w1), ids, "元の並びへ戻る");
        assert_eq!(win(&g, w1).ui.tab_reorder, None);
        assert_eq!(win(&g, w1).ui.tab_down, None);
    }

    /// 列の外 (本文) へ動かして同じ入力で離すと、そのタブが離した位置で新しいウィンドウに開く
    #[test]
    fn move_out_of_the_strip_and_release_in_one_frame_tears_off() {
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        let inner = egui::Rect::from_min_size(egui::pos2(100.0, 50.0), egui::vec2(800.0, 600.0));
        let p = tab_center(&shared, w1, ids[2]);
        {
            // a・b の複数選択ではなく、c だけを運ぶ
            let mut g = shared.lock().unwrap();
            g.window_mut(w1).unwrap().ui.tab_sel.clear();
            g.window_mut(w1).unwrap().ui.active = 2;
        }
        prod_frame_in(&ctx, &shared, w1, vec![reorder_ptr(p), press_with(p, Modifiers::NONE)], Modifiers::NONE, true, &mut t, Some(inner));
        let bar_bottom = shared.lock().unwrap().window(w1).unwrap().ui.bar_local.unwrap().bottom();
        let q = egui::pos2(p.x, bar_bottom + 100.0);
        prod_frame_in(&ctx, &shared, w1, vec![reorder_ptr(q), release_with(q, Modifiers::NONE)], Modifiers::NONE, true, &mut t, Some(inner));
        for _ in 0..3 {
            prod_frame_in(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t, Some(inner));
            shared.lock().unwrap().pump(&ctx);
        }
        let g = shared.lock().unwrap();
        assert_eq!(tabs_of(&g, w1), vec![ids[0], ids[1]], "元のウィンドウから外れる");
        assert!(g.windows.iter().any(|w| w.ui.id != w1 && w.tabs == vec![ids[2]]), "新しいウィンドウで開く");
    }

    /// 動かして離した直後に別のタブを押しても、先のドラッグは消えない
    #[test]
    fn drag_then_press_another_tab_in_one_frame_keeps_both() {
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        let pb = tab_center(&shared, w1, ids[1]);
        let pc = tab_center(&shared, w1, ids[2]);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(pb), press_with(pb, Modifiers::NONE)], Modifiers::NONE, true, &mut t);
        let q = pb + egui::vec2(7.0, 0.0);
        prod_frame(
            &ctx,
            &shared,
            w1,
            vec![reorder_ptr(q), release_with(q, Modifiers::NONE), reorder_ptr(pc), press_with(pc, Modifiers::NONE)],
            Modifiers::NONE,
            true,
            &mut t,
        );
        // 別のタブの押下は次のフレームで処理される (タブの操作は 1 フレームに 1 つ)
        prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        let g = shared.lock().unwrap();
        assert_eq!(win(&g, w1).ui.active, 1, "先のドラッグで B が選択中");
        assert_eq!(win(&g, w1).ui.tab_sel, vec![ids[0], ids[1]]);
        assert_eq!(win(&g, w1).ui.tab_down.map(|d| d.doc), Some(ids[2]));
    }

    /// 同じ入力の中の「押す → Esc → 離す」は取り消し (選択は変えず、Esc は検索バーへ渡さない)。
    /// 「押す → 離す → Esc」はクリックとして終えてから、Esc はふつうに扱う (検索バーが閉じる)
    #[test]
    fn esc_in_the_same_input_as_the_press() {
        for esc_first in [true, false] {
            let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
            shared.lock().unwrap().window_mut(w1).unwrap().ui.find.open = true;
            prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
            let p = tab_center(&shared, w1, ids[1]);
            let evs = if esc_first {
                vec![reorder_ptr(p), press_with(p, Modifiers::NONE), esc_key(true), esc_key(false), release_with(p, Modifiers::NONE)]
            } else {
                vec![reorder_ptr(p), press_with(p, Modifiers::NONE), release_with(p, Modifiers::NONE), esc_key(true), esc_key(false)]
            };
            prod_frame(&ctx, &shared, w1, evs, Modifiers::NONE, true, &mut t);
            prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
            let g = shared.lock().unwrap();
            assert_eq!(win(&g, w1).ui.tab_down, None, "esc_first={esc_first}");
            if esc_first {
                assert_eq!(win(&g, w1).ui.active, 0, "取り消したので選択は変わらない");
                assert_eq!(win(&g, w1).ui.tab_sel, vec![ids[0], ids[1]]);
                assert!(win(&g, w1).ui.find.open, "Esc は検索バーへ渡さない");
            } else {
                assert_eq!(win(&g, w1).ui.active, 1, "クリックとして選ぶ");
                assert!(win(&g, w1).ui.tab_sel.is_empty());
                assert!(!win(&g, w1).ui.find.open, "Esc はふつうに検索バーを閉じる");
            }
        }
    }

    /// 予約 (`PendingOpen`) は、予約した時点の組み合わせを運ぶ: 実行前に複数選択が解けても、
    /// A・B の両方が新しいウィンドウへ移る (予約の実行前に止められる経路が無いので、
    /// 予約を直接作る。作る側が `group` を入れることは `queue_open_released` の経路で確かめる)
    #[test]
    fn pending_open_keeps_the_group_chosen_at_release() {
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        let inner = egui::Rect::from_min_size(egui::pos2(100.0, 50.0), egui::vec2(800.0, 600.0));
        prod_frame_in(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t, Some(inner));
        let mut g = shared.lock().unwrap();
        // 離した時点の組み合わせ (複数選択のまま予約する) と、予約の実行前に解けた複数選択
        let w = g.window(w1).unwrap();
        assert_eq!(w.drag_group(ids[1]), vec![ids[0], ids[1]]);
        let group = w.drag_group(ids[1]);
        g.sh.pending_open = Some(PendingOpen { from: w1, doc: ids[1], cursor: egui::pos2(500.0, 400.0), grab: Some(10.0), group });
        g.window_mut(w1).unwrap().ui.tab_sel.clear();
        g.pump(&ctx);
        assert_eq!(tabs_of(&g, w1), vec![ids[2]]);
        assert!(g.windows.iter().any(|w| w.ui.id != w1 && w.tabs == vec![ids[0], ids[1]]), "A・B の両方が移る");
    }

    /// 単一タブの予約 (`group` が [B] でも空でも) は、実行前に B・C が複数選択されても B だけを運ぶ
    #[test]
    fn single_tab_pending_open_ignores_a_later_multi_selection() {
        for empty in [false, true] {
            let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
            let inner = egui::Rect::from_min_size(egui::pos2(100.0, 50.0), egui::vec2(800.0, 600.0));
            prod_frame_in(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t, Some(inner));
            let mut g = shared.lock().unwrap();
            g.window_mut(w1).unwrap().ui.tab_sel.clear();
            let group = if empty { Vec::new() } else { vec![ids[1]] };
            g.sh.pending_open =
                Some(PendingOpen { from: w1, doc: ids[1], cursor: egui::pos2(500.0, 400.0), grab: Some(10.0), group });
            g.window_mut(w1).unwrap().ui.tab_sel = vec![ids[1], ids[2]];
            g.pump(&ctx);
            assert_eq!(tabs_of(&g, w1), vec![ids[0], ids[2]], "empty={empty}");
            assert!(g.windows.iter().any(|w| w.ui.id != w1 && w.tabs == vec![ids[1]]), "B だけが移る");
        }
    }

    /// 持ち越される入力 (自動インデントの Enter の後) の中の押下に付いた Esc も、取り消しになる
    #[test]
    fn esc_after_press_survives_input_deferral() {
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        shared.lock().unwrap().window_mut(w1).unwrap().ui.find.open = false;
        let p = tab_center(&shared, w1, ids[1]);
        let enter = egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        prod_frame(
            &ctx,
            &shared,
            w1,
            vec![enter, reorder_ptr(p), press_with(p, Modifiers::NONE), esc_key(true), esc_key(false), release_with(p, Modifiers::NONE)],
            Modifiers::NONE,
            true,
            &mut t,
        );
        prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        let g = shared.lock().unwrap();
        assert_eq!(win(&g, w1).ui.active, 0, "取り消したので選択は A のまま");
        assert_eq!(win(&g, w1).ui.tab_sel, vec![ids[0], ids[1]]);
        assert!(g.docs[&ids[0]].text.contains('\n'), "本文に改行が入る");
    }

    /// 前のフレームから持ち越された押下 (自動インデントの Enter の後ろ) にも、次のフレームの Esc が効く
    #[test]
    fn esc_cancels_a_press_carried_over_from_the_previous_frame() {
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        let p = tab_center(&shared, w1, ids[1]);
        let enter = egui::Event::Key {
            key: Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        prod_frame(&ctx, &shared, w1, vec![enter, reorder_ptr(p), press_with(p, Modifiers::NONE)], Modifiers::NONE, true, &mut t);
        {
            let g = shared.lock().unwrap();
            let carried = win(&g, w1).ui.deferred_events.as_ref().expect("押下は持ち越されている");
            assert!(
                carried.1.iter().any(|e| matches!(e, egui::Event::PointerButton { pressed: true, .. })),
                "持ち越した入力に押下が残っている"
            );
        }
        prod_frame(&ctx, &shared, w1, vec![esc_key(true), esc_key(false), release_with(p, Modifiers::NONE)], Modifiers::NONE, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        let g = shared.lock().unwrap();
        assert_eq!(win(&g, w1).ui.active, 0, "取り消したので選択は A のまま");
        assert_eq!(win(&g, w1).ui.tab_sel, vec![ids[0], ids[1]]);
        assert!(g.docs[&ids[0]].text.contains('\n'), "本文に改行が入る");
    }

    /// 確定したドラッグと同じタブを同じ入力で押し直して Esc で取り消しても、先の並べ替えは戻らない
    #[test]
    fn esc_for_a_repress_of_the_same_tab_does_not_undo_the_earlier_drop() {
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        shared.lock().unwrap().window_mut(w1).unwrap().ui.tab_sel.clear();
        let pb = tab_center(&shared, w1, ids[1]);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(pb), press_with(pb, Modifiers::NONE)], Modifiers::NONE, true, &mut t);
        let cc = tab_center(&shared, w1, ids[2]);
        let q = egui::pos2(cc.x + 30.0, cc.y);
        for _ in 0..3 {
            prod_frame(&ctx, &shared, w1, vec![reorder_ptr(q)], Modifiers::NONE, true, &mut t);
        }
        let moved_order = tabs_of(&shared.lock().unwrap(), w1);
        assert_ne!(moved_order, ids, "並べ替えている");
        prod_frame(
            &ctx,
            &shared,
            w1,
            vec![release_with(q, Modifiers::NONE), press_with(q, Modifiers::NONE), esc_key(true), esc_key(false), release_with(q, Modifiers::NONE)],
            Modifiers::NONE,
            true,
            &mut t,
        );
        prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        let g = shared.lock().unwrap();
        assert_eq!(tabs_of(&g, w1), moved_order, "最初の並べ替えは確定したまま");
        assert_eq!(win(&g, w1).tabs[win(&g, w1).ui.active], ids[1]);
        assert_eq!(win(&g, w1).ui.tab_down, None);
    }

    /// 同じ入力の「B をドラッグして放す → C をクリック」は、最後にクリックした C が選ばれる
    #[test]
    fn click_after_a_drag_in_one_frame_wins_the_selection() {
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        shared.lock().unwrap().window_mut(w1).unwrap().ui.tab_sel.clear();
        let pb = tab_center(&shared, w1, ids[1]);
        let pc = tab_center(&shared, w1, ids[2]);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(pb), press_with(pb, Modifiers::NONE)], Modifiers::NONE, true, &mut t);
        let q = pb + egui::vec2(7.0, 0.0);
        prod_frame(
            &ctx,
            &shared,
            w1,
            vec![reorder_ptr(q), release_with(q, Modifiers::NONE), reorder_ptr(pc), press_with(pc, Modifiers::NONE), release_with(pc, Modifiers::NONE)],
            Modifiers::NONE,
            true,
            &mut t,
        );
        prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        let g = shared.lock().unwrap();
        assert_eq!(win(&g, w1).tabs[win(&g, w1).ui.active], ids[2], "最後にクリックした C が選択中");
        assert_eq!(win(&g, w1).ui.tab_down, None);
    }

    /// 後の押下への Esc は、同じ入力で先に確定したドラッグを取り消さない
    #[test]
    fn esc_for_a_later_press_does_not_undo_an_earlier_drop() {
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        shared.lock().unwrap().window_mut(w1).unwrap().ui.tab_sel.clear();
        let pb = tab_center(&shared, w1, ids[1]);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(pb), press_with(pb, Modifiers::NONE)], Modifiers::NONE, true, &mut t);
        // B を c の右へ運んで、並びを変える (離さずに数フレーム)
        let cc = tab_center(&shared, w1, ids[2]);
        let q = egui::pos2(cc.x + 30.0, cc.y);
        for _ in 0..3 {
            prod_frame(&ctx, &shared, w1, vec![reorder_ptr(q)], Modifiers::NONE, true, &mut t);
        }
        let moved_order = tabs_of(&shared.lock().unwrap(), w1);
        assert_ne!(moved_order, ids, "並べ替えている");
        let pa = tab_center(&shared, w1, ids[0]);
        prod_frame(
            &ctx,
            &shared,
            w1,
            vec![release_with(q, Modifiers::NONE), press_with(pa, Modifiers::NONE), esc_key(true), esc_key(false), release_with(pa, Modifiers::NONE)],
            Modifiers::NONE,
            true,
            &mut t,
        );
        prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        let g = shared.lock().unwrap();
        assert_eq!(tabs_of(&g, w1), moved_order, "B の並べ替えは確定したまま");
        assert_eq!(win(&g, w1).tabs[win(&g, w1).ui.active], ids[1], "後の押下 (取り消し) は選択を変えない");
        assert_eq!(win(&g, w1).ui.tab_down, None);
    }

    /// 「押す → Esc → 離す」の後に、同じタブを動かさずに押して離すと、そのクリックは選択になる
    /// (Esc の取り消しは、その Esc のときの押下だけ。後の押下へ持ち越さない)
    fn esc_then_click_again(scenario: u8) {
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        shared.lock().unwrap().window_mut(w1).unwrap().ui.tab_sel.clear();
        let p = tab_center(&shared, w1, ids[1]);
        let n = Modifiers::NONE;
        let mut fr = |ev: Vec<egui::Event>| prod_frame(&ctx, &shared, w1, ev, n, true, &mut t);
        match scenario {
            // 先の押下に Esc が届くのは次のフレーム。離しと押し直しを同じフレームに並べる
            0 => {
                fr(vec![reorder_ptr(p), press_with(p, n)]);
                fr(vec![esc_key(true), esc_key(false)]);
                fr(vec![release_with(p, n), press_with(p, n), release_with(p, n)]);
            }
            // 離しは次のフレーム、押し直しの解放はさらに次のフレーム
            1 => {
                fr(vec![reorder_ptr(p), press_with(p, n)]);
                fr(vec![esc_key(true), esc_key(false)]);
                fr(vec![release_with(p, n), press_with(p, n)]);
                fr(vec![release_with(p, n)]);
            }
            // Esc が同じフレームの入力で、離しと押し直しも同じ入力
            2 => {
                fr(vec![reorder_ptr(p), press_with(p, n)]);
                fr(vec![esc_key(true), esc_key(false), release_with(p, n), press_with(p, n), release_with(p, n)]);
            }
            // 動かして並べ替えを始めてから Esc。離しと押し直しは同じフレーム、押し直しの解放は次のフレーム
            4 => {
                fr(vec![reorder_ptr(p), press_with(p, n)]);
                fr(vec![reorder_ptr(p + egui::vec2(12.0, 0.0))]);
                fr(vec![esc_key(true), esc_key(false)]);
                fr(vec![release_with(p, n), press_with(p, n)]);
                fr(vec![release_with(p, n)]);
            }
            // 押した入力と同じ入力の Esc。離した後、次のフレームで押し直す
            _ => {
                fr(vec![reorder_ptr(p), press_with(p, n), esc_key(true), esc_key(false), release_with(p, n)]);
                fr(vec![press_with(p, n)]);
                fr(vec![release_with(p, n)]);
            }
        }
        fr(vec![]);
        let g = shared.lock().unwrap();
        assert_eq!(win(&g, w1).tabs[win(&g, w1).ui.active], ids[1], "2 回目のクリックは選択になる (場合 {scenario})");
        assert_eq!(win(&g, w1).ui.tab_down, None);
    }

    #[test]
    fn click_after_esc_cancel_selects_in_one_frame() {
        esc_then_click_again(0);
        esc_then_click_again(2);
    }

    #[test]
    fn click_after_esc_cancel_selects_across_frames() {
        esc_then_click_again(1);
        esc_then_click_again(3);
        esc_then_click_again(4);
    }

    /// 取り消した押下そのものの離しは、これまで通り何もしない
    #[test]
    fn esc_cancelled_press_alone_still_selects_nothing() {
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        shared.lock().unwrap().window_mut(w1).unwrap().ui.tab_sel.clear();
        let p = tab_center(&shared, w1, ids[1]);
        let n = Modifiers::NONE;
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(p), press_with(p, n)], n, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![esc_key(true), esc_key(false)], n, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![release_with(p, n)], n, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![], n, true, &mut t);
        let g = shared.lock().unwrap();
        assert_eq!(win(&g, w1).ui.active, 0, "取り消した押下の離しでは選択しない");
    }

    /// 1 フレーム: 入力のフック → (`show_overlay` なら、タブの上にメニューのような層を出して) → ウィンドウのフレーム
    fn overlay_frame(
        ctx: &egui::Context,
        shared: &Mutex<Core>,
        wid: WindowId,
        events: Vec<egui::Event>,
        overlay: Option<egui::Pos2>,
        t: &mut f64,
    ) {
        *t += 0.05;
        let vid = window_viewport_id(wid);
        let mut raw = egui::RawInput {
            viewport_id: vid,
            time: Some(*t),
            events,
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
            ..Default::default()
        };
        raw.viewports.clear();
        raw.viewports.insert(vid, egui::ViewportInfo { focused: Some(true), ..Default::default() });
        core_raw_input_hook(shared, ctx, &mut raw);
        let _ = ctx.run(raw, |ctx| {
            if let Some(at) = overlay {
                egui::Area::new(egui::Id::new("test_overlay"))
                    .order(egui::Order::Foreground)
                    .fixed_pos(at)
                    .show(ctx, |ui| {
                        egui::Frame::popup(ui.style()).show(ui, |ui| ui.label("overlay overlay overlay"));
                    });
            }
            editor_window_frame(shared, wid, ctx)
        });
    }

    /// メニューなどを閉じた次のフレームでは、その範囲を押下の遮りとして使わない
    /// (egui の `visible_layer_ids()` は前のフレームも含むので、閉じたばかりの層が 1 フレーム残る)
    #[test]
    fn closed_overlay_does_not_block_esc_cancel_next_frame() {
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        shared.lock().unwrap().window_mut(w1).unwrap().ui.tab_sel.clear();
        let p = tab_center(&shared, w1, ids[1]);
        let n = Modifiers::NONE;
        // 出している間は、その範囲が遮りとして控えられる
        for _ in 0..2 {
            overlay_frame(&ctx, &shared, w1, vec![], Some(p - egui::vec2(5.0, 5.0)), &mut t);
        }
        assert!(shared.lock().unwrap().window(w1).unwrap().ui.tab_covers.iter().any(|r| r.contains(p)));
        // 閉じたフレーム
        overlay_frame(&ctx, &shared, w1, vec![], None, &mut t);
        assert!(
            shared.lock().unwrap().window(w1).unwrap().ui.tab_covers.iter().all(|r| !r.contains(p)),
            "閉じたら遮りに残さない"
        );
        // その次のフレームで、タブを押して Esc: 取り消しが効いて、選択は変わらない
        overlay_frame(&ctx, &shared, w1, vec![reorder_ptr(p), press_with(p, n), esc_key(true), esc_key(false), release_with(p, n)], None, &mut t);
        overlay_frame(&ctx, &shared, w1, vec![], None, &mut t);
        let g = shared.lock().unwrap();
        assert_eq!(win(&g, w1).ui.active, 0, "Esc で取り消したので選択は A のまま");
    }

    /// 遮りの範囲はウィンドウごとに分かれる (別のウィンドウのメニューは混ざらない)
    #[test]
    fn overlay_covers_are_kept_per_window() {
        let (mut core, _sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        add_tab(&mut core, w1);
        add_tab(&mut core, w2);
        let shared = Mutex::new(core);
        let mut t = 0.0;
        for _ in 0..2 {
            overlay_frame(&ctx, &shared, w1, vec![], None, &mut t);
            overlay_frame(&ctx, &shared, w2, vec![], None, &mut t);
        }
        let at = egui::pos2(100.0, 20.0);
        overlay_frame(&ctx, &shared, w1, vec![], Some(at), &mut t);
        overlay_frame(&ctx, &shared, w2, vec![], None, &mut t);
        {
            let g = shared.lock().unwrap();
            assert!(win(&g, w1).ui.tab_covers.iter().any(|r| r.contains(at + egui::vec2(3.0, 3.0))));
            assert!(win(&g, w2).ui.tab_covers.is_empty(), "w2 には w1 のメニューが混ざらない");
        }
        // w2 の側で出して、w1 の側は閉じる
        overlay_frame(&ctx, &shared, w1, vec![], None, &mut t);
        overlay_frame(&ctx, &shared, w2, vec![], Some(at), &mut t);
        let g = shared.lock().unwrap();
        assert!(win(&g, w1).ui.tab_covers.is_empty());
        assert!(!win(&g, w2).ui.tab_covers.is_empty());
    }

    /// 動かし始めたドラッグを Esc で取り消した直後、同じフレームで別のタブをクリックしても、
    /// 先のドラッグの復元 (元の並び・選択) が後のクリックの選択を元へ戻さない
    fn esc_drag_then_click_in_one_frame(multi: bool) {
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        if !multi {
            shared.lock().unwrap().window_mut(w1).unwrap().ui.tab_sel.clear();
        }
        let n = Modifiers::NONE;
        let pb = tab_center(&shared, w1, ids[1]);
        let pc = tab_center(&shared, w1, ids[2]);
        let orig_rects = shared.lock().unwrap().window(w1).unwrap().ui.tab_rects_local.clone();
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(pb), press_with(pb, n)], n, true, &mut t);
        let q = egui::pos2(pc.x + 30.0, pc.y);
        for _ in 0..3 {
            prod_frame(&ctx, &shared, w1, vec![reorder_ptr(q)], n, true, &mut t);
        }
        assert_ne!(tabs_of(&shared.lock().unwrap(), w1), ids, "並べ替えを始めている");
        // 押す位置は、いま表示されている C の位置。タブの操作は 1 フレームに 1 つなので、押し直しは
        // Esc で並びが元に戻った後のフレームで処理される: その位置にある (元の並びの) タブが選ばれる
        let pc = tab_center(&shared, w1, ids[2]);
        let expected = orig_rects.iter().find(|(_, r)| r.contains(pc)).map(|(d, _)| *d).unwrap();
        prod_frame(
            &ctx,
            &shared,
            w1,
            vec![esc_key(true), esc_key(false), release_with(q, n), reorder_ptr(pc), press_with(pc, n), release_with(pc, n)],
            n,
            true,
            &mut t,
        );
        prod_frame(&ctx, &shared, w1, vec![], n, true, &mut t);
        let g = shared.lock().unwrap();
        assert_eq!(tabs_of(&g, w1), ids, "並びは元どおり");
        assert_eq!(win(&g, w1).tabs[win(&g, w1).ui.active], expected, "後のクリックは、戻った並びのその位置のタブを選ぶ");
        assert!(win(&g, w1).ui.tab_sel.is_empty(), "複数選択は解ける");
        assert_eq!(win(&g, w1).ui.tab_down, None);
    }

    #[test]
    fn click_after_esc_cancelled_drag_in_one_frame_keeps_the_click_selection() {
        esc_drag_then_click_in_one_frame(false);
    }

    #[test]
    fn click_after_esc_cancelled_multi_drag_in_one_frame_keeps_the_click_selection() {
        esc_drag_then_click_in_one_frame(true);
    }

    /// 同じフレームで 2 回のドラッグを放しても、2 回目の選択が消えない
    /// 「B を 7 点動かして放す → C を押す → C を 7 点動かして放す」: 並びは変えず、最後につかんだ C が選ばれる
    #[test]
    fn two_drags_released_in_one_frame_select_the_last_one() {
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        shared.lock().unwrap().window_mut(w1).unwrap().ui.tab_sel.clear();
        let n = Modifiers::NONE;
        let pb = tab_center(&shared, w1, ids[1]);
        let pc = tab_center(&shared, w1, ids[2]);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(pb), press_with(pb, n)], n, true, &mut t);
        let qb = pb + egui::vec2(7.0, 0.0);
        let qc = pc + egui::vec2(7.0, 0.0);
        prod_frame(
            &ctx,
            &shared,
            w1,
            vec![reorder_ptr(qb), release_with(qb, n), reorder_ptr(pc), press_with(pc, n), reorder_ptr(qc), release_with(qc, n)],
            n,
            true,
            &mut t,
        );
        prod_frame(&ctx, &shared, w1, vec![], n, true, &mut t);
        let g = shared.lock().unwrap();
        assert_eq!(tabs_of(&g, w1), ids, "並びは変わらない");
        assert_eq!(win(&g, w1).tabs[win(&g, w1).ui.active], ids[2], "最後につかんだ C が選択中");
        assert_eq!(win(&g, w1).ui.tab_down, None);
    }

    /// 2 回とも並べ替えになる: B を C の右へ放す → A を末尾へ放す で、最終の並びは C・B・A
    #[test]
    fn two_drags_released_in_one_frame_both_reorder() {
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        shared.lock().unwrap().window_mut(w1).unwrap().ui.tab_sel.clear();
        let n = Modifiers::NONE;
        let pa = tab_center(&shared, w1, ids[0]);
        let pb = tab_center(&shared, w1, ids[1]);
        let pc = tab_center(&shared, w1, ids[2]);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(pb), press_with(pb, n)], n, true, &mut t);
        let q1 = egui::pos2(pc.x + 30.0, pc.y);
        let q2 = egui::pos2(pc.x + 30.0, pc.y);
        prod_frame(
            &ctx,
            &shared,
            w1,
            vec![reorder_ptr(q1), release_with(q1, n), reorder_ptr(pa), press_with(pa, n), reorder_ptr(q2), release_with(q2, n)],
            n,
            true,
            &mut t,
        );
        prod_frame(&ctx, &shared, w1, vec![], n, true, &mut t);
        let g = shared.lock().unwrap();
        assert_eq!(tabs_of(&g, w1), vec![ids[2], ids[1], ids[0]], "B は C の右、A は末尾: C・B・A");
        assert_eq!(win(&g, w1).tabs[win(&g, w1).ui.active], ids[0], "最後につかんだ A が選択中");
    }

    /// 同じフレームで先に確定した列の中の並べ替えの後の Shift+クリックは、確定後の並びで範囲を選ぶ
    /// 「B を押す → (次のフレームで) B を C の右まで動かして放す → A を Shift+クリック」
    #[test]
    fn shift_click_after_a_drop_in_one_frame_uses_the_new_order() {
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        shared.lock().unwrap().window_mut(w1).unwrap().ui.tab_sel.clear();
        let n = Modifiers::NONE;
        let sh = Modifiers::SHIFT;
        let pa = tab_center(&shared, w1, ids[0]);
        let pb = tab_center(&shared, w1, ids[1]);
        let pc = tab_center(&shared, w1, ids[2]);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(pb), press_with(pb, n)], n, true, &mut t);
        let q = egui::pos2(pc.x + 30.0, pc.y);
        prod_frame(
            &ctx,
            &shared,
            w1,
            vec![reorder_ptr(q), release_with(q, n), reorder_ptr(pa), press_with(pa, sh), release_with(pa, sh)],
            sh,
            true,
            &mut t,
        );
        prod_frame(&ctx, &shared, w1, vec![], n, true, &mut t);
        let g = shared.lock().unwrap();
        assert_eq!(tabs_of(&g, w1), vec![ids[0], ids[2], ids[1]], "B は C の右へ動いた");
        assert_eq!(win(&g, w1).tabs[win(&g, w1).ui.active], ids[0], "最後にクリックした A が選択中");
        assert!(win(&g, w1).ui.tab_sel.contains(&ids[2]), "並べ替え後の範囲 (B〜A) に C も入る");
        assert_eq!(win(&g, w1).ui.tab_sel.len(), 3);
    }

    /// 完了したクリックの選択は、同じフレームの後に続くドラッグの対象に反映される:
    /// 「C を押す → (次のフレームで) C を放す・B を押す・列の外へ動かして放す」で、
    /// C の通常クリックが複数選択 (A・B) を解くので、運ぶのは B だけ
    #[test]
    fn drag_after_a_click_in_one_frame_uses_the_selection_after_the_click_tear() {
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        let inner = egui::Rect::from_min_size(egui::pos2(100.0, 50.0), egui::vec2(800.0, 600.0));
        let n = Modifiers::NONE;
        let pc = tab_center(&shared, w1, ids[2]);
        let pb = tab_center(&shared, w1, ids[1]);
        prod_frame_in(&ctx, &shared, w1, vec![reorder_ptr(pc), press_with(pc, n)], n, true, &mut t, Some(inner));
        let bar_bottom = shared.lock().unwrap().window(w1).unwrap().ui.bar_local.unwrap().bottom();
        let q = egui::pos2(pb.x, bar_bottom + 100.0);
        prod_frame_in(
            &ctx,
            &shared,
            w1,
            vec![release_with(pc, n), reorder_ptr(pb), press_with(pb, n), reorder_ptr(q), release_with(q, n)],
            n,
            true,
            &mut t,
            Some(inner),
        );
        for _ in 0..3 {
            prod_frame_in(&ctx, &shared, w1, vec![], n, true, &mut t, Some(inner));
            shared.lock().unwrap().pump(&ctx);
        }
        let g = shared.lock().unwrap();
        assert_eq!(win(&g, w1).tabs, vec![ids[0], ids[2]], "元のウィンドウには A・C が残る");
        assert!(g.windows.iter().any(|w| w.ui.id != w1 && w.tabs == vec![ids[1]]), "新しいウィンドウには B だけ");
    }

    /// 同じ前提で、列の中の並べ替えも B だけが動く
    #[test]
    fn drag_after_a_click_in_one_frame_uses_the_selection_after_the_click_reorder() {
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        let n = Modifiers::NONE;
        let pc = tab_center(&shared, w1, ids[2]);
        let pb = tab_center(&shared, w1, ids[1]);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(pc), press_with(pc, n)], n, true, &mut t);
        let q = egui::pos2(pc.x + 30.0, pc.y);
        prod_frame(&ctx, &shared, w1, vec![release_with(pc, n), reorder_ptr(pb), press_with(pb, n), reorder_ptr(q)], n, true, &mut t);
        for _ in 0..2 {
            prod_frame(&ctx, &shared, w1, vec![reorder_ptr(q)], n, true, &mut t);
        }
        prod_frame(&ctx, &shared, w1, vec![release_with(q, n)], n, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![], n, true, &mut t);
        let g = shared.lock().unwrap();
        assert_eq!(tabs_of(&g, w1), vec![ids[0], ids[2], ids[1]], "B だけが C の右へ動く");
    }

    /// Ctrl+クリックで選択に足した直後のドラッグは、足したタブも一緒に運ぶ
    #[test]
    fn drag_after_a_ctrl_click_in_one_frame_carries_the_added_tab() {
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        shared.lock().unwrap().window_mut(w1).unwrap().ui.tab_sel.clear();
        let inner = egui::Rect::from_min_size(egui::pos2(100.0, 50.0), egui::vec2(800.0, 600.0));
        let n = Modifiers::NONE;
        let ctl = Modifiers::COMMAND;
        let pa = tab_center(&shared, w1, ids[0]);
        let pc = tab_center(&shared, w1, ids[2]);
        prod_frame_in(&ctx, &shared, w1, vec![reorder_ptr(pc), press_with(pc, ctl)], ctl, true, &mut t, Some(inner));
        let bar_bottom = shared.lock().unwrap().window(w1).unwrap().ui.bar_local.unwrap().bottom();
        let q = egui::pos2(pa.x, bar_bottom + 100.0);
        prod_frame_in(
            &ctx,
            &shared,
            w1,
            vec![release_with(pc, ctl), reorder_ptr(pa), press_with(pa, n), reorder_ptr(q), release_with(q, n)],
            n,
            true,
            &mut t,
            Some(inner),
        );
        for _ in 0..3 {
            prod_frame_in(&ctx, &shared, w1, vec![], n, true, &mut t, Some(inner));
            shared.lock().unwrap().pump(&ctx);
        }
        let g = shared.lock().unwrap();
        assert_eq!(win(&g, w1).tabs, vec![ids[1]], "元のウィンドウには B が残る");
        assert!(g.windows.iter().any(|w| w.ui.id != w1 && w.tabs == vec![ids[0], ids[2]]), "A・C が一緒に移る");
    }

    /// 複数選択の 2 枚目をつかんで横へ動かして離しても、新しいウィンドウの置く位置は、タブの間隔に
    /// ドラッグの横の量が混ざらず、離した位置に素直に追従する
    #[test]
    fn tear_release_of_second_tab_uses_the_original_pitch() {
        let place = |dx: f32| {
            let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
            let inner = egui::Rect::from_min_size(egui::pos2(100.0, 50.0), egui::vec2(800.0, 600.0));
            let p = tab_center(&shared, w1, ids[1]);
            prod_frame_in(&ctx, &shared, w1, vec![reorder_ptr(p), press_with(p, Modifiers::NONE)], Modifiers::NONE, true, &mut t, Some(inner));
            let bar_bottom = shared.lock().unwrap().window(w1).unwrap().ui.bar_local.unwrap().bottom();
            let q = egui::pos2(p.x + dx, bar_bottom + 100.0);
            prod_frame_in(&ctx, &shared, w1, vec![reorder_ptr(q), release_with(q, Modifiers::NONE)], Modifiers::NONE, true, &mut t, Some(inner));
            for _ in 0..3 {
                prod_frame_in(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t, Some(inner));
                shared.lock().unwrap().pump(&ctx);
            }
            let g = shared.lock().unwrap();
            let nw = g.windows.iter().find(|w| w.ui.id != w1 && w.tabs == vec![ids[0], ids[1]]).expect("A・B が移る");
            nw.ui.place_at.expect("置く位置").0
        };
        let (x0, x1) = (place(0.0), place(40.0));
        assert_eq!(x1 - x0, 40, "離した位置が 40 点右なら、置く位置も 40 右");
    }

    /// 押してから、ちょうど `TAB_DRAG_START` 動かして同じフレームで離した: egui はクリックとみなすが、
    /// ドラッグとして扱う (複数選択が残り、クリックの選択にならない)
    #[test]
    fn release_exactly_at_drag_threshold_is_a_drag() {
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        let p = tab_center(&shared, w1, ids[1]);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(p), press_with(p, Modifiers::NONE)], Modifiers::NONE, true, &mut t);
        let q = p + egui::vec2(TAB_DRAG_START, 0.0);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(q), reorder_press(q, false)], Modifiers::NONE, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        let g = shared.lock().unwrap();
        assert_eq!(win(&g, w1).ui.tab_sel, vec![ids[0], ids[1]], "クリックの選択にならない");
        assert_eq!(win(&g, w1).ui.active, 1, "つかんだタブは選択中になる");
        assert_eq!(win(&g, w1).ui.tab_reorder, None, "離したら終わる");
    }

    /// 押したまま、ちょうど `TAB_DRAG_START` 動かしたら、egui がまだドラッグとみなさなくても始まる
    #[test]
    fn hold_exactly_at_drag_threshold_starts_a_drag() {
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        let p = tab_center(&shared, w1, ids[1]);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(p), press_with(p, Modifiers::NONE)], Modifiers::NONE, true, &mut t);
        let q = p + egui::vec2(TAB_DRAG_START, 0.0);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(q)], Modifiers::NONE, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(q)], Modifiers::NONE, true, &mut t);
        let g = shared.lock().unwrap();
        assert_eq!(win(&g, w1).ui.tab_reorder.as_ref().map(|r| r.doc), Some(ids[1]));
        assert_eq!(win(&g, w1).ui.tab_sel, vec![ids[0], ids[1]]);
    }

    /// 5 点だけ動かして離した: クリック
    #[test]
    fn release_below_drag_threshold_is_a_click() {
        let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
        let p = tab_center(&shared, w1, ids[1]);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(p), press_with(p, Modifiers::NONE)], Modifiers::NONE, true, &mut t);
        let q = p + egui::vec2(5.0, 0.0);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(q), reorder_press(q, false)], Modifiers::NONE, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        let g = shared.lock().unwrap();
        assert!(win(&g, w1).ui.tab_sel.is_empty(), "クリックで複数選択が解ける");
        assert_eq!(win(&g, w1).ui.active, 1);
        assert_eq!(win(&g, w1).ui.tab_reorder, None);
    }

    /// 動かさずに 1 秒以上押して離した: egui はドラッグとみなすが、クリックとして扱う
    /// (Ctrl 付きで押していたら、複数選択の切り替え)
    #[test]
    fn long_press_then_release_without_moving_is_a_click() {
        for ctrl in [false, true] {
            let (shared, ctx, w1, ids, mut t) = multi_sel_ready();
            let p = tab_center(&shared, w1, ids[1]);
            let mods = if ctrl { Modifiers::COMMAND } else { Modifiers::NONE };
            prod_frame(&ctx, &shared, w1, vec![reorder_ptr(p), press_with(p, mods)], Modifiers::NONE, true, &mut t);
            for _ in 0..25 {
                prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
            }
            prod_frame(&ctx, &shared, w1, vec![release_with(p, mods)], Modifiers::NONE, true, &mut t);
            prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
            let g = shared.lock().unwrap();
            assert_eq!(win(&g, w1).ui.tab_reorder, None, "ctrl={ctrl}");
            if ctrl {
                // ToggleTabSel: b を外す (選択中は a のまま、複数選択は解ける)
                assert_eq!(win(&g, w1).ui.active, 0);
                assert!(win(&g, w1).ui.tab_sel.is_empty());
            } else {
                assert_eq!(win(&g, w1).ui.active, 1, "Select");
                assert!(win(&g, w1).ui.tab_sel.is_empty());
            }
        }
    }

    /// タブを (左ボタンで) 押しただけで動かさずに Esc を押し、離した: Esc は検索バーへ渡さず、
    /// 離してもクリックとしてそのタブを選択しない
    #[test]
    fn drag_reorder_esc_while_only_pressed_suppresses_the_click() {
        let (shared, _sys, ctx, w1, ids, mut t) = reorder_pressed(3, 0);
        let p = tab_center(&shared, w1, ids[0]);
        prod_frame(&ctx, &shared, w1, vec![esc_key(true), esc_key(false)], Modifiers::NONE, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![reorder_press(p, false)], Modifiers::NONE, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        let g = shared.lock().unwrap();
        assert!(win(&g, w1).ui.find.open, "Esc は検索バーへ渡さない");
        assert_eq!(win(&g, w1).ui.active, 2, "クリックとして選択しない");
        assert_eq!(tabs_of(&g, w1), ids);
        assert_eq!(win(&g, w1).ui.tab_reorder, None);
        assert_eq!(win(&g, w1).ui.tab_press, None);
    }

    /// 中ボタンで押している間の Esc は、並べ替えの取り消しにしない (従来どおり検索バーへ渡す)
    #[test]
    fn middle_press_does_not_swallow_esc() {
        let (mut core, _sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let a = win(&core, w1).tabs[0];
        add_tab(&mut core, w1);
        core.window_mut(w1).unwrap().ui.find.open = true;
        let shared = Mutex::new(core);
        let mut t = 0.0;
        for _ in 0..3 {
            prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        }
        let p = tab_center(&shared, w1, a);
        let middle = egui::Event::PointerButton {
            pos: p,
            button: egui::PointerButton::Middle,
            pressed: true,
            modifiers: Modifiers::NONE,
        };
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(p), middle], Modifiers::NONE, true, &mut t);
        assert_eq!(win(&shared.lock().unwrap(), w1).ui.tab_press, None);
        prod_frame(&ctx, &shared, w1, vec![esc_key(true), esc_key(false)], Modifiers::NONE, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        assert!(!win(&shared.lock().unwrap(), w1).ui.find.open);
    }

    /// 押していたタブが閉じられた後の Esc は、取り消しにせず検索バーへ渡す
    #[test]
    fn esc_after_the_pressed_tab_closed_is_passed() {
        let (shared, _sys, ctx, w1, ids, mut t) = reorder_pressed(3, 2);
        {
            let mut g = shared.lock().unwrap();
            assert_eq!(win(&g, w1).ui.tab_press, Some((ids[2], 2)));
            let ctx2 = ctx.clone();
            g.with_window(w1, |cw| cw.run(&ctx2, Action::Close(2)));
            assert_eq!(tabs_of(&g, w1), vec![ids[0], ids[1]]);
        }
        prod_frame(&ctx, &shared, w1, vec![esc_key(true), esc_key(false)], Modifiers::NONE, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        assert!(!win(&shared.lock().unwrap(), w1).ui.find.open);
    }

    /// 中ボタンでタブをドラッグしても、並べ替えない (左ボタンだけ)
    #[test]
    fn middle_drag_does_not_reorder() {
        let (mut core, _sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        let c = add_tab(&mut core, w1);
        let shared = Mutex::new(core);
        let mut t = 0.0;
        for _ in 0..3 {
            prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        }
        let p = tab_center(&shared, w1, a);
        let mid = |p: egui::Pos2, pressed: bool| egui::Event::PointerButton {
            pos: p,
            button: egui::PointerButton::Middle,
            pressed,
            modifiers: Modifiers::NONE,
        };
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(p), mid(p, true)], Modifiers::NONE, true, &mut t);
        let cc = tab_center(&shared, w1, c);
        let q = egui::pos2(cc.x + 10.0, cc.y);
        for k in 0..4 {
            prod_frame(&ctx, &shared, w1, vec![reorder_ptr(q + egui::vec2(k as f32, 0.0))], Modifiers::NONE, true, &mut t);
        }
        let g = shared.lock().unwrap();
        assert_eq!(tabs_of(&g, w1), vec![a, b, c]);
        assert_eq!(win(&g, w1).ui.tab_reorder, None);
    }

    /// 前のクリックの解放と、次のタブの左ボタンの押下が同じ入力に届いても、そのタブをドラッグで
    /// 並べ替えられる
    #[test]
    fn drag_reorder_after_release_and_press_in_one_input() {
        let (mut core, _sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        let c = add_tab(&mut core, w1);
        let shared = Mutex::new(core);
        let mut t = 0.0;
        for _ in 0..3 {
            prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        }
        let pa = tab_center(&shared, w1, a);
        let pb = tab_center(&shared, w1, b);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(pa), reorder_press(pa, true)], Modifiers::NONE, true, &mut t);
        // A を離して、同じ入力の中で B を押す
        prod_frame(
            &ctx,
            &shared,
            w1,
            vec![reorder_press(pa, false), reorder_ptr(pb), reorder_press(pb, true)],
            Modifiers::NONE,
            true,
            &mut t,
        );
        let cc = tab_center(&shared, w1, c);
        for k in 0..4 {
            let r = egui::pos2(cc.x + 10.0 + k as f32, cc.y);
            prod_frame(&ctx, &shared, w1, vec![reorder_ptr(r)], Modifiers::NONE, true, &mut t);
        }
        assert_eq!(tabs_of(&shared.lock().unwrap(), w1), vec![a, c, b]);
    }

    /// 逆の順番 (右のタブを離して、同じ入力で左のタブを押す) でも、押したタブをドラッグできる
    #[test]
    fn drag_reorder_after_release_right_and_press_left_in_one_input() {
        let (mut core, _sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        let c = add_tab(&mut core, w1);
        let shared = Mutex::new(core);
        let mut t = 0.0;
        for _ in 0..3 {
            prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        }
        let pa = tab_center(&shared, w1, a);
        let pb = tab_center(&shared, w1, b);
        prod_frame(&ctx, &shared, w1, vec![reorder_ptr(pb), reorder_press(pb, true)], Modifiers::NONE, true, &mut t);
        prod_frame(
            &ctx,
            &shared,
            w1,
            vec![reorder_press(pb, false), reorder_ptr(pa), reorder_press(pa, true)],
            Modifiers::NONE,
            true,
            &mut t,
        );
        let cc = tab_center(&shared, w1, c);
        for k in 0..4 {
            let r = egui::pos2(cc.x + 10.0 + k as f32, cc.y);
            prod_frame(&ctx, &shared, w1, vec![reorder_ptr(r)], Modifiers::NONE, true, &mut t);
        }
        assert_eq!(tabs_of(&shared.lock().unwrap(), w1), vec![b, c, a]);
    }

    /// 確認の画面が出ている間は、離したときの選択も変えない (並べ替えと同じ)
    #[test]
    fn select_doc_refused_while_modal_pending() {
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        app.new_doc();
        let ids = tab_ids(&app);
        app.active = 0;
        app.push_modal(Modal::Info("x".into()));
        app.run(&ctx, Action::SelectDoc(ids[1]));
        assert_eq!(app.active, 0);
    }

    /// 押しただけのタブで Esc とボタンの解放が同じ入力に届いた: そのクリックは止めるが、取り消しの
    /// 状態は残さない (続けて同じタブを押すと、普通にクリックで選択できる)
    #[test]
    fn esc_and_release_in_one_input_do_not_leave_a_cancelled_state() {
        let (shared, _sys, ctx, w1, ids, mut t) = reorder_pressed(3, 0);
        let p = tab_center(&shared, w1, ids[0]);
        prod_frame(
            &ctx,
            &shared,
            w1,
            vec![esc_key(true), esc_key(false), reorder_press(p, false)],
            Modifiers::NONE,
            true,
            &mut t,
        );
        {
            let g = shared.lock().unwrap();
            assert_eq!(win(&g, w1).ui.active, 2, "このクリックは止める");
            assert!(win(&g, w1).ui.find.open);
            assert_eq!(win(&g, w1).ui.tab_reorder, None, "取り消しの状態は残さない");
        }
        prod_frame(&ctx, &shared, w1, vec![reorder_press(p, true)], Modifiers::NONE, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![reorder_press(p, false)], Modifiers::NONE, true, &mut t);
        prod_frame(&ctx, &shared, w1, vec![], Modifiers::NONE, true, &mut t);
        assert_eq!(win(&shared.lock().unwrap(), w1).ui.active, 0, "次のクリックは選択する");
    }

    /// 離したときの選択は文書の id で指す: 同じフレームの先の操作でタブが閉じられても取り違えない
    #[test]
    fn select_doc_follows_the_document_after_a_close() {
        let ctx = egui::Context::default();
        let mut app = TestApp::blank(ctx.clone());
        app.new_doc();
        app.new_doc();
        let ids = tab_ids(&app);
        app.active = 0;
        app.run(&ctx, Action::Close(0));
        app.run(&ctx, Action::SelectDoc(ids[2]));
        assert_eq!(app[app.active].id, ids[2]);
    }

    /// 処理中 (`in_flight`) のウィンドウが絡む移動・切り離しは断る
    #[test]
    fn in_flight_input_blocks_moves() {
        let (mut core, _, _) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let b = add_tab(&mut core, w1);
        core.window_mut(w2).unwrap().ui.in_flight = true;
        assert!(core.move_must_wait(b, w2));
        assert!(!core.move_doc(b, w2, 0));
        core.window_mut(w2).unwrap().ui.in_flight = false;
        core.window_mut(w1).unwrap().ui.in_flight = true;
        assert!(core.detach_doc(b, None).is_none());
        core.window_mut(w1).unwrap().ui.in_flight = false;
        assert!(core.move_doc(b, w2, 0));
    }

    fn cmds_of(out: &egui::FullOutput, wid: WindowId) -> Vec<ViewportCommand> {
        out.viewport_output
            .get(&window_viewport_id(wid))
            .map(|o| o.commands.clone())
            .unwrap_or_default()
    }

    /// 隠して作ったウィンドウを表示するとき、winit の内部の可視状態を合わせる `Visible(true)` も送る
    /// (物理座標への配置・本当のタイトルの設定は、表示の前のまま)
    #[test]
    fn reveal_syncs_visibility_and_sets_real_title_before_show() {
        let (mut core, sys, ctx, w1, ids) = drag_ready(2);
        core.with_window(w1, |c| c.run(&ctx, Action::MoveToNewWindow(ids[1])));
        core.pump(&ctx);
        let w2 = core.windows.last().unwrap().ui.id;
        core.docs.get_mut(&ids[1]).unwrap().text.push_str("e");
        core.docs.get_mut(&ids[1]).unwrap().edited();
        core.docs.get_mut(&ids[1]).unwrap().update_dirty();
        sys.0.lock().unwrap().titles = vec![(31, window_title_marker(w2))];
        redeclare(&mut core, w2);
        let shared = Mutex::new(core);
        let mut t = 0.0;
        let out = prod_frame(&ctx, &shared, w2, vec![], Modifiers::NONE, false, &mut t);
        let cmds = cmds_of(&out, w2);
        assert!(cmds.iter().any(|c| matches!(c, ViewportCommand::Visible(true))), "{cmds:?}");
        let c = shared.lock().unwrap();
        let want = window_title(&c.docs[&ids[1]]);
        assert!(want.starts_with('*'), "未保存の印が付く: {want}");
        let s = sys.0.lock().unwrap();
        assert_eq!(s.titles_set, vec![(31, want.clone())]);
        assert!(!s.titles_set[0].1.contains('#'), "内部の印は見せない");
        let pos = |op: &Op| s.ops.iter().position(|o| o == op).unwrap();
        assert!(pos(&Op::Title(31)) < pos(&Op::Show(31)), "タイトルは表示の前");
        assert!(pos(&Op::Move(31, s.moves[0].1, s.moves[0].2)) < pos(&Op::Title(31)));
        // egui のタイトルも同じ (元の印に戻らない)
        assert!(cmds
            .iter()
            .any(|c| matches!(c, ViewportCommand::Title(t) if *t == want)));
    }

    /// 予備のウィンドウを表示するときも同じ: 本当のタイトル (未保存の `*` 付き) を表示の前に付け、
    /// `Title` と `Visible(true)` を egui へ送る。`update_ui` は同じ題を送り直さない
    #[test]
    fn show_spare_sets_title_and_syncs_visibility() {
        let (mut core, sys, ctx, w1, ids) = drag_ready(3);
        warm(&mut core, &ctx, w1);
        let sp = spare_of(&core).unwrap();
        sys.0.lock().unwrap().titles = vec![(88, window_title_marker(sp))];
        redeclare(&mut core, sp);
        let shared = Mutex::new(core);
        frame_of(&ctx, &shared, sp, false);
        let mut core = shared.into_inner().unwrap();
        core.docs.get_mut(&ids[1]).unwrap().text.push_str("e");
        core.docs.get_mut(&ids[1]).unwrap().edited();
        core.docs.get_mut(&ids[1]).unwrap().update_dirty();
        sys.0.lock().unwrap().cursor = Some(egui::pos2(150.0, 120.0));
        // 命令は、その pass で使われた viewport の出力にだけ載る: 予備の viewport の pass の中で実行する
        let mut raw = egui::RawInput {
            viewport_id: window_viewport_id(sp),
            ..Default::default()
        };
        raw.viewports.clear();
        raw.viewports.insert(window_viewport_id(sp), egui::ViewportInfo::default());
        let out = ctx.run(raw, |ctx| {
            core.with_window(w1, |c| c.run(ctx, Action::TearOff(ids[1])));
            core.pump(ctx)
        });
        let out_cmds = cmds_of(&out, sp);
        let want = window_title(&core.docs[&ids[1]]);
        assert!(want.starts_with('*'));
        assert_eq!(sys.0.lock().unwrap().titles_set, vec![(88, want.clone())]);
        assert_eq!(win(&core, sp).ui.last_title, want);
        assert!(out_cmds.iter().any(|c| matches!(c, ViewportCommand::Title(t) if *t == want)), "{out_cmds:?}");
        // タイトル行を隠して運ぶので、表示は枠を外す命令が反映される次の pass まで待つ
        // (先に表示すると、タイトル行が一瞬見える)
        assert!(out_cmds.iter().any(|c| matches!(c, ViewportCommand::Decorations(false))), "{out_cmds:?}");
        assert!(!out_cmds.iter().any(|c| matches!(c, ViewportCommand::Visible(true))), "{out_cmds:?}");
        assert!(!sys.0.lock().unwrap().ops.contains(&Op::Show(88)));
        let mut raw = egui::RawInput {
            viewport_id: window_viewport_id(sp),
            ..Default::default()
        };
        raw.viewports.clear();
        raw.viewports.insert(window_viewport_id(sp), egui::ViewportInfo::default());
        core.sh.pass_epoch += 1; // 次のフレーム
        let out2 = ctx.run(raw, |ctx| core.pump(ctx));
        let out_cmds2 = cmds_of(&out2, sp);
        assert!(out_cmds2.iter().any(|c| matches!(c, ViewportCommand::Visible(true))), "{out_cmds2:?}");
        let s = sys.0.lock().unwrap();
        let pos = |op: &Op| s.ops.iter().position(|o| o == op).unwrap();
        assert!(pos(&Op::Title(88)) < pos(&Op::Show(88)));
    }

    fn key_n_ev() -> egui::Event {
        egui::Event::Key {
            key: Key::N,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::COMMAND | Modifiers::SHIFT,
        }
    }

    /// タブの列が別アプリのウィンドウに覆われていれば、その真上では結合しない。
    /// 運んでいるウィンドウ自身は遮蔽物に数えない
    #[test]
    fn reattach_is_blocked_by_foreign_window_covering_the_bar() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        core.window_mut(w1).unwrap().ui.hwnd = 55;
        core.window_mut(w2).unwrap().ui.hwnd = 20;
        let r = |x0: f32, y0: f32, x1: f32, y1: f32| {
            egui::Rect::from_min_max(egui::pos2(x0, y0), egui::pos2(x1, y1))
        };
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(60.0, 120.0));
            s.down = true;
            s.stack = vec![99, 20];
            // 手前から: 運んでいるウィンドウ・別のアプリ (x 1200..1500 を覆う)・w2
            s.rects = vec![
                (55, r(0.0, 0.0, 2000.0, 2000.0)),
                (99, r(1200.0, 0.0, 1500.0, 100.0)),
                (20, r(1000.0, 0.0, 1800.0, 600.0)),
            ];
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
        core.pump(&ctx);
        // 別アプリに覆われた列の上: 結合しない
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1300.0, 40.0));
        core.pump(&ctx);
        assert!(!tabs_of(&core, w2).contains(&a), "覆われた列には入らない");
        assert!(matches!(core.sh.drag.as_ref().unwrap().phase, tabdrag::Phase::Carrying { .. }));
        // 覆われていない列の上: 結合する
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1100.0, 40.0));
        core.pump(&ctx);
        assert!(tabs_of(&core, w2).contains(&a));
    }

    // ---- 第 3 回レビューの指摘への回帰テスト ----

    /// eframe が viewport の出力を取り込むのを真似る: 最初は宣言をそのまま保持し、
    /// 次からは `ViewportBuilder::patch` の差分の命令と、出力の命令を記録する
    #[derive(Default)]
    struct FakeIntegration {
        builders: std::collections::HashMap<egui::ViewportId, egui::ViewportBuilder>,
        log: Vec<ViewportCommand>,
    }

    impl FakeIntegration {
        fn absorb(&mut self, out: &egui::FullOutput, vid: egui::ViewportId) {
            for (id, vo) in &out.viewport_output {
                if *id != vid {
                    continue;
                }
                match self.builders.entry(*id) {
                    std::collections::hash_map::Entry::Vacant(e) => {
                        e.insert(vo.builder.clone());
                    }
                    std::collections::hash_map::Entry::Occupied(mut e) => {
                        let (cmds, _) = e.get_mut().patch(vo.builder.clone());
                        self.log.extend(cmds);
                    }
                }
                self.log.extend(vo.commands.clone());
            }
        }
    }

    /// ROOT の 1 回の更新 (ウィンドウの宣言) を実行する
    fn root_pass(ctx: &egui::Context, shared: &Arc<Mutex<Core>>) -> egui::FullOutput {
        ctx.run(egui::RawInput::default(), |ctx| {
            let mut c = lock_core(shared);
            declare_editor_windows(&mut c, shared, ctx);
        })
    }

    /// 隠して作ったウィンドウを表示した後、ROOT が宣言し直す前に子が描かれても (egui が保持する
    /// 宣言の `visible: false` から) `Visible(false)` は出ず、表示したままになる。
    /// 表示は ROOT が指定なしで宣言し直した後 (同じ ROOT の更新の中) で、`Visible(true)` は 1 回だけ
    #[test]
    fn revealed_window_is_not_hidden_again_by_stale_declaration() {
        let (mut core, sys, ctx, w1, ids) = drag_ready(2);
        ctx.set_embed_viewports(false);
        core.with_window(w1, |c| c.run(&ctx, Action::MoveToNewWindow(ids[1])));
        core.pump(&ctx);
        let w2 = core.windows.last().unwrap().ui.id;
        sys.0.lock().unwrap().titles = vec![(31, window_title_marker(w2))];
        let shared = Arc::new(Mutex::new(core));
        let vid = window_viewport_id(w2);
        let mut integ = FakeIntegration::default();
        let child = |t: f64| {
            let mut raw = egui::RawInput {
                viewport_id: vid,
                time: Some(t),
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
                ..Default::default()
            };
            raw.viewports.clear();
            raw.viewports.insert(vid, egui::ViewportInfo::default());
            raw
        };
        let visible = |log: &[ViewportCommand], v: bool| {
            log.iter().filter(|c| matches!(c, ViewportCommand::Visible(x) if *x == v)).count()
        };
        // 表示 (`Visible(true)`) より後に出た `Visible(false)` の数 (隠れている間の分は数えない)
        let hidden_after_show = |log: &[ViewportCommand]| {
            let first = log.iter().position(|c| matches!(c, ViewportCommand::Visible(true)));
            first.map_or(0, |p| log[p..].iter().filter(|c| matches!(c, ViewportCommand::Visible(false))).count())
        };
        // 最初の宣言 (隠して作る)
        let out = root_pass(&ctx, &shared);
        integ.absorb(&out, vid);
        assert_eq!(integ.builders[&vid].visible, Some(false));
        // 子の最初の描画: ROOT がまだ宣言し直していないので、表示しない
        let out = ctx.run(child(1.0), |ctx| editor_window_frame(&shared, w2, ctx));
        integ.absorb(&out, vid);
        assert!(!win(&lock_core(&shared), w2).ui.shown);
        assert_eq!(visible(&integ.log, true), 0);
        // 子がもう一度描かれても (ROOT の宣言し直しの前)、まだ表示しない
        let out = ctx.run(child(1.1), |ctx| editor_window_frame(&shared, w2, ctx));
        integ.absorb(&out, vid);
        assert!(!win(&lock_core(&shared), w2).ui.shown);
        // ROOT が指定なしで宣言し直す: 同じ更新の中で表示する
        let out = root_pass(&ctx, &shared);
        integ.absorb(&out, vid);
        assert!(win(&lock_core(&shared), w2).ui.shown);
        assert_eq!(visible(&integ.log, true), 1, "{:?}", integ.log);
        assert_eq!(hidden_after_show(&integ.log), 0, "{:?}", integ.log);
        // ROOT を挟まずに子がもう一度描かれても、隠れない・表示の命令も繰り返さない
        for k in 0..3 {
            let out = ctx.run(child(2.0 + k as f64), |ctx| editor_window_frame(&shared, w2, ctx));
            integ.absorb(&out, vid);
        }
        assert_eq!(hidden_after_show(&integ.log), 0, "{:?}", integ.log);
        assert_eq!(visible(&integ.log, true), 1, "{:?}", integ.log);
        // ROOT を挟んでも同じ
        let out = root_pass(&ctx, &shared);
        integ.absorb(&out, vid);
        let out = ctx.run(child(9.0), |ctx| editor_window_frame(&shared, w2, ctx));
        integ.absorb(&out, vid);
        assert_eq!(hidden_after_show(&integ.log), 0, "{:?}", integ.log);
        assert_eq!(visible(&integ.log, true), 1, "{:?}", integ.log);
        assert!(win(&lock_core(&shared), w2).ui.shown);
    }

    #[test]
    fn drop_on_other_bar_while_move_is_refused_attaches_after_frame() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let _a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        let d = win(&core, w2).tabs[0];
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        let (mut core, w3) = ready_spare_window(core, &sys, &ctx, w1, 77);
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(150.0, 120.0));
            s.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(b)));
        core.pump(&ctx);
        assert_eq!(core.windows.len(), 3);
        assert_eq!(tabs_of(&core, w3), vec![b]);
        // 結合先が入力を処理している間に、その列の上でボタンが離された
        core.window_mut(w2).unwrap().ui.in_flight = true;
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(1100.0, 40.0));
            s.down = false;
        }
        core.pump(&ctx);
        assert!(core.sh.drag.is_none(), "セッションは終わる");
        assert_eq!(tabs_of(&core, w3), vec![b], "まだ移っていない");
        assert!(core.sh.pending_attach.is_some());
        assert_eq!(core.windows.len(), 3, "結合を待つ間は、予備を作らない");
        // そのフレームの処理が済んだ (`editor_window_frame` の終わりの `pump`)
        core.window_mut(w2).unwrap().ui.in_flight = false;
        core.pump(&ctx);
        assert_eq!(tabs_of(&core, w2), vec![d, b], "指定の位置へ移る");
        assert!(core.sh.pending_attach.is_none());
        // 運んでいたウィンドウは、壊さずに隠して、予備になる
        assert!(!win(&core, w3).ui.closing && win(&core, w3).ui.spare);
        assert_eq!(core.sh.spare, Some(w3));
        assert_eq!(core.windows.len(), 3);
        assert_eq!(win(&core, w2).ui.active, 1);
    }

    /// 結合先が無くなったら、保留した結合は捨てる
    #[test]
    fn pending_attach_is_dropped_when_target_disappears() {
        let (mut core, _, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        core.sh.pending_attach = Some(PendingAttach { doc: a, group: Vec::new(), win: w1, target: w2, index: 0 });
        core.window_mut(w2).unwrap().ui.closing = true;
        core.pump(&ctx);
        assert!(core.sh.pending_attach.is_none());
        assert_eq!(tabs_of(&core, w1), vec![a]);
    }

    /// ウィンドウごと運んでいる間に読み込みが終わって 2 つ目のタブが増えても、結合のとき
    /// 運んでいたウィンドウは壊さない (増えたタブごと、その場に残す)。放した瞬間に結合する場合と、
    /// 入力の反映待ちで結合が保留される場合の両方
    #[test]
    fn carried_window_that_gained_a_tab_survives_attach() {
        for pending in [false, true] {
            let (mut core, sys, ctx) = core_with_sys();
            let w1 = core.add_window();
            let w2 = core.add_window();
            let a = win(&core, w1).tabs[0];
            let d = win(&core, w2).tabs[0];
            publish(&mut core, w1, 0.0, 0.0);
            publish(&mut core, w2, 1000.0, 0.0);
            core.window_mut(w1).unwrap().ui.hwnd = 55;
            core.window_mut(w2).unwrap().ui.hwnd = 20;
            {
                let mut s = sys.0.lock().unwrap();
                s.cursor = Some(egui::pos2(60.0, 120.0));
                s.down = true;
            }
            core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
            core.pump(&ctx);
            assert!(matches!(
                core.sh.drag.as_ref().map(|d| &d.phase),
                Some(tabdrag::Phase::Carrying { win }) if *win == w1
            ));
            // 運んでいる間に、読み込みが終わって 2 つ目のタブが増えた
            let loaded = add_tab(&mut core, w1);
            if pending {
                core.window_mut(w2).unwrap().ui.in_flight = true;
            }
            {
                let mut s = sys.0.lock().unwrap();
                s.cursor = Some(egui::pos2(1100.0, 40.0));
                s.down = !pending;
                // OS の移動ループが動いている (運んでいたウィンドウを壊す・隠す経路の条件)
                s.in_move = true;
            }
            let vp = win(&core, w1).ui.viewport;
            // 結合の `pump` が出す命令に、運んでいたウィンドウを隠すもの (`Visible(false)`) が無いこと
            let mut hidden = false;
            let mut pump_watch = |core: &mut Core| {
                let out = ctx.run(Default::default(), |ctx| core.pump(ctx));
                hidden |= out.viewport_output.get(&vp).is_some_and(|o| {
                    o.commands.iter().any(|c| matches!(c, ViewportCommand::Visible(false)))
                });
            };
            pump_watch(&mut core);
            // 保留した結合の再試行が追加した移動ループの取り消し (再試行の前後で数えた差)
            let mut retry_cancels = None;
            if pending {
                assert!(core.sh.pending_attach.is_some());
                assert_eq!(tabs_of(&core, w1), vec![a, loaded], "まだ移っていない");
                // 保留した結合を再試行する直前にも、移動ループは動いている
                sys.0.lock().unwrap().in_move = true;
                core.window_mut(w2).unwrap().ui.in_flight = false;
                let before = sys.0.lock().unwrap().cancels.len();
                pump_watch(&mut core);
                let cancels = sys.0.lock().unwrap().cancels.clone();
                retry_cancels = Some(cancels[before..].to_vec());
            }
            assert_eq!(tabs_of(&core, w2), vec![d, a], "pending={pending}");
            match retry_cancels {
                Some(added) => assert_eq!(
                    added,
                    vec![55],
                    "pending=true: 再試行で、運んでいたウィンドウの移動ループを (1 回だけ) 終わらせる"
                ),
                None => assert_eq!(
                    sys.0.lock().unwrap().cancels.first(),
                    Some(&55),
                    "pending=false: 運んでいたウィンドウの移動ループを終わらせる"
                ),
            }
            let src = win(&core, w1);
            assert_eq!(src.tabs, vec![loaded], "pending={pending}");
            assert!(!src.ui.closing, "pending={pending}");
            assert!(core.sh.dying.is_empty(), "pending={pending}: 壊す待ちにしない");
            pump_watch(&mut core);
            assert!(!hidden, "pending={pending}: 隠さない");
        }
    }

    /// 運んでいる (ドラッグ中の) 未編集の空タブが、読み込みの結果で置き換えられても、
    /// ドラッグ (放した瞬間の結合も、入力の反映待ちで保留した結合も) は新しい文書を指し続け、
    /// 別のウィンドウのタブの列へ放すと、読み込んだ文書がそこへ移る
    #[test]
    fn carried_blank_tab_replaced_by_load_still_attaches() {
        for pending in [false, true] {
            let (mut core, sys, ctx) = core_with_sys();
            let w1 = core.add_window();
            let w2 = core.add_window();
            let a = win(&core, w1).tabs[0];
            let d = win(&core, w2).tabs[0];
            publish(&mut core, w1, 0.0, 0.0);
            publish(&mut core, w2, 1000.0, 0.0);
            core.window_mut(w1).unwrap().ui.hwnd = 55;
            core.window_mut(w2).unwrap().ui.hwnd = 20;
            let dir = std::env::temp_dir().join(format!(
                "rs_editor_repoint_{}_{}",
                std::process::id(),
                pending
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("loaded.txt");
            std::fs::write(&path, b"hello").unwrap();
            // 読み込みを頼んでから、その空タブを引き出す
            core.with_window(w1, |c| c.open_path(path.clone())).unwrap();
            {
                let mut s = sys.0.lock().unwrap();
                s.cursor = Some(egui::pos2(60.0, 120.0));
                s.down = true;
            }
            core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
            core.pump(&ctx);
            assert!(matches!(
                core.sh.drag.as_ref().map(|d| &d.phase),
                Some(tabdrag::Phase::Carrying { win }) if *win == w1
            ));
            if pending {
                // 読み込みが終わる前に、別のウィンドウのタブの列の上で、入力の反映待ちのままボタンを離す。
                // 結合は保留され、保留した結合はまだ空タブ (`a`) を指している
                core.window_mut(w2).unwrap().ui.in_flight = true;
                {
                    let mut s = sys.0.lock().unwrap();
                    s.cursor = Some(egui::pos2(1100.0, 40.0));
                    s.down = false;
                }
                core.pump(&ctx);
                assert!(core.sh.drag.is_none(), "ドラッグは終わる");
                assert_eq!(core.sh.pending_attach.as_ref().map(|p| p.doc), Some(a));
                assert_eq!(tabs_of(&core, w2), vec![d], "まだ移っていない");
            }
            // 実際の経路 (`poll_loads` → `finish_load`) で、読み込みが終わる
            for _ in 0..1000 {
                core.with_window(w1, |c| c.poll_loads(&ctx));
                if core.sh.loads.is_empty() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert!(core.sh.loads.is_empty());
            let loaded = win(&core, w1).tabs[0];
            assert_ne!(loaded, a, "空タブは読み込んだ文書へ置き換わる");
            if pending {
                // 保留していた結合も、読み込んだ文書を指す (置き換えで付け替えられる)
                assert_eq!(core.sh.pending_attach.as_ref().map(|p| p.doc), Some(loaded));
                assert!(core.sh.drag.is_none());
                core.window_mut(w2).unwrap().ui.in_flight = false;
                core.pump(&ctx);
            } else {
                assert_eq!(core.sh.drag.as_ref().map(|d| d.doc), Some(loaded), "ドラッグが新しい文書を指す");
                // 別のウィンドウのタブの列の上へ、ボタンを押したまま移す (反映待ちは無い)
                {
                    let mut s = sys.0.lock().unwrap();
                    s.cursor = Some(egui::pos2(1100.0, 40.0));
                    s.down = true;
                }
                core.pump(&ctx);
            }
            assert_eq!(tabs_of(&core, w2), vec![d, loaded], "pending={pending}");
            assert_eq!(core.docs[&loaded].text, "hello");
            assert!(core.sh.pending_attach.is_none(), "pending={pending}");
            if !pending {
                // 結合した後の Esc: 元のウィンドウへ、読み込んだ文書で戻る (戻す先の並びも付け替わる)
                sys.0.lock().unwrap().esc = true;
                core.pump(&ctx);
                assert!(core.sh.drag.is_none());
                assert_eq!(tabs_of(&core, w2), vec![d]);
                assert_eq!(tabs_of(&core, w1), vec![loaded]);
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// 別の仮想デスクトップにあるウィンドウ (DWM に隠されている) は、タブの列を覆うものとして数えない
    #[test]
    fn cloaked_window_does_not_block_reattach() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        core.window_mut(w1).unwrap().ui.hwnd = 55;
        core.window_mut(w2).unwrap().ui.hwnd = 20;
        let r = |x0: f32, y0: f32, x1: f32, y1: f32| {
            egui::Rect::from_min_max(egui::pos2(x0, y0), egui::pos2(x1, y1))
        };
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(60.0, 120.0));
            s.down = true;
            s.stack = vec![99, 20];
            s.rects = vec![
                (55, r(0.0, 0.0, 2000.0, 2000.0)),
                (99, r(1200.0, 0.0, 1500.0, 100.0)),
                (20, r(1000.0, 0.0, 1800.0, 600.0)),
            ];
            s.cloaked = vec![99];
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
        core.pump(&ctx);
        assert_eq!(core.sh.sys.window_stack(), vec![20], "隠されたウィンドウは重なり順に入らない");
        assert_eq!(core.sh.sys.window_at(egui::pos2(1300.0, 40.0), 55), 20);
        // 隠されているウィンドウの上: 実際には見えていないので、結合する
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1300.0, 40.0));
        core.pump(&ctx);
        assert!(tabs_of(&core, w2).contains(&a), "隠れたウィンドウは遮蔽物でない");
    }

    // ---- ドラッグ中に窓を作らない・預かって使い回す ----

    /// すばやく 出す → 入れる → 出す → 入れる → 出す を、同じドラッグの中で繰り返しても、
    /// ウィンドウは作らず、同じウィンドウ (予備だったもの) を使い回す。
    /// 使い回しの表示は、大きさと位置 → タイトル → 表示 の順。予備の作り直しはドラッグが終わってから 1 回
    #[test]
    fn rapid_out_in_out_in_out_reuses_one_window_and_creates_none() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let _a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        let _c = add_tab(&mut core, w1);
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        core.window_mut(w2).unwrap().ui.hwnd = 20;
        let (mut core, sp) = ready_spare_window(core, &sys, &ctx, w1, 88);
        let n_windows = core.windows.len();
        assert_eq!(n_windows, 3);
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(150.0, 120.0));
            s.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(b)));
        core.pump(&ctx);
        assert_eq!(core.sh.drag.as_ref().unwrap().phase, tabdrag::Phase::Carrying { win: sp });
        for round in 0..3 {
            // 入れる (他のウィンドウのタブの列の上へ)
            sys.0.lock().unwrap().cursor = Some(egui::pos2(1100.0, 40.0));
            core.pump(&ctx);
            assert_eq!(
                core.sh.drag.as_ref().unwrap().phase,
                tabdrag::Phase::Inserted { target: w2 },
                "round {round}"
            );
            assert_eq!(core.sh.parked, Some(sp), "round {round}");
            assert!(!win(&core, sp).ui.closing && win(&core, sp).tabs.is_empty());
            // 出す (列から離れる): 預かったウィンドウを使い回す
            publish(&mut core, w2, 1000.0, 0.0);
            let n_ops = sys.0.lock().unwrap().ops.len();
            sys.0.lock().unwrap().cursor = Some(egui::pos2(1020.0, 200.0));
            core.pump(&ctx);
            assert_eq!(
                core.sh.drag.as_ref().unwrap().phase,
                tabdrag::Phase::Carrying { win: sp },
                "round {round}: 同じウィンドウ"
            );
            assert_eq!(core.sh.parked, None);
            assert_eq!(tabs_of(&core, sp), vec![b]);
            let ops = sys.0.lock().unwrap().ops.clone();
            assert!(matches!(ops[n_ops], Op::Outer(88, _, _, 800, 572)), "{:?}", &ops[n_ops..]);
            assert_eq!(ops[n_ops + 1], Op::Title(88));
            assert!(!ops[n_ops..].contains(&Op::Show(88)), "表示は次の pump");
            // 動かしている間も、作らない
            core.pump(&ctx);
            assert_eq!(core.windows.len(), n_windows, "round {round}: ウィンドウを作らない");
            assert_eq!(core.sh.spare, None, "round {round}: 予備はドラッグ中に作らない");
        }
        // 最後は入れたままボタンを離す: 預かったウィンドウが予備になる (作り直さない)
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1100.0, 40.0));
        core.pump(&ctx);
        assert_eq!(core.sh.parked, Some(sp));
        sys.0.lock().unwrap().down = false;
        core.pump(&ctx);
        assert!(core.sh.drag.is_none() && core.sh.parked.is_none());
        assert_eq!(core.sh.spare, Some(sp));
        assert_eq!(core.windows.len(), n_windows);
        assert_eq!(core.windows.iter().filter(|w| w.ui.spare && !w.ui.closing).count(), 1);
    }

    /// ドラッグ中は `warm_spare` で予備を作らない。ドラッグが終わった直後に、ちょうど 1 つ作る
    #[test]
    fn no_spare_is_created_during_drag_and_one_right_after() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let _a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        let _c = add_tab(&mut core, w1);
        publish(&mut core, w1, 0.0, 0.0);
        let (mut core, sp) = ready_spare_window(core, &sys, &ctx, w1, 88);
        {
            let mut s = sys.0.lock().unwrap();
            s.cursor = Some(egui::pos2(150.0, 120.0));
            s.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(b)));
        core.pump(&ctx);
        assert!(core.sh.drag.is_some());
        let n = core.windows.len();
        for _ in 0..5 {
            core.warm_spare();
            core.pump(&ctx);
        }
        assert_eq!(core.windows.len(), n, "ドラッグ中は作らない");
        assert!(core.sh.warm_deferred);
        // OS の移動ループの最中も作らない
        sys.0.lock().unwrap().in_move = true;
        core.sh.drag = None;
        core.warm_spare();
        assert_eq!(core.windows.len(), n);
        sys.0.lock().unwrap().in_move = false;
        // 終わった直後に 1 つ
        core.pump(&ctx);
        assert_eq!(core.windows.len(), n + 1);
        let next = core.sh.spare.expect("作り直した");
        assert_ne!(next, sp);
        assert!(!core.sh.warm_deferred);
        core.pump(&ctx);
        core.pump(&ctx);
        assert_eq!(core.windows.len(), n + 1, "1 つだけ");
    }

    /// 預かったウィンドウは、他に予備があれば、ドラッグが終わったときに捨てる (予備は最大 1 つ)
    #[test]
    fn parked_window_is_retired_when_another_spare_exists() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        core.window_mut(w1).unwrap().ui.hwnd = 55;
        // w2 を描いた状態にして、予備 (S) を作る
        let (mut core, s) = ready_spare_window(core, &sys, &ctx, w2, 88);
        {
            let mut st = sys.0.lock().unwrap();
            st.cursor = Some(egui::pos2(60.0, 120.0));
            st.down = true;
        }
        // 1 つだけのタブはウィンドウごと運ぶ (予備は使わない)
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
        core.pump(&ctx);
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1020.0, 40.0));
        core.pump(&ctx);
        assert_eq!(core.sh.parked, Some(w1));
        assert_eq!(core.sh.spare, Some(s));
        sys.0.lock().unwrap().down = false;
        core.pump(&ctx);
        assert_eq!(core.sh.parked, None);
        assert!(win(&core, w1).ui.closing, "予備が他にあるので捨てる");
        assert!(!win(&core, s).ui.closing);
        assert_eq!(core.sh.spare, Some(s));
    }

    /// 預かったウィンドウ・予備があっても、「すべて終了」でも見張りでも、すべて閉じて終わる
    #[test]
    fn exit_all_and_watchdog_close_parked_and_spare_windows() {
        // 「すべて終了」
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        core.window_mut(w1).unwrap().ui.hwnd = 55;
        core.window_mut(w2).unwrap().ui.ready = true;
        {
            let mut st = sys.0.lock().unwrap();
            st.cursor = Some(egui::pos2(60.0, 120.0));
            st.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
        core.pump(&ctx);
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1020.0, 40.0));
        core.pump(&ctx);
        assert_eq!(core.sh.parked, Some(w1));
        core.sh.requests.push(Request::ExitAll);
        core.pump(&ctx);
        assert!(core.windows.iter().all(|w| w.ui.closing), "預かったウィンドウも閉じる");
        assert!(core.sh.parked.is_none() && core.sh.spare.is_none());
        core.reap_closed(&ctx);
        assert!(core.windows.is_empty());
        // 見張り: 預かったウィンドウだけが残る (実際のウィンドウは見えない) と、終わる
        let (mut core, _, ctx) = core_with_sys();
        let w = real_window(&mut core);
        let pk = core.add_empty_window(None);
        {
            let u = &mut core.window_mut(pk).unwrap().ui;
            u.spare = true;
            u.hwnd = 66;
        }
        core.sh.parked = Some(pk);
        core.window_mut(w).unwrap().ui.hidden_start = true;
        core.window_mut(w).unwrap().ui.shown = false;
        advance(&mut core, 6.0);
        assert!(host_run(&ctx, &mut core, false).1);
        advance(&mut core, 3.1);
        let (out, alive) = host_run(&ctx, &mut core, false);
        assert!(!alive && core.windows.is_empty());
        assert!(core.sh.parked.is_none());
        assert_eq!(root_close_count(&out), 1);
        // 預かったウィンドウだけが残った場合も、実質ウィンドウは無いので終わる
        let (mut core, _, ctx) = core_with_sys();
        let pk = core.add_empty_window(None);
        core.window_mut(pk).unwrap().ui.spare = true;
        core.sh.parked = Some(pk);
        let (_, alive) = host_run(&ctx, &mut core, false);
        assert!(!alive && core.windows.is_empty() && core.sh.parked.is_none());
    }

    /// 預かったウィンドウは、本物のウィンドウとして数えず、再結合の当たり判定にも入れない
    #[test]
    fn parked_window_is_excluded_from_counts_and_hit_tests() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let _a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        let _c = add_tab(&mut core, w1);
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        core.window_mut(w2).unwrap().ui.hwnd = 20;
        let (mut core, sp) = ready_spare_window(core, &sys, &ctx, w1, 88);
        {
            let mut st = sys.0.lock().unwrap();
            st.cursor = Some(egui::pos2(150.0, 120.0));
            st.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(b)));
        core.pump(&ctx);
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1100.0, 40.0));
        core.pump(&ctx);
        assert_eq!(core.sh.parked, Some(sp));
        // 数えない: ウィンドウの数・行き先の一覧・見張り
        core.refresh_peers();
        assert!(core.sh.peers.iter().all(|(id, _)| *id != sp));
        core.with_window(w1, |_| ());
        assert_eq!(core.sh.live_windows, 2);
        assert!(core.window(sp).unwrap().ui.spare);
        // 隠れた (画面に出ない) ウィンドウとして、最小化・非表示と同じ扱い (重なり順に入らない)
        assert!(sys.0.lock().unwrap().hides.contains(&88));
        assert!(!sys.0.lock().unwrap().visible.contains(&88));
    }


    // ---- レビュー指摘 (2 回目) への回帰テスト ----

    /// 引き出した瞬間にカーソルが別のウィンドウのタブの列の上にあり、同じ `pump` で表示してすぐ
    /// 預かっても、winit へは最後の状態 (`Visible(false)`) だけを 1 度送る。古い `Visible(true)` が
    /// 後から届いて、空のウィンドウが再び現れることはない
    #[test]
    fn show_then_park_in_one_pump_sends_only_final_visibility() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let _a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        let _c = add_tab(&mut core, w1);
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        core.window_mut(w2).unwrap().ui.hwnd = 20;
        let (mut core, sp) = ready_spare_window(core, &sys, &ctx, w1, 88);
        {
            let mut st = sys.0.lock().unwrap();
            st.cursor = Some(egui::pos2(1100.0, 40.0));
            st.down = true;
        }
        let mut raw = egui::RawInput {
            viewport_id: window_viewport_id(sp),
            ..Default::default()
        };
        raw.viewports.clear();
        raw.viewports.insert(window_viewport_id(sp), egui::ViewportInfo::default());
        let out = ctx.run(raw, |ctx| {
            core.with_window(w1, |c| c.run(ctx, Action::TearOff(b)));
            core.pump(ctx)
        });
        assert!(tabs_of(&core, w2).contains(&b), "同じ pump で結合した");
        assert_eq!(core.sh.parked, Some(sp));
        let vis: Vec<bool> = cmds_of(&out, sp)
            .iter()
            .filter_map(|c| match c {
                ViewportCommand::Visible(v) => Some(*v),
                _ => None,
            })
            .collect();
        assert_eq!(vis, vec![false], "最後の状態だけを 1 度");
        // ネイティブの表示 (アクティブにして前面へ出す) は、一度も行わない
        {
            let st = sys.0.lock().unwrap();
            assert!(st.shows.is_empty(), "{:?}", st.ops);
            assert!(!st.ops.contains(&Op::Show(88)));
            assert!(st.ops.contains(&Op::Hide(88)));
        }
        assert!(!win(&core, sp).ui.show_pending);
        assert!(win(&core, sp).ui.vis_sync.is_none());
    }

    /// 切り離しを待つ間にボタンが離されたとき、元のウィンドウが入力を処理中でも、離した位置で
    /// 開く予約は失われず、反映が済んでから開く
    #[test]
    fn release_while_waiting_opens_after_pending_input_is_applied() {
        let (mut core, sys, ctx, w1, ids) = drag_ready(3);
        warm(&mut core, &ctx, w1);
        sys.0.lock().unwrap().cursor = Some(egui::pos2(150.0, 120.0));
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(ids[1])));
        core.pump(&ctx);
        assert_eq!(core.sh.tear_wait, Some((w1, ids[1])));
        core.window_mut(w1).unwrap().ui.in_flight = true;
        {
            let mut st = sys.0.lock().unwrap();
            st.down = false;
            st.cursor = Some(egui::pos2(300.0, 260.0));
        }
        core.pump(&ctx);
        assert_eq!(core.windows.len(), 2, "まだ開けない");
        assert_eq!(tabs_of(&core, w1).len(), 3);
        let p = core.sh.pending_open.clone().expect("予約が残る");
        assert_eq!((p.from, p.doc, p.cursor), (w1, ids[1], egui::pos2(300.0, 260.0)));
        // 離した位置は、その後カーソルが動いても変わらない
        sys.0.lock().unwrap().cursor = Some(egui::pos2(900.0, 900.0));
        core.window_mut(w1).unwrap().ui.in_flight = false;
        core.pump(&ctx);
        assert!(core.sh.pending_open.is_none());
        let nw = core.windows.iter().map(|w| w.ui.id).find(|id| tabs_of(&core, *id) == vec![ids[1]]).unwrap();
        assert_eq!(tabs_of(&core, w1), vec![ids[0], ids[2]]);
        assert!(win(&core, nw).ui.place_at.is_some());
    }

    /// 待っている間にタブの列へ戻った (ボタンは押したまま) なら、予備が使えるようになっても
    /// 切り離さない
    #[test]
    fn waiting_tear_off_is_dropped_when_cursor_returns_to_bar() {
        let (mut core, sys, ctx, w1, ids) = drag_ready(3);
        warm(&mut core, &ctx, w1);
        let sp = spare_of(&core).unwrap();
        sys.0.lock().unwrap().cursor = Some(egui::pos2(150.0, 120.0));
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(ids[1])));
        core.pump(&ctx);
        assert_eq!(core.sh.tear_wait, Some((w1, ids[1])));
        sys.0.lock().unwrap().cursor = Some(egui::pos2(150.0, 40.0)); // 列の中へ戻った
        sys.0.lock().unwrap().titles = vec![(77, window_title_marker(sp))];
        redeclare(&mut core, sp);
        let shared = Mutex::new(core);
        frame_of(&ctx, &shared, sp, false);
        let mut core = shared.into_inner().unwrap();
        core.pump(&ctx);
        assert!(core.sh.drag.is_none(), "切り離さない");
        assert_eq!(tabs_of(&core, w1).len(), 3);
        assert!(core.sh.requests.is_empty() && core.sh.tear_wait.is_none());
        assert!(sys.0.lock().unwrap().shows.is_empty());
    }

    /// 待つ間は、毎回すぐ ROOT を再描画させず、短い間隔で見る
    #[test]
    fn waiting_tear_off_does_not_spin_the_host() {
        let (mut core, sys, ctx, w1, ids) = drag_ready(3);
        warm(&mut core, &ctx, w1);
        sys.0.lock().unwrap().cursor = Some(egui::pos2(150.0, 120.0));
        // これまでの再描画の要求を消化する
        for _ in 0..2 {
            let _ = ctx.run(egui::RawInput::default(), |_| {});
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(ids[1])));
        let _ = ctx.run(egui::RawInput::default(), |_| {});
        core.pump(&ctx);
        assert_eq!(core.sh.tear_wait, Some((w1, ids[1])));
        // `with_window` の要求 (`request`) は ROOT をすぐ起こすので、もう一度消化してから、
        // 待ちの再試行だけを数える
        let _ = ctx.run(egui::RawInput::default(), |_| {});
        core.pump(&ctx);
        let out = ctx.run(egui::RawInput::default(), |_| {});
        let delay = out.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
        assert!(delay >= std::time::Duration::from_millis(5), "{delay:?}");
    }

    /// 預かったウィンドウは、移動ループの取り消しが届く (ループが終わる) までは使わない
    #[test]
    fn parked_window_is_not_reused_until_move_loop_ends() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let _a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        let _c = add_tab(&mut core, w1);
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        core.window_mut(w2).unwrap().ui.hwnd = 20;
        let (mut core, sp) = ready_spare_window(core, &sys, &ctx, w1, 88);
        {
            let mut st = sys.0.lock().unwrap();
            st.cursor = Some(egui::pos2(150.0, 120.0));
            st.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(b)));
        core.pump(&ctx);
        {
            let mut st = sys.0.lock().unwrap();
            st.in_move = true;
            st.ignore_cancel = true;
            st.cursor = Some(egui::pos2(1100.0, 40.0));
        }
        core.pump(&ctx);
        assert_eq!(core.sh.parked, Some(sp));
        assert!(core.ready_spare().is_none(), "ループが続く間は使わない");
        // すぐ引き出し直しても、窓は作らず待つ
        publish(&mut core, w2, 1000.0, 0.0);
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1020.0, 200.0));
        let n = core.windows.len();
        core.pump(&ctx);
        assert_eq!(core.windows.len(), n);
        assert_eq!(tabs_of(&core, sp), Vec::<u64>::new());
        assert_eq!(core.sh.tear_wait, Some((w2, b)));
        // ループが終わったら、同じウィンドウを使う
        sys.0.lock().unwrap().in_move = false;
        core.pump(&ctx);
        assert_eq!(tabs_of(&core, sp), vec![b]);
    }

    /// 「すべて終了」でも、移動ループが続く間は預かったウィンドウを壊さない。ループが終わる、
    /// または時間切れで閉じる (終了が止まらない)
    #[test]
    fn exit_all_waits_for_move_loop_of_parked_window_with_timeout() {
        for timeout in [false, true] {
            let (mut core, sys, ctx) = core_with_sys();
            let w1 = core.add_window();
            let w2 = core.add_window();
            let a = win(&core, w1).tabs[0];
            publish(&mut core, w1, 0.0, 0.0);
            publish(&mut core, w2, 1000.0, 0.0);
            core.window_mut(w1).unwrap().ui.hwnd = 55;
            {
                let mut st = sys.0.lock().unwrap();
                st.cursor = Some(egui::pos2(60.0, 120.0));
                st.down = true;
            }
            core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
            core.pump(&ctx);
            {
                let mut st = sys.0.lock().unwrap();
                st.in_move = true;
                st.ignore_cancel = true;
                st.cursor = Some(egui::pos2(1020.0, 40.0));
            }
            core.pump(&ctx);
            assert_eq!(core.sh.parked, Some(w1));
            core.sh.requests.push(Request::ExitAll);
            core.pump(&ctx);
            assert!(!win(&core, w1).ui.closing, "ループの最中は壊さない");
            assert_eq!(core.sh.dying.len(), 1);
            assert!(win(&core, w2).ui.closing);
            // まだ残っているので、ホストはアプリを終えない
            assert!(host_run(&ctx, &mut core, false).1 || !core.windows.is_empty());
            if timeout {
                advance(&mut core, DYING_TIMEOUT_SECS + 0.5);
            } else {
                sys.0.lock().unwrap().in_move = false;
            }
            core.pump(&ctx);
            assert!(win(&core, w1).ui.closing, "timeout={timeout}");
            let (out, alive) = host_run(&ctx, &mut core, false);
            assert!(!alive && core.windows.is_empty(), "timeout={timeout}");
            assert_eq!(root_close_count(&out), 1);
        }
    }

    /// 預かったウィンドウを普通の予備へ昇格するとき、前の持ち主の検索バーなどの UI の状態は
    /// 引き継がない (ハンドルと宣言の状態だけ残る)
    #[test]
    fn promoted_parked_window_has_fresh_ui_state() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        {
            let u = &mut core.window_mut(w1).unwrap().ui;
            u.hwnd = 55;
            u.ready = true;
            u.redeclared = true;
            u.declared = true;
            u.find.open = true;
            u.find.query = "abc".into();
            u.status = "古い状態".into();
            u.last_title = "old".into();
        }
        {
            let mut st = sys.0.lock().unwrap();
            st.cursor = Some(egui::pos2(60.0, 120.0));
            st.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
        core.pump(&ctx);
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1020.0, 40.0));
        core.pump(&ctx);
        assert_eq!(core.sh.parked, Some(w1));
        sys.0.lock().unwrap().down = false;
        core.pump(&ctx);
        assert_eq!(core.sh.spare, Some(w1));
        let u = &win(&core, w1).ui;
        assert!(!u.find.open && u.find.query.is_empty(), "検索バーは引き継がない");
        assert!(u.last_title.is_empty());
        assert_ne!(u.status, "古い状態");
        assert!(u.spare && !u.shown && u.hidden_start);
        assert_eq!(u.hwnd, 55);
        assert!(u.ready && u.redeclared && u.declared);
        assert_eq!(core.ready_spare(), Some(w1));
    }


    // ---- レビュー指摘 (3 回目) への回帰テスト ----

    /// 結合し直した後の切り離しの待ち (Inserted のまま) は、毎フレームすぐ ROOT を起こさず、
    /// 短い間隔で見る
    #[test]
    fn re_tear_off_wait_in_inserted_phase_does_not_spin() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let _a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        let _c = add_tab(&mut core, w1);
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        core.window_mut(w2).unwrap().ui.hwnd = 20;
        let (mut core, sp) = ready_spare_window(core, &sys, &ctx, w1, 88);
        {
            let mut st = sys.0.lock().unwrap();
            st.cursor = Some(egui::pos2(150.0, 120.0));
            st.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(b)));
        core.pump(&ctx);
        {
            let mut st = sys.0.lock().unwrap();
            st.in_move = true; // 預かったウィンドウは、ループが終わるまで使えない
            st.ignore_cancel = true;
            st.cursor = Some(egui::pos2(1100.0, 40.0));
        }
        core.pump(&ctx);
        assert_eq!(core.sh.parked, Some(sp));
        publish(&mut core, w2, 1000.0, 0.0);
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1020.0, 200.0));
        core.pump(&ctx);
        assert_eq!(core.sh.tear_wait, Some((w2, b)));
        assert!(matches!(core.sh.drag.as_ref().unwrap().phase, tabdrag::Phase::Inserted { .. }));
        for _ in 0..2 {
            let _ = ctx.run(egui::RawInput::default(), |_| {});
        }
        core.pump(&ctx);
        let out = ctx.run(egui::RawInput::default(), |_| {});
        let delay = out.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
        assert!(delay >= std::time::Duration::from_millis(5), "{delay:?}");
    }

    /// 別のウィンドウの列から 4〜24 点離れた所で、切り離しを待ったまま放した: 運んでいる間と同じ
    /// 4 点で見て、新しいウィンドウを開く (予備が使えるかどうかで結果を変えない)
    #[test]
    fn release_while_waiting_near_another_strip_uses_the_four_point_margin() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let _a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        let _c = add_tab(&mut core, w1);
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        core.window_mut(w2).unwrap().ui.hwnd = 20;
        let (mut core, _sp) = ready_spare_window(core, &sys, &ctx, w1, 88);
        {
            let mut st = sys.0.lock().unwrap();
            st.cursor = Some(egui::pos2(150.0, 120.0));
            st.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(b)));
        core.pump(&ctx);
        {
            let mut st = sys.0.lock().unwrap();
            st.in_move = true; // 預かったウィンドウは、ループが終わるまで使えない
            st.ignore_cancel = true;
            st.cursor = Some(egui::pos2(1100.0, 40.0));
        }
        core.pump(&ctx);
        publish(&mut core, w2, 1000.0, 0.0);
        let bar2 = win(&core, w2).ui.geom.as_ref().unwrap().bar;
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1020.0, bar2.bottom() + 10.0));
        core.pump(&ctx);
        assert_eq!(core.sh.tear_wait, Some((w2, b)), "4 点を越えたので、切り離しを待つ");
        sys.0.lock().unwrap().down = false;
        core.pump(&ctx);
        // 列に戻ったとはみなさず、離した位置で b だけの新しいウィンドウを開く
        if let Some(p) = core.sh.pending_open.clone() {
            assert_eq!((p.from, p.doc), (w2, b));
            core.pump(&ctx);
        }
        assert!(core.sh.drag.is_none());
        assert_eq!(tabs_of(&core, w2).len(), 1, "結合先には残らない");
        let nw = core.windows.iter().find(|w| w.tabs == vec![b] && w.ui.id != w2).expect("b の新しいウィンドウ");
        // タブの中のつかんだ位置 (b の左端から 46) がカーソルの下に来る (列の中の b の位置からではない)
        let g2 = win(&core, w2).ui.geom.clone().unwrap();
        let want_x = 1020.0 - 46.0 * g2.ppp - (g2.bar.left() + 4.0 * g2.ppp - g2.inner.left()) - g2.outer_offset.x;
        assert_eq!(nw.ui.place_at.map(|p| p.0), Some(want_x.round() as i32));
    }

    /// 結合先でのタブ 1 つの並べ替え: つかんだ位置は結合先のタブの幅に収め、左端は列の見えている
    /// 範囲に収める (描くときと同じ)。ポインタに付けたタブの右端は、見えている範囲の右端で止まる
    #[test]
    fn inserted_reorder_clamps_the_grab_and_the_visible_strip_like_drawing() {
        let g = tabdrag::WinGeom {
            inner: egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(800.0, 600.0)),
            outer_offset: egui::vec2(8.0, 31.0),
            ppp: 1.0,
            bar: egui::Rect::from_min_max(egui::pos2(0.0, 28.0), egui::pos2(800.0, 56.0)),
            tabs: vec![(1, 0.0, 80.0), (2, 80.0, 160.0), (3, 160.0, 240.0), (4, 240.0, 320.0)],
        };
        let s = tabdrag::DragSession {
            doc: 2,
            phase: tabdrag::Phase::Inserted { target: 1 },
            grab: egui::vec2(0.0, 0.0),
            native_attempts: 0,
            last_attempt: 0.0,
            native_seen: false,
            origin: None,
            tab_grab: 150.0, // 元のウィンドウの広いタブの右寄りをつかんだ
            group: Vec::new(),
        };
        let full = (0.0, 800.0);
        // つかんだ位置は 80 に収める: 左端 170・右端 250 で、右隣 (160..240) の 6 割 (208) を越える
        assert_eq!(insert_index_for(250.0, &s, &[2], &g, true, full), 2);
        // 見えている範囲の右端が 200 なら、右端は 200 で止まり (208 に届かない)、入れ替わらない
        assert_eq!(insert_index_for(1000.0, &s, &[2], &g, true, (0.0, 200.0)), 1);
        assert_eq!(insert_index_for(1000.0, &s, &[2], &g, true, full), 3);
        // つかんだ位置は点: 倍率 2 のウィンドウでは物理ピクセルで 2 倍 (タブの中の同じ位置)
        let g2 = tabdrag::WinGeom {
            ppp: 2.0,
            tabs: vec![(1, 0.0, 160.0), (2, 160.0, 320.0), (3, 320.0, 480.0)],
            ..g.clone()
        };
        let s2 = tabdrag::DragSession { tab_grab: 30.0, ..s.clone() };
        // 左端 = 430 - 60 = 370、右端 530: 右隣 (320..480) の 6 割 (416) を越える
        assert_eq!(insert_index_for(430.0, &s2, &[2], &g2, true, (0.0, 1600.0)), 2);
        // 物理ピクセルのまま (30) なら、左端 400・右端 560 で同じ。境目の手前で比べる: 右端 410 では入れ替わらない
        assert_eq!(insert_index_for(310.0, &s2, &[2], &g2, true, (0.0, 1600.0)), 1);
    }

    /// 最後の本物のウィンドウを個別に閉じたとき、預かったウィンドウの移動ループが続いていれば、
    /// 壊さずに待つ (ループが終わるまで)。終わったら閉じて、アプリも終わる
    #[test]
    fn closing_last_real_window_waits_for_parked_move_loop() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let a = win(&core, w1).tabs[0];
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        core.window_mut(w1).unwrap().ui.hwnd = 55;
        {
            let mut st = sys.0.lock().unwrap();
            st.cursor = Some(egui::pos2(60.0, 120.0));
            st.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(a)));
        core.pump(&ctx);
        {
            let mut st = sys.0.lock().unwrap();
            st.in_move = true;
            st.ignore_cancel = true;
            st.cursor = Some(egui::pos2(1020.0, 40.0));
        }
        core.pump(&ctx);
        assert_eq!(core.sh.parked, Some(w1));
        // 最後の本物のウィンドウ (w2) を個別に閉じる
        core.with_window(w2, |c| c.close_window(&ctx));
        let (_, alive) = host_run(&ctx, &mut core, false);
        assert!(alive || !core.windows.is_empty());
        assert!(core.window(w1).is_some_and(|w| !w.ui.closing), "ループの最中は壊さない");
        assert_eq!(core.sh.dying.len(), 1);
        assert!(core.sh.parked.is_none());
        sys.0.lock().unwrap().in_move = false;
        let _ = host_run(&ctx, &mut core, false);
        let (out, alive) = host_run(&ctx, &mut core, false);
        assert!(!alive && core.windows.is_empty());
        assert_eq!(root_close_count(&out), 1);
    }

    /// 新しいウィンドウ (Ctrl+Shift+N・右クリックの「新しいウィンドウで開く」) は、ドラッグで預かった
    /// ウィンドウ (他の持ち主の UI の状態が残る) を使わない
    #[test]
    fn new_window_paths_do_not_use_the_parked_window() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let _a = win(&core, w1).tabs[0];
        let b = add_tab(&mut core, w1);
        let _c = add_tab(&mut core, w1);
        publish(&mut core, w1, 0.0, 0.0);
        publish(&mut core, w2, 1000.0, 0.0);
        core.window_mut(w2).unwrap().ui.hwnd = 20;
        let (mut core, sp) = ready_spare_window(core, &sys, &ctx, w1, 88);
        {
            let mut st = sys.0.lock().unwrap();
            st.cursor = Some(egui::pos2(150.0, 120.0));
            st.down = true;
        }
        core.with_window(w1, |c| c.run(&ctx, Action::TearOff(b)));
        core.pump(&ctx);
        sys.0.lock().unwrap().cursor = Some(egui::pos2(1100.0, 40.0));
        core.pump(&ctx);
        assert_eq!(core.sh.parked, Some(sp));
        assert!(core.ready_spare().is_some(), "同じドラッグの切り離しなら使える");
        assert!(core.ready_fresh_spare().is_none(), "新しいウィンドウ用には使わない");
        let n = core.windows.len();
        core.sh.requests.push(Request::NewWindow { from: w1 });
        core.sh.requests.push(Request::MoveToNewWindow { from: w1, doc: win(&core, w1).tabs[0] });
        core.pump(&ctx);
        assert_eq!(core.sh.parked, Some(sp), "預かったままで、使っていない");
        assert!(tabs_of(&core, sp).is_empty());
        assert_eq!(core.windows.len(), n + 2, "別に作る");
    }

    // ---- 単一インスタンス (他のプロセスから届いたファイル) ----

    /// 他のプロセスからのファイルの一覧を、本番と同じ経路 (受け口 → ホストの更新) で届ける。
    /// ホストは、ウィンドウの viewport を宣言する (宣言されない viewport への命令は、egui が捨てる)
    fn send_external(core: &mut Core, ctx: &egui::Context, paths: Vec<PathBuf>) -> egui::FullOutput {
        thread_local! {
            // 返事の受け口は、テストが終わるまで生かしておく (捨てると、依頼元が諦めたことになる)
            static KEEP: std::cell::RefCell<Vec<mpsc::Receiver<bool>>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        let (out, rx) = send_external_acked(core, ctx, paths);
        KEEP.with(|k| k.borrow_mut().push(rx));
        out
    }

    /// `send_external` と同じで、依頼元への返事の受け口も返す
    /// (返事を受け取る側が生きていないと、依頼は処理されない)
    fn send_external_acked(
        core: &mut Core,
        ctx: &egui::Context,
        paths: Vec<PathBuf>,
    ) -> (egui::FullOutput, mpsc::Receiver<bool>) {
        let (tx, rx) = mpsc::channel();
        let (rtx, rrx) = mpsc::channel();
        tx.send(ExtOpen { paths, reply: rtx }).unwrap();
        core.sh.ext_rx = Some(rx);
        (host_run_declared(core, ctx), rrx)
    }

    /// ホストの 1 回の更新 (ウィンドウの viewport も宣言する)
    fn host_run_declared(core: &mut Core, ctx: &egui::Context) -> egui::FullOutput {
        // 別のウィンドウとして宣言する (既定は ROOT の中へ埋め込むので、命令が出力されない)
        ctx.set_embed_viewports(false);
        let mut raw = egui::RawInput {
            viewport_id: egui::ViewportId::ROOT,
            time: Some(1.0),
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1.0, 1.0))),
            ..Default::default()
        };
        raw.viewports.clear();
        raw.viewports.insert(egui::ViewportId::ROOT, egui::ViewportInfo::default());
        ctx.run(raw, |ctx| {
            host_frame(core, ctx);
            for w in &core.windows {
                ctx.show_viewport_deferred(w.ui.viewport, egui::ViewportBuilder::default(), |_, _| {});
            }
        })
    }

    /// ウィンドウ `wid` の viewport に、`Focus` の命令が送られたか
    fn focused_by(out: &egui::FullOutput, wid: WindowId) -> bool {
        out.viewport_output
            .get(&window_viewport_id(wid))
            .is_some_and(|o| o.commands.iter().any(|c| matches!(c, ViewportCommand::Focus)))
    }

    /// 実行中の読み込みを、`wins` のウィンドウで取り込み切る
    fn settle_core_loads(core: &mut Core, ctx: &egui::Context, wins: &[WindowId]) {
        for _ in 0..1000 {
            for w in wins {
                core.with_window(*w, |c| c.poll_loads(ctx));
            }
            if core.sh.loads.is_empty() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("読み込みが終わらない");
    }

    /// ハンドル 11・22 の 2 つのウィンドウに、それぞれ a.txt・b.txt を開いた状態
    fn two_windows_with_files(t: &Tmp) -> (Core, FakeSys, egui::Context, WindowId, WindowId) {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        core.window_mut(w1).unwrap().ui.hwnd = 11;
        core.window_mut(w2).unwrap().ui.hwnd = 22;
        core_open(&mut core, w1, &t.file("a.txt", b"aaa"));
        core_open(&mut core, w2, &t.file("b.txt", b"bbb"));
        // 各ウィンドウの viewport を、egui に知らせておく (命令が出力に載る)
        let mut clock = 0.0;
        window_frame(&ctx, &mut core, w1, &mut clock, false);
        window_frame(&ctx, &mut core, w2, &mut clock, false);
        (core, sys, ctx, w1, w2)
    }

    /// 設定が入 (既定) なら、最後にフォーカスのあったウィンドウのタブとして開き、そのウィンドウを前面に出す
    #[test]
    fn external_open_goes_to_last_focused_window_as_a_tab() {
        let t = Tmp::new();
        let (mut core, sys, ctx, w1, w2) = two_windows_with_files(&t);
        assert!(core.sh.open_in_tab, "既定は入");
        core.sh.last_focused = Some(w2);
        let c = t.file("c.txt", b"ccc");
        let out = send_external(&mut core, &ctx, vec![c.clone()]);
        assert_eq!(core.windows.len(), 2, "新しいウィンドウは作らない");
        assert!(core.sh.loads.iter().all(|l| l.window == w2) && !core.sh.loads.is_empty());
        settle_core_loads(&mut core, &ctx, &[w1, w2]);
        assert_eq!(tabs_of(&core, w1).len(), 1);
        assert_eq!(tabs_of(&core, w2).len(), 2, "ウィンドウ 2 のタブとして開く");
        assert!(focused_by(&out, w2) && !focused_by(&out, w1));
        assert_eq!(sys.0.lock().unwrap().restores, vec![22], "最小化なら戻してから前面へ");
        // 開いているファイルを頼まれたら、そのウィンドウを選択して前面に出す (タブは増えない)
        core.sh.last_focused = Some(w2);
        let a = t.file("a.txt", b"aaa");
        let out = send_external(&mut core, &ctx, vec![a]);
        settle_core_loads(&mut core, &ctx, &[w1, w2]);
        assert_eq!(tabs_of(&core, w1).len(), 1);
        assert_eq!(tabs_of(&core, w2).len(), 2);
        assert!(focused_by(&out, w1), "a.txt を持つウィンドウ 1 が前面に出る");
    }

    /// フォーカスしたウィンドウは `last_focused` に記録される (予備は記録しない)
    #[test]
    fn focused_window_is_recorded_as_last_focused() {
        let (mut core, _, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let sp = core.add_empty_window(None);
        core.window_mut(sp).unwrap().ui.spare = true;
        let shared = Mutex::new(core);
        frame_of(&ctx, &shared, w1, true);
        assert_eq!(shared.lock().unwrap().sh.last_focused, Some(w1));
        frame_of(&ctx, &shared, w2, false);
        assert_eq!(shared.lock().unwrap().sh.last_focused, Some(w1), "フォーカスが無いフレームでは変えない");
        frame_of(&ctx, &shared, w2, true);
        assert_eq!(shared.lock().unwrap().sh.last_focused, Some(w2));
        frame_of(&ctx, &shared, sp, true);
        assert_eq!(shared.lock().unwrap().sh.last_focused, Some(w2), "予備は記録しない");
    }

    /// 最後にフォーカスのあったウィンドウが閉じていたら、ほかの本物のウィンドウで開く
    #[test]
    fn external_open_falls_back_to_another_live_window() {
        let t = Tmp::new();
        let (mut core, _, ctx, w1, w2) = two_windows_with_files(&t);
        core.sh.last_focused = Some(w2);
        core.window_mut(w2).unwrap().ui.closing = true;
        let out = send_external(&mut core, &ctx, vec![t.file("c.txt", b"ccc")]);
        assert!(core.sh.loads.iter().all(|l| l.window == w1) && !core.sh.loads.is_empty());
        assert!(focused_by(&out, w1));
        settle_core_loads(&mut core, &ctx, &[w1]);
        assert_eq!(tabs_of(&core, w1).len(), 2);
        // 記録が無くても (まだ誰にもフォーカスが無い)、本物のウィンドウを選ぶ
        core.sh.last_focused = None;
        send_external(&mut core, &ctx, vec![t.file("d.txt", b"ddd")]);
        settle_core_loads(&mut core, &ctx, &[w1]);
        assert_eq!(tabs_of(&core, w1).len(), 3);
    }

    /// 予備は行き先にしない。本物のウィンドウが 1 つも無ければ、新しいウィンドウで開く
    #[test]
    fn external_open_ignores_spare_and_creates_a_window_when_none() {
        let t = Tmp::new();
        let (mut core, _, ctx) = core_with_sys();
        let sp = core.add_empty_window(None);
        core.window_mut(sp).unwrap().ui.spare = true;
        core.sh.last_focused = Some(sp);
        core.handle_external_open(&ctx, vec![t.file("a.txt", b"aaa")]);
        assert_eq!(core.windows.len(), 2);
        let nw = core.windows.last().unwrap().ui.id;
        assert!(!win(&core, nw).ui.spare);
        assert!(core.sh.loads.iter().all(|l| l.window == nw) && !core.sh.loads.is_empty());
        assert!(win(&core, sp).tabs.is_empty(), "予備には入れない");
    }

    /// 設定が切なら、新しいウィンドウを作ってそこで開く (既存のウィンドウは触らない)
    #[test]
    fn external_open_with_setting_off_creates_a_new_window() {
        let t = Tmp::new();
        let (mut core, _, ctx, w1, w2) = two_windows_with_files(&t);
        core.sh.open_in_tab = false;
        core.sh.last_focused = Some(w2);
        let out = send_external(&mut core, &ctx, vec![t.file("c.txt", b"ccc")]);
        assert_eq!(core.windows.len(), 3);
        let nw = core.windows.last().unwrap().ui.id;
        assert!(core.sh.loads.iter().all(|l| l.window == nw) && !core.sh.loads.is_empty());
        assert!(!focused_by(&out, w1) && !focused_by(&out, w2));
        settle_core_loads(&mut core, &ctx, &[nw]);
        assert_eq!(tabs_of(&core, w1).len(), 1);
        assert_eq!(tabs_of(&core, w2).len(), 1);
        assert_eq!(tabs_of(&core, nw).len(), 1, "空のタブは読み込んだ文書に置き換わる");
        // 開いているファイルだけを頼まれたら、空のウィンドウは増やさず、そのウィンドウを前面に出す
        let out = send_external(&mut core, &ctx, vec![t.file("a.txt", b"aaa")]);
        assert_eq!(core.windows.len(), 3);
        assert!(focused_by(&out, w1));
        // 空の一覧なら、空のウィンドウを 1 つ開く
        send_external(&mut core, &ctx, vec![]);
        assert_eq!(core.windows.len(), 4);
        assert_eq!(tabs_of(&core, core.windows.last().unwrap().ui.id).len(), 1);
    }

    /// 空の一覧 (引数なしの起動) は、設定が入なら今のウィンドウに空のタブを足して前面に出す
    #[test]
    fn external_open_with_empty_list_adds_an_untitled_tab() {
        let t = Tmp::new();
        let (mut core, _, ctx, w1, w2) = two_windows_with_files(&t);
        core.sh.last_focused = Some(w1);
        let out = send_external(&mut core, &ctx, vec![]);
        assert_eq!(core.windows.len(), 2);
        assert_eq!(tabs_of(&core, w1).len(), 2);
        assert_eq!(tabs_of(&core, w2).len(), 1);
        let d = &core.docs[win(&core, w1).tabs.last().unwrap()];
        assert!(d.path.is_none() && d.text.is_empty(), "名前の無い空のタブ");
        assert_eq!(win(&core, w1).ui.active, 1, "新しいタブが選ばれる");
        assert!(focused_by(&out, w1));
    }

    /// 「すべて終了」の確認の途中に届いた依頼は、引き受けず、すぐ断る (依頼元が自分で開く)。
    /// 引き受けて待たせると、そのままプロセスが終わって、ファイルが開かれないため
    #[test]
    fn external_open_is_declined_while_exit_all_is_in_progress() {
        let t = Tmp::new();
        let (mut core, _, ctx, w1, w2) = two_windows_with_files(&t);
        dirty_edit(&mut core, w1);
        core.with_window(w1, |c| c.run(&ctx, Action::Exit));
        core.pump(&ctx);
        assert!(core.sh.exit.is_some());
        core.sh.last_focused = Some(w2);
        let (out, ack) = send_external_acked(&mut core, &ctx, vec![t.file("c.txt", b"ccc")]);
        assert_eq!(ack.try_recv(), Ok(false), "断る");
        assert!(core.sh.ext_queue.is_empty(), "待たせない");
        assert!(core.sh.loads.is_empty() && core.windows.len() == 2);
        assert!(!focused_by(&out, w2));
        // 確認が取り消された後に届いたものは、引き受けて処理する
        core.sh.exit = None;
        for w in &mut core.windows {
            w.ui.in_exit_all = false;
            w.ui.modals.clear();
        }
        let (out, ack) = send_external_acked(&mut core, &ctx, vec![t.file("d.txt", b"ddd")]);
        assert_eq!(ack.try_recv(), Ok(true));
        assert!(core.sh.loads.iter().all(|l| l.window == w2) && !core.sh.loads.is_empty());
        assert!(focused_by(&out, w2));
    }

    /// ウィンドウを閉じ終える途中 (ホストを閉じると決めた後) に届いた依頼も断る
    #[test]
    fn external_open_is_declined_while_the_app_is_closing() {
        let t = Tmp::new();
        let (mut core, _, ctx, _w1, _w2) = two_windows_with_files(&t);
        core.sh.root_close_sent = true;
        let (_, ack) = send_external_acked(&mut core, &ctx, vec![t.file("c.txt", b"ccc")]);
        assert_eq!(ack.try_recv(), Ok(false));
        assert!(core.sh.ext_queue.is_empty() && core.sh.loads.is_empty());
    }

    /// 「すべて終了」の依頼がまだ処理されていない (ROOT の閉じる要求と同じフレームに届いた) ときも断る
    /// (引き受けても、読み込みを取り込む前に全ウィンドウが閉じて、ファイルが開かれない)
    #[test]
    fn external_open_is_declined_when_exit_all_is_pending_in_the_same_frame() {
        let t = Tmp::new();
        let (mut core, _, ctx, _w1, _w2) = two_windows_with_files(&t);
        core.sh.requests.push(Request::ExitAll);
        let (_, ack) = send_external_acked(&mut core, &ctx, vec![t.file("c.txt", b"ccc")]);
        assert_eq!(ack.try_recv(), Ok(false), "断る");
        assert!(core.sh.ext_queue.is_empty() && core.sh.loads.is_empty());
    }

    /// 依頼元が諦めた (返事を受け取る側が無い) 依頼は、処理しない (依頼元が自分で開くので、二重に開かない)
    #[test]
    fn external_open_whose_sender_gave_up_is_not_handled() {
        let t = Tmp::new();
        let (mut core, _, ctx, _w1, w2) = two_windows_with_files(&t);
        core.sh.last_focused = Some(w2);
        let (_, ack) = {
            let (tx, rx) = mpsc::channel();
            let (rtx, rrx) = mpsc::channel();
            tx.send(ExtOpen { paths: vec![t.file("c.txt", b"ccc")], reply: rtx }).unwrap();
            drop(rrx);
            core.sh.ext_rx = Some(rx);
            (host_run_declared(&mut core, &ctx), ())
        };
        let _ = ack;
        assert!(core.sh.ext_queue.is_empty() && core.sh.loads.is_empty());
    }

    /// ドラッグ中は引き受けを待たせ、終われば引き受ける。待たせすぎたら断る
    #[test]
    fn external_open_during_drag_waits_then_is_declined_after_the_limit() {
        let t = Tmp::new();
        let (mut core, _, ctx, _w1, _w2) = two_windows_with_files(&t);
        core.sh.drag = Some(tabdrag::DragSession {
            doc: 1,
            phase: tabdrag::Phase::Carrying { win: 99 },
            grab: egui::vec2(0.0, 0.0),
            native_attempts: 0,
            last_attempt: 0.0,
            native_seen: false,
            origin: None,
            tab_grab: 0.0,
            group: Vec::new(),
        });
        let (_, ack) = send_external_acked(&mut core, &ctx, vec![t.file("c.txt", b"ccc")]);
        assert!(ack.try_recv().is_err(), "まだ返事をしない");
        assert_eq!(core.sh.ext_queue.len(), 1);
        // 期限を過ぎたら断る
        core.sh.ext_queue[0].0 = std::time::Instant::now() - EXT_DRAG_WAIT - std::time::Duration::from_millis(10);
        host_run_declared(&mut core, &ctx);
        assert_eq!(ack.try_recv(), Ok(false));
        assert!(core.sh.ext_queue.is_empty());
    }

    /// 閉じるウィンドウは、× で閉じると決まった時点ですぐ OS のウィンドウを隠す
    #[test]
    fn closing_via_x_hides_the_os_window_at_once() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        core.window_mut(w1).unwrap().ui.hwnd = 5;
        core.window_mut(w2).unwrap().ui.hwnd = 6;
        let mut clock = 0.0;
        for _ in 0..2 {
            window_frame(&ctx, &mut core, w1, &mut clock, false);
            window_frame(&ctx, &mut core, w2, &mut clock, false);
        }
        assert!(sys.0.lock().unwrap().closing_hides.is_empty());
        window_frame(&ctx, &mut core, w1, &mut clock, true);
        assert!(win(&core, w1).ui.closing);
        assert_eq!(sys.0.lock().unwrap().closing_hides, vec![5], "ウィンドウ 2 は隠さない");
        // 取り除くときに、重ねて隠さない
        core.reap_closed(&ctx);
        assert_eq!(sys.0.lock().unwrap().closing_hides, vec![5]);
        // 未保存の確認が出ている間は、まだ閉じない・隠さない
        core.with_window(w2, |c| {
            c.docs[0].text.push('x');
            c.docs[0].edited();
            c.docs[0].update_dirty();
        });
        window_frame(&ctx, &mut core, w2, &mut clock, true);
        assert!(!win(&core, w2).ui.closing);
        assert_eq!(sys.0.lock().unwrap().closing_hides, vec![5]);
    }

    /// 取り除かれるウィンドウは、まだ隠していなければ隠す。予備 (隠れている) は触らない
    #[test]
    fn reaping_hides_closing_windows_but_not_spares() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        let sp = core.add_empty_window(None);
        core.window_mut(w1).unwrap().ui.hwnd = 5;
        core.window_mut(w2).unwrap().ui.hwnd = 6;
        {
            let s = core.window_mut(sp).unwrap();
            s.ui.hwnd = 9;
            s.ui.spare = true;
        }
        for w in [w1, sp] {
            core.window_mut(w).unwrap().ui.closing = true;
        }
        core.reap_closed(&ctx);
        assert_eq!(sys.0.lock().unwrap().closing_hides, vec![5]);
        assert_eq!(core.windows.len(), 1);
    }

    /// 「すべて終了」で閉じることになったウィンドウは、そのホストの更新のうちに隠す
    #[test]
    fn exit_all_hides_every_window_in_the_same_host_frame() {
        let (mut core, sys, ctx) = core_with_sys();
        let w1 = core.add_window();
        let w2 = core.add_window();
        core.window_mut(w1).unwrap().ui.hwnd = 5;
        core.window_mut(w2).unwrap().ui.hwnd = 6;
        core.sh.requests.push(Request::ExitAll);
        host_run(&ctx, &mut core, false);
        assert!(core.windows.iter().all(|w| w.ui.closing), "未保存が無いので、すべて閉じる");
        let mut hid = sys.0.lock().unwrap().closing_hides.clone();
        hid.sort();
        assert_eq!(hid, vec![5, 6]);
        // 次のホストの更新で取り除くときに、重ねて隠さない
        host_run(&ctx, &mut core, false);
        assert_eq!(sys.0.lock().unwrap().closing_hides.len(), 2);
    }

    /// 閉じる途中のウィンドウが描かれても、何も描かず黒くならない (ふだんの背景で塗る)
    #[test]
    fn closing_window_paints_the_normal_background() {
        let (mut core, _, ctx) = core_with_sys();
        let w1 = core.add_window();
        core.window_mut(w1).unwrap().ui.closing = true;
        let shared = Mutex::new(core);
        let vid = window_viewport_id(w1);
        let mut raw = egui::RawInput {
            viewport_id: vid,
            time: Some(1.0),
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
            ..Default::default()
        };
        raw.viewports.clear();
        raw.viewports.insert(vid, egui::ViewportInfo::default());
        let out = ctx.run(raw, |ctx| editor_window_frame(&shared, w1, ctx));
        assert!(!out.shapes.is_empty(), "背景の塗りがある");
    }

    // ---- 保存していない編集の自動退避と復元 ----

    /// 自動退避を (書き込みをその場で行う形で) 始めた `TestApp`。時刻は 0 に固定する
    fn rec_app(t: &Tmp) -> TestApp {
        let mut app = app();
        app.core.sh.fake_clock = Some(0.0);
        app.core.sh.recovery = Some(recovery::Session::create_sync(&t.0.join("recovery")).unwrap());
        app
    }

    fn rec_dir(app: &TestApp) -> PathBuf {
        app.core.sh.recovery.as_ref().unwrap().dir().to_path_buf()
    }

    /// 時刻を `at` 秒にして、ホストの更新と同じく退避を進める
    fn rec_tick(app: &mut TestApp, at: f64) {
        app.core.sh.fake_clock = Some(at);
        app.core.recovery_tick();
    }

    /// 自分の退避のフォルダにある文書の (id, 本文)
    fn rec_files(app: &TestApp) -> Vec<(u64, String)> {
        let mut v: Vec<(u64, String)> = std::fs::read_dir(rec_dir(app))
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "rsr"))
            .map(|e| {
                let r = recovery::decode(&std::fs::read(e.path()).unwrap()).unwrap();
                (r.doc_id, r.text)
            })
            .collect();
        v.sort();
        v
    }

    #[test]
    fn recovery_writes_only_after_typing_stops() {
        let t = Tmp::new();
        let mut app = rec_app(&t);
        let id = app[0].id;
        rec_tick(&mut app, 0.0);
        assert!(rec_files(&app).is_empty(), "変更の無い文書は書かない");
        edit(&mut app, 0, |s| s.push_str("abc"));
        rec_tick(&mut app, 0.5);
        rec_tick(&mut app, 2.4);
        assert!(rec_files(&app).is_empty(), "最後の変更から 2 秒たつまで書かない");
        rec_tick(&mut app, 2.5);
        assert_eq!(rec_files(&app), vec![(id, "abc".into())]);
        // 打ち直した: また 2 秒待ってから書き直す
        edit(&mut app, 0, |s| s.push_str("d"));
        rec_tick(&mut app, 3.0);
        rec_tick(&mut app, 4.9);
        assert_eq!(rec_files(&app), vec![(id, "abc".into())]);
        rec_tick(&mut app, 5.0);
        assert_eq!(rec_files(&app), vec![(id, "abcd".into())]);
        // 並びも書く
        let layout = std::fs::read_to_string(rec_dir(&app).join("layout")).unwrap();
        assert_eq!(layout.trim(), id.to_string());
    }

    #[test]
    fn recovery_writes_during_nonstop_typing_after_max_delay() {
        let t = Tmp::new();
        let mut app = rec_app(&t);
        let mut now = 0.0;
        while now < recovery::MAX_DELAY_SECS - 1.0 {
            edit(&mut app, 0, |s| s.push('x'));
            rec_tick(&mut app, now);
            now += 0.5;
        }
        assert!(rec_files(&app).is_empty());
        while now <= recovery::MAX_DELAY_SECS + 1.0 {
            edit(&mut app, 0, |s| s.push('x'));
            rec_tick(&mut app, now);
            now += 0.5;
        }
        assert_eq!(rec_files(&app).len(), 1, "打ち続けても、一定の時間を超えたら書く");
    }

    #[test]
    fn recovery_cleans_up_on_save_undo_and_close() {
        let t = Tmp::new();
        let p = t.file("a.txt", b"hello");
        let mut app = rec_app(&t);
        open(&mut app, &p);
        app.new_doc();
        app.new_doc();
        edit(&mut app, 0, |s| s.push_str(" world"));
        edit(&mut app, 1, |s| s.push_str("one"));
        edit(&mut app, 2, |s| s.push_str("two"));
        rec_tick(&mut app, 7.0);
        rec_tick(&mut app, 10.0);
        assert_eq!(rec_files(&app).len(), 3);
        // 保存した文書の退避分は消える
        let ctx = app.core.sh.ctx.clone();
        assert!(app.write_doc(&ctx, 0, p.clone(), Then::None, Confirmed::default()));
        rec_tick(&mut app, 11.0);
        assert_eq!(rec_files(&app).len(), 2);
        // 元の内容に戻した (変更なし) 文書の退避分は消える
        edit(&mut app, 1, |s| s.clear());
        assert!(!app[1].dirty);
        rec_tick(&mut app, 12.0);
        assert_eq!(rec_files(&app).len(), 1);
        // 「保存せずに閉じる」で閉じた文書の退避分は消える
        let id2 = app[2].id;
        app.run(&ctx, Action::DiscardAndClose(id2));
        rec_tick(&mut app, 13.0);
        assert!(rec_files(&app).is_empty());
        assert!(app.core.sh.rec_docs.get(&id2).is_none());
    }

    #[test]
    fn recovery_removes_file_when_tab_is_closed() {
        let t = Tmp::new();
        let mut app = rec_app(&t);
        app.new_doc();
        edit(&mut app, 1, |s| s.push_str("bye"));
        rec_tick(&mut app, 1.0);
        rec_tick(&mut app, 5.0);
        assert_eq!(rec_files(&app).len(), 1);
        app.close_now(1);
        rec_tick(&mut app, 6.0);
        assert!(rec_files(&app).is_empty());
    }

    #[test]
    fn recovery_skips_decrypted_documents() {
        let t = Tmp::new();
        let mut app = rec_app(&t);
        app[0].decrypted = true;
        edit(&mut app, 0, |s| s.push_str("secret"));
        rec_tick(&mut app, 1.0);
        rec_tick(&mut app, 10.0);
        assert!(rec_files(&app).is_empty(), "復号して開いた文書は、平文をディスクに残さない");
    }

    #[test]
    fn recovery_skips_large_documents() {
        let t = Tmp::new();
        let mut app = rec_app(&t);
        edit(&mut app, 0, |s| s.push_str("small"));
        rec_tick(&mut app, 1.0);
        rec_tick(&mut app, 5.0);
        assert_eq!(rec_files(&app).len(), 1);
        // 大きくなったら、退避分を消して、もう書かない
        edit(&mut app, 0, |s| s.push_str(&"x".repeat(recovery::MAX_BYTES)));
        rec_tick(&mut app, 10.0);
        assert!(rec_files(&app).is_empty());
        rec_tick(&mut app, 20.0);
        assert!(rec_files(&app).is_empty());
    }

    #[test]
    fn recovery_folder_is_removed_on_normal_exit() {
        let t = Tmp::new();
        let mut app = rec_app(&t);
        edit(&mut app, 0, |s| s.push_str("x"));
        rec_tick(&mut app, 1.0);
        rec_tick(&mut app, 5.0);
        let dir = rec_dir(&app);
        assert_eq!(rec_files(&app).len(), 1);
        // 「保存せずに終了」でウィンドウが無くなった
        let ctx = app.core.sh.ctx.clone();
        app.run(&ctx, Action::ExitNow);
        app.core.reap_closed(&ctx);
        assert!(app.core.windows.is_empty());
        app.core.end_recovery();
        assert!(!dir.exists());
        assert!(app.core.sh.recovery.is_none());
    }

    #[test]
    fn recovery_folder_is_kept_if_unsaved_documents_remain_at_end() {
        let t = Tmp::new();
        let mut app = rec_app(&t);
        edit(&mut app, 0, |s| s.push_str("x"));
        rec_tick(&mut app, 1.0);
        rec_tick(&mut app, 5.0);
        let dir = rec_dir(&app);
        app.core.end_recovery();
        assert!(dir.join(format!("doc-{}.rsr", app[0].id)).exists());
    }

    /// 終わったプロセスの退避分を作る (グループごとの文書の本文)。並びは `groups` のとおり
    fn dead_session(root: &Path, groups: &[&[&str]], path: Option<&Path>) -> PathBuf {
        let s = recovery::Session::create_sync(root).unwrap();
        let mut id = 100;
        let mut layout = Vec::new();
        for g in groups {
            let mut ids = Vec::new();
            for text in g.iter() {
                id += 1;
                s.write_doc(recovery::Record {
                    doc_id: id,
                    title: format!("無題 {id}"),
                    path: path.map(Path::to_path_buf),
                    untitled_no: id as usize,
                    enc: Enc::Utf16Le,
                    eol: Eol::Lf,
                    lossy_load: false,
                    mixed_eol: false,
                    // 読み込んだ文書と同じく、内容の要約つきの指紋
                    fingerprint: path.and_then(fileio::fingerprint_digested),
                    plain_digest: None,
                    disk_unverified: false,
                    restored_from: None,
                    cursor: 0,
                    saved_at: recovery::now_secs(),
                    text: (*text).into(),
                }, 0);
                ids.push(id);
            }
            layout.push(ids);
        }
        s.write_layout(layout);
        let dir = s.dir().to_path_buf();
        s.finish(false);
        dir
    }

    /// 起動時と同じく、終わったプロセスの退避分を握って、復元の一覧を出す
    fn offer(app: &mut TestApp, root: &Path) {
        let own = rec_dir(app);
        let claimed = recovery::claim_orphans(root, &own);
        assert!(!claimed.is_empty());
        app.core.sh.recovery_offer = Some(RecoveryOffer {
            sessions: claimed,
            confirm_discard_all: false,
        });
        app.push_modal(Modal::Recovery);
    }

    fn offer_files(app: &TestApp) -> Vec<PathBuf> {
        app.core
            .sh
            .recovery_offer
            .as_ref()
            .map(|o| o.entries().map(|f| f.file.clone()).collect())
            .unwrap_or_default()
    }

    #[test]
    fn recover_one_document_opens_dirty_tab_and_moves_backup() {
        let t = Tmp::new();
        let root = t.0.join("recovery");
        let p = t.file("orig.txt", b"on disk");
        let dead = dead_session(&root, &[&["restored text", "second"]], Some(&p));
        let mut app = rec_app(&t);
        offer(&mut app, &root);
        let ctx = app.core.sh.ctx.clone();
        // 一覧の画面を描いても落ちない
        let mut tm = 0.0;
        frame(&ctx, &mut app, &mut tm, vec![], false);
        let files = offer_files(&app);
        assert_eq!(files.len(), 2);
        app.run(&ctx, Action::RecoverDoc(files[0].clone()));
        // 空のタブと置き換えて、変更ありのタブとして開く
        assert_eq!(app.n_tabs(), 1);
        assert_eq!(app[0].text, "restored text");
        assert_eq!(app[0].path.as_deref(), Some(p.as_path()));
        assert_eq!(app[0].enc, Enc::Utf16Le);
        assert_eq!(app[0].eol, Eol::Lf);
        assert!(app[0].dirty && app[0].has_unsaved());
        app[0].update_dirty();
        assert!(app[0].dirty, "保存するまで変更ありのまま");
        // 元のファイルは書き換えない
        assert_eq!(std::fs::read(&p).unwrap(), b"on disk");
        // 退避分は自分のフォルダへ移る
        assert!(!files[0].exists());
        assert_eq!(rec_files(&app), vec![(app[0].id, "restored text".into())]);
        assert!(matches!(app.modal(), Some(Modal::Recovery)), "残りがあるので一覧は出たまま");
        // 残りを破棄すると、一覧が閉じ、終わったプロセスのフォルダも消える
        app.run(&ctx, Action::DiscardRecovered(files[1].clone()));
        assert!(app.modal().is_none());
        assert!(app.core.sh.recovery_offer.is_none());
        assert!(!dead.exists());
        // 復元した文書は、そのまま退避の対象 (書き直さない)
        rec_tick(&mut app, 10.0);
        assert_eq!(rec_files(&app).len(), 1);
    }

    #[test]
    fn restored_document_saves_over_unchanged_original() {
        let t = Tmp::new();
        let root = t.0.join("recovery");
        let p = t.file("orig.txt", b"old");
        dead_session(&root, &[&["new"]], Some(&p));
        let mut app = rec_app(&t);
        offer(&mut app, &root);
        let ctx = app.core.sh.ctx.clone();
        app.run(&ctx, Action::RecoverAll);
        app[0].enc = Enc::Utf8;
        assert!(app.write_doc(&ctx, 0, p.clone(), Then::None, Confirmed::default()));
        assert!(app.modal().is_none(), "確認も通知も出ない");
        // 元のファイルの控え (退避) も作らない
        assert_eq!(std::fs::read_dir(&t.0).unwrap().flatten().filter(|e| e.path().is_file()).count(), 1);
        assert_eq!(std::fs::read(&p).unwrap(), b"new");
        assert!(!app[0].dirty);
        rec_tick(&mut app, 10.0);
        assert!(rec_files(&app).is_empty(), "保存したら退避分は消える");
    }

    #[test]
    fn restored_document_warns_when_original_changed_later() {
        let t = Tmp::new();
        let root = t.0.join("recovery");
        let p = t.file("orig.txt", b"old");
        dead_session(&root, &[&["mine"]], Some(&p));
        // 退避の後に、ほかで書き換えられた
        std::fs::write(&p, b"someone else's edit").unwrap();
        let mut app = rec_app(&t);
        offer(&mut app, &root);
        let disk = app.core.sh.recovery_offer.as_ref().unwrap().entries().next().unwrap().disk;
        assert_eq!(disk, recovery::DiskState::Changed, "一覧で知らせる");
        let ctx = app.core.sh.ctx.clone();
        app.run(&ctx, Action::RecoverAll);
        app[0].enc = Enc::Utf8;
        app.write_doc(&ctx, 0, p.clone(), Then::None, Confirmed::default());
        assert!(matches!(app.modal(), Some(Modal::Conflict { .. })), "保存のときも確認する");
        assert_eq!(std::fs::read(&p).unwrap(), b"someone else's edit");
    }

    #[test]
    fn recover_all_keeps_window_groups() {
        let t = Tmp::new();
        let root = t.0.join("recovery");
        let dead = dead_session(&root, &[&["a1", "a2"], &["b1"]], None);
        let mut app = rec_app(&t);
        app.core.sh.untitled_counter = 5;
        offer(&mut app, &root);
        let ctx = app.core.sh.ctx.clone();
        app.run(&ctx, Action::RecoverAll);
        let texts: Vec<&str> = app.tabs_iter().map(|d| d.text.as_str()).collect();
        assert_eq!(texts, vec!["a1", "a2"]);
        assert_eq!(app.active, 0);
        // 無題の番号は、今のプロセスの番号で振り直す
        assert!(app.tabs_iter().all(|d| d.untitled_no > 5));
        assert!(app.modal().is_none());
        assert!(!dead.exists());
        // 2 つ目のグループは新しいウィンドウへ
        assert_eq!(app.core.sh.restore_groups.len(), 1);
        assert!(app.core.sh.requests.contains(&Request::OpenRestored { from: app.wid }));
        let before = app.core.windows.len();
        app.core.pump(&ctx);
        assert_eq!(app.core.windows.len(), before + 1);
        let nw = app.core.windows.last().unwrap();
        let texts: Vec<String> = nw.tabs.iter().map(|id| app.core.docs[id].text.clone()).collect();
        assert_eq!(texts, vec!["b1".to_string()]);
        assert!(app.core.sh.restore_groups.is_empty());
        assert_eq!(rec_files(&app).len(), 3);
    }

    #[test]
    fn discard_all_needs_confirmation() {
        let t = Tmp::new();
        let root = t.0.join("recovery");
        let dead = dead_session(&root, &[&["x", "y"]], None);
        let mut app = rec_app(&t);
        offer(&mut app, &root);
        let ctx = app.core.sh.ctx.clone();
        app.run(&ctx, Action::DiscardAllRecovered(false));
        assert_eq!(offer_files(&app).len(), 2, "まだ消さない");
        app.run(&ctx, Action::CancelDiscardAll);
        assert!(!app.core.sh.recovery_offer.as_ref().unwrap().confirm_discard_all);
        app.run(&ctx, Action::DiscardAllRecovered(false));
        let mut tm = 0.0;
        frame(&ctx, &mut app, &mut tm, vec![], false);
        app.run(&ctx, Action::DiscardAllRecovered(true));
        assert!(app.modal().is_none());
        assert!(!dead.exists());
        assert_eq!(app.n_tabs(), 1);
    }

    #[test]
    fn recover_later_keeps_files_for_next_start() {
        let t = Tmp::new();
        let root = t.0.join("recovery");
        let dead = dead_session(&root, &[&["x"]], None);
        let mut app = rec_app(&t);
        offer(&mut app, &root);
        let ctx = app.core.sh.ctx.clone();
        app.run(&ctx, Action::RecoverLater);
        assert!(app.modal().is_none());
        assert!(app.core.sh.recovery_offer.is_none());
        assert!(dead.exists());
        // 次の起動 (別のプロセス) でまた見つかる
        let other = recovery::Session::create_sync(&root).unwrap();
        assert_eq!(recovery::claim_orphans(&root, other.dir()).len(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn offer_holds_the_claim_until_answered() {
        let t = Tmp::new();
        let root = t.0.join("recovery");
        dead_session(&root, &[&["x"]], None);
        let mut app = rec_app(&t);
        offer(&mut app, &root);
        // 一覧に答えるまでは、ほかのプロセスには出ない (同じ退避分を 2 か所で復元しない)
        let other = recovery::Session::create_sync(&root).unwrap();
        assert!(recovery::claim_orphans(&root, other.dir()).is_empty());
        // 自分のフォルダ (動いている) も、ほかのプロセスには出ない
        edit(&mut app, 0, |s| s.push('z'));
        rec_tick(&mut app, 1.0);
        rec_tick(&mut app, 5.0);
        assert_eq!(rec_files(&app).len(), 1);
        assert!(recovery::claim_orphans(&root, other.dir()).is_empty());
    }

    /// 退避の書き込みに失敗しても、編集し直さなくても、時間を置いて書き直す
    #[test]
    fn recovery_retries_failed_write_without_new_edit() {
        let t = Tmp::new();
        let mut app = rec_app(&t);
        let id = app[0].id;
        edit(&mut app, 0, |s| s.push_str("keep me"));
        rec_tick(&mut app, 1.0);
        // 書く先をふさぐ
        let blocker = rec_dir(&app).join(format!("doc-{id}.rsr"));
        std::fs::create_dir(&blocker).unwrap();
        rec_tick(&mut app, 4.0);
        rec_tick(&mut app, 4.5);
        let tr = app.core.sh.rec_docs[&id].clone();
        assert_eq!(tr.written_gen, None);
        assert!(tr.retry_at.is_some(), "書けなかったので、書き直す時刻を決める");
        std::fs::remove_dir(&blocker).unwrap();
        rec_tick(&mut app, 5.0);
        assert!(rec_files(&app).is_empty(), "すぐには書き直さない");
        rec_tick(&mut app, 4.5 + RECOVERY_RETRY_SECS);
        assert_eq!(rec_files(&app), vec![(id, "keep me".into())]);
        rec_tick(&mut app, 20.0);
        assert_eq!(app.core.sh.rec_docs[&id].written_gen, Some(app[0].generation));
    }

    /// 書いている途中 (結果を待っている間) は、次の版を渡さない
    #[test]
    fn recovery_does_not_queue_while_write_is_pending() {
        let t = Tmp::new();
        let mut app = rec_app(&t);
        let id = app[0].id;
        edit(&mut app, 0, |s| s.push_str("a"));
        rec_tick(&mut app, 1.0);
        // まだ結果が届いていない書き込みがある
        app.core.sh.rec_docs.get_mut(&id).unwrap().in_flight = Some(999);
        rec_tick(&mut app, 10.0);
        assert!(rec_files(&app).is_empty());
        // 結果が届いたら (ここでは別の世代の結果を捨てる形で) 最新の版を書く
        app.core.sh.rec_docs.get_mut(&id).unwrap().in_flight = None;
        rec_tick(&mut app, 11.0);
        assert_eq!(rec_files(&app), vec![(id, "a".into())]);
    }

    /// 保存の直後に保存先を確かめられなかった文書は、復元しても、保存の前に確認する
    #[test]
    fn restored_unverified_document_asks_before_saving() {
        let t = Tmp::new();
        let root = t.0.join("recovery");
        let p = t.file("orig.txt", b"someone else wrote this");
        let s = recovery::Session::create_sync(&root).unwrap();
        s.write_doc(
            recovery::Record {
                doc_id: 1,
                title: "orig.txt".into(),
                path: Some(p.clone()),
                untitled_no: 0,
                enc: Enc::Utf8,
                eol: Eol::Lf,
                lossy_load: false,
                mixed_eol: false,
                fingerprint: None,
                plain_digest: None,
                disk_unverified: true,
                restored_from: None,
                cursor: 4,
                saved_at: recovery::now_secs(),
                text: "mine\nsecond".into(),
            },
            0,
        );
        s.finish(false);
        let mut app = rec_app(&t);
        offer(&mut app, &root);
        let ctx = app.core.sh.ctx.clone();
        app.run(&ctx, Action::RecoverAll);
        assert!(app[0].disk_unverified);
        // カーソルの位置も戻る
        assert_eq!(app[0].cursor_idx, 4);
        assert_eq!(app[0].line_col, (1, 5), "行と列も合わせる");
        assert_eq!(app.scroll_req, Some((app[0].id, 4)));
        assert_eq!(editor_sel(&ctx, editor_id(app[0].id)), Some((4, 4)));
        app.write_doc(&ctx, 0, p.clone(), Then::None, Confirmed::default());
        assert!(matches!(app.modal(), Some(Modal::Conflict { .. })));
        assert_eq!(std::fs::read(&p).unwrap(), b"someone else wrote this");
    }

    /// 起動時に別のスレッドで探した一覧が届いたら、本物のウィンドウに出す
    #[test]
    fn recovery_offer_from_scan_thread_is_shown() {
        let t = Tmp::new();
        let root = t.0.join("recovery");
        dead_session(&root, &[&["x"]], None);
        let mut app = rec_app(&t);
        let own = rec_dir(&app);
        let (tx, rx) = mpsc::channel();
        app.core.sh.offer_rx = Some(rx);
        app.core.poll_recovery_offer();
        assert!(app.modal().is_none(), "まだ届いていない");
        assert!(app.core.sh.offer_rx.is_some());
        tx.send(recovery::claim_orphans_full(&root, &own)).unwrap();
        app.core.poll_recovery_offer();
        assert!(matches!(app.modal(), Some(Modal::Recovery)));
        assert_eq!(offer_files(&app).len(), 1);
        assert!(app.core.sh.offer_rx.is_none());
        // 見つからなかったときは何も出さない
        let mut app2 = rec_app(&t);
        let (tx, rx) = mpsc::channel();
        app2.core.sh.offer_rx = Some(rx);
        tx.send((Vec::new(), Vec::new())).unwrap();
        app2.core.poll_recovery_offer();
        assert!(app2.modal().is_none());
    }

    /// 書いている途中に続けた編集も、退避していない時間に数える (書き終わったらすぐ書く)
    #[test]
    fn recovery_counts_time_spent_waiting_for_a_write() {
        let t = Tmp::new();
        let mut app = rec_app(&t);
        let id = app[0].id;
        app.core.recovery_tick();
        app.core.sh.rec_docs.get_mut(&id).unwrap().in_flight = Some(999);
        let mut now = 0.0;
        while now < recovery::MAX_DELAY_SECS + 1.0 {
            edit(&mut app, 0, |s| s.push('x'));
            rec_tick(&mut app, now);
            now += 0.5;
        }
        assert!(rec_files(&app).is_empty());
        app.core.sh.rec_docs.get_mut(&id).unwrap().in_flight = None;
        edit(&mut app, 0, |s| s.push('x'));
        rec_tick(&mut app, now);
        assert_eq!(rec_files(&app).len(), 1, "上限を過ぎているので、打っている途中でも書く");
    }

    /// 復元した文書の移しに失敗しても、書き直すときに元を消し、記録に元の名前を残す
    #[test]
    fn restore_migration_is_retried_with_origin() {
        let t = Tmp::new();
        let root = t.0.join("recovery");
        let dead = dead_session(&root, &[&["text"]], None);
        let mut app = rec_app(&t);
        offer(&mut app, &root);
        let ctx = app.core.sh.ctx.clone();
        let file = offer_files(&app)[0].clone();
        // 自分のフォルダの書く先をふさぐ (次に振られる id の名前)
        let next_id = app.core.sh.next_id + 1;
        let blocker = rec_dir(&app).join(format!("doc-{next_id}.rsr"));
        std::fs::create_dir(&blocker).unwrap();
        app.run(&ctx, Action::RecoverDoc(file.clone()));
        assert_eq!(app[0].id, next_id);
        assert!(file.exists(), "移せなかったので元は残す");
        assert!(dead.exists(), "移しが済むまで、元のフォルダは握ったまま");
        // 握っている間は、ほかのプロセスには出ない
        let other = recovery::Session::create_sync(&root).unwrap();
        assert!(recovery::claim_orphans(&root, other.dir()).is_empty());
        rec_tick(&mut app, 1.0);
        std::fs::remove_dir(&blocker).unwrap();
        rec_tick(&mut app, 1.0 + RECOVERY_RETRY_SECS);
        assert!(!file.exists(), "書き直せたら元を消す");
        let rec = recovery::decode(&std::fs::read(&blocker).unwrap()).unwrap();
        assert_eq!(rec.restored_from, Some(recovery::file_key(&file)));
        assert!(!dead.exists(), "移しが済んだので、元のフォルダを片付ける");
    }

    /// 「すべて復元」でも、移しに失敗している間は元のフォルダを握ったまま
    #[test]
    fn recover_all_holds_claim_until_migrated() {
        let t = Tmp::new();
        let root = t.0.join("recovery");
        let dead = dead_session(&root, &[&["a"]], None);
        let mut app = rec_app(&t);
        offer(&mut app, &root);
        let ctx = app.core.sh.ctx.clone();
        let file = offer_files(&app)[0].clone();
        let next_id = app.core.sh.next_id + 1;
        let blocker = rec_dir(&app).join(format!("doc-{next_id}.rsr"));
        std::fs::create_dir(&blocker).unwrap();
        app.run(&ctx, Action::RecoverAll);
        assert!(app.modal().is_none());
        assert!(file.exists());
        let other = recovery::Session::create_sync(&root).unwrap();
        assert!(recovery::claim_orphans(&root, other.dir()).is_empty(), "握ったまま");
        rec_tick(&mut app, 1.0);
        std::fs::remove_dir(&blocker).unwrap();
        rec_tick(&mut app, 1.0 + RECOVERY_RETRY_SECS);
        assert!(!file.exists());
        assert!(!dead.exists());
    }

    /// 復元した文書の移しに失敗した直後に「保存せずに閉じる」で閉じて終わっても、
    /// 次の起動で古い版を出さない
    #[test]
    fn closing_restored_doc_before_migration_retires_original() {
        let t = Tmp::new();
        let root = t.0.join("recovery");
        let dead = dead_session(&root, &[&["old"]], None);
        let mut app = rec_app(&t);
        app.new_doc();
        offer(&mut app, &root);
        let ctx = app.core.sh.ctx.clone();
        let file = offer_files(&app)[0].clone();
        let next_id = app.core.sh.next_id + 1;
        let blocker = rec_dir(&app).join(format!("doc-{next_id}.rsr"));
        std::fs::create_dir(&blocker).unwrap();
        app.run(&ctx, Action::RecoverDoc(file.clone()));
        assert!(file.exists());
        rec_tick(&mut app, 1.0);
        app.run(&ctx, Action::DiscardAndClose(next_id));
        rec_tick(&mut app, 2.0);
        assert!(!file.exists(), "利用者が捨てたので、元も片付ける");
        std::fs::remove_dir(&blocker).unwrap();
        app.core.end_recovery();
        let other = recovery::Session::create_sync(&root).unwrap();
        assert!(recovery::claim_orphans(&root, other.dir()).is_empty());
        assert!(!dead.exists());
    }

    /// 復元した文書の移しに失敗したまま、最後のウィンドウを「保存せずに終了」で閉じても
    /// (その後に退避の見回りが来なくても)、元を片付ける
    #[test]
    fn exiting_last_window_before_migration_retires_original() {
        let t = Tmp::new();
        let root = t.0.join("recovery");
        let dead = dead_session(&root, &[&["old"]], None);
        let mut app = rec_app(&t);
        offer(&mut app, &root);
        let ctx = app.core.sh.ctx.clone();
        let file = offer_files(&app)[0].clone();
        let next_id = app.core.sh.next_id + 1;
        let blocker = rec_dir(&app).join(format!("doc-{next_id}.rsr"));
        std::fs::create_dir(&blocker).unwrap();
        app.run(&ctx, Action::RecoverDoc(file.clone()));
        rec_tick(&mut app, 1.0);
        assert!(file.exists());
        std::fs::remove_dir(&blocker).unwrap();
        app.run(&ctx, Action::ExitNow);
        app.core.reap_closed(&ctx);
        assert!(app.core.windows.is_empty());
        app.core.end_recovery();
        assert!(!file.exists());
        let other = recovery::Session::create_sync(&root).unwrap();
        assert!(recovery::claim_orphans(&root, other.dir()).is_empty());
        assert!(!dead.exists());
    }

    /// 復元した文書を保存したときも、まだ移せていない元を片付ける
    #[test]
    fn saving_restored_doc_before_migration_retires_original() {
        let t = Tmp::new();
        let root = t.0.join("recovery");
        let p = t.file("orig.txt", b"old");
        dead_session(&root, &[&["new"]], Some(&p));
        let mut app = rec_app(&t);
        offer(&mut app, &root);
        let ctx = app.core.sh.ctx.clone();
        let file = offer_files(&app)[0].clone();
        let next_id = app.core.sh.next_id + 1;
        std::fs::create_dir(rec_dir(&app).join(format!("doc-{next_id}.rsr"))).unwrap();
        app.run(&ctx, Action::RecoverDoc(file.clone()));
        rec_tick(&mut app, 1.0);
        app[0].enc = Enc::Utf8;
        assert!(app.write_doc(&ctx, 0, p.clone(), Then::None, Confirmed::default()));
        rec_tick(&mut app, 2.0);
        assert!(!file.exists());
    }
}

/// 折り返しの 2 行目以降をインデントの幅だけ右へずらす処理 (`hang_wrapped_lines`) の検査
#[cfg(test)]
mod hang_tests {
    use super::*;
    use egui::epaint::text::{Fonts, Galley};

    fn fonts() -> Fonts {
        Fonts::new(1.0, 4096, egui::FontDefinitions::default())
    }

    fn job(text: &str, wrap: f32) -> egui::text::LayoutJob {
        egui::text::LayoutJob::simple(
            text.to_owned(),
            egui::FontId::monospace(14.0),
            egui::Color32::WHITE,
            wrap,
        )
    }

    /// 大きな文書での 1 回の組み直しの時間 (手で測る: `cargo test --release hang_timing -- --ignored --nocapture`)
    #[test]
    #[ignore]
    fn hang_timing() {
        let f = fonts();
        for kb in [32usize, 64, 128, 256] {
            let mut text = String::new();
            let mut n = 0;
            while text.len() < kb * 1024 - 200 {
                text.push_str(&format!("- 項目 {n} の本文はここに書く。長い行は折り返して、2 行目以降は本文の位置にそろえる。\n"));
                n += 1;
            }
            let _ = hang_wrapped_lines(&f, job(&text, 400.0), true);
            let t = std::time::Instant::now();
            for _ in 0..5 {
                let _ = hang_wrapped_lines(&f, job(&text, 400.0), true);
            }
            let hang = t.elapsed().as_secs_f64() * 1000.0 / 5.0;
            let t = std::time::Instant::now();
            for _ in 0..5 {
                let _ = f.layout_job(job(&text, 400.0));
            }
            let plain = t.elapsed().as_secs_f64() * 1000.0 / 5.0;
            println!("{kb} KB: ずらす {hang:.2} ms / 普通 {plain:.2} ms");
        }
    }

    /// どの galley でも成り立つ条件: 文字が全て 1 回ずつ並ぶ・改行の印が本文と合う・行が縦に隙間なく並ぶ・
    /// どの文字の位置からも同じ文字の位置に戻れる・メッシュの範囲が正しい
    fn check(g: &Galley, text: &str) {
        let mut rebuilt = String::new();
        for r in &g.rows {
            rebuilt.extend(r.glyphs.iter().map(|g| g.chr));
            if r.ends_with_newline {
                rebuilt.push('\n');
            }
        }
        assert_eq!(rebuilt, text);
        assert!(!g.rows.last().unwrap().ends_with_newline);
        assert_eq!(g.text(), text);
        let mut y = 0.0;
        for r in &g.rows {
            assert!((r.rect.min.y - y).abs() < 0.01, "行の縦位置");
            y = r.rect.max.y;
            let m = &r.visuals.mesh;
            assert!(m.indices.iter().all(|&i| (i as usize) < m.vertices.len()));
            assert!(r.visuals.glyph_vertex_range.end <= m.vertices.len());
            assert!(r.visuals.glyph_index_start <= m.indices.len());
            let quads = r.glyphs.iter().filter(|g| !g.uv_rect.is_nothing()).count();
            assert_eq!(r.visuals.glyph_vertex_range.len(), quads * 4);
        }
        assert!((g.rect.max.y - y).abs() <= 0.5);
        let n = text.chars().count();
        for c in 0..=n {
            let p = g.pos_from_ccursor(egui::text::CCursor::new(c)).center();
            let back = g.cursor_from_pos(p.to_vec2());
            assert_eq!(back.ccursor.index, c, "文字 {c} の位置から戻れない");
        }
    }

    /// 論理行 `line` (0 始まり) の表示行の一覧
    fn rows_of(g: &Galley, line: usize) -> Vec<&egui::epaint::text::Row> {
        let mut cur = 0;
        let mut out = Vec::new();
        for r in &g.rows {
            if cur == line {
                out.push(r);
            }
            if r.ends_with_newline {
                cur += 1;
            }
        }
        out
    }

    const LONG: &str = "abcd abcd abcd abcd abcd abcd abcd abcd abcd abcd";

    #[test]
    fn hang_plain_indent_follows_leading_spaces() {
        let f = fonts();
        let text = format!("    {LONG}\nxx");
        let g = hang_wrapped_lines(&f, job(&text, 200.0), false);
        check(&g, &text);
        let rows = rows_of(&g, 0);
        assert!(rows.len() >= 3);
        let indent_x = rows[0].glyphs[4].pos.x;
        assert!(indent_x > 0.0);
        for r in &rows[1..] {
            assert!((r.glyphs[0].pos.x - indent_x).abs() < 0.6, "{} {}", r.glyphs[0].pos.x, indent_x);
            assert!((r.rect.min.x - indent_x).abs() < 0.6);
            assert!(r.rect.max.x <= 200.5);
        }
        assert!(rows[0].rect.min.x.abs() < 0.01);
        // 次の行は元の位置
        assert_eq!(rows_of(&g, 1).len(), 1);
        assert!(rows_of(&g, 1)[0].glyphs[0].pos.x.abs() < 0.01);
    }

    #[test]
    fn hang_tabs_and_ideographic_spaces_count() {
        let f = fonts();
        let text = format!("\t\u{3000}{LONG}");
        let g = hang_wrapped_lines(&f, job(&text, 300.0), false);
        check(&g, &text);
        let rows = rows_of(&g, 0);
        assert!(rows.len() >= 2);
        let indent_x = rows[0].glyphs[2].pos.x;
        assert!(indent_x > 0.0);
        assert!((rows[1].glyphs[0].pos.x - indent_x).abs() < 0.6);
    }

    #[test]
    fn hang_markdown_list_and_quote_follow_text_start() {
        let f = fonts();
        for (text, at) in [(format!("- {LONG}"), 2usize), (format!("  > {LONG}"), 4), (format!("1. {LONG}"), 3), (format!("> - {LONG}"), 4)] {
            let g = hang_wrapped_lines(&f, job(&text, 200.0), true);
            check(&g, &text);
            let rows = rows_of(&g, 0);
            assert!(rows.len() >= 2, "{text}");
            let x = rows[0].glyphs[at].pos.x;
            for r in &rows[1..] {
                assert!((r.glyphs[0].pos.x - x).abs() < 0.6, "{text}");
            }
            // Markdown でない文書では、行頭の空白がなければずらさない
            if !text.starts_with(' ') {
                let g = hang_wrapped_lines(&f, job(&text, 200.0), false);
                check(&g, &text);
                for r in &rows_of(&g, 0)[1..] {
                    assert!(r.glyphs[0].pos.x.abs() < 0.01);
                }
            }
        }
    }

    #[test]
    fn hang_skipped_when_indent_over_half_of_wrap() {
        let f = fonts();
        let text = format!("{}{LONG}", " ".repeat(30));
        let j = job(&text, 200.0);
        let plain = f.layout_job(j.clone());
        let g = hang_wrapped_lines(&f, j, false);
        check(&g, &text);
        assert_eq!(g.rows.len(), plain.rows.len());
        assert_eq!(g.rect, plain.rect);
        for (a, b) in g.rows.iter().zip(&plain.rows) {
            assert_eq!(a.rect, b.rect);
        }
    }

    #[test]
    fn hang_mixed_document_with_trailing_newline() {
        let f = fonts();
        let text = format!("title\n    {LONG}\n\n- {LONG}\n\t{LONG}\nend\n");
        for md in [false, true] {
            let g = hang_wrapped_lines(&f, job(&text, 180.0), md);
            check(&g, &text);
            let last = g.rows.last().unwrap();
            assert!(last.glyphs.is_empty() && !last.ends_with_newline);
            // 空の行は 1 行のまま
            assert_eq!(rows_of(&g, 2).len(), 1);
            assert!(rows_of(&g, 1).len() >= 2);
        }
    }

    #[test]
    fn hang_keeps_section_colors() {
        let f = fonts();
        let text = format!("    {LONG}\nzz yy");
        let red = egui::Color32::RED;
        let blue = egui::Color32::BLUE;
        let mut j = job(&text, 200.0);
        let split = 30;
        let fmt = |c| egui::TextFormat::simple(egui::FontId::monospace(14.0), c);
        j.sections = vec![
            egui::text::LayoutSection { leading_space: 0.0, byte_range: 0..split, format: fmt(red) },
            egui::text::LayoutSection { leading_space: 0.0, byte_range: split..text.len(), format: fmt(blue) },
        ];
        let g = hang_wrapped_lines(&f, j, false);
        check(&g, &text);
        // 文字ごとの色が元の位置どおり
        let bytes: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
        let mut ci = 0;
        let (mut want_red, mut want_blue) = (0, 0);
        for r in &g.rows {
            for gl in &r.glyphs {
                // 改行を数えない文字の番号 → 本文の位置
                while text.as_bytes()[bytes[ci]] == b'\n' {
                    ci += 1;
                }
                let want = if bytes[ci] < split { red } else { blue };
                assert_eq!(g.job.sections[gl.section_index as usize].format.color, want);
                if !gl.uv_rect.is_nothing() {
                    if want == red { want_red += 4 } else { want_blue += 4 }
                }
                ci += 1;
            }
        }
        let (mut got_red, mut got_blue) = (0, 0);
        for r in &g.rows {
            for v in &r.visuals.mesh.vertices {
                if v.color == red { got_red += 1 } else if v.color == blue { got_blue += 1 }
            }
        }
        assert_eq!((got_red, got_blue), (want_red, want_blue));
    }

    #[test]
    fn hang_not_applied_without_indent_or_wrap() {
        let f = fonts();
        let text = format!("{LONG}\nabc\n");
        let j = job(&text, 200.0);
        let plain = f.layout_job(j.clone());
        let g = hang_wrapped_lines(&f, j, true);
        assert_eq!(g.rows.len(), plain.rows.len());
        assert_eq!(g.rect, plain.rect);
        // 折り返しなし
        let text = format!("    {LONG}\n");
        let j = job(&text, f32::INFINITY);
        let plain = f.layout_job(j.clone());
        let g = hang_wrapped_lines(&f, j, false);
        assert_eq!(g.rows.len(), plain.rows.len());
        assert_eq!(g.rect, plain.rect);
        // 行頭の部分だけの行は何もしない
        let text = "    \n- \n".to_string();
        let g = hang_wrapped_lines(&f, job(&text, 200.0), true);
        check(&g, &text);
    }
}
