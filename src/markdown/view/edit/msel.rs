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

fn is_text_leaf(l: &Leaf) -> bool {
    l.editable && matches!(l.kind, LeafKind::Para | LeafKind::Heading(_))
}

impl EdRt<'_> {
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
    pub(super) fn msel_span(&self, li: usize) -> Option<(usize, usize, bool)> {
        let (fi, f, la, l) = self.msel_order(self.msel?)?;
        if li < fi || li > la {
            return None;
        }
        let a = if li == fi { f.ch } else { 0 };
        let b = if li == la { l.ch } else { self.leaf_len(li) };
        Some((a, b, li < la))
    }

    /// ブロック `b` (段落・見出しの葉でないもの) が、選択の間に丸ごと入っているか
    pub(super) fn msel_covers_block(&self, b: &Block) -> bool {
        if self.text_leaf(b.src.start).is_some() {
            return false;
        }
        let Some((fi, _, la, _)) = self.msel.and_then(|m| self.msel_order(m)) else { return false };
        let f_end = ops::trimmed_end(self.input.text, &self.leaves[fi].src);
        b.src.start >= f_end && b.src.end <= self.leaves[la].src.start
    }

    /// ポインターの位置 (画面上) の、選択の端にできる場所。段落の外なら、`dir` の向き (なければ近い方) の段落
    fn hit_at(&self, p: egui::Pos2, dir: Option<Dir>) -> Option<MPos> {
        let h = self.hits.iter().find(|h| h.rect.y_range().contains(p.y)).or_else(|| match dir {
            Some(Dir::Up) => self.hits.iter().filter(|h| h.rect.bottom() <= p.y).max_by(|a, b| a.rect.bottom().total_cmp(&b.rect.bottom())),
            Some(Dir::Down) => self.hits.iter().filter(|h| h.rect.top() >= p.y).min_by(|a, b| a.rect.top().total_cmp(&b.rect.top())),
            _ => self.hits.iter().min_by(|a, b| {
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

    fn start_msel(&mut self, ctx: &egui::Context, anchor: MPos, focus: MPos, dragging: bool) {
        self.msel = Some(MSel { anchor, focus, dragging });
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

    /// 文書の最初と最後の段落・見出し
    fn all_span(&self) -> Option<(MPos, MPos)> {
        let fi = self.leaves.iter().position(is_text_leaf)?;
        let la = self.leaves.iter().rposition(is_text_leaf)?;
        (fi != la).then(|| (MPos { leaf: self.leaves[fi].src.start, ch: 0 }, MPos { leaf: self.leaves[la].src.start, ch: self.leaf_len(la) }))
    }

    /// 全文を書き換え、`landing` の場所で編集を始める状態を返す
    fn land_to(&mut self, new: String, landing: Landing) -> Option<Active> {
        let mut st = Active::blank(Anchor::New(0));
        let mut range = None;
        land(self, &mut st, &mut range, new, landing).then_some(st)
    }

    /// 選択を消して (`insert` があればそれに置き換えて)、その場所で編集を始める
    fn msel_replace(&mut self, m: MSel, insert: Option<&str>) -> Option<Active> {
        let (_, f, _, l) = self.msel_order(m)?;
        let (new, landing) = replace_span(self, f, l, insert)?;
        self.land_to(new, landing)
    }

    /// 選択の Markdown の原文
    fn msel_md(&self, m: MSel) -> Option<String> {
        let (_, f, _, l) = self.msel_order(m)?;
        let text = self.input.text;
        let fb = ops::find_block(self.blocks, f.leaf)?;
        let lb = ops::find_block(self.blocks, l.leaf)?;
        let (flevel, frich) = block_rich(fb)?;
        let (llevel, lrich) = block_rich(lb)?;
        let left = frich.split_at(f.ch.min(frich.char_len())).1;
        let right = lrich.split_at(l.ch.min(lrich.char_len())).0;
        let mid = &text[ops::trimmed_end(text, &fb.src)..lb.src.start];
        let lmd = md_of(flevel, &left, &Conventions::detect(slice(text, &fb.src)));
        let rmd = md_of(llevel, &right, &Conventions::detect(slice(text, &lb.src)));
        let s = format!("{lmd}{mid}{rmd}").replace("\r\n", "\n");
        Some(s.trim_end().to_string())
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
            Some(MReq::Drag(anchor)) => {
                if let Some(f) = ptr.and_then(|p| self.hit_at(p, None)) {
                    if f.leaf != anchor.leaf {
                        self.start_msel(ctx, anchor, f, true);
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
                    self.start_msel(ctx, anchor, f, false);
                    created = true;
                }
            }
            Some(MReq::All) => {
                if let Some((a, b)) = self.all_span() {
                    self.start_msel(ctx, a, b, false);
                    created = true;
                }
            }
            None => {}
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
                        self.start_msel(ctx, anchor, f, false);
                    }
                }
            }
            return;
        };
        if m.dragging {
            match ptr.filter(|_| down) {
                Some(p) => {
                    if let Some(f) = self.hit_at(p, None) {
                        m.focus = f;
                    }
                    ctx.request_repaint();
                }
                None => m.dragging = false,
            }
        } else if pressed && shift {
            if let Some(f) = ptr.filter(|p| on_text(self, *p)).and_then(|p| self.hit_at(p, None)) {
                m.focus = f;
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
            Some(Do::Copy { cut }) => {
                if let Some(md) = self.msel_md(m) {
                    self.copy_blocks = Some(BlocksCopy::of_md(md));
                }
                if cut {
                    self.st = self.msel_replace(m, None);
                    self.msel = None;
                    return;
                }
            }
            Some(Do::Delete) => {
                self.st = self.msel_replace(m, None);
                self.msel = None;
                return;
            }
            Some(Do::Replace(p)) => {
                self.st = self.msel_replace(m, None).map(|mut a| {
                    a.pending = Some(p);
                    a
                });
                self.msel = None;
                return;
            }
            Some(Do::Paste(t)) => {
                self.st = match self.input.blocks {
                    Some(md) => self.msel_replace(m, Some(md)),
                    None => self.msel_replace(m, None).map(|mut a| {
                        a.pending = Some(Pending::Text(t.replace("\r\n", "\n")));
                        a
                    }),
                };
                self.msel = None;
                return;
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
        if m.focus.leaf == m.anchor.leaf {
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
pub(super) fn replace_span(ed: &EdRt, first: MPos, last: MPos, insert: Option<&str>) -> Option<(String, Landing)> {
    let text = ed.cur_text().to_string();
    let doc = crate::markdown::parse(&text);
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
    let pref = ops::prefix_for(&text, fb.src.start);
    let start = fb.src.start;
    let lend = ops::trimmed_end(&text, &lb.src);
    let ins = insert.map(|s| s.replace("\r\n", "\n").trim_matches('\n').to_string());
    // 貼り付けるものが段落 1 つなら、書式つきの文字として間に入れる
    let ins_rich = ins.as_deref().and_then(|s| {
        let d = crate::markdown::parse(s);
        match d.blocks.as_slice() {
            [Block { kind: BlockKind::Paragraph { inlines }, .. }] => Some(RichText::from_inlines(inlines)),
            _ => None,
        }
    });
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
                return remove_span(&text, &fl, &ll, fb, lb, base);
            }
            (md_of(flevel, &merged, &fconv), At::Caret(left.char_len() + mid.char_len()))
        }
    };
    let body_p = nl(&ops::with_prefix(&body, &pref));
    let end = start + body_p.len();
    let build = |sep: &str| format!("{}{}{}{}", &text[..start], body_p, sep, &text[lend..]);
    let mut new = build("");
    // 後ろの残りが、つないだ段落の続きとして読まれてしまうなら、空行をはさむ
    if fl.container != ll.container {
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
    let mut ls = ops::line_start(text, fb.src.start);
    let mut le = (ops::line_end(text, ops::trimmed_end(text, &lb.src)) + 1).min(text.len());
    // 同じ入れ物の中の、間の空行 (`>` だけの行など) も 1 つ取り除く (前を優先。なければ後ろ)
    let pref = ops::prefix_for(text, fb.src.start);
    let blank = |l: &str| l.trim_end() == pref.trim_end();
    if ls > 0 && blank(&text[ops::line_start(text, ls - 1)..ls - 1]) {
        ls = ops::line_start(text, ls - 1);
    } else if le < text.len() && blank(&text[le..ops::line_end(text, le)]) {
        le = (ops::line_end(text, le) + 1).min(text.len());
    }
    let new = format!("{}{}", &text[..ls], &text[le..]);
    let landing = land_before(&new, ls + 1, base);
    Some((new, landing))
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
    let Some((a, b, cont)) = ed.msel_span(idx) else { return };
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
