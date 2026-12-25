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
    let lines: Vec<&str> = md.lines().map(str::trim_end).collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        let t = line.trim_start();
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
    for (bi, b) in blocks.iter().enumerate() {
        let top = ui.cursor().top();
        match b {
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
            ui.scroll_to_rect(rect, Some(egui::Align::Center));
            ui.ctx().request_repaint();
        }
    }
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
    if *scroll != Some(block) {
        return;
    }
    if let Some((b, u, start)) = hl.selected {
        if b == block && u == unit {
            let idx = start + prefix.chars().count();
            // 折り返しの直後から始まる一致が、前の行の末尾になるのを避ける
            let r = galley.pos_from_ccursor(egui::text::CCursor { index: idx, prefer_next_row: true });
            let rect = r.translate(resp.rect.min.to_vec2());
            ui.scroll_to_rect(rect, Some(egui::Align::Center));
            ui.ctx().request_repaint();
            *scroll = None;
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
        for (block, b) in blocks.iter().enumerate() {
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
        st.sel_hit = Some(i);
        st.scroll_to = Some(block);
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
    let mut scroll_to = st.scroll_to.take();
    let hl = Highlight::new(&st.query_norm, selected);
    egui::ScrollArea::vertical()
        .id_salt(("help_body", sel))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // 表の状態 (列の幅など) がページの間で混ざらないよう、ページごとに id を分ける
            ui.push_id(("help_page", sel), |ui| {
                ui.vertical(|ui| render(ui, parsed_page(sel), &hl, &mut scroll_to));
            });
        });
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

    /// 埋め込んだページの表は、どの行も見出しと同じ列数 (セルの中の `|` で列がずれていない)
    #[test]
    fn page_tables_have_consistent_columns() {
        for (name, body) in PAGES {
            let mut cols: Option<usize> = None;
            // 表の何行目か (0 が見出し、1 が区切りの行)
            let mut row = 0;
            let mut tables = 0;
            for (no, line) in body.lines().enumerate() {
                let t = line.trim();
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
