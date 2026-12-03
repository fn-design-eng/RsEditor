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
}

/// 行内の文字 (`LayoutJob` の文字の位置。文字数) の範囲とリンクの行き先
#[derive(Clone, Debug, PartialEq)]
struct LinkSpan {
    start: usize,
    end: usize,
    url: String,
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
fn build_job(inlines: &[Inline], base: Base, th: &Theme) -> (LayoutJob, Vec<LinkSpan>) {
    let mut job = LayoutJob::default();
    let mut links: Vec<LinkSpan> = Vec::new();
    // リンクの範囲を、追加した文字の範囲で記録する
    let mut add = |job: &mut LayoutJob, text: &str, fmt: TextFormat, link: Option<&String>| {
        let start = job.text.chars().count();
        job.append(text, 0.0, fmt);
        if let Some(url) = link {
            let end = job.text.chars().count();
            match links.last_mut() {
                Some(l) if l.end == start && &l.url == url => l.end = end,
                _ => links.push(LinkSpan { start, end, url: url.clone() }),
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
                if style.code {
                    fmt.font_id = FontId::new(base.size * 0.92, FontFamily::Monospace);
                    fmt.background = th.code_bg;
                } else if strong && th.bold_font {
                    fmt.font_id = FontId::new(base.size, bold_family.clone());
                }
                if strong && !th.bold_font && !style.code {
                    fmt.color = th.strong;
                }
                if style.link.is_some() {
                    fmt.color = th.link;
                    fmt.underline = Stroke::new(1.0, th.link);
                }
                if style.strike {
                    fmt.strikethrough = Stroke::new(1.0, fmt.color);
                }
                add(&mut job, text, fmt, style.link.as_ref());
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
                    add(&mut job, j, fmt, None);
                }
            }
            Inline::HardBreak => {
                let fmt = TextFormat {
                    font_id: FontId::new(base.size, FontFamily::Proportional),
                    color: base.color,
                    line_height: line_h,
                    ..Default::default()
                };
                add(&mut job, "\n", fmt, None);
            }
            Inline::Image { alt, style, .. } => {
                let mut fmt = TextFormat {
                    font_id: FontId::new(base.size, FontFamily::Proportional),
                    color: th.weak,
                    line_height: line_h,
                    ..Default::default()
                };
                if style.link.is_some() {
                    fmt.underline = Stroke::new(1.0, th.weak);
                }
                add(&mut job, &format!("[画像: {alt}]"), fmt, style.link.as_ref());
            }
            Inline::Html(raw) => {
                let fmt = TextFormat {
                    font_id: FontId::new(base.size * 0.92, FontFamily::Monospace),
                    color: th.weak,
                    line_height: line_h,
                    ..Default::default()
                };
                add(&mut job, raw, fmt, None);
            }
        }
    }
    (job, links)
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
    let mut cx = Cx { th, out: &mut out, opts, slugger: AnchorSlugger::default(), content_top: 0.0 };
    let mut area = egui::ScrollArea::vertical().id_salt(id_salt).auto_shrink([false, false]);
    if let (Some(y), None) = (opts.set_scroll_y, opts.scroll_to.as_ref()) {
        area = area.vertical_scroll_offset(y.max(0.0));
    }
    let shown = area.show(ui, |ui| {
            cx.content_top = ui.cursor().top();
            egui::Frame::none().inner_margin(12.0).show(ui, |ui| {
                // 間隔は自分で決める
                ui.spacing_mut().item_spacing.y = 0.0;
                render_blocks(&mut cx, ui, &doc.blocks, id_salt, false);
            });
        });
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
fn add_job(cx: &mut Cx, ui: &mut egui::Ui, job: LayoutJob, links: &[LinkSpan]) -> egui::Response {
    let galley = ui.fonts(|f| f.layout_job(job));
    let r = ui.add(Label::new(galley.clone()).selectable(true));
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
    let (mut job, links) = build_job(inlines, base, &cx.th);
    job.wrap.max_width = ui.available_width();
    add_job(cx, ui, job, &links)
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

/// ラスター画像の縦横 (ヘッダーだけ読む)。読めなければ `None`。更新日時が変わったときだけ読み直す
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
        *dims = image::image_dimensions(path).ok();
        return *dims;
    }
    let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    let dims = image::image_dimensions(path).ok();
    if map.len() > 256 {
        map.clear();
    }
    map.insert(path.to_path_buf(), (mtime, now, dims));
    dims
}

/// 画像: ラスターは元の大きさで、幅が欄 (`avail`) より大きければ縮める (拡大はしない)。
/// SVG は欄の幅に合わせて描く (描く大きさはテクスチャの上限 `max_side` 以内にする)
fn local_image(uri: String, avail: f32, svg: bool, max_side: f32) -> egui::Image<'static> {
    if svg {
        egui::Image::from_uri(uri).max_size(egui::vec2(avail.min(max_side), max_side))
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
fn image_loadable(ui: &egui::Ui, uri: &str, svg: bool) -> bool {
    let max_side = max_side_points(ui);
    local_image(uri.to_owned(), ui.available_width(), svg, max_side)
        .load_for_size(ui.ctx(), egui::vec2(ui.available_width().min(max_side), max_side))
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
        if !image_loadable(ui, &uri, svg) {
            continue; // 代替の文字のまま、文字の塊に含める
        }
        if start < i {
            rect = rect.union(text_label(cx, ui, &inlines[start..i], base).rect);
        }
        start = i + 1;
        let img = local_image(uri, ui.available_width(), svg, max_side_points(ui)).sense(egui::Sense::click());
        let r = ui.add(img);
        match &style.link {
            Some(l) if r.hovered() => link_response(cx, ui, &r, l),
            None if !alt.is_empty() => {
                let _ = r.clone().on_hover_text(alt.as_str());
            }
            _ => {}
        }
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
            let rect = render_inlines(cx, ui, inlines, Base { size: size * scale, color, bold: true });
            check_dblclick(cx, ui, rect, b.src.start);
            // `#名前` のリンクの行き先
            let slug = cx.slugger.next(&plain_text(inlines));
            if !cx.out.scrolled && cx.opts.scroll_to.as_deref() == Some(slug.as_str()) {
                ui.scroll_to_rect(rect, Some(egui::Align::TOP));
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
    let mk = |cells: &[Vec<Inline>], bold: bool, th: &Theme| -> Vec<(LayoutJob, Vec<LinkSpan>)> {
        (0..ncol)
            .map(|c| {
                let inl: &[Inline] = cells.get(c).map(|v| v.as_slice()).unwrap_or(&[]);
                let (mut j, links) = build_job(inl, Base { size, color: th.text, bold }, th);
                j.wrap.max_width = f32::INFINITY;
                (j, links)
            })
            .collect()
    };
    let head_jobs = mk(head, true, &cx.th);
    let row_jobs: Vec<Vec<(LayoutJob, Vec<LinkSpan>)>> = rows.iter().map(|r| mk(r, false, &cx.th)).collect();
    // 列の幅 (一番広いセルに合わせる)
    let mut widths = vec![0.0f32; ncol];
    ui.fonts(|f| {
        for r in std::iter::once(&head_jobs).chain(row_jobs.iter()) {
            for (c, (j, _)) in r.iter().enumerate() {
                widths[c] = widths[c].max(f.layout_job(j.clone()).size().x);
            }
        }
    });
    // 色は、本文の色を背景 (パネル) に重ねて決める (ダーク・ライトで同じ考え方)
    let (panel, text) = (ui.visuals().panel_fill, cx.th.text);
    let head_bg = mix(panel, text, 0.12);
    let stripe_bg = mix(panel, text, 0.055);
    let border = Stroke::new(1.0, mix(panel, text, 0.35));
    let spacing = egui::vec2(22.0, 10.0);
    let fr = egui::Frame::none().stroke(border).inner_margin(6.0).show(ui, |ui| {
        egui::ScrollArea::horizontal().id_salt(id.with("table_scroll")).auto_shrink([true, true]).show(ui, |ui| {
            // 各セルの範囲 (罫線を引くために持つ)
            let mut cells: Vec<Vec<egui::Rect>> = Vec::new();
            egui::Grid::new(id.with("table"))
                .spacing(spacing)
                .with_row_color(move |row, _| match row {
                    0 => Some(head_bg),
                    r if r % 2 == 0 => Some(stripe_bg),
                    _ => None,
                })
                .show(ui, |ui| {
                    for r in std::iter::once(&head_jobs).chain(row_jobs.iter()) {
                        let mut line = Vec::with_capacity(ncol);
                        for (c, (j, links)) in r.iter().enumerate() {
                            let a = match aligns.get(c).copied().unwrap_or(Align::None) {
                                Align::Center => egui::Align::Center,
                                Align::Right => egui::Align::Max,
                                _ => egui::Align::Min,
                            };
                            let w = widths[c];
                            let cell = ui.allocate_ui_with_layout(egui::vec2(w, 0.0), egui::Layout::top_down(a), |ui| {
                                ui.set_width(w);
                                add_job(cx, ui, j.clone(), links);
                            });
                            line.push(cell.response.rect);
                        }
                        cells.push(line);
                        ui.end_row();
                    }
                });
            // セルの罫線 (列の間・行の間)
            if let (Some(first), Some(last)) = (cells.first().and_then(|r| r.first()), cells.last().and_then(|r| r.last())) {
                let p = ui.painter();
                let (left, right) = (first.left() - spacing.x / 2.0, last.right() + spacing.x / 2.0);
                let (top, bottom) = (first.top() - spacing.y / 2.0, cells.last().map_or(0.0, |r| r.iter().map(|c| c.bottom()).fold(0.0, f32::max)) + spacing.y / 2.0);
                for r in &cells[..cells.len() - 1] {
                    let y = r.iter().map(|c| c.bottom()).fold(f32::MIN, f32::max) + spacing.y / 2.0;
                    p.hline(left..=right, y, border);
                }
                if let Some(r0) = cells.first() {
                    for c in &r0[..r0.len().saturating_sub(1)] {
                        p.vline(c.right() + spacing.x / 2.0, top..=bottom, border);
                    }
                }
            }
        });
    });
    check_dblclick(cx, ui, fr.response.rect, src_start);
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
        let (j, _) = build_job(&[t("こんにちは"), Inline::SoftBreak, t("世界")], base, &th);
        assert_eq!(j.text, "こんにちは世界");
        let (j, _) = build_job(&[t("hello"), Inline::SoftBreak, t("world")], base, &th);
        assert_eq!(j.text, "hello world");
        let (j, _) = build_job(&[t("a"), Inline::HardBreak, t("b")], base, &th);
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
        let (job, links) = build_job(&inl, base, &test_theme());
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
}
