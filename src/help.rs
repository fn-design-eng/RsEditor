//! アプリ内のヘルプ (使い方・ライセンス・バージョン情報) の窓。
//!
//! 窓は非モーダルで、ウィンドウごとに 1 つ (`HelpState`)。使い方の本文は `help/*.md` を
//! 実行ファイルに埋め込み、ごく簡単な Markdown (`parse`) で描く。

use eframe::egui;
use std::sync::OnceLock;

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
    for line in md.lines() {
        let line = line.trim_end();
        let t = line.trim_start();
        if t.is_empty() {
            end_para(&mut para, &mut blocks);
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
fn render(ui: &mut egui::Ui, blocks: &[Block]) {
    let body = egui::TextStyle::Body.resolve(ui.style()).size;
    let normal = ui.visuals().text_color();
    let strong = ui.visuals().strong_text_color();
    let code_bg = ui.visuals().code_bg_color;
    let job = |spans: &[Span], prefix: &str, size: f32, heading: bool| {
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
    for b in blocks {
        match b {
            Block::Heading(level, spans) => {
                let (size, above) = match level {
                    1 => (body * 1.6, 4.0),
                    2 => (body * 1.3, 10.0),
                    _ => (body * 1.1, 6.0),
                };
                ui.add_space(above);
                ui.add(egui::Label::new(job(spans, "", size, true)).wrap());
                ui.add_space(2.0);
            }
            Block::Para(spans) => {
                ui.add(egui::Label::new(job(spans, "", body, false)).wrap());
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
                        ui.add(egui::Label::new(job(spans, &marker, body, false)).wrap());
                    });
            }
        }
    }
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

/// ウィンドウごとのヘルプの窓の状態
#[derive(Debug, Default)]
pub struct HelpState {
    /// 開いているページ (閉じていれば `None`)
    pub page: Option<HelpPage>,
    /// 使い方で選んでいるページの番号 (`PAGES` の添字)
    pub usage_sel: usize,
    /// ライセンスで見せている文書
    pub license_tab: LicenseTab,
}

impl HelpState {
    /// ページを開く (すでに開いていれば切り替える)
    pub fn open_page(&mut self, page: HelpPage) {
        self.page = Some(page);
    }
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

/// 開いていればヘルプの窓を出す。`id_salt` は窓ごとに一意な値 (ウィンドウの id など)
pub fn show(ctx: &egui::Context, st: &mut HelpState, id_salt: impl std::hash::Hash) {
    let Some(page) = st.page else {
        return;
    };
    let title = match page {
        HelpPage::Usage => "RsEditor のヘルプ",
        HelpPage::Licenses => "ライセンス",
        HelpPage::About => "バージョン情報",
    };
    let (default_size, resizable) = match page {
        HelpPage::Usage => ([640.0, 460.0], true),
        HelpPage::Licenses => ([680.0, 480.0], true),
        HelpPage::About => ([320.0, 190.0], true),
    };
    let mut open = true;
    egui::Window::new(title)
        .id(egui::Id::new((&id_salt, page as u8)))
        .open(&mut open)
        .resizable(resizable)
        .collapsible(false)
        .default_size(default_size)
        .show(ctx, |ui| match page {
            HelpPage::Usage => show_usage(ui, st),
            HelpPage::Licenses => show_licenses(ui, ctx, st),
            HelpPage::About => show_about(ui, st),
        });
    // 窓の中でページを切り替えた (バージョン情報 → ライセンス) ときは閉じない
    if !open && st.page == Some(page) {
        st.page = None;
    }
}

fn show_usage(ui: &mut egui::Ui, st: &mut HelpState) {
    st.usage_sel = st.usage_sel.min(PAGES.len() - 1);
    ui.horizontal_top(|ui| {
        // 目次
        // 窓が低くても下の項目を選べるよう、目次もスクロールできるようにする
        egui::ScrollArea::vertical()
            .id_salt("help_toc")
            .auto_shrink([true, false])
            .show(ui, |ui| {
                ui.vertical(|ui| {
                    ui.set_width(170.0);
                    for (i, (name, _)) in PAGES.iter().enumerate() {
                        if ui.selectable_label(st.usage_sel == i, *name).clicked() {
                            st.usage_sel = i;
                        }
                    }
                });
            });
        ui.separator();
        // 本文
        egui::ScrollArea::vertical()
            .id_salt(("help_body", st.usage_sel))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                // 親 (目次と横に並べる) の横向きを引き継がないよう、本文は縦に並べる
                ui.vertical(|ui| render(ui, &parse(PAGES[st.usage_sel].1)));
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
            st.page = Some(HelpPage::Licenses);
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
    fn keys_page_lists_shortcuts() {
        let body = PAGES.iter().find(|(n, _)| *n == "キー操作の一覧").unwrap().1;
        assert!(parse(body).iter().any(|b| matches!(b, Block::Bullet(..))));
        assert!(body.contains("- F1:"));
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
}
