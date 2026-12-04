//! `MdDoc` を egui で描く (dev1 は読み取り専用)

use super::link::{image_uri, resolve_image, AnchorSlugger};
use super::highlight::Highlighter;
use super::sync::BlockPos;
use super::{Align, Block, BlockKind, Inline, Item, MdDoc};
use eframe::egui::{
    self, text::LayoutJob, Color32, FontFamily, FontId, Galley, Label, RichText, Stroke, TextFormat, TextWrapMode,
};
use std::path::PathBuf;

/// 太字に使うフォントの家族名。`setup_fonts` が Windows の太字フォント (meiryob.ttc など) を
/// 見つけたときだけ登録する。登録されていなければ、太字は強調色で代用する
pub const BOLD_FAMILY: &str = "md_bold";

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
    /// 縦のスクロール量 (このフレームの描画の後)
    pub scroll_y: f32,
    /// スクロールの内容の高さ
    pub content_h: f32,
    /// 見えている範囲の高さ
    pub view_h: f32,
    /// 描いた画像の範囲 (テスト用)
    #[cfg(test)]
    pub image_rects: Vec<egui::Rect>,
}

/// 描画中に持ち回る色・設定
struct Theme {
    /// 太字用のフォントが登録されているか
    bold_font: bool,
    size: f32,
    text: Color32,
    strong: Color32,
    weak: Color32,
    link: Color32,
    code_bg: Color32,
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
}

/// 行内の文字 (`LayoutJob` の文字の位置。文字数) の範囲とリンクの行き先
#[derive(Clone, Debug, PartialEq)]
struct LinkSpan {
    start: usize,
    end: usize,
    url: String,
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
                base: gl.pos.y,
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
    for (first, boxes) in rows {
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
    for m in marks {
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
            Inline::Html(_) => {}
        }
    }
    s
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

/// 行内の要素を 1 つの `LayoutJob` にする
fn build_job(inlines: &[Inline], base: Base, th: &Theme) -> (LayoutJob, Vec<LinkSpan>, Vec<Mark>) {
    let mut job = LayoutJob::default();
    let mut links: Vec<LinkSpan> = Vec::new();
    let mut marks: Vec<Mark> = Vec::new();
    // リンクと装飾の範囲を、追加した文字の範囲で記録する
    let mut add = |job: &mut LayoutJob, text: &str, fmt: TextFormat, link: Option<&String>, decos: &[(MarkKind, Color32)]| {
        let start = job.text.chars().count();
        job.append(text, 0.0, fmt);
        let end = job.text.chars().count();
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
                let strong = style.strong || base.bold;
                let mut fmt = TextFormat {
                    font_id: FontId::new(base.size, FontFamily::Proportional),
                    color: base.color,
                    line_height: line_h,
                    italics: style.emph,
                    ..Default::default()
                };
                let mut decos: Vec<(MarkKind, Color32)> = Vec::new();
                if style.code {
                    fmt.font_id = FontId::new(base.size * 0.92, FontFamily::Monospace);
                    decos.push((MarkKind::Code, th.code_bg));
                } else if strong && th.bold_font {
                    fmt.font_id = FontId::new(base.size, bold_family.clone());
                }
                if strong && !th.bold_font && !style.code {
                    fmt.color = th.strong;
                }
                if style.link.is_some() {
                    fmt.color = th.link;
                    decos.push((MarkKind::Underline, th.link));
                }
                if style.strike {
                    decos.push((MarkKind::Strike, fmt.color));
                }
                add(&mut job, text, fmt, style.link.as_ref(), &decos);
            }
            Inline::SoftBreak => {
                let j = softbreak_joiner(
                    edge_char(i.checked_sub(1).and_then(|p| inlines.get(p)), true),
                    edge_char(inlines.get(i + 1), false),
                );
                if !j.is_empty() {
                    let fmt = TextFormat {
                        font_id: FontId::new(base.size, FontFamily::Proportional),
                        color: base.color,
                        line_height: line_h,
                        ..Default::default()
                    };
                    add(&mut job, j, fmt, None, &[]);
                }
            }
            Inline::HardBreak => {
                let fmt = TextFormat {
                    font_id: FontId::new(base.size, FontFamily::Proportional),
                    color: base.color,
                    line_height: line_h,
                    ..Default::default()
                };
                add(&mut job, "\n", fmt, None, &[]);
            }
            Inline::Image { alt, style, .. } => {
                let fmt = TextFormat {
                    font_id: FontId::new(base.size, FontFamily::Proportional),
                    color: th.weak,
                    line_height: line_h,
                    ..Default::default()
                };
                let decos: &[(MarkKind, Color32)] = if style.link.is_some() { &[(MarkKind::Underline, th.weak)] } else { &[] };
                add(&mut job, &format!("[画像: {alt}]"), fmt, style.link.as_ref(), decos);
            }
            Inline::Html(raw) => {
                let fmt = TextFormat {
                    font_id: FontId::new(base.size * 0.92, FontFamily::Monospace),
                    color: th.weak,
                    line_height: line_h,
                    ..Default::default()
                };
                add(&mut job, raw, fmt, None, &[]);
            }
        }
    }
    (job, links, marks)
}

/// プレビューを描く。縦スクロールは呼び出し側ではなく、ここで持つ (`id_salt` でスクロール位置を分ける)
pub fn show(ui: &mut egui::Ui, doc: &MdDoc, opts: &ViewOpts, id_salt: egui::Id) -> PreviewOutput {
    let mut out = PreviewOutput::default();
    let bold_font = ui.fonts(|f| f.families().contains(&FontFamily::Name(BOLD_FAMILY.into())));
    let v = ui.visuals();
    let th = Theme {
        bold_font,
        size: opts.font_size,
        text: v.text_color(),
        strong: v.strong_text_color(),
        weak: v.weak_text_color(),
        link: v.hyperlink_color,
        code_bg: v.code_bg_color,
    };
    let mut cx = Cx { th, out: &mut out, opts, slugger: AnchorSlugger::default(), content_top: 0.0, scroll_target_y: None };
    let mut area = egui::ScrollArea::vertical().id_salt(id_salt).auto_shrink([false, false]);
    if let (Some(y), None) = (opts.set_scroll_y, opts.scroll_to.as_ref()) {
        area = area.vertical_scroll_offset(y.max(0.0));
    }
    let mut shown = area.show(ui, |ui| {
            cx.content_top = ui.cursor().top();
            egui::Frame::none().inner_margin(12.0).show(ui, |ui| {
                // 間隔は自分で決める
                ui.spacing_mut().item_spacing.y = 0.0;
                render_blocks(&mut cx, ui, &doc.blocks, id_salt, false);
            });
        });
    let target_y = cx.scroll_target_y.take();
    // 見出しへのスクロール。`scroll_to_rect` は入れ子の ScrollArea (表の横スクロールなど) に
    // 縦の目標を取られてしまうので、スクロール量を直接決める
    if let Some(y) = target_y {
        let max = (shown.content_size.y - shown.inner_rect.height()).max(0.0);
        shown.state.offset.y = (y - 8.0).clamp(0.0, max);
        shown.state.store(ui.ctx(), shown.id);
        ui.ctx().request_repaint();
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
fn add_job(cx: &mut Cx, ui: &mut egui::Ui, job: LayoutJob, links: &[LinkSpan], marks: &[Mark]) -> egui::Response {
    let galley = ui.fonts(|f| f.layout_job(job));
    // インラインコードの背景は文字の下に敷く (場所だけ先に取っておく)
    let bg_idx = marks.iter().any(|m| m.kind == MarkKind::Code).then(|| ui.painter().add(egui::Shape::Noop));
    let r = ui.add(Label::new(galley.clone()).selectable(true));
    if !marks.is_empty() && ui.is_rect_visible(r.rect) {
        let (bg, lines) = mark_shapes(r.rect.min, &galley, marks);
        if let Some(i) = bg_idx {
            ui.painter().set(i, egui::Shape::Vec(bg));
        }
        ui.painter().extend(lines);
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
    let (mut job, links, marks) = build_job(inlines, base, &cx.th);
    job.wrap.max_width = ui.available_width();
    add_job(cx, ui, job, &links, &marks)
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
        let Inline::Image { url, alt, style } = inl else { continue };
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
    for (i, b) in blocks.iter().enumerate() {
        if i > 0 {
            let s = cx.th.size;
            let gap = match &b.kind {
                BlockKind::Heading { level, .. } => s * (0.6 + 0.4 * heading_scale(*level)),
                _ if tight => s * 0.25,
                _ => s * 0.7,
            };
            ui.add_space(gap);
        }
        let leaf = !matches!(b.kind, BlockKind::Quote { .. } | BlockKind::List { .. });
        let top = ui.cursor().top();
        render_block(cx, ui, b, id.with(i));
        if leaf {
            let bottom = ui.min_rect().bottom().max(top);
            cx.out.block_pos.push((b.src.clone(), top - cx.content_top, bottom - cx.content_top));
        }
    }
}

fn render_block(cx: &mut Cx, ui: &mut egui::Ui, b: &Block, id: egui::Id) {
    let size = cx.th.size;
    match &b.kind {
        BlockKind::Heading { level, inlines } => {
            let scale = heading_scale(*level);
            let color = if *level >= 6 { cx.th.weak } else { cx.th.strong };
            let top = ui.cursor().top();
            let rect = render_inlines(cx, ui, inlines, Base { size: size * scale, color, bold: true });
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
                    egui::ScrollArea::horizontal().id_salt(id.with("code")).auto_shrink([false, true]).show(
                        ui,
                        |ui| {
                            let t = text.strip_suffix('\n').unwrap_or(text);
                            let t = t.strip_suffix('\r').unwrap_or(t);
                            let font = FontId::new(size * 0.92, FontFamily::Monospace);
                            // 色分け (文法の読み込み中・言語が不明・大きすぎるときは色なし)
                            let dark = ui.visuals().dark_mode;
                            let job = Highlighter::global(ui.ctx())
                                .and_then(|h| h.highlight(t, lang, dark, font.clone(), cx.th.text));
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
        BlockKind::Table { aligns, head, rows } => {
            render_table(cx, ui, aligns, head, rows, id, b.src.start);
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
            ui.add_space(size * 0.4);
        }
        BlockKind::Html { raw } => {
            let t = raw.strip_suffix('\n').unwrap_or(raw);
            let r = ui.add(
                Label::new(RichText::new(t).font(FontId::new(size * 0.92, FontFamily::Monospace)).color(cx.th.weak))
                    .selectable(true),
            );
            check_dblclick(cx, ui, r.rect, b.src.start);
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

fn render_list(cx: &mut Cx, ui: &mut egui::Ui, ordered: bool, start: u64, items: &[Item], id: egui::Id) {
    let size = cx.th.size;
    // 入れ子の深さは、親の項目が一時データに入れた値から決める
    let depth_id = egui::Id::new("md_list_depth");
    let depth: usize = ui.data(|d| d.get_temp(depth_id)).unwrap_or(0);
    let bullet = ["•", "◦", "▪"][depth % 3];
    let font = FontId::new(size, FontFamily::Proportional);
    let markers: Vec<String> = (0..items.len()).map(|i| format!("{}.", start + i as u64)).collect();
    let marker_w = if ordered {
        ui.fonts(|f| markers.iter().map(|m| f.layout_no_wrap(m.clone(), font.clone(), Color32::WHITE).size().x).fold(0.0, f32::max))
    } else {
        0.0
    };
    let margin = (size * 1.5).max(marker_w + size * 0.7);
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            ui.add_space(size * 0.2);
        }
        let top = ui.cursor().top();
        let left = ui.cursor().left();
        let row_h = ui.fonts(|f| f.row_height(&font)).max(size * 1.45);
        let right = left + margin - size * 0.4;
        match item.task {
            Some(checked) => {
                let s = size * 0.8;
                let r = egui::Rect::from_min_size(egui::pos2(right - s, top + (row_h - s) / 2.0), egui::vec2(s, s));
                paint_checkbox(ui, r, checked, &cx.th);
            }
            None => {
                let text = if ordered { markers[i].as_str() } else { bullet };
                ui.painter().text(
                    egui::pos2(right, top + row_h / 2.0),
                    egui::Align2::RIGHT_CENTER,
                    text,
                    font.clone(),
                    cx.th.text,
                );
            }
        }
        egui::Frame::none().inner_margin(egui::Margin { left: margin, ..Default::default() }).show(ui, |ui| {
            ui.data_mut(|d| d.insert_temp(depth_id, depth + 1));
            render_blocks(cx, ui, &item.blocks, id.with(i), true);
            ui.data_mut(|d| d.insert_temp(depth_id, depth));
        });
    }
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

/// セルの中の文字の左上の位置。左右は列の寄せ、上下は中央
fn cell_text_pos(cell: egui::Rect, size: egui::Vec2, align: Align, pad_x: f32) -> egui::Pos2 {
    let x = match align {
        Align::Center => cell.center().x - size.x / 2.0,
        Align::Right => cell.right() - pad_x - size.x,
        _ => cell.left() + pad_x,
    };
    egui::pos2(x, cell.center().y - size.y / 2.0)
}

type Cell = (std::sync::Arc<Galley>, Vec<LinkSpan>, Vec<Mark>);

/// 表を描く。`egui::Grid` は行の背景を前のフレームの高さで描き、罫線とずれるため使わない。
/// セルの文字を先に配置して列の幅・行の高さを決め、背景・罫線・文字を同じ座標から描く
fn render_table(
    cx: &mut Cx,
    ui: &mut egui::Ui,
    aligns: &[Align],
    head: &[Vec<Inline>],
    rows: &[Vec<Vec<Inline>>],
    id: egui::Id,
    src_start: usize,
) {
    let size = cx.th.size;
    let ncol = rows.iter().map(|r| r.len()).chain([head.len(), aligns.len()]).max().unwrap_or(0);
    if ncol == 0 {
        return;
    }
    let mk = |cells: &[Vec<Inline>], bold: bool, th: &Theme, ui: &egui::Ui| -> Vec<Cell> {
        (0..ncol)
            .map(|c| {
                let inl: &[Inline] = cells.get(c).map(|v| v.as_slice()).unwrap_or(&[]);
                let (mut j, links, marks) = build_job(inl, Base { size, color: th.text, bold }, th);
                j.wrap.max_width = f32::INFINITY;
                (ui.fonts(|f| f.layout_job(j)), links, marks)
            })
            .collect()
    };
    let mut table: Vec<Vec<Cell>> = vec![mk(head, true, &cx.th, ui)];
    table.extend(rows.iter().map(|r| mk(r, false, &cx.th, ui)));
    let sizes: Vec<Vec<egui::Vec2>> = table.iter().map(|r| r.iter().map(|c| c.0.size()).collect()).collect();
    let (xs, ys) = table_grid(&sizes, TABLE_PAD, size * 1.45);
    let total = egui::vec2(xs[xs.len() - 1], ys[ys.len() - 1]);
    // 色は、本文の色を背景 (パネル) に重ねて決める (ダーク・ライトで同じ考え方)
    let (panel, text) = (ui.visuals().panel_fill, cx.th.text);
    let head_bg = mix(panel, text, 0.12);
    let stripe_bg = mix(panel, text, 0.055);
    let border = Stroke::new(1.0, mix(panel, text, 0.35));
    let shown = egui::ScrollArea::horizontal().id_salt(id.with("table_scroll")).auto_shrink([true, true]).show(ui, |ui| {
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
            for (c, (galley, links, marks)) in line.iter().enumerate() {
                let cell = egui::Rect::from_min_max(at(xs[c], ys[r]), at(xs[c + 1], ys[r + 1]));
                let a = aligns.get(c).copied().unwrap_or(Align::None);
                let pos = cell_text_pos(cell, galley.size(), a, TABLE_PAD.x);
                if !ui.is_rect_visible(cell) {
                    continue;
                }
                let (bg, lines) = mark_shapes(pos, galley, marks);
                p.extend(bg);
                p.galley(pos, galley.clone(), text);
                p.extend(lines);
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
            Inline::Image { url: "a.png".into(), alt: "代替".into(), style: Style::default() },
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
            }),
            blk(BlockKind::Rule),
            blk(BlockKind::Html { raw: "<div>x</div>\n".into() }),
        ]);
        MdDoc { blocks }
    }

    fn run(ctx: &egui::Context, doc: &MdDoc, frames: usize) -> Vec<PreviewOutput> {
        run_with(ctx, doc, frames, &ViewOpts { font_size: 14.0, base_dir: None, scroll_to: None, set_scroll_y: None })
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
            size: 14.0,
            text: Color32::WHITE,
            strong: Color32::WHITE,
            weak: Color32::GRAY,
            link: Color32::BLUE,
            code_bg: Color32::BLACK,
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
            size: 14.0,
            text: Color32::WHITE,
            strong: Color32::WHITE,
            weak: Color32::GRAY,
            link: Color32::BLUE,
            code_bg: Color32::BLACK,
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
            Inline::Image { url: "a.png".into(), alt: "図".into(), style: link_style("u3") },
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
            Inline::Image { url: "images/a.svg".into(), alt: "図".into(), style: Style::default() },
            Inline::Image { url: "https://example.com/a.png".into(), alt: "外部".into(), style: link_style("#x") },
        ];
        MdDoc {
            blocks: vec![
                blk(BlockKind::Heading { level: 1, inlines: vec![t("見出し")] }),
                para(inlines),
                blk(BlockKind::Table {
                    aligns: vec![Align::None],
                    head: vec![vec![Inline::Text { text: "表".into(), style: link_style("b.md") }]],
                    rows: vec![vec![vec![t("1")]]],
                }),
            ],
        }
    }

    #[test]
    fn links_images_tables_render_without_input() {
        // 画像の読み込みを入れた文脈 (実ファイルは無い → 読み込み失敗で代替の文字になる)
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);
        let opts = ViewOpts { font_size: 14.0, base_dir: Some(std::path::PathBuf::from(r"D:\x\none")), scroll_to: None, set_scroll_y: None };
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
        let opts = ViewOpts { font_size: 14.0, base_dir: Some(dir.clone()), scroll_to: None, set_scroll_y: None };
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
            let opts = ViewOpts { font_size: 14.0, base_dir: None, scroll_to: Some(name.into()), set_scroll_y: None };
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
        let opts = ViewOpts { font_size: 14.0, base_dir: None, scroll_to: None, set_scroll_y: None };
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
        let plain = ViewOpts { font_size: 14.0, base_dir: None, scroll_to: None, set_scroll_y: None };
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
        let l = cell_text_pos(cell, sz, Align::Left, 10.0);
        let n = cell_text_pos(cell, sz, Align::None, 10.0);
        let c = cell_text_pos(cell, sz, Align::Center, 10.0);
        let r = cell_text_pos(cell, sz, Align::Right, 10.0);
        assert_eq!((l.x, n.x, c.x, r.x), (110.0, 110.0, 135.0, 160.0));
        for p in [l, n, c, r] {
            assert_eq!(p.y, 62.0);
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
        let plain = ViewOpts { font_size: 14.0, base_dir: None, scroll_to: None, set_scroll_y: None };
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
        blocks.push(para(vec![Inline::Image { url: "a.svg".into(), alt: "図".into(), style: Style::default() }]));
        let doc = MdDoc { blocks };
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);
        let opts = ViewOpts { font_size: 14.0, base_dir: Some(dir.clone()), scroll_to: None, set_scroll_y: None };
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
}
