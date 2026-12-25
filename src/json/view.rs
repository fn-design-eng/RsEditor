//! JSON のツリーの表示 (今は読み取りだけ)。
//!
//! - 折りたたみの状態・選択は、ノードの識別子 (根からのキー・番号をたどったハッシュ。同じ名前のキーは
//!   何番目かも含める) で覚える。本文を直して解析し直しても保たれる
//! - 描くのは見えている行だけ (`ScrollArea::show_rows`)。子の多いノードは `CHILD_PAGE` 件ずつ出す
//! - 解析に失敗したら、誤りの場所を上に出し、前に読めたツリーを薄く残す
//! - 大きな本文 (`BG_MIN_BYTES` を超える) は別のスレッドで解析する。とても大きなファイル (`AUTO_MAX_BYTES` を超える) は
//!   自動では解析し直さず、ボタンで解析する

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;

use eframe::egui;
use egui::text::{LayoutJob, TextFormat};
use egui::{Color32, FontId};

use super::edit::{self, Field, Op, Splice};
use crate::markdown::view::{HitKey, PreviewFind, PreviewHit};
use super::parse::{self, key_units, JsonDoc, Kind, Opts, NONE};
use super::{path_string, segs_of};

/// これより大きい本文は、入力のたびには解析し直さない (「ツリーを更新」のボタンで解析する)。
/// 解析は別のスレッドで行うので画面は止まらないが、解析の間は古いツリーと新しいツリーの両方のメモリを使う
pub const AUTO_MAX_BYTES: usize = 64 * 1024 * 1024;
/// 入力が止まってから解析し直すまでの待ち (秒)
pub const DEBOUNCE_SECS: f64 = 0.2;
/// これより大きい本文は、入力のたびの解析を別のスレッドで行う (画面を止めない)
pub const BG_MIN_BYTES: usize = 512 * 1024;
/// 別のスレッドの解析が終わったかを見に来る間隔 (秒)
const POLL_SECS: f64 = 0.05;
/// ツリーが本文より古いままこの秒数を過ぎたら、薄く描く (ツリーでの書き換えの後の、大きな本文の
/// 短い解析の間は薄くしない。全体がちらつくので)
const FADE_AFTER_SECS: f64 = 0.5;
/// ツリーにする値の数の上限 (整形と同じ。超えたらツリーを作らずに理由を出す)
const MAX_TREE_NODES: usize = super::format::MAX_VALUES;
/// 子をいくつずつ出すか
pub const CHILD_PAGE: u32 = 1000;
/// 値・キーをツリーに出す長さ (文字数)。長いものは「…」で切る
const PREVIEW_CHARS: usize = 200;
/// 最初に開いておく深さ (根と、その子のオブジェクト・配列まで)
const DEFAULT_OPEN_DEPTH: u32 = 2;

/// 解析の誤り。`byte`・行・列 (1 から)・`msg` は一番前の誤り
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ErrInfo {
    pub byte: usize,
    pub line: usize,
    pub col: usize,
    pub msg: String,
    /// すべての誤りの文字位置 (前から順。ソースの赤い波線に使う。毎フレーム数え直さないよう、解析のときに求める)
    pub chs: Vec<usize>,
    /// 誤りの数 (`chs` は多いときは上限まで)
    pub total: usize,
    /// 書き方の誤りか (値が多すぎる・解析できなかった、なら `false`)
    pub syntax: bool,
}

/// 解析できた結果。`src` は解析した本文 (ツリーの文字はここから取る。本文がその後に変わっても安全)
struct Parsed {
    rev: u64,
    src: String,
    doc: JsonDoc,
    /// ノードごとの識別子 (`node_ids`)
    ids: Vec<u64>,
}

/// ノードごとの識別子。親の識別子と、親から見た段 (メンバーならキーと、同じ名前のキーの何番目か、
/// 要素なら番号) から作る。前順に並んでいるので、親は子より先に決まる
fn node_ids(doc: &JsonDoc, src: &str) -> Vec<u64> {
    let h = |parts: &dyn Fn(&mut std::collections::hash_map::DefaultHasher)| {
        let mut x = std::collections::hash_map::DefaultHasher::new();
        parts(&mut x);
        x.finish()
    };
    let mut ids = vec![0u64; doc.nodes.len()];
    if doc.nodes.is_empty() {
        return ids;
    }
    ids[0] = h(&|x| "$".hash(x));
    for (i, n) in doc.nodes.iter().enumerate() {
        if !(n.kind.is_container() && n.len > 0) {
            continue;
        }
        let pid = ids[i];
        let mut seen: HashMap<Vec<u16>, u32> = HashMap::new();
        for c in doc.children(i as u32) {
            let cn = &doc.nodes[c as usize];
            ids[c as usize] = match cn.key_span() {
                Some(k) => {
                    let key = key_units(&src[k]);
                    let nth = seen.entry(key.clone()).or_insert(0);
                    let ord = *nth;
                    *nth += 1;
                    h(&|x| (pid, 0u8, key.as_slice(), ord).hash(x))
                }
                None => h(&|x| (pid, 1u8, cn.index).hash(x)),
            };
        }
    }
    ids
}

/// ツリーの行
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    Node(u32),
    /// 子の続き (`parent` の子を `shown` 件まで出した)
    More { parent: u32, shown: u32 },
    /// 前を省いた子 (`parent` の子の先頭 `skipped` 件を出していない。`first` は出した最初の子)
    Skipped { parent: u32, skipped: u32, first: u32 },
}

struct TreeState {
    /// 深さがこれより浅いオブジェクト・配列を、既定で開く
    depth_default: u32,
    /// 既定と逆にしたもの (識別子)
    toggled: HashSet<u64>,
    /// 子を何件まで出すか (識別子。無ければ `CHILD_PAGE`)
    limits: HashMap<u64, u32>,
    /// 子の先頭を何件省くか (識別子。無ければ 0)。離れた所の値を見せるとき、そこまでの子をすべて並べない
    skips: HashMap<u64, u32>,
    /// 選んだノードの識別子と、そのパス (`$.a[1]` の形。上の帯に出す)
    selected: Option<(u64, String)>,
    /// `selected` に当たる、今の解析結果のノード
    sel_node: Option<u32>,
    /// 開閉・件数を変えるたびに増やす (行の一覧の作り直しの判定)
    ver: u64,
    /// 行の一覧 (解析の版, `ver`, 行)
    rows: Option<(u64, u64, Vec<Row>)>,
    /// (解析の版, `ver`, すべて開いているか, 根のほかはすべてたたんでいるか)。上の帯のボタン用
    shape: Option<(u64, u64, bool, bool)>,
}

impl Default for TreeState {
    fn default() -> Self {
        TreeState {
            depth_default: DEFAULT_OPEN_DEPTH,
            toggled: HashSet::new(),
            limits: HashMap::new(),
            skips: HashMap::new(),
            selected: None,
            sel_node: None,
            ver: 0,
            rows: None,
            shape: None,
        }
    }
}

impl TreeState {
    fn is_open(&self, depth: u32, id: u64) -> bool {
        (depth < self.depth_default) ^ self.toggled.contains(&id)
    }

    fn set_open(&mut self, depth: u32, id: u64, open: bool) {
        if (depth < self.depth_default) == open {
            self.toggled.remove(&id);
        } else {
            self.toggled.insert(id);
        }
    }

    fn limit(&self, id: u64) -> u32 {
        self.limits.get(&id).copied().unwrap_or(CHILD_PAGE)
    }

    fn skip(&self, id: u64) -> u32 {
        self.skips.get(&id).copied().unwrap_or(0)
    }

    /// 子の `index` 番目が出るようにする。今出している範囲のすぐ後・すぐ前 (`CHILD_PAGE` 件以内) なら
    /// 範囲を広げ、離れていれば、その `CHILD_PAGE` 件の区切りだけを出す (間の子をすべて並べない)。
    /// 変えたら `true`
    fn show_child(&mut self, id: u64, index: u32) -> bool {
        let (skip, lim) = (self.skip(id), self.limit(id));
        if (skip..lim).contains(&index) {
            return false;
        }
        let page = index / CHILD_PAGE * CHILD_PAGE;
        let page_end = page.saturating_add(CHILD_PAGE);
        // 広げても、出す件数をこれ以下に保つ
        let cap = CHILD_PAGE.saturating_mul(10);
        let (skip, lim) = if index >= lim && index < lim.saturating_add(CHILD_PAGE) && page_end - skip <= cap {
            (skip, page_end)
        } else if index < skip && index.saturating_add(CHILD_PAGE) >= skip && lim - page <= cap {
            (page, lim)
        } else {
            (page, page_end)
        };
        self.set_window(id, skip, lim);
        true
    }

    fn set_window(&mut self, id: u64, skip: u32, lim: u32) {
        if skip == 0 {
            self.skips.remove(&id);
        } else {
            self.skips.insert(id, skip);
        }
        if lim == CHILD_PAGE {
            self.limits.remove(&id);
        } else {
            self.limits.insert(id, lim);
        }
    }
}

/// JSON のタブのツリーの状態。文書 (`Doc`) が持つ
#[derive(Default)]
pub struct JsonView {
    parsed: Option<Parsed>,
    /// 最後に解析を試みた (本文の版, コメントを許すか)
    tried: Option<(u64, bool)>,
    /// `tried` の解析でツリーも作ったか (ソースだけの表示では、誤りを調べるだけでツリーを持たない)
    tried_tree: bool,
    /// 別のスレッドで解析している途中
    job: Option<Job>,
    /// 解析が終わったら選ぶ値 (本文の版, バイト位置)。書き換えた直後の解析を、別のスレッドで行うとき
    reveal_after: Option<(u64, usize)>,
    /// `reveal_after` の値を選んだら開く入力欄 (足した要素のキー・値)
    open_after: Option<Field>,
    /// `tried` の解析の誤り
    error: Option<ErrInfo>,
    st: TreeState,
    /// 最後にツリーで追ったソースのカーソル (本文の版, 文字位置)
    followed: Option<(u64, usize)>,
    /// ツリーが本文より古くなった時刻 (今の本文のものなら `None`)
    stale_since: Option<f64>,
    /// 検索の一致 (解析の版・検索語・大文字小文字の区別が同じあいだ作り置く)
    find_cache: Option<FindCache>,
    /// 行の一覧のうちノードの行の (ノード, 行の番号)。ノードの順 (解析の版, 開閉の版, 表)
    row_nodes: Option<RowNodes>,
    /// 次に描くとき、この行が見えるようにスクロールする (検索の今の一致)
    scroll_node: Option<u32>,
    /// 行ごとの位置の表 (解析の版, 開閉の版, 行の高さ, 表)。どれかが変わったときだけ作り直す
    blocks: Option<(u64, u64, u32, Arc<Vec<BlockPos>>)>,
    /// 行の中で書き換えている値・キー
    editing: Option<Editing>,
    /// 入力欄の変更の世代 (数, 最後に数えたときの確定していない入力の印)。`edit_gen` が使う
    gen_state: std::cell::Cell<(u64, Option<(egui::Id, u64)>)>,
}

/// 解析の結果: ツリー (解析した本文, 値の表, 識別子) か、誤りを調べただけ (`None`) か、誤り
type Done = Result<Option<(String, JsonDoc, Vec<u64>)>, ErrInfo>;

/// 別のスレッドでの解析 (入力のたびの、大きな本文の解析)
struct Job {
    rev: u64,
    lenient: bool,
    tree: bool,
    rx: std::sync::mpsc::Receiver<Done>,
}

/// 解析する。`tree` ならツリーにする値の表と識別子も返す (値の数に上限を付ける)
fn analyze(text: &str, lenient: bool, tree: bool) -> Result<Option<(JsonDoc, Vec<u64>)>, ErrInfo> {
    let opts = Opts { lenient, max_nodes: tree.then_some(MAX_TREE_NODES) };
    match parse::parse_report(text, opts) {
        Ok(doc) if tree => {
            let ids = node_ids(&doc, text);
            Ok(Some((doc, ids)))
        }
        Ok(_) => Ok(None),
        Err(r) => Err(err_info(text, r)),
    }
}

/// 解析の誤りのまとめを、出す形にする
fn err_info(text: &str, r: parse::Report) -> ErrInfo {
    let e = r.first;
    let (line, col) = parse::line_col(text, e.byte);
    if e.too_many {
        // 書き方の誤りではないので、ソースに波線は引かない
        let msg = format!("値が {} 個を超えるため、ツリーにできません", MAX_TREE_NODES);
        return ErrInfo { byte: e.byte, line, col, msg, chs: Vec::new(), total: 1, syntax: false };
    }
    // バイト位置を、前から順に 1 度だけ数えて文字位置にする
    let mut chs = Vec::with_capacity(r.at.len());
    let (mut b, mut ch) = (0, 0);
    for &at in &r.at {
        let at = at.min(text.len());
        if at >= b {
            ch += crate::search::byte_to_char(&text[b..], at - b);
            b = at;
        }
        chs.push(ch);
    }
    ErrInfo { byte: e.byte, line, col, msg: e.msg, chs, total: r.total, syntax: true }
}

/// 行の中の入力欄
struct Editing {
    node: u32,
    /// どの解析のノードか (解析し直したら閉じる)
    rev: u64,
    field: Field,
    buf: String,
    /// 最初の中身 (変えずに確定したら何もしない)
    orig: String,
    /// エスケープの形のまま編集している
    raw: bool,
    /// 次に描くときにフォーカスを移す
    focus: bool,
    /// 確定できなかった理由
    err: Option<String>,
    /// 入力欄の識別子。開くたびに新しくする (前の欄の取り消しの履歴・カーソルを引き継がない)
    id: egui::Id,
    /// 次に描くときに、その行が見えるようスクロールする (画面の外の要素を足したときなど)
    scroll: bool,
    /// 自動退避から開き直した欄。最初のスクロールはツリーを主にする
    restored: bool,
    /// 開いたときの、値の原文の書き始めのバイト位置 (自動退避に残し、復元で同じ値に開き直すのに使う)
    byte: usize,
    /// 本文が変わって、書き換え先が分からなくなった (確定できない。打った内容は残し、取りやめるまで消さない)
    stale: bool,
    /// 自動退避から復元して、まだ解析が追いついていない (`node` は決まっていない)
    unbound: bool,
}

impl Editing {
    fn new(node: u32, rev: u64, byte: usize, field: Field, st: edit::Start) -> Self {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Editing {
            node,
            rev,
            field,
            buf: st.text.clone(),
            orig: st.text,
            raw: st.raw,
            focus: true,
            err: None,
            id: egui::Id::new(("json_edit", seq)),
            scroll: true,
            restored: false,
            byte,
            stale: false,
            unbound: false,
        }
    }

    /// 打った内容を守る必要があるか (変えていない入力欄は、閉じても何も失わない)
    fn is_pending(&self) -> bool {
        self.stale || self.unbound || self.buf != self.orig
    }

    /// 解析 `rev` のツリーの行に描いてよいか
    fn live(&self, rev: u64) -> bool {
        !self.stale && !self.unbound && self.rev == rev
    }
}

/// 確定していない入力欄の内容 (自動退避に残す)
#[derive(Clone, Debug, PartialEq)]
pub struct PendingSnap {
    /// 書き換えている値の原文の書き始めのバイト位置 (`stale` なら意味がない)
    pub byte: usize,
    pub field: Field,
    pub raw: bool,
    /// 本文が変わって、書き換え先が分からない
    pub stale: bool,
    pub buf: String,
}

const STALE_MSG: &str = "入力欄を開いた後で本文が変わったため、確定できません。必要な内容をコピーし、「取りやめ」を押してください";

/// 行の (原文のバイト範囲, 上端, 下端)
pub type BlockPos = (Range<usize>, f32, f32);

/// ツリーの検索の一致 1 件
#[derive(Clone, Debug, PartialEq)]
struct TreeHit {
    node: u32,
    /// 0 = キー, 1 = 値
    field: u8,
    /// 表示の文字 (`one_line_max` で 1 行にした、切り詰めない文字) の中の文字位置
    pos: Range<usize>,
}

impl TreeHit {
    fn key(&self, doc: &JsonDoc) -> HitKey {
        HitKey { start: doc.nodes[self.node as usize].start as usize, idx: self.field as usize }
    }
}

/// 行の一覧のうちノードの行の (ノード, 行の番号) を、(解析の版, 開閉の版) とともに
type RowNodes = (u64, u64, Vec<(u32, u32)>);

/// 作り置いた検索の一致
struct FindCache {
    rev: u64,
    query: String,
    case_sensitive: bool,
    hits: Vec<TreeHit>,
    capped: bool,
}

/// ノード `n` の、キー (`field` 0)・値 (1) の表示の文字を `f` に渡す (キー・値が無い、オブジェクト・配列の値は渡さない)。
/// 逆斜線の無い文字列・数・true などは、原文をそのまま渡す (大きな文書でも、文字列を作り直さない)
#[cfg(test)]
fn with_text(doc: &JsonDoc, src: &str, n: u32, field: u8, f: impl FnOnce(&str)) {
    let node = &doc.nodes[n as usize];
    let raw = if field == 0 {
        match node.key_span() {
            Some(k) => &src[k],
            None => return,
        }
    } else {
        match node.kind {
            Kind::String => &src[node.span()],
            Kind::Number | Kind::True | Kind::False | Kind::Null => return f(&src[node.span()]),
            Kind::Object | Kind::Array => return,
        }
    };
    let inner = &raw[1..raw.len() - 1];
    if inner.bytes().any(|b| b == b'\\' || b < 0x20) {
        f(&one_line_max(&parse::decode_str(raw), usize::MAX));
    } else {
        f(inner);
    }
}

/// 一致の位置を表示文字の文字位置にして `f` に渡す。エスケープ文字列は固定長の窓で読む。
/// `Matcher` を窓ごとに使うときも、前の一致の終わりから検索を再開して重複を抑える。
fn each_text_match(raw: &str, is_str: bool, query: &str, m: &crate::search::Matcher, f: &mut dyn FnMut(Range<usize>) -> bool) -> bool {
    // 例えば改行の表示「↵」は原文のエスケープより長い。長さは表示に戻した後に Matcher が判定する。
    if query.is_empty() {
        return true;
    }
    let t = if is_str {
        let inner = &raw[1..raw.len() - 1];
        if !inner.bytes().any(|b| b == b'\\' || b < 0x20) {
            Some(inner)
        } else {
            None
        }
    } else {
        Some(raw)
    };
    if let Some(t) = t {
        let (mut b0, mut c0) = (0usize, 0usize);
        let mut keep_going = true;
        m.for_each(t, |a, b| {
            let ca = c0 + t[b0..a].chars().count();
            let cb = ca + t[a..b].chars().count();
            (b0, c0) = (b, cb);
            keep_going = f(ca..cb);
            keep_going
        });
        return keep_going;
    }

    // Unicode の小文字化で検索語が複数文字に広がる場合もあるため、検索語のバイト数を
    // 一致文字数の上限に使う。窓は重なり分を含めても検索語の約 1.25 倍を超えない。
    let overlap = query.len();
    let chunk = (64 * 1024).max(overlap / 4);
    let threshold = chunk.saturating_add(overlap.saturating_sub(1));
    let mut window = String::new();
    let mut window_chars = 0usize;
    let mut base = 0usize;
    let mut last_end = 0usize;
    for (c, _) in parse::str_pieces(raw) {
        if let Some(c) = shown_char(c) {
            window.push(c);
            window_chars += 1;
        }
        if window_chars < threshold {
            continue;
        }
        let safe = window_chars - overlap.saturating_sub(1);
        if !match_window(&window, base, safe, m, &mut last_end, f) {
            return false;
        }
        let cut = window.char_indices().nth(safe).map_or(window.len(), |(b, _)| b);
        window.drain(..cut);
        window_chars -= safe;
        base += safe;
    }
    match_window(&window, base, window_chars, m, &mut last_end, f)
}

/// `upto` より前から始まる一致を出す。前の窓までに確定した範囲 (`last_end`) から検索する。
fn match_window(
    window: &str,
    base: usize,
    upto: usize,
    m: &crate::search::Matcher,
    last_end: &mut usize,
    f: &mut dyn FnMut(Range<usize>) -> bool,
) -> bool {
    let scan_char = last_end.saturating_sub(base).min(upto);
    let scan_byte = window.char_indices().nth(scan_char).map_or(window.len(), |(b, _)| b);
    let text = &window[scan_byte..];
    let (mut b0, mut c0) = (0usize, 0usize);
    let mut keep_going = true;
    m.for_each(text, |a, b| {
        let ca = c0 + text[b0..a].chars().count();
        let cb = ca + text[a..b].chars().count();
        (b0, c0) = (b, cb);
        let start = scan_char + ca;
        if start >= upto {
            return false;
        }
        let end = scan_char + cb;
        keep_going = f(base + start..base + end);
        if keep_going {
            *last_end = base + end;
        }
        keep_going
    });
    keep_going
}

/// キー (`field` 0)・値 (1) の、置き換えに使う原文の範囲と、文字列か。置き換えられない値なら `None`
fn field_span(doc: &JsonDoc, n: u32, field: u8) -> Option<(Range<usize>, bool)> {
    let node = &doc.nodes[n as usize];
    if field == 0 {
        return node.key_span().map(|k| (k, true));
    }
    match node.kind {
        Kind::String => Some((node.span(), true)),
        Kind::Number | Kind::True | Kind::False | Kind::Null => Some((node.span(), false)),
        Kind::Object | Kind::Array => None,
    }
}

/// 数・true/false/null の原文 `s` が、それだけで正しい 1 つの値か (先頭の BOM などを読み飛ばしたものは違う)
fn is_scalar_raw(s: &str) -> bool {
    !s.is_empty()
        && parse::parse(s, Opts { lenient: false, max_nodes: Some(2) }).is_ok_and(|d| {
            d.nodes.len() == 1 && !d.nodes[0].kind.is_container() && d.nodes[0].start == 0 && d.nodes[0].end as usize == s.len()
        })
}

/// キー・値の 1 つの書き換えの結果
struct FieldOut {
    /// 出力先に新しい原文を足したか
    changed: bool,
    done: usize,
    failed: usize,
}

/// `encode_str` でできる JSON 文字列の長さ。上限を超えたらエンコード前に `None` を返す
fn encoded_str_len(s: &str, limit: usize) -> Option<usize> {
    let mut len = 2usize;
    for c in s.chars() {
        let n = match c {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            c if (c as u32) < 0x20 => 6,
            c => c.len_utf8(),
        };
        len = len.checked_add(n)?;
        if len > limit {
            return None;
        }
    }
    Some(len)
}

/// 必要な長さを先に確保し、容量の倍増で上限を超えないように置換語を JSON 文字列にする
fn encode_replacement(s: &str, len: usize) -> Option<String> {
    let mut out = String::new();
    out.try_reserve_exact(len).ok()?;
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                out.push_str("\\u");
                for shift in [12, 8, 4, 0] {
                    let digit = ((c as u32 >> shift) & 0xf) as u8;
                    out.push(char::from(if digit < 10 { b'0' + digit } else { b'a' + digit - 10 }));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    Some(out)
}

/// キー・値の 1 つの原文 `raw` の中の一致 (表示の文字の位置。`each` が昇順・重ならずに渡す) を `repl` にする。
/// - 文字列: 一致した表示の文字に当たる原文 (エスケープ) だけを差し替え、ほかの文字の書き方 (対になって
///   いないサロゲートなど) はそのまま残す。表示に出ない `\r` は、改行 (`\n`) の前のもの (CRLF) なら改行と
///   一緒に扱い、それ以外が一致の途中にあればその一致は置き換えない (消してしまうので)
/// - 数・true/false/null: 原文の文字を替え、正しい 1 つの値になるときだけ
/// - 一致した文字が `repl` と同じなら書き換えない (置き換えたものとして数える)
fn field_replaced_into(
    raw: &str,
    is_str: bool,
    repl_esc: &str,
    repl: &str,
    out: &mut String,
    each: impl FnOnce(&mut dyn FnMut(Range<usize>)),
) -> FieldOut {
    let mark = out.len();
    let (mut last, mut done, mut failed, mut changed) = (0usize, 0usize, 0usize, 0usize);
    if is_str {
        let mut it = parse::str_pieces(raw);
        // 次に読む文字の表示の位置
        let mut shown = 0usize;
        let mut push = |r: Range<usize>| {
            if r.start >= r.end || r.start < shown {
                failed += 1;
                return;
            }
            // 一致の最初の文字 (その直前の、表示に出ない \r の続きの始まりも覚えておく)
            let mut cr: Option<usize> = None;
            let first = loop {
                let Some((c, rg)) = it.next() else { break None };
                if c == '\r' {
                    // 改行の直前の \r だけを改行と一緒に扱う (その前の \r は残す)
                    cr = Some(rg.start);
                    continue;
                }
                if shown == r.start {
                    break Some((c, rg));
                }
                shown += 1;
                cr = None;
            };
            let Some((c, rg)) = first else {
                failed += 1;
                return;
            };
            // 改行の前の \r (CRLF) は、改行と一緒に替える
            let a = if c == '\n' { cr.unwrap_or(rg.start) } else { rg.start };
            let mut b = rg.end;
            // 一致した文字と置換語を、その場で比べる (一致ごとの一時 String を作らない)
            let (mut raw_same, mut shown_same) = (true, true);
            let (mut raw_repl, mut shown_repl) = (repl.chars(), repl.chars());
            raw_same &= raw_repl.next() == Some(c);
            if let Some(shown) = shown_char(c) {
                shown_same &= shown_repl.next() == Some(shown);
            }
            let (mut n, mut pend_cr, mut lone_cr) = (1usize, false, false);
            while n < r.len() {
                let Some((c, rg)) = it.next() else { break };
                b = rg.end;
                if c == '\r' {
                    // \r が続けば、前の \r は改行の前のものではない
                    lone_cr |= pend_cr;
                    pend_cr = true;
                    continue;
                }
                raw_same &= raw_repl.next() == Some(c);
                if let Some(shown) = shown_char(c) {
                    shown_same &= shown_repl.next() == Some(shown);
                }
                lone_cr |= pend_cr && c != '\n';
                pend_cr = false;
                n += 1;
            }
            shown = r.start + n;
            // 同じ文字かは、表示に出る文字で比べる (表示に出ない \r は数えない)
            if n < r.len() {
                failed += 1;
            } else if (raw_same && raw_repl.next().is_none()) || (shown_same && shown_repl.next().is_none()) {
                done += 1;
            } else if lone_cr {
                // 一致の途中の、表示に出ない \r を消すことになる
                failed += 1;
            } else {
                out.push_str(&raw[last..a]);
                out.push_str(repl_esc);
                last = b;
                done += 1;
                changed += 1;
            }
        };
        each(&mut push);
    } else {
        // 数などの原文は ASCII だけなので、表示の文字の位置がそのままバイトの位置
        let ascii = raw.is_ascii();
        let mut push = |r: Range<usize>| {
            if !ascii || r.start >= r.end || r.start < last || r.end > raw.len() {
                failed += 1;
            } else if &raw[r.clone()] == repl {
                done += 1;
            } else {
                out.push_str(&raw[last..r.start]);
                out.push_str(repl);
                last = r.end;
                changed += 1;
            }
        };
        each(&mut push);
    }
    if changed == 0 {
        out.truncate(mark);
        return FieldOut { changed: false, done, failed };
    }
    out.push_str(&raw[last..]);
    if !is_str && !is_scalar_raw(&out[mark..]) {
        out.truncate(mark);
        return FieldOut { changed: false, done, failed: failed + changed };
    }
    FieldOut { changed: true, done: done + if is_str { 0 } else { changed }, failed }
}

/// キー・値の 1 つの表示の文字の中の、`m` の一致 (表示の文字の位置) を前から順に `f` へ渡す
fn each_match(
    doc: &JsonDoc,
    src: &str,
    n: u32,
    field: u8,
    query: &str,
    m: &crate::search::Matcher,
    f: &mut dyn FnMut(Range<usize>) -> bool,
) -> bool {
    let Some((span, is_str)) = field_span(doc, n, field) else { return true };
    each_text_match(&src[span], is_str, query, m, f)
}

fn key_work_fits(len: usize, keys: usize, limit: usize) -> bool {
    // 本文と再解析用の写し、コード単位の Vec の容量と重複キーの判定用の写し。
    len.saturating_mul(2).saturating_add(keys.saturating_mul(6)) <= limit
}

/// ツリーの一致を `repl` に置き換えた全文 (プレビューの置換)。`one` があればその 1 件 (キー・値の識別と
/// 表示の文字の位置) だけ、なければすべての一致。一致の一覧は作らない (キー・値ごとに探して、その場で書く)。
/// 置き換えた結果が `limit` バイトを超えるときは、全文を作らずに `too_large` を返す
fn replace_tree(
    doc: &JsonDoc,
    src: &str,
    one: Option<(HitKey, Range<usize>)>,
    query: &str,
    cs: bool,
    repl: &str,
    limit: usize,
) -> crate::markdown::view::Replaced {
    use crate::markdown::view::Replaced;
    let unchanged = |failed: usize, too_large: bool| {
        let too_large = too_large || src.len() > limit;
        let text = if too_large { String::new() } else { src.to_string() };
        Replaced { text, done: 0, failed, edit: None, too_large }
    };
    if query.is_empty() {
        return unchanged(0, src.len() > limit);
    }
    if crate::preview_query_bytes(query.len(), cs) > crate::search::MAX_REPLACE_RESULT {
        return unchanged(0, true);
    }
    let m = crate::search::Matcher::new(query, cs);
    // 一致数と型だけ数え、フィールド一覧や一致一覧は作らない。
    let (mut count, mut string_count, mut scalar_count) = (0usize, 0usize, 0usize);
    let mut selected = None;
    match &one {
        Some((k, r)) => {
            let n = doc.node_at(k.start).filter(|&n| doc.nodes[n as usize].start as usize == k.start && k.idx <= 1);
            let Some(n) = n else { return unchanged(1, false) };
            let field = k.idx as u8;
            let Some((_, is_str)) = field_span(doc, n, field) else { return unchanged(1, false) };
            // 今の文字の一致になっているか (見つけたら、そこで探すのをやめる)
            let mut hit = false;
            each_match(doc, src, n, field, query, &m, &mut |x| {
                hit = x == *r;
                x.start < r.start
            });
            if !hit {
                // 今の文字の一致になっていない (古い一覧の一致) は置き換えない
                return unchanged(1, false);
            }
            selected = Some((n, field));
            count = 1;
            if is_str { string_count = 1 } else { scalar_count = 1 }
        }
        None => {
            // 先に件数だけ数え、置き換えた後の大きさが上限を超えないかを確かめる
            for n in 0..doc.nodes.len() as u32 {
                for field in 0..2u8 {
                    let Some((_, is_str)) = field_span(doc, n, field) else { continue };
                    let mut k = 0usize;
                    each_match(doc, src, n, field, query, &m, &mut |_| {
                        k += 1;
                        true
                    });
                    if k > 0 {
                        let Some(total) = count.checked_add(k) else { return unchanged(0, true) };
                        count = total;
                        let typed = if is_str { &mut string_count } else { &mut scalar_count };
                        let Some(total) = typed.checked_add(k) else { return unchanged(0, true) };
                        *typed = total;
                    }
                }
            }
        }
    }
    if count == 0 {
        return unchanged(0, false);
    }
    let encoded_len = if string_count > 0 { encoded_str_len(repl, limit) } else { None };
    if string_count > 0 && encoded_len.is_none() {
        return unchanged(0, true);
    }
    let string_grow = encoded_len.unwrap_or(2).saturating_sub(2);
    let growth = string_count
        .checked_mul(string_grow)
        .and_then(|n| scalar_count.checked_mul(repl.len()).and_then(|s| n.checked_add(s)))
        .and_then(|n| src.len().checked_add(n));
    let Some(upper) = growth.filter(|&n| n <= limit) else { return unchanged(0, true) };
    let query_work = crate::preview_query_bytes(query.len(), cs);
    if upper.checked_add(encoded_len.unwrap_or(0)).is_none_or(|n| query_work.saturating_add(n) > crate::search::MAX_REPLACE_RESULT) {
        return unchanged(0, true);
    }
    let esc = match encoded_len {
        Some(len) => match encode_replacement(repl, len) {
            Some(esc) => Some(esc),
            None => return unchanged(0, true),
        },
        None => None,
    };
    let repl_esc = esc.as_ref().map_or("", |s| &s[1..s.len() - 1]);
    let (mut done, mut failed) = (0usize, 0usize);
    let mut text = String::new();
    if text.try_reserve_exact(upper).is_err() {
        return unchanged(0, true);
    }
    let mut last = 0usize;
    let (mut first, mut end, mut delta) = (None, 0usize, 0isize);
    let mut key_bytes = 0usize;
    let mut output_too_large = false;
    let mut process_field = |n: u32, field: u8| -> bool {
        let Some((span, is_str)) = field_span(doc, n, field) else {
            failed += usize::from(one.is_some());
            return true;
        };
        let raw = &src[span.clone()];
        text.push_str(&src[last..span.start]);
        let field_start = text.len();
        let fo = match &one {
            Some((_, r)) => field_replaced_into(raw, is_str, repl_esc, repl, &mut text, |f| f(r.clone())),
            None => field_replaced_into(raw, is_str, repl_esc, repl, &mut text, |f| {
                each_match(doc, src, n, field, query, &m, &mut |x| {
                    f(x);
                    true
                });
            }),
        };
        done += fo.done;
        failed += fo.failed;
        if fo.changed {
            if text.len() > limit {
                return false;
            }
            last = span.end;
            first.get_or_insert(span.start);
            end = span.end;
            delta += text.len() as isize - field_start as isize - span.len() as isize;
        } else {
            // 一致が無くても原文を進め、同じ接頭部を繰り返しコピーしない。
            text.push_str(raw);
            last = span.end;
        }
        if field == 0 {
            key_bytes += text.len() - field_start;
        }
        true
    };
    if let Some((n, field)) = selected {
        output_too_large = !process_field(n, field);
    } else {
        for n in 0..doc.nodes.len() as u32 {
            for field in 0..2u8 {
                if !process_field(n, field) {
                    output_too_large = true;
                    break;
                }
            }
            if output_too_large {
                break;
            }
        }
    }
    if output_too_large {
        return unchanged(0, true);
    }
    if text.len().checked_add(src.len() - last).is_none_or(|n| n > limit) {
        return unchanged(0, true);
    }
    text.push_str(&src[last..]);
    // 変更後のキーはツリーの再構築で UTF-16 の配列とその写しになる。
    if first.is_some() && !key_work_fits(text.len(), key_bytes, crate::search::MAX_REPLACE_RESULT) {
        return unchanged(0, true);
    }
    let edit = first.map(|f| (f..end, ((end - f) as isize + delta) as usize));
    Replaced { text, done, failed, edit, too_large: false }
}

/// ツリーのキーと値から `query` を探す (ノードの順、同じノードではキー・値の順)。`cap` 件で打ち切る
fn search_tree(doc: &JsonDoc, src: &str, query: &str, cs: bool, cap: usize) -> (Vec<TreeHit>, bool) {
    let mut hits = Vec::new();
    if query.is_empty() {
        return (hits, false);
    }
    if crate::preview_query_bytes(query.len(), cs) > crate::search::MAX_REPLACE_RESULT {
        return (hits, true);
    }
    let mut capped = false;
    // 検索語の畳み込みは 1 回だけ (値ごとに作り直さない)
    let m = crate::search::Matcher::new(query, cs);
    'all: for n in 0..doc.nodes.len() as u32 {
        for field in 0..2u8 {
            each_match(doc, src, n, field, query, &m, &mut |pos| {
                if hits.len() >= cap {
                    capped = true;
                    return false;
                }
                hits.push(TreeHit { node: n, field, pos });
                true
            });
            if capped {
                break 'all;
            }
        }
    }
    (hits, capped)
}

/// 描画に渡すもの
pub struct Input<'a> {
    pub text: &'a str,
    pub rev: u64,
    /// 最後の入力からの秒数
    pub idle_secs: f64,
    /// コメントと末尾の `,` を許す (.jsonc)
    pub lenient: bool,
    pub font_size: f32,
    pub salt: egui::Id,
    /// ソースのカーソルのバイト位置 (ソースが見えているときだけ。動いたら、その場所をツリーで選んで見せる)
    pub caret: Option<usize>,
    /// このフレームで、ツリーのスクロール量をこの値にする (分割のときのスクロールの連動)
    pub set_scroll_y: Option<f32>,
    /// 検索 (Ctrl+F) の一致の色付け・今の一致へのスクロール (Markdown のプレビューと同じ形)。
    /// 一致はキー (`HitKey::idx` が 0) と値 (1) の、表示の文字 (改行などを記号にした 1 行) の文字位置
    pub find: Option<PreviewFind>,
}

/// 描いたツリーの様子 (分割のときのスクロールの連動に使う)
#[derive(Debug, Default, PartialEq)]
pub struct TreeSnap {
    /// このフレームで復元した入力欄の行を表示した
    pub showed_restored_input: bool,
    /// 行ごとの (原文のバイト範囲, 上端, 下端)。縦位置はスクロールの内容の上端から
    pub blocks: Arc<Vec<BlockPos>>,
    /// 縦のスクロール量・見える高さ・内容の高さ
    pub off: f32,
    pub view_h: f32,
    pub content_h: f32,
    /// ツリーの元にした本文の版
    pub rev: u64,
}

/// 描画の結果
#[derive(Debug, Default, PartialEq)]
pub struct Out {
    /// 行を選んだ: ソースのカーソルをこのバイト位置へ (ソースが見えていれば。表示モードは変えない)
    pub select: Option<usize>,
    /// 「ソースで表示」・誤りの場所: ソースを見せて、このバイト位置へ移る
    pub reveal: Option<usize>,
    /// この秒数の後に描き直す (入力が止まるのを待って解析し直す)
    pub repaint_after: Option<f64>,
    /// 描いたツリーの様子 (ツリーを描いたときだけ)
    pub snap: Option<TreeSnap>,
    /// ツリーでの編集: 版 (`.0`) の本文への置き換え。Ctrl+Z で戻せるよう、呼ぶ側で本文に当てる
    pub edit: Option<(u64, Splice)>,
    /// 検索の一致 (`Input::find` があるとき)。上から下の順。たたまれた所の一致は、見えている手前の行の位置
    pub find_hits: Vec<PreviewHit>,
    /// 一致が多すぎて、`find_hits` を打ち切った
    pub find_capped: bool,
}

/// 行の操作 (描き終えてからまとめて行う)
enum Act {
    Toggle(u32),
    Select(u32),
    Reveal(u32),
    More(u32),
    /// 省いた子の手前の `CHILD_PAGE` 件も出す
    Less(u32),
    Subtree(u32, bool),
    CopyPath(u32),
    CopyValue(u32),
    /// 行の中の入力欄を開く
    Edit(u32, Field),
    /// 要素を足す・消す・動かす
    Op(u32, Op),
    /// 入力欄を確定する (`blur`: Enter ではなく、ほかを押してフォーカスが外れた)
    Commit { blur: bool },
    Cancel,
}

impl JsonView {
    /// ツリーを出さない間は、解析結果を手放す (開閉・選択は覚えておく)
    pub fn forget(&mut self) {
        self.parsed = None;
        self.tried = None;
        self.tried_tree = false;
        self.job = None;
        self.reveal_after = None;
        self.open_after = None;
        self.error = None;
        self.st.rows = None;
        self.st.sel_node = None;
        self.blocks = None;
        self.editing = None;
        self.find_cache = None;
        self.row_nodes = None;
        self.scroll_node = None;
    }

    /// 本文を書き換えた直後: すぐ解析し直し、カーソルを置いたバイト位置 `byte` の値を選ぶ
    pub fn after_edit(&mut self, text: &str, rev: u64, lenient: bool, byte: usize) {
        // 打ったままの入力欄は、書き換え先が分からなくなっても捨てない (確定できないものとして残す)
        self.hold_pending();
        // 大きな本文で、まだツリーを作っていない (「ツリーを更新」を押していない) なら解析しない
        // (ツリーだけの表示での Ctrl+Z などで、止まらないように)
        let force = text.len() <= AUTO_MAX_BYTES || self.parsed.is_some();
        self.refresh(text, rev, f64::INFINITY, lenient, force);
        if self.parsed.as_ref().is_some_and(|p| p.rev == rev) && self.error.is_none() {
            self.reveal_at(byte);
            self.reveal_after = None;
            self.open_after = None;
        } else {
            // 別のスレッドで解析している: 終わったら選ぶ
            self.reveal_after = Some((rev, byte));
        }
    }

    /// 選んでいる値で、入力欄を開く (足した要素のキー・値をすぐ打てるように)
    pub fn open_editor(&mut self, field: Field) {
        if self.reveal_after.is_some() {
            // 書き換えた後の解析が終わっていない: 終わって値を選んでから開く
            self.open_after = Some(field);
            return;
        }
        let (Some(p), Some(n)) = (&self.parsed, self.st.sel_node) else { return };
        if self.error.is_some() {
            return;
        }
        // 打ったままの入力欄を、別の入力欄で上書きしない
        if self.editing.as_ref().is_some_and(|e| e.is_pending()) {
            return;
        }
        if let Some(st) = edit::start(&p.doc, &p.src, n, field) {
            self.editing = Some(Editing::new(n, p.rev, p.doc.nodes[n as usize].start as usize, field, st));
        }
    }

    /// 本文が変わった: 打っていない入力欄は閉じ、打ったままのものは、確定できないものとして残す
    fn hold_pending(&mut self) {
        match self.editing.as_mut() {
            Some(e) if e.is_pending() => {
                e.stale = true;
                e.unbound = false;
                e.err = None;
            }
            _ => self.editing = None,
        }
    }

    /// 入力欄に、まだ確定していない書き換えがあるか (閉じる・終了の前の確認に使う)
    pub fn has_pending_edit(&self) -> bool {
        self.editing.as_ref().is_some_and(|e| e.is_pending())
    }

    /// 入力欄の中身が変わるたびに増える数 (退避・終了の確認が、本文の世代と合わせて、打ち足しを見分けるのに使う)。
    /// 確定していない入力が無ければ変わらない
    pub fn edit_gen(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mark = self.editing.as_ref().filter(|e| e.is_pending()).map(|e| {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            (e.buf.as_str(), e.stale, e.unbound, e.field == Field::Key).hash(&mut h);
            (e.id, h.finish())
        });
        let (n, last) = self.gen_state.get();
        if last == mark {
            return n;
        }
        self.gen_state.set((n + 1, mark));
        n + 1
    }

    /// 確定していない入力を、自動退避に残す形にする。`rev` は今の本文の版
    pub fn pending_snapshot(&self, rev: u64) -> Option<PendingSnap> {
        let e = self.editing.as_ref().filter(|e| e.is_pending())?;
        Some(PendingSnap {
            byte: e.byte,
            field: e.field,
            raw: e.raw,
            stale: e.stale || (e.rev != rev && !e.unbound),
            buf: e.buf.clone(),
        })
    }

    /// 自動退避から復元した入力欄を作り直す。`rev` は復元した本文の版 (その本文の解析が追いついたら、
    /// 元の値に結び付ける。結び付けられなければ、確定できない入力として残す)
    pub fn restore_pending(&mut self, s: PendingSnap, rev: u64) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1 << 40);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.editing = Some(Editing {
            node: NONE,
            rev,
            field: s.field,
            buf: s.buf,
            orig: String::new(),
            raw: s.raw,
            focus: true,
            err: None,
            id: egui::Id::new(("json_edit", seq)),
            scroll: true,
            restored: true,
            byte: s.byte,
            stale: s.stale,
            unbound: !s.stale,
        });
    }

    /// 復元した入力欄を、解析が追いついた本文の値に結び付ける
    fn bind_pending(&mut self) {
        let (Some(p), Some(e)) = (&self.parsed, self.editing.as_mut()) else { return };
        if !e.unbound || e.rev != p.rev || self.error.is_some() {
            return;
        }
        e.unbound = false;
        let node = p.doc.node_at(e.byte).filter(|&n| p.doc.nodes[n as usize].start as usize == e.byte);
        match node.and_then(|n| edit::start(&p.doc, &p.src, n, e.field).map(|st| (n, st))) {
            Some((n, st)) => {
                e.node = n;
                e.orig = st.text;
                e.focus = true;
                e.scroll = true;
                if e.buf == e.orig {
                    self.editing = None;
                } else {
                    let byte = e.byte;
                    self.reveal_at(byte);
                }
            }
            None => e.stale = true,
        }
    }

    /// 保存・表示の切り替えの前: 入力欄の書き換えを確定して、本文への置き換えを返す
    /// (`Ok(None)` は何もしなくてよい。入力欄は閉じた)。`Ok(Some)` のときは、入力欄を開いたまま返す
    /// (本文に当てると `after_edit` で閉じる。当てられなかったら、打った内容が残る)。
    /// 確定できなければ、入力欄を開いたまま理由を出し、その理由を返す
    pub fn commit_pending(&mut self, text: &str, rev: u64) -> Result<Option<(u64, Splice)>, String> {
        self.bind_pending();
        let Some(ed) = self.editing.as_mut() else { return Ok(None) };
        if !ed.is_pending() {
            self.editing = None;
            return Ok(None);
        }
        let current = self
            .parsed
            .as_ref()
            .filter(|p| ed.live(p.rev) && p.rev == rev && p.src == text && self.error.is_none());
        let Some(p) = current else {
            // 入力欄を開いた後で本文が変わった: 古い位置を書き換えないが、打った内容を黙って捨てない
            let m = if ed.unbound { "ツリーの解析が終わっていないため、確定できません (少し待ってからもう一度)" } else { STALE_MSG };
            let m = m.to_string();
            ed.err = Some(m.clone());
            ed.focus = true;
            return Err(m);
        };
        match edit::rewrite(&p.doc, &p.src, ed.node, ed.field, &ed.buf, ed.raw) {
            Ok(Some(sp)) => Ok(Some((p.rev, sp))),
            Ok(None) => {
                self.editing = None;
                Ok(None)
            }
            Err(m) => {
                ed.err = Some(m.clone());
                ed.focus = true;
                Err(m)
            }
        }
    }

    /// 開いている入力欄の識別子
    pub fn editor_id(&self) -> Option<egui::Id> {
        self.editing.as_ref().map(|e| e.id)
    }

    /// 入力欄を、確定せずに閉じる (読み直しなど、本文を丸ごと置き換える前)
    pub fn cancel_edit(&mut self) {
        self.editing = None;
    }

    /// 開いている入力欄の中身を置き換える (テスト用。読み込みの途中など、フレームを回さずに打った状態にする)
    #[cfg(test)]
    pub fn set_editor_text(&mut self, text: &str) {
        if let Some(e) = self.editing.as_mut() {
            e.buf = text.into();
        }
    }

    /// 行の中の入力欄を開いているか
    pub fn is_editing(&self) -> bool {
        self.editing.is_some()
    }

    /// 選んだ所のパス (今のツリーにあるときだけ)
    #[cfg(test)]
    pub fn selected_path(&self) -> Option<&str> {
        self.st.selected.as_ref().filter(|_| self.st.sel_node.is_some()).map(|(_, p)| p.as_str())
    }

    /// 今の本文の書き方の誤りの文字位置 (前から順。解析が版 `rev` の本文に追いついているときだけ)
    pub fn errors_at(&self, rev: u64, lenient: bool) -> &[usize] {
        match self.error.as_ref().filter(|_| self.tried == Some((rev, lenient))) {
            Some(e) => &e.chs,
            None => &[],
        }
    }

    /// 今の誤り
    #[cfg(test)]
    pub fn error(&self) -> Option<&ErrInfo> {
        self.error.as_ref()
    }

    /// プレビューの置換: 一致 `one` (`None` ならすべての一致) を `repl` に置き換えた全文。
    /// ツリーが版 `rev` の本文を解析したものでなければ `None`。結果が `limit` バイトを超えるなら `too_large`
    #[allow(clippy::too_many_arguments)]
    pub fn replace_hits(
        &self,
        rev: u64,
        lenient: bool,
        one: Option<(HitKey, Range<usize>)>,
        query: &str,
        cs: bool,
        repl: &str,
        limit: usize,
    ) -> Option<crate::markdown::view::Replaced> {
        if !self.tree_current(rev, lenient) {
            return None;
        }
        let p = self.parsed.as_ref()?;
        Some(replace_tree(&p.doc, &p.src, one, query, cs, repl, limit))
    }

    /// ツリーにしてある本文の版 (まだ無ければ `None`)
    pub fn tree_rev(&self) -> Option<u64> {
        self.parsed.as_ref().map(|p| p.rev)
    }

    /// ツリーが、版 `rev` の本文を今の読み方 (`lenient`: コメントなどを許すか) で解析したものか。
    /// 同じ本文でも、読み方が変わって (.jsonc から .json へ名前を付けて保存など) 誤りになったなら `false`
    /// (前のツリーは表示のために残るが、検索・置換には使わない)
    pub fn tree_current(&self, rev: u64, lenient: bool) -> bool {
        self.tree_rev() == Some(rev) && self.tried == Some((rev, lenient)) && self.error.is_none()
    }

    /// 版 `rev` の本文を今の読み方で解析したときの誤り (まだ解析していない・古い本文の誤りなら `None`)
    pub fn error_at(&self, rev: u64, lenient: bool) -> Option<&ErrInfo> {
        self.error.as_ref().filter(|_| self.tried == Some((rev, lenient)))
    }

    /// 版 `rev` (長さ `len` バイト) の本文のツリーを、これから作るところか (解析の途中・入力の後の待ち)。
    /// 解析したが誤りでツリーにできなかった・大きすぎて手で更新するまで解析しない、なら `false`
    pub fn tree_coming(&self, rev: u64, lenient: bool, len: usize) -> bool {
        if self.tree_current(rev, lenient) {
            return false;
        }
        // ソースだけの表示で、誤りを見るためだけに解析した (ツリーは作っていない) なら、これから作る
        self.job.is_some() || ((self.tried != Some((rev, lenient)) || !self.tried_tree) && len <= AUTO_MAX_BYTES)
    }

    /// 必要なら解析し直す。入力の途中なら、あと何秒待つかを返す。
    /// `force` はボタンでの更新 (大きなファイルでも、入力の途中でもすぐ解析する)
    pub fn refresh(&mut self, text: &str, rev: u64, idle_secs: f64, lenient: bool, force: bool) -> Option<f64> {
        self.refresh_with(text, rev, idle_secs, lenient, force, true)
    }

    /// ツリーを出さない (ソースだけの) 表示: 誤りの場所 (赤い波線) のためだけに解析する。
    /// ツリーは持たない (前のツリーも手放す)。待つ秒数は `refresh` と同じ
    pub fn check(&mut self, text: &str, rev: u64, idle_secs: f64, lenient: bool) -> Option<f64> {
        self.refresh_with(text, rev, idle_secs, lenient, false, false)
    }

    fn refresh_with(&mut self, text: &str, rev: u64, idle_secs: f64, lenient: bool, force: bool, tree: bool) -> Option<f64> {
        self.poll_job();
        if self.tried == Some((rev, lenient)) && (self.tried_tree || !tree) {
            return self.job.as_ref().map(|_| POLL_SECS);
        }
        // 同じ版の解析が途中なら、それを待つ
        if self.job.as_ref().is_some_and(|j| j.rev == rev && j.lenient == lenient && (j.tree || !tree)) {
            return Some(POLL_SECS);
        }
        let big = text.len() > BG_MIN_BYTES;
        if force && !big {
            // 小さい本文: この場で解析する。途中の古い版の解析の結果は使わない
            self.job = None;
        } else {
            if !force && text.len() > AUTO_MAX_BYTES {
                return None;
            }
            if self.job.is_some() {
                // 途中の解析が終わるまで、次を始めない (スレッドを積み上げない。終わったら、版が違うので始め直す)
                return Some(POLL_SECS);
            }
            if !force && self.tried.is_some() && idle_secs < DEBOUNCE_SECS {
                return Some(DEBOUNCE_SECS - idle_secs);
            }
            if big {
                let (tx, rx) = std::sync::mpsc::channel();
                let src = text.to_string();
                let spawned = std::thread::Builder::new().name("json-parse".into()).spawn(move || {
                    let done = analyze(&src, lenient, tree).map(|o| o.map(|(doc, ids)| (src, doc, ids)));
                    let _ = tx.send(done);
                });
                if spawned.is_ok() {
                    self.job = Some(Job { rev, lenient, tree, rx });
                    return Some(POLL_SECS);
                }
                // スレッドを作れなければ、この場で解析する
            }
        }
        let done = analyze(text, lenient, tree).map(|o| o.map(|(doc, ids)| (text.to_string(), doc, ids)));
        self.install(rev, lenient, tree, done);
        None
    }

    /// 別のスレッドの解析が終わっていたら、結果を取り込む
    fn poll_job(&mut self) {
        let Some(j) = &self.job else { return };
        let done = match j.rx.try_recv() {
            Ok(done) => done,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            // スレッドが結果を返さずに終わった (メモリが足りないなど): 同じ版で繰り返さない
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Err(ErrInfo {
                byte: 0,
                line: 1,
                col: 1,
                msg: "解析できませんでした (メモリが足りない可能性があります)".into(),
                chs: Vec::new(),
                total: 1,
                syntax: false,
            }),
        };
        let j = self.job.take().expect("上で確かめた");
        self.install(j.rev, j.lenient, j.tree, done);
    }

    /// 解析の結果を取り込む
    fn install(&mut self, rev: u64, lenient: bool, tree: bool, done: Done) {
        if self.reveal_after.is_some_and(|(r, _)| r < rev) {
            self.reveal_after = None;
            self.open_after = None;
        }
        self.tried = Some((rev, lenient));
        self.tried_tree = tree;
        match done {
            Ok(Some((src, doc, ids))) => {
                self.error = None;
                self.st.sel_node = self
                    .st
                    .selected
                    .as_ref()
                    .and_then(|(id, _)| ids.iter().position(|x| x == id))
                    .map(|i| i as u32);
                self.parsed = Some(Parsed { rev, src, doc, ids });
                self.st.rows = None;
                // 書き換えた直後の解析なら、カーソルを置いた値を選ぶ
                if let Some((r, byte)) = self.reveal_after {
                    if r == rev {
                        self.reveal_after = None;
                        self.reveal_at(byte);
                        if let Some(f) = self.open_after.take() {
                            self.open_editor(f);
                        }
                    }
                }
            }
            Ok(None) => {
                // 誤りを調べただけ: ツリーを持たない (メモリを空ける)
                self.error = None;
                self.parsed = None;
                self.st.rows = None;
                self.st.sel_node = None;
                self.blocks = None;
            }
            Err(e) => self.error = Some(e),
        }
    }

    /// 上の帯とツリーを描く
    pub fn show(&mut self, ui: &mut egui::Ui, inp: &Input) -> Out {
        let mut out = Out {
            repaint_after: self.refresh(inp.text, inp.rev, inp.idle_secs, inp.lenient, false),
            ..Out::default()
        };
        let big = inp.text.len() > AUTO_MAX_BYTES;

        // 上の帯の 上へ・下へ・削除 が使えるか (今の本文のツリーで、根でない要素を選んでいるとき)
        let editable = self.tried == Some((inp.rev, inp.lenient))
            && self.error.is_none()
            && self.parsed.as_ref().is_some_and(|p| p.rev == inp.rev);
        let target = self.st.sel_node.filter(|_| editable).and_then(|n| {
            let node = &self.parsed.as_ref()?.doc.nodes[n as usize];
            (node.parent != NONE).then_some((n, node.index > 0, node.next != NONE))
        });
        let mut bar_op: Option<(u32, Op)> = None;

        // 上の帯: 開閉のボタン、並べ替え・削除のボタン、選んだ所のパス
        ui.horizontal(|ui| {
            // ツリーが無いとき・もうその形のときは押せない (開閉を変えたか、解析し直したときだけ数え直す)
            let has_tree = self.parsed.is_some();
            let (all_open, all_shut) = match &self.parsed {
                Some(p) => match self.st.shape {
                    Some((r, v, o, s)) if r == p.rev && v == self.st.ver => (o, s),
                    _ => {
                        let (o, s) = tree_shape(&p.doc, &p.ids, &self.st);
                        self.st.shape = Some((p.rev, self.st.ver, o, s));
                        (o, s)
                    }
                },
                None => (false, false),
            };
            let no_tree = "ツリーがまだありません";
            let r = ui.add_enabled(has_tree && !all_open, egui::Button::new("すべて展開"));
            let r = if has_tree { r.on_disabled_hover_text("すべて開いています") } else { r.on_disabled_hover_text(no_tree) };
            if r.clicked() {
                self.st.depth_default = u32::MAX;
                self.st.toggled.clear();
                self.st.ver += 1;
            }
            let r = ui.add_enabled(has_tree && !all_shut, egui::Button::new("すべてたたむ"));
            let r = if has_tree { r.on_disabled_hover_text("すべてたたんでいます") } else { r.on_disabled_hover_text(no_tree) };
            if r.clicked() {
                self.st.depth_default = 1;
                self.st.toggled.clear();
                self.st.ver += 1;
            }
            ui.separator();
            let why = "ツリーで要素 (根でないもの) を選ぶと使えます";
            let mut op_button = |ui: &mut egui::Ui, on: bool, label: &str, tip: &str, o: Op| {
                let r = ui.add_enabled(on, egui::Button::new(label)).on_hover_text(tip).on_disabled_hover_text(why);
                if r.clicked() {
                    bar_op = target.map(|(n, _, _)| (n, o));
                }
            };
            op_button(ui, target.is_some_and(|t| t.1), "↑ 上へ", "選んだ要素を 1 つ前と入れ替える (Alt+↑)", Op::MoveUp);
            op_button(ui, target.is_some_and(|t| t.2), "↓ 下へ", "選んだ要素を 1 つ後ろと入れ替える (Alt+↓)", Op::MoveDown);
            op_button(ui, target.is_some(), "削除", "選んだ要素を消す (Ctrl+Z で元に戻せます)", Op::Delete);
            // 選んだ所が今のツリーにあるときだけ出す (本文から消えたら隠す。識別子は覚えておき、戻れば選び直す)
            if let Some((_, p)) = self.st.selected.as_ref().filter(|_| self.st.sel_node.is_some()) {
                if ui.button("パスをコピー").clicked() {
                    ui.ctx().copy_text(p.clone());
                }
                ui.add(egui::Label::new(egui::RichText::new(p.as_str()).monospace()).truncate());
            }
        });
        if big && self.tried != Some((inp.rev, inp.lenient)) {
            ui.horizontal(|ui| {
                let mb = inp.text.len() as f64 / (1024.0 * 1024.0);
                ui.label(
                    egui::RichText::new(format!("大きなファイル ({mb:.1} MB) のため、ツリーは自動では更新しません"))
                        .weak(),
                );
                if ui.button("ツリーを更新").clicked() {
                    self.refresh(inp.text, inp.rev, inp.idle_secs, inp.lenient, true);
                }
            });
        }
        // 解析が今の本文に追いついているか (古いツリー・古い誤りの位置へは移らない)
        let current = self.tried == Some((inp.rev, inp.lenient));
        // 誤りは、今の本文の解析のものだけを出す (直した後に古い位置を出さない)
        if let Some(e) = self.error.as_ref().filter(|_| current) {
            let red = if ui.visuals().dark_mode { Color32::from_rgb(255, 120, 110) } else { Color32::from_rgb(190, 30, 20) };
            let mut text = format!("⚠ {} 行 {} 列: {}", e.line, e.col, e.msg);
            if e.total > 1 {
                text += &format!(" (ほかに {} か所)", e.total - 1);
            }
            let r = ui
                .add(egui::Label::new(egui::RichText::new(text).color(red)).sense(egui::Sense::click()))
                .on_hover_text("クリックで、ソースのその位置へ移る");
            if r.clicked() {
                out.reveal = Some(e.byte);
            }
        }
        // 本文が変わるより前に打ち始めた入力は、書き換え先が分からなくても捨てない (本文が変わったら確定できないものにする)
        if self.editing.as_ref().is_some_and(|e| e.rev != inp.rev && !e.stale) {
            self.hold_pending();
        }
        if current {
            self.bind_pending();
        }
        self.show_stale_edit(ui);
        ui.separator();

        let Some(p) = &self.parsed else {
            if self.job.is_some() {
                ui.label(egui::RichText::new("解析しています…").weak());
            } else if self.error.is_none() && big {
                ui.label(egui::RichText::new("「ツリーを更新」を押すと、ツリーを作ります").weak());
            }
            return out;
        };
        // 行の一覧は、解析し直したか、開閉を変えたときだけ作り直す (カーソルを追って開いた後で)
        let current = current && self.error.is_none() && p.rev == inp.rev;
        // ソースのカーソルが動いたら、その場所の値を選び、見えるように親を開く
        if let Some(caret) = inp.caret.filter(|_| current) {
            if self.followed != Some((inp.rev, caret)) {
                self.followed = Some((inp.rev, caret));
                // 復元直後の入力欄を、初回のカーソル追従で選び直さない
                if !self.editing.as_ref().is_some_and(|e| e.scroll && e.live(inp.rev)) {
                    self.reveal_at(caret);
                }
            }
        }
        // 検索: 一致を (解析し直したか、検索語が変わったときだけ) 探し直す。今の一致へ移るときは、親を開く
        let find = inp.find.as_ref().filter(|f| !f.query.is_empty());
        if let Some(f) = find {
            self.prepare_find(f);
        }
        let Some(p) = &self.parsed else { return out };
        let fresh = self.st.rows.as_ref().is_some_and(|(r, v, _)| *r == p.rev && *v == self.st.ver);
        if !fresh {
            let rows = build_rows(&p.doc, &p.ids, &self.st);
            self.st.rows = Some((p.rev, self.st.ver, rows));
        }
        let rows = &self.st.rows.as_ref().expect("作ったばかり").2;
        // 古いツリーは、しばらく古いままのときだけ薄く描く (操作は、古くなったときから止める)
        let now = ui.input(|i| i.time);
        let fade = if current {
            self.stale_since = None;
            false
        } else {
            let since = *self.stale_since.get_or_insert(now);
            let left = FADE_AFTER_SECS - (now - since);
            if left > 0.0 {
                ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(left + 0.01));
            }
            left <= 0.0
        };
        let hits = find.and(self.find_cache.as_ref()).map_or(&[][..], |c| &c.hits[..]);
        let scroll_node = self.scroll_node.take();
        let (mut acts, drawn) =
            draw_tree(ui, p, rows, self.st.sel_node, inp, !current, fade, &mut self.editing, hits, scroll_node);
        if let Some(c) = find.and(self.find_cache.as_ref()) {
            // 一致の上端・下端: その行 (たたまれた所なら、見えている手前の行) の位置
            let key = (p.rev, self.st.ver);
            if self.row_nodes.as_ref().is_none_or(|(r, v, _)| (*r, *v) != key) {
                let v = rows.iter().enumerate().filter_map(|(i, r)| match r {
                    Row::Node(n) => Some((*n, i as u32)),
                    _ => None,
                });
                self.row_nodes = Some((key.0, key.1, v.collect()));
            }
            let rn = &self.row_nodes.as_ref().expect("作ったばかり").2;
            out.find_hits = c
                .hits
                .iter()
                .map(|h| {
                    let i = rn.partition_point(|(n, _)| *n <= h.node);
                    let row = if i == 0 { 0 } else { rn[i - 1].1 };
                    let top = row as f32 * drawn.row_h;
                    PreviewHit { key: h.key(&p.doc), range: h.pos.clone(), pos: h.pos.clone(), top, bottom: top + drawn.row_h }
                })
                .collect();
            out.find_capped = c.capped;
        }
        if let Some((n, o)) = bar_op.filter(|_| current) {
            acts.push(Act::Op(n, o));
        }
        // F2: 選んだ値 (オブジェクト・配列ならキー) を書き換える (ほかの欄にフォーカスが無いとき)
        if let Some(n) = self.st.sel_node.filter(|_| current && self.editing.is_none()) {
            // 保存・終了などの確認の画面を出している間 (操作を止めている間) は受けない
            let free = ui.is_enabled() && ui.ctx().memory(|m| m.focused().is_none());
            if free && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::F2)) {
                let field = if p.doc.nodes[n as usize].kind.is_container() { Field::Key } else { Field::Value };
                acts.push(Act::Edit(n, field));
            }
            // Alt+↑ / Alt+↓: 選んだ要素を前・後ろの要素と入れ替える
            if free && ui.input_mut(|i| i.consume_key(egui::Modifiers::ALT, egui::Key::ArrowUp)) {
                acts.push(Act::Op(n, Op::MoveUp));
            }
            if free && ui.input_mut(|i| i.consume_key(egui::Modifiers::ALT, egui::Key::ArrowDown)) {
                acts.push(Act::Op(n, Op::MoveDown));
            }
        }
        // 位置の表 (分割のときのスクロールの連動用)。行の一覧・行の高さが変わったときだけ作る
        let key = (p.rev, self.st.ver, drawn.row_h.to_bits());
        let blocks = match &self.blocks {
            Some((r, v, h, b)) if (*r, *v, *h) == key => b.clone(),
            _ => {
                let b = Arc::new(row_blocks(&p.doc, rows, drawn.row_h));
                self.blocks = Some((key.0, key.1, key.2, b.clone()));
                b
            }
        };
        out.snap = Some(TreeSnap {
            showed_restored_input: drawn.showed_restored_input,
            blocks,
            off: drawn.off,
            view_h: drawn.view_h,
            content_h: drawn.content_h,
            rev: p.rev,
        });
        for a in acts {
            self.apply(ui.ctx(), a, &mut out, current);
        }
        out
    }

    /// 確定できなくなった入力 (本文が変わった後も残してある内容) を、ツリーの上に出す。
    /// 取りやめ (またはコピーしてから取りやめ) を選ぶまで消さない
    fn show_stale_edit(&mut self, ui: &mut egui::Ui) {
        let Some(ed) = self.editing.as_mut().filter(|e| e.stale) else { return };
        let red = if ui.visuals().dark_mode { Color32::from_rgb(255, 120, 110) } else { Color32::from_rgb(190, 30, 20) };
        let what = if ed.field == Field::Key { "キー" } else { "値" };
        ui.label(
            egui::RichText::new(format!(
                "⚠ 確定していない{what}の入力が残っています。本文が変わったため、元の場所へは確定できません。\
                 必要な内容をコピーし、「取りやめ」を押してください"
            ))
            .color(red),
        );
        let max_h = (ui.available_height() * 0.35).clamp(24.0, 140.0);
        egui::ScrollArea::vertical()
            .id_salt(("json_stale", ed.id))
            .max_height(max_h)
            .min_scrolled_height(0.0)
            .show(ui, |ui| {
                let te = egui::TextEdit::multiline(&mut ed.buf)
                    .id(ed.id)
                    .font(egui::TextStyle::Monospace)
                    .desired_rows(1)
                    .desired_width(ui.available_width());
                crate::ime::undo_whole(ui, |ui| ui.add(te));
            });
        let mut discard = false;
        ui.horizontal(|ui| {
            if ui.button("コピー").clicked() {
                ui.ctx().copy_text(ed.buf.clone());
            }
            if ui.button("取りやめ").on_hover_text("この入力を捨てる").clicked() {
                discard = true;
            }
        });
        if discard {
            self.editing = None;
        }
    }

    /// 検索の一致を用意する。今の一致へスクロールするなら、その値の親を開き、次に描くときにスクロールする
    fn prepare_find(&mut self, f: &PreviewFind) {
        let Some(p) = &self.parsed else { return };
        let ok = self
            .find_cache
            .as_ref()
            .is_some_and(|c| c.rev == p.rev && c.query == f.query && c.case_sensitive == f.case_sensitive);
        if !ok {
            let (hits, capped) = search_tree(&p.doc, &p.src, &f.query, f.case_sensitive, crate::search::MAX_STORED_MATCHES);
            self.find_cache = Some(FindCache { rev: p.rev, query: f.query.clone(), case_sensitive: f.case_sensitive, hits, capped });
        }
        if !f.scroll_to_current {
            return;
        }
        let Some((k, r)) = &f.current else { return };
        let c = self.find_cache.as_ref().expect("上で作った");
        let Some(n) = c.hits.iter().find(|h| h.key(&p.doc) == *k && h.pos == *r).map(|h| h.node) else { return };
        self.open_to(n);
        self.scroll_node = Some(n);
    }

    /// バイト位置 `byte` にある値を選び、ツリーで見えるようにする (親を開き、子の続きの中なら件数を増やす)
    fn reveal_at(&mut self, byte: usize) {
        let Some(p) = &self.parsed else { return };
        let (doc, ids) = (&p.doc, &p.ids);
        // 値の無い所 (根の外の空白など) なら、選択を外す (前の値を指したままにしない)
        let Some(n) = doc.node_at(byte) else {
            self.st.selected = None;
            self.st.sel_node = None;
            return;
        };
        if self.st.sel_node != Some(n) {
            self.st.selected = Some((ids[n as usize], path_string(&segs_of(doc, &p.src, n))));
            self.st.sel_node = Some(n);
        }
        self.open_to(n);
    }

    /// ノード `n` の親をたどって開く (同じ値の中でカーソルが動いたときも、たたまれていれば開く)。
    /// 子の続き (CHILD_PAGE 件ごと) の先にあるなら、そこまで出す。変えたときだけ行の一覧を作り直す
    fn open_to(&mut self, n: u32) {
        let Some(p) = &self.parsed else { return };
        let (doc, ids) = (&p.doc, &p.ids);
        let mut changed = false;
        let mut child = n;
        let mut cur = doc.nodes[n as usize].parent;
        while cur != NONE {
            let x = &doc.nodes[cur as usize];
            let id = ids[cur as usize];
            if !self.st.is_open(x.depth, id) {
                self.st.set_open(x.depth, id, true);
                changed = true;
            }
            if self.st.show_child(id, doc.nodes[child as usize].index) {
                changed = true;
            }
            child = cur;
            cur = x.parent;
        }
        if changed {
            self.st.ver += 1;
        }
    }

    /// 行の操作をする。`current` はツリーが今の本文のものか (違えば、ソースの位置へは移らない)
    fn apply(&mut self, ctx: &egui::Context, a: Act, out: &mut Out, current: bool) {
        let Some(p) = &self.parsed else { return };
        let (doc, src, ids) = (&p.doc, p.src.as_str(), &p.ids);
        let node_of = |n: u32| &doc.nodes[n as usize];
        // 行を選んだときに移る位置 (メンバーならキーの先頭)
        let at = |n: u32| {
            let x = node_of(n);
            x.key_span().map_or(x.start as usize, |k| k.start)
        };
        match a {
            Act::Toggle(n) => {
                let (depth, id) = (node_of(n).depth, ids[n as usize]);
                let open = self.st.is_open(depth, id);
                self.st.set_open(depth, id, !open);
                self.st.ver += 1;
            }
            Act::Select(n) | Act::Reveal(n) => {
                if self.st.sel_node != Some(n) {
                    self.st.selected = Some((ids[n as usize], path_string(&segs_of(doc, src, n))));
                    self.st.sel_node = Some(n);
                }
                if current {
                    if matches!(a, Act::Select(_)) {
                        out.select = Some(at(n));
                    } else {
                        out.reveal = Some(at(n));
                    }
                }
            }
            Act::More(n) => {
                let id = ids[n as usize];
                let lim = self.st.limit(id).saturating_add(CHILD_PAGE);
                self.st.limits.insert(id, lim);
                self.st.ver += 1;
            }
            Act::Less(n) => {
                let id = ids[n as usize];
                let skip = self.st.skip(id).saturating_sub(CHILD_PAGE);
                let lim = self.st.limit(id);
                self.st.set_window(id, skip, lim);
                self.st.ver += 1;
            }
            Act::Subtree(n, open) => {
                // 前順に並んでいるので、子孫は n の直後から、深さが n 以下になる手前まで
                let d0 = node_of(n).depth;
                let mut m = n as usize;
                while m < doc.nodes.len() && (m == n as usize || doc.nodes[m].depth > d0) {
                    let x = &doc.nodes[m];
                    if x.kind.is_container() && x.len > 0 {
                        self.st.set_open(x.depth, ids[m], open);
                    }
                    m += 1;
                }
                self.st.ver += 1;
            }
            Act::CopyPath(n) => ctx.copy_text(path_string(&segs_of(doc, src, n))),
            Act::CopyValue(n) => ctx.copy_text(src[node_of(n).span()].to_string()),
            Act::Edit(n, field) => {
                if !current || out.edit.is_some() {
                    return;
                }
                // 別の入力欄を開く前に、打ったままのものを確定する (できなければ開かない)
                if self.editing.as_ref().is_some_and(|e| e.live(p.rev) && e.node == n && e.field == field) {
                    return;
                }
                if !settle_pending(&mut self.editing, p, current, out) {
                    return;
                }
                let Some(st) = edit::start(doc, src, n, field) else { return };
                if self.st.sel_node != Some(n) {
                    self.st.selected = Some((ids[n as usize], path_string(&segs_of(doc, src, n))));
                    self.st.sel_node = Some(n);
                }
                self.editing = Some(Editing::new(n, p.rev, node_of(n).start as usize, field, st));
            }
            Act::Op(n, o) => {
                if current && out.edit.is_none() && settle_pending(&mut self.editing, p, current, out) {
                    out.edit = edit::op(doc, src, n, o).map(|sp| (p.rev, sp));
                    self.editing = None;
                }
            }
            Act::Commit { blur } => {
                let Some(ed) = self.editing.as_mut() else { return };
                if !ed.is_pending() {
                    self.editing = None;
                    return;
                }
                if !current || !ed.live(p.rev) {
                    // 本文が変わった: 打った内容は捨てずに残す (次に描くとき、確定できない入力として出す)
                    ed.err = Some(STALE_MSG.to_string());
                    ed.focus = false;
                    return;
                }
                match edit::rewrite(doc, src, ed.node, ed.field, &ed.buf, ed.raw) {
                    Ok(sp) => {
                        out.edit = sp.map(|sp| (p.rev, sp));
                        self.editing = None;
                    }
                    Err(m) => {
                        // 打った文字は捨てずに、理由を出す (Enter なら欄にフォーカスを戻す)
                        ed.err = Some(m);
                        ed.focus = !blur;
                    }
                }
            }
            Act::Cancel => self.editing = None,
        }
    }
}

/// 別の入力欄を開く・要素を操作する前に、打ったままの入力欄を片付ける。続けてよければ `true`。
/// 打っていなければ閉じるだけ。打ったものは確定を試み、確定できたら `out.edit` に入れる (続きの操作はしない:
/// 本文が変わるので、ツリーの位置が合わなくなる)。確定できなければ、入力欄を開いたまま理由を出し、続けない
fn settle_pending(editing: &mut Option<Editing>, p: &Parsed, current: bool, out: &mut Out) -> bool {
    let Some(ed) = editing.as_mut() else { return true };
    if !ed.is_pending() {
        *editing = None;
        return true;
    }
    if !current || !ed.live(p.rev) {
        ed.err = Some(STALE_MSG.to_string());
        ed.focus = true;
        return false;
    }
    match edit::rewrite(&p.doc, &p.src, ed.node, ed.field, &ed.buf, ed.raw) {
        Ok(Some(sp)) => {
            out.edit = Some((p.rev, sp));
            *editing = None;
            false
        }
        Ok(None) => {
            *editing = None;
            true
        }
        Err(m) => {
            ed.err = Some(m);
            ed.focus = true;
            false
        }
    }
}

/// (中身のあるオブジェクト・配列がすべて開いているか, 根のほかはすべてたたんでいて根は開いているか)
fn tree_shape(doc: &JsonDoc, ids: &[u64], st: &TreeState) -> (bool, bool) {
    let (mut all_open, mut all_shut) = (true, true);
    for (i, n) in doc.nodes.iter().enumerate() {
        if !n.kind.is_container() || n.len == 0 {
            continue;
        }
        let open = st.is_open(n.depth, ids[i]);
        all_open &= open;
        all_shut &= open == (n.depth == 0);
        if !all_open && !all_shut {
            break;
        }
    }
    (all_open, all_shut)
}

/// 開いているノードをたどって、行の一覧を作る (再帰を使わない)
fn build_rows(doc: &JsonDoc, ids: &[u64], st: &TreeState) -> Vec<Row> {
    struct Frame {
        parent: u32,
        cur: u32,
        shown: u32,
        limit: u32,
    }
    let mut rows = Vec::new();
    if doc.nodes.is_empty() {
        return rows;
    }
    rows.push(Row::Node(0));
    let mut stack: Vec<Frame> = Vec::new();
    // 開いたノードの子をたどり始める (先頭を省くなら、省いた印の行を出して、その先から)
    let open = |rows: &mut Vec<Row>, stack: &mut Vec<Frame>, n: u32| {
        let node = &doc.nodes[n as usize];
        let id = ids[n as usize];
        let skip = st.skip(id).min(node.len.saturating_sub(1));
        let mut cur = node.first_child;
        for _ in 0..skip {
            cur = doc.nodes[cur as usize].next;
        }
        if skip > 0 {
            rows.push(Row::Skipped { parent: n, skipped: skip, first: cur });
        }
        stack.push(Frame { parent: n, cur, shown: skip, limit: st.limit(id).max(skip.saturating_add(1)) });
    };
    let root = &doc.nodes[0];
    if root.kind.is_container() && root.len > 0 && st.is_open(0, ids[0]) {
        open(&mut rows, &mut stack, 0);
    }
    while let Some(top) = stack.last_mut() {
        if top.cur == NONE {
            stack.pop();
            continue;
        }
        if top.shown >= top.limit {
            rows.push(Row::More { parent: top.parent, shown: top.shown });
            stack.pop();
            continue;
        }
        let c = top.cur;
        let node = &doc.nodes[c as usize];
        top.cur = node.next;
        top.shown += 1;
        rows.push(Row::Node(c));
        let id = ids[c as usize];
        if node.kind.is_container() && node.len > 0 && st.is_open(node.depth, id) {
            open(&mut rows, &mut stack, c);
        }
    }
    rows
}

/// 色 (キー・文字列・数値・true/false/null・件数や記号)
type Pal = super::source_hl::Palette;

fn pal(ui: &egui::Ui) -> Pal {
    Pal::from_visuals(ui.visuals())
}

/// 1 行に出せる形にする (改行・タブを記号にし、長ければ切る)
fn one_line(s: &str) -> String {
    one_line_max(s, PREVIEW_CHARS)
}

/// `one_line` の、切り詰める長さ (文字数) を決められるもの
/// 戻した文字 1 つの、ツリーでの表示の文字 (`one_line_max` と同じ。\r は出さない)
fn shown_char(c: char) -> Option<char> {
    match c {
        '\n' => Some('↵'),
        '\r' => None,
        '\t' => Some('⇥'),
        c if c.is_control() => Some('·'),
        c => Some(c),
    }
}

fn one_line_max(s: &str, max: usize) -> String {
    limited_line(s.chars().filter_map(shown_char), max)
}

fn limited_line(mut chars: impl Iterator<Item = char>, max: usize) -> String {
    let mut out: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

/// 検索の位置と同じく、表示しない \r を除いた後で文字数を数える
fn preview_chars(raw: &str) -> impl Iterator<Item = char> + '_ {
    parse::str_pieces(raw).filter_map(|(c, _)| shown_char(c))
}

fn str_preview(raw: &str) -> String {
    limited_line(preview_chars(raw), PREVIEW_CHARS)
}

/// 検索の今の一致が、切り詰めて出す長さ (`PREVIEW_CHARS`) の外にあるとき、その行のキー・値を
/// 一致の辺りを中心にした部分だけにして出すための窓 (表示の文字の `from..to`)
struct Win {
    /// 0 = キー, 1 = 値
    field: u8,
    from: usize,
    to: usize,
    /// 窓の前・後ろに、省いた文字がある (「…」を付ける)
    before: bool,
    after: bool,
    /// 窓の中の表示の文字
    text: String,
}

/// 窓の手前に残す文字数 (一致の前の文脈)
const WIN_BEFORE: usize = 30;

impl Win {
    /// 行に出す文字 (省いた側に「…」を付ける)
    fn shown(&self) -> String {
        let mut s = String::with_capacity(self.text.len() + 6);
        if self.before {
            s.push('…');
        }
        s.push_str(&self.text);
        if self.after {
            s.push('…');
        }
        s
    }

    fn shown_len(&self) -> usize {
        usize::from(self.before) + self.text.chars().count() + usize::from(self.after)
    }
}

/// 一致 `h` が、普通の切り詰めた表示 (先頭の `PREVIEW_CHARS` 文字) に収まらないなら、その窓
fn hit_window(doc: &JsonDoc, src: &str, h: &TreeHit) -> Option<Win> {
    if h.pos.end <= PREVIEW_CHARS {
        return None;
    }
    let (span, is_str) = field_span(doc, h.node, h.field)?;
    let raw = &src[span];
    let from = h.pos.start.saturating_sub(WIN_BEFORE);
    // 一致が長いときは、一致の終わりまで (ただし出す長さには上限を付ける)
    let to = (from + PREVIEW_CHARS).max(h.pos.end.min(from + PREVIEW_CHARS * 4));
    let mut text = String::new();
    let (mut i, mut after) = (0usize, false);
    let mut take = |c: char| {
        let Some(c) = shown_char(c) else { return true };
        if i >= to {
            after = true;
            return false;
        }
        if i >= from {
            text.push(c);
        }
        i += 1;
        true
    };
    if is_str {
        for (c, _) in parse::str_pieces(raw) {
            if !take(c) {
                break;
            }
        }
    } else {
        for c in raw.chars() {
            if !take(c) {
                break;
            }
        }
    }
    if text.is_empty() {
        return None;
    }
    Some(Win { field: h.field, from, to: from + text.chars().count(), before: from > 0, after, text })
}

/// 検索の今の一致のうち、ノード `n` のもの
fn current_hit<'a>(doc: &JsonDoc, hits: &'a [TreeHit], f: Option<&PreviewFind>, n: u32) -> Option<&'a TreeHit> {
    let (k, r) = f?.current.as_ref()?;
    let i = hits.partition_point(|h| h.node < n);
    hits[i..].iter().take_while(|h| h.node == n).find(|h| h.key(doc) == *k && h.pos == *r)
}

/// ノードの行の文字 (キーと値)。`win` があれば、その欄は窓の部分だけを出す
fn row_job(doc: &JsonDoc, src: &str, n: u32, font: &FontId, pal: &Pal, win: Option<&Win>) -> LayoutJob {
    let mut job = key_job(doc, src, n, font, pal, win);
    push_value(&mut job, doc, src, n, font, pal, win);
    job
}

/// 行の前半 (キーと `: `、配列の要素なら番号と `: `)
fn key_job(doc: &JsonDoc, src: &str, n: u32, font: &FontId, pal: &Pal, win: Option<&Win>) -> LayoutJob {
    let node = &doc.nodes[n as usize];
    let mut job = LayoutJob::default();
    let add = |job: &mut LayoutJob, s: &str, c: Color32| job.append(s, 0.0, TextFormat::simple(font.clone(), c));
    if let Some(k) = node.key_span() {
        match win.filter(|w| w.field == 0) {
            Some(w) => add(&mut job, &w.shown(), pal.key),
            None => add(&mut job, &str_preview(&src[k]), pal.key),
        }
        add(&mut job, ": ", pal.weak);
    } else if node.parent != NONE {
        add(&mut job, &format!("{}: ", node.index), pal.weak);
    }
    job
}

/// 行の後半 (値)
fn push_value(job: &mut LayoutJob, doc: &JsonDoc, src: &str, n: u32, font: &FontId, pal: &Pal, win: Option<&Win>) {
    let node = &doc.nodes[n as usize];
    let add = |job: &mut LayoutJob, s: &str, c: Color32| job.append(s, 0.0, TextFormat::simple(font.clone(), c));
    let win = win.filter(|w| w.field == 1);
    match node.kind {
        Kind::Object => add(job, &format!("{{{} 個}}", node.len), pal.weak),
        Kind::Array => add(job, &format!("[{} 件]", node.len), pal.weak),
        Kind::String => match win {
            Some(w) => add(job, &format!("\"{}\"", w.shown()), pal.string),
            None => add(job, &format!("\"{}\"", str_preview(&src[node.span()])), pal.string),
        },
        Kind::Number => match win {
            Some(w) => add(job, &w.shown(), pal.number),
            None => add(job, &one_line(&src[node.span()]), pal.number),
        },
        Kind::True | Kind::False | Kind::Null => add(job, &src[node.span()], pal.lit),
    }
}

/// 行を組んだ文字の中の、キー・値の表示の文字 `from..to` が、組んだ文字の何文字目から始まるか
/// (切り詰めて足した「…」は、`from..to` に入れない)
struct FieldMap {
    base: usize,
    from: usize,
    to: usize,
}

impl FieldMap {
    /// 表示の文字の位置 `c` の、組んだ文字での位置
    fn at(&self, c: usize) -> usize {
        self.base + c.saturating_sub(self.from)
    }
}

/// 行 `n` のキー・値の位置。`win` の欄は窓の部分、それ以外は先頭から `PREVIEW_CHARS` 文字まで
fn row_maps(doc: &JsonDoc, src: &str, n: u32, win: Option<&Win>) -> (FieldMap, FieldMap) {
    let node = &doc.nodes[n as usize];
    let win_of = |f: u8| win.filter(|w| w.field == f);
    // 文字列の (見える文字数, 「…」も含めた組んだ文字数)
    let str_len = |raw: &str| {
        let all = preview_chars(raw).take(PREVIEW_CHARS + 1).count();
        (all.min(PREVIEW_CHARS), all)
    };
    let none = FieldMap { base: 0, from: 0, to: 0 };
    let (kmap, val_start) = match node.key_span() {
        Some(k) => {
            let (m, all) = match win_of(0) {
                Some(w) => (FieldMap { base: usize::from(w.before), from: w.from, to: w.to }, w.shown_len()),
                None => {
                    let (l, all) = str_len(&src[k]);
                    (FieldMap { base: 0, from: 0, to: l }, all)
                }
            };
            (m, all + 2)
        }
        None if node.parent != NONE => (none, format!("{}: ", node.index).chars().count()),
        None => (none, 0),
    };
    let vmap = match node.kind {
        Kind::String => match win_of(1) {
            Some(w) => FieldMap { base: val_start + 1 + usize::from(w.before), from: w.from, to: w.to },
            None => FieldMap { base: val_start + 1, from: 0, to: str_len(&src[node.span()]).0 },
        },
        Kind::Number => match win_of(1) {
            Some(w) => FieldMap { base: val_start + usize::from(w.before), from: w.from, to: w.to },
            None => FieldMap { base: val_start, from: 0, to: src[node.span()].chars().count().min(PREVIEW_CHARS) },
        },
        Kind::True | Kind::False | Kind::Null => FieldMap { base: val_start, from: 0, to: node.span().len() },
        Kind::Object | Kind::Array => FieldMap { base: val_start, from: 0, to: 0 },
    };
    (kmap, vmap)
}

/// 行 `n` の検索の一致を強調する (`origin` は組んだ行の左上。行の文字を描いた後に、上から重ねる)
#[allow(clippy::too_many_arguments)]
fn paint_hits(
    ui: &egui::Ui,
    doc: &JsonDoc,
    src: &str,
    n: u32,
    hits: &[TreeHit],
    f: &PreviewFind,
    galley: &Arc<egui::Galley>,
    origin: egui::Pos2,
    rect: egui::Rect,
    win: Option<&Win>,
) {
    let i = hits.partition_point(|h| h.node < n);
    let mine = hits[i..].iter().take_while(|h| h.node == n);
    let mut maps = None;
    let (normal, current) = (crate::MATCH_BG, crate::MATCH_BG_CURRENT);
    let mut rects: Vec<(egui::Rect, Color32)> = Vec::new();
    for h in mine {
        let (km, vm) = maps.get_or_insert_with(|| row_maps(doc, src, n, win));
        let m = if h.field == 0 { &*km } else { &*vm };
        // 切り詰めて見えていない所の一致は描かない (窓の手前から始まる一致も)
        if h.pos.start < m.from || h.pos.start >= m.to {
            continue;
        }
        let (a, b) = (m.at(h.pos.start), m.at(h.pos.end.min(m.to)));
        let x = |c: usize| galley.pos_from_ccursor(egui::text::CCursor::new(c)).min.x;
        let rc = egui::Rect::from_x_y_ranges(origin.x + x(a)..=origin.x + x(b), rect.y_range());
        let is_cur = f.current.as_ref().is_some_and(|(k, r)| *k == h.key(doc) && *r == h.pos);
        if is_cur || !f.only_current {
            rects.push((rc, if is_cur { current } else { normal }));
        }
    }
    crate::paint_matches(ui.painter(), galley, origin, &rects);
}

/// 描いたツリーの様子
struct Drawn {
    showed_restored_input: bool,
    row_h: f32,
    off: f32,
    view_h: f32,
    content_h: f32,
}

/// ツリーを描き、行の操作を返す。`dim` は古い・誤りのある間 (操作を止める)。`fade` なら薄く描く
#[allow(clippy::too_many_arguments)]
fn draw_tree(
    ui: &mut egui::Ui,
    p: &Parsed,
    rows: &[Row],
    sel: Option<u32>,
    inp: &Input,
    dim: bool,
    fade: bool,
    editing: &mut Option<Editing>,
    hits: &[TreeHit],
    scroll_node: Option<u32>,
) -> (Vec<Act>, Drawn) {
    let mut acts = Vec::new();
    let mut showed_restored_input = false;
    let (doc, src) = (&p.doc, p.src.as_str());
    let font = FontId::monospace(inp.font_size);
    let row_h = ui.fonts(|f| f.row_height(&font)) + 4.0;
    let indent_w = inp.font_size * 1.2;
    let tri_w = inp.font_size * 1.1;
    let pal = pal(ui);
    if fade {
        ui.multiply_opacity(0.5);
    }
    // 行の間を詰める (show_rows が見える範囲を決める行の高さと、実際に描く行の高さをそろえるため、呼ぶ前に)
    ui.spacing_mut().item_spacing.y = 0.0;
    let mut area = egui::ScrollArea::both().id_salt(inp.salt).auto_shrink([false, false]);
    // ScrollArea は `id_salt` をもう一度 `Id::new` に通してから、識別子にする
    let sid = ui.make_persistent_id(egui::Id::new(inp.salt));
    let view_h = ui.available_height().max(row_h);
    let scroll_row = scroll_node.and_then(|n| rows.iter().position(|r| *r == Row::Node(n)));
    // 検索の今の一致の行 (色を付けるときだけ。一致が切り詰めた表示の外なら、その辺りだけを出す)
    let find_paint = inp.find.as_ref().filter(|f| f.paint);
    let cur_win = |n: u32| {
        let h = current_hit(doc, hits, find_paint, n)?;
        hit_window(doc, src, h).map(|w| (h.field, h.pos.clone(), w))
    };
    if let Some(i) = scroll_row {
        // 検索の今の一致の行: 見えていなければ、上から 3 割ほどの所に出す
        let st = egui::scroll_area::State::load(ui.ctx(), sid);
        let off = st.as_ref().map_or(0.0, |s| s.offset.y);
        let (top, bottom) = (i as f32 * row_h, (i + 1) as f32 * row_h);
        if top < off || bottom > off + view_h {
            area = area.vertical_scroll_offset((top - view_h * 0.3).max(0.0));
        }
        // 横にはみ出す一致は、横にもスクロールする
        if let (Some(n), Some(h)) = (scroll_node, scroll_node.and_then(|n| current_hit(doc, hits, find_paint, n))) {
            let win = cur_win(n).map(|(_, _, w)| w);
            let galley = ui.fonts(|f| f.layout_job(row_job(doc, src, n, &font, &pal, win.as_ref())));
            let (km, vm) = row_maps(doc, src, n, win.as_ref());
            let m = if h.field == 0 { km } else { vm };
            if h.pos.start >= m.from && h.pos.start < m.to {
                let x = |c: usize| galley.pos_from_ccursor(egui::text::CCursor::new(c)).min.x;
                let x0 = doc.nodes[n as usize].depth as f32 * indent_w + tri_w;
                let (a, b) = (x0 + x(m.at(h.pos.start)), x0 + x(m.at(h.pos.end.min(m.to))));
                let offx = st.as_ref().map_or(0.0, |s| s.offset.x);
                let view_w = ui.available_width();
                if a < offx || b > offx + view_w {
                    area = area.horizontal_scroll_offset((a - view_w * 0.3).max(0.0));
                }
            }
        }
    } else if let Some(y) = inp.set_scroll_y.filter(|_| {
        // 復元直後は、前のフレームから届いたソース側の位置より入力欄を優先する
        !editing.as_ref().is_some_and(|e| e.restored && e.scroll && e.live(p.rev))
    }) {
        area = area.vertical_scroll_offset(y);
    } else if let Some(ed) = editing.as_mut().filter(|e| e.scroll && e.live(p.rev)) {
        // 開いた入力欄の行が見えていなければ、見える所までスクロールする (描くのは見えている行だけなので)
        if let Some(i) = rows.iter().position(|r| *r == Row::Node(ed.node)) {
            ed.scroll = false;
            showed_restored_input = ed.restored;
            let off = egui::scroll_area::State::load(ui.ctx(), sid).map_or(0.0, |s| s.offset.y);
            let (top, bottom) = (i as f32 * row_h, (i + 1) as f32 * row_h);
            if top < off {
                area = area.vertical_scroll_offset(top);
            } else if bottom > off + view_h {
                area = area.vertical_scroll_offset(bottom - view_h);
            }
        }
    }
    let shown = area
        .show_rows(ui, row_h, rows.len(), |ui, range| {
            let full_w = ui.available_width();
            for i in range {
                match rows[i] {
                    Row::Node(n) => {
                        let node = &doc.nodes[n as usize];
                        let x0 = node.depth as f32 * indent_w;
                        let win = cur_win(n).map(|(_, _, w)| w);
                        let galley = ui.fonts(|f| f.layout_job(row_job(doc, src, n, &font, &pal, win.as_ref())));
                        let w = (x0 + tri_w + galley.size().x + 8.0).max(full_w);
                        let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, row_h), egui::Sense::click());
                        let painter = ui.painter();
                        if sel == Some(n) {
                            painter.rect_filled(rect, 2.0, ui.visuals().selection.bg_fill);
                        } else if resp.hovered() {
                            painter.rect_filled(rect, 2.0, ui.visuals().widgets.hovered.weak_bg_fill);
                        }
                        let has_kids = node.kind.is_container() && node.len > 0;
                        // 開いているか: 次の行がこのノードの子 (か、その続き) なら開いている
                        let open = has_kids
                            && match rows.get(i + 1) {
                                Some(Row::Node(m)) => doc.nodes[*m as usize].parent == n,
                                Some(Row::More { parent, .. } | Row::Skipped { parent, .. }) => *parent == n,
                                None => false,
                            };
                        let tri = egui::Rect::from_min_size(egui::pos2(rect.left() + x0, rect.top()), egui::vec2(tri_w, row_h));
                        if has_kids {
                            let c = tri.center();
                            let s = inp.font_size * 0.3;
                            let pts = if open {
                                vec![egui::pos2(c.x - s, c.y - s * 0.6), egui::pos2(c.x + s, c.y - s * 0.6), egui::pos2(c.x, c.y + s * 0.7)]
                            } else {
                                vec![egui::pos2(c.x - s * 0.6, c.y - s), egui::pos2(c.x + s * 0.7, c.y), egui::pos2(c.x - s * 0.6, c.y + s)]
                            };
                            painter.add(egui::Shape::convex_polygon(pts, pal.weak, egui::Stroke::NONE));
                        }
                        let gy = rect.center().y - galley.size().y / 2.0;
                        match editing.as_mut().filter(|e| e.node == n && e.live(p.rev)) {
                            Some(ed) => {
                                if let Some(a) = draw_editor(ui, ed, doc, src, n, rect, tri.right(), &font, &pal, inp) {
                                    acts.push(a);
                                }
                            }
                            None => {
                                let origin = egui::pos2(tri.right(), gy);
                                ui.painter().galley(origin, galley.clone(), pal.weak);
                                if let Some(f) = inp.find.as_ref().filter(|f| f.paint) {
                                    paint_hits(ui, doc, src, n, hits, f, &galley, origin, rect, win.as_ref());
                                }
                            }
                        }
                        let on_tri = resp.interact_pointer_pos().is_some_and(|q| q.x < tri.right() && q.x >= tri.left() - 2.0);
                        if resp.clicked() {
                            acts.push(if has_kids && on_tri { Act::Toggle(n) } else { Act::Select(n) });
                        }
                        // ダブルクリック: オブジェクト・配列は開閉、ほかは値の書き換え (古いツリーならソースで表示)
                        if resp.double_clicked() && !on_tri {
                            acts.push(if has_kids {
                                Act::Toggle(n)
                            } else if node.kind.is_container() {
                                Act::Select(n)
                            } else if dim {
                                Act::Reveal(n)
                            } else {
                                Act::Edit(n, Field::Value)
                            });
                        }
                        if resp.secondary_clicked() {
                            acts.push(Act::Select(n));
                        }
                        resp.context_menu(|ui| {
                            // 古いツリー (誤り・入力の途中・更新待ち) の位置は、今の本文と合わない
                            let reveal = ui
                                .add_enabled(!dim, egui::Button::new("ソースで表示"))
                                .on_disabled_hover_text("ツリーが今の本文と合っていないため使えません (誤りを直すか、ツリーを更新すると使えます)");
                            if reveal.clicked() {
                                acts.push(Act::Reveal(n));
                                ui.close_menu();
                            }
                            if ui.button("パスをコピー").clicked() {
                                acts.push(Act::CopyPath(n));
                                ui.close_menu();
                            }
                            if ui.button("値をコピー").clicked() {
                                acts.push(Act::CopyValue(n));
                                ui.close_menu();
                            }
                            ui.separator();
                            let why = "ツリーが今の本文と合っていないため使えません (誤りを直すか、ツリーを更新すると使えます)";
                            if !node.kind.is_container() {
                                let b = ui.add_enabled(!dim, egui::Button::new("値を編集").shortcut_text("F2")).on_disabled_hover_text(why);
                                if b.clicked() {
                                    acts.push(Act::Edit(n, Field::Value));
                                    ui.close_menu();
                                }
                            }
                            if node.key_span().is_some() {
                                let mut b = egui::Button::new("キーの名前を変更");
                                if node.kind.is_container() {
                                    b = b.shortcut_text("F2");
                                }
                                if ui.add_enabled(!dim, b).on_disabled_hover_text(why).clicked() {
                                    acts.push(Act::Edit(n, Field::Key));
                                    ui.close_menu();
                                }
                            }
                            ui.separator();
                            let is_root = node.parent == NONE;
                            let mut item = |ui: &mut egui::Ui, on: bool, label: &str, key: &str, o: Op| {
                                let mut b = egui::Button::new(label);
                                if !key.is_empty() {
                                    b = b.shortcut_text(key);
                                }
                                if ui.add_enabled(!dim && on, b).on_disabled_hover_text(why).clicked() {
                                    acts.push(Act::Op(n, o));
                                    ui.close_menu();
                                }
                            };
                            if !is_root {
                                item(ui, true, "後ろに追加", "", Op::AddAfter);
                            }
                            if node.kind.is_container() {
                                item(ui, true, "子を追加", "", Op::AddChild);
                            }
                            if !is_root {
                                item(ui, node.index > 0, "上へ", "Alt+↑", Op::MoveUp);
                                item(ui, node.next != NONE, "下へ", "Alt+↓", Op::MoveDown);
                                item(ui, true, "削除", "", Op::Delete);
                            }
                            if has_kids {
                                ui.separator();
                                if ui.button("この下をすべて展開").clicked() {
                                    acts.push(Act::Subtree(n, true));
                                    ui.close_menu();
                                }
                                if ui.button("この下をすべてたたむ").clicked() {
                                    acts.push(Act::Subtree(n, false));
                                    ui.close_menu();
                                }
                            }
                        });
                    }
                    Row::More { parent, shown } => {
                        let pn = &doc.nodes[parent as usize];
                        let x0 = (pn.depth + 1) as f32 * indent_w + tri_w;
                        let rest = pn.len.saturating_sub(shown);
                        let text = format!("… さらに表示 (残り {rest} 件)");
                        let galley = ui.fonts(|f| {
                            f.layout_job(LayoutJob::simple_singleline(text, font.clone(), ui.visuals().hyperlink_color))
                        });
                        let w = (x0 + galley.size().x + 8.0).max(full_w);
                        let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, row_h), egui::Sense::click());
                        if resp.hovered() {
                            ui.painter().rect_filled(rect, 2.0, ui.visuals().widgets.hovered.weak_bg_fill);
                        }
                        let gy = rect.center().y - galley.size().y / 2.0;
                        ui.painter().galley(egui::pos2(rect.left() + x0, gy), galley, pal.weak);
                        if resp.clicked() {
                            acts.push(Act::More(parent));
                        }
                    }
                    Row::Skipped { parent, skipped, .. } => {
                        let pn = &doc.nodes[parent as usize];
                        let x0 = (pn.depth + 1) as f32 * indent_w + tri_w;
                        let text = format!("… 前の {skipped} 件は省いています (クリックで前の {} 件も表示)", skipped.min(CHILD_PAGE));
                        let galley = ui.fonts(|f| {
                            f.layout_job(LayoutJob::simple_singleline(text, font.clone(), ui.visuals().hyperlink_color))
                        });
                        let w = (x0 + galley.size().x + 8.0).max(full_w);
                        let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, row_h), egui::Sense::click());
                        if resp.hovered() {
                            ui.painter().rect_filled(rect, 2.0, ui.visuals().widgets.hovered.weak_bg_fill);
                        }
                        let gy = rect.center().y - galley.size().y / 2.0;
                        ui.painter().galley(egui::pos2(rect.left() + x0, gy), galley, pal.weak);
                        if resp.clicked() {
                            acts.push(Act::Less(parent));
                        }
                    }
                }
            }
        });
    let drawn = Drawn {
        showed_restored_input,
        row_h,
        off: shown.state.offset.y,
        view_h: shown.inner_rect.height(),
        content_h: shown.content_size.y,
    };
    (acts, drawn)
}

/// 行の中の入力欄を描く。`x` は文字の書き始め。確定・取りやめの操作を返す
#[allow(clippy::too_many_arguments)]
fn draw_editor(
    ui: &mut egui::Ui,
    ed: &mut Editing,
    doc: &JsonDoc,
    src: &str,
    n: u32,
    rect: egui::Rect,
    x: f32,
    font: &FontId,
    pal: &Pal,
    inp: &Input,
) -> Option<Act> {
    let min_w = inp.font_size * 8.0;
    let te_rect = match ed.field {
        Field::Value => {
            let kg = ui.fonts(|f| f.layout_job(key_job(doc, src, n, font, pal, None)));
            let gy = rect.center().y - kg.size().y / 2.0;
            let x1 = x + kg.size().x;
            ui.painter().galley(egui::pos2(x1 - kg.size().x, gy), kg, pal.weak);
            egui::Rect::from_min_max(egui::pos2(x1, rect.top()), egui::pos2((rect.right() - 8.0).max(x1 + min_w), rect.bottom()))
        }
        Field::Key => {
            // キーの欄の後ろに、値をそのまま出す
            let w = ui.fonts(|f| f.layout_no_wrap(ed.buf.clone(), font.clone(), pal.key).size().x) + inp.font_size * 4.0;
            let w = w.max(min_w);
            let mut job = LayoutJob::default();
            job.append(": ", 0.0, TextFormat::simple(font.clone(), pal.weak));
            push_value(&mut job, doc, src, n, font, pal, None);
            let vg = ui.fonts(|f| f.layout_job(job));
            let gy = rect.center().y - vg.size().y / 2.0;
            ui.painter().galley(egui::pos2(x + w, gy), vg, pal.weak);
            egui::Rect::from_min_size(egui::pos2(x, rect.top()), egui::vec2(w, rect.height()))
        }
    };
    let id = ed.id;
    // フォーカスは描く前に移す (開いた最初のフレームの入力も、この欄が受ける)
    if ed.focus {
        ui.memory_mut(|m| m.request_focus(id));
        ed.focus = false;
    }
    if ed.field == Field::Key {
        let te = egui::TextEdit::singleline(&mut ed.buf)
            .id(id)
            .font(font.clone())
            .margin(egui::Margin::symmetric(2.0, 0.0))
            .desired_width(te_rect.width());
        let r = crate::ime::undo_whole(ui, |ui| ui.put(te_rect, te));
        return editor_result(ui, ed, &r, font);
    }
    // 値: 複数行の欄。Enter で確定、Shift+Enter で改行、Tab でタブ (フォーカスは移さない)。
    // 下の行に重ねて描くので、手前の層に置く
    // Shift の無い Enter は自分で取り除く (consume_key は Shift を区別しない)。その後ろの入力は、
    // 確定した後のものなので、この欄には渡さない (欄を描いた後に戻す)
    let tail = if ui.memory(|m| m.has_focus(id)) {
        ui.input_mut(|i| {
            let at = i.events.iter().position(|e| {
                matches!(e, egui::Event::Key { key: egui::Key::Enter, pressed: true, modifiers, .. } if modifiers.is_none())
            })?;
            let mut tail = i.events.split_off(at);
            tail.remove(0);
            Some(tail)
        })
    } else {
        None
    };
    let te = egui::TextEdit::multiline(&mut ed.buf)
        .id(id)
        .font(font.clone())
        .margin(egui::Margin::symmetric(2.0, 0.0))
        .desired_width(te_rect.width())
        .desired_rows(1)
        .lock_focus(true)
        .return_key(egui::KeyboardShortcut::new(egui::Modifiers::SHIFT, egui::Key::Enter));
    let layer = egui::LayerId::new(egui::Order::Foreground, id);
    let r = ui.with_layer_id(layer, |ui| crate::ime::undo_whole(ui, |ui| ui.put(te_rect, te))).inner;
    if let Some(tail) = tail {
        // 確定する。フォーカスはすぐ外す (直後の Ctrl+Z がツリーの取り消しになるように)。
        // 確定できなければ、次に描くときに欄へ戻す
        ui.memory_mut(|m| m.surrender_focus(id));
        ui.input_mut(|i| i.events.extend(tail));
        return Some(Act::Commit { blur: false });
    }
    editor_result(ui, ed, &r, font)
}

/// 確定できなかった理由を、入力欄のすぐ下 (下に場所が無ければ上) に重ねて出す
/// (上の帯に行を足すとツリー全体が下がるので、並びは動かさない)
fn paint_editor_note(ui: &egui::Ui, ed: &Editing, field: egui::Rect, font: &FontId) {
    let Some(m) = &ed.err else { return };
    let v = ui.visuals();
    let color = if v.dark_mode { Color32::from_rgb(255, 120, 110) } else { Color32::from_rgb(190, 30, 20) };
    let text = format!("⚠ {m}");
    let small = FontId::new(font.size * 0.85, egui::FontFamily::Proportional);
    let clip = ui.clip_rect();
    let wrap = (clip.right() - field.left() - 8.0).max(font.size * 12.0);
    let g = ui.fonts(|f| f.layout(text, small, color, wrap));
    let pad = egui::vec2(6.0, 3.0);
    let size = g.size() + pad * 2.0;
    let below = field.bottom() + 2.0;
    let y = if below + size.y > clip.bottom() { field.top() - 2.0 - size.y } else { below };
    let rect = egui::Rect::from_min_size(egui::pos2(field.left(), y), size);
    let p = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Tooltip, ui.id().with("json_edit_note"))).with_clip_rect(clip);
    p.rect(rect, 3.0, v.window_fill, v.window_stroke);
    p.galley(rect.min + pad, g, color);
}

/// 入力欄のフォーカスを移す・外れたら確定か取りやめにする
fn editor_result(ui: &egui::Ui, ed: &mut Editing, r: &egui::Response, font: &FontId) -> Option<Act> {
    // 打ち直し始めたら、確定できなかった理由は消す
    if r.changed() {
        ed.err = None;
    }
    paint_editor_note(ui, ed, r.rect, font);
    // 入力の決まりは、欄にマウスを乗せたときだけ出す (理由を出している間は重ならないよう出さない)
    if ed.err.is_none() {
        let tip = if ed.raw {
            "エスケープの形のまま編集しています (\\n は改行、\\t はタブ)\nEnter で確定、Esc で取りやめ"
        } else if ed.field == Field::Value {
            "Enter で確定、Shift+Enter で改行、Tab でタブ、Esc で取りやめ\n\
             数値・true・false・null のほかは文字列になります (数字を文字列にするなら \"123\")"
        } else {
            "Enter で確定、Esc で取りやめ"
        };
        r.clone().on_hover_text(tip);
    }
    if r.lost_focus() {
        let (enter, esc) = ui.input(|i| (i.key_pressed(egui::Key::Enter), i.key_pressed(egui::Key::Escape)));
        return Some(if esc { Act::Cancel } else { Act::Commit { blur: !enter } });
    }
    None
}

/// 行ごとの原文の範囲と縦位置。範囲は行の書き始めから、開いているなら最初の子の書き始め、
/// 閉じているなら値の終わりまで (前順なので、範囲は前の行より後ろになる)
fn row_blocks(doc: &JsonDoc, rows: &[Row], row_h: f32) -> Vec<BlockPos> {
    let mut blocks = Vec::with_capacity(rows.len());
    let mut prev_end = 0usize;
    for (i, r) in rows.iter().enumerate() {
        let range = match *r {
            Row::Node(n) => {
                let start = doc.head(n).max(prev_end);
                let end = match rows.get(i + 1) {
                    Some(Row::Node(m)) if doc.nodes[*m as usize].parent == n => doc.head(*m),
                    // 子の先頭を省いた: 開き括弧までにする (省いた子は、次の印の行が受け持つ)
                    Some(Row::Skipped { parent, .. }) if *parent == n => doc.nodes[n as usize].start as usize + 1,
                    _ => doc.nodes[n as usize].end as usize,
                };
                start..end.max(start)
            }
            Row::More { .. } => prev_end..prev_end,
            Row::Skipped { first, .. } => prev_end..doc.head(first).max(prev_end),
        };
        prev_end = range.end;
        blocks.push((range, i as f32 * row_h, (i + 1) as f32 * row_h));
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(s: &str) -> (JsonDoc, Vec<u64>, String) {
        let d = parse::parse(s, Opts::default()).unwrap();
        let ids = node_ids(&d, s);
        (d, ids, s.to_string())
    }

    #[test]
    fn tree_shape_follows_open_state() {
        let src = r#"{"a": {"b": [1, {"c": 2}]}, "e": [], "f": 1}"#;
        let (d, ids, _) = parsed(src);
        let mut st = TreeState::default();
        assert_eq!(tree_shape(&d, &ids, &st), (false, false), "既定は深さ 2 まで開く");
        st.depth_default = u32::MAX;
        assert_eq!(tree_shape(&d, &ids, &st), (true, false));
        st.depth_default = 1;
        assert_eq!(tree_shape(&d, &ids, &st), (false, true));
        let small = r#"{"a": [1], "b": 2}"#;
        let (d, ids, _) = parsed(small);
        assert_eq!(tree_shape(&d, &ids, &TreeState::default()), (true, false), "小さいファイルは開いた直後にすべて開いている");
    }

    /// パス (`$.a`) のノードの識別子 (同じ名前のキーなら最初のもの)
    fn id_of(d: &JsonDoc, ids: &[u64], s: &str, path: &str) -> u64 {
        let n = (0..d.nodes.len() as u32).find(|&n| path_string(&segs_of(d, s, n)) == path).unwrap();
        ids[n as usize]
    }

    #[test]
    fn default_rows_open_two_levels() {
        let (d, ids, _) = parsed(r#"{"a": {"b": {"c": 1}}, "d": [1, 2]}"#);
        let st = TreeState::default();
        // 根, a, b (a の子。b 自体は深さ 2 なので閉じている), d, 1, 2
        assert_eq!(build_rows(&d, &ids, &st).len(), 6);
    }

    #[test]
    fn toggles_and_expand_all() {
        let (d, ids, s) = parsed(r#"{"a": {"b": {"c": 1}}, "d": [1, 2]}"#);
        let mut st = TreeState::default();
        st.set_open(1, id_of(&d, &ids, &s, "$.d"), false);
        assert_eq!(build_rows(&d, &ids, &st).len(), 4);
        st.set_open(2, id_of(&d, &ids, &s, "$.a.b"), true);
        assert_eq!(build_rows(&d, &ids, &st).len(), 5);
        // すべて展開
        st.depth_default = u32::MAX;
        st.toggled.clear();
        assert_eq!(build_rows(&d, &ids, &st).len(), d.nodes.len());
        // すべてたたむ (根だけ開く)
        st.depth_default = 1;
        assert_eq!(build_rows(&d, &ids, &st).len(), 3);
    }

    #[test]
    fn many_children_are_paged() {
        let s = format!("[{}]", vec!["0"; 2500].join(","));
        let (d, ids, _) = parsed(&s);
        let mut st = TreeState::default();
        let rows = build_rows(&d, &ids, &st);
        assert_eq!(rows.len(), 1 + CHILD_PAGE as usize + 1);
        assert_eq!(rows.last(), Some(&Row::More { parent: 0, shown: CHILD_PAGE }));
        st.limits.insert(ids[0], CHILD_PAGE * 3);
        assert_eq!(build_rows(&d, &ids, &st).len(), 1 + 2500, "全部出たら続きの行は無い");
    }

    #[test]
    fn ids_tell_duplicate_keys_apart_and_follow_edits() {
        let (d, ids, _) = parsed(r#"{"a": [1], "a": [2], "b": {"a": [3]}}"#);
        let mut uniq = ids.clone();
        uniq.sort_unstable();
        uniq.dedup();
        assert_eq!(uniq.len(), ids.len(), "同じ名前のキーも、別の場所の同じ名前も別の識別子");
        // 2 つ目の a だけを閉じる
        let mut st = TreeState::default();
        let a2 = d.children(0).nth(1).unwrap();
        st.set_open(1, ids[a2 as usize], false);
        // 根, a, 1, a(閉), b, a(b の中。深さ 2 で閉)
        assert_eq!(build_rows(&d, &ids, &st).len(), 6);
        // 前にメンバーを足しても、同じ所は同じ識別子
        let (d2, ids2, _) = parsed(r#"{"z": 0, "a": [1], "a": [2], "b": {"a": [3]}}"#);
        assert_eq!(ids2[d2.children(0).nth(2).unwrap() as usize], ids[a2 as usize]);
        // 対になっていないサロゲートのキーは、別のキーとして数える (前のメンバーを消しても同じ識別子)
        let (da, ia, _) = parsed(r#"{"\uD800": [1], "\uD801": [2]}"#);
        let (db, ib, _) = parsed(r#"{"\uD801": [2]}"#);
        assert_eq!(ia[da.children(0).nth(1).unwrap() as usize], ib[db.children(0).next().unwrap() as usize]);
        // エスケープで書いたキーも、戻した文字で比べる
        let (d3, ids3, _) = parsed(r#"{"\u0061": [1], "a": [2], "b": {"a": [3]}}"#);
        assert_eq!(ids3[d3.children(0).nth(1).unwrap() as usize], ids[a2 as usize]);
    }

    #[test]
    fn refresh_waits_for_idle_and_keeps_last_tree() {
        let mut v = JsonView::default();
        assert_eq!(v.refresh("[1]", 1, 0.0, false, false), None, "最初はすぐ解析する");
        assert!(v.parsed.is_some());
        assert!(v.refresh("[1,", 2, 0.05, false, false).is_some(), "入力の途中は待つ");
        assert_eq!(v.refresh("[1,", 2, 0.5, false, false), None);
        let e = v.error().unwrap();
        assert_eq!((e.line, e.col), (1, 4));
        assert_eq!(v.parsed.as_ref().unwrap().rev, 1, "前に読めたツリーを残す");
        assert_eq!(v.refresh("[1,2]", 3, 0.5, false, false), None);
        assert!(v.error().is_none());
        // コメントの扱いが変わったら (保存先の拡張子が変わった) 同じ版でも解析し直す
        v.refresh("[1]//c", 4, 1.0, false, false);
        assert!(v.error().is_some());
        v.refresh("[1]//c", 4, 1.0, true, false);
        assert!(v.error().is_none());
        v.forget();
        assert!(v.parsed.is_none());
    }

    /// 別のスレッドの解析が終わるまで待つ
    fn wait_job(v: &mut JsonView) {
        let t0 = std::time::Instant::now();
        while v.job.is_some() {
            assert!(t0.elapsed().as_secs() < 60, "終わらない");
            std::thread::sleep(std::time::Duration::from_millis(5));
            v.poll_job();
        }
    }

    /// `AUTO_MAX_BYTES` を超える (値の数は上限より少ない) 本文
    fn huge_text() -> String {
        let item = format!("\"{}\",", "x".repeat(100));
        format!("[{}0]", item.repeat(AUTO_MAX_BYTES / item.len() + 1))
    }

    #[test]
    fn big_text_needs_button() {
        let mut v = JsonView::default();
        let big = huge_text();
        assert_eq!(v.refresh(&big, 1, 9.0, false, false), None);
        assert!(v.parsed.is_none() && v.job.is_none(), "とても大きいものは自動では解析しない");
        // ボタン: 別のスレッドで解析する
        assert!(v.refresh(&big, 1, 0.0, false, true).is_some());
        wait_job(&mut v);
        assert!(v.parsed.is_some());
        // 値が多すぎるときは、ツリーを作らずに理由を出す (書き方の誤りではないので、波線は引かない)
        let many = format!("[{}0]", "0,".repeat(MAX_TREE_NODES));
        v.refresh(&many, 2, 0.0, false, true);
        wait_job(&mut v);
        let e = v.error.as_ref().expect("理由を出す");
        assert!(e.msg.contains("ツリーにできません"), "{}", e.msg);
        assert!(v.errors_at(2, false).is_empty());
        // ソースだけの表示の誤りの確かめには、上限を付けない
        while v.check(&many, 3, 9.0, false).is_some() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(v.error.is_none());
    }

    #[test]
    fn selection_survives_reparse() {
        let mut v = JsonView::default();
        v.refresh(r#"{"a": 1, "b": [true]}"#, 1, 1.0, false, false);
        let p = v.parsed.as_ref().unwrap();
        let b = p.doc.children(0).nth(1).unwrap();
        let t = p.doc.children(b).next().unwrap();
        let mut out = Out::default();
        let ctx = egui::Context::default();
        v.apply(&ctx, Act::Select(t), &mut out, true);
        assert_eq!(v.st.selected.as_ref().unwrap().1, "$.b[0]");
        assert_eq!(out.select, Some(r#"{"a": 1, "b": ["#.len()));
        // 前に要素を足しても、同じ所を選んだまま
        v.refresh(r#"{"z": 0, "a": 1, "b": [true]}"#, 2, 1.0, false, false);
        let p = v.parsed.as_ref().unwrap();
        let n = v.st.sel_node.unwrap();
        assert_eq!(&p.src[p.doc.nodes[n as usize].span()], "true");
        // メンバーを選ぶと、キーの先頭へ移る
        let a = p.doc.children(0).nth(1).unwrap();
        v.apply(&ctx, Act::Select(a), &mut out, true);
        assert_eq!(out.select, Some(r#"{"z": 0, "#.len()));
        // ツリーが今の本文のものでなければ、選ぶだけでソースの位置へは移らない
        let mut out = Out::default();
        v.apply(&ctx, Act::Select(n), &mut out, false);
        v.apply(&ctx, Act::Reveal(n), &mut out, false);
        assert_eq!((out.select, out.reveal), (None, None));
        assert_eq!(v.st.sel_node, Some(n));
    }

    #[test]
    fn subtree_open_close() {
        let mut v = JsonView::default();
        v.refresh(r#"{"a": {"b": {"c": {"d": 1}}}, "e": [1]}"#, 1, 1.0, false, false);
        let a = v.parsed.as_ref().unwrap().doc.children(0).next().unwrap();
        let ctx = egui::Context::default();
        let mut out = Out::default();
        v.apply(&ctx, Act::Subtree(a, true), &mut out, true);
        let p = v.parsed.as_ref().unwrap();
        // 根, a, b, c, d, e, 1
        assert_eq!(build_rows(&p.doc, &p.ids, &v.st).len(), 7);
        v.apply(&ctx, Act::Subtree(a, false), &mut out, true);
        let p = v.parsed.as_ref().unwrap();
        // 根, a, e, 1
        assert_eq!(build_rows(&p.doc, &p.ids, &v.st).len(), 4);
    }

    /// 深い入れ子でも、識別子を作る・この下をすべて展開する・行を作るのが、深さの 2 乗にならない
    #[test]
    fn deep_nesting_subtree_is_linear() {
        let n = 200_000;
        let s = "[".repeat(n) + &"]".repeat(n);
        let mut v = JsonView::default();
        let t0 = std::time::Instant::now();
        v.refresh(&s, 1, 1.0, false, false);
        let ctx = egui::Context::default();
        let mut out = Out::default();
        v.apply(&ctx, Act::Subtree(0, true), &mut out, true);
        let p = v.parsed.as_ref().unwrap();
        assert_eq!(build_rows(&p.doc, &p.ids, &v.st).len(), n);
        v.apply(&ctx, Act::Subtree(0, false), &mut out, true);
        assert!(t0.elapsed().as_secs() < 20, "{:?}", t0.elapsed());
    }

    /// 検索: キーと値 (表示の文字) を探す。オブジェクト・配列の値・配列の番号は探さない
    /// プレビューの置換: キー・文字列の値は表示の文字で替えて書き直す。数などは正しい値になるときだけ
    #[test]
    fn replace_keys_and_values() {
        let all = |s: &str, q: &str, repl: &str| {
            let mut v = JsonView::default();
            v.refresh(s, 1, 1.0, false, false);
            v.replace_hits(1, false, None, q, false, repl, usize::MAX).unwrap()
        };
        let r = all(r#"{"abc": "x abc", "n": 12, "t": true, "e": "a\"abc\nabc"}"#, "abc", "q\"");
        assert_eq!(r.text, r#"{"q\"": "x q\"", "n": 12, "t": true, "e": "a\"q\"\nq\""}"#);
        assert_eq!((r.done, r.failed), (4, 0));
        // 数: 正しい数になるときだけ
        let r = all(r#"{"a": 12, "b": 312}"#, "1", "9");
        assert_eq!(r.text, r#"{"a": 92, "b": 392}"#);
        let r = all(r#"{"a": 12}"#, "1", "x");
        assert_eq!((r.text.as_str(), r.done, r.failed), (r#"{"a": 12}"#, 0, 1));
        let r = all(r#"[true]"#, "true", "false");
        assert_eq!(r.text, "[false]");
        // 改行 (表示は ↵) を含む一致・\r は直後の文字と一緒に
        let r = all(r#"["a\r\nb"]"#, "a↵b", "c");
        assert_eq!(r.text, r#"["c"]"#);
        // 1 件だけ・古い一致は置き換えない
        let mut v = JsonView::default();
        let s = r#"{"k": "abc abc"}"#;
        v.refresh(s, 1, 1.0, false, false);
        let st = v.parsed.as_ref().unwrap().doc.nodes[1].start as usize;
        let one = v.replace_hits(1, false, Some((HitKey { start: st, idx: 1 }, 4..7)), "abc", false, "Z", usize::MAX).unwrap();
        assert_eq!(one.text, r#"{"k": "abc Z"}"#);
        assert_eq!(one.edit, Some((6..15, 7)));
        let stale = v.replace_hits(1, false, Some((HitKey { start: st, idx: 1 }, 1..4)), "abc", false, "Z", usize::MAX).unwrap();
        assert_eq!((stale.done, stale.failed), (0, 1));
        assert!(v.replace_hits(2, false, None, "abc", false, "Z", usize::MAX).is_none(), "版が違えば置き換えない");
        // 一致していない文字の書き方は変えない: 対になっていないサロゲート・表示に出ない \r・ほかのエスケープ
        let r = all(r#"{"\uD800a":"\uD801a"}"#, "a", "b");
        assert_eq!(r.text, r#"{"\uD800b":"\uD801b"}"#);
        let r = all(r#"["x\ry", "\u0041y"]"#, "y", "z");
        assert_eq!(r.text, r#"["x\rz", "\u0041z"]"#);
        // \r が続くときは、改行の直前のものだけを改行と一緒に替える
        let r = all(r#"["x\r\r\ny"]"#, "\u{21b5}", "Z");
        assert_eq!(r.text, r#"["x\rZy"]"#);
        let r = all(r#"["x\r\r\ny"]"#, "x\u{21b5}", "Z");
        assert_eq!((r.text.as_str(), r.failed), (r#"["x\r\r\ny"]"#, 1));
        // 表示が同じ文字への置換 (↵・⇥) は、原文を変えない
        let r = all(r#"["a\r\nb", "a\tb"]"#, "\u{21b5}", "\u{21b5}");
        assert_eq!(r.text, r#"["a\r\nb", "a\tb"]"#);
        let r = all(r#"["a\tb"]"#, "\u{21e5}", "\u{21e5}");
        assert_eq!(r.text, r#"["a\tb"]"#);
        // 一致の途中の \r は消さない (その一致は置き換えない)。CRLF は改行と一緒に替える
        let r = all(r#"["x\ry"]"#, "xy", "xy");
        assert_eq!((r.text.as_str(), r.done), (r#"["x\ry"]"#, 1));
        let r = all(r#"["x\ry"]"#, "xy", "Q");
        assert_eq!((r.text.as_str(), r.failed), (r#"["x\ry"]"#, 1));
        let r = all(r#"["a\r\nb"]"#, "\u{21b5}", "");
        assert_eq!(r.text, r#"["ab"]"#);
        // 同じ文字への置換は、書き方 (エスケープ) を変えない
        let r = all(r#"["\u0061"]"#, "a", "a");
        assert_eq!((r.text.as_str(), r.done), (r#"["\u0061"]"#, 1));
        // 長い数のすべて置換も速い
        let big = format!("[{}]", "1".repeat(40000));
        let t0 = std::time::Instant::now();
        let r = all(&big, "1", "2");
        assert_eq!(r.done, 40000);
        assert!(t0.elapsed().as_secs_f64() < 1.0, "{:?}", t0.elapsed());
        // 1 件の置換でも、後ろの部分まで含めて大きさの上限を確かめる
        let mut v2 = JsonView::default();
        v2.refresh(r#"["a","tail"]"#, 1, 1.0, false, false);
        let st2 = v2.parsed.as_ref().unwrap().doc.nodes[1].start as usize;
        let r = v2.replace_hits(1, false, Some((HitKey { start: st2, idx: 1 }, 0..1)), "a", false, "1234567", 13).unwrap();
        assert!(r.too_large);
        // 読み方が変わって誤りになった本文 (.jsonc を .json にした) では、前のツリーで置き換えない
        let mut v3 = JsonView::default();
        let jc = "{\n  // c\n  \"name\": \"abc\",\n}";
        v3.refresh(jc, 1, 1.0, true, false);
        assert!(v3.tree_current(1, true));
        assert!(v3.replace_hits(1, true, None, "abc", false, "x", usize::MAX).is_some());
        v3.refresh(jc, 1, 1.0, false, false);
        assert!(!v3.tree_current(1, false));
        assert!(v3.replace_hits(1, false, None, "abc", false, "x", usize::MAX).is_none());
        assert!(v3.error_at(1, false).is_some_and(|e| e.syntax));
        assert!(!v3.tree_coming(1, false, jc.len()), "ツリーは来ない (F3 を待たない)");
        // ソースだけの表示で誤りを見るためだけに解析した後は、ツリーはこれから作る (F3 を待つ)
        let mut v4 = JsonView::default();
        v4.check("[1]", 1, 1.0, false);
        assert!(v4.tree_coming(1, false, 3));
        // 数を、先頭に BOM の付いた文字にする置き換えはしない
        let r = all("[1]", "1", "\u{feff}2");
        assert_eq!((r.text.as_str(), r.done, r.failed), ("[1]", 0, 1));
        // 大きさの上限: 全文を作らずに断る
        let mut v = JsonView::default();
        v.refresh(r#"["aaaa"]"#, 1, 1.0, false, false);
        let r = v.replace_hits(1, false, None, "a", false, "0123456789", 30).unwrap();
        assert!(r.too_large);
        assert!(r.text.is_empty(), "上限超過では入力文書の複製も返さない");
        // 一致が無ければ、巨大な置換語を JSON 文字列にエンコードしない
        let large_repl = "\0".repeat(100_000);
        let r = v.replace_hits(1, false, None, "absent", false, &large_repl, 128 * 1024).unwrap();
        assert!(!r.too_large);
        assert_eq!(r.text, r#"["aaaa"]"#);
        // エンコード後の置換語だけで上限を超えるときは、エンコード文字列を作らない
        let r = v.replace_hits(1, false, None, "a", false, &large_repl, 128 * 1024).unwrap();
        assert!(r.too_large);
        assert!(r.text.is_empty());
    }

    #[test]
    fn search_finds_keys_and_values() {
        let s = r#"{"Abc": "xabc", "n": [1, "a\nabc", {"abc": true}], "k\"abc": 12.5, "t": "日本abc"}"#;
        let mut v = JsonView::default();
        v.refresh(s, 1, 1.0, false, false);
        let p = v.parsed.as_ref().unwrap();
        let text = |h: &TreeHit| {
            let mut out = String::new();
            with_text(&p.doc, &p.src, h.node, h.field, |t| out = t.chars().skip(h.pos.start).take(h.pos.len()).collect());
            out
        };
        let (hits, capped) = search_tree(&p.doc, &p.src, "abc", false, 100);
        assert!(!capped);
        let got: Vec<(u8, String)> = hits.iter().map(|h| (h.field, text(h))).collect();
        assert_eq!(
            got,
            [(0, "Abc"), (1, "abc"), (1, "abc"), (0, "abc"), (0, "abc"), (1, "abc")].map(|(f, t)| (f, t.to_owned())),
            "{hits:?}"
        );
        // 文字位置は表示の文字のもの (逆斜線は戻し、改行は記号 1 文字)
        assert_eq!(hits[2].pos, 2..5, "a↵abc");
        assert_eq!(hits[3].pos, 0..3);
        assert_eq!(hits[4].pos, 2..5, "k\"abc");
        assert_eq!(hits[5].pos, 2..5, "日本abc");
        // 大文字小文字を区別する
        assert_eq!(search_tree(&p.doc, &p.src, "abc", true, 100).0.len(), 5);
        // 数・true も探す。ノードの順
        let (h, _) = search_tree(&p.doc, &p.src, "1", false, 100);
        assert_eq!(h.iter().map(|h| (h.field, text(h))).collect::<Vec<_>>(), [(1, "1".to_owned()), (1, "1".to_owned())]);
        assert_eq!(search_tree(&p.doc, &p.src, "true", false, 100).0.len(), 1);
        // 打ち切り
        let (h, capped) = search_tree(&p.doc, &p.src, "abc", false, 3);
        assert_eq!((h.len(), capped), (3, true));
        assert!(search_tree(&p.doc, &p.src, "", false, 100).0.is_empty());
    }

    #[test]
    fn replace_budget_and_nonmatching_fields() {
        assert!(key_work_fits(100, 5, 300));
        assert!(!key_work_fits(100, 80, 300));
        let breaks = r#"["\n\n\n\n"]"#;
        let (doc, _, _) = parsed(breaks);
        assert_eq!(replace_tree(&doc, breaks, None, "↵↵↵↵", true, "b", 64).text, r#"["b"]"#);
        let repl: String = (0u8..32).map(char::from).collect::<String>() + "あ\\\"";
        let expected = edit::encode_str(&repl);
        assert_eq!(encoded_str_len(&repl, expected.len() - 1), None);
        assert_eq!(encoded_str_len(&repl, expected.len()), Some(expected.len()));
        assert_eq!(encode_replacement(&repl, expected.len()).unwrap(), expected);
        let src = format!(r#"[{}{{"kk":"kk"}},8]"#, "7,".repeat(300));
        let (doc, _, _) = parsed(&src);
        let result = replace_tree(&doc, &src, None, "KK", false, "x", src.len() + 2);
        assert_eq!(result.text, src.replace("kk", "x"));
        assert_eq!(result.done, 2);
        assert!(replace_tree(&doc, &src, None, "kk", true, &repl, src.len() + 20).too_large);
    }

    #[test]
    fn escaped_search_and_replace_cross_windows_without_match_lists() {
        let count = 70_000;
        let source = format!(r#"["{}"]"#, r"\u0061".repeat(count));
        let mut view = JsonView::default();
        view.refresh(&source, 1, 1.0, false, false);
        let p = view.parsed.as_ref().unwrap();
        let (hits, capped) = search_tree(&p.doc, &p.src, "aaa", true, count);
        assert!(!capped);
        assert_eq!(hits.len(), count / 3);
        assert_eq!(hits[0].pos, 0..3);
        assert_eq!(hits[1].pos, 3..6, "窓の重なりで既出一致を再出力しない");
        assert_eq!(hits.last().unwrap().pos, 69_996..69_999);

        let unicode_src = format!(r#"["{}i\u0307"]"#, "x".repeat(65_535));
        let (unicode, _, _) = parsed(&unicode_src);
        let (unicode_hits, capped) = search_tree(&unicode, &unicode_src, "İ", false, 10);
        assert!(!capped);
        assert_eq!(unicode_hits.len(), 1);
        assert_eq!(unicode_hits[0].pos, 65_535..65_537, "畳み込みで 1 文字が 2 文字になる一致も境界をまたぐ");

        let replaced = view.replace_hits(1, false, None, "a", true, "b", source.len() + count).unwrap();
        assert_eq!(replaced.done, count);
        assert_eq!(replaced.text, format!(r#"["{}"]"#, "b".repeat(count)));
    }

    /// 行を組んだ文字の中の、キー・値の位置 (色付けの位置)
    #[test]
    fn row_spans_match_the_row() {
        let long = "y".repeat(PREVIEW_CHARS + 5);
        let s = format!(r#"{{"ke\ny": "va", "a": [7, "{long}"], "{long}": null}}"#);
        let mut v = JsonView::default();
        v.refresh(&s, 1, 1.0, false, false);
        let p = v.parsed.as_ref().unwrap();
        let ctx = egui::Context::default();
        let mut pal = None;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| pal = Some(super::pal(ui)));
        });
        let pal = pal.unwrap();
        let font = FontId::monospace(14.0);
        for n in 1..p.doc.nodes.len() as u32 {
            let text = row_job(&p.doc, &p.src, n, &font, &pal, None).text;
            let chars: Vec<char> = text.chars().collect();
            let (km, vm) = row_maps(&p.doc, &p.src, n, None);
            let (kl, vs, vl) = (km.to, vm.base, vm.to);
            let mut key = String::new();
            with_text(&p.doc, &p.src, n, 0, |t| key = t.chars().take(kl).collect());
            assert_eq!(chars[..kl].iter().collect::<String>(), key, "{text}");
            let mut val = String::new();
            with_text(&p.doc, &p.src, n, 1, |t| val = t.chars().take(vl).collect());
            assert_eq!(chars[vs..vs + vl].iter().collect::<String>(), val, "{text}");
        }
    }

    /// 検索の今の一致へ移る: たたまれた所の値なら親を開き、その行へスクロールする。一致の位置は上から順
    #[test]
    fn find_reveals_current_hit() {
        let items = (0..3000).map(|i| format!("{{\"i\": {i}}}")).collect::<Vec<_>>().join(",");
        let s = format!("{{\"a\": {{\"b\": [{items}]}}}}");
        let ctx = egui::Context::default();
        let mut v = JsonView { st: TreeState { depth_default: 1, ..TreeState::default() }, ..JsonView::default() };
        let run = |v: &mut JsonView, find: Option<PreviewFind>| {
            let mut out = Out::default();
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let inp = Input {
                        text: &s,
                        rev: 1,
                        idle_secs: 1.0,
                        lenient: false,
                        font_size: 14.0,
                        salt: egui::Id::new("t"),
                        caret: None,
                        set_scroll_y: None,
                        find: find.clone(),
                    };
                    out = v.show(ui, &inp);
                });
            });
            out
        };
        let f = PreviewFind { query: "2500".into(), case_sensitive: false, current: None, scroll_to_current: false, paint: true, only_current: false };
        let out = run(&mut v, Some(f.clone()));
        assert_eq!(out.find_hits.len(), 1, "たたまれた所の一致も数える");
        assert!(!out.find_capped);
        let h = out.find_hits[0].clone();
        assert_eq!(h.key.idx, 1, "値の一致");
        assert_eq!(&s[h.key.start..h.key.start + 4], "2500");
        // 今の一致へ移る
        let f2 = PreviewFind { current: Some((h.key, h.pos.clone())), scroll_to_current: true, ..f.clone() };
        let out = run(&mut v, Some(f2));
        let p = v.parsed.as_ref().unwrap();
        let n = p.doc.node_at(h.key.start).unwrap();
        let rows = &v.st.rows.as_ref().unwrap().2;
        let i = rows.iter().position(|r| *r == Row::Node(n)).expect("開いて、行がある");
        let rh = ctx.fonts(|f| f.row_height(&FontId::monospace(14.0))) + 4.0;
        let snap = out.snap.unwrap();
        let y = i as f32 * rh;
        assert!(y >= snap.off && y + rh <= snap.off + snap.view_h, "見える所へスクロールした ({y}, {})", snap.off);
        assert_eq!(out.find_hits[0].top, y, "一致の位置はその行");
        assert!(v.st.sel_node.is_none(), "選択は変えない");
        // 一致の文字は、透けない背景の上に描き直す
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
            ..Default::default()
        };
        let full = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let inp = Input {
                    text: &s,
                    rev: 1,
                    idle_secs: 1.0,
                    lenient: false,
                    font_size: 14.0,
                    salt: egui::Id::new("t"),
                    caret: None,
                    set_scroll_y: None,
                    find: Some(f.clone()),
                };
                v.show(ui, &inp);
            });
        });
        let over: Vec<&egui::epaint::TextShape> = full
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Text(t) if t.fallback_color == crate::MATCH_TEXT => Some(t),
                _ => None,
            })
            .collect();
        assert_eq!(over.len(), 1, "見えている一致の文字を描き直す");
        // 重ねる塊は、一致の文字 (「2500」の 4 文字) だけを持つ (行全体を描き直さない)
        let n: usize = over[0].galley.rows.iter().map(|r| r.visuals.mesh.vertices.len()).sum();
        assert_eq!(n, 4 * 4);
        // 検索しないとき (検索バーが閉じている) は一致を出さない
        assert!(run(&mut v, None).find_hits.is_empty());
        // 多すぎるときは打ち切る
        let many = PreviewFind { query: "i".into(), ..f };
        let out = run(&mut v, Some(many));
        assert_eq!(out.find_hits.len(), 3000);
        let tops: Vec<f32> = out.find_hits.iter().map(|h| h.top).collect();
        assert!(tops.windows(2).all(|w| w[0] <= w[1]), "上から順");
    }

    /// ソースのカーソルの場所を選び、親を開き、子の続きの先なら件数を増やす
    #[test]
    fn caret_reveals_the_value() {
        let items = (0..2500)
            .map(|i| format!("{{\"i\": {i}}}"))
            .collect::<Vec<_>>()
            .join(",");
        let s = format!("{{\"a\": {{\"b\": {{\"c\": [{items}]}}}}}}");
        let mut v = JsonView {
            st: TreeState {
                depth_default: 1,
                ..TreeState::default()
            },
            ..JsonView::default()
        };
        v.refresh(&s, 1, 1.0, false, false);
        let byte = s.find("\"i\": 2100").unwrap();
        v.reveal_at(byte);
        let p = v.parsed.as_ref().unwrap();
        let n = v.st.sel_node.unwrap();
        assert_eq!(
            &p.src[p.doc.head(n)..p.doc.nodes[n as usize].end as usize],
            "\"i\": 2100"
        );
        assert_eq!(v.st.selected.as_ref().unwrap().1, "$.a.b.c[2100].i");
        let rows = build_rows(&p.doc, &p.ids, &v.st);
        assert!(rows.contains(&Row::Node(n)), "見える行の中にある");
        // 子の続きは 3,000 件まで出す (2,100 番目を含む)
        let c = p.doc.nodes[n as usize].parent;
        let arr = p.doc.nodes[c as usize].parent;
        assert_eq!(v.st.limit(p.ids[arr as usize]), 3000);
        // 離れているので、前の 2,000 件は並べずに省く
        assert_eq!(v.st.skip(p.ids[arr as usize]), 2000);
        assert!(rows.iter().any(|r| matches!(r, Row::Skipped { skipped: 2000, .. })));
    }

    /// 本文より古いツリーは、しばらく古いままのときだけ薄く描く (短い解析の間はちらつかない)
    #[test]
    fn stale_tree_fades_late() {
        let ctx = egui::Context::default();
        let mut v = JsonView::default();
        let run = |v: &mut JsonView, text: &str, rev: u64, time: f64| {
            let raw = egui::RawInput {
                time: Some(time),
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let inp = Input {
                        text,
                        rev,
                        idle_secs: 0.0,
                        lenient: false,
                        font_size: 14.0,
                        salt: egui::Id::new("t"),
                        caret: None,
                        set_scroll_y: None,
                        find: None,
                    };
                    v.show(ui, &inp);
                });
            });
        };
        run(&mut v, "[1]", 1, 0.0);
        assert_eq!(v.stale_since, None);
        // 打っている間 (解析を待っている): 古くなった時刻を覚える
        run(&mut v, "[12]", 2, 1.0);
        run(&mut v, "[123]", 3, 1.3);
        assert_eq!(v.stale_since, Some(1.0), "古くなったのは最初の 1 回目");
        // 追いついたら忘れる
        v.refresh("[123]", 3, f64::INFINITY, false, true);
        run(&mut v, "[123]", 3, 2.0);
        assert_eq!(v.stale_since, None);
    }

    #[test]
    fn opening_editor_keeps_scroll() {
        let s = format!("[{}]", (0..300).map(|i| format!("{{\"k\": \"v{i}\"}}")).collect::<Vec<_>>().join(", "));
        let ctx = egui::Context::default();
        let mut v = JsonView::default();
        let mut offs = Vec::new();
        let run = |v: &mut JsonView, set: Option<f32>, evs: Vec<egui::Event>| {
            let mut off = 0.0;
            let inp_ev = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
                events: evs,
                ..Default::default()
            };
            let _ = ctx.run(inp_ev, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let inp = Input {
                        text: &s,
                        rev: 1,
                        idle_secs: 1.0,
                        lenient: false,
                        font_size: 14.0,
                        salt: egui::Id::new("t"),
                        caret: None,
                        set_scroll_y: set,
                        find: None,
                    };
                    let out = v.show(ui, &inp);
                    off = out.snap.map_or(-1.0, |s| s.off);
                });
            });
            off
        };
        offs.push(run(&mut v, None, vec![]));
        offs.push(run(&mut v, Some(2000.0), vec![]));
        offs.push(run(&mut v, None, vec![]));
        // 見えている行 (上から 5 行目あたり) の値を選んで入力欄を開く
        // 2000 px 付近の行 (見えている) と、その 900 px 下の行 (見えていない) の値
        let rh = ctx.fonts(|f| f.row_height(&FontId::monospace(14.0))) + 4.0;
        let (n, m) = {
            let p = v.parsed.as_ref().unwrap();
            let rows = &v.st.rows.as_ref().unwrap().2;
            let value_at = |y: f32| {
                let Row::Node(n) = rows[(y / rh) as usize] else { panic!() };
                if p.doc.nodes[n as usize].kind.is_container() { p.doc.nodes[n as usize].first_child } else { n }
            };
            (value_at(2000.0 + 5.0 * rh), value_at(2900.0))
        };
        v.st.sel_node = Some(n);
        v.open_editor(Field::Value);
        for _ in 0..4 {
            offs.push(run(&mut v, None, vec![]));
        }
        assert!(v.is_editing());
        assert!(offs[2..].iter().all(|&o| o == 2000.0), "見えている行の入力欄を開いても、スクロールしない: {offs:?}");
        // 見えていない行なら、見える所までスクロールする
        v.editing = None;
        v.st.sel_node = Some(m);
        v.open_editor(Field::Value);
        let o = run(&mut v, None, vec![]);
        assert!(o > 2000.0 && o < 2900.0, "{o}");
    }

    #[test]
    fn far_children_are_windowed() {
        let s = format!("[{}]", vec!["7"; 50_000].join(","));
        let mut v = JsonView::default();
        v.refresh(&s, 1, 1.0, false, false);
        // 末尾の値を見せても、そこまでの子をすべては並べない
        v.reveal_at(s.len() - 2);
        let p = v.parsed.as_ref().unwrap();
        let rows = build_rows(&p.doc, &p.ids, &v.st);
        assert!(rows.len() <= 2 + CHILD_PAGE as usize, "{}", rows.len());
        let n = v.st.sel_node.unwrap();
        assert_eq!(p.doc.nodes[n as usize].index, 49_999);
        assert!(rows.contains(&Row::Node(n)));
        let Row::Node(first) = rows[2] else { panic!("省いた印の次は子") };
        assert_eq!(rows[1], Row::Skipped { parent: 0, skipped: 49_000, first });
        assert_eq!(p.doc.nodes[first as usize].index, 49_000);
        // 位置の表: 省いた印の行は、省いた子の範囲を受け持つ (前から順)
        let blocks = row_blocks(&p.doc, &rows, 10.0);
        assert!(blocks.windows(2).all(|w| w[0].0.end <= w[1].0.start));
        assert_eq!(blocks[0].0, 0..1);
        // すぐ前の値は、範囲を広げて見せる
        let root = p.ids[0];
        assert!(v.st.show_child(root, 48_500));
        assert_eq!((v.st.skip(root), v.st.limit(root)), (48_000, 50_000));
        // 前の区切りも出す・続きを出す
        let ctx = egui::Context::default();
        let mut out = Out::default();
        v.apply(&ctx, Act::Less(0), &mut out, true);
        assert_eq!(v.st.skip(root), 47_000);
        // 先頭の近くへ戻ったら、先頭の区切りだけ
        assert!(v.st.show_child(root, 3));
        assert_eq!((v.st.skip(root), v.st.limit(root)), (0, CHILD_PAGE));
        assert!(v.st.skips.is_empty() && v.st.limits.is_empty());
    }

    #[test]
    fn source_only_check_keeps_no_tree() {
        let mut v = JsonView::default();
        v.refresh("[1, 2]", 1, 1.0, false, false);
        assert!(v.parsed.is_some());
        // ソースだけの表示: 誤りだけ調べ、ツリーは手放す
        assert_eq!(v.check("[1, 2, 3]", 2, 1.0, false), None);
        assert!(v.parsed.is_none());
        assert!(v.errors_at(2, false).is_empty());
        assert_eq!(v.check("[1, /*c*/ 2]", 3, 1.0, false), None);
        assert_eq!(v.errors_at(3, false), &[4]);
        // ツリーを出したら、同じ版でもツリーを作る
        v.check("[1]", 4, 1.0, false);
        assert!(v.parsed.is_none());
        v.refresh("[1]", 4, 1.0, false, false);
        assert!(v.parsed.is_some());
    }

    #[test]
    fn large_text_is_parsed_in_background() {
        let s = format!("[{}0]", "1,".repeat(BG_MIN_BYTES / 2 + 1));
        let mut v = JsonView::default();
        assert_eq!(v.refresh(&s, 1, 1.0, false, false), Some(POLL_SECS), "別のスレッドで解析を始めた");
        assert!(v.parsed.is_none() && v.job.is_some());
        let t0 = std::time::Instant::now();
        while v.refresh(&s, 1, 1.0, false, false).is_some() {
            assert!(t0.elapsed().as_secs() < 30, "終わらない");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(v.job.is_none());
        assert_eq!(v.parsed.as_ref().map(|p| p.rev), Some(1));
        // 書き換えた直後 (Ctrl+Z など) は、この場で解析する。途中の解析は使わない
        let s2 = format!("[{}2]", "1,".repeat(BG_MIN_BYTES / 2 + 1));
        assert!(v.refresh(&s2, 2, 1.0, false, false).is_some());
        // 書き換えた直後も別のスレッドで解析し、終わったらカーソルの値を選ぶ
        let s3 = format!("[{}3]", "1,".repeat(BG_MIN_BYTES / 2 + 1));
        v.after_edit(&s3, 3, false, s3.len() - 2);
        v.open_editor(Field::Value);
        assert!(!v.is_editing(), "解析が終わるまで開かない");
        let t0 = std::time::Instant::now();
        while v.refresh(&s3, 3, 1.0, false, false).is_some() {
            assert!(t0.elapsed().as_secs() < 30, "終わらない");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let p = v.parsed.as_ref().unwrap();
        assert_eq!(p.rev, 3);
        let n = v.st.sel_node.unwrap();
        assert_eq!(&p.src[p.doc.nodes[n as usize].start as usize..p.doc.nodes[n as usize].end as usize], "3");
        assert!(v.is_editing(), "選んでから入力欄を開く");
    }

    #[test]
    fn after_edit_skips_big_text_without_tree() {
        let mut v = JsonView::default();
        let big = huge_text();
        v.after_edit(&big, 1, false, 1);
        assert!(v.parsed.is_none() && v.tried.is_none() && v.job.is_none(), "「ツリーを更新」の前は解析しない");
        v.refresh(&big, 1, 0.0, false, true);
        wait_job(&mut v);
        v.after_edit(&big, 2, false, 1);
        wait_job(&mut v);
        assert_eq!(v.parsed.as_ref().map(|p| p.rev), Some(2), "ツリーを作った後は、すぐ作り直す");
    }

    #[test]
    fn restored_deep_input_is_visible() {
        check_restored_input("[[[[7]]]]");
    }

    #[test]
    fn restored_input_on_second_page_is_visible() {
        check_restored_input(&format!("[{}7]", "0,".repeat(1000)));
    }

    fn check_restored_input(src: &str) {
        let mut v = JsonView::default();
        let byte = src.find('7').unwrap();
        v.restore_pending(PendingSnap { byte, field: Field::Value, raw: false, stale: false, buf: "88".into() }, 1);
        v.refresh(src, 1, 1.0, false, false);
        v.bind_pending();
        let p = v.parsed.as_ref().unwrap();
        let n = p.doc.node_at(byte).unwrap();
        assert!(build_rows(&p.doc, &p.ids, &v.st).contains(&Row::Node(n)));
        assert_eq!(v.st.sel_node, Some(n));
        let ed = v.editing.as_ref().unwrap();
        assert!(ed.live(1) && ed.scroll && ed.node == n && ed.buf == "88");
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 480.0))),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let out = v.show(ui, &Input {
                    text: src, rev: 1, idle_secs: 1.0, lenient: false, font_size: 14.0,
                    salt: egui::Id::new("restore"), caret: Some(0), set_scroll_y: Some(0.0), find: None,
                });
                let snap = out.snap.unwrap();
                assert!(snap.showed_restored_input);
                let rows = &v.st.rows.as_ref().unwrap().2;
                let i = rows.iter().position(|r| *r == Row::Node(n)).unwrap();
                let rh = ctx.fonts(|f| f.row_height(&FontId::monospace(14.0))) + 4.0;
                let y = i as f32 * rh;
                assert!(y >= snap.off && y + rh <= snap.off + snap.view_h + 0.01);
            });
        });
        assert_eq!(v.st.sel_node, Some(n));
        assert!(!v.editing.unwrap().scroll);
    }

    #[test]
    fn stale_input_leaves_room_for_tree() {
        let mut v = JsonView::default();
        let buf = "入力\n".repeat(300);
        v.restore_pending(PendingSnap { byte: 0, field: Field::Value, raw: false, stale: true, buf: buf.clone() }, 1);
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 480.0))),
            ..Default::default()
        };
        let _ = egui::Context::default().run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                v.show_stale_edit(ui);
                assert!(ui.available_height() > 200.0);
            });
        });
        assert_eq!(v.editing.unwrap().buf, buf);
    }

    #[test]
    fn stale_input_explains_discard_button() {
        let mut v = JsonView::default();
        v.restore_pending(PendingSnap { byte: 0, field: Field::Value, raw: false, stale: true, buf: "12".into() }, 1);
        let msg = v.commit_pending("1", 1).unwrap_err();
        assert!(msg.contains("コピー") && msg.contains("取りやめ") && !msg.contains("Esc"));
        assert!(v.has_pending_edit());
    }

    #[test]
    fn cr_does_not_hide_hit_at_preview_limit() {
        let raw = format!(r#""{}{}hit!""#, r"\r".repeat(8), "a".repeat(PREVIEW_CHARS - 3));
        let mut v = JsonView::default();
        v.refresh(&raw, 1, 1.0, false, false);
        let p = v.parsed.as_ref().unwrap();
        let (hits, _) = search_tree(&p.doc, &raw, "hit", true, 10);
        assert!(hit_window(&p.doc, &raw, &hits[0]).is_none());
        assert!(str_preview(&raw).ends_with("hit…"));
        assert_eq!(row_maps(&p.doc, &raw, hits[0].node, None).1.to, PREVIEW_CHARS);
    }

    #[test]
    fn stale_pending_edit_is_not_dropped() {
        let mut v = JsonView::default();
        v.refresh("[1]", 1, 1.0, false, false);
        v.st.sel_node = Some(1);
        v.open_editor(Field::Value);
        v.editing.as_mut().unwrap().buf = "23".into();
        // 本文が変わった後: 黙って捨てずに、理由を返す
        assert!(v.commit_pending("[1] ", 2).is_err());
        assert!(v.has_pending_edit());
        // 同じ版なら、置き換えを返す (当てるまで入力欄は開いたまま)
        let (rev, sp) = v.commit_pending("[1]", 1).unwrap().unwrap();
        assert_eq!((rev, sp.apply_to("[1]")), (1, "[23]".to_string()));
        assert!(v.has_pending_edit());
        // 変えていなければ閉じるだけ
        v.editing.as_mut().unwrap().buf = "1".into();
        assert!(matches!(v.commit_pending("[1]", 1), Ok(None)));
        assert!(!v.is_editing());
    }

    /// 打ったままの入力欄があるとき、別の入力欄を開く・要素を操作する前に確定を試み、
    /// 確定できなければ入力を残したまま止める (黙って上書き・取りやめにしない)
    #[test]
    fn pending_input_is_settled_before_another_edit_or_op() {
        let ctx = egui::Context::default();
        let mut v = JsonView::default();
        v.after_edit("[1, 2]", 1, false, 1);
        v.open_editor(Field::Value);
        v.editing.as_mut().unwrap().buf = "\"a\"b\"".into();
        let mut out = Out::default();
        // 確定できない入力: 別の値の編集も、要素の操作も止める。入力は残り、理由が付く
        v.apply(&ctx, Act::Edit(2, Field::Value), &mut out, true);
        assert!(out.edit.is_none());
        let e = v.editing.as_ref().expect("残っている");
        assert_eq!((e.node, e.buf.as_str()), (1, "\"a\"b\""));
        assert!(e.err.is_some());
        v.apply(&ctx, Act::Op(2, Op::Delete), &mut out, true);
        assert!(out.edit.is_none());
        assert!(v.has_pending_edit());
        // 確定できる入力: 先に確定して (続きの操作はしない)、入力欄を閉じる
        v.editing.as_mut().unwrap().buf = "9".into();
        v.apply(&ctx, Act::Op(2, Op::Delete), &mut out, true);
        let (rev, sp) = out.edit.take().expect("確定した");
        assert_eq!((rev, sp.apply_to("[1, 2]")), (1, "[9, 2]".to_string()));
        assert!(!v.is_editing());
        // 同じ描画の中で、確定の後に要素の操作が来ても、確定を上書きしない
        out.edit = Some((1, sp));
        v.apply(&ctx, Act::Op(2, Op::Delete), &mut out, true);
        assert_eq!(out.edit.as_ref().map(|e| e.1.text.as_str()), Some("9"));
        // ツリーが古い (本文が変わった) ときの確定の合図でも、打った内容は捨てない
        v.editing = None;
        v.after_edit("[1, 2]", 1, false, 1);
        v.open_editor(Field::Value);
        v.editing.as_mut().unwrap().buf = "7".into();
        let mut out = Out::default();
        v.apply(&ctx, Act::Commit { blur: true }, &mut out, false);
        assert!(v.has_pending_edit() && out.edit.is_none());
        v.after_edit("[3, 2]", 2, false, 1);
        assert!(v.editing.as_ref().is_some_and(|e| e.stale && e.buf == "7"), "本文が変わっても残る");
    }

    /// 検索の今の一致が、切り詰めて出す長さの外にあるとき、その辺りを窓にして見せる (前後に「…」)
    #[test]
    fn current_hit_beyond_preview_is_windowed() {
        let long = format!("{}needle{}", "a".repeat(250), "b".repeat(300));
        let s = format!(r#"["{long}", "short needle"]"#);
        let mut v = JsonView::default();
        v.refresh(&s, 1, 1.0, false, false);
        let p = v.parsed.as_ref().unwrap();
        let (hits, _) = search_tree(&p.doc, &p.src, "needle", true, 100);
        assert_eq!(hits.len(), 2);
        let ctx = egui::Context::default();
        let mut pal = None;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| pal = Some(super::pal(ui)));
        });
        let (pal, font) = (pal.unwrap(), FontId::monospace(14.0));
        // 切り詰めた表示に収まる一致は、窓にしない
        assert!(hit_window(&p.doc, &p.src, &hits[1]).is_none());
        // 収まらない一致: 一致の辺りを出し、前後に「…」を付け、位置の対応が合う
        let h = &hits[0];
        assert_eq!(h.pos, 250..256);
        let win = hit_window(&p.doc, &p.src, h).expect("窓にする");
        assert!(win.before && win.after);
        let text = row_job(&p.doc, &p.src, h.node, &font, &pal, Some(&win)).text;
        assert!(text.contains("…aaa") && text.contains("needle"), "{text}");
        let chars: Vec<char> = text.chars().collect();
        let (_, vm) = row_maps(&p.doc, &p.src, h.node, Some(&win));
        assert!(h.pos.start >= vm.from && h.pos.start < vm.to);
        let (a, b) = (vm.at(h.pos.start), vm.at(h.pos.end));
        assert_eq!(chars[a..b].iter().collect::<String>(), "needle");
        // 窓にしなければ、一致は表示の外
        let (_, vm0) = row_maps(&p.doc, &p.src, h.node, None);
        assert!(h.pos.start >= vm0.to);
    }

    #[test]
    fn caret_is_followed_only_when_it_moves() {
        let s = r#"{"a": {"b": 1}, "c": 2}"#;
        let ctx = egui::Context::default();
        let mut v = JsonView::default();
        let run = |v: &mut JsonView, caret: Option<usize>| {
            let mut out = Out::default();
            let _ = ctx.run(Default::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let inp = Input {
                        text: s,
                        rev: 1,
                        idle_secs: 1.0,
                        lenient: false,
                        font_size: 14.0,
                        salt: egui::Id::new("t"),
                        caret,
                        set_scroll_y: None,
                        find: None,
                    };
                    out = v.show(ui, &inp);
                });
            });
            out
        };
        let out = run(&mut v, Some(s.find('1').unwrap()));
        let snap = out.snap.expect("ツリーを描いた");
        assert_eq!(snap.rev, 1);
        assert!(
            snap.blocks.windows(2).all(|w| w[0].0.end <= w[1].0.start),
            "範囲は前の行より後ろ"
        );
        let sel = v.st.sel_node.unwrap();
        let p = v.parsed.as_ref().unwrap();
        assert_eq!(&p.src[p.doc.nodes[sel as usize].span()], "1");
        // 開いた a をたたんでも、カーソルが動かなければ開き直さない
        let a = p.doc.children(0).next().unwrap();
        let mut o = Out::default();
        v.apply(&ctx, Act::Toggle(a), &mut o, true);
        run(&mut v, Some(s.find('1').unwrap()));
        let p = v.parsed.as_ref().unwrap();
        assert!(!v.st.is_open(1, p.ids[a as usize]));
        // ソースが見えていない (caret が None) なら追わない
        run(&mut v, None);
        assert_eq!(v.st.sel_node, Some(sel));
        // 同じ値の中でも、カーソルが動けば、たたんだ親を開き直す
        run(&mut v, Some(s.find('1').unwrap() + 1));
        let p = v.parsed.as_ref().unwrap();
        assert!(v.st.is_open(1, p.ids[a as usize]));
        assert_eq!(v.st.sel_node, Some(sel));
        // 値の無い所 (根の外の空白) へ動かすと、選択を外す
        run(&mut v, Some(s.len()));
        assert_eq!(v.st.sel_node, None);
        assert!(v.st.selected.is_none());
        // ツリーを出さなくなったら、位置の表も手放す
        assert!(v.blocks.is_some());
        v.forget();
        assert!(v.blocks.is_none());
    }

    /// 誤りの位置は、ソースの波線用に文字位置でも持つ (全角の文字の後ろでもずれない)
    #[test]
    fn error_char_position() {
        let s = "[\"あい\" 1]";
        let mut v = JsonView::default();
        v.refresh(s, 3, 1.0, false, false);
        let e = v.error().unwrap();
        assert_eq!(&s[e.byte..e.byte + 1], "1");
        assert_eq!(v.errors_at(3, false), [6]);
        assert!(v.errors_at(3, true).is_empty(), "コメントを許すかが違う解析のものは使わない");
        assert!(v.errors_at(4, false).is_empty());
    }

    /// .json のコメントと末尾の余分な `,` は、すべての場所に波線を引く
    #[test]
    fn all_comments_and_trailing_commas_are_marked() {
        let s = "{\"あ\": [1,], // い\n \"う\": 2,}";
        let mut v = JsonView::default();
        v.refresh(s, 1, 1.0, false, false);
        let e = v.error().unwrap();
        assert_eq!((e.line, e.col, e.total), (1, 9, 3));
        let marked: Vec<char> = v.errors_at(1, false).iter().map(|&c| s.chars().nth(c).unwrap()).collect();
        assert_eq!(marked, [',', '/', ',']);
        v.refresh(s, 2, 1.0, true, false);
        assert!(v.error().is_none(), ".jsonc では誤りではない");
    }

    #[test]
    fn previews_are_one_line_and_short() {
        assert_eq!(one_line("a\nb\tc"), "a↵b⇥c");
        let long = "あ".repeat(PREVIEW_CHARS + 10);
        let p = one_line(&long);
        assert_eq!(p.chars().count(), PREVIEW_CHARS + 1);
        assert!(p.ends_with('…'));
        let raw = format!("\"{}\"", "x".repeat(10_000));
        let sp = str_preview(&raw);
        assert!(sp.chars().count() <= PREVIEW_CHARS + 1 && sp.ends_with('…'));
        assert_eq!(str_preview(r#""a\nb""#), "a↵b");
        // エスケープで書いた長い文字列も、途中で切れずに表示の上限まで出す
        let esc = format!("\"{}\"", "\\u3042".repeat(PREVIEW_CHARS + 50));
        let sp = str_preview(&esc);
        assert_eq!(sp.chars().count(), PREVIEW_CHARS + 1);
        assert!(!sp.contains('\u{FFFD}') && sp.ends_with('…'));
        assert_eq!(str_preview(&format!("\"{}\"", "\\u3042".repeat(PREVIEW_CHARS))), "あ".repeat(PREVIEW_CHARS));
        // 上限ちょうどの所が「…」でも、続きがあれば「…」を足す
        let base = format!("{}…", "a".repeat(PREVIEW_CHARS - 1));
        assert_eq!(str_preview(&format!("\"{base}\"")), base);
        assert_eq!(str_preview(&format!("\"{base}続き\"")), format!("{base}…"));
    }
}
