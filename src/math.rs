//! LaTeX の数式を egui で描く部品（試作）
//!
//! 解析と組版は RaTeX（KaTeX 互換・純 Rust・MIT）に任せ、出てくる描画命令の一覧
//! （グリフ・線・矩形・パス）を tiny-skia で画像にして egui のテクスチャにする。
//! テクスチャは「数式・表示形式・物理ピクセルでの大きさ・色」ごとにキャッシュし、
//! 文字の大きさ・拡大率・ダーク／ライトが変わったときだけ描き直す。
//!
//! フォントは KaTeX のフォント（SIL OFL 1.1、`ratex-katex-fonts` に同梱）を使う。
//! KaTeX のフォントにない文字（`\text{日本語}` など）は、`set_fallback_font` で
//! 渡したフォントで寸法を測って描く。

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use eframe::egui;
use ratex_layout::{
    layout_with_fallback_metrics, to_display_list, validate_layout, FallbackGlyphMetrics,
    LayoutOptions,
};
use ratex_types::{Color as RColor, DisplayItem, DisplayList, MathStyle, PathCommand};
use tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, Stroke, Transform};

/// 数式の表示形式
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MathMode {
    /// 行内の `$...$`（総和・積分の添字は横に付き、分数は小さめ）
    Inline,
    /// ブロックの `$$...$$`（総和・積分の添字は上下に付く）
    Display,
}

/// 一つの数式を画像にした結果（物理ピクセル単位）
pub struct MathRaster {
    pub width: u32,
    pub height: u32,
    /// 乗算済みアルファの RGBA
    pub rgba: Vec<u8>,
    /// 数式の箱の幅・高さ（ベースラインより上）・深さ（ベースラインより下）
    pub box_width: f32,
    pub box_height: f32,
    pub box_depth: f32,
    /// 画像の端から数式の箱までの余白（斜体のはみ出しとアンチエイリアスのため）
    pub pad: f32,
}

// ---------------------------------------------------------------- フォント

static KATEX_FACES: OnceLock<HashMap<&'static str, ttf_parser::Face<'static>>> = OnceLock::new();
static FALLBACK_FONT: OnceLock<(Vec<u8>, u32)> = OnceLock::new();

const KATEX_FONT_NAMES: &[&str] = &[
    "AMS-Regular",
    "Caligraphic-Bold",
    "Caligraphic-Regular",
    "Fraktur-Bold",
    "Fraktur-Regular",
    "Main-Bold",
    "Main-BoldItalic",
    "Main-Italic",
    "Main-Regular",
    "Math-BoldItalic",
    "Math-Italic",
    "SansSerif-Bold",
    "SansSerif-Italic",
    "SansSerif-Regular",
    "Script-Regular",
    "Size1-Regular",
    "Size2-Regular",
    "Size3-Regular",
    "Size4-Regular",
    "Typewriter-Regular",
];

fn katex_faces() -> &'static HashMap<&'static str, ttf_parser::Face<'static>> {
    KATEX_FACES.get_or_init(|| {
        let mut m = HashMap::new();
        for &name in KATEX_FONT_NAMES {
            let file = format!("KaTeX_{name}.ttf");
            // 埋め込みのフォントは 'static で借用されている
            if let Some(std::borrow::Cow::Borrowed(bytes)) = ratex_katex_fonts::ttf_bytes(&file) {
                if let Ok(face) = ttf_parser::Face::parse(bytes, 0) {
                    m.insert(name, face);
                }
            }
        }
        m
    })
}

/// KaTeX のフォントにない文字（日本語など）に使うフォントを登録する（最初の 1 回だけ有効）。
/// `index` は .ttc の中の番号。
pub fn set_fallback_font(bytes: Vec<u8>, index: u32) {
    let _ = FALLBACK_FONT.set((bytes, index));
}

fn fallback_face() -> Option<ttf_parser::Face<'static>> {
    let (bytes, index) = FALLBACK_FONT.get()?;
    ttf_parser::Face::parse(bytes, *index).ok()
}

fn katex_has_char(c: char) -> bool {
    katex_faces().values().any(|f| f.glyph_index(c).is_some())
}

/// KaTeX のフォントにない文字の寸法（em 単位）を代わりのフォントから測る
fn fallback_metrics(src: &str) -> HashMap<char, FallbackGlyphMetrics> {
    let mut m = HashMap::new();
    let Some(face) = fallback_face() else {
        return m;
    };
    let upem = face.units_per_em() as f64;
    for c in src.chars() {
        if c.is_ascii() || m.contains_key(&c) || katex_has_char(c) {
            continue;
        }
        let Some(gid) = face.glyph_index(c) else {
            continue;
        };
        let adv = face.glyph_hor_advance(gid).unwrap_or(0) as f64 / upem;
        // 文字ごとの外形ではなくフォント全体の高さを使い、行の中で上下がそろうようにする
        let asc = 0.88_f64;
        let desc = 0.12_f64;
        m.insert(
            c,
            FallbackGlyphMetrics {
                width: adv,
                height: asc,
                depth: desc,
            },
        );
    }
    m
}

// ---------------------------------------------------------------- 組版

/// LaTeX の数式を組版して描画命令の一覧にする
pub fn layout_math(src: &str, mode: MathMode, color: egui::Color32) -> Result<DisplayList, String> {
    let ast = ratex_parser::parse(src).map_err(|e| e.message.clone())?;
    let [r, g, b, a] = color.to_srgba_unmultiplied();
    let opts = LayoutOptions {
        style: match mode {
            MathMode::Inline => MathStyle::Text,
            MathMode::Display => MathStyle::Display,
        },
        color: RColor {
            r: r as f32 / 255.0,
            g: g as f32 / 255.0,
            b: b as f32 / 255.0,
            a: a as f32 / 255.0,
        },
        ..Default::default()
    };
    let tree = layout_with_fallback_metrics(&ast, &opts, Arc::new(fallback_metrics(src)));
    validate_layout(&tree)?;
    Ok(to_display_list(&tree))
}

// ---------------------------------------------------------------- 画像にする

/// 数式を画像にする。`em_px` は 1em の物理ピクセル数（本文の文字の大きさ × 拡大率）。
pub fn render_math(
    src: &str,
    mode: MathMode,
    em_px: f32,
    color: egui::Color32,
) -> Result<MathRaster, String> {
    let list = layout_math(src, mode, color)?;
    rasterize(&list, em_px)
}

/// 画像の大きさの上限（物理ピクセル数）。巨大な数式でメモリを使い切らないようにする。
const MAX_PIXELS: u64 = 4096 * 4096;

pub fn rasterize(list: &DisplayList, em_px: f32) -> Result<MathRaster, String> {
    if !(em_px.is_finite() && em_px > 0.0) {
        return Err("文字の大きさが不正です".into());
    }
    let pad = (em_px * 0.15).ceil() + 1.0;
    let bw = list.width as f32 * em_px;
    let bh = list.height as f32 * em_px;
    let bd = list.depth as f32 * em_px;
    let w = (bw + 2.0 * pad).ceil().max(1.0);
    let h = (bh + bd + 2.0 * pad).ceil().max(1.0);
    if !(w.is_finite() && h.is_finite()) || (w as u64) * (h as u64) > MAX_PIXELS {
        return Err("数式が大きすぎます".into());
    }
    let mut pixmap = Pixmap::new(w as u32, h as u32).ok_or("画像を作れません")?;
    // 箱の左上を (pad, pad) に置く。描画命令の y は箱の上端からの距離（下向き）。
    let ox = pad;
    let oy = pad;
    let faces = katex_faces();
    let fallback = fallback_face();

    for item in &list.items {
        match item {
            DisplayItem::GlyphPath {
                x,
                y,
                scale,
                font,
                char_code,
                color,
            } => {
                let Some(ch) = char::from_u32(*char_code) else {
                    continue;
                };
                let size = em_px * *scale as f32;
                let px = ox + *x as f32 * em_px;
                let py = oy + *y as f32 * em_px;
                let paint = paint_of(color);
                let mut drawn = false;
                if let Some(face) = faces.get(font.as_str()) {
                    drawn = draw_glyph(&mut pixmap, face, ch, px, py, size, &paint);
                }
                if !drawn {
                    // KaTeX の別のフォント → 代わりのフォントの順に探す
                    if let Some(face) = faces.get("Main-Regular") {
                        drawn = draw_glyph(&mut pixmap, face, ch, px, py, size, &paint);
                    }
                }
                if !drawn {
                    if let Some(face) = &fallback {
                        draw_glyph(&mut pixmap, face, ch, px, py, size, &paint);
                    }
                }
            }
            DisplayItem::Line {
                x,
                y,
                width,
                thickness,
                color,
                dashed,
            } => {
                let t = (*thickness as f32 * em_px).max(1.0);
                let x0 = ox + *x as f32 * em_px;
                let yc = oy + *y as f32 * em_px;
                let w = *width as f32 * em_px;
                let paint = paint_of(color);
                if *dashed {
                    let dash = 4.0 * t;
                    let mut s = x0;
                    while s < x0 + w {
                        let e = (s + dash).min(x0 + w);
                        if let Some(r) = tiny_skia::Rect::from_xywh(s, yc - t / 2.0, e - s, t) {
                            pixmap.fill_rect(r, &paint, Transform::identity(), None);
                        }
                        s += 2.0 * dash;
                    }
                } else if let Some(r) = tiny_skia::Rect::from_xywh(x0, yc - t / 2.0, w, t) {
                    pixmap.fill_rect(r, &paint, Transform::identity(), None);
                }
            }
            DisplayItem::Rect {
                x,
                y,
                width,
                height,
                color,
            } => {
                if let Some(r) = tiny_skia::Rect::from_xywh(
                    ox + *x as f32 * em_px,
                    oy + *y as f32 * em_px,
                    *width as f32 * em_px,
                    *height as f32 * em_px,
                ) {
                    pixmap.fill_rect(r, &paint_of(color), Transform::identity(), None);
                }
            }
            DisplayItem::Path {
                x,
                y,
                commands,
                fill,
                color,
            } => {
                let bx = ox + *x as f32 * em_px;
                let by = oy + *y as f32 * em_px;
                let paint = paint_of(color);
                // 塗りのパスは MoveTo ごとに分けて塗る（向きの違う部品が打ち消し合わないように）
                let mut parts: Vec<&[PathCommand]> = Vec::new();
                if *fill {
                    let mut start = 0;
                    for i in 1..commands.len() {
                        if matches!(commands[i], PathCommand::MoveTo { .. }) {
                            parts.push(&commands[start..i]);
                            start = i;
                        }
                    }
                    parts.push(&commands[start..]);
                } else {
                    parts.push(commands);
                }
                for part in parts {
                    let Some(path) = build_path(part, bx, by, em_px) else {
                        continue;
                    };
                    if *fill {
                        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
                    } else {
                        let stroke = Stroke {
                            width: (0.04 * em_px).max(1.0),
                            ..Default::default()
                        };
                        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
                    }
                }
            }
        }
    }

    Ok(MathRaster {
        width: pixmap.width(),
        height: pixmap.height(),
        rgba: pixmap.take(),
        box_width: bw,
        box_height: bh,
        box_depth: bd,
        pad,
    })
}

fn paint_of(c: &RColor) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color_rgba8(
        (c.r.clamp(0.0, 1.0) * 255.0).round() as u8,
        (c.g.clamp(0.0, 1.0) * 255.0).round() as u8,
        (c.b.clamp(0.0, 1.0) * 255.0).round() as u8,
        (c.a.clamp(0.0, 1.0) * 255.0).round() as u8,
    );
    p.anti_alias = true;
    p
}

fn build_path(cmds: &[PathCommand], bx: f32, by: f32, em: f32) -> Option<tiny_skia::Path> {
    let mut b = PathBuilder::new();
    let p = |x: f64, y: f64| (bx + x as f32 * em, by + y as f32 * em);
    for c in cmds {
        match *c {
            PathCommand::MoveTo { x, y } => {
                let (x, y) = p(x, y);
                b.move_to(x, y);
            }
            PathCommand::LineTo { x, y } => {
                let (x, y) = p(x, y);
                b.line_to(x, y);
            }
            PathCommand::CubicTo {
                x1,
                y1,
                x2,
                y2,
                x,
                y,
            } => {
                let (x1, y1) = p(x1, y1);
                let (x2, y2) = p(x2, y2);
                let (x, y) = p(x, y);
                b.cubic_to(x1, y1, x2, y2, x, y);
            }
            PathCommand::QuadTo { x1, y1, x, y } => {
                let (x1, y1) = p(x1, y1);
                let (x, y) = p(x, y);
                b.quad_to(x1, y1, x, y);
            }
            PathCommand::Close => b.close(),
        }
    }
    b.finish()
}

/// グリフの輪郭を tiny-skia のパスにして塗る。描けたら true。
fn draw_glyph(
    pixmap: &mut Pixmap,
    face: &ttf_parser::Face,
    ch: char,
    x: f32,
    y: f32,
    size: f32,
    paint: &Paint,
) -> bool {
    let Some(gid) = face.glyph_index(ch) else {
        return false;
    };
    let s = size / face.units_per_em() as f32;
    let mut ob = Outline {
        b: PathBuilder::new(),
        x,
        y,
        s,
    };
    if face.outline_glyph(gid, &mut ob).is_none() {
        // 空白など輪郭のないグリフは「描けた」として扱う
        return face.glyph_hor_advance(gid).is_some();
    }
    if let Some(path) = ob.b.finish() {
        pixmap.fill_path(&path, paint, FillRule::Winding, Transform::identity(), None);
    }
    true
}

/// フォントの座標（y 上向き）を画像の座標（y 下向き）に直しながらパスを作る
struct Outline {
    b: PathBuilder,
    x: f32,
    y: f32,
    s: f32,
}

impl ttf_parser::OutlineBuilder for Outline {
    fn move_to(&mut self, x: f32, y: f32) {
        self.b.move_to(self.x + x * self.s, self.y - y * self.s);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.b.line_to(self.x + x * self.s, self.y - y * self.s);
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.b.quad_to(
            self.x + x1 * self.s,
            self.y - y1 * self.s,
            self.x + x * self.s,
            self.y - y * self.s,
        );
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.b.cubic_to(
            self.x + x1 * self.s,
            self.y - y1 * self.s,
            self.x + x2 * self.s,
            self.y - y2 * self.s,
            self.x + x * self.s,
            self.y - y * self.s,
        );
    }
    fn close(&mut self) {
        self.b.close();
    }
}

// ---------------------------------------------------------------- egui 向けのキャッシュ

/// egui に貼る数式（論理ポイント単位）
#[derive(Clone)]
pub struct MathTexture {
    pub texture: egui::TextureHandle,
    /// 数式の箱の幅
    pub width: f32,
    /// ベースラインより上の高さ
    pub ascent: f32,
    /// ベースラインより下の深さ
    pub descent: f32,
    /// 画像の端から箱までの余白
    pub pad: f32,
}

impl MathTexture {
    /// 箱の大きさ
    pub fn size(&self) -> egui::Vec2 {
        egui::vec2(self.width, self.ascent + self.descent)
    }

    /// 箱の左端・ベースラインの位置を指定して描く
    pub fn paint_at_baseline(&self, painter: &egui::Painter, left_baseline: egui::Pos2) {
        let tex = self.texture.size_vec2();
        let ppp = painter.ctx().pixels_per_point();
        // 物理ピクセルの境目にそろえて、にじまないようにする
        let min = egui::pos2(
            left_baseline.x - self.pad,
            left_baseline.y - self.ascent - self.pad,
        );
        let min = egui::pos2((min.x * ppp).round() / ppp, (min.y * ppp).round() / ppp);
        let rect = egui::Rect::from_min_size(min, tex / ppp);
        painter.image(
            self.texture.id(),
            rect,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            egui::Color32::WHITE,
        );
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    src: String,
    mode: MathMode,
    em_px_bits: u32,
    color: [u8; 4],
}

struct Entry {
    result: Result<MathTexture, String>,
    last_used: u64,
}

/// 数式の画像のキャッシュ。アプリに 1 つ持たせ、毎フレーム `begin_frame` を呼ぶ。
#[derive(Default)]
pub struct MathCache {
    map: HashMap<Key, Entry>,
    frame: u64,
    /// このフレームで描き直した数
    pub rendered_this_frame: usize,
}

impl MathCache {
    /// フレームの初めに呼ぶ。しばらく使われていない画像を捨てる。
    pub fn begin_frame(&mut self) {
        self.frame += 1;
        self.rendered_this_frame = 0;
        let f = self.frame;
        // 600 フレーム（約 10 秒）使われなかったものを捨てる
        self.map.retain(|_, e| f.saturating_sub(e.last_used) < 600);
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// 数式を egui のテクスチャにする（キャッシュがあればそれを返す）。
    /// `font_size` は本文の文字の大きさ（ポイント）。
    pub fn get(
        &mut self,
        ctx: &egui::Context,
        src: &str,
        mode: MathMode,
        font_size: f32,
        color: egui::Color32,
    ) -> Result<MathTexture, String> {
        let ppp = ctx.pixels_per_point();
        // KaTeX の 1em は本文より少し大きく見えるので、本文の大きさに合わせて 1.1 倍にする
        let em_px = (font_size * 1.1 * ppp * 4.0).round() / 4.0;
        let key = Key {
            src: src.to_owned(),
            mode,
            em_px_bits: em_px.to_bits(),
            color: color.to_array(),
        };
        let frame = self.frame;
        if let Some(e) = self.map.get_mut(&key) {
            e.last_used = frame;
            return e.result.clone();
        }
        self.rendered_this_frame += 1;
        let result = render_math(src, mode, em_px, color).map(|r| {
            let image = egui::ColorImage::from_rgba_premultiplied(
                [r.width as usize, r.height as usize],
                &r.rgba,
            );
            let texture = ctx.load_texture(
                format!("math:{src}"),
                image,
                // 物理ピクセルどおりに描くので、補間はしない
                egui::TextureOptions::NEAREST,
            );
            MathTexture {
                texture,
                width: r.box_width / ppp,
                ascent: r.box_height / ppp,
                descent: r.box_depth / ppp,
                pad: r.pad / ppp,
            }
        });
        self.map.insert(
            key,
            Entry {
                result: result.clone(),
                last_used: frame,
            },
        );
        result
    }
}

/// ブロックの数式（`$$...$$`）を中央に描く部品。解析できないときは元の文字列を赤で出す。
pub fn display_math(
    ui: &mut egui::Ui,
    cache: &mut MathCache,
    src: &str,
    font_size: f32,
) -> egui::Response {
    let color = ui.visuals().text_color();
    match cache.get(ui.ctx(), src, MathMode::Display, font_size, color) {
        Ok(m) => {
            let avail = ui.available_width();
            let margin = font_size * 0.5;
            let size = egui::vec2(avail.max(m.width), m.ascent + m.descent + 2.0 * margin);
            let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::hover());
            if ui.is_rect_visible(rect) {
                let left = rect.center().x - m.width / 2.0;
                let left = left.max(rect.left());
                m.paint_at_baseline(ui.painter(), egui::pos2(left, rect.top() + margin + m.ascent));
            }
            resp
        }
        Err(e) => error_label(ui, src, &e),
    }
}

/// 行内の文字列の一部分
#[derive(Debug, PartialEq, Eq)]
pub enum Segment<'a> {
    Text(std::borrow::Cow<'a, str>),
    Math(&'a str),
}

/// `$...$` を含む文字列を、文字と数式に分ける（Pandoc と同じ決まり）。
/// - 開きの `$` の直後と閉じの `$` の直前は空白でない
/// - 閉じの `$` の直後は数字でない（`$5 と $10` を数式にしない）
/// - `\$` は数式にしない `$` そのもの
pub fn split_inline_math(text: &str) -> Vec<Segment<'_>> {
    let mut out = Vec::new();
    let b = text.as_bytes();
    let mut buf = String::new();
    let mut plain_start = 0; // buf に移していない部分の先頭
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() && b[i + 1] == b'$' {
            buf.push_str(&text[plain_start..i]);
            buf.push('$');
            i += 2;
            plain_start = i;
            continue;
        }
        if b[i] == b'$' && i + 1 < b.len() && !b[i + 1].is_ascii_whitespace() && b[i + 1] != b'$' {
            // 閉じの $ を探す
            let mut j = i + 1;
            let mut close = None;
            while j < b.len() {
                if b[j] == b'\\' {
                    j += 2;
                    continue;
                }
                if b[j] == b'$' {
                    let prev_ws = b[j - 1].is_ascii_whitespace();
                    let next_digit = j + 1 < b.len() && b[j + 1].is_ascii_digit();
                    if !prev_ws && !next_digit {
                        close = Some(j);
                    }
                    break;
                }
                j += 1;
            }
            if let Some(j) = close {
                buf.push_str(&text[plain_start..i]);
                if !buf.is_empty() {
                    out.push(Segment::Text(std::mem::take(&mut buf).into()));
                }
                out.push(Segment::Math(&text[i + 1..j]));
                i = j + 1;
                plain_start = i;
                continue;
            }
        }
        i += 1;
    }
    buf.push_str(&text[plain_start..]);
    if !buf.is_empty() {
        out.push(Segment::Text(buf.into()));
    }
    out
}

/// 文字と行内の数式（`$...$`）が混ざった段落を、ベースラインをそろえて折り返して描く。
/// 本体のプレビューでの行内の組み方の参考実装。
pub fn inline_paragraph(
    ui: &mut egui::Ui,
    cache: &mut MathCache,
    text: &str,
    font_id: egui::FontId,
) -> egui::Response {
    enum Item {
        Text(Arc<egui::Galley>, f32),
        Math(MathTexture),
        Error(Arc<egui::Galley>, f32, String),
    }
    struct Placed {
        item: Item,
        x: f32,
        line: usize,
    }

    let color = ui.visuals().text_color();
    let err_color = ui.visuals().error_fg_color;
    let max_w = ui.available_width().max(font_id.size * 4.0);
    let ctx = ui.ctx().clone();

    // 文字は単語（英数字の並び）・空白・それ以外の 1 文字ごとに分けて、日本語も折り返せるようにする
    let mut tokens: Vec<(Item, f32, f32, f32, bool)> = Vec::new(); // (中身, 幅, 上, 下, 空白か)
    let text_item = |s: &str, c: egui::Color32| {
        let g = ctx.fonts(|f| f.layout_no_wrap(s.to_owned(), font_id.clone(), c));
        let base = g
            .rows
            .first()
            .and_then(|r| r.glyphs.first())
            .map(|gl| gl.pos.y)
            .unwrap_or(g.size().y * 0.8);
        (g, base)
    };
    for seg in split_inline_math(text) {
        match seg {
            Segment::Math(src) => match cache.get(&ctx, src, MathMode::Inline, font_id.size, color) {
                Ok(m) => {
                    let (w, a, d) = (m.width, m.ascent, m.descent);
                    tokens.push((Item::Math(m), w, a, d, false));
                }
                Err(e) => {
                    let (g, base) = text_item(&format!("${src}$"), err_color);
                    let (w, h) = (g.size().x, g.size().y);
                    tokens.push((Item::Error(g, base, e), w, base, h - base, false));
                }
            },
            Segment::Text(s) => {
                let mut start = 0;
                let mut chars = s.char_indices().peekable();
                while let Some((i, c)) = chars.next() {
                    let end = i + c.len_utf8();
                    let is_word = c.is_ascii_alphanumeric() || c.is_ascii_punctuation();
                    if is_word {
                        if let Some(&(_, n)) = chars.peek() {
                            if n.is_ascii_alphanumeric() || n.is_ascii_punctuation() {
                                continue;
                            }
                        }
                    }
                    let piece = &s[start..end];
                    start = end;
                    let (g, base) = text_item(piece, color);
                    let (w, h) = (g.size().x, g.size().y);
                    let ws = piece.chars().all(char::is_whitespace);
                    tokens.push((Item::Text(g, base), w, base, h - base, ws));
                }
            }
        }
    }

    // 行に分ける
    let (row_a, row_d) = {
        let (g, base) = text_item("Ag", color);
        (base, g.size().y - base)
    };
    let mut placed: Vec<Placed> = Vec::new();
    let mut lines: Vec<(f32, f32)> = vec![(row_a, row_d)];
    let mut x = 0.0;
    let mut width: f32 = 0.0;
    for (item, w, a, d, ws) in tokens {
        if x > 0.0 && x + w > max_w && !ws {
            lines.push((row_a, row_d));
            x = 0.0;
        }
        if x == 0.0 && ws && !placed.is_empty() {
            continue; // 行頭の空白は捨てる
        }
        let line = lines.len() - 1;
        let l = &mut lines[line];
        l.0 = l.0.max(a);
        l.1 = l.1.max(d);
        placed.push(Placed { item, x, line });
        x += w;
        width = width.max(x);
    }

    let gap = font_id.size * 0.15;
    let total_h: f32 = lines.iter().map(|(a, d)| a + d).sum::<f32>() + gap * (lines.len() - 1) as f32;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(max_w.min(width.max(1.0)), total_h), egui::Sense::hover());
    let mut tooltip = None;
    if ui.is_rect_visible(rect) {
        let mut baselines = Vec::with_capacity(lines.len());
        let mut y = rect.top();
        for (a, d) in &lines {
            baselines.push(y + a);
            y += a + d + gap;
        }
        let painter = ui.painter();
        let hover = ui.ctx().pointer_hover_pos();
        for p in placed {
            let bl = egui::pos2(rect.left() + p.x, baselines[p.line]);
            match p.item {
                Item::Text(g, base) => {
                    painter.galley(egui::pos2(bl.x, bl.y - base), g, color);
                }
                Item::Math(m) => m.paint_at_baseline(painter, bl),
                Item::Error(g, base, e) => {
                    let r = egui::Rect::from_min_size(egui::pos2(bl.x, bl.y - base), g.size());
                    if hover.is_some_and(|h| r.contains(h)) {
                        tooltip = Some(e);
                    }
                    painter.galley(r.min, g, err_color);
                }
            }
        }
    }
    match tooltip {
        Some(e) => resp.on_hover_text(e),
        None => resp,
    }
}

/// 解析できなかった数式を、元の文字列と理由で示す
pub fn error_label(ui: &mut egui::Ui, src: &str, err: &str) -> egui::Response {
    ui.label(
        egui::RichText::new(src)
            .monospace()
            .color(ui.visuals().error_fg_color),
    )
    .on_hover_text(err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_representative_formulas() {
        for src in [
            r"\frac{a}{b}",
            r"x^2 + y_i",
            r"\sqrt{2}\ \sqrt[3]{x}",
            r"\sum_{k=1}^{n} k",
            r"\int_0^\infty e^{-x^2}\,dx",
            r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}",
            r"\alpha\beta\gamma\Omega",
        ] {
            for mode in [MathMode::Inline, MathMode::Display] {
                let r = render_math(src, mode, 32.0, egui::Color32::BLACK)
                    .unwrap_or_else(|e| panic!("{src}: {e}"));
                assert!(r.box_width > 0.0, "{src}");
                // 何かが描かれている（すべて透明ではない）
                assert!(r.rgba.chunks(4).any(|p| p[3] > 0), "{src}");
            }
        }
    }

    #[test]
    fn splits_inline_math() {
        use Segment::*;
        assert_eq!(
            split_inline_math("a $x^2$ b"),
            vec![Text("a ".into()), Math("x^2"), Text(" b".into())]
        );
        // 金額は数式にしない
        assert_eq!(split_inline_math("$5 と $10"), vec![Text("$5 と $10".into())]);
        // \$ はそのまま $
        assert_eq!(split_inline_math(r"\$x\$"), vec![Text("$x$".into())]);
        // 閉じがなければ文字のまま
        assert_eq!(split_inline_math("$x"), vec![Text("$x".into())]);
    }

    #[test]
    fn reports_parse_error() {
        assert!(render_math(r"\frac{a}{", MathMode::Inline, 32.0, egui::Color32::BLACK).is_err());
    }
}
