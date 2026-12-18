//! プレビューで、複数の段落にまたがる選択 (dev28)。
//!
//! - 選び方: 段落から別の段落へのドラッグ・Shift+クリック・段落の端での Shift+矢印・Ctrl+A を 2 回
//! - 選んでいる間は、どの段落も編集欄にせず (読み取りの表示に色を付ける)、キーはこの選択が受け取る
//! - コピー・切り取り・削除・打ち込み・貼り付けができる。間の表・コードなどのブロックは丸ごと対象になる
//!
//! 選択の両端は、編集できる段落・見出しの葉だけ (表のセル・コードブロックの中には置かない)。

use super::*;

/// 選択の端: 葉 (段落・見出し) の開始位置と、その中の文字の位置
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MPos {
    pub leaf: usize,
    pub ch: usize,
}

/// 複数の段落にまたがる選択。`anchor` は選び始め、`focus` は動かしている端
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MSel {
    pub anchor: MPos,
    pub focus: MPos,
    /// ボタンを押したままドラッグしている
    pub dragging: bool,
    /// 文書全体 (先頭・末尾の表・水平線なども含む) を選んでいる (Ctrl+A を 2 回)
    pub all: bool,
}

/// 選択を置き換えるもの
#[derive(Clone, Copy, Debug)]
pub(super) enum Ins<'a> {
    /// RsEditor でコピーした段落 (Markdown の原文)
    Md(&'a str),
    /// 打ち込んだ・貼り付けた文字 (書式なし)
    Plain(&'a str),
}

/// 描いた段落・見出しの場所 (ポインターの位置から文字の位置を求める)
pub(super) struct Hit {
    pub li: usize,
    pub rect: egui::Rect,
    pub origin: egui::Pos2,
    pub galley: Arc<Galley>,
    /// 組版した文字列 (編集欄の文字列。数式・画像は 2 文字)
    pub buf: String,
    /// 書式つきテキストの文字列
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Dir {
    Up,
    Down,
    Left,
    Right,
}

/// 編集中の段落から、複数の段落の選択を始める頼み (フレームの最後に、描いた場所を見て行う)
pub(super) enum MReq {
    /// 押したままのドラッグが、段落の外へ出た
    Drag(MPos),
    /// 段落の端での Shift+矢印
    Extend { anchor: MPos, dir: Dir },
    /// Ctrl+A を、段落全体を選んでいる状態で押した
    All,
}

/// 選択を消したあとに、続けて行うこと (消した場所で編集に入ってから)
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Pending {
    Text(String),
    Enter,
    /// 右クリックのメニューで選んだ書式の指示
    Format(FormatCmd),
    /// 画像 (書式つきテキストでの位置) を消す
    ImgDelete(usize),
    /// 画像 (同) の代替テキスト・パスを変える小窓を開く
    ImgEdit(usize),
}

/// 複数の段落の選択のコピー。クリップボードに 3 つの形で入れる
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlocksCopy {
    /// 書式なしの文字 (メモ帳など)
    pub plain: String,
    /// HTML (Word など)
    pub html: String,
    /// Markdown の原文 (RsEditor への貼り付け)
    pub md: String,
}

impl BlocksCopy {
    pub(super) fn of_md(md: String) -> BlocksCopy {
        BlocksCopy { plain: crate::markdown::clip::plain_of(&md), html: crate::markdown::clip::html_of(&md), md }
    }
}

/// 選択の端にできる葉: 編集できる段落・見出し (脚注の本文は、文書の最後に別に表示するので除く)
fn is_text_leaf(l: &Leaf) -> bool {
    l.editable && l.footnote.is_none() && matches!(l.kind, LeafKind::Para | LeafKind::Heading(_))
}

/// 範囲 `lo..hi` に丸ごと入っている、最上位の脚注の本文 (画面では文書の最後に出すので、選択の間にあっても選ばない)
fn footnotes_between(blocks: &[Block], lo: usize, hi: usize) -> Vec<Range<usize>> {
    blocks
        .iter()
        .filter(|b| matches!(b.kind, BlockKind::Footnote { .. }) && b.src.start >= lo && b.src.end <= hi)
        .map(|b| b.src.clone())
        .collect()
}

/// 書き換えで消さずに残すもの: 範囲 `lo..hi` の中の、最上位の脚注の本文と、
/// 最上位のブロックの間にある、画面に出ないリンクの定義 (`[key]: /url`)。原文の順
fn kept_between(blocks: &[Block], text: &str, lo: usize, hi: usize) -> Vec<Range<usize>> {
    let mut out = footnotes_between(blocks, lo, hi);
    let mut prev = 0;
    let mut gaps = Vec::new();
    for b in blocks.iter().map(|b| b.src.clone()).chain(std::iter::once(text.len()..text.len())) {
        if b.start > prev {
            gaps.push(prev..b.start);
        }
        prev = prev.max(b.end);
    }
    for g in gaps {
        let (s, e) = (g.start.max(lo), g.end.min(hi));
        if s >= e || !text.is_char_boundary(s) || !text.is_char_boundary(e) {
            continue;
        }
        let seg = &text[s..e];
        let lead = seg.len() - seg.trim_start_matches(['\r', '\n']).len();
        let body = seg.trim_matches(['\r', '\n']);
        if !body.trim().is_empty() {
            out.push(s + lead..s + lead + body.len());
        }
    }
    out.sort_by_key(|r| r.start);
    out
}

/// ブロックの中身 (入れ子のブロックの原文の位置を 0 にしたもの。位置がずれても同じ中身なら同じ)
pub(super) fn shape(kind: &BlockKind) -> BlockKind {
    fn blocks(bs: &[Block]) -> Vec<Block> {
        bs.iter().map(|b| Block { src: 0..0, kind: shape(&b.kind) }).collect()
    }
    match kind {
        BlockKind::Quote { blocks: bs } => BlockKind::Quote { blocks: blocks(bs) },
        BlockKind::Footnote { label, blocks: bs } => BlockKind::Footnote { label: label.clone(), blocks: blocks(bs) },
        BlockKind::List { ordered, start, items } => BlockKind::List {
            ordered: *ordered,
            start: *start,
            items: items.iter().map(|it| crate::markdown::Item { src: 0..0, task: it.task, blocks: blocks(&it.blocks) }).collect(),
        },
        BlockKind::Table { aligns, head, rows, cells } => BlockKind::Table {
            aligns: aligns.clone(),
            head: head.clone(),
            rows: rows.clone(),
            cells: cells.iter().map(|r| blocks(r)).collect(),
        },
        k => k.clone(),
    }
}

/// 原文の位置 `leaf` の段落を囲む脚注のうち、ラベルが行 `ls` から始まる一番内側のものの、
/// ラベルとその後ろの空白の後ろ (脚注の本文の始まり)。そういう脚注が無ければ None。
fn footnote_body_on_line(text: &str, blocks: &[Block], leaf: usize, ls: usize) -> Option<usize> {
    fn go(text: &str, blocks: &[Block], leaf: usize, ls: usize, depth: usize) -> Option<usize> {
        if depth > 64 {
            return None;
        }
        let b = blocks.iter().find(|b| b.src.start <= leaf && leaf < b.src.end)?;
        match &b.kind {
            BlockKind::Quote { blocks } => go(text, blocks, leaf, ls, depth + 1),
            BlockKind::List { items, .. } => {
                let item = items.iter().find(|i| i.src.start <= leaf && leaf < i.src.end)?;
                go(text, &item.blocks, leaf, ls, depth + 1)
            }
            BlockKind::Footnote { blocks, .. } => go(text, blocks, leaf, ls, depth + 1).or_else(|| {
                if b.src.start < ls {
                    return None;
                }
                let label_end = b.src.start + text[b.src.clone()].find("]:")? + 2;
                let body = label_end + (text[label_end..].len() - text[label_end..].trim_start_matches([' ', '\t']).len());
                (body <= leaf).then_some(body)
            }),
            _ => None,
        }
    }
    go(text, blocks, leaf, ls, 0)
}

/// 選択の外 (書き換えた所より前・後ろの最上位のブロック) が、書き換える前と同じに読めるか。
/// `pre` より前と、`suf` (元の原文の位置) から後ろは、原文の文字が変わっていないこと
fn outside_same(text: &str, doc: &crate::markdown::MdDoc, new: &str, pre: usize, suf: usize) -> bool {
    let nd = crate::markdown::parse(new);
    let rest = text[suf.min(text.len())..].trim_start_matches(['\r', '\n']);
    // リンクの定義 (画面に出ない) は、書き換えの前後で同じであること
    if crate::markdown::parse::ref_defs(text) != crate::markdown::parse::ref_defs(new) {
        return false;
    }
    let Some(head) = new.strip_suffix(rest) else { return false };
    let tail_at = head.len();
    let suf2 = text.len() - rest.len();
    let pick = |bs: &[Block], f: &dyn Fn(&Block) -> bool| bs.iter().filter(|b| f(b)).map(|b| shape(&b.kind)).collect::<Vec<_>>();
    pick(&doc.blocks, &|b| b.src.end <= pre) == pick(&nd.blocks, &|b| b.src.end <= pre)
        && pick(&doc.blocks, &|b| b.src.start >= suf2) == pick(&nd.blocks, &|b| b.src.start >= tail_at)
}

/// 参照リンク `l` を、行き先を書いた形 (`[文字](行き先 "題")`) にする。中の参照リンク (リンクの中の画像など) も同じようにする。
/// `|` はエスケープする (表のセルの中でも列の区切りにならないように)
fn inline_link(text: &str, i: usize, all: &[crate::markdown::parse::RefLink], kids: &[Vec<usize>]) -> String {
    // 深い入れ子でも再帰せず、1 つの文字列に順に書く
    enum Step {
        Open(usize),
        Text(usize, usize),
        Close(usize),
    }
    let mut out = String::new();
    let mut stack = vec![Step::Open(i)];
    while let Some(step) = stack.pop() {
        match step {
            Step::Text(a, b) => out.push_str(&text[a..b]),
            Step::Open(i) => {
                let l = &all[i];
                out.push_str(if l.image { "![" } else { "[" });
                let mut steps = Vec::new();
                let mut p = l.inner.start;
                for &k in &kids[i] {
                    let c = &all[k];
                    if c.whole.start < p || c.whole.end > l.inner.end {
                        continue;
                    }
                    steps.push(Step::Text(p, c.whole.start));
                    steps.push(Step::Open(k));
                    p = c.whole.end;
                }
                steps.push(Step::Text(p, l.inner.end));
                steps.push(Step::Close(i));
                stack.extend(steps.into_iter().rev());
            }
            Step::Close(i) => {
                let l = &all[i];
                out.push_str("](");
                out.push_str(&rich::dest(&l.dest).replace('|', "\\|"));
                if !l.title.is_empty() {
                    out.push_str(" \"");
                    out.push_str(&rich::escape_title(&l.title).replace('|', "\\|"));
                    out.push('"');
                }
                out.push(')');
            }
        }
    }
    out
}

/// `text` の `lo..hi` から、範囲 `skip` (昇順) を除いた文字列。`repl` (昇順) の範囲は、その文字列に置き換える
fn without(text: &str, lo: usize, hi: usize, skip: &[Range<usize>], repl: &[(Range<usize>, String)]) -> String {
    // 範囲 `a..b` を、置き換えをしながら写す
    let copy = |out: &mut String, a: usize, b: usize| {
        let mut p = a;
        // `repl` は昇順なので、`a` からの分だけを見る
        let from = repl.partition_point(|(r, _)| r.start < a);
        for (r, t) in repl[from..].iter().take_while(|(r, _)| r.start < b).filter(|(r, _)| r.end <= b) {
            out.push_str(&text[p..r.start]);
            out.push_str(t);
            p = r.end;
        }
        out.push_str(&text[p..b]);
    };
    let mut out = String::new();
    let mut p = lo;
    for r in skip {
        copy(&mut out, p, r.start.max(p));
        // 除いたものの前後は別の段落: 空行 1 つで区切る
        let t = out.trim_end_matches(['\r', '\n']).len();
        out.truncate(t);
        out.push_str("\n\n");
        // 除いたものの後ろの空行も除く (前の空行が区切りとして残る)
        let after = &text[r.end.min(hi)..hi];
        p = hi - after.trim_start_matches(['\r', '\n']).len();
    }
    copy(&mut out, p, hi);
    out
}

impl EdRt<'_> {
    /// 位置 `pos` が、文書の最後にまとめて表示する (最上位の) 脚注の本文の中か
    fn in_end_footnote(&self, pos: usize) -> bool {
        let i = self.blocks.partition_point(|b| b.src.end <= pos);
        self.blocks.get(i).is_some_and(|b| b.src.start <= pos && matches!(b.kind, BlockKind::Footnote { .. }))
    }

    /// 選択の端にできる葉 (段落・見出し) の番号
    fn text_leaf(&self, start: usize) -> Option<usize> {
        self.by_start.get(&start).copied().filter(|&i| is_text_leaf(&self.leaves[i]))
    }

    /// 葉の文字の数
    fn leaf_len(&self, li: usize) -> usize {
        ops::find_block(self.blocks, self.leaves[li].src.start).and_then(block_rich).map_or(0, |(_, r)| r.char_len())
    }

    /// 前 (`step` が負)・後ろの、選択の端にできる葉
    fn step_text_leaf(&self, li: usize, step: i32) -> Option<usize> {
        let mut i = li as i64 + step as i64;
        while i >= 0 && (i as usize) < self.leaves.len() {
            if is_text_leaf(&self.leaves[i as usize]) {
                return Some(i as usize);
            }
            i += step as i64;
        }
        None
    }

    /// 選択を文書の順にする: (前の端の葉の番号, 前の端, 後ろの端の葉の番号, 後ろの端)
    fn msel_order(&self, m: MSel) -> Option<(usize, MPos, usize, MPos)> {
        let (a, f) = (self.text_leaf(m.anchor.leaf)?, self.text_leaf(m.focus.leaf)?);
        Some(if (a, m.anchor.ch) <= (f, m.focus.ch) { (a, m.anchor, f, m.focus) } else { (f, m.focus, a, m.anchor) })
    }

    /// 葉 `li` の選んでいる文字の範囲 (始め, 終わり, 選択がこの葉の後ろへ続くか)
    /// 葉 `li` (文字の数 `len`) の選んでいる文字の範囲 (始め, 終わり, 選択がこの葉の後ろへ続くか)
    pub(super) fn msel_span_len(&self, li: usize, len: usize) -> Option<(usize, usize, bool)> {
        let m = self.msel?;
        if m.all {
            // 文書全体: 脚注の本文も含めて、どの段落・見出しも丸ごと
            return Some((0, len, li + 1 < self.leaves.len()));
        }
        if self.in_end_footnote(self.leaves[li].src.start) {
            return None;
        }
        let (fi, f, la, l) = self.msel_order(m)?;
        if li < fi || li > la {
            return None;
        }
        let a = if li == fi { f.ch } else { 0 };
        let b = if li == la { l.ch } else { len };
        Some((a, b, li < la))
    }

    /// ブロック `b` (段落・見出しの葉でないもの) が、選択の間に丸ごと入っているか
    pub(super) fn msel_covers_block(&self, b: &Block) -> bool {
        if self.text_leaf(b.src.start).is_some() {
            return false;
        }
        let Some(m) = self.msel else { return false };
        if m.all {
            return true;
        }
        if matches!(b.kind, BlockKind::Footnote { .. }) {
            return false;
        }
        let Some((fi, _, la, _)) = self.msel_order(m) else { return false };
        let f_end = ops::trimmed_end(self.input.text, &self.leaves[fi].src);
        let hi = self.leaves[la].src.start;
        // 文書の最後に表示している脚注の本文 (の中のブロック) は選ばない
        b.src.start >= f_end && b.src.end <= hi && !self.in_end_footnote(b.src.start)
    }

    /// ポインターの位置 (画面上) の、選択の端にできる場所。段落の外なら、`dir` の向き (なければ近い方) の段落
    fn hit_at(&self, p: egui::Pos2, dir: Option<Dir>) -> Option<MPos> {
        let hits = || self.hits.iter().filter(|h| is_text_leaf(&self.leaves[h.li]));
        let h = hits().find(|h| h.rect.y_range().contains(p.y)).or_else(|| match dir {
            Some(Dir::Up) => hits().filter(|h| h.rect.bottom() <= p.y).max_by(|a, b| a.rect.bottom().total_cmp(&b.rect.bottom())),
            Some(Dir::Down) => hits().filter(|h| h.rect.top() >= p.y).min_by(|a, b| a.rect.top().total_cmp(&b.rect.top())),
            _ => hits().min_by(|a, b| {
                let d = |h: &Hit| (h.rect.top() - p.y).max(p.y - h.rect.bottom()).max(0.0);
                d(a).total_cmp(&d(b))
            }),
        })?;
        let ci = h.galley.cursor_from_pos(p - h.origin).ccursor.index;
        let ch = buf_to_rich_idx(&h.buf, snap_mid(&h.buf, ci, true));
        Some(MPos { leaf: self.leaves[h.li].src.start, ch })
    }

    /// 選択の端の位置 (画面上の文字の場所)
    fn pos_rect(&self, m: MPos) -> Option<egui::Rect> {
        let h = self.hits.iter().find(|h| self.leaves[h.li].src.start == m.leaf)?;
        let c = rich_to_buf_idx(&h.text, m.ch.min(h.text.chars().count()));
        Some(h.galley.pos_from_ccursor(CCursor::new(c)).translate(h.origin.to_vec2()))
    }

    fn start_msel(&mut self, ctx: &egui::Context, anchor: MPos, focus: MPos, dragging: bool, all: bool) {
        self.msel = Some(MSel { anchor, focus, dragging, all });
        self.st = None;
        ctx.memory_mut(|m| m.request_focus(self.key.with("msel")));
        ctx.request_repaint();
    }

    /// Shift+矢印で端を動かした先
    fn moved(&self, f: MPos, dir: Dir) -> Option<MPos> {
        let li = self.text_leaf(f.leaf)?;
        match dir {
            Dir::Left if f.ch > 0 => Some(MPos { ch: f.ch - 1, ..f }),
            Dir::Left => self.step_text_leaf(li, -1).map(|j| MPos { leaf: self.leaves[j].src.start, ch: self.leaf_len(j) }),
            Dir::Right if f.ch < self.leaf_len(li) => Some(MPos { ch: f.ch + 1, ..f }),
            Dir::Right => self.step_text_leaf(li, 1).map(|j| MPos { leaf: self.leaves[j].src.start, ch: 0 }),
            Dir::Up | Dir::Down => {
                let r = self.pos_rect(f)?;
                let y = if dir == Dir::Up { r.top() - 2.0 } else { r.bottom() + 2.0 };
                self.hit_at(egui::pos2(r.center().x, y), Some(dir))
            }
        }
    }

    /// 文書の最初と最後の段落・見出し (文書がその段落 1 つだけなら、なし)
    fn all_span(&self) -> Option<(MPos, MPos)> {
        let fi = self.leaves.iter().position(is_text_leaf)?;
        let la = self.leaves.iter().rposition(is_text_leaf)?;
        let only = fi == la && self.blocks.len() == 1 && self.leaves[fi].is_top();
        (!only).then(|| (MPos { leaf: self.leaves[fi].src.start, ch: 0 }, MPos { leaf: self.leaves[la].src.start, ch: self.leaf_len(la) }))
    }

    /// 全文を書き換え、`landing` の場所で編集を始める状態を返す
    fn land_to(&mut self, new: String, landing: Landing) -> Option<Active> {
        let mut st = Active::blank(Anchor::New(0));
        let mut range = None;
        land(self, &mut st, &mut range, new, landing).then_some(st)
    }

    /// 選択を消して (`insert` があればそれに置き換えて)、その場所で編集を始める
    fn msel_replace(&mut self, m: MSel, insert: Option<Ins>) -> Option<Active> {
        let (_, f, _, l) = self.msel_order(m)?;
        let (new, landing) = replace_span(self, f, l, insert, m.all)?;
        self.land_to(new, landing)
    }

    /// 表の専用形式を使い、選択範囲にできた表の原文と列の寄せを検証してから確定する。
    pub(super) fn paste_selected_table(
        &mut self, selection: Option<MSel>, clip: &tableops::TableClip, range: &mut Option<Range<usize>>,
    ) -> Option<Active> {
        let text = self.cur_text();
        let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
        let md = clip.markdown("", eol);
        let (new, start, end) = if let Some(m) = selection.filter(|m| !m.all) {
            // 1 つの段落の中の選択は、複数の段落にまたがる選択の端にならない段落 (文書の最後に出す脚注の本文など) でもよい。
            let (first, last) = match self.msel_order(m) {
                Some((_, first, _, last)) => (first, last),
                None if m.anchor.leaf == m.focus.leaf => {
                    if m.anchor.ch <= m.focus.ch { (m.anchor, m.focus) } else { (m.focus, m.anchor) }
                }
                None => return None,
            };
            let lb = ops::find_block(self.blocks, last.leaf)?;
            let (new, start) = if first.ch == 0 && last.ch == block_rich(lb)?.1.char_len() {
                // プレビューには項目の記号が含まれないので行頭から判定する。
                // 脚注のラベル (`[^a]:`) も画面に出ないが、ラベルは本文ではないので、その後ろから判定する。
                // 段落を囲む脚注のラベルが同じ行にあれば、ラベルの後ろ (脚注の本文の始まり) から
                // (リストの項目や引用の中の脚注、本文がリストや引用で始まる脚注でも)。
                let ls = ops::line_start(text, first.leaf);
                let from = footnote_body_on_line(text, self.blocks, first.leaf, ls).unwrap_or(ls);
                let span = from..ops::trimmed_end(text, &lb.src);
                let value = paste::replace_selection(text, span.clone(), clip, false)?;
                let new = format!("{}{value}{}", &text[..span.start], &text[span.end..]);
                // 比べるのは、選択の両端を含む最上位のブロックの外。リストの残りの項目のような
                // 同じブロックの中の選択外は、replace_selection が書き換えの後に確かめている。
                let doc = crate::markdown::parse(text);
                let top = |p: usize| doc.blocks.iter().find(|b| b.src.start <= p && p < b.src.end).map(|b| b.src.clone());
                let pre = top(span.start).map_or(span.start, |r| r.start);
                let suf = top(lb.src.start).map_or(lb.src.end, |r| r.end);
                if !outside_same(text, &doc, &new, pre, suf) {
                    return None;
                }
                (new, span.start)
            } else {
                (replace_span(self, first, last, Some(Ins::Md(&md)), false)?.0, first.leaf)
            };
            let end = new.len().checked_sub(text.len() - lb.src.end)?;
            (new, start, end)
        } else {
            let new = paste::replace_selection(text, 0..text.len(), clip, true)?;
            let end = new.len();
            (new, 0, end)
        };
        let doc = crate::markdown::parse(&new);
        let cell = ops::collect_leaves(&doc.blocks, &|_| true).iter().filter_map(|l| cell_of(l.kind))
            .find(|c| c.row == 0 && c.col == 0 && (start..end).contains(&c.table))?;
        let after = tableops::range_clip(&new, cell.table, (0, clip.cells.len().checked_sub(1)?), (0, clip.ncol() - 1))?;
        // 表計算ソフトの写しには原文・寄せがない。生成した全行がそのまま一つの表になったかを照合する。
        let preserved = if clip.source.is_some() {
            after.same_table(clip)
        } else {
            after.source.is_some() && after.markdown("", eol) == clip.markdown("", eol)
        };
        if !preserved {
            return None;
        }
        let mut st = Active::blank(Anchor::New(0));
        land_cell(self, &mut st, range, new, cell, Caret::End).then_some(st)
    }

    /// 選択の Markdown の原文
    fn msel_md(&self, m: MSel) -> Option<String> {
        let text = self.input.text;
        if m.all {
            // 全文の専用形式は、改行の種類・末尾の改行の有無を含む原文そのもの。
            return Some(text.to_string());
        }
        let (_, f, _, l) = self.msel_order(m)?;
        let fb = ops::find_block(self.blocks, f.leaf)?;
        let lb = ops::find_block(self.blocks, l.leaf)?;
        let (flevel, frich) = block_rich(fb)?;
        let (llevel, lrich) = block_rich(lb)?;
        if f.leaf == l.leaf {
            // 端が同じ段落に戻っている (このフレームで縮めた): その段落の中の文字だけ
            let (a, b) = (f.ch.min(frich.char_len()), l.ch.min(frich.char_len()));
            let part = frich.split_at(b.max(a)).0.split_at(a).1;
            return Some(md_of(flevel, &part, &Conventions::detect(slice(text, &fb.src))).trim_end().to_string());
        }
        let left = frich.split_at(f.ch.min(frich.char_len())).1;
        let right = lrich.split_at(l.ch.min(lrich.char_len())).0;
        let (lo, hi) = (ops::trimmed_end(text, &fb.src), lb.src.start);
        // 消さずに残すもの (脚注の本文・画面に出ないリンクの定義) は、コピーにも入れない
        // 参照リンク (`[M][key]`) は、行き先を書いたリンク (`[M](/url)`) にする
        // (定義を持ち込まない: 貼り付け先のリンクの行き先を変えず、貼り付け先でもリンクになる)
        let links: Vec<crate::markdown::parse::RefLink> =
            crate::markdown::parse::ref_links(text).into_iter().filter(|l| l.whole.start >= lo && l.whole.end <= hi).collect();
        let repl: Vec<(Range<usize>, String)> = {
            // 入れ子の関係を 1 回の走査で作る (開始位置の順に並んでいる)
            let mut kids: Vec<Vec<usize>> = vec![Vec::new(); links.len()];
            let mut roots = Vec::new();
            let mut stack: Vec<usize> = Vec::new();
            for (i, l) in links.iter().enumerate() {
                while stack.last().is_some_and(|&o| links[o].whole.end < l.whole.end || links[o].whole.end <= l.whole.start) {
                    stack.pop();
                }
                match stack.last() {
                    // ほかの参照リンクの中にあるものは、外側のものを書くときに書く
                    Some(&o) => kids[o].push(i),
                    None => roots.push(i),
                }
                stack.push(i);
            }
            roots.into_iter().map(|i| (links[i].whole.clone(), inline_link(text, i, &links, &kids))).collect()
        };
        let mid = without(text, lo, hi, &kept_between(self.blocks, text, lo, hi), &repl);
        let mut lmd = md_of(flevel, &left, &Conventions::detect(slice(text, &fb.src)));
        if f.ch == 0 {
            // 段落の頭から選んでいれば、行頭の記号 (`- `・`1. `・`> ` など) も含める
            let ls = ops::line_start(text, fb.src.start);
            lmd = format!("{}{lmd}", &text[ls..fb.src.start]);
        }
        let rmd = md_of(llevel, &right, &Conventions::detect(slice(text, &lb.src)));
        let s = format!("{lmd}{mid}{rmd}").replace("\r\n", "\n");
        let s = s.trim_end().to_string();
        Some(s)
    }

    /// 複数の段落を選んでいる間、キーを受け取るためのフォーカスを持つ部品を置く
    /// (egui は、どの部品も使っていない id のフォーカスを外すため)
    pub(in crate::markdown::view) fn msel_focus_widget(&self, ui: &mut egui::Ui) {
        if self.msel.is_some() {
            let r = egui::Rect::from_min_size(ui.min_rect().min, egui::vec2(1.0, 1.0));
            ui.interact(r, self.key.with("msel"), egui::Sense::focusable_noninteractive());
        }
    }

    /// フレームの最後: 複数の段落の選択を始める・動かす・キーで操作する
    pub(super) fn msel_step(&mut self, ctx: &egui::Context) {
        let (pressed, down, ptr, shift) =
            ctx.input(|i| (i.pointer.primary_pressed(), i.pointer.primary_down(), i.pointer.interact_pos(), i.modifiers.shift));
        let on_text = |ed: &Self, p: egui::Pos2| ed.hits.iter().any(|h| h.rect.contains(p));
        let mut created = false;
        match self.msel_req.take() {
            Some(MReq::Drag(anchor)) if self.text_leaf(anchor.leaf).is_some() => {
                if let Some(f) = ptr.and_then(|p| self.hit_at(p, None)) {
                    if f.leaf != anchor.leaf {
                        self.start_msel(ctx, anchor, f, true, false);
                        created = true;
                    }
                }
            }
            Some(MReq::Extend { anchor, dir }) => {
                let f = match (self.text_leaf(anchor.leaf), dir) {
                    (Some(li), Dir::Left) => self.step_text_leaf(li, -1).map(|j| MPos { leaf: self.leaves[j].src.start, ch: self.leaf_len(j) }),
                    (Some(li), Dir::Right) => self.step_text_leaf(li, 1).map(|j| MPos { leaf: self.leaves[j].src.start, ch: 0 }),
                    (Some(_), Dir::Up | Dir::Down) => self.caret_rect.and_then(|r| {
                        let y = if dir == Dir::Up { r.top() - 2.0 } else { r.bottom() + 2.0 };
                        self.hit_at(egui::pos2(r.center().x, y), Some(dir))
                    }),
                    _ => None,
                };
                if let Some(f) = f.filter(|f| f.leaf != anchor.leaf) {
                    self.start_msel(ctx, anchor, f, false, false);
                    created = true;
                }
            }
            Some(MReq::All) => {
                if let Some((a, b)) = self.all_span() {
                    self.start_msel(ctx, a, b, false, true);
                    created = true;
                }
            }
            _ => {}
        }
        let Some(mut m) = self.msel else {
            // 段落を編集中の Shift+クリック: 別の段落なら、そこまでを選ぶ
            if pressed && shift && self.trans.is_none() {
                let cur = self.st.as_ref().and_then(|a| match a.anchor {
                    Anchor::Block(s) if a.code.is_none() && a.cell.is_none() && self.text_leaf(s).is_some() => {
                        let r = TextEditState::load(ctx, self.te_id).and_then(|t| t.cursor.char_range());
                        let ch = r.map_or(0, |r| buf_to_rich_idx(&a.buf, r.secondary.index));
                        Some(MPos { leaf: s, ch })
                    }
                    _ => None,
                });
                if let (Some(anchor), Some(p)) = (cur, ptr.filter(|p| on_text(self, *p))) {
                    if let Some(f) = self.hit_at(p, None).filter(|f| f.leaf != anchor.leaf) {
                        self.start_msel(ctx, anchor, f, false, false);
                    }
                }
            }
            return;
        };
        if m.dragging {
            match ptr.filter(|_| down) {
                Some(p) => {
                    if let Some(f) = self.hit_at(p, None) {
                        m.all &= f == m.focus;
                        m.focus = f;
                    }
                    ctx.request_repaint();
                }
                None => m.dragging = false,
            }
        } else if pressed && shift {
            if let Some(f) = ptr.filter(|p| on_text(self, *p)).and_then(|p| self.hit_at(p, None)) {
                m.focus = f;
                m.all = false;
            }
        }
        let id = self.key.with("msel");
        if !created && !m.dragging && !ctx.memory(|mem| mem.has_focus(id)) {
            // ほかの所 (ソースの編集欄など) にフォーカスが移った
            self.msel = None;
            return;
        }
        enum Do {
            Copy { cut: bool },
            Delete,
            Replace(Pending),
            Paste(String),
            Collapse(bool),
            Escape,
        }
        let mut act = None;
        ctx.input_mut(|i| {
            i.events.retain(|e| {
                if act.is_some() {
                    return !matches!(e, egui::Event::Key { .. } | egui::Event::Text(_) | egui::Event::Paste(_) | egui::Event::Copy | egui::Event::Cut);
                }
                use egui::Key;
                match e {
                    egui::Event::Copy => act = Some(Do::Copy { cut: false }),
                    egui::Event::Cut => act = Some(Do::Copy { cut: true }),
                    egui::Event::Text(t) => act = Some(Do::Replace(Pending::Text(t.clone()))),
                    egui::Event::Paste(t) => act = Some(Do::Paste(t.clone())),
                    egui::Event::Key { key, pressed: true, modifiers: md, .. } => {
                        let plain = !md.alt && !md.command && !md.shift;
                        let shift_only = md.shift && !md.alt && !md.command;
                        let dir = match key {
                            Key::ArrowUp => Some(Dir::Up),
                            Key::ArrowDown => Some(Dir::Down),
                            Key::ArrowLeft => Some(Dir::Left),
                            Key::ArrowRight => Some(Dir::Right),
                            _ => None,
                        };
                        match (key, dir) {
                            (_, Some(d)) if shift_only => {
                                if let Some(f) = self.moved(m.focus, d) {
                                    m.focus = f;
                                    m.all = false;
                                }
                            }
                            (_, Some(d)) if plain => act = Some(Do::Collapse(matches!(d, Dir::Left | Dir::Up))),
                            (Key::Escape, _) if plain => act = Some(Do::Escape),
                            (Key::Delete | Key::Backspace, _) if plain => act = Some(Do::Delete),
                            (Key::Enter, _) if plain => act = Some(Do::Replace(Pending::Enter)),
                            (Key::A, _) if md.command && !md.shift && !md.alt => {
                                if let Some((a, b)) = self.all_span() {
                                    m.anchor = a;
                                    m.focus = b;
                                    m.all = true;
                                }
                            }
                            _ => return true,
                        }
                    }
                    _ => return true,
                }
                false
            })
        });
        match act {
            Some(Do::Copy { cut: false }) => {
                if let Some(md) = self.msel_md(m) {
                    self.copy_blocks = Some(BlocksCopy::of_md(md));
                }
            }
            // 書き換える操作: 書き換えられたときだけ選択をやめる (選択の外が変わってしまうので
            // 書き換えないときは、選択もクリップボードもそのまま)
            Some(act @ (Do::Copy { cut: true } | Do::Delete | Do::Replace(_) | Do::Paste(_))) => {
                let res = match act {
                    Do::Copy { .. } => {
                        let md = self.msel_md(m);
                        let r = self.msel_replace(m, None);
                        if r.is_some() {
                            if let Some(md) = md {
                                self.copy_blocks = Some(BlocksCopy::of_md(md));
                            }
                        }
                        r
                    }
                    // 消すのと打ち込むのを 1 回の書き換えにする (Undo 1 回で元に戻る)
                    Do::Replace(Pending::Text(t)) => self.msel_replace(m, Some(Ins::Plain(&t))),
                    Do::Replace(p) => self.msel_replace(m, None).map(|mut a| {
                        a.pending = Some(p);
                        a
                    }),
                    Do::Paste(t) => {
                        let result = match self.paste.take() {
                            Some(PasteAction::Document(md)) => self.msel_replace(m, Some(Ins::Md(&md))),
                            Some(PasteAction::Replace(clip) | PasteAction::Insert(clip)) => self.paste_selected_table(Some(m), &clip, &mut None),
                            _ => self.msel_replace(m, Some(Ins::Plain(&t.replace("\r\n", "\n")))),
                        };
                        if result.is_none() {
                            self.notice = Some("原文や選択範囲の外の内容を保てないため、貼り付けませんでした".to_string());
                        }
                        result
                    }
                    _ => self.msel_replace(m, None),
                };
                if res.is_some() {
                    self.st = res;
                    self.msel = None;
                    return;
                }
            }
            Some(Do::Collapse(front)) => {
                if let Some((fi, f, la, l)) = self.msel_order(m) {
                    let (li, ch) = if front { (fi, f.ch) } else { (la, l.ch) };
                    self.st = self.make_active(li, Caret::Index(ch));
                }
                self.msel = None;
                return;
            }
            Some(Do::Escape) => {
                self.msel = None;
                return;
            }
            None => {}
        }
        // 端が同じ段落に戻った: その段落の中の選択にする
        if m.focus.leaf == m.anchor.leaf && !m.all {
            let li = self.text_leaf(m.anchor.leaf);
            self.st = li.and_then(|li| self.make_active(li, Caret::Start)).map(|mut a| {
                a.caret = None;
                a.sel_restore = Some((m.anchor.ch, m.focus.ch));
                if m.dragging {
                    a.drag_anchor = Some(m.anchor.ch);
                }
                a
            });
            self.msel = None;
            ctx.request_repaint();
            return;
        }
        self.msel = Some(m);
        ctx.memory_mut(|mem| {
            mem.interested_in_focus(id);
            mem.set_focus_lock_filter(id, egui::EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: true });
        });
    }
}

/// 葉 `first.leaf` の `first.ch` から葉 `last.leaf` の `last.ch` までを消し (`insert` があれば、その Markdown に置き換え)、
/// 書き換えた全文と、編集を続ける場所を返す。前後の残りは、前の葉の種類 (見出しの段階)・入れ物でつなぐ
pub(super) fn replace_span(ed: &EdRt, first: MPos, last: MPos, insert: Option<Ins>, all: bool) -> Option<(String, Landing)> {
    if let Some(Ins::Md(md)) = insert {
        if all {
            return Some(document_paste(md, ed.base_dir.as_deref()));
        }
    }
    let text = ed.cur_text().to_string();
    let doc = crate::markdown::parse(&text);
    if !all {
        let fb = ops::find_block(&doc.blocks, first.leaf)?;
        let lb = ops::find_block(&doc.blocks, last.leaf)?;
        let keep = kept_between(&doc.blocks, &text, ops::trimmed_end(&text, &fb.src), lb.src.start);
        if !keep.is_empty() {
            return replace_around_footnotes(&text, &doc, fb, lb, first, last, insert, &keep, ed.base_dir.as_deref());
        }
    }
    let (new, landing) = replace_span_in(ed, &text, &doc, first, last, insert, all)?;
    if !all {
        // 選択の外 (間にあった、画面に出ないリンクの定義を使うリンクなど) が変わるなら、書き換えない
        let top = |p: usize| doc.blocks.iter().find(|b| b.src.start <= p && p < b.src.end).map(|b| b.src.clone());
        let pre = top(first.leaf).map_or(first.leaf, |r| r.start);
        let suf = top(last.leaf).map_or(last.leaf, |r| r.end);
        if !outside_same(&text, &doc, &new, pre, suf) {
            return None;
        }
    }
    Some((new, landing))
}

/// 選択の間に、文書の最後に表示している脚注の本文があるとき: 脚注は元の場所に残し (ほかのリンクの定義との前後も変えない)、
/// その前後の選んだ所だけを消す。前の段落の残り (と入れるもの) は脚注の前、後ろの段落の残りは脚注の後ろになる
#[allow(clippy::too_many_arguments)]
fn replace_around_footnotes(
    text: &str,
    doc: &crate::markdown::MdDoc,
    fb: &Block,
    lb: &Block,
    first: MPos,
    last: MPos,
    insert: Option<Ins>,
    keep: &[Range<usize>],
    base: Option<&std::path::Path>,
) -> Option<(String, Landing)> {
    let (flevel, frich) = block_rich(fb)?;
    let (llevel, lrich) = block_rich(lb)?;
    let mut left = frich.split_at(first.ch.min(frich.char_len())).0;
    let right = lrich.split_at(last.ch.min(lrich.char_len())).1;
    let fconv = Conventions::detect(slice(text, &fb.src));
    let lconv = Conventions::detect(slice(text, &lb.src));
    let crlf = rich::block_is_crlf(text, &fb.src);
    let eol = if crlf { "\r\n" } else { "\n" };
    let nl = |s: &str| if crlf { s.replace('\n', "\r\n") } else { s.to_string() };
    let pref = ops::prefix_for(text, fb.src.start);
    // 入れるもの: 1 行の文字は前の段落の残りにつなぎ、それ以外は段落として前の段落の残りの後ろに置く
    let mut extra: Option<String> = None;
    match insert {
        Some(Ins::Plain(t)) if !t.contains('\n') => left = RichText::concat(&left, &RichText::plain(t)),
        Some(Ins::Plain(t)) => {
            let md: Vec<String> = t.lines().filter(|l| !l.trim().is_empty()).map(|l| md_of(None, &RichText::plain(l), &fconv)).collect();
            extra = Some(md.join("\n\n"));
        }
        Some(Ins::Md(m)) => {
            // 残す脚注や定義をコード本文に取り込まない。
            if open_code_body(m).is_some() {
                return None;
            }
            extra = Some(trim_md(m));
        }
        None => {}
    }
    let cut = if left.is_empty() { ops::line_start(text, fb.src.start) } else { fb.src.start };
    let lend = ops::trimmed_end(text, &lb.src);
    let mut out = String::from(&text[..cut]);
    let mut caret_at: Option<(usize, usize)> = None;
    let mut parts: Vec<String> = Vec::new();
    if !left.is_empty() {
        caret_at = Some((fb.src.start, left.char_len()));
        parts.push(nl(&ops::with_prefix(&md_of(flevel, &left, &fconv), &pref)));
    }
    let mut extra_part = None;
    if let Some(x) = extra.filter(|x| !x.is_empty()) {
        extra_part = Some(parts.len());
        parts.push(nl(&x));
    }
    for r in keep {
        parts.push(text[r.clone()].trim_end_matches(['\r', '\n']).to_string());
    }
    let mut raw_len = 0;
    if !right.is_empty() {
        let raw = &text[ops::line_start(text, lb.src.start)..lb.src.start];
        raw_len = raw.len();
        parts.push(format!("{raw}{}", nl(&ops::with_prefix(&md_of(llevel, &right, &lconv), &ops::prefix_for(text, lb.src.start)))));
    }
    // 前が空行で終わっていなければ、空行をはさむ (脚注の本文が前のブロックの続きにならないように)
    if left.is_empty() && !out.is_empty() && !(out.ends_with("\n\n") || out.ends_with("\r\n\r\n")) {
        out.push_str(eol);
    }
    let sep = format!("{eol}{eol}");
    let mut ends = Vec::new();
    for (i, p) in parts.iter().enumerate() {
        if i > 0 {
            out.push_str(&sep);
        }
        out.push_str(p);
        ends.push(out.len());
    }
    // 後ろの段落の残りの開始位置
    let right_at = (!right.is_empty()).then(|| ends.last().copied().unwrap_or(out.len()) - parts.last().map_or(0, |p| p.len()) + raw_len);
    let rest = &text[lend..];
    if right.is_empty() && !rest.trim_start_matches(['\r', '\n']).is_empty() && !rest.replace("\r\n", "\n").starts_with("\n\n") {
        // 後ろのブロックが、残した脚注・リンクの定義の続きにならないように空行をはさむ
        out.push_str(eol);
    }
    out.push_str(rest);
    // 選択の外が変わっていないことを確かめる (変わるなら書き換えない):
    // 前後のブロックと、残した脚注の中身が、書き換える前と同じに読めるか
    let nd = crate::markdown::parse(&out);
    let tail_at = out.len() - rest.len();
    let kinds = |bs: &[Block], f: &dyn Fn(&Block) -> bool| bs.iter().filter(|b| f(b)).map(|b| shape(&b.kind)).collect::<Vec<_>>();
    let same_before = kinds(&doc.blocks, &|b| b.src.end <= cut) == kinds(&nd.blocks, &|b| b.src.end <= cut);
    let same_after = kinds(&doc.blocks, &|b| b.src.start >= lend) == kinds(&nd.blocks, &|b| b.src.start >= tail_at);
    let same_fn = keep.iter().filter_map(|r| doc.blocks.iter().find(|b| b.src == *r)).all(|b| match &b.kind {
        BlockKind::Footnote { label, .. } => {
            nd.blocks.iter().any(|n| matches!(&n.kind, BlockKind::Footnote { label: l, .. } if l == label) && shape(&n.kind) == shape(&b.kind))
        }
        _ => true,
    });
    if !(same_before && same_after && same_fn) || crate::markdown::parse::ref_defs(text) != crate::markdown::parse::ref_defs(&out) {
        return None;
    }
    let landing = match (caret_at, right_at) {
        // 貼り付けた段落があれば、その最後の段落の末尾
        _ if extra_part.is_some() => land_before(&out, ends[extra_part.unwrap_or(0)], base),
        (Some((start, c)), _) => Landing::Block { start, caret: Caret::Index(c) },
        (None, Some(p)) => Landing::Block { start: p, caret: Caret::Start },
        (None, None) => land_before(&out, cut + 1, base),
    };
    Some((out, landing))
}

#[allow(clippy::too_many_arguments)]
fn replace_span_in(
    ed: &EdRt,
    text: &str,
    doc: &crate::markdown::MdDoc,
    first: MPos,
    last: MPos,
    insert: Option<Ins>,
    all: bool,
) -> Option<(String, Landing)> {
    let text = text.to_string();
    let base = ed.base_dir.as_deref();
    let leaves = ops::collect_leaves(&doc.blocks, &|b| eligible(b, base));
    let fl = leaves.iter().find(|l| l.src.start == first.leaf)?.clone();
    let ll = leaves.iter().find(|l| l.src.start == last.leaf)?.clone();
    let fb = ops::find_block(&doc.blocks, first.leaf)?;
    let lb = ops::find_block(&doc.blocks, last.leaf)?;
    let (flevel, frich) = block_rich(fb)?;
    let (llevel, lrich) = block_rich(lb)?;
    let left = frich.split_at(first.ch.min(frich.char_len())).0;
    let right = lrich.split_at(last.ch.min(lrich.char_len())).1;
    let fconv = Conventions::detect(slice(&text, &fb.src));
    let lconv = Conventions::detect(slice(&text, &lb.src));
    let crlf = rich::block_is_crlf(&text, &fb.src);
    let nl = |s: &str| if crlf { s.replace('\n', "\r\n") } else { s.to_string() };
    let pref = if all { String::new() } else { ops::prefix_for(&text, fb.src.start) };
    let start = if all { 0 } else { fb.src.start };
    let mut lend = if all { text.trim_end_matches(['\r', '\n']).len() } else { ops::trimmed_end(&text, &lb.src) };
    let mut open_body = None;
    let (ins, ins_rich) = match insert {
        Some(Ins::Plain(t)) if t.contains('\n') => {
            // 改行のある書式なしの文字は、行ごとの段落にする (見出しに入れて改行が消えないように)
            let md: Vec<String> = t.lines().filter(|l| !l.trim().is_empty()).map(|l| md_of(None, &RichText::plain(l), &fconv)).collect();
            // 改行があれば (1 行だけでも)、前の段落・見出しの続きにせず、段落として入れる
            (Some(md.join("\n\n")), None)
        }
        Some(Ins::Plain(t)) => (None, Some(RichText::plain(t))),
        Some(Ins::Md(s)) => {
            let (md, open) = trimmed_markdown(s);
            if open.is_some() {
                open_body = open;
                // 閉じていないコードでは、文書末尾の改行はすべてコピー元のものにする。
                if !right.is_empty() || !text[lend..].trim_matches(['\r', '\n']).is_empty() {
                    return None;
                }
                lend = text.len();
            }
            // 貼り付けるものが段落 1 つなら、書式つきの文字として間に入れる
            let d = crate::markdown::parse(&md);
            let r = match d.blocks.as_slice() {
                [Block { kind: BlockKind::Paragraph { inlines }, .. }] => Some(RichText::from_inlines(inlines)),
                _ => None,
            };
            (Some(md), r)
        }
        None => (None, None),
    };
    enum At {
        Caret(usize),
        Offset(usize),
        End,
    }
    let (body, at) = match (&ins, ins_rich) {
        (Some(md), None) => {
            let mut before = String::new();
            if !left.is_empty() {
                before.push_str(&md_of(flevel, &left, &fconv));
                before.push_str("\n\n");
            }
            before.push_str(md);
            if right.is_empty() {
                (before, At::End)
            } else {
                before.push_str("\n\n");
                let off = nl(&ops::with_prefix(&before, &pref)).len();
                before.push_str(&md_of(llevel, &right, &lconv));
                (before, At::Offset(off))
            }
        }
        (_, mid) => {
            let mid = mid.unwrap_or_default();
            let merged = RichText::concat(&RichText::concat(&left, &mid), &right);
            if merged.is_empty() {
                if all {
                    return Some((String::new(), Landing::Phantom { pos: 0 }));
                }
                return remove_span(&text, &fl, &ll, fb, lb, base);
            }
            (md_of(flevel, &merged, &fconv), At::Caret(left.char_len() + mid.char_len()))
        }
    };
    // 終端改行の後ろには引用符・リストの字下げを足さない。
    let body_p = if let Some(content) = body.strip_suffix('\n') {
        nl(&format!("{}\n", ops::with_prefix(content, &pref)))
    } else {
        nl(&ops::with_prefix(&body, &pref))
    };
    let end = start + body_p.len();
    let build = |sep: &str| format!("{}{}{}{}", &text[..start], body_p, sep, &text[lend..]);
    let mut new = build("");
    // 後ろの残りが、つないだ段落の続きとして読まれてしまうなら、空行をはさむ
    if !all && fl.container != ll.container {
        let ok = ops::find_block(&crate::markdown::parse(&new).blocks, start).is_some_and(|b| ops::trimmed_end(&new, &b.src) <= end);
        if !ok {
            let eol = if crlf { "\r\n" } else { "\n" };
            let rest = &text[lend..];
            let next = rest.trim_start_matches(['\r', '\n']);
            let next_line = &next[..next.find('\n').unwrap_or(next.len())];
            let p = pref.trim_end();
            let blank = if !p.is_empty() && next_line.starts_with(p) { p } else { "" };
            new = build(&format!("{eol}{blank}"));
        }
    }
    if open_body.is_some() && open_code_body(&new) != open_body {
        return None;
    }
    let landing = match at {
        At::Caret(c) => Landing::Block { start, caret: Caret::Index(c) },
        At::Offset(off) => Landing::Block { start: start + off, caret: Caret::Start },
        At::End => land_before(&new, end, base),
    };
    Some((new, landing))
}

/// 選択が段落を丸ごと覆うとき: 段落 (と間のブロック) を取り除く
pub(super) fn remove_span(text: &str, fl: &Leaf, ll: &Leaf, fb: &Block, lb: &Block, base: Option<&std::path::Path>) -> Option<(String, Landing)> {
    if fl.is_top() && ll.is_top() {
        let (new, p) = rich::remove_block_source(text, fb.src.start..lb.src.end);
        return Some((new, Landing::Phantom { pos: p }));
    }
    let (new, ls) = remove_lines(text, &(fb.src.start..lb.src.end));
    let landing = land_before(&new, ls + 1, base);
    Some((new, landing))
}

/// 入れ物の中のブロック (範囲 `src`) を、それを含む行ごと (接頭辞も) 取り除く。
/// 同じ入れ物の中の、間の空行 (`>` だけの行など) も 1 つ取り除く (前を優先。なければ後ろ)。
/// 書き換えた全文と、取り除いた場所を返す
pub(super) fn remove_lines(text: &str, src: &Range<usize>) -> (String, usize) {
    let mut ls = ops::line_start(text, src.start);
    let mut le = (ops::line_end(text, ops::trimmed_end(text, src)) + 1).min(text.len());
    let pref = ops::prefix_for(text, src.start);
    let blank = |l: &str| l.trim_end() == pref.trim_end();
    if ls > 0 && blank(&text[ops::line_start(text, ls - 1)..ls - 1]) {
        ls = ops::line_start(text, ls - 1);
    } else if le < text.len() && blank(&text[le..ops::line_end(text, le)]) {
        le = (ops::line_end(text, le) + 1).min(text.len());
    }
    (format!("{}{}", &text[..ls], &text[le..]), ls)
}

/// 全文の置換と、切り取り後に空になった文書への貼り付けは、前後に改行を補わない。
pub(super) fn document_paste(md: &str, base: Option<&std::path::Path>) -> (String, Landing) {
    (md.to_string(), land_before(md, md.len(), base))
}

/// 貼り付ける Markdown の前後の改行を除く。ただし最後が閉じていないコードブロックなら、後ろの改行 (コードの空行) は残す
pub(super) fn trim_md(md: &str) -> String {
    trimmed_markdown(md).0
}

pub(super) fn trimmed_markdown(md: &str) -> (String, Option<String>) {
    let t = md.replace("\r\n", "\n");
    let t = t.trim_start_matches('\n');
    match open_code_body(t) {
        Some(body) => (t.to_string(), Some(body)),
        None => (t.trim_end_matches('\n').to_string(), None),
    }
}

/// 貼り付けの前後で、最後の囲みが閉じていないことと、コード本文が同じことを確かめる。
pub(super) fn open_code_body(t: &str) -> Option<String> {
    // 文書の最後のブロック (引用・リストの中なら、その最後の子) まで下りる
    let d = crate::markdown::parse(t);
    let mut last = d.blocks.last();
    while let Some(b) = last {
        last = match &b.kind {
            BlockKind::Quote { blocks } | BlockKind::Footnote { blocks, .. } => blocks.last(),
            BlockKind::List { items, .. } => items.last().and_then(|it| it.blocks.last()),
            _ => break,
        };
        if last.is_none() {
            last = Some(b);
            break;
        }
    }
    let b = last?;
    let BlockKind::Code { text, .. } = &b.kind else { return None };
    if b.src.end < t.trim_end_matches(['\r', '\n']).len() {
        return None;
    }
    let shape = ops::code_shape(t, &b.src);
    (shape.fenced && !shape.closed).then(|| text.replace("\r\n", "\n"))
}

/// 位置 `end` より前で最後の段落・見出しの末尾 (なければ、そこに空の段落)
pub(super) fn land_before(new: &str, end: usize, base: Option<&std::path::Path>) -> Landing {
    let doc = crate::markdown::parse(new);
    let leaves = ops::collect_leaves(&doc.blocks, &|b| eligible(b, base));
    match leaves.iter().filter(|l| is_text_leaf(l) && l.src.start < end).last() {
        Some(l) => Landing::Block { start: l.src.start, caret: Caret::End },
        None => Landing::Phantom { pos: end.min(new.len()) },
    }
}

/// 段落・見出しの読み取りの表示に、選択の色を付ける (`idx` は葉の番号。`slot` は文字の後ろに描くための場所)
pub(super) fn paint_span(ui: &egui::Ui, ed: &EdRt, idx: usize, galley: &Galley, origin: egui::Pos2, buf: &str, text: &str, slot: egui::layers::ShapeIdx) {
    let Some((a, b, cont)) = ed.msel_span_len(idx, text.chars().count()) else { return };
    let (a, b) = (rich_to_buf_idx(text, a), rich_to_buf_idx(text, b));
    let _ = buf;
    let fill = ui.visuals().selection.bg_fill;
    let mut shapes = Vec::new();
    let mut k = 0;
    let n = galley.rows.len();
    for (ri, row) in galley.rows.iter().enumerate() {
        let len = row.char_count_excluding_newline();
        let (r0, r1) = (k, k + len);
        k += row.char_count_including_newline();
        let (s, e) = (a.max(r0), b.min(r1));
        let tail = ri + 1 == n && cont;
        if s > e || (s == e && !(tail && e == r1) && !(b > r1)) {
            continue;
        }
        let x0 = row.x_offset(s - r0);
        let mut x1 = row.x_offset(e - r0);
        // 行の終わりを越えて選んでいるときは、改行の分を少し広げる
        if b > r1 || tail {
            x1 += galley.size().y.min(row.rect.height()) * 0.3;
        }
        let r = egui::Rect::from_x_y_ranges(x0..=x1, row.rect.y_range()).translate(origin.to_vec2());
        shapes.push(egui::Shape::rect_filled(r, 0.0, fill));
    }
    ui.painter().set(slot, egui::Shape::Vec(shapes));
}

/// 段落・見出しでないブロック (表・コード・水平線など) が選択の間にあれば、色を重ねる
pub(super) fn paint_block(ed: &EdRt, ui: &egui::Ui, b: &Block, rect: egui::Rect) {
    if ed.msel.is_some() && ed.msel_covers_block(b) {
        let fill = ui.visuals().selection.bg_fill.gamma_multiply(0.5);
        ui.painter().rect_filled(rect, 2.0, fill);
    }
}
