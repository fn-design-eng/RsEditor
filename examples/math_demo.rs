//! LaTeX の数式を egui で描く部品（src/math.rs）の確認用アプリ
//!
//! 実行: `cargo run --release --example math_demo`
//! テスト: `cargo test --example math_demo`
//!
//! 左の欄に書いた文章を右に表示する。空行で段落を分け、`$$...$$` だけの段落は
//! ブロックの数式、それ以外の段落の `$...$` は行内の数式として描く。

#[path = "../src/math.rs"]
mod math;

use eframe::egui;
use math::{MathCache, MathMode};

const SAMPLE: &str = r#"分数・上付き・下付き: $\frac{a+b}{c}$、$x^2 + y_i^{n+1}$、$e^{i\pi} + 1 = 0$ のように文の中に書ける。$5 と $10 は金額なので数式にしない。

根号: $\sqrt{2}$ と $\sqrt[3]{x^3+1}$。ギリシャ文字: $\alpha, \beta, \gamma, \Delta, \Omega, \varepsilon, \lambda, \pi$。

$$\sum_{k=1}^{n} k = \frac{n(n+1)}{2}$$

$$\int_{-\infty}^{\infty} e^{-x^2}\,dx = \sqrt{\pi}$$

$$A = \begin{pmatrix} a_{11} & a_{12} & \cdots \\ a_{21} & a_{22} & \cdots \\ \vdots & \vdots & \ddots \end{pmatrix}, \quad \det\begin{bmatrix} a & b \\ c & d \end{bmatrix} = ad - bc$$

$$f(x) = \begin{cases} x^2 & (x \ge 0) \\ -x & (x < 0) \end{cases}$$

$$\lim_{n\to\infty}\left(1+\frac{1}{n}\right)^n = e, \qquad \nabla \cdot \mathbf{E} = \frac{\rho}{\varepsilon_0}$$

$$\text{面積} = \pi r^2 \quad (r\text{ は半径})$$

行内の総和 $\sum_{k=1}^n k$ と積分 $\int_0^1 x\,dx$ は添字が横に付く。誤り: $\frac{a}{$ は赤字で元の文字列を出す。"#;

struct App {
    src: String,
    cache: MathCache,
    font_size: f32,
    zoom: f32,
    dark: bool,
    last_ms: f64,
}

fn main() -> eframe::Result<()> {
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1200.0, 800.0])
            .with_title("数式の描画の試作"),
        ..Default::default()
    };
    eframe::run_native(
        "math_demo",
        opts,
        Box::new(|cc| {
            setup_fonts(&cc.egui_ctx);
            Ok(Box::new(App {
                src: SAMPLE.to_owned(),
                cache: MathCache::default(),
                font_size: 16.0,
                zoom: 1.0,
                dark: cc.egui_ctx.style().visuals.dark_mode,
                last_ms: 0.0,
            }))
        }),
    )
}

/// 日本語を表示するため Windows のフォントを読み込む（本体の setup_fonts を簡単にしたもの）。
/// 同じフォントを数式の中の日本語（`\text{...}`）にも使う。
fn setup_fonts(ctx: &egui::Context) {
    let dir = std::env::var("WINDIR").map(|w| format!("{w}\\Fonts")).unwrap_or_default();
    let mut fonts = egui::FontDefinitions::default();
    for file in ["meiryo.ttc", "YuGothM.ttc", "msgothic.ttc"] {
        if let Ok(b) = std::fs::read(format!("{dir}\\{file}")) {
            math::set_fallback_font(b.clone(), 0);
            fonts.font_data.insert("jp".into(), egui::FontData::from_owned(b));
            for fam in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
                fonts.families.entry(fam).or_default().push("jp".into());
            }
            break;
        }
    }
    ctx.set_fonts(fonts);
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.cache.begin_frame();
        egui::TopBottomPanel::top("bar").show(ctx, |ui| {
            ui.horizontal(|ui| {
                if ui.selectable_label(!self.dark, "ライト").clicked() {
                    self.dark = false;
                }
                if ui.selectable_label(self.dark, "ダーク").clicked() {
                    self.dark = true;
                }
                ui.separator();
                ui.label("文字の大きさ");
                ui.add(egui::Slider::new(&mut self.font_size, 10.0..=40.0).step_by(1.0));
                ui.label("拡大率");
                ui.add(egui::Slider::new(&mut self.zoom, 0.5..=3.0).step_by(0.25));
                ui.separator();
                ui.label(format!(
                    "キャッシュ {} 件 / 前のフレームの描画 {:.1} ms",
                    self.cache.len(),
                    self.last_ms
                ));
            });
        });
        ctx.set_visuals(if self.dark {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        });
        if (ctx.zoom_factor() - self.zoom).abs() > 1e-3 {
            ctx.set_zoom_factor(self.zoom);
        }

        egui::SidePanel::left("src")
            .resizable(true)
            .default_width(480.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.add(
                        egui::TextEdit::multiline(&mut self.src)
                            .font(egui::FontId::monospace(13.0))
                            .desired_width(f32::INFINITY)
                            .desired_rows(40),
                    );
                });
            });

        let t0 = std::time::Instant::now();
        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                let font = egui::FontId::proportional(self.font_size);
                for para in self.src.split("\n\n") {
                    let p = para.trim();
                    if p.is_empty() {
                        continue;
                    }
                    if let Some(body) = p.strip_prefix("$$").and_then(|s| s.strip_suffix("$$")) {
                        math::display_math(ui, &mut self.cache, body.trim(), self.font_size);
                    } else {
                        math::inline_paragraph(ui, &mut self.cache, &p.replace('\n', " "), font.clone());
                    }
                    ui.add_space(self.font_size * 0.6);
                }
                // 行内とブロックの違いを並べて見る
                ui.separator();
                ui.label("同じ式の行内（左）とブロック（右）:");
                ui.horizontal(|ui| {
                    let c = ui.visuals().text_color();
                    for mode in [MathMode::Inline, MathMode::Display] {
                        if let Ok(m) = self.cache.get(ui.ctx(), r"\sum_{i=1}^n \frac{1}{i^2}", mode, self.font_size, c) {
                            let (r, _) = ui.allocate_exact_size(m.size() + egui::vec2(24.0, 0.0), egui::Sense::hover());
                            m.paint_at_baseline(ui.painter(), egui::pos2(r.left(), r.top() + m.ascent));
                        }
                    }
                });
            });
        });
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        if self.cache.rendered_this_frame > 0 {
            self.last_ms = ms;
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn sample_formulas_render() {
        // サンプルのブロックの数式がすべて解析・描画できる
        for para in super::SAMPLE.split("\n\n") {
            if let Some(body) = para.trim().strip_prefix("$$").and_then(|s| s.strip_suffix("$$")) {
                super::math::render_math(body, super::MathMode::Display, 24.0, eframe::egui::Color32::BLACK)
                    .unwrap_or_else(|e| panic!("{body}: {e}"));
            }
        }
    }
}
