//! `MdDoc` を egui で描く (dev1 は読み取り専用)

use super::{Align, Block, BlockKind, Inline, Item, MdDoc};
use eframe::egui::{
    self, text::LayoutJob, Color32, FontFamily, FontId, Label, RichText, Stroke, TextFormat, TextWrapMode,
};

/// 太字に使うフォントの家族名。`setup_fonts` が Windows の太字フォント (meiryob.ttc など) を
/// 見つけたときだけ登録する。登録されていなければ、太字は強調色で代用する
pub const BOLD_FAMILY: &str = "md_bold";

/// 描画の設定
#[derive(Clone, Debug)]
pub struct ViewOpts {
    /// 本文の文字の大きさ (「表示」メニューの文字サイズ)
    pub font_size: f32,
}

/// 描画の結果
#[derive(Clone, Debug, Default)]
pub struct PreviewOutput {
    /// ブロックがダブルクリックされたとき、その原文の位置 (バイト位置。ブロックの `src.start`)
    pub dblclick_src: Option<usize>,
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
fn build_job(inlines: &[Inline], base: Base, th: &Theme) -> LayoutJob {
    let mut job = LayoutJob::default();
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
                job.append(text, 0.0, fmt);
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
                    job.append(j, 0.0, fmt);
                }
            }
            Inline::HardBreak => {
                let fmt = TextFormat {
                    font_id: FontId::new(base.size, FontFamily::Proportional),
                    color: base.color,
                    line_height: line_h,
                    ..Default::default()
                };
                job.append("\n", 0.0, fmt);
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
                job.append(&format!("[画像: {alt}]"), 0.0, fmt);
            }
            Inline::Html(raw) => {
                let fmt = TextFormat {
                    font_id: FontId::new(base.size * 0.92, FontFamily::Monospace),
                    color: th.weak,
                    line_height: line_h,
                    ..Default::default()
                };
                job.append(raw, 0.0, fmt);
            }
        }
    }
    job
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
    let mut cx = Cx { th, out: &mut out };
    egui::ScrollArea::vertical()
        .id_salt(id_salt)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Frame::none().inner_margin(12.0).show(ui, |ui| {
                // 間隔は自分で決める
                ui.spacing_mut().item_spacing.y = 0.0;
                render_blocks(&mut cx, ui, &doc.blocks, id_salt, false);
            });
        });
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
        render_block(cx, ui, b, id.with(i));
    }
}

fn render_block(cx: &mut Cx, ui: &mut egui::Ui, b: &Block, id: egui::Id) {
    let size = cx.th.size;
    match &b.kind {
        BlockKind::Heading { level, inlines } => {
            let scale = heading_scale(*level);
            let color = if *level >= 6 { cx.th.weak } else { cx.th.strong };
            let job = build_job(inlines, Base { size: size * scale, color, bold: true }, &cx.th);
            let r = ui.add(Label::new(job).selectable(true));
            check_dblclick(cx, ui, r.rect, b.src.start);
            if *level <= 2 {
                ui.add_space(size * 0.3);
                hline(ui);
            }
            ui.add_space(size * 0.2);
        }
        BlockKind::Paragraph { inlines } => {
            let job = build_job(inlines, Base { size, color: cx.th.text, bold: false }, &cx.th);
            let r = ui.add(Label::new(job).selectable(true));
            check_dblclick(cx, ui, r.rect, b.src.start);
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
                            ui.add(
                                Label::new(
                                    RichText::new(t).font(FontId::new(size * 0.92, FontFamily::Monospace)).color(cx.th.text),
                                )
                                .wrap_mode(TextWrapMode::Extend)
                                .selectable(true),
                            );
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
    let mk = |cells: &[Vec<Inline>], bold: bool, th: &Theme| -> Vec<LayoutJob> {
        (0..ncol)
            .map(|c| {
                let inl: &[Inline] = cells.get(c).map(|v| v.as_slice()).unwrap_or(&[]);
                let mut j = build_job(inl, Base { size, color: th.text, bold }, th);
                j.wrap.max_width = f32::INFINITY;
                j
            })
            .collect()
    };
    let head_jobs = mk(head, true, &cx.th);
    let row_jobs: Vec<Vec<LayoutJob>> = rows.iter().map(|r| mk(r, false, &cx.th)).collect();
    // 列の幅 (一番広いセルに合わせる)
    let mut widths = vec![0.0f32; ncol];
    ui.fonts(|f| {
        for r in std::iter::once(&head_jobs).chain(row_jobs.iter()) {
            for (c, j) in r.iter().enumerate() {
                widths[c] = widths[c].max(f.layout_job(j.clone()).size().x);
            }
        }
    });
    let stroke = ui.visuals().widgets.noninteractive.bg_stroke;
    let fr = egui::Frame::none().stroke(stroke).inner_margin(4.0).show(ui, |ui| {
        egui::ScrollArea::horizontal().id_salt(id.with("table_scroll")).auto_shrink([true, true]).show(ui, |ui| {
            egui::Grid::new(id.with("table"))
                .striped(true)
                .spacing(egui::vec2(18.0, 6.0))
                .show(ui, |ui| {
                    for r in std::iter::once(&head_jobs).chain(row_jobs.iter()) {
                        for (c, j) in r.iter().enumerate() {
                            let a = match aligns.get(c).copied().unwrap_or(Align::None) {
                                Align::Center => egui::Align::Center,
                                Align::Right => egui::Align::Max,
                                _ => egui::Align::Min,
                            };
                            let w = widths[c];
                            ui.allocate_ui_with_layout(egui::vec2(w, 0.0), egui::Layout::top_down(a), |ui| {
                                ui.set_width(w);
                                ui.add(Label::new(j.clone()).wrap_mode(TextWrapMode::Extend).selectable(true));
                            });
                        }
                        ui.end_row();
                    }
                });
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
        let opts = ViewOpts { font_size: 14.0 };
        (0..frames)
            .map(|_| {
                let mut out = None;
                let _ = ctx.run(egui::RawInput::default(), |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        out = Some(show(ui, doc, &opts, egui::Id::new("t")));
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
        let j = build_job(&[t("こんにちは"), Inline::SoftBreak, t("世界")], base, &th);
        assert_eq!(j.text, "こんにちは世界");
        let j = build_job(&[t("hello"), Inline::SoftBreak, t("world")], base, &th);
        assert_eq!(j.text, "hello world");
        let j = build_job(&[t("a"), Inline::HardBreak, t("b")], base, &th);
        assert_eq!(j.text, "a\nb");
    }
}
