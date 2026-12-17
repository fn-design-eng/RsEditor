//! LaTeX の数式を egui で描く部品（試作）
//!
//! 解析と組版は RaTeX（KaTeX 互換・純 Rust・MIT）に任せ、出てくる描画命令の一覧
//! （グリフ・線・矩形・パス）を tiny-skia で画像にして egui のテクスチャにする。
//! 組版の結果と画像は「数式・表示形式・物理ピクセルでの大きさ・色」ごとにキャッシュし、
//! 文字の大きさ・拡大率・ダーク／ライトが変わったときだけ作り直す。
//! 画像は画面に見える数式だけ作る。
//!
//! フォントは KaTeX のフォント（SIL OFL 1.1、`ratex-katex-fonts` に同梱）を使う。
//! KaTeX のフォントにない文字（`\text{日本語}` など）は、`set_fallback_font` で
//! 渡したフォントで寸法を測って描く。化学式（mhchem の `\ce{...}`）も書ける。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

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
    /// アルファを乗算していない sRGB の RGBA（egui の `ColorImage::from_rgba_unmultiplied` に渡す）
    pub rgba: Vec<u8>,
}

// ---------------------------------------------------------------- フォント

static KATEX_FACES: OnceLock<HashMap<&'static str, ttf_parser::Face<'static>>> = OnceLock::new();
static FALLBACK_FONT: OnceLock<(&'static [u8], u32)> = OnceLock::new();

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
///
/// 和文のフォントは数 MB あるので、egui にも同じバイト列を `FontData::from_static` で渡し、
/// 複製しないで共有する（起動時に 1 回 `Vec::leak` する。プログラムの終わりまで使うので漏れではない）。
pub fn set_fallback_font(bytes: &'static [u8], index: u32) {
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
    // 和文のフォントは OS/2 の typo の上端・下端が全角の枠（合わせて 1em）になっていることが多い。
    // そうなっていれば全角の枠を、そうでなければ文字ごとの外形を高さ・深さに使う。
    let em_box = match (face.typographic_ascender(), face.typographic_descender()) {
        (Some(a), Some(d)) if a > 0 && d <= 0 => {
            let (a, d) = (a as f64 / upem, -d as f64 / upem);
            ((a + d - 1.0).abs() < 0.1).then_some((a, d))
        }
        _ => None,
    };
    for c in src.chars() {
        if c.is_ascii() || m.contains_key(&c) || katex_has_char(c) {
            continue;
        }
        let Some(gid) = face.glyph_index(c) else {
            continue;
        };
        let adv = face.glyph_hor_advance(gid).unwrap_or(0) as f64 / upem;
        let (asc, desc) = em_box.unwrap_or_else(|| match face.glyph_bounding_box(gid) {
            Some(b) => (
                (b.y_max as f64 / upem).max(0.0),
                (-(b.y_min as f64) / upem).max(0.0),
            ),
            None => (0.88, 0.12),
        });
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
#[allow(dead_code)] // 本体では使わない (examples/math_demo.rs とテストが使う)
pub fn render_math(
    src: &str,
    mode: MathMode,
    em_px: f32,
    color: egui::Color32,
) -> Result<MathRaster, String> {
    let list = layout_math(src, mode, color)?;
    rasterize(&list, em_px)
}

/// 画像の面積の上限（物理ピクセル数）。巨大な数式でメモリを使い切らないようにする。
const MAX_PIXELS: u64 = 4096 * 4096;
/// 画像の一辺の上限（物理ピクセル）。GPU のテクスチャの上限（`max_texture_side`）がこれより
/// 小さければ、そちらに合わせる。
const MAX_SIDE: u32 = 8192;

/// 数式の箱（幅・高さ・深さ）と、画像の箱の外の余白（左・上・右・下）。物理ピクセル
#[derive(Clone, Copy)]
struct Metrics {
    bw: f32,
    bh: f32,
    bd: f32,
    pad_l: f32,
    pad_t: f32,
    pad_r: f32,
    pad_b: f32,
    /// インクが箱からはみ出している量（左・上・右・下）。当たり判定に使う
    ink: [f32; 4],
}

/// 箱からはみ出した字形などを描く余白の上限（em）。これより外は切れる
/// （遠くに置かれた命令で画像が巨大にならないように）
const MAX_OVERHANG_EM: f64 = 2.0;

fn box_metrics(list: &DisplayList, em_px: f32) -> Metrics {
    let base = (em_px * 0.15).ceil() + 1.0;
    let (l, t, r, b) = overhang(list);
    let px = |em: f64| (em * em_px as f64).ceil() as f32;
    Metrics {
        bw: (list.width * em_px as f64) as f32,
        bh: (list.height * em_px as f64) as f32,
        bd: (list.depth * em_px as f64) as f32,
        pad_l: base + px(l),
        pad_t: base + px(t),
        pad_r: base + px(r),
        pad_b: base + px(b),
        ink: [px(l), px(t), px(r), px(b)],
    }
}

/// 描画命令のインクが箱からはみ出している量（em。左・上・右・下）。
/// 例えば `\kern-1em x\kern1em` は、幅は正でも x が箱の左に出る
fn overhang(list: &DisplayList) -> (f64, f64, f64, f64) {
    let w = list.width;
    let hh = list.height + list.depth;
    let (mut x0, mut y0, mut x1, mut y1) = (0.0f64, 0.0f64, w.max(0.0), hh.max(0.0));
    let mut add = |xa: f64, ya: f64, xb: f64, yb: f64| {
        if [xa, ya, xb, yb].iter().all(|v| v.is_finite()) {
            x0 = x0.min(xa.min(xb));
            y0 = y0.min(ya.min(yb));
            x1 = x1.max(xa.max(xb));
            y1 = y1.max(ya.max(yb));
        }
    };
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
                ..
            } => {
                if let Some((face, ch)) = find_glyph(faces, fallback.as_ref(), font, *char_code) {
                    if let Some(bb) = face.glyph_index(ch).and_then(|g| face.glyph_bounding_box(g)) {
                        let s = *scale / face.units_per_em() as f64;
                        add(
                            x + bb.x_min as f64 * s,
                            y - bb.y_max as f64 * s,
                            x + bb.x_max as f64 * s,
                            y - bb.y_min as f64 * s,
                        );
                    }
                }
            }
            DisplayItem::Line {
                x, y, width, thickness, ..
            } => add(*x, y - thickness / 2.0, x + width, y + thickness / 2.0),
            DisplayItem::Rect {
                x, y, width, height, ..
            } => add(*x, *y, x + width, y + height),
            DisplayItem::Path { x, y, commands, .. } => {
                for c in commands {
                    let pts: &[(f64, f64)] = &match *c {
                        PathCommand::MoveTo { x, y } | PathCommand::LineTo { x, y } => vec![(x, y)],
                        PathCommand::CubicTo {
                            x1,
                            y1,
                            x2,
                            y2,
                            x,
                            y,
                        } => vec![(x1, y1), (x2, y2), (x, y)],
                        PathCommand::QuadTo { x1, y1, x, y } => vec![(x1, y1), (x, y)],
                        PathCommand::Close => vec![],
                    };
                    for &(px, py) in pts {
                        add(x + px, y + py, x + px, y + py);
                    }
                }
            }
        }
    }
    let c = |v: f64| v.clamp(0.0, MAX_OVERHANG_EM);
    (c(-x0), c(-y0), c(x1 - w.max(0.0)), c(y1 - hh.max(0.0)))
}

/// 描画命令のグリフを描くフォントと文字を探す。
/// 数式用の英数字（𝐀 など）は、KaTeX のフォントの中では ASCII の字形で入っている。
/// 指定のフォント → 数式用の英数字のフォント → Main-Regular → 代わりのフォントの順
fn find_glyph<'f>(
    faces: &'f HashMap<&'static str, ttf_parser::Face<'static>>,
    fallback: Option<&'f ttf_parser::Face<'static>>,
    font: &str,
    char_code: u32,
) -> Option<(&'f ttf_parser::Face<'static>, char)> {
    let mut tries: Vec<(&str, u32)> = Vec::with_capacity(3);
    match ratex_font::FontId::parse(font) {
        Some(fid) => tries.push((font, ratex_font::katex_ttf_glyph_char(fid, char_code) as u32)),
        None => tries.push((font, char_code)),
    }
    if let Some((fid, c)) = ratex_font::font_and_metric_for_mathematical_alphanumeric(char_code) {
        tries.push((fid.as_str(), c));
    }
    tries.push(("Main-Regular", char_code));
    for (name, code) in tries {
        if let (Some(face), Some(ch)) = (faces.get(name), char::from_u32(code)) {
            if face.glyph_index(ch).is_some() {
                return Some((face, ch));
            }
        }
    }
    let ch = char::from_u32(char_code)?;
    fallback.filter(|f| f.glyph_index(ch).is_some()).map(|f| (f, ch))
}

/// 画像の大きさ（物理ピクセル）。大きすぎて画像にできなければ Err。
#[allow(dead_code)] // 本体では使わない (examples/math_demo.rs とテストが使う)
fn raster_size(list: &DisplayList, em_px: f32, max_side: u32) -> Result<(u32, u32), String> {
    if !(em_px.is_finite() && em_px > 0.0) {
        return Err("文字の大きさが不正です".into());
    }
    checked_size(&box_metrics(list, em_px), max_side)
}

/// 箱と余白から、画像の大きさ（物理ピクセル）を求める。大きすぎて画像にできなければ Err。
fn checked_size(m: &Metrics, max_side: u32) -> Result<(u32, u32), String> {
    // 箱の寸法そのものが有限であること（-∞ の幅などを UI に渡さない）
    if ![m.bw, m.bh, m.bd, m.pad_l, m.pad_t, m.pad_r, m.pad_b].iter().all(|v| v.is_finite()) {
        return Err("数式が大きすぎます".into());
    }
    let w = (m.bw as f64 + m.pad_l as f64 + m.pad_r as f64).ceil().max(1.0);
    let h = (m.bh as f64 + m.bd as f64 + m.pad_t as f64 + m.pad_b as f64).ceil().max(1.0);
    let max = max_side.min(MAX_SIDE) as f64;
    // 整数にする前に、有限であることと一辺の上限を確かめる（両辺が上限以下なら面積は u64 に収まる）
    if !(w.is_finite() && h.is_finite()) || w > max || h > max {
        return Err("数式が大きすぎます".into());
    }
    let (w, h) = (w as u32, h as u32);
    if w as u64 * h as u64 > MAX_PIXELS {
        return Err("数式が大きすぎます".into());
    }
    Ok((w, h))
}

#[allow(dead_code)] // 本体では使わない (examples/math_demo.rs とテストが使う)
pub fn rasterize(list: &DisplayList, em_px: f32) -> Result<MathRaster, String> {
    if !(em_px.is_finite() && em_px > 0.0) {
        return Err("文字の大きさが不正です".into());
    }
    rasterize_with(list, em_px, &box_metrics(list, em_px), MAX_SIDE)
}

/// 組版のときに求めた箱と余白（`m`）を使って画像にする（インクの範囲を調べ直さない）
fn rasterize_with(list: &DisplayList, em_px: f32, m: &Metrics, max_side: u32) -> Result<MathRaster, String> {
    let (w, h) = checked_size(m, max_side)?;
    let mut pixmap = Pixmap::new(w, h).ok_or("画像を作れません")?;
    // 箱の左上を (左の余白, 上の余白) に置く。描画命令の y は箱の上端からの距離（下向き）。
    let ox = m.pad_l;
    let oy = m.pad_t;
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
                let size = em_px * *scale as f32;
                let px = ox + *x as f32 * em_px;
                let py = oy + *y as f32 * em_px;
                let paint = paint_of(color);
                if let Some((face, ch)) = find_glyph(faces, fallback.as_ref(), font, *char_code) {
                    draw_glyph(&mut pixmap, face, ch, px, py, size, &paint);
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
                let yc = oy + *y as f32 * em_px;
                let paint = paint_of(color);
                if *dashed {
                    draw_dashed(&mut pixmap, ox as f64 + *x * em_px as f64, *width * em_px as f64, yc, t, &paint);
                } else if let Some(r) = tiny_skia::Rect::from_xywh(
                    ox + *x as f32 * em_px,
                    yc - t / 2.0,
                    *width as f32 * em_px,
                    t,
                ) {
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

    // tiny-skia は sRGB の値にそのままアルファを掛けている。egui の乗算済みの色（線形の空間で
    // 掛ける）とは違うので、いったん乗算前に戻して渡す（明るい文字の縁が暗くならないように）。
    let mut rgba = Vec::with_capacity(pixmap.pixels().len() * 4);
    for p in pixmap.pixels() {
        let c = p.demultiply();
        rgba.extend_from_slice(&[c.red(), c.green(), c.blue(), c.alpha()]);
    }
    Ok(MathRaster {
        width: w,
        height: h,
        rgba,
    })
}

/// 破線（`\hdashline`）を描く。画像の外の部分は描かない（遠くに置かれた線で止まらないように）。
fn draw_dashed(pixmap: &mut Pixmap, x0: f64, w: f64, yc: f32, t: f32, paint: &Paint) {
    let dash = 4.0 * t as f64;
    let period = 2.0 * dash;
    let x1 = x0 + w;
    let lo = x0.max(0.0);
    let hi = x1.min(pixmap.width() as f64);
    if !(x0.is_finite() && x1.is_finite() && period > 0.0) || hi <= lo {
        return;
    }
    // 画像に掛かる区間の番号だけを回す（回数は画像の幅 / 周期 + 2 以下）
    let k0 = ((lo - x0) / period).floor().max(0.0) as u64;
    let k1 = ((hi - x0) / period).ceil().max(0.0) as u64;
    for k in k0..k1 {
        let s = (x0 + k as f64 * period).max(lo);
        let e = (x0 + k as f64 * period + dash).min(x1).min(hi);
        if e <= s {
            continue;
        }
        if let Some(r) = tiny_skia::Rect::from_xywh(s as f32, yc - t / 2.0, (e - s) as f32, t) {
            pixmap.fill_rect(r, paint, Transform::identity(), None);
        }
    }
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

/// 組版した数式の箱（論理ポイント単位）。描くときは `MathCache::paint` に渡す。
#[derive(Clone)]
pub struct MathBox {
    /// 数式の箱の幅
    pub width: f32,
    /// ベースラインより上の高さ
    pub ascent: f32,
    /// ベースラインより下の深さ
    pub descent: f32,
    /// 画像の端から箱までの余白（左・上・右・下）
    pads: [f32; 4],
    /// インクが箱からはみ出している量（左・上・右・下）
    ink: [f32; 4],
    key: Key,
}

impl MathBox {
    /// 箱の大きさ
    pub fn size(&self) -> egui::Vec2 {
        egui::vec2(self.width, self.ascent + self.descent)
    }

    /// 箱の左端・ベースラインの y を `y` に置いて描いたとき、実際に描かれるベースラインの y
    /// (画像の上端を物理ピクセルの境目にそろえるので、少し動く)
    #[cfg(test)]
    pub fn painted_baseline_y(&self, y: f32, ppp: f32) -> f32 {
        let top = y - self.ascent - self.pads[1];
        (top * ppp).round() / ppp + self.pads[1] + self.ascent
    }

    /// 箱の左端・ベースラインに置いたときの、マウスが反応する範囲
    /// （箱と、箱からはみ出したインクの範囲。透明な余白は含めない）
    pub fn hit_rect(&self, left_baseline: egui::Pos2) -> egui::Rect {
        let [l, t, r, b] = self.ink;
        egui::Rect::from_min_max(
            egui::pos2(left_baseline.x - l, left_baseline.y - self.ascent - t),
            egui::pos2(left_baseline.x + self.width + r, left_baseline.y + self.descent + b),
        )
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Key {
    src: String,
    mode: MathMode,
    em_px_bits: u32,
    color: [u8; 4],
}

impl Key {
    fn em_px(&self) -> f32 {
        f32::from_bits(self.em_px_bits)
    }
    fn color(&self) -> egui::Color32 {
        let [r, g, b, a] = self.color;
        egui::Color32::from_rgba_premultiplied(r, g, b, a)
    }
}

/// 1 つの数式の描画命令の数の上限。これを超える数式は描かない（メモリと時間を使い切らないように）。
const MAX_ITEMS: usize = 100_000;

/// マクロを定義している数式（短くても展開すると重くなることがあるので、別のスレッドで組む）
fn defines_macros(src: &str) -> bool {
    ["\\def", "\\gdef", "\\edef", "\\xdef", "\\let", "newcommand", "\\providecommand", "\\DeclareMathOperator"]
        .iter()
        .any(|m| src.contains(m))
}

/// 組版して、画像にできる大きさか確かめる
fn lay_out(key: &Key, max_side: u32) -> Result<Laid, String> {
    let list = layout_math(&key.src, key.mode, key.color())?;
    if list.items.len() > MAX_ITEMS {
        return Err("数式が大きすぎます".into());
    }
    let em_px = key.em_px();
    // インクの範囲を調べるのはここで 1 回だけ（画像の大きさの判定や画像化でも使い回す）
    let m = box_metrics(&list, em_px);
    let size = checked_size(&m, max_side)?;
    // 数式の中の負のカーンはよいが、箱の幅が負だと後ろの文字が前に戻ってしまう
    if m.bw < 0.0 {
        return Err("数式の幅が負です".into());
    }
    Ok(Laid {
        list: Some(Arc::new(list)),
        m,
        size,
        image: Image::None,
    })
}

/// 数式の画像の状態
enum Image {
    /// まだ作っていない（画面に出たら作る）
    None,
    /// 別のスレッドで作っている
    Pending,
    /// できている（テクスチャと、その大きさ（バイト））
    Ready(egui::TextureHandle, usize),
}

/// 組版した数式（大きさは物理ピクセル）
struct Laid {
    /// 描画命令。画像を作ったあとや、しばらく画面に出ないときは捨てる（必要になったら組み直す）
    list: Option<Arc<DisplayList>>,
    /// 箱・余白・インクのはみ出し
    m: Metrics,
    /// 画像の大きさ（物理ピクセル）
    size: (u32, u32),
    image: Image,
}

enum State {
    /// 別のスレッドで組版している（その間は仮の大きさ）
    Laying,
    Laid(Laid),
    /// 解析の誤りや、大きすぎて描けないこと
    Failed(String),
}

struct Entry {
    state: State,
    /// 今の別スレッドの仕事の番号（0 はなし）。これと違う番号の結果は捨てる
    job: u64,
    /// 作られたフレーム
    born: u64,
    /// 最後に `get` されたフレーム
    last_used: u64,
    /// 最後に画面に描かれたフレーム
    last_painted: u64,
}

/// 別のスレッドでする仕事
enum Task {
    /// 組版だけ（長い数式や、組版の持ち時間を超えたとき）
    Layout,
    /// 画像にする（描画命令を捨てていたら組み直してから）
    Raster(Option<(Arc<DisplayList>, Metrics)>),
}

struct Job {
    /// 結果のおおよその大きさ（バイト）。頼んだときに見積もる
    bytes: usize,
    /// 仕事ごとに一意の番号（同じ数式を取り消して頼み直したとき、古い結果を取り違えないように）
    id: u64,
    key: Key,
    task: Task,
    max_side: u32,
}

enum Outcome {
    Laid(Result<Laid, String>),
    Raster(Result<MathRaster, String>),
}

/// まだしていない仕事。画面に出ている数式の仕事（urgent）を先に、新しいものからする。
/// 画面の外の数式の先読み（ahead）は、urgent が空のときだけする
#[derive(Default)]
struct Queues {
    urgent: Vec<Job>,
    ahead: Vec<Job>,
}

impl Queues {
    /// 次にする仕事を取り出す。urgent の新しいものから、なければ ahead の新しいものから、
    /// `fits` を満たす（結果を溜める余裕のある）最初の仕事
    fn take_next(&mut self, fits: impl Fn(&Job) -> bool) -> Option<Job> {
        if let Some(i) = self.urgent.iter().rposition(&fits) {
            return Some(self.urgent.remove(i));
        }
        let i = self.ahead.iter().rposition(&fits)?;
        Some(self.ahead.remove(i))
    }
    fn is_empty(&self) -> bool {
        self.urgent.is_empty() && self.ahead.is_empty()
    }
    fn clear(&mut self) {
        self.urgent.clear();
        self.ahead.clear();
    }
    fn retain(&mut self, f: impl Fn(&Job) -> bool) {
        self.urgent.retain(&f);
        self.ahead.retain(&f);
    }
}

/// 別スレッドの終わった仕事の結果に溜めてよいメモリの目安（バイト）。超えたら受け取られるまで待つ
const DONE_BUDGET: usize = 128 * 1024 * 1024;

/// 結果のおおよその大きさ（バイト）
fn outcome_bytes(o: &Outcome) -> usize {
    match o {
        Outcome::Raster(Ok(r)) => r.rgba.len(),
        Outcome::Laid(Ok(l)) => l.list.as_deref().map_or(0, list_bytes),
        _ => 0,
    }
}

/// 描画命令の一覧のおおよその大きさ（バイト。命令の中のパスやフォント名も含める）
fn list_bytes(list: &DisplayList) -> usize {
    list.items
        .iter()
        .map(|it| {
            std::mem::size_of::<DisplayItem>()
                + match it {
                    DisplayItem::GlyphPath { font, .. } => font.capacity(),
                    DisplayItem::Path { commands, .. } => {
                        commands.capacity() * std::mem::size_of::<PathCommand>()
                    }
                    _ => 0,
                }
        })
        .sum()
}

/// 組み直してから描く仕事の結果の見積もり（描ける最大の画像）
const RELAYOUT_RASTER_BYTES: usize = MAX_PIXELS as usize * 4;

/// 別のスレッドとの受け渡し
#[derive(Default)]
struct Shared {
    jobs: Mutex<Queues>,
    wake: Condvar,
    /// 終わりにする（jobs のロックを持って書き換える）
    stop: AtomicBool,
    /// 終わった仕事
    done: Mutex<Vec<(Key, u64, Outcome)>>,
    /// done に溜まっている結果の大きさ（バイト）
    done_bytes: std::sync::atomic::AtomicUsize,
    /// 今も必要な仕事（取り消されたものはせずに、または結果を捨てて飛ばす）
    wanted: Mutex<HashSet<u64>>,
}

struct Worker {
    shared: Arc<Shared>,
}

impl Worker {
    fn start(ctx: egui::Context) -> Self {
        let shared = Arc::new(Shared::default());
        let sh = shared.clone();
        std::thread::Builder::new()
            .name("math-raster".into())
            .spawn(move || loop {
                // 結果を溜める余裕のある仕事を、優先の順に選ぶ。余裕がなければ、受け取られて
                // 減るまで待つ（待つ間も仕事は列に残すので、取り消しや優先の変化が効く）。
                // 何も溜まっていなければ、大きな仕事でもすぐ始める
                let job = {
                    let mut q = sh.jobs.lock().unwrap();
                    loop {
                        if sh.stop.load(Ordering::Relaxed) {
                            return;
                        }
                        let held = sh.done_bytes.load(Ordering::Relaxed);
                        let fits = |j: &Job| held == 0 || held + j.bytes <= DONE_BUDGET;
                        if let Some(j) = q.take_next(fits) {
                            break j;
                        }
                        q = if q.is_empty() {
                            sh.wake.wait(q).unwrap()
                        } else {
                            sh.wake.wait_timeout(q, Duration::from_millis(20)).unwrap().0
                        };
                    }
                };
                // 始める直前に、取り消されていないか確かめる
                if !sh.wanted.lock().unwrap().contains(&job.id) {
                    continue;
                }
                let em_px = job.key.em_px();
                let out = match job.task {
                    Task::Layout => Outcome::Laid(lay_out(&job.key, job.max_side)),
                    // 頼んだときの GPU の上限で確かめてから描く
                    Task::Raster(Some((list, m))) => {
                        Outcome::Raster(rasterize_with(&list, em_px, &m, job.max_side))
                    }
                    Task::Raster(None) => Outcome::Raster(lay_out(&job.key, job.max_side).and_then(|l| {
                        let list = l.list.as_deref().ok_or("組版できません")?;
                        rasterize_with(list, em_px, &l.m, job.max_side)
                    })),
                };
                if sh.stop.load(Ordering::Relaxed) {
                    return;
                }
                // 取り消された仕事の結果は渡さない
                if !sh.wanted.lock().unwrap().contains(&job.id) {
                    continue;
                }
                sh.done_bytes.fetch_add(outcome_bytes(&out), Ordering::Relaxed);
                sh.done.lock().unwrap().push((job.key, job.id, out));
                ctx.request_repaint();
            })
            .expect("数式の描画のスレッドを作れません");
        Self { shared }
    }

    /// 仕事を頼む。`urgent` は画面に出ている数式の仕事
    /// `bytes` は結果のおおよその大きさ（画像にする仕事は画像の大きさ。組版だけなら 0）
    fn submit(&self, id: u64, key: Key, task: Task, max_side: u32, urgent: bool, bytes: usize) {
        self.shared.wanted.lock().unwrap().insert(id);
        let job = Job {
            bytes,
            id,
            key,
            task,
            max_side,
        };
        let mut q = self.shared.jobs.lock().unwrap();
        if urgent {
            q.urgent.push(job);
        } else {
            q.ahead.push(job);
        }
        drop(q);
        self.shared.wake.notify_one();
    }

    /// 画面に出ている数式の仕事を、次にする仕事にする（urgent の最後へ移す）
    fn promote(&self, id: u64) {
        let mut q = self.shared.jobs.lock().unwrap();
        let job = if let Some(i) = q.ahead.iter().position(|j| j.id == id) {
            q.ahead.remove(i)
        } else if let Some(i) = q.urgent.iter().position(|j| j.id == id) {
            if i + 1 == q.urgent.len() {
                return;
            }
            q.urgent.remove(i)
        } else {
            return;
        };
        q.urgent.push(job);
    }

    /// 画面に出なくなった数式のまだ始めていない仕事を、先読みに戻す
    fn demote(&self, ids: &HashSet<u64>) {
        let mut q = self.shared.jobs.lock().unwrap();
        let (back, keep): (Vec<Job>, Vec<Job>) =
            std::mem::take(&mut q.urgent).into_iter().partition(|j| ids.contains(&j.id));
        q.urgent = keep;
        q.ahead.extend(back);
    }

    /// 待っている先読みの仕事の数
    fn queued_ahead(&self) -> usize {
        self.shared.jobs.lock().unwrap().ahead.len()
    }
}

impl Drop for Worker {
    /// キャッシュを捨てたら、別のスレッドも終わらせる。
    /// 終わるのは待たない（egui のロックの中で捨てられても、スレッドの request_repaint と
    /// 待ち合って止まらないように）。スレッドはしている仕事を終えたところで抜ける。
    fn drop(&mut self) {
        {
            let mut jobs = self.shared.jobs.lock().unwrap();
            jobs.clear();
            self.shared.stop.store(true, Ordering::Relaxed);
        }
        self.shared.wake.notify_all();
    }
}

/// 1 フレームの中で、その場で画像化（とテクスチャの登録）に使ってよい時間。超えた分は別のスレッドで描く。
const SYNC_BUDGET: Duration = Duration::from_millis(4);
/// 1 フレームの中で組版に使ってよい時間。超えた分は別のスレッドで組む（その間は仮の大きさ）。
const LAYOUT_BUDGET: Duration = Duration::from_millis(8);
/// これより長い数式は、最初から別のスレッドで組む（バイト数）
const SYNC_MAX_SRC: usize = 2000;
/// 別のスレッドの待ちの列の上限。超えたら画面の外の数式の組版は頼まない
const MAX_QUEUED: usize = 256;
/// これより大きい画像は、持ち時間が残っていても最初から別のスレッドで描く（物理ピクセル数）
const SYNC_MAX_PIXELS: u64 = 1024 * 1024;
/// これより描画命令の多い数式は、最初から別のスレッドで描く
const SYNC_MAX_ITEMS: usize = 2000;
/// テクスチャに使うメモリの目安（バイト）。超えたら画面から外れて古いものから捨てる。
const TEXTURE_BUDGET: usize = 256 * 1024 * 1024;

/// 数式の組版と画像のキャッシュ。アプリに 1 つ持たせ、毎フレーム `begin_frame` を呼ぶ。
#[derive(Default)]
pub struct MathCache {
    map: HashMap<Key, Entry>,
    frame: u64,
    /// このフレームで組版した数
    pub rendered_this_frame: usize,
    /// このフレームで組版に使った時間
    layout_spent: Duration,
    /// このフレームでその場で画像化に使った時間
    sync_spent: Duration,
    worker: Option<Worker>,
    /// 最後に割り当てた仕事の番号
    next_job: u64,
    /// 選ばれている数式（部品の Id・番号、Markdown の書き方の元の文字列）
    /// 選ばれている数式（部品の Id、Markdown の書き方、最後に表示を確かめたフレーム）
    selected: Option<(egui::Id, String, u64)>,
}

impl MathCache {
    fn worker(&mut self, ctx: &egui::Context) -> &Worker {
        self.worker.get_or_insert_with(|| Worker::start(ctx.clone()))
    }

    /// 別のスレッドに仕事を頼み、その番号を返す
    fn submit(
        &mut self,
        ctx: &egui::Context,
        key: Key,
        task: Task,
        max_side: u32,
        urgent: bool,
        bytes: usize,
    ) -> u64 {
        self.next_job += 1;
        let id = self.next_job;
        self.worker(ctx).submit(id, key, task, max_side, urgent, bytes);
        id
    }

    /// フレームの初めに呼ぶ。別のスレッドの結果を受け取り、しばらく使われていないものを捨てる。
    /// 数式の選択の解除（クリック・Esc）と、選ばれた数式のコピー（Ctrl+C）もここで扱う。
    pub fn begin_frame(&mut self, ctx: &egui::Context) {
        self.frame += 1;
        self.rendered_this_frame = 0;
        self.layout_spent = Duration::ZERO;
        self.sync_spent = Duration::ZERO;
        let f = self.frame;

        // 別のスレッドの結果を受け取る（テクスチャの登録は持ち時間まで。残りは次のフレーム）
        if let Some(w) = &self.worker {
            let t0 = Instant::now();
            let mut done = std::mem::take(&mut *w.shared.done.lock().unwrap());
            while let Some((key, id, out)) = done.pop() {
                w.shared.done_bytes.fetch_sub(outcome_bytes(&out), Ordering::Relaxed);
                w.shared.wanted.lock().unwrap().remove(&id);
                if let Some(e) = self.map.get_mut(&key).filter(|e| e.job == id) {
                    e.job = 0;
                    match (out, &mut e.state) {
                        (Outcome::Laid(r), State::Laying) => {
                            e.state = match r {
                                Ok(l) => State::Laid(l),
                                Err(err) => State::Failed(err),
                            };
                        }
                        (Outcome::Raster(r), State::Laid(l)) if matches!(l.image, Image::Pending) => {
                            match r.and_then(|r| upload(ctx, &key.src, &r)) {
                                Ok(img) => {
                                    l.image = img;
                                    l.list = None;
                                }
                                Err(err) => e.state = State::Failed(err),
                            }
                        }
                        _ => {}
                    }
                }
                if !done.is_empty() && t0.elapsed() >= SYNC_BUDGET {
                    w.shared.done.lock().unwrap().extend(done);
                    ctx.request_repaint();
                    break;
                }
            }
            self.sync_spent = t0.elapsed();
            // 溜まっていた結果が減ったので、待っているワーカーを起こす
            w.shared.wake.notify_all();
        }

        // 組版の結果は 600 フレーム（約 10 秒）使われなければ捨てる。組版の途中のものは 2 フレーム。
        // 画像は、画面に出なくなってから 600 フレームで捨てる。描いている途中のものは、
        // 2 フレーム画面に出なければ取り消す（拡大率を動かしている間の古い大きさを描かない）。
        // 描画命令は、画像を作らないまま 2 フレーム画面に出なければ捨てる（画面の外の数式は大きさだけ持つ）
        let mut cancelled: HashSet<u64> = HashSet::new();
        let mut unseen_jobs: HashSet<u64> = HashSet::new();
        let mut texture_bytes = 0;
        self.map.retain(|_, e| {
            if e.job != 0 && e.last_painted + 1 < f {
                unseen_jobs.insert(e.job);
            }
            let unused = f.saturating_sub(e.last_used);
            let unseen = f.saturating_sub(e.last_painted.max(e.born));
            match &mut e.state {
                State::Laying => {
                    if unused >= 3 {
                        cancelled.insert(e.job);
                        return false;
                    }
                }
                State::Laid(l) => {
                    if unused >= 600 {
                        if matches!(l.image, Image::Pending) {
                            cancelled.insert(e.job);
                        }
                        return false;
                    }
                    match l.image {
                        Image::Pending if unseen >= 3 => {
                            cancelled.insert(e.job);
                            e.job = 0;
                            l.image = Image::None;
                        }
                        Image::Ready(..) if unseen >= 600 => l.image = Image::None,
                        Image::Ready(_, bytes) => texture_bytes += bytes,
                        _ => {}
                    }
                    if matches!(l.image, Image::None) && unseen >= 3 {
                        l.list = None;
                    }
                }
                State::Failed(_) => {
                    if unused >= 600 {
                        return false;
                    }
                }
            }
            true
        });
        // テクスチャが多すぎたら、前のフレームで描かなかったものを古い順に捨てる
        if texture_bytes > TEXTURE_BUDGET {
            let mut old: Vec<(u64, Key, usize)> = self
                .map
                .iter()
                .filter_map(|(k, e)| match &e.state {
                    State::Laid(Laid {
                        image: Image::Ready(_, bytes),
                        ..
                    }) if e.last_painted + 1 < f => Some((e.last_painted, k.clone(), *bytes)),
                    _ => None,
                })
                .collect();
            old.sort_by_key(|(t, _, _)| *t);
            for (_, k, bytes) in old {
                if texture_bytes <= TEXTURE_BUDGET {
                    break;
                }
                if let Some(Entry {
                    state: State::Laid(l),
                    ..
                }) = self.map.get_mut(&k)
                {
                    l.image = Image::None;
                    texture_bytes -= bytes;
                }
            }
        }
        if let (Some(w), false) = (&self.worker, unseen_jobs.is_empty()) {
            w.demote(&unseen_jobs);
        }
        // 取り消した仕事は、待ちの列からも外す
        if let (Some(w), false) = (&self.worker, cancelled.is_empty()) {
            w.shared.wanted.lock().unwrap().retain(|id| !cancelled.contains(id));
            w.shared.jobs.lock().unwrap().retain(|j| !cancelled.contains(&j.id));
        }

        // 選択: どこかを押したら解除（数式の上なら、その部品がこのフレームで選び直す）
        let (pressed, esc, copy) = ctx.input(|i| {
            (
                i.pointer.primary_pressed(),
                i.key_pressed(egui::Key::Escape),
                i.events.iter().any(|e| matches!(e, egui::Event::Copy)),
            )
        });
        // 前のフレームで、同じ部品に同じ数式が表示されていなければ選択を外す
        // （書き換えられた数式や、もう表示されていない数式をコピーしない）
        if self.selected.as_ref().is_some_and(|(_, _, seen)| seen + 1 < f) {
            self.selected = None;
        }
        if let Some((_, text, _)) = &self.selected {
            // 文字の入力欄にフォーカスがあるときは、その欄のコピーを優先する
            if copy && ctx.memory(|m| m.focused().is_none()) {
                ctx.copy_text(text.clone());
            }
        }
        if pressed || esc {
            self.selected = None;
        }
    }

    /// キャッシュにある数式の数
    #[allow(dead_code)] // 本体では使わない (examples/math_demo.rs とテストが使う)
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// 別のスレッドで組版・描画している途中の数
    #[allow(dead_code)] // 本体では使わない (examples/math_demo.rs とテストが使う)
    pub fn pending(&self) -> usize {
        self.map
            .values()
            .filter(|e| match &e.state {
                State::Laying => true,
                State::Laid(l) => matches!(l.image, Image::Pending),
                State::Failed(_) => false,
            })
            .count()
    }

    /// 数式の画像ができているか
    #[allow(dead_code)] // 本体では使わない (examples/math_demo.rs とテストが使う)
    pub fn is_ready(&self, m: &MathBox) -> bool {
        matches!(
            self.map.get(&m.key),
            Some(Entry {
                state: State::Laid(Laid {
                    image: Image::Ready(..),
                    ..
                }),
                ..
            })
        )
    }

    /// 数式を組版して箱の大きさを返す（キャッシュがあればそれを返す）。
    /// `font_size` は本文の文字の大きさ（ポイント）。画像は `paint` で画面に出るときに作る。
    /// 長い数式や、1 フレームの組版の持ち時間を超えたときは別のスレッドで組み、
    /// できるまでは仮の大きさを返す。
    pub fn get(
        &mut self,
        ctx: &egui::Context,
        src: &str,
        mode: MathMode,
        font_size: f32,
        color: egui::Color32,
    ) -> Result<MathBox, String> {
        let ppp = ctx.pixels_per_point();
        // KaTeX の 1em は本文より少し大きく見えるので、本文の大きさに合わせて 1.1 倍にする
        let em_px = (font_size * 1.1 * ppp * 4.0).round() / 4.0;
        if !(em_px.is_finite() && em_px > 0.0) {
            return Err("文字の大きさが不正です".into());
        }
        let key = Key {
            src: src.to_owned(),
            mode,
            em_px_bits: em_px.to_bits(),
            color: color.to_array(),
        };
        let frame = self.frame;
        // 大きさは物理ピクセルで持ち、いまの拡大率で論理ポイントに直す
        // （同じ em_px でも、文字の大きさと拡大率の組み合わせが違うことがある）
        let to_box = |state: &State, key: Key| match state {
            State::Laid(l) => Ok(MathBox {
                width: l.m.bw / ppp,
                ascent: l.m.bh / ppp,
                descent: l.m.bd / ppp,
                pads: [l.m.pad_l, l.m.pad_t, l.m.pad_r, l.m.pad_b].map(|v| v / ppp),
                ink: l.m.ink.map(|v| v / ppp),
                key,
            }),
            State::Laying => Ok(MathBox {
                width: font_size,
                ascent: font_size * 0.8,
                descent: font_size * 0.2,
                pads: [0.0; 4],
                ink: [0.0; 4],
                key,
            }),
            State::Failed(err) => Err(err.clone()),
        };
        if let Some(e) = self.map.get_mut(&key) {
            e.last_used = frame;
            return to_box(&e.state, key);
        }
        let max_side = ctx.input(|i| i.max_texture_side).min(u32::MAX as usize) as u32;
        let mut job = 0;
        let state = if src.len() > SYNC_MAX_SRC || defines_macros(src) || self.layout_spent >= LAYOUT_BUDGET {
            // 待ちの列が長いときは、まだ頼まない（画面の外の数式を先読みしすぎない）。
            // 画面に出たら `paint` が頼む
            if self.worker.as_ref().is_some_and(|w| w.queued_ahead() >= MAX_QUEUED) {
                return to_box(&State::Laying, key);
            }
            job = self.submit(ctx, key.clone(), Task::Layout, max_side, false, 0);
            State::Laying
        } else {
            let t0 = Instant::now();
            let r = lay_out(&key, max_side);
            self.layout_spent += t0.elapsed();
            self.rendered_this_frame += 1;
            match r {
                Ok(l) => State::Laid(l),
                Err(err) => State::Failed(err),
            }
        };
        let out = to_box(&state, key.clone());
        self.map.insert(
            key,
            Entry {
                state,
                job,
                born: frame,
                last_used: frame,
                last_painted: 0,
            },
        );
        out
    }

    /// 数式を、箱の左端・ベースラインの位置を指定して描く。
    /// 画面に見えるときだけ画像を作る。画像ができるまでは何も描かない。
    pub fn paint(&mut self, painter: &egui::Painter, m: &MathBox, left_baseline: egui::Pos2) {
        let ctx = painter.ctx();
        let ppp = ctx.pixels_per_point();
        // 物理ピクセルの境目にそろえて、にじまないようにする
        let [pl, pt, pr, pb] = m.pads;
        let min = egui::pos2(left_baseline.x - pl, left_baseline.y - m.ascent - pt);
        let min = egui::pos2((min.x * ppp).round() / ppp, (min.y * ppp).round() / ppp);
        let outer = egui::Rect::from_min_size(min, m.size() + egui::vec2(pl + pr, pt + pb));
        if !painter.clip_rect().intersects(outer) {
            return;
        }
        let draw = |t: &egui::TextureHandle| {
            let rect = egui::Rect::from_min_size(min, t.size_vec2() / ppp);
            let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
            painter.image(t.id(), rect, uv, egui::Color32::WHITE);
        };
        let frame = self.frame;
        let max_side = ctx.input(|i| i.max_texture_side).min(u32::MAX as usize) as u32;
        let Some(e) = self.map.get_mut(&m.key) else {
            // 待ちの列が長くて、まだ組版を頼んでいなかった数式。画面に出たので先に組む
            let job = self.submit(ctx, m.key.clone(), Task::Layout, max_side, true, 0);
            self.map.insert(
                m.key.clone(),
                Entry {
                    state: State::Laying,
                    job,
                    born: frame,
                    last_used: frame,
                    last_painted: frame,
                },
            );
            return;
        };
        e.last_painted = frame;
        let l = match &mut e.state {
            State::Laid(l) => l,
            State::Laying => {
                let job = e.job;
                if let Some(w) = &self.worker {
                    w.promote(job);
                }
                return;
            }
            State::Failed(_) => return,
        };
        let list = match &l.image {
            Image::Ready(t, _) => {
                draw(t);
                return;
            }
            Image::Pending => {
                let job = e.job;
                if let Some(w) = &self.worker {
                    w.promote(job);
                }
                return;
            }
            Image::None => l.list.clone(),
        };
        let em_px = m.key.em_px();
        let (metrics, (w, h)) = (l.m, l.size);
        // 組版のあとに GPU の上限が下がっていたら描かない
        if w as usize > max_side as usize || h as usize > max_side as usize {
            e.state = State::Failed("数式が大きすぎます".into());
            return;
        }
        // 小さくて命令の少ない画像だけ、持ち時間の中でその場で描く
        let sync = list.as_deref().is_some_and(|list| {
            (w as u64) * (h as u64) <= SYNC_MAX_PIXELS && list.items.len() <= SYNC_MAX_ITEMS
        });
        if sync && self.sync_spent < SYNC_BUDGET {
            let t0 = Instant::now();
            let r = list
                .as_deref()
                .ok_or_else(|| "組版できません".to_string())
                .and_then(|list| rasterize_with(list, em_px, &metrics, max_side))
                .and_then(|r| upload(ctx, &m.key.src, &r));
            self.sync_spent += t0.elapsed();
            if let Some(e) = self.map.get_mut(&m.key) {
                match (r, &mut e.state) {
                    (Ok(img), State::Laid(l)) => {
                        if let Image::Ready(t, _) = &img {
                            draw(t);
                        }
                        l.image = img;
                        l.list = None;
                    }
                    (Err(err), state) => *state = State::Failed(err),
                    _ => {}
                }
            }
        } else {
            l.image = Image::Pending;
            let bytes = match &list {
                Some(_) => w as usize * h as usize * 4,
                None => RELAYOUT_RASTER_BYTES,
            };
            let task = Task::Raster(list.map(|list| (list, metrics)));
            let job = self.submit(ctx, m.key.clone(), task, max_side, true, bytes);
            if let Some(e) = self.map.get_mut(&m.key) {
                e.job = job;
            }
        }
    }

    /// 数式を選んだ状態にする（`id` は部品ごとに一意に）。`text` は Ctrl+C でコピーされる文字列
    /// （Markdown の書き方）。
    pub fn select(&mut self, id: egui::Id, text: String) {
        self.selected = Some((id, text, self.frame));
    }

    /// その部品に表示している数式（`text` は Markdown の書き方）が選ばれているか。
    /// 選んだ数式が表示され続けていることの確認も兼ねるので、画面の外でも毎フレーム呼ぶ。
    pub fn is_selected(&mut self, id: egui::Id, text: &str) -> bool {
        match &mut self.selected {
            Some((s, t, seen)) if *s == id && t == text => {
                *seen = self.frame;
                true
            }
            _ => false,
        }
    }
}

/// 画像を egui のテクスチャにする。GPU の上限（いまの `max_texture_side`）を超えるなら Err。
fn upload(ctx: &egui::Context, src: &str, r: &MathRaster) -> Result<Image, String> {
    let max = ctx.input(|i| i.max_texture_side);
    if r.width as usize > max || r.height as usize > max {
        return Err("数式が大きすぎます".into());
    }
    let image =
        egui::ColorImage::from_rgba_unmultiplied([r.width as usize, r.height as usize], &r.rgba);
    // 物理ピクセルどおりに描くので、補間はしない
    let t = ctx.load_texture(format!("math:{src}"), image, egui::TextureOptions::NEAREST);
    Ok(Image::Ready(t, r.rgba.len()))
}

/// 選ばれている数式の背景を塗る
pub(crate) fn paint_selection(ui: &egui::Ui, rect: egui::Rect) {
    let v = ui.visuals();
    ui.painter()
        .rect_filled(rect.expand(1.0), 2.0, v.selection.bg_fill.gamma_multiply(0.6));
}

/// ブロックの数式の箱の左端。はみ出したインクも含めた幅（`full_w`）を、幅 `w` の場所の中央に置く
/// （場所より広いときは左に寄せる。左右どちらのインクも場所からはみ出さない）
fn block_left(left: f32, w: f32, full_w: f32, ink_l: f32) -> f32 {
    left + ((w - full_w) * 0.5).max(0.0) + ink_l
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
            let [ink_l, ink_t, ink_r, ink_b] = m.ink;
            let (top, bottom) = (margin.max(ink_t), margin.max(ink_b));
            let h = top + m.ascent + m.descent + bottom;
            // はみ出したインクも含めた幅（横スクロールの要否と内容の幅に使う）
            let full_w = ink_l + m.width + ink_r;
            // 箱の中で数式を描く。マウスを重ねると元の LaTeX、クリックで選択（Ctrl+C でコピー）、
            // 右クリックでコピーのメニュー
            let draw = |ui: &mut egui::Ui, cache: &mut MathCache, w: f32| {
                let (rect, alloc) = ui.allocate_exact_size(egui::vec2(w, h), egui::Sense::hover());
                // 数式そのものの範囲だけを反応させる
                let left = block_left(rect.left(), rect.width(), full_w, ink_l);
                let baseline = egui::pos2(left, rect.top() + top + m.ascent);
                let math_rect = m.hit_rect(baseline);
                // インクが場所の外にはみ出していても、見えている所をクリックできるようにする
                let resp = ui.interact(rect.union(math_rect), alloc.id.with("math"), egui::Sense::click());
                let over = ui.rect_contains_pointer(math_rect);
                if resp.clicked() && over {
                    cache.select(resp.id, markdown_source(src, MathMode::Display));
                }
                let selected = cache.is_selected(resp.id, &markdown_source(src, MathMode::Display));
                if ui.is_rect_visible(math_rect) {
                    if selected {
                        paint_selection(ui, math_rect);
                    }
                    cache.paint(ui.painter(), &m, baseline);
                }
                if resp.secondary_clicked() {
                    let v = over.then(|| (src.to_owned(), markdown_source(src, MathMode::Display)));
                    set_menu_source(ui, resp.id, v);
                }
                copy_menu(ui, &resp);
                if over {
                    resp.on_hover_text(markdown_source(src, MathMode::Display))
                } else {
                    resp
                }
            };
            if full_w <= avail {
                draw(ui, cache, avail)
            } else {
                // 幅に収まらない数式は横にスクロールさせる（折り返しはしない）。
                // 同じ数式が 2 回あってもスクロールの位置が混ざらないよう、置かれた位置で Id を決める
                let id = ui.next_auto_id();
                egui::ScrollArea::horizontal()
                    .id_salt(id)
                    .show(ui, |ui| draw(ui, cache, full_w))
                    .inner
            }
        }
        Err(e) => error_label(ui, cache, src, &e, MathMode::Display),
    }
}

/// Markdown での書き方（`$...$` / `$$...$$`）
pub fn markdown_source(src: &str, mode: MathMode) -> String {
    match mode {
        MathMode::Inline => format!("${src}$"),
        MathMode::Display => format!("$${src}$$"),
    }
}

/// コピーのメニューを開いている部品の Id と、コピーする数式（LaTeX・Markdown）を置く場所。
/// アプリ全体で 1 件だけ持ち、メニューを閉じたら捨てる
fn menu_owner_key() -> egui::Id {
    egui::Id::new("math-copy-menu-owner")
}
fn menu_source_key() -> egui::Id {
    egui::Id::new("math-copy-menu-source")
}

/// 右クリックしたときの数式を記録する（None なら数式の外なのでメニューを出さない）
pub(crate) fn set_menu_source(ui: &egui::Ui, id: egui::Id, v: Option<(String, String)>) {
    ui.data_mut(|d| match v {
        Some(v) => {
            d.insert_temp(menu_owner_key(), id);
            d.insert_temp(menu_source_key(), v);
        }
        None => {
            if d.get_temp::<egui::Id>(menu_owner_key()) == Some(id) {
                d.remove::<egui::Id>(menu_owner_key());
                d.remove::<(String, String)>(menu_source_key());
            }
        }
    });
}

/// 右クリックで開くメニュー。右クリックしたときの数式をコピーできる。
pub(crate) fn copy_menu(ui: &egui::Ui, resp: &egui::Response) {
    // メニューを開いている部品でなければ何もしない（文字列は複製しない）
    if ui.data(|d| d.get_temp::<egui::Id>(menu_owner_key())) != Some(resp.id) {
        return;
    }
    let Some((latex, markdown)) = ui.data(|d| d.get_temp::<(String, String)>(menu_source_key())) else {
        return;
    };
    resp.context_menu(|ui| {
        if ui.button("LaTeX をコピー").clicked() {
            ui.ctx().copy_text(latex.clone());
            ui.close_menu();
        }
        if ui.button("Markdown としてコピー").clicked() {
            ui.ctx().copy_text(markdown.clone());
            ui.close_menu();
        }
    });
    // メニューが閉じたら、覚えていた数式を捨てる
    if !resp.context_menu_opened() && !resp.secondary_clicked() {
        set_menu_source(ui, resp.id, None);
    }
}

/// 行内の文字列の一部分
#[allow(dead_code)] // 本体では使わない (examples/math_demo.rs とテストが使う)
#[derive(Debug, PartialEq, Eq)]
pub enum Segment<'a> {
    Text(std::borrow::Cow<'a, str>),
    Math(&'a str),
}

/// `$...$` を含む文字列を、文字と数式に分ける（Pandoc の tex_math_dollars と同じ決まり）。
/// - 開きの `$` の直後と閉じの `$` の直前は空白（全角の空白も含む）でない
/// - 閉じの `$` の直後は数字でない（`$5 と $10` を数式にしない）
/// - 数式の外の `\$` は `$` そのもの、`\\` は `\`（Markdown のエスケープ）
/// - 数式の中の `\$`、波括弧 `{...}` の中の `$`、`%` から行末までのコメントの中の `$` では閉じない
///
/// 閉じの見つからない `$` が多くても、同じところ（同じ行の空白を含む）を何度も調べないので、
/// ほぼ長さに比例する時間で終わる（改行ごとの表は二分探索で引く）。
#[allow(dead_code)] // 本体では使わない (examples/math_demo.rs とテストが使う)
pub fn split_inline_math(text: &str) -> Vec<Segment<'_>> {
    let mut out = Vec::new();
    let b = text.as_bytes();
    // $ がなければ、走査のための配列を作らない（長い段落でメモリを使わないように）
    let mut scan = None;
    let mut buf = String::new();
    let mut plain_start = 0; // buf に移していない部分の先頭
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 1 < b.len() && (b[i + 1] == b'$' || b[i + 1] == b'\\') {
            buf.push_str(&text[plain_start..i]);
            buf.push(b[i + 1] as char);
            i += 2;
            plain_start = i;
            continue;
        }
        if b[i] == b'$' {
            if let Some(j) = scan.get_or_insert_with(|| MathScan::new(text)).close_of(i) {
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

/// 行内の数式の閉じの `$` を探す。調べた結果を覚えて、同じところを二度調べない。
#[allow(dead_code)] // 本体では使わない (examples/math_demo.rs とテストが使う)
struct MathScan<'a> {
    text: &'a str,
    b: &'a [u8],
    /// その位置から先を調べても閉じが見つからないと分かっている
    doomed: Vec<bool>,
    /// その位置の `{` に対応する `}` の次の位置（なければまだ調べていない。usize::MAX は閉じない）
    group_end: HashMap<usize, usize>,
    /// 改行の位置（昇順）
    newlines: Vec<usize>,
    /// newlines の各改行について、次の行が空行（空白だけの行）か
    blank_after: Vec<bool>,
}

/// 行内の文字を、行を折り返してよい単位に分ける（英数字・記号の続きは 1 つにまとめる）
#[allow(dead_code)] // 本体では使わない (examples/math_demo.rs とテストが使う)
fn text_pieces(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = s.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let end = i + c.len_utf8();
        if let Some(&(_, n)) = chars.peek() {
            // 次が結合文字（濁点・アクセント・異体字セレクタなど）かゼロ幅接合子、またはこの文字が
            // ゼロ幅接合子なら、ここでは区切らない（濁点だけや絵文字の片方だけが次の行に行かないように）
            if is_extend(n) || n == '\u{200D}' || c == '\u{200D}' {
                continue;
            }
            let word = |c: char| c.is_ascii_alphanumeric() || c.is_ascii_punctuation();
            if word(c) && word(n) {
                continue;
            }
        }
        out.push(&s[start..end]);
        start = end;
    }
    out
}

#[allow(dead_code)] // 本体では使わない (examples/math_demo.rs とテストが使う)
const UNCLOSED: usize = usize::MAX;

#[allow(dead_code)] // 本体では使わない (examples/math_demo.rs とテストが使う)
impl<'a> MathScan<'a> {
    fn new(text: &'a str) -> Self {
        let newlines: Vec<usize> = text.match_indices('\n').map(|(i, _)| i).collect();
        let blank_after = Self::compute_blank_after(text, &newlines);
        Self {
            text,
            b: text.as_bytes(),
            doomed: vec![false; text.len()],
            group_end: HashMap::new(),
            newlines,
            blank_after,
        }
    }

    /// `\` とその次の 1 文字を飛ばした位置
    fn after_escape(&self, j: usize) -> usize {
        j + 1 + self.text[j + 1..].chars().next().map_or(0, char::len_utf8)
    }

    /// `%` から行末までのコメントを飛ばした位置（改行がなければ、または次の行が空行なら None）
    fn after_comment(&self, j: usize) -> Option<usize> {
        let k = self.newlines.partition_point(|&n| n < j);
        let n = *self.newlines.get(k)?;
        (!self.blank_line_after(n)).then_some(n + 1)
    }

    /// 各改行について、次の行が空行かを求める（各行を 1 回ずつ見るだけ）
    fn compute_blank_after(text: &str, newlines: &[usize]) -> Vec<bool> {
        newlines
            .iter()
            .map(|&n| {
                for c in text[n + 1..].chars() {
                    match c {
                        '\n' => return true,
                        c if c.is_whitespace() => {}
                        _ => return false,
                    }
                }
                // 文字の終わりまで空白だけなら、それも段落の終わり
                true
            })
            .collect()
    }

    /// `n` の改行の次の行が空行（空白だけの行）か。行内の数式は空行（段落の区切り）を越えない
    fn blank_line_after(&self, n: usize) -> bool {
        match self.newlines.binary_search(&n) {
            Ok(k) => self.blank_after[k],
            Err(_) => false,
        }
    }

    /// `j` の `\` が改行をエスケープしていて、その次の行が空行か（エスケープでも段落は越えない）
    fn escaped_paragraph_end(&self, j: usize) -> bool {
        self.b.get(j + 1) == Some(&b'\n') && self.blank_line_after(j + 1)
    }

    /// `g` の `{` に対応する `}` の次の位置。閉じなければ None。
    /// 入れ子の波括弧も、明示したスタックで調べる（深い入れ子でもスタックが溢れない）。
    fn skip_group(&mut self, g: usize) -> Option<usize> {
        match self.group_end.get(&g) {
            None => {}
            Some(&UNCLOSED) => return None,
            Some(&e) => return Some(e),
        }
        let mut stack = vec![g];
        let mut k = g + 1;
        let unclosed = |s: &mut Self, stack: Vec<usize>| {
            for t in stack {
                s.group_end.insert(t, UNCLOSED);
            }
            None
        };
        loop {
            let Some(&c) = self.b.get(k) else {
                return unclosed(self, stack);
            };
            match c {
                b'\\' if self.escaped_paragraph_end(k) => return unclosed(self, stack),
                b'\\' => k = self.after_escape(k),
                b'\n' if self.blank_line_after(k) => return unclosed(self, stack),
                b'%' => match self.after_comment(k) {
                    Some(n) => k = n,
                    None => return unclosed(self, stack),
                },
                b'{' => match self.group_end.get(&k) {
                    None => {
                        stack.push(k);
                        k += 1;
                    }
                    Some(&UNCLOSED) => return unclosed(self, stack),
                    Some(&e) => k = e,
                },
                b'}' => {
                    let t = stack.pop().expect("開きの波括弧");
                    self.group_end.insert(t, k + 1);
                    if stack.is_empty() {
                        return Some(k + 1);
                    }
                    k += 1;
                }
                _ => k += 1,
            }
        }
    }

    /// `open` の位置の `$` で始まる行内の数式の、閉じの `$` の位置。数式でなければ None。
    fn close_of(&mut self, open: usize) -> Option<usize> {
        let first = self.text[open + 1..].chars().next()?;
        if first.is_whitespace() || first == '$' {
            return None;
        }
        let mut path = Vec::new();
        let mut j = open + 1;
        let found = loop {
            if j >= self.b.len() || self.doomed[j] {
                break None;
            }
            path.push(j);
            match self.b[j] {
                b'\\' if self.escaped_paragraph_end(j) => break None,
                b'\\' => j = self.after_escape(j),
                b'\n' if self.blank_line_after(j) => break None,
                b'%' => match self.after_comment(j) {
                    Some(n) => j = n,
                    None => break None,
                },
                b'{' => match self.skip_group(j) {
                    Some(n) => j = n,
                    None => break None,
                },
                b'$' => {
                    let prev_ws = self.text[..j].chars().next_back().is_some_and(char::is_whitespace);
                    let next_digit = self.b.get(j + 1).is_some_and(u8::is_ascii_digit);
                    break (!prev_ws && !next_digit).then_some(j);
                }
                _ => j += 1,
            }
        };
        // 通った位置から先は、どの開きから来ても同じ結果になる
        if found.is_none() {
            for p in path {
                self.doomed[p] = true;
            }
        }
        found
    }
}

/// 文字と行内の数式（`$...$`）が混ざった段落を、ベースラインをそろえて折り返して描く。
/// 本体のプレビューでの行内の組み方の参考実装。
/// 幅に収まらない数式があるときは、段落ごと横にスクロールさせる。
#[allow(dead_code)] // 本体では使わない (examples/math_demo.rs とテストが使う)
pub fn inline_paragraph(
    ui: &mut egui::Ui,
    cache: &mut MathCache,
    text: &str,
    font_id: egui::FontId,
) -> egui::Response {
    enum Item {
        Text(Arc<egui::Galley>, f32),
        Math(MathBox, String),
        Error(Arc<egui::Galley>, f32, String, String),
    }
    struct Placed {
        item: Item,
        x: f32,
        line: usize,
    }

    let color = ui.visuals().text_color();
    let err_color = ui.visuals().error_fg_color;
    // 折り返しの幅（極端に狭いときも 4 文字分は確保する）と、横スクロールの判定に使う実際の幅
    let avail_w = ui.available_width();
    let max_w = avail_w.max(font_id.size * 4.0);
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
                    tokens.push((Item::Math(m, src.to_owned()), w, a, d, false));
                }
                Err(e) => {
                    let (g, base) = text_item(&format!("${src}$"), err_color);
                    let (w, h) = (g.size().x, g.size().y);
                    tokens.push((Item::Error(g, base, e, src.to_owned()), w, base, h - base, false));
                }
            },
            Segment::Text(s) => {
                // 文字の中の改行は空白にする（数式の中の改行は、% のコメントの終わりなので残す）
                let s = s.replace('\n', " ");
                for piece in text_pieces(&s) {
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

    // 数式のインクが左右にはみ出す量（場所の幅に足し、横スクロールで端まで届くようにする）
    let (ink_l, ink_r) = placed.iter().fold((0.0f32, width), |(l, r), p| match &p.item {
        Item::Math(m, _) => (l.max(m.ink[0] - p.x), r.max(p.x + m.width + m.ink[2])),
        _ => (l, r),
    });
    let full_w = ink_l + ink_r;
    let gap = font_id.size * 0.15;
    let total_h: f32 = lines.iter().map(|(a, d)| a + d).sum::<f32>() + gap * (lines.len() - 1) as f32;
    let draw = |ui: &mut egui::Ui, cache: &mut MathCache| {
        let (rect, alloc) = ui.allocate_exact_size(egui::vec2(full_w.max(1.0), total_h), egui::Sense::hover());
        let x0 = rect.left() + ink_l;
        // マウスの下の数式（LaTeX と Markdown の書き方）
        let mut hovered: Option<(egui::Id, String, String)> = None;
        let mut tooltip = None;
        let mut baselines = Vec::with_capacity(lines.len());
        let mut y = rect.top();
        for (a, d) in &lines {
            baselines.push(y + a);
            y += a + d + gap;
        }
        // 数式のインクが段落の外にはみ出していても、見えている所をクリックできるようにする
        let mut area = rect;
        for p in &placed {
            if let Item::Math(m, _) = &p.item {
                area = area.union(m.hit_rect(egui::pos2(x0 + p.x, baselines[p.line])));
            }
        }
        let resp = ui.interact(area, alloc.id.with("math"), egui::Sense::click());
        let hover = if ui.rect_contains_pointer(area) { ui.ctx().pointer_hover_pos() } else { None };
        let visible = ui.is_rect_visible(rect);
        for (i, p) in placed.into_iter().enumerate() {
            let bl = egui::pos2(x0 + p.x, baselines[p.line]);
            let id = resp.id.with(i);
            match p.item {
                Item::Text(g, base) => {
                    if visible {
                        ui.painter().galley(egui::pos2(bl.x, bl.y - base), g, color);
                    }
                }
                Item::Math(m, src) => {
                    let r = m.hit_rect(bl);
                    // 上下にはみ出したインクだけが見えていても描く
                    let visible = ui.is_rect_visible(r);
                    let selected = cache.is_selected(id, &markdown_source(&src, MathMode::Inline));
                    if hover.is_some_and(|h| r.contains(h)) {
                        let md = markdown_source(&src, MathMode::Inline);
                        tooltip = Some(md.clone());
                        hovered = Some((id, src, md));
                    }
                    if visible {
                        if selected {
                            paint_selection(ui, r);
                        }
                        cache.paint(ui.painter(), &m, bl);
                    }
                }
                Item::Error(g, base, e, src) => {
                    let r = egui::Rect::from_min_size(egui::pos2(bl.x, bl.y - base), g.size());
                    let selected = cache.is_selected(id, &markdown_source(&src, MathMode::Inline));
                    if hover.is_some_and(|h| r.contains(h)) {
                        tooltip = Some(e);
                        hovered = Some((id, src.clone(), markdown_source(&src, MathMode::Inline)));
                    }
                    if visible {
                        if selected {
                            paint_selection(ui, r);
                        }
                        ui.painter().galley(r.min, g, err_color);
                    }
                }
            }
        }
        if resp.clicked() {
            if let Some((id, _, md)) = &hovered {
                cache.select(*id, md.clone());
            }
        }
        if resp.secondary_clicked() {
            // 数式の上で右クリックしたときだけ、コピーのメニューを出す
            let v = hovered.as_ref().map(|(_, l, m)| (l.clone(), m.clone()));
            set_menu_source(ui, resp.id, v);
        }
        copy_menu(ui, &resp);
        match tooltip {
            Some(e) => resp.on_hover_text(e),
            None => resp,
        }
    };
    if full_w <= avail_w {
        draw(ui, cache)
    } else {
        // 行より広い数式があるときは、段落ごと横にスクロールさせる
        let id = ui.next_auto_id();
        egui::ScrollArea::horizontal()
            .id_salt(id)
            .show(ui, |ui| draw(ui, cache))
            .inner
    }
}

/// 前の文字と組み合わせて 1 字になる文字（結合文字・異体字セレクタ・肌の色の修飾など）か。
/// 主な範囲だけを見る簡易な判定
#[allow(dead_code)] // 本体では使わない (examples/math_demo.rs とテストが使う)
fn is_extend(c: char) -> bool {
    matches!(c as u32,
        0x0300..=0x036F   // ダイアクリティカルマーク
        | 0x1AB0..=0x1AFF
        | 0x1DC0..=0x1DFF
        | 0x20D0..=0x20FF // 記号用の結合文字
        | 0x3099..=0x309A // 結合用の濁点・半濁点
        | 0xFE00..=0xFE0F // 異体字セレクタ
        | 0xFE20..=0xFE2F
        | 0x1F3FB..=0x1F3FF // 肌の色の修飾
        | 0xE0100..=0xE01EF // 異体字セレクタ補助
    )
}

/// 解析できなかった数式を、元の文字列と理由で示す
/// 正しい数式と同じく、クリックで選択（Ctrl+C でコピー）、右クリックでコピーのメニューが使える
pub fn error_label(
    ui: &mut egui::Ui,
    cache: &mut MathCache,
    src: &str,
    err: &str,
    mode: MathMode,
) -> egui::Response {
    let md = markdown_source(src, mode);
    // 選択の背景を文字の下に塗るため、先に場所を取っておく
    let bg = ui.painter().add(egui::Shape::Noop);
    let resp = ui.add(
        egui::Label::new(
            egui::RichText::new(src)
                .monospace()
                .color(ui.visuals().error_fg_color),
        )
        .selectable(false)
        .sense(egui::Sense::click()),
    );
    if resp.clicked() {
        cache.select(resp.id, md.clone());
    }
    if cache.is_selected(resp.id, &md) {
        let fill = ui.visuals().selection.bg_fill.gamma_multiply(0.6);
        ui.painter().set(bg, egui::Shape::rect_filled(resp.rect.expand(1.0), 2.0, fill));
    }
    if resp.secondary_clicked() {
        set_menu_source(ui, resp.id, Some((src.to_owned(), md)));
    }
    copy_menu(ui, &resp);
    resp.on_hover_text(err)
}

/// 待ちがなくなった後も指定回数だけ描き、組み直した結果が反映されたフレームを返す。
#[cfg(test)]
#[track_caller]
pub(crate) fn settled_frames<T>(required: usize, mut frame: impl FnMut() -> (T, bool)) -> T {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut calm = 0;
    loop {
        let (result, ready) = frame();
        assert!(Instant::now() < deadline, "数式の組版・描画が 30 秒以内に落ち着きませんでした");
        if ready {
            calm += 1;
            if calm >= required {
                return result;
            }
        } else {
            calm = 0;
            std::thread::sleep(Duration::from_millis(3));
        }
    }
}

#[cfg(test)]
impl MathCache {
    #[track_caller]
    pub(crate) fn settled_frame<T>(&mut self, ctx: &egui::Context, mut draw: impl FnMut(&mut Self) -> T) -> T {
        settled_frames(2, || {
            let mut result = None;
            let _ = ctx.run(Default::default(), |ctx| {
                self.begin_frame(ctx);
                result = Some(draw(self));
            });
            (result.unwrap(), self.pending() == 0)
        })
    }

    /// このテストのフレームだけ、短い数式も別スレッドへ送る。
    pub(crate) fn exhaust_budgets(&mut self) {
        self.layout_spent = LAYOUT_BUDGET;
        self.sync_spent = SYNC_BUDGET;
    }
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
            // 化学式（mhchem）
            r"\ce{H2O + CO2 -> H2CO3}",
            r"\ce{Fe^{3+} + 3OH- <=> Fe(OH)3 v}",
            r"\ce{^{14}_{6}C}",
            // 数式用の英数字（KaTeX のフォントでは ASCII の字形）
            "\u{1D400}\u{1D41B}",
        ] {
            for mode in [MathMode::Inline, MathMode::Display] {
                let r = render_math(src, mode, 32.0, egui::Color32::BLACK)
                    .unwrap_or_else(|e| panic!("{src}: {e}"));
                assert!(r.width > 1, "{src}");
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
        // \\ は \ なので、その後の $ は数式の始まり
        assert_eq!(
            split_inline_math(r"\\$x$"),
            vec![Text(r"\".into()), Math("x")]
        );
        // \text{...} の中の $ では閉じない
        assert_eq!(
            split_inline_math(r"$\text{hi $x$ bye}$"),
            vec![Math(r"\text{hi $x$ bye}")]
        );
        // 数式の中の \$ では閉じない
        assert_eq!(split_inline_math(r"$a\$b$"), vec![Math(r"a\$b")]);
        // 開きの直後・閉じの直前が全角の空白なら数式にしない
        assert_eq!(split_inline_math("$\u{3000}x$"), vec![Text("$\u{3000}x$".into())]);
        assert_eq!(split_inline_math("$x\u{3000}$"), vec![Text("$x\u{3000}$".into())]);
        // \text の波括弧が閉じなければ数式にしない（パニックしない）
        assert_eq!(split_inline_math(r"$\text{a$"), vec![Text(r"$\text{a$".into())]);
        // 末尾の \ でパニックしない
        assert_eq!(split_inline_math(r"$a\"), vec![Text(r"$a\".into())]);
        // コマンド名によらず、波括弧の中の $ では閉じない
        assert_eq!(
            split_inline_math(r"$\text {hi $x$ bye}$"),
            vec![Math(r"\text {hi $x$ bye}")]
        );
        assert_eq!(
            split_inline_math(r"$\colorbox{aqua}{$x$}$"),
            vec![Math(r"\colorbox{aqua}{$x$}")]
        );
        // 空行（空白だけの行も）を越えて閉じない
        assert_eq!(split_inline_math("$a\n \nb$"), vec![Text("$a\n \nb$".into())]);
        assert_eq!(split_inline_math("$a\nb$"), vec![Math("a\nb")]);
        // % から行末まではコメントなので、その中の $ では閉じない
        assert_eq!(
            split_inline_math("$a % $ c\n + b$ d"),
            vec![Math("a % $ c\n + b"), Text(" d".into())]
        );
    }

    #[test]
    fn split_is_linear_for_unclosed_dollars() {
        // 閉じない $ や波括弧が大量に続いても、すぐに終わる
        for text in [
            r"$\text{a ".repeat(20_000),
            "${".repeat(50_000),
            "$a ".repeat(50_000),
            "$a%".repeat(50_000),
            // コメントのあとに長い字下げの行が続いても、次の行が空行かを何度も調べ直さない
            format!("{}\n{}x", "$a%".repeat(20_000), " ".repeat(20_000)),
        ] {
            let t0 = Instant::now();
            let segs = split_inline_math(&text);
            assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
            assert!(segs.iter().all(|s| matches!(s, Segment::Text(_))));
        }
    }

    #[test]
    fn escaped_newline_does_not_cross_blank_line() {
        // \ と改行のあとが空行なら、段落の終わり（数式は閉じない）
        assert!(split_inline_math("$a\\\n\nb$").iter().all(|s| matches!(s, Segment::Text(_))));
        assert!(split_inline_math("$\\text{a\\\n \nb}$").iter().all(|s| matches!(s, Segment::Text(_))));
        // 空行でなければ閉じる
        assert_eq!(split_inline_math("$a\\\nb$"), vec![Segment::Math("a\\\nb")]);
    }

    #[test]
    fn tex_comments_in_math_are_ignored() {
        render_math("a % c\n + b", MathMode::Inline, 32.0, egui::Color32::BLACK).unwrap();
    }

    #[test]
    fn short_formulas_wait_for_layout_and_paint_after_budget_exhaustion() {
        let ctx = egui::Context::default();
        let mut cache = MathCache::default();
        let mut first = None;
        let (width, failed, ready) = cache.settled_frame(&ctx, |cache| {
            cache.exhaust_budgets();
            let m = cache.get(&ctx, "x+y", MathMode::Inline, 16.0, egui::Color32::BLACK).unwrap();
            let bad = cache.get(&ctx, r"\frac{a}", MathMode::Inline, 16.0, egui::Color32::BLACK);
            cache.paint(&ctx.layer_painter(egui::LayerId::background()), &m, egui::pos2(10.0, 50.0));
            first.get_or_insert((m.width, bad.is_ok(), cache.pending()));
            (m.width, bad.is_err(), cache.is_ready(&m))
        });
        assert_eq!(first, Some((16.0, true, 2)), "最初はどちらも仮の寸法");
        assert_eq!(cache.pending(), 0);
        assert_ne!(width, 16.0);
        assert!(failed && ready, "解析の失敗と正常な画像の両方が確定する");
    }

    #[test]
    fn long_formulas_are_laid_out_in_background() {
        // 長い数式は別のスレッドで組み、その間は仮の大きさを返す
        let ctx = egui::Context::default();
        let mut cache = MathCache::default();
        // 文字列は長いが、組むと小さい数式
        let src = format!("x{}", "{}".repeat(1500));
        let mut first = None;
        let width = cache.settled_frame(&ctx, |cache| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let m = cache.get(&ctx, &src, MathMode::Display, 16.0, egui::Color32::BLACK).unwrap();
            first.get_or_insert(m.width);
            cache.paint(&painter, &m, egui::pos2(0.0, 100.0));
            m.width
        });
        assert!((width - 16.0).abs() > 0.01);
        assert_eq!(first, Some(16.0), "最初は仮の大きさ");
    }

    #[test]
    fn resubmitted_jobs_finish() {
        // 組版の途中で使われなくなって取り消され、また頼まれた数式も、最後には画像になる
        // （古い仕事の結果を新しい仕事のものと取り違えない）
        let ctx = egui::Context::default();
        let mut cache = MathCache::default();
        let src = format!(r"\def\a{{x}}\a{}", "{}".repeat(10));
        for round in 0..3 {
            // 1 フレームだけ頼んで、3 フレーム使わない（取り消される）
            run_frame(&ctx, |ctx| {
                cache.begin_frame(ctx);
                let _ = cache.get(ctx, &src, MathMode::Inline, 16.0, egui::Color32::BLACK);
            });
            if round < 2 {
                for _ in 0..3 {
                    run_frame(&ctx, |ctx| cache.begin_frame(ctx));
                }
            }
        }
        let ready = cache.settled_frame(&ctx, |cache| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let m = cache.get(&ctx, &src, MathMode::Inline, 16.0, egui::Color32::BLACK).unwrap();
            cache.paint(&painter, &m, egui::pos2(10.0, 100.0));
            cache.is_ready(&m)
        });
        assert!(ready, "描画待ちのまま");
    }

    #[test]
    fn visible_jobs_go_first() {
        // スレッドを動かさずに、待ちの列の順番だけを確かめる
        let w = Worker {
            shared: Arc::new(Shared::default()),
        };
        let key = |s: &str| Key {
            src: s.into(),
            mode: MathMode::Inline,
            em_px_bits: 17.6f32.to_bits(),
            color: [0, 0, 0, 255],
        };
        let next = |w: &Worker| w.shared.jobs.lock().unwrap().take_next(|_| true).map(|j| j.id);
        // 画面の外の先読み（1, 2）より、画面内の仕事（3）が先
        w.submit(1, key("a"), Task::Layout, 2048, false, 0);
        w.submit(2, key("b"), Task::Layout, 2048, false, 0);
        w.submit(3, key("c"), Task::Layout, 2048, true, 0);
        assert_eq!(next(&w), Some(3));
        // A → B → A と表示を切り替えると、A が次
        w.promote(1);
        w.promote(2);
        w.promote(1);
        assert_eq!(next(&w), Some(1));
        // 画面に出なくなった B は先読みに戻り、そのあとに頼んだ画面内の仕事が先
        w.submit(4, key("d"), Task::Layout, 2048, false, 0);
        w.demote(&HashSet::from([2]));
        w.submit(5, key("e"), Task::Layout, 2048, true, 0);
        assert_eq!(next(&w), Some(5));
        // 先読み同士は、最後に入ったものから（さっきまで画面にあった B が先）
        assert_eq!(next(&w), Some(2));
        assert_eq!(next(&w), Some(4));
        assert_eq!(next(&w), None);
        // 結果を溜める余裕のない仕事は飛ばし、収まる仕事を先にする（飛ばした仕事は列に残る）
        w.submit(6, key("f"), Task::Layout, 2048, true, 0);
        w.submit(7, key("g"), Task::Layout, 2048, true, 0);
        let mut q = w.shared.jobs.lock().unwrap();
        assert_eq!(q.take_next(|j| j.id != 7).map(|j| j.id), Some(6));
        assert_eq!(q.take_next(|j| j.id != 7).map(|j| j.id), None);
        assert_eq!(q.take_next(|_| true).map(|j| j.id), Some(7));
    }

    #[test]
    fn ink_outside_the_box_is_kept() {
        // 幅は正でも、字形が箱の左にはみ出す数式は、はみ出した分だけ余白を広げて描く
        let list = layout_math(r"\kern-1em x\kern1em", MathMode::Inline, egui::Color32::BLACK).unwrap();
        let em_px = 32.0;
        let m = box_metrics(&list, em_px);
        let base = (em_px * 0.15).ceil() + 1.0;
        assert!(m.pad_l > base + em_px * 0.5, "{}", m.pad_l);
        let r = rasterize(&list, em_px).unwrap();
        // 箱の左端より左（左の余白の中）にインクがある
        let left_ink = (0..r.height as usize).any(|y| {
            (0..(m.pad_l - base) as usize).any(|x| r.rgba[(y * r.width as usize + x) * 4 + 3] > 0)
        });
        assert!(left_ink);
        // 遠くに置かれた命令は、上限（2em）より外は切る（画像は巨大にならない）
        let far = layout_math(r"x\mathrlap{\kern1000em y}", MathMode::Inline, egui::Color32::BLACK).unwrap();
        assert!(box_metrics(&far, em_px).pad_r <= base + em_px * MAX_OVERHANG_EM as f32 + 1.0);
    }

    #[test]
    fn selection_follows_displayed_formula() {
        // 選んだ部品の数式が書き換えられたら選択は効かず、表示されなくなったら外れる
        let ctx = egui::Context::default();
        let mut cache = MathCache::default();
        let id = egui::Id::new("f");
        cache.begin_frame(&ctx);
        cache.select(id, "$x$".into());
        assert!(cache.is_selected(id, "$x$"));
        assert!(!cache.is_selected(id, "$y$"));
        cache.begin_frame(&ctx);
        assert!(!cache.is_selected(id, "$y$"));
        cache.begin_frame(&ctx);
        assert!(cache.selected.is_none());
    }

    #[test]
    fn combining_marks_stay_with_base() {
        assert!(is_extend('\u{3099}')); // 結合用の濁点
        assert!(is_extend('\u{0301}'));
        assert!(!is_extend('か'));
        // 濁点・ゼロ幅接合子でつないだ絵文字は分けない
        assert_eq!(text_pieces("か\u{3099}a+b 字"), vec!["か\u{3099}", "a+b", " ", "字"]);
        let zwj = "\u{1F469}\u{200D}\u{1F4BB}";
        assert_eq!(text_pieces(&format!("x {zwj}y")), vec!["x", " ", zwj, "y"]);
    }

    #[test]
    fn overhanging_ink_is_clickable() {
        // 数式の送り幅より右にはみ出したインクをクリックしても、その数式が選ばれる。
        // はみ出した分も段落の場所に含める（横スクロールで端まで届くように）
        let ctx = egui::Context::default();
        let mut cache = MathCache::default();
        let src = r"\kern1em x\kern-1em";
        let draw = |cache: &mut MathCache, events| {
            let mut para = egui::Rect::NOTHING;
            let mut area = egui::Rect::NOTHING;
            let input = egui::RawInput { events, ..Default::default() };
            let _ = ctx.run(input, |ctx| {
                cache.begin_frame(ctx);
                egui::CentralPanel::default().show(ctx, |ui| {
                    // 段落が場所として取った範囲（はみ出したインクは含まない）
                    let r = ui.horizontal(|ui| {
                        inline_paragraph(ui, cache, &format!("a ${src}$"), egui::FontId::proportional(16.0))
                    });
                    para = r.response.rect;
                    area = r.inner.rect;
                });
            });
            let m = cache.get(&ctx, src, MathMode::Inline, 16.0, egui::Color32::BLACK).unwrap();
            ((para, area, m), cache.pending() == 0)
        };
        let (para, area, m) = settled_frames(2, || draw(&mut cache, Vec::new()));
        assert!(m.ink[2] > 4.0, "{:?}", m.ink);
        assert!((area.right() - para.right()).abs() < 0.5, "{area:?} {para:?}");
        let p = egui::pos2(area.right() - 2.0, area.center().y);
        draw(&mut cache, vec![
            egui::Event::PointerMoved(p),
            egui::Event::PointerButton { pos: p, button: egui::PointerButton::Primary, pressed: true, modifiers: Default::default() },
            egui::Event::PointerButton { pos: p, button: egui::PointerButton::Primary, pressed: false, modifiers: Default::default() },
        ]);
        draw(&mut cache, Vec::new());
        assert_eq!(cache.selected.as_ref().map(|s| s.1.as_str()), Some(format!("${src}$").as_str()));
    }

    #[test]
    fn block_ink_stays_inside_its_place() {
        // 箱 100・左のはみ出し 0・右 20 なら、場所 120 にちょうど収まる
        let left = block_left(0.0, 120.0, 120.0, 0.0);
        assert_eq!((left, left + 100.0 + 20.0), (0.0, 120.0));
        // 場所が広ければ、インクを含めて中央に置く
        let left = block_left(0.0, 200.0, 120.0, 0.0);
        assert_eq!((left, left + 120.0), (40.0, 160.0));
        // 左にはみ出すときは、その分だけ右に寄せる
        assert_eq!(block_left(0.0, 130.0, 130.0, 10.0), 10.0);
    }

    #[test]
    fn negative_width_is_rejected() {
        let ctx = egui::Context::default();
        let mut cache = MathCache::default();
        cache.begin_frame(&ctx);
        assert!(cache.get(&ctx, r"\kern-100em", MathMode::Inline, 16.0, egui::Color32::BLACK).is_err());
        // 中の負のカーンはよい
        let valid = cache.settled_frame(&ctx, |cache| {
            cache.get(&ctx, r"a\kern-0.1em b", MathMode::Inline, 16.0, egui::Color32::BLACK)
        });
        assert!(valid.is_ok());
        // 大きさが 0 や NaN の文字は組まない
        assert!(cache.get(&ctx, "x", MathMode::Inline, 0.0, egui::Color32::BLACK).is_err());
        assert!(cache.get(&ctx, "x", MathMode::Inline, f32::NAN, egui::Color32::BLACK).is_err());
    }

    #[test]
    fn non_finite_sizes_are_rejected() {
        // f32 にすると -∞ になる幅を UI に渡さない
        let kern = format!(r"x\kern-1{}em y", "0".repeat(40));
        assert!(render_math(&kern, MathMode::Inline, 17.6, egui::Color32::BLACK).is_err());
        let ctx = egui::Context::default();
        let mut cache = MathCache::default();
        cache.begin_frame(&ctx);
        assert!(cache.get(&ctx, &kern, MathMode::Inline, 16.0, egui::Color32::BLACK).is_err());
    }

    #[test]
    fn upload_checks_current_texture_limit() {
        // 描いている間に GPU の上限が下がっても、上限を超える画像は登録しない
        let ctx = egui::Context::default();
        let side = ctx.input(|i| i.max_texture_side) as u32 + 1;
        let r = MathRaster {
            width: side,
            height: 1,
            rgba: vec![0; side as usize * 4],
        };
        assert!(upload(&ctx, "x", &r).is_err());
    }

    #[test]
    fn japanese_text_uses_fallback_font() {
        // Windows のフォントがある環境だけで確かめる
        let Ok(dir) = std::env::var("WINDIR") else { return };
        let Ok(b) = std::fs::read(format!("{dir}/Fonts/meiryo.ttc")) else { return };
        set_fallback_font(b.leak(), 0);
        let m = fallback_metrics(r"\text{面積}");
        let g = m.get(&'面').expect("面 の寸法");
        // メイリオは全角の枠（上 0.88em・下 0.12em ほど）を使う
        assert!((g.height + g.depth - 1.0).abs() < 0.1, "{} {}", g.height, g.depth);
        assert!(g.width > 0.9 && g.width < 1.1, "{}", g.width);
        let r = render_math(r"\text{面積} = \pi r^2", MathMode::Display, 32.0, egui::Color32::BLACK).unwrap();
        assert!(r.width > 1);
    }

    /// テスト用の 1 フレーム（画面は 10000×10000 ポイント）
    fn run_frame(ctx: &egui::Context, f: impl FnMut(&egui::Context)) {
        let _ = ctx.run(egui::RawInput::default(), f);
    }

    #[test]
    fn renders_in_background_when_over_budget() {
        // 1 フレームの持ち時間を超える数の数式を描くと、残りは別のスレッドで描かれ、
        // 描き続けていれば数フレームのうちにすべて画像になる
        let ctx = egui::Context::default();
        let mut cache = MathCache::default();
        let srcs: Vec<String> = (0..300)
            .map(|i| format!(r"\int_0^{{{i}}} \frac{{x^{i}}}{{\sqrt{{1+x^2}}}}\,dx"))
            .collect();
        let mut saw_pending = false;
        settled_frames(2, || {
            let mut ready = 0;
            run_frame(&ctx, |ctx| {
                cache.begin_frame(ctx);
                let painter = ctx.layer_painter(egui::LayerId::background());
                for s in &srcs {
                    let m = cache.get(ctx, s, MathMode::Display, 40.0, egui::Color32::BLACK).unwrap();
                    assert!(m.width > 0.0 && m.ascent > 0.0);
                    cache.paint(&painter, &m, egui::pos2(10.0, 100.0));
                    if cache.is_ready(&m) {
                        ready += 1;
                    }
                }
            });
            let pending = cache.pending();
            saw_pending |= pending > 0;
            ((), ready == srcs.len() && pending == 0)
        });
        assert!(saw_pending, "すべてその場で描けてしまい、別のスレッドを試せていない");
        assert_eq!(cache.pending(), 0);
        // キャッシュを捨てると画像化のスレッドも終わる（終わらなければここで止まる）
        drop(cache);
    }

    #[test]
    fn offscreen_formulas_are_not_rasterized() {
        // 画面の外に置いた数式は、組版だけして画像は作らない
        let ctx = egui::Context::default();
        let mut cache = MathCache::default();
        let offscreen = cache.settled_frame(&ctx, |cache| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let m = cache.get(&ctx, r"\frac{a}{b}", MathMode::Inline, 16.0, egui::Color32::BLACK).unwrap();
            cache.paint(&painter, &m, egui::pos2(10.0, 50_000.0));
            m
        });
        assert!(!cache.is_ready(&offscreen));
        let mut queued = false;
        let ready = cache.settled_frame(&ctx, |cache| {
            cache.exhaust_budgets();
            let m = cache.get(&ctx, r"\frac{a}{b}", MathMode::Inline, 16.0, egui::Color32::BLACK).unwrap();
            cache.paint(&ctx.layer_painter(egui::LayerId::background()), &m, egui::pos2(10.0, 50.0));
            queued |= cache.pending() > 0;
            cache.is_ready(&m)
        });
        assert!(queued && ready);
    }

    #[test]
    fn box_size_follows_pixels_per_point() {
        // 20pt・拡大率 1.0 と 16pt・拡大率 1.25 は物理ピクセルでは同じ大きさ。
        // 論理ポイントの大きさは、それぞれの拡大率で換算される
        let ctx = egui::Context::default();
        let mut cache = MathCache::default();
        let w1 = cache.settled_frame(&ctx, |cache| {
            assert_eq!(ctx.pixels_per_point(), 1.0);
            cache.get(&ctx, "x+y", MathMode::Inline, 20.0, egui::Color32::BLACK).unwrap().width
        });
        ctx.set_zoom_factor(1.25);
        run_frame(&ctx, |_| {});
        let w2 = cache.settled_frame(&ctx, |cache| {
            assert_eq!(ctx.pixels_per_point(), 1.25);
            cache.get(&ctx, "x+y", MathMode::Inline, 16.0, egui::Color32::BLACK).unwrap().width
        });
        assert!((w2 * 1.25 - w1).abs() < 0.01, "{w1} {w2}");
    }

    #[test]
    fn rejects_too_large_formulas() {
        // 面積は上限内でも、一辺がテクスチャの上限を超える数式は描かない
        assert!(render_math(r"\rule{1000em}{0.1em}", MathMode::Inline, 17.6, egui::Color32::BLACK).is_err());
        // 極端に大きくてもパニックしない
        assert!(render_math(r"\rule{100000000em}{100000000em}", MathMode::Inline, 17.6, egui::Color32::BLACK).is_err());
        // キャッシュは組版の時点で誤りにする（描画待ちの寸法を UI に渡さない）
        let ctx = egui::Context::default();
        let mut cache = MathCache::default();
        cache.begin_frame(&ctx);
        assert!(cache.get(&ctx, r"\rule{1000em}{0.1em}", MathMode::Inline, 16.0, egui::Color32::BLACK).is_err());
    }

    #[test]
    fn far_dashed_line_does_not_hang() {
        // 箱から遠く離れた破線（f32 では 8px を足しても位置が変わらない）でも止まらない
        let black = RColor { r: 0.0, g: 0.0, b: 0.0, a: 1.0 };
        let list = DisplayList {
            items: vec![DisplayItem::Line {
                x: 1.0e8,
                y: 0.5,
                width: 16.0,
                thickness: 0.05,
                color: black,
                dashed: true,
            }],
            width: 1.0,
            height: 1.0,
            depth: 0.0,
        };
        let t0 = Instant::now();
        rasterize(&list, 17.6).unwrap();
        assert!(t0.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn light_text_edges_are_not_darkened() {
        // 白い数式の縁（半透明の画素）も、色は白のまま（アルファを掛けていない）
        let r = render_math(r"\frac{a}{b}", MathMode::Display, 32.0, egui::Color32::WHITE).unwrap();
        let edges: Vec<&[u8]> = r.rgba.chunks(4).filter(|p| p[3] > 0 && p[3] < 255).collect();
        assert!(!edges.is_empty());
        assert!(edges.iter().all(|p| p[0] >= 250 && p[1] >= 250 && p[2] >= 250));
    }

    #[test]
    fn reports_parse_error() {
        assert!(render_math(r"\frac{a}{", MathMode::Inline, 32.0, egui::Color32::BLACK).is_err());
    }
}
