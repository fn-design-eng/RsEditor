//! アプリ内のヘルプ (使い方・ライセンス・バージョン情報) の窓。
//!
//! 窓はアプリ全体で 1 つの、独立した OS のウィンドウ (egui の viewport。状態は `HelpState`)。
//! 目次 (使い方の各ページ・ライセンス・バージョン情報) と本文を 1 つの窓に並べる。使い方の本文は `help/*.md` を
//! 実行ファイルに埋め込み、ごく簡単な Markdown (`parse`) で描く。

use eframe::egui;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

// help/images/ の PNG の表 (build.rs が作る): ("images/名前.png", 中身)
include!(concat!(env!("OUT_DIR"), "/help_images.rs"));

/// RsEditor 本体のライセンス
pub const LICENSE_TEXT: &str = include_str!("../LICENSE");
/// 使っているライブラリのライセンス (`python tools/third_party_licenses.py` で作る)
pub const THIRD_PARTY_TEXT: &str = include_str!("../assets/THIRD_PARTY_LICENSES.txt");

/// 使い方のページ (題名, 本文)。目次はこの並びで出す
pub const PAGES: &[(&str, &str)] = &[
    ("はじめに", include_str!("../help/index.md")),
    ("ファイルを開く・保存する", include_str!("../help/files.md")),
    ("タブとウィンドウ", include_str!("../help/tabs.md")),
    ("文字コードと改行コード", include_str!("../help/encoding.md")),
    ("検索と置換", include_str!("../help/search.md")),
    ("表示の設定", include_str!("../help/view.md")),
    ("Markdown", include_str!("../help/markdown.md")),
    ("Markdown の書き方", include_str!("../help/markdown_syntax.md")),
    ("JSON", include_str!("../help/json.md")),
    ("自動退避と復元", include_str!("../help/recovery.md")),
    ("キー操作の一覧", include_str!("../help/keys.md")),
    ("困ったときは", include_str!("../help/trouble.md")),
];

// ---------------------------------------------------------------------------
// 簡単な Markdown
// ---------------------------------------------------------------------------

/// 行内の 1 区間 (同じ書式の文字列)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub text: String,
    pub bold: bool,
    pub code: bool,
}

/// 本文の 1 ブロック
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    /// 見出し (レベルは 1〜3)
    Heading(u8, Vec<Span>),
    /// 箇条書き (深さは 0 から)
    Bullet(usize, Vec<Span>),
    /// 番号付き (深さと、書かれている番号)
    Numbered(usize, u32, Vec<Span>),
    /// 段落
    Para(Vec<Span>),
    /// 表 (見出しの行と、本文の行。どの行も見出しと同じ列数にそろえてある)
    Table { header: Vec<Vec<Span>>, rows: Vec<Vec<Vec<Span>>> },
    /// 画像 (1 行だけの `![説明](images/名前.png)`)。path は `HELP_IMAGES` の名前
    Image { path: String, alt: String },
    /// 書き方の見本 (バッククォート 4 つで囲んだ行の中身)。左にソース、右にプレビューで描く。
    /// 検索の対象にはしない
    Sample(String),
}

/// 1 行だけの `![説明](パス)` を (パス, 説明) にする
fn image_line(t: &str) -> Option<(String, String)> {
    let rest = t.strip_prefix("![")?.strip_suffix(')')?;
    let (alt, path) = rest.split_once("](")?;
    if alt.contains(['[', ']']) || path.is_empty() || path.contains(['(', ')', ' ']) {
        return None;
    }
    Some((path.to_owned(), alt.trim().to_owned()))
}

fn plain(text: &str) -> Span {
    Span { text: text.to_owned(), bold: false, code: false }
}

/// 行内の `**太字**` と `` `コード` `` を分ける。閉じていない記号は、そのままの文字として残す
fn parse_inline(s: &str) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::new();
    let mut buf = String::new();
    let flush = |buf: &mut String, out: &mut Vec<Span>| {
        if !buf.is_empty() {
            out.push(plain(buf));
            buf.clear();
        }
    };
    let mut rest = s;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("**") {
            // 中身が空 (****) のときは太字にしない
            if let Some(end) = after.find("**").filter(|&e| e > 0) {
                flush(&mut buf, &mut out);
                out.push(Span { text: after[..end].to_owned(), bold: true, code: false });
                rest = &after[end + 2..];
                continue;
            }
        } else if let Some(after) = rest.strip_prefix('`') {
            if let Some(end) = after.find('`').filter(|&e| e > 0) {
                flush(&mut buf, &mut out);
                out.push(Span { text: after[..end].to_owned(), bold: false, code: true });
                rest = &after[end + 1..];
                continue;
            }
        }
        // 書式にならなかった `*` / `` ` `` は、続いている同じ記号をまとめてそのままの文字にする
        // (「****」の途中の記号が、後ろの「**太字**」の始まりと組にならないように)
        let c = rest.chars().next().unwrap();
        let n = if c == '*' || c == '`' { rest.bytes().take_while(|&b| b == c as u8).count() } else { c.len_utf8() };
        buf.push_str(&rest[..n]);
        rest = &rest[n..];
    }
    flush(&mut buf, &mut out);
    out
}

/// 行の先頭の `- ` / `* ` / `1. ` を調べる。(印の後の本文, 番号 (番号付きのみ)) を返す
fn list_marker(t: &str) -> Option<(&str, Option<u32>)> {
    if let Some(r) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
        return Some((r, None));
    }
    let digits = t.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 && digits <= 9 {
        if let Some(r) = t[digits..].strip_prefix(". ") {
            return Some((r, t[..digits].parse().ok()));
        }
    }
    None
}

/// 段落の行をつなぐときの区切り: 日本語は詰め、ASCII の文字 (英数字・記号) どうしが接するときは
/// 空白 1 つを入れる (英文の行の折り返しを単語の区切りとして扱う)
fn joiner(prev: &str, next: &str) -> &'static str {
    match (prev.chars().last(), next.chars().next()) {
        (Some(a), Some(b)) if a.is_ascii() && b.is_ascii() => " ",
        _ => "",
    }
}

/// `| a | b |` の形 (両端に `|`) の行を、セルに分ける (前後の空白は除く)
fn table_cells(t: &str) -> Option<Vec<&str>> {
    let inner = t.strip_prefix('|')?.strip_suffix('|')?;
    Some(inner.split('|').map(str::trim).collect())
}

/// 表の区切りの行 (`|---|:---:|`) か
fn is_table_sep(t: &str) -> bool {
    table_cells(t).is_some_and(|cells| {
        cells.iter().all(|c| {
            let c = c.strip_prefix(':').unwrap_or(c);
            let c = c.strip_suffix(':').unwrap_or(c);
            !c.is_empty() && c.bytes().all(|b| b == b'-')
        })
    })
}

/// 見本の囲み (コードブロックの 3 つの `` ` `` を見本の中に書けるよう、4 つ)
const SAMPLE_FENCE: &str = "````";

/// 簡単な Markdown を、ブロックの並びにする
pub fn parse(md: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut para = String::new();
    fn end_para(para: &mut String, blocks: &mut Vec<Block>) {
        if !para.is_empty() {
            blocks.push(Block::Para(parse_inline(para)));
            para.clear();
        }
    }
    let raw: Vec<&str> = md.lines().collect();
    let lines: Vec<&str> = raw.iter().map(|l| l.trim_end()).collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        let t = line.trim_start();
        // 見本 (バッククォート 4 つ以上の囲み。中身は書いたまま (行末の空白も) 取る。閉じが無ければ最後まで)
        if t.starts_with(SAMPLE_FENCE) {
            end_para(&mut para, &mut blocks);
            let mut body: Vec<&str> = Vec::new();
            while i < raw.len() && !raw[i].trim().starts_with(SAMPLE_FENCE) {
                body.push(raw[i]);
                i += 1;
            }
            i += 1; // 閉じの行
            blocks.push(Block::Sample(body.join("\n")));
            continue;
        }
        if t.is_empty() {
            end_para(&mut para, &mut blocks);
            continue;
        }
        // 表 (見出しの行の次が区切りの行のときだけ。無ければ普通の段落)
        if let Some(head) = table_cells(t) {
            if lines.get(i).is_some_and(|n| is_table_sep(n.trim())) {
                end_para(&mut para, &mut blocks);
                i += 1;
                let n = head.len();
                let mut rows = Vec::new();
                while let Some(cells) = lines.get(i).and_then(|l| table_cells(l.trim())) {
                    i += 1;
                    let mut row: Vec<Vec<Span>> = cells.into_iter().take(n).map(parse_inline).collect();
                    row.resize_with(n, Vec::new);
                    rows.push(row);
                }
                blocks.push(Block::Table { header: head.into_iter().map(parse_inline).collect(), rows });
                continue;
            }
        }
        // 画像 (1 行だけ)
        if let Some((path, alt)) = image_line(t) {
            end_para(&mut para, &mut blocks);
            blocks.push(Block::Image { path, alt });
            continue;
        }
        // 見出し (# の後に空白)
        let hashes = t.bytes().take_while(|&b| b == b'#').count();
        if (1..=3).contains(&hashes) {
            if let Some(r) = t[hashes..].strip_prefix(' ') {
                end_para(&mut para, &mut blocks);
                blocks.push(Block::Heading(hashes as u8, parse_inline(r.trim())));
                continue;
            }
        }
        // 箇条書き・番号付き (先頭の空白 2 つごとに 1 段深い)
        if let Some((body, num)) = list_marker(t) {
            end_para(&mut para, &mut blocks);
            // 深さは先頭の半角の空白だけで数える (全角の空白やタブは数えない)
            let depth = line.bytes().take_while(|&b| b == b' ').count() / 2;
            let spans = parse_inline(body.trim());
            blocks.push(match num {
                Some(n) => Block::Numbered(depth, n, spans),
                None => Block::Bullet(depth, spans),
            });
            continue;
        }
        // 段落の続き
        if !para.is_empty() {
            para.push_str(joiner(&para, t));
        }
        para.push_str(t);
    }
    end_para(&mut para, &mut blocks);
    blocks
}

/// ブロックの並びを描く (折り返しは窓の幅に合わせる)
fn render(ui: &mut egui::Ui, blocks: &[Block], hl: &Highlight<'_>, scroll_to: &mut Option<usize>) {
    render_range(ui, blocks, 0..blocks.len(), hl, scroll_to);
}

/// `render` の、ブロックの一部 (`range`) だけを描く版。ブロックの番号は、`blocks` の中のまま
fn render_range(
    ui: &mut egui::Ui,
    blocks: &[Block],
    range: std::ops::Range<usize>,
    hl: &Highlight<'_>,
    scroll_to: &mut Option<usize>,
) {
    let body = egui::TextStyle::Body.resolve(ui.style()).size;
    let normal = ui.visuals().text_color();
    let strong = ui.visuals().strong_text_color();
    let code_bg = ui.visuals().code_bg_color;
    let job = move |spans: &[Span], prefix: &str, size: f32, heading: bool| {
        let mut job = egui::text::LayoutJob::default();
        let color = if heading { strong } else { normal };
        if !prefix.is_empty() {
            job.append(prefix, 0.0, egui::TextFormat::simple(egui::FontId::proportional(size), color));
        }
        for s in spans {
            let fmt = if s.code {
                egui::TextFormat {
                    font_id: egui::FontId::monospace(size),
                    color,
                    background: code_bg,
                    ..Default::default()
                }
            } else {
                // 太字: 使っている字体に太い字が無いので、強調の色で示す
                egui::TextFormat::simple(
                    egui::FontId::proportional(size),
                    if s.bold { strong } else { color },
                )
            };
            job.append(&s.text, 0.0, fmt);
        }
        job
    };
    let mut table_no = 0usize;
    for (bi, b) in blocks.iter().enumerate().take(range.end).skip(range.start) {
        let top = ui.cursor().top();
        match b {
            Block::Sample(src) => render_sample(ui, src, bi),
            Block::Table { header, rows } => {
                render_table(ui, &job, hl, bi, header, rows, table_no, body, scroll_to);
                table_no += 1;
                ui.add_space(4.0);
            }
            Block::Image { path, alt } => render_image(ui, path, alt, body, hl, bi, scroll_to),
            Block::Heading(level, spans) => {
                let (size, above) = match level {
                    1 => (body * 1.6, 4.0),
                    2 => (body * 1.3, 10.0),
                    _ => (body * 1.1, 6.0),
                };
                ui.add_space(above);
                add_hl_label(ui, job(spans, "", size, true), spans, "", hl, bi, 0, scroll_to);
                ui.add_space(2.0);
            }
            Block::Para(spans) => {
                add_hl_label(ui, job(spans, "", body, false), spans, "", hl, bi, 0, scroll_to);
                ui.add_space(4.0);
            }
            Block::Bullet(depth, spans) | Block::Numbered(depth, _, spans) => {
                let marker = match b {
                    Block::Numbered(_, n, _) => format!("{n}. "),
                    _ => "・".to_owned(),
                };
                egui::Frame::none()
                    .inner_margin(egui::Margin { left: 12.0 + 18.0 * *depth as f32, ..Default::default() })
                    .show(ui, |ui| {
                        add_hl_label(ui, job(spans, &marker, body, false), spans, &marker, hl, bi, 0, scroll_to);
                    });
            }
        }
        // 一致した文字の位置へ動かせなかったとき (選んだ一致の印が無いなど) は、ブロック全体を中央へ
        if *scroll_to == Some(bi) {
            *scroll_to = None;
            let bottom = ui.cursor().top().max(top);
            let rect = egui::Rect::from_x_y_ranges(ui.max_rect().x_range(), top..=bottom);
            request_scroll(ui, rect);
            ui.ctx().request_repaint();
        }
    }
}

/// 本文のスクロールで中央へ見せたい矩形 (`show_usage` が、本文を描き終えた後に外側のスクロールで動かす)
fn scroll_target_id() -> egui::Id {
    egui::Id::new("help_scroll_target")
}

/// 見本のプレビューの高さが変わった印 (そのフレームの、見本より下の位置は古い高さのものなので、
/// 移動をもう一度行う)
fn layout_changed_id() -> egui::Id {
    egui::Id::new("help_layout_changed")
}

/// 選んだ一致の位置 (最後に描いたもの。テストで画面内に来ているかを見る)
#[cfg(test)]
fn selected_rect_id() -> egui::Id {
    egui::Id::new("help_selected_rect")
}

/// 見本のプレビューの (内容の高さ, 表示の高さ) の記録 (テストで見る)
#[cfg(test)]
fn sample_stats_id() -> egui::Id {
    egui::Id::new("help_sample_stats")
}

/// 見本の各行の (左の欄の矩形, 右のプレビューの矩形, 行の上端, 行の下端) の記録 (テストで見る)
#[cfg(test)]
fn sample_rects_id() -> egui::Id {
    egui::Id::new("help_sample_rects")
}

/// 本文のスクロールの見える範囲 (テストで見る)
#[cfg(test)]
fn body_rect_id() -> egui::Id {
    egui::Id::new("help_body_rect")
}

/// `rect` を中央に見せたいと記録する。その場で `ui.scroll_to_rect` を呼ぶと、これを描いた後に閉じる
/// 内側のスクロール (見本のプレビュー・表の横スクロール) に要求を取られるので、`show_usage` が本文を
/// 描き終えてから頼む
fn request_scroll(ui: &egui::Ui, rect: egui::Rect) {
    ui.data_mut(|d| d.insert_temp(scroll_target_id(), rect));
}

/// 見本の 1 行 (表の 1 行: 1 つの記法の、ソースとそれを読んだ結果)
struct SampleRow {
    /// 注記 (プレビューの下に小さく出す。無ければ空)
    note: String,
    src: String,
    doc: crate::markdown::MdDoc,
}

/// 見本の行の区切りの印 (この文字だけの行。印の行は、左のソースにも出さない)
const SAMPLE_ROW_MARK: &str = "%%%";

/// 見本のソースを、表の行ごとに分ける。区切りの印 (`%%%` だけの行) が 1 つでもあれば、印だけで区切る
/// (空行を含む書き方 (脚注の参照と定義、コードブロックの中の空行など) を 1 行にまとめられる)。
/// 印が無ければ、空行で区切る。前後の空行は取り除き、中身のない行は作らない
#[cfg(test)]
fn split_sample_rows(src: &str) -> Vec<String> {
    split_sample_rows_notes(src).into_iter().map(|(r, _)| r).collect()
}

/// 行の注記の印 (行の先頭が `%% ` の行。続く文が注記。その行のプレビューの下に小さな文字で出す。
/// ソース・コピー・読み取り (parse) には含めない。行の数も変えない)
const SAMPLE_NOTE_MARK: &str = "%% ";

/// `split_sample_rows` の、注記つきの版 (行のソース, 注記。注記が無ければ空)
fn split_sample_rows_notes(src: &str) -> Vec<(String, String)> {
    let explicit = src.lines().any(|l| l.trim() == SAMPLE_ROW_MARK);
    let is_sep = |l: &str| if explicit { l.trim() == SAMPLE_ROW_MARK } else { l.trim().is_empty() };
    let mut rows = Vec::new();
    let mut cur: Vec<&str> = Vec::new();
    let flush = |cur: &mut Vec<&str>, rows: &mut Vec<(String, String)>| {
        // 注記の行は、ソースから外す
        let note: Vec<&str> = cur.iter().filter_map(|l| l.strip_prefix(SAMPLE_NOTE_MARK)).map(str::trim).collect();
        let note = note.join(" ");
        cur.retain(|l| !l.starts_with(SAMPLE_NOTE_MARK));
        // 前後の空白だけの行は、空行と同じに除く
        let from = cur.iter().position(|l| !l.trim().is_empty());
        let to = cur.iter().rposition(|l| !l.trim().is_empty());
        if let (Some(from), Some(to)) = (from, to) {
            rows.push((cur[from..=to].join("\n"), note));
        }
        cur.clear();
    };
    for l in src.lines() {
        if is_sep(l) {
            flush(&mut cur, &mut rows);
        } else {
            cur.push(l);
        }
    }
    flush(&mut cur, &mut rows);
    rows
}

/// 見本を行ごとに読んだ結果 (本文は変わらないので、ソースごとに最初の 1 回だけ読む)
fn sample_rows(src: &str) -> Arc<Vec<SampleRow>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Arc<Vec<SampleRow>>>>> = OnceLock::new();
    let mut m = CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    m.entry(src.to_owned())
        .or_insert_with(|| {
            Arc::new(
                split_sample_rows_notes(src)
                    .into_iter()
                    .map(|(r, note)| SampleRow { doc: crate::markdown::parse(&r), src: r, note })
                    .collect(),
            )
        })
        .clone()
}

/// 一致への移動の出し直しの上限 (フレーム数)
const REARM_MAX_FRAMES: u32 = 600;

/// 見本を左右に並べる最小の幅 (これより狭いときは、各行の中で上下に並べる)
const SAMPLE_SIDE_BY_SIDE_MIN: f32 = 560.0;
/// 見本のプレビュー (1 行分) の高さの上限 (これを超える行は、プレビューの中でスクロールする)
const SAMPLE_PREVIEW_MAX_H: f32 = 560.0;
/// 見本の表の、セルの上下の余白 (プレビューの余白に合わせて、左右の 1 行目の高さをそろえる)
const SAMPLE_CELL_PAD: f32 = 12.0;

/// 書き方の見本。表の形で、1 つの記法ごとに 1 行、左にソース (等幅。選んでコピーできる読み取り専用の欄)、
/// 右にそのプレビュー (アプリ本体の Markdown のプレビューと同じ描画。読み取り専用で、リンクなどを押しても
/// 何も起きない) を並べる。行の高さは左右の高い方。幅が狭いときは、各行の中で上下に並べる
fn render_sample(ui: &mut egui::Ui, src: &str, bi: usize) {
    // 行と行の間・欄と欄の間に隙間を作らない (罫線で区切る)
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
        render_sample_table(ui, src, bi);
    });
}

fn render_sample_table(ui: &mut egui::Ui, src: &str, bi: usize) {
    let rows = sample_rows(src);
    let size = egui::TextStyle::Body.resolve(ui.style()).size;
    let avail = ui.available_width();
    let side = avail >= SAMPLE_SIDE_BY_SIDE_MIN;
    let wl = if side { (avail / 2.0).floor() } else { avail };
    let wr = if side { avail - wl } else { avail };
    let stroke = ui.visuals().widgets.noninteractive.bg_stroke;
    let weak = ui.visuals().weak_text_color();
    ui.label(egui::RichText::new("ソースは選んでコピーできます。").small().color(weak));
    ui.add_space(2.0);
    let table_top = ui.cursor().top();
    let x0 = ui.cursor().left();
    let paint_h = |ui: &egui::Ui, y: f32| ui.painter().hline(x0..=x0 + avail, y, stroke);
    paint_h(ui, table_top);
    // 見出しの行 (横並びのときだけ。上下に並べるときは、行ごとに「書き方」「見え方」を出さない)
    if side {
        ui.horizontal_top(|ui| {
            for (w, t) in [(wl, "書き方 (ソース)"), (wr, "見え方 (プレビュー)")] {
                ui.allocate_ui_with_layout(egui::vec2(w, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                    ui.set_width(w);
                    ui.add_space(3.0);
                    ui.label(egui::RichText::new(t).small().color(weak));
                    ui.add_space(3.0);
                });
            }
        });
        paint_h(ui, ui.cursor().top());
    }
    for (k, row) in rows.iter().enumerate() {
        let id = ui.id().with(("help_sample", bi, k));
        let top = ui.cursor().top();
        let (lrect, rrect);
        if side {
            let r = ui.horizontal_top(|ui| {
                let l = sample_source(ui, &row.src, wl, id);
                let r = sample_right(ui, row, wr, id, size);
                (l, r)
            });
            (lrect, rrect) = r.inner;
        } else {
            lrect = sample_source(ui, &row.src, wl, id);
            rrect = sample_right(ui, row, wr, id, size);
        }
        let bottom = ui.cursor().top();
        #[cfg(test)]
        ui.data_mut(|d| {
            d.get_temp_mut_or_insert_with::<HashMap<egui::Id, (egui::Rect, egui::Rect, f32, f32)>>(sample_rects_id(), Default::default)
                .insert(id, (lrect, rrect, top, bottom));
        });
        let _ = (lrect, rrect);
        paint_h(ui, bottom);
        if side {
            ui.painter().vline(x0 + wl, top..=bottom, stroke);
        }
    }
    // 表の左右の罫線
    let table_bottom = ui.cursor().top();
    ui.painter().vline(x0, table_top..=table_bottom, stroke);
    ui.painter().vline(x0 + avail, table_top..=table_bottom, stroke);
    ui.add_space(10.0);
}

/// 見本の行のソース (幅 `w`。中身に合わせた高さで、欄の中ではスクロールしない)。欄の矩形を返す
fn sample_source(ui: &mut egui::Ui, src: &str, w: f32, id: egui::Id) -> egui::Rect {
    ui.allocate_ui_with_layout(egui::vec2(w, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
        // `&str` を渡すと、編集できない (選択とコピーだけできる) 欄になる
        let mut text: &str = src;
        let _ = ui.add(
            egui::TextEdit::multiline(&mut text)
                .id(id.with("src"))
                .font(egui::TextStyle::Monospace)
                .frame(false)
                .margin(egui::Margin { left: 8.0, right: 8.0, top: SAMPLE_CELL_PAD, bottom: SAMPLE_CELL_PAD })
                .desired_width(w)
                .desired_rows(1),
        );
    })
    .response
    .rect
}

/// 見本の行の右の欄: プレビューと、その下の注記 (あれば。小さな灰色の文字)。欄の矩形を返す
fn sample_right(ui: &mut egui::Ui, row: &SampleRow, w: f32, id: egui::Id, size: f32) -> egui::Rect {
    ui.allocate_ui_with_layout(egui::vec2(w, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
        sample_preview(ui, &row.doc, w, id, size);
        if !row.note.is_empty() {
            let weak = ui.visuals().weak_text_color();
            egui::Frame::none().inner_margin(egui::Margin { left: 12.0, right: 12.0, top: 0.0, bottom: 6.0 }).show(ui, |ui| {
                ui.add(egui::Label::new(egui::RichText::new(&row.note).small().color(weak)).wrap());
            });
        }
    })
    .response
    .rect
}

/// 見本の行のプレビュー (幅 `w`)。`show_edit` は自分で縦スクロールを持つので、前に描いたときの
/// 内容の高さを覚えておき、その高さの枠に入れる (ページのスクロールと二重にならない)。枠の矩形を返す
fn sample_preview(ui: &mut egui::Ui, doc: &crate::markdown::MdDoc, w: f32, id: egui::Id, size: f32) -> egui::Rect {
    use crate::markdown::view::{show_edit, EditIn, ViewOpts};
    let hid = id.with("h");
    let known: Option<f32> = ui.data(|d| d.get_temp(hid));
    let h = known.unwrap_or(60.0).clamp(40.0, SAMPLE_PREVIEW_MAX_H);
    ui.allocate_ui_with_layout(egui::vec2(w, h), egui::Layout::top_down(egui::Align::Min), |ui| {
        let opts = ViewOpts { font_size: size, base_dir: None, scroll_to: None, set_scroll_y: None, find: None };
        // 編集なし (`EditIn::default()` は読み取り専用)。リンクなどの出力は使わない
        let out = show_edit(ui, doc, &opts, &EditIn::default(), id.with("view"));
        #[cfg(test)]
        ui.data_mut(|d| {
            d.get_temp_mut_or_insert_with::<HashMap<egui::Id, (f32, f32)>>(sample_stats_id(), Default::default)
                .insert(id, (out.content_h, out.view_h));
        });
        let want = out.content_h.clamp(40.0, SAMPLE_PREVIEW_MAX_H);
        // 足りずにスクロールの帯が出ているときは広げ、余るときは縮める
        // (帯の分だけ折り返しが増えた高さで縮めると、行き来してしまうので、帯の出ていないときだけ縮める)
        let overflow = out.content_h > out.view_h + 0.5;
        let new = if overflow { want.max(h) } else { want };
        if known.is_none_or(|k| (new - k).abs() > 0.5) {
            ui.data_mut(|d| {
                d.insert_temp(hid, new);
                d.insert_temp(layout_changed_id(), true);
            });
            ui.ctx().request_repaint();
        }
    })
    .response
    .rect
}

/// 強調を付けた文字列を描く。検索の一覧から選んだ一致がこの文字列にあり、スクロールの要求
/// (`scroll`) がそのブロックなら、一致した文字の位置が中央に来るようスクロールして、要求を消す
#[allow(clippy::too_many_arguments)]
fn add_hl_label(
    ui: &mut egui::Ui,
    base: egui::text::LayoutJob,
    spans: &[Span],
    prefix: &str,
    hl: &Highlight<'_>,
    block: usize,
    unit: usize,
    scroll: &mut Option<usize>,
) {
    let mut job = hl.apply(base, spans, prefix, block, unit);
    // 表示と位置の計算で同じ組版 (Galley) を使う (Label と同じく、使える幅で折り返す)
    job.wrap.max_width = ui.available_width();
    let galley = ui.fonts(|f| f.layout_job(job));
    let resp = ui.add(egui::Label::new(galley.clone()).wrap());
    if let Some((b, u, start)) = hl.selected {
        if b == block && u == unit {
            let idx = start + prefix.chars().count();
            // 折り返しの直後から始まる一致が、前の行の末尾になるのを避ける
            let r = galley.pos_from_ccursor(egui::text::CCursor { index: idx, prefer_next_row: true });
            let rect = r.translate(resp.rect.min.to_vec2());
            #[cfg(test)]
            ui.data_mut(|d| d.insert_temp(selected_rect_id(), rect));
            if *scroll == Some(block) {
                request_scroll(ui, rect);
                ui.ctx().request_repaint();
                *scroll = None;
            }
        }
    }
}

/// 埋め込みの画像 (名前から中身)
fn embedded_image(path: &str) -> Option<&'static [u8]> {
    HELP_IMAGES.iter().find(|(n, _)| *n == path).map(|(_, b)| *b)
}

/// 画像のテクスチャ (名前ごとに 1 回だけ作って持つ。キャッシュは egui の Context ごと)。無い・読めないときは None
fn image_texture(ctx: &egui::Context, path: &str) -> Option<egui::TextureHandle> {
    type Cache = Arc<Mutex<HashMap<String, Option<egui::TextureHandle>>>>;
    let cache: Cache = ctx.data_mut(|d| d.get_temp_mut_or_insert_with(egui::Id::new("help_image_cache"), Cache::default).clone());
    let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
    cache
        .entry(path.to_owned())
        .or_insert_with(|| {
            let bytes = embedded_image(path)?;
            let icon = eframe::icon_data::from_png_bytes(bytes).ok()?;
            let image = egui::ColorImage::from_rgba_unmultiplied(
                [icon.width as usize, icon.height as usize],
                &icon.rgba,
            );
            Some(ctx.load_texture(format!("help:{path}"), image, egui::TextureOptions::LINEAR))
        })
        .clone()
}

/// 画像を描く。本文の幅に合わせて縮小する (拡大はしない。元の大きさは実ピクセルを DPI で割った大きさ)
fn render_image(
    ui: &mut egui::Ui,
    path: &str,
    alt: &str,
    body: f32,
    hl: &Highlight<'_>,
    block: usize,
    scroll: &mut Option<usize>,
) {
    ui.add_space(4.0);
    match image_texture(ui.ctx(), path) {
        Some(tex) => {
            let native = tex.size_vec2() / ui.ctx().pixels_per_point();
            let scale = (ui.available_width() / native.x.max(1.0)).min(1.0);
            let size = native * scale;
            let resp = ui.add(egui::Image::new((tex.id(), size)));
            ui.painter().rect_stroke(
                resp.rect,
                0.0,
                egui::Stroke::new(1.0, ui.visuals().widgets.noninteractive.bg_stroke.color),
            );
            if !alt.is_empty() {
                let mut j = egui::text::LayoutJob::default();
                j.append(
                    alt,
                    0.0,
                    egui::TextFormat::simple(egui::FontId::proportional(body * 0.85), ui.visuals().weak_text_color()),
                );
                add_hl_label(ui, j, &[plain(alt)], "", hl, block, 0, scroll);
            }
        }
        None => {
            ui.label(egui::RichText::new(format!("（画像がありません: {path}）")).size(body * 0.85).weak());
        }
    }
    ui.add_space(6.0);
}

/// 行内の区間から文字列の組み立てを作る関数 (区間, 先頭の印, 大きさ, 見出しか)
type JobFn = dyn Fn(&[Span], &str, f32, bool) -> egui::text::LayoutJob;

/// 表を描く。列の幅は、文字の自然な幅を基に、窓の幅に収まるよう決める
/// (収まる列はそのまま、広すぎる列は残りの幅を分け合って折り返す)
#[allow(clippy::too_many_arguments)]
fn render_table(
    ui: &mut egui::Ui,
    job: &JobFn,
    hl: &Highlight<'_>,
    block: usize,
    header: &[Vec<Span>],
    rows: &[Vec<Vec<Span>>],
    no: usize,
    size: f32,
    scroll: &mut Option<usize>,
) {
    let n = header.len();
    if n == 0 {
        return;
    }
    let gap = ui.spacing().item_spacing.x.max(8.0);
    // 折り返さないときの幅 (列ごとの最大)
    let mut natural = vec![0.0f32; n];
    for (r, cells) in std::iter::once(header).chain(rows.iter().map(|r| r.as_slice())).enumerate() {
        for (c, spans) in cells.iter().enumerate() {
            let mut j = job(spans, "", size, r == 0);
            j.wrap.max_width = f32::INFINITY;
            let w = ui.fonts(|f| f.layout_job(j)).size().x;
            natural[c] = natural[c].max(w);
        }
    }
    // 実際に使える幅をそのまま渡す (`fit_columns` が最小の幅も含めて、この幅に収める)
    let avail = (ui.available_width() - gap * (n as f32 - 1.0) - 4.0).max(0.0);
    let widths = fit_columns(&natural, avail);
    egui::Grid::new(("help_table", no))
        .striped(true)
        // 列の幅は `fit_columns` で決める (Grid の既定の最小幅 40 で広げない)
        .min_col_width(0.0)
        .spacing([gap, 4.0])
        .show(ui, |ui| {
            for (r, cells) in std::iter::once(header).chain(rows.iter().map(|r| r.as_slice())).enumerate() {
                for (c, spans) in cells.iter().enumerate() {
                    ui.vertical(|ui| {
                        ui.set_width(widths[c]);
                        add_hl_label(ui, job(spans, "", size, r == 0), spans, "", hl, block, r * n + c, scroll);
                    });
                }
                ui.end_row();
            }
        });
}

/// 列の自然な幅 `natural` を、合計 `avail` に収まるように割り振る。
/// 収まるなら自然な幅のまま。足りなければ、均等割りの幅以下の列はそのまま、
/// 残りの列は余った幅を自然な幅の比で分ける
fn fit_columns(natural: &[f32], avail: f32) -> Vec<f32> {
    let total: f32 = natural.iter().sum();
    if total <= avail {
        return natural.to_vec();
    }
    let mut fixed = vec![false; natural.len()];
    let mut left = avail;
    // 均等割りに収まる列を固定して、残りを分け直す (固定が増えなくなるまで)
    loop {
        let free: Vec<usize> = (0..natural.len()).filter(|&i| !fixed[i]).collect();
        if free.is_empty() {
            break;
        }
        let share = left / free.len() as f32;
        let mut changed = false;
        for &i in &free {
            if natural[i] <= share {
                fixed[i] = true;
                left -= natural[i];
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    // 残りの列には、まず最小の幅を確保し、余りを自然な幅の比で分ける (合計は `left` に収まる)
    const MIN_COL: f32 = 24.0;
    let free: Vec<usize> = (0..natural.len()).filter(|&i| !fixed[i]).collect();
    let free_total: f32 = free.iter().map(|&i| natural[i]).sum();
    let min_each = MIN_COL.min(left.max(0.0) / free.len().max(1) as f32);
    let rest = (left - min_each * free.len() as f32).max(0.0);
    natural
        .iter()
        .enumerate()
        .map(|(i, &w)| {
            if fixed[i] || free_total <= 0.0 {
                w
            } else {
                min_each + rest * w / free_total
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 検索
// ---------------------------------------------------------------------------

/// 検索の結果の上限
pub const MAX_HITS: usize = 200;

/// 照合用に 1 文字を正規化する (文字の数は変えない): 全角の ASCII (U+FF01〜FF5E) は半角へ、
/// 全角の空白は半角の空白へ、英字は小文字へ
fn norm_char(c: char) -> char {
    let c = match c {
        '\u{3000}' => ' ',
        '\u{FF01}'..='\u{FF5E}' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
        _ => c,
    };
    let mut lower = c.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(l), None) => l,
        _ => c, // 小文字にすると文字の数が変わる字は、そのままにする
    }
}

/// 照合用の文字列 (元の文字列と同じ文字数。`char` の位置がそのまま対応する)
fn normalize(s: &str) -> Vec<char> {
    s.chars().map(norm_char).collect()
}

/// `hay` の中の `needle` の位置 (重ならないもの。`char` の [始まり, 終わり))
fn find_all(hay: &[char], needle: &[char]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    if needle.is_empty() || hay.len() < needle.len() {
        return out;
    }
    let mut i = 0;
    while i + needle.len() <= hay.len() {
        if &hay[i..i + needle.len()] == needle {
            out.push((i, i + needle.len()));
            i += needle.len();
        } else {
            i += 1;
        }
    }
    out
}

/// 区間の文字をつなげた、画面に見える文字列
fn spans_text(spans: &[Span]) -> String {
    spans.iter().map(|s| s.text.as_str()).collect()
}

/// ブロックの中の、検索の対象になる文字列 (表は見出しのセル、本文のセルの順。画像は説明)
fn block_units(b: &Block) -> Vec<String> {
    match b {
        Block::Heading(_, s) | Block::Bullet(_, s) | Block::Numbered(_, _, s) | Block::Para(s) => vec![spans_text(s)],
        Block::Table { header, rows } => header
            .iter()
            .chain(rows.iter().flatten())
            .map(|c| spans_text(c))
            .collect(),
        Block::Image { alt, .. } => vec![alt.clone()],
        // 見本のソースは、検索の対象にしない (一致の場所へ強調を付けられないため)
        Block::Sample(_) => Vec::new(),
    }
}

/// 検索の対象の 1 つ分の文字列 (ページ・ブロック・ブロックの中の番号つき)
#[derive(Debug)]
struct SearchUnit {
    page: usize,
    block: usize,
    unit: usize,
    /// 元の文字
    text: Vec<char>,
    /// 照合用 (`text` と同じ文字数)
    norm: Vec<char>,
}

fn build_index(pages: &[&[Block]]) -> Vec<SearchUnit> {
    let mut out = Vec::new();
    for (page, blocks) in pages.iter().enumerate() {
        // タブのページの `##` 見出し (タブの名前) は本文に描かないので、検索の対象にしない
        let tab_heads: Vec<usize> = page_tabs(page).map(|t| t.tabs.iter().map(|(_, r)| r.start).collect()).unwrap_or_default();
        for (block, b) in blocks.iter().enumerate() {
            if tab_heads.contains(&block) {
                continue;
            }
            for (unit, t) in block_units(b).into_iter().enumerate() {
                if t.is_empty() {
                    continue;
                }
                out.push(SearchUnit { page, block, unit, text: t.chars().collect(), norm: normalize(&t) });
            }
        }
    }
    out
}

/// 使い方の全ページの検索の索引 (本文は変わらないので、最初の 1 回だけ作る)
fn search_index() -> &'static [SearchUnit] {
    static INDEX: OnceLock<Vec<SearchUnit>> = OnceLock::new();
    INDEX.get_or_init(|| {
        let pages: Vec<&[Block]> = (0..PAGES.len()).map(parsed_page).collect();
        build_index(&pages)
    })
}

/// 見つかった 1 か所
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub page: usize,
    pub block: usize,
    pub unit: usize,
    /// 元の文字での範囲 ([start, end)。`char` の位置)
    pub start: usize,
    pub end: usize,
    /// 一覧に出す、一致の前の文・一致した文字・後の文
    pub pre: String,
    pub mid: String,
    pub post: String,
}

/// 一致の前後に出す文字数
const CTX_BEFORE: usize = 12;
const CTX_AFTER: usize = 30;

/// 索引から `query` を探す。最大 `limit` 件。(結果, `limit` を超えて打ち切ったか)
fn search_in(index: &[SearchUnit], query: &str, limit: usize) -> (Vec<Hit>, bool) {
    let q = normalize(query.trim());
    let mut hits = Vec::new();
    if q.is_empty() {
        return (hits, false);
    }
    for u in index {
        for (start, end) in find_all(&u.norm, &q) {
            if hits.len() >= limit {
                return (hits, true);
            }
            let from = start.saturating_sub(CTX_BEFORE);
            let to = (end + CTX_AFTER).min(u.text.len());
            let pre: String = u.text[from..start].iter().collect();
            let post: String = u.text[end..to].iter().collect();
            hits.push(Hit {
                page: u.page,
                block: u.block,
                unit: u.unit,
                start,
                end,
                pre: if from > 0 { format!("…{pre}") } else { pre },
                mid: u.text[start..end].iter().collect(),
                post: if to < u.text.len() { format!("{post}…") } else { post },
            });
        }
    }
    (hits, false)
}

/// 本文の強調 (一致した文字の背景)。`query` が空なら何もしない
struct Highlight<'a> {
    query: &'a [char],
    /// 選んでいる一致 (ブロック, ブロックの中の番号, 始まり)
    selected: Option<(usize, usize, usize)>,
}

impl<'a> Highlight<'a> {
    fn new(query: &'a [char], selected: Option<(usize, usize, usize)>) -> Self {
        Self { query, selected }
    }

    /// 文字列の組み立て `job` の、一致した文字に背景を付ける。`spans` はその文字の元の区間、
    /// `prefix` は `job` の先頭に足してある印 (一致の位置に数えない)
    fn apply(
        &self,
        job: egui::text::LayoutJob,
        spans: &[Span],
        prefix: &str,
        block: usize,
        unit: usize,
    ) -> egui::text::LayoutJob {
        if self.query.is_empty() {
            return job;
        }
        let norm = normalize(&spans_text(spans));
        let found = find_all(&norm, self.query);
        if found.is_empty() {
            return job;
        }
        let off = prefix.chars().count();
        let ranges: Vec<(usize, usize, bool)> = found
            .into_iter()
            .map(|(s, e)| (s + off, e + off, self.selected == Some((block, unit, s))))
            .collect();
        highlight_job(job, &ranges, HIGHLIGHT_BG, HIGHLIGHT_BG_SEL)
    }
}

/// 強調の背景色 (通常)。透けない黄・橙にし、強調した所の文字は黒 (`HIGHLIGHT_TEXT`) で描く。
/// ダークテーマの明るい文字の上に半透明の色を重ねると読みにくいので、どちらのテーマでも同じ色にする
const HIGHLIGHT_BG: egui::Color32 = egui::Color32::from_rgb(0xFF, 0xE1, 0x4D);
/// 選んでいる一致の背景色
const HIGHLIGHT_BG_SEL: egui::Color32 = egui::Color32::from_rgb(0xFF, 0x96, 0x32);

/// 強調した所の文字の色
const HIGHLIGHT_TEXT: egui::Color32 = egui::Color32::BLACK;

/// `job` の `char` の範囲 (始まり, 終わり, 選んでいるか) に背景を付けた、新しい組み立てを返す
fn highlight_job(
    job: egui::text::LayoutJob,
    ranges: &[(usize, usize, bool)],
    bg: egui::Color32,
    bg_sel: egui::Color32,
) -> egui::text::LayoutJob {
    let mut offs: Vec<usize> = job.text.char_indices().map(|(b, _)| b).collect();
    let n = offs.len();
    offs.push(job.text.len());
    // (バイトの始まり, 終わり, 選んでいるか)
    let br: Vec<(usize, usize, bool)> = ranges
        .iter()
        .filter(|(s, e, _)| s < e && *s < n)
        .map(|&(s, e, sel)| (offs[s], offs[e.min(n)], sel))
        .collect();
    let mut out = job.clone();
    out.sections.clear();
    for sec in &job.sections {
        let (start, end) = (sec.byte_range.start, sec.byte_range.end);
        let mut cur = start;
        while cur < end {
            let next = br
                .iter()
                .flat_map(|&(s, e, _)| [s, e])
                .filter(|&b| b > cur && b < end)
                .min()
                .unwrap_or(end);
            let mut format = sec.format.clone();
            if let Some(&(_, _, sel)) = br.iter().find(|&&(s, e, _)| s <= cur && next <= e) {
                format.background = if sel { bg_sel } else { bg };
                format.color = HIGHLIGHT_TEXT;
            }
            out.sections.push(egui::text::LayoutSection {
                leading_space: if cur == start { sec.leading_space } else { 0.0 },
                byte_range: cur..next,
                format,
            });
            cur = next;
        }
        if start == end {
            out.sections.push(sec.clone());
        }
    }
    out
}

// ---------------------------------------------------------------------------
// ページの中のタブ
// ---------------------------------------------------------------------------

/// タブで切り替えて見せるページの題。`##` の見出しごとに 1 つのタブにする
/// (最初の `##` より前の見出しと説明は、どのタブでも上に出す)
const TABBED_PAGE_TITLE: &str = "Markdown の書き方";

/// タブに分けたページ (ブロックの番号は、ページ全体の中のもの)
#[derive(Debug, PartialEq, Eq)]
struct PageTabs {
    /// 最初の `##` より前のブロック
    head: std::ops::Range<usize>,
    /// タブ (名前, ブロックの範囲。範囲の最初は `##` の見出し自身)
    tabs: Vec<(String, std::ops::Range<usize>)>,
}

/// ブロックの並びを、レベル 2 の見出しごとのタブに分ける
fn split_tabs(blocks: &[Block]) -> PageTabs {
    let starts: Vec<usize> = blocks
        .iter()
        .enumerate()
        .filter(|(_, b)| matches!(b, Block::Heading(2, _)))
        .map(|(i, _)| i)
        .collect();
    let head = 0..starts.first().copied().unwrap_or(blocks.len());
    let tabs = starts
        .iter()
        .enumerate()
        .map(|(k, &s)| {
            let end = starts.get(k + 1).copied().unwrap_or(blocks.len());
            let name = match &blocks[s] {
                Block::Heading(_, spans) => spans_text(spans),
                _ => String::new(),
            };
            (name, s..end)
        })
        .collect();
    PageTabs { head, tabs }
}

/// `page` (`PAGES` の添字) がタブのページなら、そのタブ
fn page_tabs(page: usize) -> Option<&'static PageTabs> {
    static TABS: OnceLock<Option<(usize, PageTabs)>> = OnceLock::new();
    let (p, t) = TABS
        .get_or_init(|| {
            let i = PAGES.iter().position(|(n, _)| *n == TABBED_PAGE_TITLE)?;
            Some((i, split_tabs(parsed_page(i))))
        })
        .as_ref()?;
    (*p == page && !t.tabs.is_empty()).then_some(t)
}

/// タブのページで、ブロックの入っているタブの番号 (タブのページでない・どのタブにも入らないなら `None`)
fn tab_of_block(page: usize, block: usize) -> Option<usize> {
    page_tabs(page)?.tabs.iter().position(|(_, r)| r.contains(&block))
}

// ---------------------------------------------------------------------------
// 窓
// ---------------------------------------------------------------------------

/// 開いているページ
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelpPage {
    Usage,
    Licenses,
    About,
}

/// ライセンスのページで見せている文書
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LicenseTab {
    #[default]
    Own,
    ThirdParty,
}

/// ヘルプのウィンドウの状態 (アプリに 1 つ。選んでいたページは、閉じても残す)
#[derive(Debug)]
pub struct HelpState {
    /// ウィンドウを開いているか
    pub open: bool,
    /// 選んでいるページ
    pub page: HelpPage,
    /// 使い方で選んでいるページの番号 (`PAGES` の添字)
    pub usage_sel: usize,
    /// ライセンスで見せている文書
    pub license_tab: LicenseTab,
    /// タブのページ (Markdown の書き方) で見せているタブの番号。ウィンドウを開き直すと最初に戻る
    pub syntax_tab: usize,
    /// 前に出す (最小化を戻してフォーカスする) 要求。ホストが宣言のときに消費する
    pub focus_request: bool,
    /// ウィンドウが使えないほど小さくなっているのに気づいた時刻 (`restore_size`)
    small_since: Option<f64>,
    /// 大きさを戻そうとした回数 (戻らないときに繰り返さない)
    small_tries: u8,
    /// 最小の大きさを設定したときの、OS の拡大率
    min_scale: Option<f32>,
    /// 検索の欄の文字
    pub search: String,
    /// 検索の結果を出した時の `search` (違っていたら検索し直す)
    search_done: String,
    /// 検索の結果 (`search_done` の分)
    hits: Vec<Hit>,
    /// 結果が上限で打ち切られているか
    hits_truncated: bool,
    /// 結果の照合用の文字列 (本文の強調に使う。結果が無い・欄が空なら空)
    query_norm: Vec<char>,
    /// 一覧から選んだ一致 (`hits` の添字)
    sel_hit: Option<usize>,
    /// 次の描画でスクロールするブロック (`usage_sel` のページの中)
    scroll_to: Option<usize>,
    /// 検索の欄へフォーカスを移す要求 (Ctrl+F)
    focus_search: bool,
    /// 検索の欄で IME の変換中か (変換中の Esc は変換の取り消しなので、検索の解除に使わない)
    ime_composing: bool,
    /// 検索の欄の、変換の入力の整理
    field_ime: crate::FieldIme,
    /// 一覧のスクロール位置を先頭へ戻す要求 (検索の語が変わった直後の 1 回だけ)
    reset_hits_scroll: bool,
    /// 一致への移動を出し直した回数 (新しく移動を頼むたびに 0 に戻す。上限を超えたら出し直さない)
    rearm_frames: u32,
    /// 一覧の各行の高さ (前に描いたときのもの。0 は未測定。画面外の行は描かずに、この高さだけ空ける)
    hit_heights: Vec<f32>,
    /// `hit_heights` を測ったときの (幅, 文字の大きさ)
    hit_metrics: (f32, f32),
}

impl Default for HelpState {
    fn default() -> Self {
        Self {
            open: false,
            page: HelpPage::Usage,
            usage_sel: 0,
            license_tab: LicenseTab::Own,
            syntax_tab: 0,
            focus_request: false,
            small_since: None,
            small_tries: 0,
            min_scale: None,
            search: String::new(),
            search_done: String::new(),
            hits: Vec::new(),
            hits_truncated: false,
            query_norm: Vec::new(),
            sel_hit: None,
            scroll_to: None,
            focus_search: false,
            ime_composing: false,
            field_ime: Default::default(),
            reset_hits_scroll: false,
            rearm_frames: 0,
            hit_heights: Vec::new(),
            hit_metrics: (0.0, 0.0),
        }
    }
}

impl HelpState {
    /// このフレームの出来事で IME の状態を更新し、Esc で検索を解除してよいかを返す。
    /// 検索中で、フレームの始まりも終わりも変換中でなく、このフレームに IME の出来事が無いときだけ true
    /// (変換を取り消す Esc と同じフレームに空の Preedit・Disabled・Commit が届いても、検索を消さない)
    fn esc_allowed(&mut self, events: &[egui::Event]) -> bool {
        let before = self.ime_composing;
        let had_ime = events.iter().any(|e| matches!(e, egui::Event::Ime(_)));
        for e in events {
            if let egui::Event::Ime(ime) = e {
                self.ime_composing = match ime {
                    egui::ImeEvent::Preedit(t) => !t.is_empty(),
                    egui::ImeEvent::Enabled => self.ime_composing,
                    egui::ImeEvent::Commit(_) | egui::ImeEvent::Disabled => false,
                };
            }
        }
        !before && !had_ime && self.can_clear_on_esc()
    }

    /// 検索を解除する (欄・結果・選択・強調・スクロールの要求を消す)
    fn clear_search(&mut self) {
        self.search.clear();
        self.search_done.clear();
        self.hits.clear();
        self.hits_truncated = false;
        self.query_norm.clear();
        self.sel_hit = None;
        self.scroll_to = None;
        self.reset_hits_scroll = false;
        self.hit_heights.clear();
        self.ime_composing = false;
    }

    /// Esc で検索を解除してよいか (検索中で、IME の変換中でないとき)
    fn can_clear_on_esc(&self) -> bool {
        !self.search.is_empty() && !self.ime_composing
    }

    /// ページを開く。開いていなければ開き、開いていればページを切り替えて前に出す
    pub fn open_page(&mut self, page: HelpPage) {
        if page == HelpPage::Licenses && self.page != HelpPage::Licenses {
            self.license_tab = LicenseTab::Own;
        }
        // 外からライセンス・バージョン情報を開くときは、左欄が前の検索結果のままにならないよう検索を解除する
        // (F1 の使い方は、開き直しても検索を残す)
        if page != HelpPage::Usage {
            self.clear_search();
        }
        self.page = page;
        if !self.open {
            self.syntax_tab = 0;
            // 開き直したとき、選んでいる一致があれば、そのタブへ戻して、一致へ移る要求も出し直す
            // (検索語・選んだ一致・ページは残るので、表示を合わせる)
            if let Some(h) = self.sel_hit.and_then(|i| self.hits.get(i)).filter(|h| page == HelpPage::Usage && h.page == self.usage_sel) {
                let block = h.block;
                if let Some(t) = tab_of_block(self.usage_sel, block) {
                    self.syntax_tab = t;
                }
                self.scroll_to = Some(block);
                self.rearm_frames = 0;
            }
        }
        self.focus_request = self.open;
        self.open = true;
    }
}

/// ヘルプのウィンドウの viewport。エディタのウィンドウ (`window_viewport_id`) とは別の値
pub fn viewport_id() -> egui::ViewportId {
    egui::ViewportId::from_hash_of("rs_editor_help_window")
}

/// 文字列の行 (改行コードは CRLF / LF のどちらでもよい)
fn lines_of(cell: &'static OnceLock<Vec<&'static str>>, text: &'static str) -> &'static [&'static str] {
    cell.get_or_init(|| text.lines().collect())
}

/// 等幅で見せる行の最大の幅 (半角の幅を 1 として、全角は 2)
fn max_cols(lines: &[&str]) -> usize {
    lines
        .iter()
        .map(|l| l.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum::<usize>())
        .max()
        .unwrap_or(0)
}

/// LICENSE の Copyright 行
fn copyright_line() -> &'static str {
    LICENSE_TEXT
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("Copyright"))
        .unwrap_or("")
}

/// ヘルプのウィンドウの 1 フレーム (deferred viewport の描画)。`Core` は触らない。
/// 閉じるボタンでは、ヘルプだけを閉じる (宣言をやめるのはホスト)
pub fn frame(ctx: &egui::Context, state: &std::sync::Mutex<HelpState>) {
    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
    restore_size(ctx, &mut st);
    let closing = ctx.input(|i| i.viewport().close_requested());
    if closing {
        st.open = false;
        // ホストを起こして、宣言をやめさせる
        ctx.request_repaint_of(egui::ViewportId::ROOT);
    }
    // Esc: 検索中なら、欄のフォーカスに関係なく検索を解除して目次へ戻る (IME の変換中は除く)
    if ctx.input(|i| st.esc_allowed(&i.events)) && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        st.search.clear();
    }
    // Ctrl+F: 検索の欄へ (このヘルプの窓の入力だけを見る。エディタの窓の Ctrl+F とは別の viewport)
    if ctx.input_mut(|i| i.consume_key(egui::Modifiers::CTRL, egui::Key::F)) {
        st.focus_search = true;
    }
    egui::SidePanel::left("help_toc_panel")
        .resizable(false)
        .exact_width(180.0)
        .show(ctx, |ui| show_side(ui, &mut st));
    egui::CentralPanel::default().show(ctx, |ui| match st.page {
        HelpPage::Usage => show_usage(ui, &mut st),
        HelpPage::Licenses => show_licenses(ui, ctx, &mut st),
        HelpPage::About => show_about(ui, &mut st),
    });
    if closing {
        // 閉じるフレームもふつうに描く (空のフレームでちらつかないように)。変換中の印は、このフレームの
        // IME のイベントを処理し終えた後で消す。変換中のまま閉じても、開き直したときに残らないように
        st.ime_composing = false;
        st.field_ime = Default::default();
    }
}

/// ヘルプのウィンドウの入力を、描く前に整える (`Core` は触らない)
pub fn raw_input_hook(ctx: &egui::Context, state: &std::sync::Mutex<HelpState>, raw_input: &mut egui::RawInput) {
    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
    st.field_ime.hook(ctx, viewport_id(), raw_input);
}

/// ヘルプのウィンドウの既定の大きさと最小の大きさ (内側。点)
pub const WINDOW_SIZE: [f32; 2] = [820.0, 560.0];
pub const MIN_WINDOW_SIZE: [f32; 2] = [480.0, 320.0];

/// ディスプレイの抜き差しなどで使えないほど小さくなったら (最小の大きさの半分未満)、既定の大きさへ戻す
fn restore_size(ctx: &egui::Context, st: &mut HelpState) {
    // 表示の拡大 (Ctrl+=) に左右されないよう、拡大する前の点で比べる
    let zoom = ctx.zoom_factor();
    let (size, resting, now, scale) = ctx.input(|i| {
        let v = i.viewport();
        let fixed = [v.minimized, v.maximized, v.fullscreen].contains(&Some(true));
        (v.inner_rect.map(|r| r.size() * zoom), fixed, i.time, v.native_pixels_per_point)
    });
    let min = egui::Vec2::from(MIN_WINDOW_SIZE);
    if resting || size.is_none() {
        st.small_since = None;
        return;
    }
    if scale.is_some() && st.min_scale != scale {
        // 最小の大きさは物理ピクセルで渡されるので、拡大率が変わったら設定し直す
        st.min_scale = scale;
        st.small_since = None;
        st.small_tries = 0;
        ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(min / zoom));
    }
    if !size.is_some_and(|s| s.x < min.x / 2.0 || s.y < min.y / 2.0) {
        st.small_since = None;
        st.small_tries = 0;
        return;
    }
    if st.small_tries >= 3 {
        return;
    }
    const WAIT: f64 = 0.4;
    let since = *st.small_since.get_or_insert(now);
    if now - since >= WAIT {
        st.small_since = None;
        st.small_tries += 1;
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::Vec2::from(WINDOW_SIZE) / zoom));
    } else {
        ctx.request_repaint_after(std::time::Duration::from_secs_f64(WAIT));
    }
}

/// 検索の欄の文字が変わっていたら、検索し直す
fn refresh_search(st: &mut HelpState) {
    if st.search == st.search_done {
        return;
    }
    st.search_done = st.search.clone();
    let (hits, truncated) = search_in(search_index(), &st.search, MAX_HITS);
    st.hits = hits;
    st.hits_truncated = truncated;
    // 結果が無いときは強調する語も持たない (本文を毎フレーム探さない)
    st.query_norm = if st.hits.is_empty() { Vec::new() } else { normalize(st.search.trim()) };
    st.hit_heights = vec![0.0; st.hits.len()];
    st.sel_hit = None;
    st.scroll_to = None;
    st.reset_hits_scroll = true;
}

/// 左の欄: 検索の欄と、目次 (欄が空のとき) または見つかった所の一覧
fn show_side(ui: &mut egui::Ui, st: &mut HelpState) {
    let edit = crate::ime::undo_whole(ui, |ui| {
        ui.add(
            egui::TextEdit::singleline(&mut st.search)
                .id(egui::Id::new("help_search"))
                .hint_text("ヘルプを検索")
                .desired_width(f32::INFINITY),
        )
    });
    if st.focus_search {
        st.focus_search = false;
        edit.request_focus();
    }
    refresh_search(st);
    ui.add_space(2.0);
    if st.search.trim().is_empty() {
        show_toc(ui, st);
    } else {
        show_hits(ui, st);
    }
}

/// 見つかった所の一覧。行を押すと、そのページの該当ブロックを開く
fn show_hits(ui: &mut egui::Ui, st: &mut HelpState) {
    if st.hits.is_empty() {
        ui.label("見つかりません");
        return;
    }
    if st.hits_truncated {
        ui.label(format!("{MAX_HITS} 件まで表示しています"));
    } else {
        ui.label(format!("{} 件", st.hits.len()));
    }
    let hl_bg = HIGHLIGHT_BG;
    let size = egui::TextStyle::Body.resolve(ui.style()).size;
    let normal = ui.visuals().text_color();
    let weak = ui.visuals().weak_text_color();
    let sel_fill = ui.visuals().selection.bg_fill.gamma_multiply(0.5);
    let mut clicked = None;
    // 幅や文字の大きさが変わると行の高さも変わるので、測り直す
    let metrics = (ui.available_width(), size);
    if st.hit_metrics != metrics || st.hit_heights.len() != st.hits.len() {
        st.hit_metrics = metrics;
        st.hit_heights = vec![0.0; st.hits.len()];
    }
    let mut area = egui::ScrollArea::vertical().id_salt("help_hits").auto_shrink([false, false]);
    // 検索の語が変わった直後の 1 回だけ、前の検索の位置を引き継がず先頭から見せる
    if std::mem::take(&mut st.reset_hits_scroll) {
        area = area.vertical_scroll_offset(0.0);
    }
    area.show(ui, |ui| {
        for (i, h) in st.hits.iter().enumerate() {
            // 画面の外の行は、測ってある高さだけ空けて描かない
            let known = st.hit_heights[i];
            if known > 0.0 {
                let rect = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(metrics.0, known));
                if !ui.is_rect_visible(rect) {
                    ui.allocate_space(egui::vec2(metrics.0, known + 2.0));
                    continue;
                }
            }
            let mut job = egui::text::LayoutJob::default();
            let f = |c| egui::TextFormat::simple(egui::FontId::proportional(size), c);
            job.append(&h.pre, 0.0, f(normal));
            job.append(
                &h.mid,
                0.0,
                egui::TextFormat { background: hl_bg, ..f(HIGHLIGHT_TEXT) },
            );
            job.append(&h.post, 0.0, f(normal));
            let fill = if st.sel_hit == Some(i) { sel_fill } else { egui::Color32::TRANSPARENT };
            let r = egui::Frame::none().fill(fill).inner_margin(egui::Margin::symmetric(2.0, 2.0)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.add(egui::Label::new(egui::RichText::new(PAGES[h.page].0).size(size * 0.8).color(weak)).selectable(false));
                ui.add(egui::Label::new(job).wrap().selectable(false));
            });
            st.hit_heights[i] = r.response.rect.height();
            let resp = ui.interact(r.response.rect, ui.id().with(("help_hit", i)), egui::Sense::click());
            if resp.hovered() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if resp.clicked() {
                clicked = Some(i);
            }
            ui.add_space(2.0);
        }
    });
    if let Some(i) = clicked {
        let h = &st.hits[i];
        let (page, block) = (h.page, h.block);
        st.page = HelpPage::Usage;
        st.usage_sel = page;
        // 一致がタブの中にあるときは、そのタブへ切り替える
        if let Some(t) = tab_of_block(page, block) {
            st.syntax_tab = t;
        }
        st.sel_hit = Some(i);
        st.scroll_to = Some(block);
        st.rearm_frames = 0;
    }
}

fn show_toc(ui: &mut egui::Ui, st: &mut HelpState) {
    st.usage_sel = st.usage_sel.min(PAGES.len() - 1);
    // 窓が低くても下の項目を選べるよう、目次もスクロールできるようにする
    egui::ScrollArea::vertical().id_salt("help_toc").auto_shrink([false, false]).show(ui, |ui| {
        ui.vertical(|ui| {
            for (i, (name, _)) in PAGES.iter().enumerate() {
                if ui.selectable_label(st.page == HelpPage::Usage && st.usage_sel == i, *name).clicked() {
                    st.page = HelpPage::Usage;
                    st.usage_sel = i;
                }
            }
            ui.separator();
            if ui.selectable_label(st.page == HelpPage::Licenses, "ライセンス").clicked() {
                st.page = HelpPage::Licenses;
            }
            if ui.selectable_label(st.page == HelpPage::About, "バージョン情報").clicked() {
                st.page = HelpPage::About;
            }
        });
    });
}

/// 使い方のページを読んだ結果 (本文は埋め込みで変わらないので、最初の 1 回だけ読む)
fn parsed_page(i: usize) -> &'static [Block] {
    static PARSED: OnceLock<Vec<Vec<Block>>> = OnceLock::new();
    &PARSED.get_or_init(|| PAGES.iter().map(|(_, body)| parse(body)).collect())[i]
}

fn show_usage(ui: &mut egui::Ui, st: &mut HelpState) {
    let sel = st.usage_sel.min(PAGES.len() - 1);
    let selected = st
        .sel_hit
        .and_then(|i| st.hits.get(i))
        .filter(|h| h.page == sel)
        .map(|h| (h.block, h.unit, h.start));
    let requested = st.scroll_to.take();
    let mut scroll_to = requested;
    let hl = Highlight::new(&st.query_norm, selected);
    let tabs = page_tabs(sel);
    // タブ (ライセンスのページと同じ並べ方。本文のスクロールの外に置いて、動かさない)
    let mut tab = 0;
    if let Some(t) = tabs {
        st.syntax_tab = st.syntax_tab.min(t.tabs.len() - 1);
        ui.horizontal_wrapped(|ui| {
            for (i, (name, _)) in t.tabs.iter().enumerate() {
                ui.selectable_value(&mut st.syntax_tab, i, name);
            }
        });
        ui.separator();
        tab = st.syntax_tab;
    }
    ui.data_mut(|d| {
        d.remove::<egui::Rect>(scroll_target_id());
        d.remove::<bool>(layout_changed_id());
    });
    // 利用者が本文を動かした (ホイール・ドラッグ・スクロールバー・タッチ) フレームでは、一致への移動を
    // やめて、これからの再移動も取り消す (動かした直後に検索の位置へ引き戻さない)
    let mut user_moved = false;
    let _shown = egui::ScrollArea::vertical()
        .id_salt(("help_body", sel, tab))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            user_moved = ui.input(|i| {
                i.pointer.hover_pos().is_some_and(|p| ui.clip_rect().contains(p))
                    && (i.raw_scroll_delta != egui::Vec2::ZERO || i.smooth_scroll_delta != egui::Vec2::ZERO || i.pointer.any_down())
            });
            // 表の状態 (列の幅など) がページ・タブの間で混ざらないよう、ページ・タブごとに id を分ける
            ui.push_id(("help_page", sel, tab), |ui| {
                ui.vertical(|ui| match tabs {
                    Some(t) => {
                        render_range(ui, parsed_page(sel), t.head.clone(), &hl, &mut scroll_to);
                        // タブの名前が見出しの代わり (見出し自身は描かない)
                        let r = t.tabs[tab].1.clone();
                        render_range(ui, parsed_page(sel), r.start + 1..r.end, &hl, &mut scroll_to);
                    }
                    None => render(ui, parsed_page(sel), &hl, &mut scroll_to),
                });
            });
            // 一致への移動は、本文を描き終えた後 (内側のスクロール・表の横スクロールがすべて閉じた後) に、
            // この外側のスクロールへ頼む。egui 自身の移動なので、慣性の速度は止まり、利用者がホイール・
            // ドラッグ・スクロールバーを操作すれば、その時点で移動の続きは取り消される
            if let Some(r) = ui.data(|d| d.get_temp::<egui::Rect>(scroll_target_id())).filter(|_| !user_moved) {
                ui.scroll_to_rect_animation(r, Some(egui::Align::Center), egui::style::ScrollAnimation::none());
                ui.ctx().request_repaint();
            }
        });
    #[cfg(test)]
    ui.data_mut(|d| d.insert_temp(body_rect_id(), _shown.inner_rect));
    // 見本のプレビューの高さが変わったフレーム、または数式の組版の待ちが残っているフレーム (結果が届くと高さが
    // 変わる) は、見本より下の位置が古いので、次のフレームでもう一度動かす。利用者が動かしたら、やめる
    // 数式の待ちを見るのは、移動先より上に見本がある (見本を描くので、待ちの回収も行われる) ときだけ。
    // 見本の無いページでは、本体の待ちが残っていても出し直さない。出し直しは回数にも上限を付ける
    let sample_above = requested.is_some_and(|b| {
        tabs.is_some_and(|t| {
            let from = t.tabs[tab].1.start;
            parsed_page(sel)[from..b.max(from)].iter().any(|x| matches!(x, Block::Sample(_)))
        })
    });
    let unsettled = ui.data(|d| d.get_temp::<bool>(layout_changed_id())).unwrap_or(false)
        || (sample_above && crate::markdown::view::math_pending(ui.ctx()) > 0);
    if requested.is_some() && unsettled && !user_moved && st.rearm_frames < REARM_MAX_FRAMES {
        st.rearm_frames += 1;
        st.scroll_to = requested;
    }
}

fn show_licenses(ui: &mut egui::Ui, ctx: &egui::Context, st: &mut HelpState) {
    static OWN: OnceLock<Vec<&'static str>> = OnceLock::new();
    static THIRD: OnceLock<Vec<&'static str>> = OnceLock::new();
    static OWN_COLS: OnceLock<usize> = OnceLock::new();
    static THIRD_COLS: OnceLock<usize> = OnceLock::new();
    ui.horizontal(|ui| {
        ui.selectable_value(&mut st.license_tab, LicenseTab::Own, "RsEditor");
        ui.selectable_value(&mut st.license_tab, LicenseTab::ThirdParty, "サードパーティ");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("すべてコピー").clicked() {
                let text = match st.license_tab {
                    LicenseTab::Own => LICENSE_TEXT,
                    LicenseTab::ThirdParty => THIRD_PARTY_TEXT,
                };
                ctx.copy_text(text.to_owned());
            }
        });
    });
    ui.separator();
    let (lines, cols) = match st.license_tab {
        LicenseTab::Own => {
            let l = lines_of(&OWN, LICENSE_TEXT);
            (l, *OWN_COLS.get_or_init(|| max_cols(l)))
        }
        LicenseTab::ThirdParty => {
            let l = lines_of(&THIRD, THIRD_PARTY_TEXT);
            (l, *THIRD_COLS.get_or_init(|| max_cols(l)))
        }
    };
    let font = egui::TextStyle::Monospace.resolve(ui.style());
    // `show_rows` は行の高さに行間 (item_spacing.y) を自分で足すので、ここでは足さない
    let row_h = ui.fonts(|f| f.row_height(&font));
    // 横スクロールの幅が、見えている行によって変わらないよう、最も長い行の幅を確保する
    let col_w = ui.fonts(|f| f.glyph_width(&font, 'M')).max(1.0);
    let min_w = cols as f32 * col_w;
    egui::ScrollArea::both()
        .id_salt(("license_body", st.license_tab as u8))
        .auto_shrink([false, false])
        .show_rows(ui, row_h, lines.len(), |ui, range| {
            ui.set_min_width(min_w);
            for line in &lines[range] {
                ui.add(egui::Label::new(egui::RichText::new(*line).font(font.clone())).extend());
            }
        });
}

fn show_about(ui: &mut egui::Ui, st: &mut HelpState) {
    ui.vertical_centered(|ui| {
        ui.add_space(6.0);
        ui.label(egui::RichText::new("RsEditor").size(24.0).strong());
        ui.label(format!("バージョン {}", env!("CARGO_PKG_VERSION")));
        ui.add_space(6.0);
        let c = copyright_line();
        if !c.is_empty() {
            ui.label(c);
        }
        ui.label("MIT License");
        ui.add_space(8.0);
        if ui.button("ライセンスを表示").clicked() {
            st.license_tab = LicenseTab::Own;
            st.page = HelpPage::Licenses;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(spans: &[Span]) -> String {
        spans.iter().map(|s| s.text.as_str()).collect()
    }

    #[test]
    fn image_lines() {
        let b = parse("前\n![設定の画面](images/a.png)\n後\n![](images/b.png)\n文 ![x](images/c.png) 途中");
        assert_eq!(b.len(), 5);
        assert!(matches!(&b[0], Block::Para(s) if text(s) == "前"));
        assert_eq!(b[1], Block::Image { path: "images/a.png".into(), alt: "設定の画面".into() });
        assert!(matches!(&b[2], Block::Para(s) if text(s) == "後"));
        // 空の説明は空のまま。行の途中の画像は段落の文字のまま
        let b2 = parse("![](images/b.png)\n\n文 ![x](images/c.png) 途中");
        assert_eq!(b2[0], Block::Image { path: "images/b.png".into(), alt: String::new() });
        assert!(matches!(&b2[1], Block::Para(s) if text(s).contains("![x]")));
        assert!(matches!(&parse("![x]()")[0], Block::Para(_)));
    }

    fn images_in(blocks: &[Block], out: &mut Vec<String>) {
        for b in blocks {
            if let Block::Image { path, .. } = b {
                out.push(path.clone());
            }
        }
    }

    #[test]
    fn referenced_images_are_embedded() {
        for (name, body) in PAGES {
            let mut used = Vec::new();
            images_in(&parse(body), &mut used);
            for p in used {
                assert!(embedded_image(&p).is_some(), "ページ「{name}」が参照する画像 {p} が help/images に無い");
            }
        }
    }

    #[test]
    fn embedded_images_decode_and_are_small() {
        for (name, bytes) in HELP_IMAGES {
            // デコードする前に、ファイルの大きさと PNG の先頭 (IHDR) の縦横を確かめる
            assert!(bytes.len() <= 400 * 1024, "{name} が大きすぎる ({} バイト)", bytes.len());
            let (w, h) = png_size(bytes).unwrap_or_else(|| panic!("{name} は PNG ではない"));
            assert!(w <= 2048 && h <= 2048, "{name} の縦横が大きすぎる ({w}x{h})");
            assert!(w * h <= 2_000_000, "{name} の画素数が多すぎる ({w}x{h})");
            let icon = eframe::icon_data::from_png_bytes(bytes)
                .unwrap_or_else(|e| panic!("{name} をデコードできない: {e}"));
            assert_eq!((icon.width as u64, icon.height as u64), (w, h), "{name} の縦横が先頭の情報と違う");
        }
    }

    /// PNG の先頭 (シグネチャと IHDR) から縦横を読む。PNG でなければ None
    fn png_size(b: &[u8]) -> Option<(u64, u64)> {
        const SIG: &[u8] = b"\x89PNG\r\n\x1a\n";
        if b.len() < 24 || &b[..8] != SIG || &b[12..16] != b"IHDR" {
            return None;
        }
        let w = u32::from_be_bytes(b[16..20].try_into().ok()?) as u64;
        let h = u32::from_be_bytes(b[20..24].try_into().ok()?) as u64;
        Some((w, h))
    }

    #[test]
    fn embedded_images_are_referenced() {
        let mut used = Vec::new();
        for (_, body) in PAGES {
            images_in(&parse(body), &mut used);
        }
        for (name, _) in HELP_IMAGES {
            assert!(used.iter().any(|u| u == name), "画像 {name} をどのページも参照していない");
        }
    }

    #[test]
    fn headings() {
        let b = parse("# 大\n## 中\n### 小\n#### 四つは段落\n#なし");
        assert_eq!(b.len(), 4);
        assert!(matches!(&b[0], Block::Heading(1, s) if text(s) == "大"));
        assert!(matches!(&b[1], Block::Heading(2, s) if text(s) == "中"));
        assert!(matches!(&b[2], Block::Heading(3, s) if text(s) == "小"));
        // 4 つ以上の # と、# の後に空白が無い行は見出しではない (連続する行なので 1 つの段落)
        assert!(matches!(&b[3], Block::Para(s) if text(s) == "#### 四つは段落#なし"));
    }

    #[test]
    fn bullet_depth() {
        let b = parse("- a\n  - b\n    * c\n* d");
        let got: Vec<(usize, String)> = b
            .iter()
            .map(|x| match x {
                Block::Bullet(d, s) => (*d, text(s)),
                _ => panic!("箇条書きではない: {x:?}"),
            })
            .collect();
        assert_eq!(
            got,
            vec![(0, "a".into()), (1, "b".into()), (2, "c".into()), (0, "d".into())]
        );
    }

    #[test]
    fn numbered() {
        let b = parse("1. 一\n2. 二\n  10. 入れ子");
        assert!(matches!(&b[0], Block::Numbered(0, 1, s) if text(s) == "一"));
        assert!(matches!(&b[1], Block::Numbered(0, 2, s) if text(s) == "二"));
        assert!(matches!(&b[2], Block::Numbered(1, 10, s) if text(s) == "入れ子"));
        // 「1.」の後に空白が無ければ番号付きではない
        assert!(matches!(&parse("1.5 倍")[0], Block::Para(_)));
    }

    #[test]
    fn paragraphs() {
        let b = parse("あいう\nえお\n\nabc\ndef\n\n\nlast");
        assert_eq!(b.len(), 3);
        // 日本語の行は詰めてつなぎ、英数字どうしは空白 1 つを入れる
        assert!(matches!(&b[0], Block::Para(s) if text(s) == "あいうえお"));
        assert!(matches!(&b[1], Block::Para(s) if text(s) == "abc def"));
        assert!(matches!(&b[2], Block::Para(s) if text(s) == "last"));
    }

    #[test]
    fn paragraph_is_split_by_other_blocks() {
        let b = parse("前\n# 見出し\n後\n- 項目\n続き");
        assert_eq!(b.len(), 5);
        assert!(matches!(&b[0], Block::Para(_)));
        assert!(matches!(&b[1], Block::Heading(1, _)));
        assert!(matches!(&b[2], Block::Para(_)));
        assert!(matches!(&b[3], Block::Bullet(0, _)));
        assert!(matches!(&b[4], Block::Para(s) if text(s) == "続き"));
    }

    #[test]
    fn inline_bold_and_code() {
        let s = parse_inline("a **太** b `c` d");
        assert_eq!(
            s,
            vec![
                plain("a "),
                Span { text: "太".into(), bold: true, code: false },
                plain(" b "),
                Span { text: "c".into(), bold: false, code: true },
                plain(" d"),
            ]
        );
    }

    #[test]
    fn inline_unclosed_marks_stay_literal() {
        assert_eq!(parse_inline("a **b"), vec![plain("a **b")]);
        assert_eq!(parse_inline("a `b"), vec![plain("a `b")]);
        assert_eq!(parse_inline("****"), vec![plain("****")]);
        assert_eq!(parse_inline("``"), vec![plain("``")]);
        // 閉じていない太字の後に、閉じたコードがあっても、コードは効く
        let s = parse_inline("**a `b` c");
        assert_eq!(s.len(), 3);
        assert!(s[1].code && s[1].text == "b");
        assert_eq!(text(&s), "**a b c");
    }

    #[test]
    fn empty_marks_do_not_pair_with_later_ones() {
        let s = parse_inline("**** と **重要**");
        assert_eq!(s, vec![plain("**** と "), Span { text: "重要".into(), bold: true, code: false }]);
        let s = parse_inline("`` と `code`");
        assert_eq!(s, vec![plain("`` と "), Span { text: "code".into(), bold: false, code: true }]);
    }

    #[test]
    fn depth_counts_only_halfwidth_spaces() {
        // 全角の空白・タブは深さに数えない
        assert!(matches!(&parse("\u{3000}- a")[0], Block::Bullet(0, _)));
        assert!(matches!(&parse("\u{3000}\u{3000}- a")[0], Block::Bullet(0, _)));
        assert!(matches!(&parse("\t- a")[0], Block::Bullet(0, _)));
        assert!(matches!(&parse("    - a")[0], Block::Bullet(2, _)));
    }

    #[test]
    fn crlf_is_accepted() {
        let b = parse("# 見出し\r\n\r\n- 項目\r\n");
        assert_eq!(b.len(), 2);
        assert!(matches!(&b[1], Block::Bullet(0, s) if text(s) == "項目"));
    }

    #[test]
    fn pages_are_wellformed() {
        assert!(!PAGES.is_empty());
        for (name, body) in PAGES {
            assert!(!name.is_empty());
            assert!(body.starts_with("# "), "{name}: 本文が「# 」で始まっていません");
            assert!(matches!(parse(body)[0], Block::Heading(1, _)), "{name}");
        }
    }

    #[test]
    fn sample_fence_keeps_source_as_written() {
        let b = parse("前\n\n````markdown\n# 見出し\n\n```rust\nfn a() {}\n```\n行末の空白  \n````\n\n後");
        assert_eq!(b.len(), 3, "{b:?}");
        assert!(matches!(&b[0], Block::Para(s) if text(s) == "前"));
        assert_eq!(b[1], Block::Sample("# 見出し\n\n```rust\nfn a() {}\n```\n行末の空白  ".into()));
        assert!(matches!(&b[2], Block::Para(s) if text(s) == "後"));
        // 閉じが無ければ最後まで見本
        assert!(matches!(&parse("````\nあ\nい")[0], Block::Sample(s) if s == "あ\nい"));
        // 見本は検索の対象にしない
        assert!(block_units(&b[1]).is_empty());
    }

    fn syntax_page() -> usize {
        PAGES.iter().position(|(n, _)| *n == TABBED_PAGE_TITLE).unwrap()
    }

    #[test]
    fn syntax_page_is_split_into_six_tabs() {
        let p = syntax_page();
        let t = page_tabs(p).expect("タブのページ");
        let names: Vec<&str> = t.tabs.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["書式", "見出し・リスト", "コード・表", "数式", "化学式", "その他"]);
        let blocks = parsed_page(p);
        // タブの範囲は、見出しより前の部分とあわせて、すべてのブロックをちょうど 1 回ずつ覆う
        assert_eq!(t.head.start, 0);
        let mut next = t.head.end;
        for (_, r) in &t.tabs {
            assert_eq!(r.start, next);
            assert!(matches!(blocks[r.start], Block::Heading(2, _)));
            next = r.end;
        }
        assert_eq!(next, blocks.len());
        // ほかのページはタブにならない
        assert!((0..PAGES.len()).filter(|&i| i != p).all(|i| page_tabs(i).is_none()));
        // どのタブにも、見出しのすぐ後に見本がある
        for (name, r) in &t.tabs {
            assert!(matches!(blocks[r.start + 1], Block::Sample(_)) || name == "その他" && matches!(blocks[r.start + 2], Block::Sample(_)), "{name}");
        }
    }

    #[test]
    fn search_hits_know_their_tab() {
        let p = syntax_page();
        let t = page_tabs(p).unwrap();
        let (hits, _) = search_in(search_index(), "行列", MAX_HITS);
        let h = hits.iter().find(|h| h.page == p).expect("数式の表に行列がある");
        assert_eq!(t.tabs[tab_of_block(p, h.block).unwrap()].0, "数式");
        let (hits, _) = search_in(search_index(), "脚注の参照", MAX_HITS);
        let h = hits.iter().find(|h| h.page == p).unwrap();
        assert_eq!(t.tabs[tab_of_block(p, h.block).unwrap()].0, "その他");
        // このページの一致は、必ずどれかのタブか、タブの前の説明に入る
        let (hits, _) = search_in(search_index(), "を", MAX_HITS);
        for h in hits.iter().filter(|h| h.page == p) {
            assert!(tab_of_block(p, h.block).is_some() || t.head.contains(&h.block));
        }
        // 見本のソースだけにある文字は、検索に出ない
        let (hits, _) = search_in(search_index(), "println", MAX_HITS);
        assert!(hits.iter().all(|h| h.page != p));
    }

    /// 見本の Markdown を読んで、数式・化学式が組めること
    #[test]
    fn samples_parse_and_math_lays_out() {
        use crate::markdown::{BlockKind, Inline};
        fn inl(v: &[Inline], out: &mut Vec<(String, bool)>) {
            for i in v {
                if let Inline::Math { tex, display, .. } = i {
                    out.push((tex.clone(), *display));
                }
            }
        }
        fn walk(bs: &[crate::markdown::Block], out: &mut Vec<(String, bool)>) {
            for b in bs {
                match &b.kind {
                    BlockKind::Math { tex } => out.push((tex.clone(), true)),
                    BlockKind::Paragraph { inlines } | BlockKind::Heading { inlines, .. } => inl(inlines, out),
                    BlockKind::Quote { blocks } | BlockKind::Footnote { blocks, .. } => walk(blocks, out),
                    BlockKind::List { items, .. } => items.iter().for_each(|it| walk(&it.blocks, out)),
                    _ => {}
                }
            }
        }
        let p = syntax_page();
        let t = page_tabs(p).unwrap();
        let mut maths = std::collections::HashMap::new();
        let mut samples = 0;
        for (name, r) in &t.tabs {
            for b in &parsed_page(p)[r.clone()] {
                if let Block::Sample(src) = b {
                    samples += 1;
                    let rows = sample_rows(src);
                    assert!(!rows.is_empty(), "{name}");
                    let mut m = Vec::new();
                    for row in rows.iter() {
                        assert!(!row.doc.blocks.is_empty(), "{name}: {}", row.src);
                        walk(&row.doc.blocks, &mut m);
                    }
                    maths.insert(name.clone(), m);
                }
            }
        }
        assert_eq!(samples, 6);
        assert!(maths["数式"].len() >= 7, "{:?}", maths["数式"]);
        assert!(maths["化学式"].len() >= 6, "{:?}", maths["化学式"]);
        for (name, ms) in &maths {
            for (tex, display) in ms {
                let mode = if *display { crate::math::MathMode::Display } else { crate::math::MathMode::Inline };
                crate::math::layout_math(tex, mode, egui::Color32::WHITE).unwrap_or_else(|e| panic!("{name}: {tex}: {e}"));
            }
        }
    }

    /// タブのページを、どのタブも (見本のプレビューを含めて) 描ける。プレビューの高さが測れて、落ち着く
    #[test]
    fn syntax_tabs_render_with_previews() {
        let p = syntax_page();
        let t = page_tabs(p).unwrap();
        for dark in [true, false] {
            for (name, r) in &t.tabs {
                let ctx = egui::Context::default();
                ctx.set_fonts(crate::build_font_definitions());
                ctx.set_visuals(if dark { egui::Visuals::dark() } else { egui::Visuals::light() });
                let blocks = parsed_page(p);
                let hl = Highlight::new(&[], None);
                let mut heights = Vec::new();
                crate::math::settled_frames(8, || {
                    let _ = ctx.run(egui::RawInput::default(), |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            egui::ScrollArea::vertical().show(ui, |ui| {
                                let mut sc = None;
                                render_range(ui, blocks, r.start + 1..r.end, &hl, &mut sc);
                                heights.push(ui.min_rect().height());
                            });
                        });
                    });
                    ((), crate::markdown::view::math_pending(&ctx) == 0)
                });
                let last = *heights.last().unwrap();
                assert!(last > 100.0, "{name}: {last}");
                // 最後の 2 回で高さが変わらない (行き来しない)
                assert!((last - heights[heights.len() - 2]).abs() < 1.0, "{name}: {heights:?}");
            }
        }
    }

    /// タブの名前になる `##` の見出しは、描かないので検索に出ない
    #[test]
    fn tab_headings_are_not_searchable() {
        let p = syntax_page();
        let t = page_tabs(p).unwrap();
        let heads: Vec<usize> = t.tabs.iter().map(|(_, r)| r.start).collect();
        let (hits, _) = search_in(search_index(), "その他", MAX_HITS);
        assert!(hits.iter().all(|h| h.page != p || !heads.contains(&h.block)));
    }

    /// 検索で選んだ一致 (見本より下の表の中) へ、初めて開くタブでも移れる。
    /// プレビューの高さが測り直されて下の位置が動いても、数フレーム後には一致が見える範囲にある
    #[test]
    fn selected_hit_below_a_sample_ends_up_visible() {
        let p = syntax_page();
        for (word, tab_name) in [("同位体", "化学式"), ("行列", "数式"), ("言語名", "コード・表"), ("記号をそのまま", "書式"), ("入れ子", "見出し・リスト")] {
            let mut st = HelpState { search: word.into(), usage_sel: p, ..Default::default() };
            refresh_search(&mut st);
            let i = st.hits.iter().position(|h| h.page == p).expect(word);
            let block = st.hits[i].block;
            st.syntax_tab = tab_of_block(p, block).unwrap();
            assert_eq!(page_tabs(p).unwrap().tabs[st.syntax_tab].0, tab_name);
            st.sel_hit = Some(i);
            st.scroll_to = Some(block);
            let ctx = egui::Context::default();
            ctx.set_fonts(crate::build_font_definitions());
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 420.0));
            // 数式の組版 (別のスレッド) が終わり、移動の要求が出し直されなくなるまで描く
            crate::math::settled_frames(5, || {
                let raw = egui::RawInput { screen_rect: Some(screen), ..Default::default() };
                let _ = ctx.run(raw, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| show_usage(ui, &mut st));
                });
                ((), st.scroll_to.is_none() && crate::markdown::view::math_pending(&ctx) == 0)
            });
            let r: egui::Rect = ctx.data(|d| d.get_temp(selected_rect_id())).expect(word);
            // 画面全体ではなく、本文のスクロールの見える範囲 (タブの帯の裏に隠れていないこと) で見る
            let body: egui::Rect = ctx.data(|d| d.get_temp(body_rect_id())).expect(word);
            assert!(body.top() > 0.0, "タブの帯が本文の上にある: {body:?}");
            assert!(r.top() >= body.top() && r.bottom() <= body.bottom(), "{word}: {r:?} / {body:?}");
            assert_eq!(st.scroll_to, None, "{word}");
        }
    }

    /// 閉じて開き直したとき、選んでいた一致のタブへ戻り、その一致への移動の要求も出し直す
    #[test]
    fn reopen_restores_tab_of_selected_hit() {
        let p = syntax_page();
        let mut st = HelpState { search: "同位体".into(), usage_sel: p, ..Default::default() };
        refresh_search(&mut st);
        let i = st.hits.iter().position(|h| h.page == p).unwrap();
        let block = st.hits[i].block;
        st.open_page(HelpPage::Usage);
        st.syntax_tab = tab_of_block(p, block).unwrap();
        assert_ne!(st.syntax_tab, 0);
        st.sel_hit = Some(i);
        st.scroll_to = None;
        st.open = false; // 閉じた
        st.open_page(HelpPage::Usage);
        assert_eq!(st.syntax_tab, tab_of_block(p, block).unwrap());
        assert_eq!(st.scroll_to, Some(block));
        // 選んだ一致が無ければ、最初のタブ
        st.sel_hit = None;
        st.scroll_to = None;
        st.open = false;
        st.open_page(HelpPage::Usage);
        assert_eq!((st.syntax_tab, st.scroll_to), (0, None));
    }

    /// 幅を変えても (上下・左右の並びの境目を含めて)、見本のプレビューの高さが落ち着き、
    /// 内容が表示の高さに収まる (上限未満なら、プレビューの中でスクロールしない)
    #[test]
    fn sample_preview_heights_settle_at_any_width() {
        let p = syntax_page();
        let t = page_tabs(p).unwrap();
        for w in [400.0, 559.0, 560.0, 561.0, 800.0] {
            for (name, r) in &t.tabs {
                let ctx = egui::Context::default();
                ctx.set_fonts(crate::build_font_definitions());
                let blocks = parsed_page(p);
                let hl = Highlight::new(&[], None);
                let mut prev = Vec::new();
                // 別スレッドの仕事がなく、5 回続けて同じ高さになるまで描く。
                let same = |a: &Vec<(f32, f32)>, b: &Vec<(f32, f32)>| a.len() == b.len() && a.iter().zip(b).all(|(x, y)| (x.0 - y.0).abs() < 0.5 && (x.1 - y.1).abs() < 0.5);
                let (last, prev) = crate::math::settled_frames(5, || {
                    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 700.0));
                    let raw = egui::RawInput { screen_rect: Some(screen), ..Default::default() };
                    // 記録は毎フレーム消してから描く (見本が描かれなくなっても、前の記録で通らないように)
                    ctx.data_mut(|d| d.remove::<HashMap<egui::Id, (f32, f32)>>(sample_stats_id()));
                    let _ = ctx.run(raw, |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            egui::ScrollArea::vertical().show(ui, |ui| {
                                // 使える幅を、ちょうど w にする
                                ui.allocate_ui_with_layout(egui::vec2(w, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                                    let mut sc = None;
                                    render_range(ui, blocks, r.start + 1..r.end, &hl, &mut sc);
                                });
                            });
                        });
                    });
                    let m: HashMap<egui::Id, (f32, f32)> = ctx.data(|d| d.get_temp(sample_stats_id())).unwrap_or_default();
                    let mut v: Vec<_> = m.into_iter().collect();
                    v.sort_by_key(|(k, _)| format!("{k:?}"));
                    let current: Vec<_> = v.into_iter().map(|(_, x)| x).collect();
                    let ready = crate::markdown::view::math_pending(&ctx) == 0 && same(&current, &prev);
                    let previous = std::mem::replace(&mut prev, current.clone());
                    ((current, previous), ready)
                });
                assert!(!last.is_empty(), "{name} @{w}: 見本が描かれていない");
                assert_eq!(last.len(), prev.len());
                for (a, b) in last.iter().zip(&prev) {
                    assert!((a.0 - b.0).abs() < 0.5 && (a.1 - b.1).abs() < 0.5, "{name} @{w}: 行き来している {prev:?} -> {last:?}");
                    if a.0 < SAMPLE_PREVIEW_MAX_H {
                        assert!(a.0 <= a.1 + 0.5, "{name} @{w}: 内容 {} が表示 {} に収まらない", a.0, a.1);
                    }
                }
            }
        }
    }

    #[test]
    fn sample_rows_split_by_blank_lines_or_marks() {
        // 印が無ければ空行で区切る (前後の空行・続く空行は行を作らない)
        assert_eq!(split_sample_rows("\n\na\nb\n\n\nc\n"), ["a\nb", "c"]);
        // 印があれば、印だけで区切る (空行は行の中に残る。印の行は出ない)
        assert_eq!(split_sample_rows("a\n\nb\n%%%\nc\n %%% \n\n"), ["a\n\nb", "c"]);
        // 注記の行 (`%% 文`) は、ソースにも行の数にも入らず、注記になる
        assert_eq!(split_sample_rows("a\n%% 注記\n\nb"), ["a", "b"]);
        assert_eq!(split_sample_rows_notes("a\n%% 注記 1\n%% 注記 2\n%%%\nb\n\nc"), [("a".to_string(), "注記 1 注記 2".to_string()), ("b\n\nc".to_string(), String::new())]);
        // 注記だけの行は作らない。`%%%` は注記ではなく区切り
        assert!(split_sample_rows("%% 注記だけ").is_empty());
        let r = sample_rows("[x](u)\n%% 開きません\n\n*y*");
        assert_eq!(r.len(), 2);
        assert_eq!((r[0].src.as_str(), r[0].note.as_str()), ("[x](u)", "開きません"));
        assert!(!r[0].src.contains("%%") && r[1].note.is_empty());
        // 前後の空白だけの行も、空行と同じに除く
        assert_eq!(split_sample_rows("  \n\t\na\n \n%%%\n \nb\n  \n%%%"), ["a", "b"]);
        // 印の行しかなくても、中身のない行は作らない
        assert!(split_sample_rows("%%%\n%%%").is_empty());
        // 実際の見本: どの行にも印は残らず、脚注は参照と定義が 1 行
        let p = syntax_page();
        for b in parsed_page(p) {
            if let Block::Sample(src) = b {
                for r in sample_rows(src).iter() {
                    assert!(!r.src.contains(SAMPLE_ROW_MARK) && !r.src.trim().is_empty());
                }
            }
        }
        let foot = parsed_page(p).iter().find_map(|b| match b {
            Block::Sample(s) if s.contains("[^1]:") => Some(s.clone()),
            _ => None,
        });
        let rows = sample_rows(&foot.unwrap());
        assert_eq!(rows.len(), 1);
        assert!(rows[0].src.contains("[^1]:") && rows[0].src.contains("脚注の参照[^1]"));
    }

    /// 見本の無いページの一致へ移ったときは、数式の待ちが残っていても、数フレームで出し直しが止まる
    #[test]
    fn hit_scroll_on_page_without_samples_stops_rearming() {
        let p = PAGES.iter().position(|(n, _)| *n == "JSON").unwrap();
        let mut st = HelpState { search: "ツリー".into(), usage_sel: p, ..Default::default() };
        refresh_search(&mut st);
        let i = st.hits.iter().position(|h| h.page == p).unwrap();
        st.sel_hit = Some(i);
        st.scroll_to = Some(st.hits[i].block);
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::build_font_definitions());
        // 本体のプレビューが数式の組版を頼んだまま、待ちが残っている状態にする
        // (同期で組む上限 `SYNC_MAX_SRC` (2,000 バイト) を超える式は、別のスレッドで組む)
        let doc = crate::markdown::parse(&format!("${}$", "x+".repeat(1500)));
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let opts = crate::markdown::view::ViewOpts { font_size: 14.0, base_dir: None, scroll_to: None, set_scroll_y: None, find: None };
                crate::markdown::view::show_edit(ui, &doc, &opts, &crate::markdown::view::EditIn::default(), egui::Id::new("x"));
            });
        });
        assert!(crate::markdown::view::math_pending(&ctx) > 0, "待ちが残っていない (試験の前提)");
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 420.0));
        let mut frames = 0;
        while st.scroll_to.is_some() && frames < 20 {
            let raw = egui::RawInput { screen_rect: Some(screen), ..Default::default() };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| show_usage(ui, &mut st));
            });
            frames += 1;
        }
        assert!(st.scroll_to.is_none(), "出し直しが止まらない");
    }

    /// 利用者が本文をホイールで動かしたフレームでは、見本の高さが変わっても、移動の要求を出し直さない
    /// (引き戻さない)。動かしていなければ、出し直す (出し直した回数で見る)
    #[test]
    fn user_scroll_cancels_rearming_of_hit_scroll() {
        let p = syntax_page();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 420.0));
        for wheel in [false, true] {
            let mut st = HelpState { search: "同位体".into(), usage_sel: p, ..Default::default() };
            refresh_search(&mut st);
            let i = st.hits.iter().position(|h| h.page == p).unwrap();
            let block = st.hits[i].block;
            st.syntax_tab = tab_of_block(p, block).unwrap();
            st.sel_hit = Some(i);
            st.scroll_to = Some(block);
            let ctx = egui::Context::default();
            ctx.set_fonts(crate::build_font_definitions());
            let mut events = vec![egui::Event::PointerMoved(egui::pos2(500.0, 200.0))];
            if wheel {
                events.push(egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, -40.0),
                    modifiers: egui::Modifiers::NONE,
                });
            }
            // 1 フレーム目は、見本の高さが初めて測られて変わるフレーム
            let raw = egui::RawInput { screen_rect: Some(screen), events, ..Default::default() };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| show_usage(ui, &mut st));
            });
            // 1 回の run の中で描き直しが入ると、2 回目には高さが落ち着いて、要求が済むことがある
            // (数式の組版がほかのテストで済んでいるとき)。なので、要求が残るかではなく、出し直したかを見る
            assert_eq!(st.rearm_frames > 0, !wheel, "wheel={wheel}");
            if wheel {
                assert_eq!(st.scroll_to, None);
            }
        }
    }

    /// 見本は表の形: 同じ行の左右の上端がそろい、行の高さは左右の高い方。行は上から順に隙間なく並ぶ
    #[test]
    fn sample_rows_align_left_and_right() {
        let p = syntax_page();
        let t = page_tabs(p).unwrap();
        for w in [800.0, 560.0] {
            for (name, r) in &t.tabs {
                let ctx = egui::Context::default();
                ctx.set_fonts(crate::build_font_definitions());
                let blocks = parsed_page(p);
                let hl = Highlight::new(&[], None);
                crate::math::settled_frames(6, || {
                    ctx.data_mut(|d| d.remove::<HashMap<egui::Id, (egui::Rect, egui::Rect, f32, f32)>>(sample_rects_id()));
                    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 700.0));
                    let raw = egui::RawInput { screen_rect: Some(screen), ..Default::default() };
                    let _ = ctx.run(raw, |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            egui::ScrollArea::vertical().show(ui, |ui| {
                                ui.allocate_ui_with_layout(egui::vec2(w, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                                    let mut sc = None;
                                    render_range(ui, blocks, r.start + 1..r.end, &hl, &mut sc);
                                });
                            });
                        });
                    });
                    ((), crate::markdown::view::math_pending(&ctx) == 0)
                });
                let m: HashMap<egui::Id, (egui::Rect, egui::Rect, f32, f32)> = ctx.data(|d| d.get_temp(sample_rects_id())).unwrap_or_default();
                let mut rows: Vec<_> = m.values().copied().collect();
                rows.sort_by(|a, b| a.2.total_cmp(&b.2));
                let expected: usize = blocks[r.clone()]
                    .iter()
                    .map(|b| if let Block::Sample(src) = b { sample_rows(src).len() } else { 0 })
                    .sum();
                assert!(expected > 0, "{name}");
                assert_eq!(rows.len(), expected, "{name} @{w}: 記録の行数が見本の行数と違う");
                for (l, rr, top, bottom) in &rows {
                    assert!((l.right() - rr.left()).abs() < 0.5, "{name} @{w}: 左右の列の境界が合わない {l:?} {rr:?}");
                    assert!((l.top() - top).abs() < 0.5 && (rr.top() - top).abs() < 0.5, "{name} @{w}: 上端がそろっていない {l:?} {rr:?} {top}");
                    let want = l.height().max(rr.height());
                    assert!((bottom - top - want).abs() < 0.5, "{name} @{w}: 行の高さ {} が高い方 {want} でない", bottom - top);
                }
                // 次の行は、前の行の下端から始まる (罫線 1 本の幅だけは見ない)
                for pair in rows.windows(2) {
                    assert!((pair[1].2 - pair[0].3).abs() < 0.5, "{name} @{w}: 行の間に隙間がある {pair:?}");
                }
            }
        }
    }

    /// v2 のキー操作が一覧にあり、v2 の新しいページがあって、固有の語で検索するとそのページが出る
    #[test]
    fn v2_keys_and_pages_are_in_help() {
        let keys = PAGES.iter().find(|(n, _)| *n == "キー操作の一覧").unwrap().1;
        // 節ごとに確かめる (Ctrl+K のように、節で用途が違うキーがあるので、全体では見ない)
        let section = |name: &str| -> &str {
            let head = format!("## {name}");
            let from = keys.find(&head).unwrap_or_else(|| panic!("{name} の節がありません"));
            let rest = &keys[from + head.len()..];
            &rest[..rest.find("\n## ").unwrap_or(rest.len())]
        };
        for (sec, ks) in [
            ("ファイル・タブ", &["`Ctrl+E`"][..]),
            ("編集", &["`Ctrl+K`"]),
            ("Markdown のプレビュー", &["`Ctrl+B`", "`Ctrl+K`", "`Ctrl+0`", "`Ctrl+1` から `Ctrl+6`"]),
            ("JSON のツリー", &["`F2`", "`Alt+↑`", "`Alt+↓`"]),
        ] {
            let body = section(sec);
            for k in ks {
                assert!(body.contains(k), "「{sec}」の節に {k} がありません");
            }
        }
        // 用途が違う: 編集の節の Ctrl+K はソースの行の削除、プレビューの節の Ctrl+K はリンク
        assert!(section("編集").contains("行の終わりまで消す"));
        assert!(section("Markdown のプレビュー").lines().any(|l| l.contains("`Ctrl+K`") && l.contains("リンク")));
        for (page, word) in [("Markdown", "書式の帯"), ("JSON", "ツリー"), ("Markdown の書き方", "化学式")] {
            let i = PAGES.iter().position(|(n, _)| *n == page).unwrap_or_else(|| panic!("{page} のページがありません"));
            let (hits, truncated) = search_in(search_index(), word, usize::MAX);
            assert!(!truncated);
            assert!(hits.iter().any(|h| h.page == i), "「{word}」で {page} のページが出ません");
        }
    }

    #[test]
    fn open_page_resets_syntax_tab_only_when_opening() {
        let mut st = HelpState::default();
        st.open_page(HelpPage::Usage);
        st.syntax_tab = 3;
        st.open_page(HelpPage::Usage); // 開いたまま: そのまま
        assert_eq!(st.syntax_tab, 3);
        st.open = false;
        st.open_page(HelpPage::Usage);
        assert_eq!(st.syntax_tab, 0);
    }

    /// 埋め込んだページの表は、どの行も見出しと同じ列数 (セルの中の `|` で列がずれていない)
    #[test]
    fn page_tables_have_consistent_columns() {
        for (name, body) in PAGES {
            let mut cols: Option<usize> = None;
            // 表の何行目か (0 が見出し、1 が区切りの行)
            let mut row = 0;
            let mut tables = 0;
            // 見本の囲み (バッククォート 4 つ) の中は、見本のソースなので調べない
            let mut in_sample = false;
            for (no, line) in body.lines().enumerate() {
                let t = line.trim();
                if t.starts_with(SAMPLE_FENCE) {
                    in_sample = !in_sample;
                    cols = None;
                    continue;
                }
                if in_sample {
                    continue;
                }
                let at = format!("{name} の {} 行目", no + 1);
                if t.starts_with('|') {
                    // 行末の `|` の書き忘れ
                    assert!(t.ends_with('|') && t.len() > 1, "{at}: 表の行の終わりに | がありません");
                    let n = t.matches('|').count() - 1;
                    match cols {
                        None => {
                            cols = Some(n);
                            row = 0;
                            tables += 1;
                        }
                        Some(c) => assert_eq!(c, n, "{at}: 表の列数が合いません"),
                    }
                    if row == 1 {
                        assert!(is_table_sep(t), "{at}: 見出しの次の行が区切りの行 (|---|) ではありません");
                    }
                    row += 1;
                } else {
                    // 行頭の `|` の書き忘れ (行末にだけ `|` がある行)
                    assert!(!t.ends_with('|'), "{at}: 表の行の始めに | がありません");
                    cols = None;
                }
            }
            // 書いた表が、すべて表として読まれていること
            let parsed = parse(body).iter().filter(|b| matches!(b, Block::Table { .. })).count();
            assert_eq!(parsed, tables, "{name}: 表として読まれなかった表があります");
        }
    }

    #[test]
    fn fit_columns_stays_within_width() {
        let w = fit_columns(&[101.0, 2000.0], 200.0);
        assert!(w.iter().sum::<f32>() <= 200.0 + 0.01, "{w:?}");
        assert!(w.iter().all(|&x| x >= 24.0 - 0.01), "{w:?}");
        // 収まるなら自然な幅のまま
        assert_eq!(fit_columns(&[10.0, 20.0], 100.0), vec![10.0, 20.0]);
    }

    #[test]
    fn keys_page_lists_shortcuts() {
        let body = PAGES.iter().find(|(n, _)| *n == "キー操作の一覧").unwrap().1;
        // キーの一覧は表で書く。主なキーが載っていること
        assert!(parse(body).iter().any(|b| matches!(b, Block::Table { .. })));
        for key in ["`Ctrl+N`", "`Ctrl+S`", "`Ctrl+F`", "`Ctrl+H`", "`F3`", "`F1`"] {
            assert!(body.contains(key), "キー操作の一覧に {key} がありません");
        }
    }

    #[test]
    fn table_basic() {
        let b = parse("前\n| 操作 | **キー** |\n|---|:---:|\n| 開く | `Ctrl+O` |\n| 保存 | Ctrl+S |\n後");
        assert_eq!(b.len(), 3);
        assert!(matches!(&b[0], Block::Para(s) if text(s) == "前"));
        let Block::Table { header, rows } = &b[1] else { panic!("{:?}", b[1]) };
        assert_eq!(header.len(), 2);
        assert_eq!(text(&header[1]), "キー");
        assert!(header[1][0].bold);
        assert_eq!(rows.len(), 2);
        assert!(rows[0][1][0].code && rows[0][1][0].text == "Ctrl+O");
        assert_eq!(text(&rows[1][0]), "保存");
        assert!(matches!(&b[2], Block::Para(s) if text(s) == "後"));
    }

    #[test]
    fn table_without_separator_is_paragraph() {
        let b = parse("| a | b |\n| c | d |");
        assert_eq!(b.len(), 1);
        assert!(matches!(&b[0], Block::Para(_)));
    }

    #[test]
    fn table_short_rows_are_padded() {
        let b = parse("| a | b | c |\n|---|---|---|\n| 1 |\n| 1 | 2 | 3 | 4 |");
        let Block::Table { rows, .. } = &b[0] else { panic!() };
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.len() == 3));
        assert!(rows[0][1].is_empty() && rows[0][2].is_empty());
        assert_eq!(text(&rows[1][2]), "3");
    }

    #[test]
    fn table_header_only_and_ends_at_other_line() {
        let b = parse("| a |\n|---|\n本文");
        assert!(matches!(&b[0], Block::Table { rows, .. } if rows.is_empty()));
        assert!(matches!(&b[1], Block::Para(_)));
    }

    #[test]
    fn fit_columns_shares_width() {
        // 収まるなら自然な幅のまま
        assert_eq!(fit_columns(&[50.0, 100.0], 200.0), vec![50.0, 100.0]);
        // 長い列だけが縮む
        let w = fit_columns(&[50.0, 1000.0], 300.0);
        assert_eq!(w[0], 50.0);
        assert!((w[1] - 250.0).abs() < 0.01);
        assert!(w.iter().sum::<f32>() <= 300.01);
    }

    #[test]
    fn open_page_opens_and_switches() {
        let mut st = HelpState::default();
        assert!(!st.open);
        st.open_page(HelpPage::Usage);
        assert!(st.open && st.page == HelpPage::Usage && !st.focus_request);
        // 開いているときの要求は、ページを切り替えて前に出す
        st.open_page(HelpPage::About);
        assert!(st.open && st.page == HelpPage::About && st.focus_request);
        st.open = false;
        st.focus_request = false;
        st.open_page(HelpPage::Licenses);
        assert!(st.open && st.page == HelpPage::Licenses && !st.focus_request);
    }

    #[test]
    fn about_has_copyright() {
        assert!(copyright_line().starts_with("Copyright"));
        assert!(!env!("CARGO_PKG_VERSION").is_empty());
    }

    /// `名前 版` の一覧 (配布物の先頭) を取り出す
    fn third_party_entries(text: &str) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for line in text.lines() {
            if line.starts_with("====") {
                break;
            }
            // 「  名前 版  (ライセンス)」
            let Some(body) = line.strip_prefix("  ").filter(|b| !b.starts_with(' ')) else {
                continue;
            };
            let Some((nv, _)) = body.split_once("  (") else {
                continue;
            };
            if let Some((name, ver)) = nv.split_once(' ') {
                out.push((name.to_owned(), ver.to_owned()));
            }
        }
        out
    }

    /// Cargo.lock の (名前, 版) の一覧
    fn lock_entries(lock: &str) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let mut name: Option<String> = None;
        for line in lock.lines() {
            let line = line.trim();
            if let Some(n) = line.strip_prefix("name = \"").and_then(|r| r.strip_suffix('"')) {
                name = Some(n.to_owned());
            } else if let Some(v) = line.strip_prefix("version = \"").and_then(|r| r.strip_suffix('"')) {
                if let Some(n) = name.take() {
                    out.push((n, v.to_owned()));
                }
            }
        }
        out
    }

    /// 一覧に載っているクレートの版が Cargo.lock にあること (依存の更新で版が変わったのに
    /// 作り直していない場合を見つける)。一覧の欠落 (依存を足したのに作り直していない) や
    /// 本文の違いは、`tools/package.ps1` が配布の前に作り直して比べて見つける
    #[test]
    fn third_party_entries_exist_in_cargo_lock() {
        let listed = third_party_entries(THIRD_PARTY_TEXT);
        assert!(listed.len() > 10, "一覧を読み取れていません ({} 件)", listed.len());
        let lock = lock_entries(include_str!("../Cargo.lock"));
        assert!(lock.len() > 10);
        let missing: Vec<String> = listed
            .iter()
            .filter(|e| !lock.contains(e))
            .map(|(n, v)| format!("{n} {v}"))
            .collect();
        assert!(
            missing.is_empty(),
            "assets/THIRD_PARTY_LICENSES.txt が古くなっています (Cargo.lock に無い: {}). \
             python tools/third_party_licenses.py assets/THIRD_PARTY_LICENSES.txt で作り直してください",
            missing.join(", ")
        );
    }

    // ---- 検索 ----

    fn idx(md: &str) -> Vec<SearchUnit> {
        build_index(&[&parse(md)])
    }

    #[test]
    fn normalize_width_and_case() {
        let n: String = normalize("ＡＢＣ　ｘｙｚ！１２３～ Ab").iter().collect();
        assert_eq!(n, "abc xyz!123~ ab");
        let s = "ＡＢ　İあ";
        assert_eq!(normalize(s).len(), s.chars().count());
    }

    #[test]
    fn search_finds_multiple_in_one_unit() {
        let ix = idx("Foo と foo と ＦＯＯ");
        let (h, t) = search_in(&ix, "foo", 200);
        assert!(!t);
        assert_eq!(h.len(), 3);
        assert_eq!((h[1].start, h[1].end), (6, 9));
    }

    #[test]
    fn search_in_table_cells_and_alt() {
        let ix = idx("| 名前 | 説明 |\n|---|---|\n| あ | 保存する |\n| い | 開く |\n\n![保存の画面](images/a.png)");
        let (h, _) = search_in(&ix, "保存", 200);
        assert_eq!(h.len(), 2);
        // 表: 見出し 2 + 1 行目の 2 番目のセル = 番号 3
        assert_eq!((h[0].block, h[0].unit), (0, 3));
        assert_eq!((h[1].block, h[1].unit), (1, 0));
    }

    #[test]
    fn search_ignores_markup_symbols() {
        let ix = idx("これは **太字** と `コード` です");
        assert_eq!(search_in(&ix, "これは太字と", 200).0.len(), 0); // 空白は別の文字
        assert_eq!(search_in(&ix, "太字", 200).0.len(), 1);
        assert_eq!(search_in(&ix, "**", 200).0.len(), 0);
        assert_eq!(search_in(&ix, "`", 200).0.len(), 0);
        assert_eq!(search_in(&ix, "は 太字 と", 200).0.len(), 1);
    }

    #[test]
    fn search_zero_and_empty() {
        let ix = idx("あいう");
        assert!(search_in(&ix, "zzz", 200).0.is_empty());
        assert_eq!(search_in(&ix, "  ", 200), (vec![], false));
    }

    #[test]
    fn search_limit() {
        let ix = idx(&"a ".repeat(300));
        let (h, t) = search_in(&ix, "a", MAX_HITS);
        assert_eq!(h.len(), MAX_HITS);
        assert!(t);
        let (h, t) = search_in(&idx(&"a ".repeat(200)), "a", MAX_HITS);
        assert_eq!(h.len(), 200);
        assert!(!t);
    }

    #[test]
    fn hit_range_maps_to_original_text() {
        let ix = idx("ＡＢＣ定義 Ｘyz です");
        let (h, _) = search_in(&ix, "xyz", 200);
        assert_eq!(h.len(), 1);
        let u = &ix[0];
        let got: String = u.text[h[0].start..h[0].end].iter().collect();
        assert_eq!(got, "Ｘyz");
        assert_eq!(h[0].mid, "Ｘyz");
        assert!(h[0].pre.ends_with("定義 ") && h[0].post.starts_with(" です"));
    }

    #[test]
    fn highlight_job_splits_sections() {
        let mut j = egui::text::LayoutJob::default();
        j.append("ab", 0.0, egui::TextFormat::default());
        j.append("cdef", 0.0, egui::TextFormat::default());
        let bg = egui::Color32::YELLOW;
        let out = highlight_job(j, &[(1, 3, false)], bg, egui::Color32::RED);
        assert_eq!(out.text, "abcdef");
        let marked: Vec<_> = out.sections.iter().filter(|s| s.format.background == bg).map(|s| &out.text[s.byte_range.clone()]).collect();
        assert_eq!(marked, ["b", "c"]);
        let total: usize = out.sections.iter().map(|s| s.byte_range.len()).sum();
        assert_eq!(total, 6);
        // 強調した所だけ文字が黒になり、ほかは元の色のまま
        for sec in &out.sections {
            if sec.format.background == bg {
                assert_eq!(sec.format.color, HIGHLIGHT_TEXT);
            } else {
                assert_ne!(sec.format.color, HIGHLIGHT_TEXT);
            }
        }
    }

    /// 強調の背景は透けない色 (明るい文字の上に重ねて読みにくくならないよう、文字を黒にして描く)
    #[test]
    fn highlight_colors_are_opaque() {
        let (bg, sel) = (HIGHLIGHT_BG, HIGHLIGHT_BG_SEL);
        assert_eq!(bg.a(), 255);
        assert_eq!(sel.a(), 255);
        assert_ne!(bg, sel);
    }

    #[test]
    fn open_page_clears_search_except_for_usage() {
        let mut st = HelpState { search: "検索".into(), ..Default::default() };
        refresh_search(&mut st);
        assert!(!st.hits.is_empty() && !st.query_norm.is_empty());
        st.open_page(HelpPage::Usage);
        assert!(!st.search.is_empty() && !st.hits.is_empty());
        st.sel_hit = Some(0);
        st.open_page(HelpPage::Licenses);
        assert!(st.search.is_empty() && st.hits.is_empty() && st.query_norm.is_empty() && st.sel_hit.is_none());
        refresh_search(&mut st); // 欄が空なので結果は空のまま
        assert!(st.hits.is_empty());
    }

    #[test]
    fn no_hits_means_no_highlight_query() {
        let mut st = HelpState { search: "zzzzqqqq存在しない".into(), ..Default::default() };
        refresh_search(&mut st);
        assert!(st.hits.is_empty() && st.query_norm.is_empty());
    }

    #[test]
    fn real_pages_are_searchable() {
        let (h, _) = search_in(search_index(), "検索", MAX_HITS);
        assert!(!h.is_empty());
        assert!(h.iter().all(|x| x.page < PAGES.len()));
    }

    /// 検索の欄: 時間をかけた変換も、取り消しは変換 1 回が 1 段
    #[test]
    fn slow_ime_conversion_undoes_whole() {
        use egui::ImeEvent::*;
        let ime = egui::Event::Ime;
        let ctx = egui::Context::default();
        let state = std::sync::Mutex::new(HelpState { focus_search: true, ..Default::default() });
        let mut time = 0.0;
        let mut run = |dt: f64, events: Vec<egui::Event>| {
            time += dt;
            let mut raw = egui::RawInput { time: Some(time), events, ..Default::default() };
            raw_input_hook(&ctx, &state, &mut raw);
            let _ = ctx.run(raw, |ctx| frame(ctx, &state));
            state.lock().unwrap().search.clone()
        };
        run(0.1, vec![]);
        run(0.1, vec![]);
        run(0.1, vec![ime(Enabled), ime(Preedit("か".into()))]);
        run(0.7, vec![]);
        run(0.7, vec![]);
        run(0.1, vec![ime(Preedit("感じ".into()))]);
        run(1.2, vec![]);
        // 確定と次の変換の始まりが、同じ入力に届く
        run(0.1, vec![ime(Disabled), ime(Commit("感じ".into())), ime(Disabled), ime(Enabled), ime(Preedit("か".into()))]);
        run(1.2, vec![ime(Preedit("感じ".into()))]);
        run(0.1, vec![]);
        // 変換中に欄の先頭を押す: 元の所で 1 回だけ確定する
        let r = ctx.read_response(egui::Id::new("help_search")).expect("検索の欄").rect;
        let press = |down| egui::Event::PointerButton {
            pos: egui::pos2(r.left() + 2.0, r.center().y),
            button: egui::PointerButton::Primary,
            pressed: down,
            modifiers: Default::default(),
        };
        run(0.1, vec![egui::Event::PointerMoved(egui::pos2(r.left() + 2.0, r.center().y)), press(true), press(false)]);
        run(0.01, vec![ime(Disabled), ime(Commit("感じ".into())), ime(Disabled)]);
        for _ in 0..4 {
            run(0.1, vec![]);
        }
        assert_eq!(run(0.1, vec![egui::Event::Text("x".into())]), "x感じ感じ");
        let undo = || egui::Event::Key {
            key: egui::Key::Z,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers { ctrl: true, command: true, ..Default::default() },
        };
        assert_eq!(run(0.1, vec![undo()]), "感じ感じ");
        assert_eq!(run(0.1, vec![undo()]), "感じ");
        assert_eq!(run(0.1, vec![undo()]), "");
    }

    #[test]
    fn esc_is_ignored_in_frames_with_ime_events() {
        let ime = egui::Event::Ime;
        let mut st = HelpState { search: "abc".into(), ..Default::default() };
        assert!(st.esc_allowed(&[]));
        // 変換中のフレーム
        st.esc_allowed(&[ime(egui::ImeEvent::Preedit("か".into()))]);
        assert!(!st.esc_allowed(&[]));
        // 変換中に Esc + 空の Preedit / Disabled (終わった後の状態で判定しない)
        assert!(!st.esc_allowed(&[ime(egui::ImeEvent::Preedit(String::new()))]));
        assert!(st.esc_allowed(&[]));
        st.esc_allowed(&[ime(egui::ImeEvent::Preedit("か".into()))]);
        assert!(!st.esc_allowed(&[ime(egui::ImeEvent::Disabled)]));
        assert!(!st.esc_allowed(&[ime(egui::ImeEvent::Commit("か".into()))]));
        assert!(st.esc_allowed(&[]));
    }

    #[test]
    fn closing_or_clearing_resets_ime_state() {
        let mut st = HelpState { search: "abc".into(), ime_composing: true, ..Default::default() };
        st.clear_search();
        assert!(!st.ime_composing);
        let mut st = HelpState { search: "abc".into(), ime_composing: true, ..Default::default() };
        st.open_page(HelpPage::About);
        assert!(!st.ime_composing);
    }

    #[test]
    fn esc_clears_only_while_searching_and_not_composing() {
        let mut st = HelpState::default();
        assert!(!st.can_clear_on_esc());
        st.search = "abc".into();
        assert!(st.can_clear_on_esc());
        st.esc_allowed(&[egui::Event::Ime(egui::ImeEvent::Preedit("か".into()))]);
        assert!(st.ime_composing && !st.can_clear_on_esc());
        st.esc_allowed(&[egui::Event::Ime(egui::ImeEvent::Commit("か".into()))]);
        assert!(!st.ime_composing && st.can_clear_on_esc());
        st.esc_allowed(&[egui::Event::Ime(egui::ImeEvent::Preedit("か".into())), egui::Event::Ime(egui::ImeEvent::Preedit(String::new()))]);
        assert!(!st.ime_composing);
    }

    #[test]
    fn refresh_search_resets_selection_and_hit_scroll_once() {
        let mut st = HelpState {
            search: "検索".into(),
            sel_hit: Some(0),
            scroll_to: Some(3),
            ..Default::default()
        };
        refresh_search(&mut st);
        assert!(st.reset_hits_scroll);
        assert_eq!(st.sel_hit, None);
        assert_eq!(st.scroll_to, None);
        st.reset_hits_scroll = false;
        refresh_search(&mut st); // 語が同じなら何もしない
        assert!(!st.reset_hits_scroll);
    }

    /// 表のセル・説明・段落のどこに一致があっても、スクロールの要求は描画の中で 1 回で消費される
    #[test]
    fn scroll_request_is_consumed_in_one_frame() {
        let md = "段落\n\n| a | b |\n|---|---|\n| x | 目的語 |\n\n![目的語の説明](images/none.png)\n\n・目的語の項目";
        let blocks = parse(md);
        let ix = build_index(&[&blocks]);
        let (hits, _) = search_in(&ix, "目的語", 50);
        assert!(hits.len() >= 3);
        for h in &hits {
            let ctx = egui::Context::default();
            let mut scroll = Some(h.block);
            let query = normalize("目的語");
            for _ in 0..2 {
                let _ = ctx.run(egui::RawInput::default(), |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let hl = Highlight::new(&query, Some((h.block, h.unit, h.start)));
                        render(ui, &blocks, &hl, &mut scroll);
                    });
                });
            }
            assert_eq!(scroll, None, "{h:?}");
        }
    }
}
