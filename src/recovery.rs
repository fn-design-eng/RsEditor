//! 保存していない編集の自動退避と、異常終了の後の復元。
//!
//! 落ちたときの保険だけで、普通に閉じるときの保存の確認はこれまでどおり。
//!
//! 置き場所は `%LOCALAPPDATA%\RsEditor\recovery\` の下に、プロセスごとのフォルダを作る:
//!
//! ```text
//! recovery\<pid>-<起動時刻ms>\
//!   lock            持ち主のプロセスが開いたままにする (ほかのプロセスは開けない)
//!   layout.txt      ウィンドウとタブの並び (退避した文書の id)
//!   doc-<id>.txt    文書 1 つ分 (見出しの行 + 空行 + 本文の UTF-8)
//! ```
//!
//! - 書くのは専用のスレッド (UI を止めない)。一時ファイル (`doc-<id>~tmp.txt` など) に書いてから
//!   置き換えるので、書きかけで落ちても前の版が残る。書く・消すは同じスレッドが順に処理する
//!   (前後が入れ替わらない)。
//! - 一時ファイルは、置き換え先と同じ拡張子にする (改名の前後で拡張子が変わらない)。作ったファイルを
//!   見慣れない拡張子へ改名する動きは、ウイルス対策ソフトがランサムウェアの動きとして見張っている。
//! - v1.0.9 までは `doc-<id>.rsr`・`layout`・`superseded` (一時ファイルは名前 + `.tmp`) に書いていた。
//!   前の版の退避分も、復元の一覧に出す・片付けるために読む (書くのは新しい名前だけ)。
//! - `lock` を独占して開けたフォルダは、持ち主のプロセスが終わっている (落ちた) もの。開けたプロセスが
//!   そのまま握るので、2 つのプロセスが同じ退避分を同時に復元することはない。プロセス番号の使い回しにも
//!   左右されない。開けない (共有違反) のは、動いているプロセスの分なので触らない。
//! - 普通に終了したときは、自分のフォルダを消す。

use crate::encoding::{Enc, Eol};
use crate::fileio::{self, Fingerprint};
use crate::json::edit::Field;
use crate::json::view::PendingSnap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc;

/// これより大きい文書 (本文の UTF-8 のバイト数) は退避しない
pub const MAX_BYTES: usize = 50 * 1024 * 1024;
/// 最後の変更からこの秒数たったら書く (打っている間は書かない)。
/// 書く回数を減らし、ウイルス対策ソフトに見張られる書き込み・改名を少なくする
pub const IDLE_SECS: f64 = 30.0;
/// 打ち続けていても、退避していない変更がこの秒数を超えたら書く (止まらずに打ち続けた場合の保険)
pub const MAX_DELAY_SECS: f64 = 300.0;

/// ファイルの先頭の行
const MAGIC: &str = "RsEditorRecovery 1";
/// 文書の退避のファイルの拡張子
const DOC_EXT: &str = "txt";
/// v1.0.9 までの文書の退避のファイルの拡張子 (読むだけ)
const OLD_DOC_EXT: &str = "rsr";
const LOCK_NAME: &str = "lock";
const LAYOUT_NAME: &str = "layout.txt";
/// v1.0.9 までの並びのファイル (読むだけ)
const OLD_LAYOUT_NAME: &str = "layout";
/// 移し終えたのに、消すことも印を付けることもできなかった元の退避のファイルの名前
/// (`file_key`) の一覧。元が無くなるまで残し、走査ではこの一覧の元を出さない
const SUPERSEDED_NAME: &str = "superseded.txt";
/// v1.0.9 までの `superseded` (読むだけ。前の版のフォルダにある)
const OLD_SUPERSEDED_NAME: &str = "superseded";
/// 一時ファイルの印。拡張子の前に入れる (`doc-1~tmp.txt`)
const TMP_MARK: &str = "~tmp";
/// いまの版の退避のフォルダの名前の末尾 (`<pid>-<時刻ms>-<n>-txt`)。前の版のフォルダと見分ける
const SESSION_TAG: &str = "txt";

/// 退避の置き場所 (`%LOCALAPPDATA%\RsEditor\recovery`)。環境変数が無ければ `None` (退避しない)
pub fn default_root() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    Some(PathBuf::from(base).join("RsEditor").join("recovery"))
}

/// 文書 1 つ分の退避の内容
#[derive(Clone, Debug, PartialEq)]
pub struct Record {
    /// 退避したプロセスでの文書の id (並びの記録 `layout` との対応に使う)
    pub doc_id: u64,
    pub title: String,
    pub path: Option<PathBuf>,
    pub untitled_no: usize,
    pub enc: Enc,
    pub eol: Eol,
    pub lossy_load: bool,
    pub mixed_eol: bool,
    /// 元のファイルの、読み込み・保存した時点の指紋 (退避の後に書き換えられたかの判定に使う)
    pub fingerprint: Option<Fingerprint>,
    pub plain_digest: Option<u64>,
    /// 前回の保存の直後に、保存先を確かめられなかった (`Doc::disk_unverified`)。
    /// 復元しても、次の保存の前に確認する
    pub disk_unverified: bool,
    /// 保存先の無い Markdown の文書 (`Doc::md_untitled`)。復元しても Markdown として扱う
    pub markdown: bool,
    /// 別名保存の保存先の保護の状態がまだ決まっていない (`Doc::protect_pending`)。
    /// 復元しても、やり直しの保存で結果が決まったときに退避の抑止へ反映する
    pub protect_pending: bool,
    /// JSON のツリーの入力欄で、打ったまま確定していない内容 (`Doc::json`)。復元で入力欄を作り直す
    pub json_edit: Option<PendingSnap>,
    /// 復元して移した文書なら、元の退避のファイル (`file_key`)
    pub restored_from: Option<String>,
    /// カーソルの位置 (文字の番号)
    pub cursor: usize,
    /// 退避した時刻 (UNIX 時刻の秒)
    pub saved_at: u64,
    pub text: String,
}

fn enc_key(e: Enc) -> String {
    match e {
        Enc::Utf8 => "utf8".into(),
        Enc::Utf8Bom => "utf8bom".into(),
        Enc::Utf16Le => "utf16le".into(),
        Enc::Utf16Be => "utf16be".into(),
        Enc::Utf16LeNoBom => "utf16le-nobom".into(),
        Enc::Utf16BeNoBom => "utf16be-nobom".into(),
        Enc::Legacy(enc) => format!("legacy:{}", enc.name()),
    }
}

fn enc_from_key(s: &str) -> Option<Enc> {
    Some(match s {
        "utf8" => Enc::Utf8,
        "utf8bom" => Enc::Utf8Bom,
        "utf16le" => Enc::Utf16Le,
        "utf16be" => Enc::Utf16Be,
        "utf16le-nobom" => Enc::Utf16LeNoBom,
        "utf16be-nobom" => Enc::Utf16BeNoBom,
        _ => Enc::Legacy(encoding_rs::Encoding::for_label(s.strip_prefix("legacy:")?.as_bytes())?),
    })
}

fn eol_key(e: Eol) -> &'static str {
    match e {
        Eol::Lf => "lf",
        Eol::CrLf => "crlf",
        Eol::Cr => "cr",
    }
}

fn eol_from_key(s: &str) -> Option<Eol> {
    Some(match s {
        "lf" => Eol::Lf,
        "crlf" => Eol::CrLf,
        "cr" => Eol::Cr,
        _ => return None,
    })
}

fn hex(bytes: impl IntoIterator<Item = u8>) -> String {
    bytes.into_iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// パスを、表せない文字 (ペアになっていないサロゲート) も失わない形 (16 進) にする
#[cfg(windows)]
fn path_key(p: &Path) -> String {
    use std::os::windows::ffi::OsStrExt;
    hex(p.as_os_str().encode_wide().flat_map(|u| u.to_le_bytes()))
}

#[cfg(windows)]
fn path_from_key(s: &str) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    let b = unhex(s)?;
    if b.len() % 2 != 0 {
        return None;
    }
    let units: Vec<u16> = b.chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    Some(PathBuf::from(std::ffi::OsString::from_wide(&units)))
}

#[cfg(not(windows))]
fn path_key(p: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    hex(p.as_os_str().as_bytes().iter().copied())
}

#[cfg(not(windows))]
fn path_from_key(s: &str) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    Some(PathBuf::from(std::ffi::OsString::from_vec(unhex(s)?)))
}

/// 1 行に収める (見出しの値に改行を入れない)
fn one_line(s: &str) -> String {
    s.replace(['\r', '\n'], " ")
}

/// JSON のツリーの入力欄の内容を、見出しの 1 行にする (`位置:キーか値か:エスケープのままか:確定できないか:中身(16 進)`)
fn encode_json_edit(e: &PendingSnap) -> String {
    let b = |v: bool| if v { '1' } else { '0' };
    let field = if e.field == Field::Key { 'k' } else { 'v' };
    format!("{}:{}:{}:{}:{}", e.byte, field, b(e.raw), b(e.stale), hex(e.buf.bytes()))
}

/// `encode_json_edit` の逆。読めなければ `None` (入力欄は復元しない。本文は復元できる)
fn decode_json_edit(s: &str) -> Option<PendingSnap> {
    if s.is_empty() {
        return None;
    }
    let mut it = s.splitn(5, ':');
    let byte = it.next()?.parse().ok()?;
    let field = match it.next()? {
        "k" => Field::Key,
        "v" => Field::Value,
        _ => return None,
    };
    let flag = |v: &str| match v {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    };
    let raw = flag(it.next()?)?;
    let stale = flag(it.next()?)?;
    let buf = String::from_utf8(unhex(it.next()?)?).ok()?;
    Some(PendingSnap { byte, field, raw, stale, buf })
}

/// 退避のファイルの中身にする
pub fn encode(r: &Record) -> Vec<u8> {
    let b = |v: bool| if v { "1" } else { "0" };
    let mut h = String::new();
    h.push_str(MAGIC);
    h.push('\n');
    let mut kv = |k: &str, v: &str| {
        h.push_str(k);
        h.push('=');
        h.push_str(v);
        h.push('\n');
    };
    kv("id", &r.doc_id.to_string());
    kv("title", &one_line(&r.title));
    kv("path", &r.path.as_deref().map(path_key).unwrap_or_default());
    kv("untitled", &r.untitled_no.to_string());
    kv("enc", &enc_key(r.enc));
    kv("eol", eol_key(r.eol));
    kv("lossy", b(r.lossy_load));
    kv("mixed", b(r.mixed_eol));
    kv(
        "fingerprint",
        &r.fingerprint.as_ref().map(|f| f.to_record()).unwrap_or_default(),
    );
    kv("digest", &r.plain_digest.map(|d| d.to_string()).unwrap_or_default());
    kv("unverified", b(r.disk_unverified));
    kv("markdown", b(r.markdown));
    kv("pending", b(r.protect_pending));
    kv("jedit", &r.json_edit.as_ref().map(encode_json_edit).unwrap_or_default());
    kv("from", &r.restored_from.as_deref().map(one_line).unwrap_or_default());
    kv("cursor", &r.cursor.to_string());
    kv("saved", &r.saved_at.to_string());
    kv("len", &r.text.len().to_string());
    h.push('\n');
    let mut out = h.into_bytes();
    out.extend_from_slice(r.text.as_bytes());
    out
}

/// 退避のファイルの中身を読む。形が違う・本文の長さが合わない (書きかけ・壊れている) ときはエラー
pub fn decode(bytes: &[u8]) -> Result<Record, String> {
    let sep = bytes
        .windows(2)
        .position(|w| w == b"\n\n")
        .ok_or("見出しの終わりが無い")?;
    let head = std::str::from_utf8(&bytes[..sep]).map_err(|_| "見出しが UTF-8 でない")?;
    let body = &bytes[sep + 2..];
    let mut lines = head.split('\n');
    if lines.next() != Some(MAGIC) {
        return Err("退避のファイルではない".into());
    }
    let mut map = std::collections::HashMap::new();
    for l in lines {
        let (k, v) = l.split_once('=').ok_or("見出しの形が違う")?;
        map.insert(k, v);
    }
    let get = |k: &str| map.get(k).copied().ok_or_else(|| format!("{k} が無い"));
    // 後から足した項目は、無ければ既定の値
    let opt = |k: &str| map.get(k).copied().unwrap_or("");
    let num = |k: &str| -> Result<u64, String> { get(k)?.parse().map_err(|_| format!("{k} が数でない")) };
    let flag = |k: &str| -> Result<bool, String> {
        match get(k)? {
            "1" => Ok(true),
            "0" => Ok(false),
            _ => Err(format!("{k} の値が違う")),
        }
    };
    let len = num("len")? as usize;
    if body.len() != len {
        return Err("本文の長さが合わない".into());
    }
    let text = String::from_utf8(body.to_vec()).map_err(|_| "本文が UTF-8 でない")?;
    let path = match get("path")? {
        "" => None,
        v => Some(path_from_key(v).ok_or("パスの形が違う")?),
    };
    let fingerprint = match get("fingerprint")? {
        "" => None,
        v => Some(Fingerprint::from_record(v).ok_or("指紋の形が違う")?),
    };
    let plain_digest = match get("digest")? {
        "" => None,
        v => Some(v.parse().map_err(|_| "digest が数でない")?),
    };
    Ok(Record {
        doc_id: num("id")?,
        title: get("title")?.to_owned(),
        path: path.clone(),
        untitled_no: num("untitled")? as usize,
        enc: enc_from_key(get("enc")?).ok_or("文字コードが分からない")?,
        eol: eol_from_key(get("eol")?).ok_or("改行コードが分からない")?,
        lossy_load: flag("lossy")?,
        mixed_eol: flag("mixed")?,
        fingerprint: fingerprint.clone(),
        plain_digest,
        disk_unverified: match opt("unverified") {
            // この項目が無い古い形: 元のファイルがあるのに指紋が無いのは、保存の直後に確かめられ
            // なかった文書の形なので、安全な側に倒して、次の保存の前に確認する
            "" => path.is_some() && fingerprint.is_none(),
            "0" => false,
            "1" => true,
            _ => return Err("unverified の値が違う".into()),
        },
        // 後から足した項目: 無ければ Markdown でない
        markdown: opt("markdown") == "1",
        // 後から足した項目: 無ければ false
        protect_pending: match map.get("pending").copied() {
            None => false,
            Some("0") => false,
            Some("1") => true,
            Some(_) => return Err("pending の値が違う".into()),
        },
        // 後から足した項目: 無ければ (読めなければ) 入力欄は無い
        json_edit: decode_json_edit(opt("jedit")),
        restored_from: Some(opt("from")).filter(|v| !v.is_empty()).map(str::to_owned),
        cursor: num("cursor")? as usize,
        saved_at: num("saved")?,
        text,
    })
}

/// 並び (ウィンドウごとの文書の id の列) を `layout` の中身にする
fn encode_layout(groups: &[Vec<u64>]) -> String {
    let mut s = String::new();
    for g in groups {
        let ids: Vec<String> = g.iter().map(|i| i.to_string()).collect();
        s.push_str(&ids.join(" "));
        s.push('\n');
    }
    s
}

/// 並びのファイルの大きさの上限。超えたら (壊れている) 並びを使わない (本文は復元できる)
const MAX_LAYOUT_BYTES: u64 = 1024 * 1024;

fn read_layout(p: &Path) -> Vec<Vec<u64>> {
    if fs::metadata(p).map_or(true, |m| m.len() > MAX_LAYOUT_BYTES) {
        return Vec::new();
    }
    fs::read_to_string(p).map(|s| decode_layout(&s)).unwrap_or_default()
}

fn decode_layout(s: &str) -> Vec<Vec<u64>> {
    s.lines()
        .map(|l| l.split(' ').filter_map(|v| v.parse().ok()).collect::<Vec<u64>>())
        .filter(|g| !g.is_empty())
        .collect()
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn doc_file(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("doc-{id}.{DOC_EXT}"))
}

/// RsEditor が書く退避のファイル (`doc-<数>.txt`、v1.0.9 までの `doc-<数>.rsr`) か
fn is_doc_file(p: &Path) -> bool {
    p.file_name().and_then(|n| n.to_str()).is_some_and(is_doc_name)
}

fn is_doc_name(name: &str) -> bool {
    is_doc_ext_name(name, DOC_EXT) || is_doc_ext_name(name, OLD_DOC_EXT)
}

/// `doc-<数>.<ext>` か
fn is_doc_ext_name(name: &str, ext: &str) -> bool {
    name.strip_prefix("doc-")
        .and_then(|r| r.strip_suffix(&format!(".{ext}")))
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
}

/// 移し終えた (復元して別のフォルダへ移した) のに消せなかった退避のファイルの印
/// (`doc-<数>.done`)。印のある退避のファイルは一覧に出さず、消し直す。移した先の退避が
/// (保存したなどで) 無くなっても、印が残るので、古い版を復活させない
fn done_marker(doc: &Path) -> PathBuf {
    doc.with_extension("done")
}

fn is_done_name(name: &str) -> bool {
    name.strip_prefix("doc-")
        .and_then(|r| r.strip_suffix(".done"))
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
}

/// 無いと確かめられたときだけ `true` (調べられないときは、あるものとみなす)
fn surely_absent(p: &Path) -> bool {
    matches!(p.try_exists(), Ok(false))
}

/// 退避のファイル `p` に、移し終えた印 (ファイル) が付いているか
fn marked(p: &Path) -> bool {
    mark_state(p) == Some(true)
}

/// 印の状態: `Some(true)` 付いている、`Some(false)` 無い (またはファイルでない)、
/// `None` 調べられない
fn mark_state(p: &Path) -> Option<bool> {
    match fs::metadata(done_marker(p)) {
        Ok(m) => Some(m.is_file()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

/// `file_key` の名前の、`root` の下での場所
fn key_path(root: &Path, key: &str) -> PathBuf {
    root.join(key)
}

/// `superseded` の一覧を読む
/// 無ければ空。読めない・大きすぎるときは `Err` (中身が分からない: 消さずに残す)
fn read_superseded(dir: &Path) -> Result<Vec<String>, ()> {
    let mut all = read_superseded_file(&dir.join(SUPERSEDED_NAME))?;
    all.extend(read_superseded_file(&dir.join(OLD_SUPERSEDED_NAME))?);
    Ok(all)
}

fn read_superseded_file(p: &Path) -> Result<Vec<String>, ()> {
    match fs::metadata(p) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(()),
        Ok(m) if m.len() > MAX_SUPERSEDED_BYTES => return Err(()),
        Ok(_) => {}
    }
    fs::read_to_string(p)
        .map(|s| s.lines().filter(|l| !l.is_empty()).map(str::to_owned).collect())
        .map_err(|_| ())
}

/// `superseded` の大きさの上限 (書くときも、これを超えるほどは溜めない)
const MAX_SUPERSEDED_BYTES: u64 = 16 * 1024 * 1024;

/// 移し終えた退避のファイルを消す。消せなければ印を付ける (印を付けられたら `Ok`)。
/// 消せたら印も消す
fn remove_migrated(p: &Path) -> io::Result<()> {
    match remove_if_exists(p) {
        Ok(()) => {
            let _ = remove_if_exists(&done_marker(p));
            Ok(())
        }
        Err(e) => {
            if !marked(p) {
                fs::write(done_marker(p), b"").map_err(|_| e)?;
            }
            Ok(())
        }
    }
}

/// 退避のファイル 1 つの大きさの上限 (本文の上限に、見出しの分を足したもの)。これを超える
/// ファイルは、読み込まずに置き場へ移す (壊れた巨大なファイルで、起動のたびにメモリを使わない)
const MAX_FILE_BYTES: u64 = MAX_BYTES as u64 + MAX_HEADER_BYTES as u64;
/// 見出しの大きさの上限 (Windows の最長のパスを 16 進で書いても収まる)
const MAX_HEADER_BYTES: usize = 512 * 1024;

/// RsEditor が作る退避のフォルダの名前か。それ以外のフォルダには触らない。
/// いまの版は `<pid>-<時刻ms>-<n>-txt`、v1.0.9 までは `<pid>-<時刻ms>-<n>`。
/// 前の版は 4 つに分かれる名前を自分のフォルダと見なさないので、前の版を後から起動しても、
/// いまの版のフォルダ (`doc-<id>.txt` を知らない) を「文書の無いフォルダ」として片付けない
fn is_session_name(name: &std::ffi::OsStr) -> bool {
    let Some(s) = name.to_str() else {
        return false;
    };
    let mut parts: Vec<&str> = s.split('-').collect();
    if parts.len() == 4 && parts[3] == SESSION_TAG {
        parts.pop();
    }
    parts.len() == 3 && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// 退避のフォルダの中で、RsEditor が作るファイル (片付けで消してよいもの): `lock`・`layout`・
/// 退避のファイル・書きかけの一時ファイル
fn is_own_file(p: &Path) -> bool {
    let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    // 一時ファイルは、いまの版が書く名前の拡張子の前に `~tmp` を入れたもの (`doc-1~tmp.txt`)、
    // または v1.0.9 までが書いた名前 + `.tmp` (`doc-1.rsr.tmp`)。どちらの版も作らない名前
    // (`doc-1.txt.tmp` など) は消さない
    let is_new = |n: &str| n == LAYOUT_NAME || n == SUPERSEDED_NAME || is_doc_ext_name(n, DOC_EXT);
    let is_old = |n: &str| n == OLD_LAYOUT_NAME || n == OLD_SUPERSEDED_NAME || is_doc_ext_name(n, OLD_DOC_EXT);
    name == LOCK_NAME
        || is_new(name)
        || is_old(name)
        || untmp_name(name).is_some_and(|b| is_new(&b))
        || name.strip_suffix(".tmp").is_some_and(is_old)
        || is_done_name(name)
}

/// 一時ファイルの名前 (`doc-1.txt` → `doc-1~tmp.txt`、拡張子が無ければ末尾に `~tmp`)。
/// 改名の前後で拡張子が変わらない
fn tmp_name(name: &str) -> String {
    match name.rfind('.') {
        Some(i) if i > 0 => format!("{}{TMP_MARK}{}", &name[..i], &name[i..]),
        _ => format!("{name}{TMP_MARK}"),
    }
}

/// 一時ファイルの名前なら、置き換え先の名前
fn untmp_name(name: &str) -> Option<String> {
    match name.rfind('.') {
        Some(i) if i > 0 => name[..i].strip_suffix(TMP_MARK).map(|b| format!("{b}{}", &name[i..])),
        _ => name.strip_suffix(TMP_MARK).map(str::to_owned),
    }
}

/// 退避のファイルを、プロセスをまたいで指す名前 (`<フォルダ名>/<ファイル名>`)。
/// 復元した文書の `restored_from` に書き、移し終えた元のファイルを見分けるのに使う
pub fn file_key(file: &Path) -> String {
    let name = |p: Option<&Path>| {
        p.and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    format!("{}/{}", name(file.parent()), name(Some(file)))
}

/// 一時ファイルに書いてから置き換える (書きかけで落ちても、前の版が残る)。
/// 一時ファイルは置き換え先と同じ拡張子にする (改名で拡張子を変えない)
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "名前が無い"))?;
    let tmp = path.with_file_name(tmp_name(name));
    let r = (|| {
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)
    })();
    if r.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    r
}

/// `lock` を開く。開けたら、そのフォルダはこのプロセスのもの。ほかのプロセスが開いていれば
/// (共有違反) `Err`。
///
/// 削除だけは共有する (自分で握ったまま、消して片付けられるように)。ほかのプロセスが
/// 同じように開こうとすると、書き込みを共有していないので失敗する。
/// `create_new` なら新しく作る (すでにあれば失敗)。そうでなければ、あるものだけを開く。
/// 走査する側は、`lock` の無いフォルダ (作っている途中かもしれない) に `lock` を作らない
fn open_lock(path: &Path, create_new: bool) -> io::Result<File> {
    let mut o = fs::OpenOptions::new();
    o.read(true).write(true);
    if create_new {
        o.create_new(true);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_DELETE: u32 = 0x4;
        o.share_mode(FILE_SHARE_DELETE);
    }
    o.open(path)
}

/// 握ったフォルダを片付ける。退避のファイルが残っていれば (復元した文書の移しに失敗した・
/// 読めなかったなど) 何も消さずに握りを放すだけ。無ければ、握ったまま中身と `lock` を消してから
/// 放し、フォルダを消す (放した後に、ほかのプロセスが中身を読むことがないように)
fn cleanup_held(dir: &Path, lock: File) {
    let entries: Vec<PathBuf> = fs::read_dir(dir)
        .map(|rd| rd.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    if entries.iter().any(|p| is_doc_file(p)) {
        drop(lock);
        return;
    }
    // `superseded` の一覧の元がまだ残っていれば (印も無ければ)、一覧は残す
    let root = dir.parent().unwrap_or(dir);
    let keep_superseded = match read_superseded(dir) {
        Ok(keys) => keys.iter().any(|k| {
            let p = key_path(root, k);
            !surely_absent(&p) && !marked(&p)
        }),
        // 中身が分からない: 残す
        Err(()) => true,
    };
    // RsEditor が作ったものだけを消す (ほかのファイルがあれば、フォルダは残る)
    for p in entries.iter().filter(|p| {
        is_own_file(p)
            && p.file_name().is_some_and(|n| n != LOCK_NAME)
            && !(keep_superseded
                && p.file_name().is_some_and(|n| n == SUPERSEDED_NAME || n == OLD_SUPERSEDED_NAME))
    }) {
        let _ = fs::remove_file(p);
    }
    // 自分の握りは削除を共有しているので消せる (閉じたときに消える)
    let _ = fs::remove_file(dir.join(LOCK_NAME));
    drop(lock);
    let _ = fs::remove_dir(dir);
}

/// 書き込みのスレッドへの仕事
enum Job {
    /// 文書を書く (`u64` は文書の変更の世代。結果を知らせるときに返す)
    Write(Box<Record>, u64),
    /// 書けたら、`old` (復元した元の退避のファイル) を消す
    WriteThenRemove(Box<Record>, u64, PathBuf),
    Remove(u64),
    /// 復元した文書を保存した・閉じた: まだ移せていない元の退避のファイルを片付ける
    /// (利用者が決めたので、古い版を次の起動で出さない)
    RetireOrigin(PathBuf),
    /// 起動時の走査で、移し終えたのに消すことも印を付けることもできなかった元。
    /// 片付け直し、だめなら `superseded` に書いて残す
    Supersede(Vec<PathBuf>),
    Layout(Vec<Vec<u64>>),
    /// 握った (終わったプロセスの) フォルダを片付ける。前の仕事 (復元した文書の移し) が
    /// 済んでから行うため、同じ順番に並べる
    Close(Claimed),
    /// ここまでの仕事が済んだら知らせる
    #[cfg(test)]
    Flush(mpsc::Sender<()>),
}

/// 文書を書いた結果 (文書の id, 世代, 書けたか)
pub type WriteResult = (u64, u64, bool);

/// 書き込みのスレッドが持ち越す状態
#[derive(Default)]
struct WriterState {
    /// 片付けを頼まれたが、復元した文書の移しがまだ済んでいないフォルダ。済むまで握っておく
    /// (その間に、ほかのプロセスが同じ文書を復元の一覧に出さないように)
    held: Vec<Claimed>,
    /// 消せなかった退避のファイル (文書の id)。時間を置いて消し直す。同じ文書を書き直したら取り消す
    failed_removes: std::collections::HashSet<u64>,
    /// 復元して移した後、消せなかった元の退避のファイル。時間を置いて消し直す
    failed_old: std::collections::HashSet<PathBuf>,
    /// 書けなかった並び (新しい並びを頼まれたら、そちらに替える)
    failed_layout: Option<Vec<Vec<u64>>>,
    /// 消すことも印を付けることもできなかった元の退避のファイル。`superseded` に書いて残す
    superseded: Vec<PathBuf>,
    /// `superseded` をまだ書けていない。書けるまで、元を消さない (消すと、元を見分ける記録が
    /// どこにも残らないことがある)
    superseded_dirty: bool,
}

/// 移し終えた (または利用者が片付けを決めた) 元の退避のファイルを片付ける。消せなければ
/// 印を付け、印も付けられなければ `superseded` に覚える (どれかが必ず永く残る)
fn retire(dir: &Path, st: &mut WriterState, old: PathBuf) {
    match remove_if_exists(&old) {
        Ok(()) => {
            let _ = remove_if_exists(&done_marker(&old));
        }
        Err(_) => {
            if remove_migrated(&old).is_err() && !st.superseded.contains(&old) {
                st.superseded.push(old.clone());
                write_superseded(dir, st);
            }
            st.failed_old.insert(old);
        }
    }
}

fn write_superseded(dir: &Path, st: &mut WriterState) {
    let p = dir.join(SUPERSEDED_NAME);
    let ok = if st.superseded.is_empty() {
        remove_if_exists(&p).is_ok()
    } else {
        let text: String = st.superseded.iter().map(|o| file_key(o) + "\n").collect();
        // 読み戻せない大きさは書かない (書けなかったのと同じ扱い: 元を消さない)
        text.len() as u64 <= MAX_SUPERSEDED_BYTES && write_atomic(&p, text.as_bytes()).is_ok()
    };
    st.superseded_dirty = !ok;
}

/// 消せなかったファイルを消し直し、移しの済んだフォルダを片付ける
fn retry_pending(dir: &Path, st: &mut WriterState) {
    st.failed_removes
        .retain(|id| !matches!(remove_if_exists(&doc_file(dir, *id)), Ok(())));
    // 印を付けられた (または消せた) ものは、`superseded` から外す。書けていなければ書き直す
    let before = st.superseded.len();
    st.superseded.retain(|p| remove_migrated(p).is_err());
    if st.superseded.len() != before || st.superseded_dirty {
        write_superseded(dir, st);
    }
    // 元の消し直し (`superseded` を書けていない間は、元を消さない)
    if !st.superseded_dirty {
        st.failed_old.retain(|p| {
            let gone = remove_if_exists(p).is_ok();
            if gone {
                let _ = remove_if_exists(&done_marker(p));
            }
            !gone
        });
    }
    if let Some(g) = st.failed_layout.take() {
        if write_atomic(&dir.join(LAYOUT_NAME), encode_layout(&g).as_bytes()).is_err() {
            st.failed_layout = Some(g);
        }
    }
    let held = std::mem::take(&mut st.held);
    st.held = held.into_iter().filter_map(Claimed::try_close).collect();
}

/// ファイルを消す (無ければ消せたことにする)
fn remove_if_exists(p: &Path) -> io::Result<()> {
    match fs::remove_file(p) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn run_job(dir: &Path, done: &mpsc::Sender<WriteResult>, st: &mut WriterState, job: Job) {
    match job {
        Job::Write(r, gen) => {
            st.failed_removes.remove(&r.doc_id);
            let ok = write_atomic(&doc_file(dir, r.doc_id), &encode(&r)).is_ok();
            let _ = done.send((r.doc_id, gen, ok));
        }
        Job::WriteThenRemove(r, gen, old) => {
            st.failed_removes.remove(&r.doc_id);
            let ok = write_atomic(&doc_file(dir, r.doc_id), &encode(&r)).is_ok();
            if ok {
                if st.superseded_dirty {
                    // 元を見分ける記録をまだ書けていない: 元は後で消す
                    st.failed_old.insert(old);
                } else {
                    // 消せなかったら、印を付けて (次の起動で一覧に出さない)、時間を置いて消し直す
                    retire(dir, st, old);
                }
            }
            let _ = done.send((r.doc_id, gen, ok));
        }
        Job::Remove(id) => {
            if remove_if_exists(&doc_file(dir, id)).is_err() {
                st.failed_removes.insert(id);
            }
        }
        Job::Layout(g) => {
            st.failed_layout = None;
            if write_atomic(&dir.join(LAYOUT_NAME), encode_layout(&g).as_bytes()).is_err() {
                st.failed_layout = Some(g);
            }
        }
        Job::RetireOrigin(old) => retire(dir, st, old),
        Job::Supersede(list) => {
            for old in list {
                retire(dir, st, old);
            }
        }
        Job::Close(c) => st.held.push(c),
        #[cfg(test)]
        Job::Flush(tx) => {
            retry_pending(dir, st);
            let _ = tx.send(());
            return;
        }
    }
    retry_pending(dir, st);
}

/// 書き込みのスレッドが、仕事が無くても消し直し・片付けを試す間隔
const WRITER_RETRY: std::time::Duration = std::time::Duration::from_secs(5);

enum Writer {
    Thread {
        tx: mpsc::Sender<Job>,
        handle: std::thread::JoinHandle<()>,
    },
    /// その場で書く (テスト用・スレッドを作れなかったとき)
    Sync,
}

/// このプロセスの退避のフォルダ
pub struct Session {
    dir: PathBuf,
    lock: Option<File>,
    writer: Writer,
    /// 文書を書いた結果の送り口 (その場で書くときに使う) と受け口
    done_tx: mpsc::Sender<WriteResult>,
    done_rx: mpsc::Receiver<WriteResult>,
    /// 書き込みの仕事が持ち越す状態 (スレッドと、その場で書くときで共有する)
    state: std::sync::Arc<std::sync::Mutex<WriterState>>,
}

impl Session {
    /// 自分のフォルダを作って握る。書き込みはスレッドで行う
    pub fn create(root: &Path) -> io::Result<Session> {
        Self::create_with(root, true)
    }

    /// 書き込みをその場で行う (テスト用)
    #[cfg(test)]
    pub fn create_sync(root: &Path) -> io::Result<Session> {
        Self::create_with(root, false)
    }

    fn create_with(root: &Path, thread: bool) -> io::Result<Session> {
        fs::create_dir_all(root)?;
        let pid = std::process::id();
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let mut last = io::Error::new(io::ErrorKind::Other, "退避のフォルダを作れない");
        for n in 0..8 {
            let dir = root.join(format!("{pid}-{ms}-{n}-{SESSION_TAG}"));
            if let Err(e) = fs::create_dir(&dir) {
                last = e;
                continue;
            }
            match open_lock(&dir.join(LOCK_NAME), true) {
                Ok(lock) => {
                    let (done_tx, done_rx) = mpsc::channel();
                    let state = std::sync::Arc::new(std::sync::Mutex::new(WriterState::default()));
                    let writer = if thread {
                        let (tx, rx) = mpsc::channel::<Job>();
                        let d = dir.clone();
                        let done = done_tx.clone();
                        let st = state.clone();
                        match std::thread::Builder::new()
                            .name("recovery-writer".into())
                            .spawn(move || loop {
                                let job = rx.recv_timeout(WRITER_RETRY);
                                let mut g = st.lock().unwrap_or_else(|e| e.into_inner());
                                match job {
                                    Ok(job) => run_job(&d, &done, &mut g, job),
                                    Err(mpsc::RecvTimeoutError::Timeout) => retry_pending(&d, &mut g),
                                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                                }
                            }) {
                            Ok(handle) => Writer::Thread { tx, handle },
                            Err(_) => Writer::Sync,
                        }
                    } else {
                        Writer::Sync
                    };
                    return Ok(Session {
                        dir,
                        lock: Some(lock),
                        writer,
                        done_tx,
                        done_rx,
                        state,
                    });
                }
                Err(e) => {
                    last = e;
                    let _ = fs::remove_dir(&dir);
                }
            }
        }
        Err(last)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn send(&self, job: Job) {
        let job = match &self.writer {
            Writer::Thread { tx, .. } => match tx.send(job) {
                Ok(()) => return,
                Err(mpsc::SendError(job)) => job,
            },
            Writer::Sync => job,
        };
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        run_job(&self.dir, &self.done_tx, &mut g, job);
    }

    /// 文書を書く。結果は `poll_results` で受け取る
    pub fn write_doc(&self, r: Record, gen: u64) {
        self.send(Job::Write(Box::new(r), gen));
    }

    /// 復元した文書を自分のフォルダへ書き、書けたら元の退避のファイルを消す
    /// (間で落ちても、どちらかが必ず残る。両方が残ったときは、次の起動で `restored_from` から
    /// 元のほうを見分けて消す)。結果は `poll_results` で受け取る
    pub fn write_restored(&self, r: Record, gen: u64, old: PathBuf) {
        self.send(Job::WriteThenRemove(Box::new(r), gen, old));
    }

    pub fn remove_doc(&self, id: u64) {
        self.send(Job::Remove(id));
    }

    /// 復元した文書を保存した・閉じたときに、まだ移せていない元の退避のファイルを片付ける
    pub fn retire_origin(&self, old: PathBuf) {
        self.send(Job::RetireOrigin(old));
    }

    /// 起動時の走査で片付けられなかった、移し終えた元 (`claim_orphans_full` が返す)
    pub fn supersede(&self, list: Vec<PathBuf>) {
        if !list.is_empty() {
            self.send(Job::Supersede(list));
        }
    }

    pub fn write_layout(&self, groups: Vec<Vec<u64>>) {
        self.send(Job::Layout(groups));
    }

    /// 握った (終わったプロセスの) フォルダを、ここまでの仕事が済んでから片付ける
    /// (UI のスレッドで待たない)
    pub fn close_claimed(&self, c: Claimed) {
        self.send(Job::Close(c));
    }

    /// 済んだ書き込みの結果
    pub fn poll_results(&self) -> Vec<WriteResult> {
        self.done_rx.try_iter().collect()
    }

    /// ここまでに頼んだ仕事が済むまで待つ
    #[cfg(test)]
    pub fn flush(&self) {
        if let Writer::Thread { tx, .. } = &self.writer {
            let (ftx, frx) = mpsc::channel();
            if tx.send(Job::Flush(ftx)).is_ok() {
                let _ = frx.recv();
            }
        }
    }

    /// 終わる。頼んだ仕事を済ませてから、`remove` なら自分のフォルダを消す (握ったまま中身を
    /// 消してから放す)。消さないときは、握りを放すだけ (次の起動で復元の一覧に出る)
    pub fn finish(mut self, remove: bool) {
        if let Writer::Thread { tx, handle } = std::mem::replace(&mut self.writer, Writer::Sync) {
            drop(tx);
            let _ = handle.join();
        }
        // 移しの済んでいないフォルダは、握りを放すだけ (次の起動で `restored_from` から見分ける)
        if let Ok(mut g) = self.state.lock() {
            retry_pending(&self.dir, &mut g);
            for c in std::mem::take(&mut g.held) {
                c.release();
            }
        }
        let Some(lock) = self.lock.take() else {
            return;
        };
        if remove {
            for p in fs::read_dir(&self.dir)
                .map(|rd| rd.flatten().map(|e| e.path()).collect::<Vec<_>>())
                .unwrap_or_default()
            {
                if is_doc_file(&p) {
                    let _ = fs::remove_file(p);
                }
            }
            // `superseded` は、その元が残っている間は残る (`cleanup_held`)
            cleanup_held(&self.dir, lock);
        }
    }
}

/// 元のファイルの今の状態 (退避した時点と比べて)
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DiskState {
    /// 変わっていない (または、元のファイルが無い文書)
    Same,
    /// ほかで書き換えられた (または、退避の時点では無かったファイルができた)
    Changed,
    /// 元のファイルが見つからない
    Missing,
}

fn disk_state(r: &Record) -> DiskState {
    let Some(p) = &r.path else {
        return DiskState::Same;
    };
    match (&r.fingerprint, fileio::fingerprint(p)) {
        (_, None) if r.fingerprint.is_some() => DiskState::Missing,
        (None, None) => DiskState::Same,
        (Some(a), Some(b)) if *a == b => DiskState::Same,
        // 属性だけ違う (ネットワークドライブでは、同じファイルでも違う値で返ることがある):
        // 内容の要約を知っていれば、内容で比べる
        (Some(a), Some(_)) if fileio::same_content(p, a) => DiskState::Same,
        _ => DiskState::Changed,
    }
}

/// 終わったプロセスの退避分の文書 1 つ
pub struct Found {
    pub file: PathBuf,
    pub rec: Record,
    pub disk: DiskState,
    /// 本文の文字数 (一覧に出す。描くたびに数えない)
    pub chars: usize,
}

/// 握った (持ち主が終わっている) 退避のフォルダ
pub struct Claimed {
    dir: PathBuf,
    lock: Option<File>,
    /// 復元に取り出した文書の元のファイル。移しが済む (元が消える) まで、片付けで握りを放さない
    migrating: Vec<PathBuf>,
    pub docs: Vec<Found>,
    /// ウィンドウごとの文書の id の並び
    pub layout: Vec<Vec<u64>>,
}

impl Claimed {
    #[cfg(test)]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 文書 `file` を一覧から外して返す (ファイルはまだ消さない)
    pub fn take(&mut self, file: &Path) -> Option<Found> {
        let i = self.docs.iter().position(|f| f.file == file)?;
        let f = self.docs.remove(i);
        self.migrating.push(f.file.clone());
        Some(f)
    }

    /// 文書 `file` を破棄する (ファイルを消す)。この中に無ければ `Ok(false)`。
    /// 消せなかったときは一覧に残して `Err`
    pub fn discard(&mut self, file: &Path) -> io::Result<bool> {
        let Some(i) = self.docs.iter().position(|f| f.file == file) else {
            return Ok(false);
        };
        match fs::remove_file(file) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        self.docs.remove(i);
        Ok(true)
    }

    /// 片付ける。退避のファイルが残っていなければフォルダごと消す (残っていれば握りを放すだけ)。
    /// 復元した文書の元のファイルは、書き込みのスレッドが消すので、それより後に呼ぶこと
    /// (`Session::close_claimed`)
    pub fn close(mut self) {
        if let Some(lock) = self.lock.take() {
            cleanup_held(&self.dir, lock);
        }
    }

    /// 文書をすべて一覧から外して返す (すべて復元)。移しが済むまで握るよう覚える
    pub fn take_all(&mut self) -> Vec<Found> {
        let docs = std::mem::take(&mut self.docs);
        self.migrating.extend(docs.iter().map(|f| f.file.clone()));
        docs
    }

    /// 移しが済んでいれば片付けて `None`。済んでいなければ握ったまま返す
    fn try_close(self) -> Option<Claimed> {
        // 元が消えたか、消せなくても印が付いていれば、移しは済んだ
        if self.migrating.iter().any(|p| {
            !surely_absent(p) && !marked(p)
        }) {
            Some(self)
        } else {
            self.close();
            None
        }
    }

    /// 何も消さずに握りを放す
    fn release(mut self) {
        drop(self.lock.take());
    }
}

/// 読めない退避のファイルの置き場 (`root\broken`)。一覧には出さず、消さずに残す
const BROKEN_DIR: &str = "broken";

/// 退避のファイルを読む。上限より大きいファイルは読まずに `None`
fn read_limited(p: &Path) -> io::Result<Option<Vec<u8>>> {
    if fs::metadata(p)?.len() > MAX_FILE_BYTES {
        return Ok(None);
    }
    fs::read(p).map(Some)
}

/// 見出しだけを読む (本文は読まない)。`restored_from` を集めるのに使う
fn read_header(p: &Path) -> Option<String> {
    use std::io::Read;
    let mut f = File::open(p).ok()?;
    let mut buf = vec![0u8; MAX_HEADER_BYTES];
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(_) => return None,
        }
        if let Some(end) = buf[..n].windows(2).position(|w| w == b"\n\n") {
            return String::from_utf8(buf[..end].to_vec()).ok();
        }
    }
    None
}

/// `root` の下のすべての退避のファイル (動いているプロセスの分も) の `restored_from`。
/// 復元して移し終えたのに、元のファイルを消す前に落ちた文書を見分ける
/// 移し終えた元の一覧。`listed` は、どこかの `superseded` に載っているもの (消えない記録がある)。
/// `uncertain` は、読めない `superseded` があった (中身が分からない)
struct Migrated {
    keys: std::collections::HashSet<String>,
    listed: std::collections::HashSet<String>,
    uncertain: bool,
}

fn migrated_keys(root: &Path) -> Migrated {
    let mut keys = std::collections::HashSet::new();
    let mut listed = std::collections::HashSet::new();
    let mut uncertain = false;
    let Ok(rd) = fs::read_dir(root) else {
        return Migrated { keys, listed, uncertain: true };
    };
    for e in rd.flatten() {
        let d = e.path();
        if !d.is_dir() || !is_session_name(&e.file_name()) {
            continue;
        }
        match read_superseded(&d) {
            Ok(l) => listed.extend(l),
            Err(()) => uncertain = true,
        }
        let Ok(files) = fs::read_dir(&d) else {
            continue;
        };
        for p in files.flatten().map(|e| e.path()).filter(|p| is_doc_file(p)) {
            let Some(h) = read_header(&p) else {
                continue;
            };
            if !h.lines().any(|l| l.strip_prefix("from=").is_some_and(|v| !v.is_empty())) {
                continue;
            }
            // 移した先が本文まで正しく読めるときだけ、元を移し終えたとみなす
            // (見出しだけ正しくて本文の欠けた先を根拠に、元を消さない)
            if let Ok(Some(b)) = read_limited(&p) {
                if let Ok(Record {
                    restored_from: Some(k),
                    ..
                }) = decode(&b)
                {
                    keys.insert(k);
                }
            }
        }
    }
    keys.extend(listed.iter().cloned());
    Migrated { keys, listed, uncertain }
}

/// 読めない (形が壊れている) 退避のファイルを、一覧に出さない置き場へ移す (消さない)
fn set_aside(root: &Path, p: &Path) {
    let dest = root.join(BROKEN_DIR);
    let _ = fs::create_dir_all(&dest);
    let name = file_key(p).replace('/', "-");
    if fs::rename(p, dest.join(&name)).is_err() {
        // 移せなければ、そのまま残す (次の起動でまた試す)
    }
}

/// 退避のフォルダの中の文書を読む。読めない (開けない) ファイルは残して次の起動で読み直す。
/// 形が壊れているファイルは `root\broken` へ移す。移し終えた (復元済みの) ファイルは消す
fn read_docs(
    root: &Path,
    dir: &Path,
    migrated: &std::collections::HashSet<String>,
    unresolved: &mut Vec<PathBuf>,
) -> Vec<Found> {
    let mut docs = Vec::new();
    let Ok(rd) = fs::read_dir(dir) else {
        return docs;
    };
    let entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    // 退避のファイルの無い印 (消し終えた後に残ったもの) は消す
    for m in entries
        .iter()
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(is_done_name))
    {
        if surely_absent(&m.with_extension(DOC_EXT)) && surely_absent(&m.with_extension(OLD_DOC_EXT)) {
            let _ = fs::remove_file(m);
        }
    }
    for p in entries.into_iter().filter(|p| is_doc_file(p)) {
        // 移し終えた印がある、または移した先がある: 一覧に出さずに消す (消せなければ印を付ける)
        let mark = mark_state(&p);
        if mark == Some(true) || migrated.contains(&file_key(&p)) {
            if remove_migrated(&p).is_err() {
                // 消すことも印を付けることもできない: 自分のフォルダの `superseded` に残してもらう
                unresolved.push(p);
            }
            continue;
        }
        // 印があるか分からない: 出さずに残す (次の起動で調べ直す)
        if mark.is_none() {
            continue;
        }
        let bytes = match read_limited(&p) {
            Ok(Some(b)) => b,
            // 大きすぎる: 読まずに置き場へ
            Ok(None) => {
                set_aside(root, &p);
                continue;
            }
            // 開けない (一時的かもしれない): 残して次の起動で読み直す
            Err(_) => continue,
        };
        match decode(&bytes) {
            Ok(rec) => {
                let disk = disk_state(&rec);
                let chars = rec.text.chars().count();
                docs.push(Found {
                    file: p,
                    rec,
                    disk,
                    chars,
                });
            }
            Err(_) => set_aside(root, &p),
        }
    }
    docs
}

/// `lock` の無いフォルダを、終わったプロセスの分とみなすまでの秒数 (作っている途中の
/// フォルダを取らないよう、新しいものには触らない)
const LOCKLESS_GRACE_SECS: u64 = 60;

fn lockless_is_stale(dir: &Path) -> bool {
    fs::metadata(dir)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|d| d.as_secs() >= LOCKLESS_GRACE_SECS)
}

/// `root` の下の、持ち主の終わった退避のフォルダを握って読む (自分の `own` は除く)。
/// 動いているプロセスの分には触らない。文書の無いフォルダは片付ける。
/// 本文をすべて読むので、UI のスレッドではなく別のスレッドで呼ぶ
#[cfg(test)]
pub fn claim_orphans(root: &Path, own: &Path) -> Vec<Claimed> {
    claim_orphans_full(root, own).0
}

/// `claim_orphans` と同じ。ほかに、移し終えたのに消すことも印を付けることもできなかった元を返す
/// (自分のフォルダの `superseded` に残すよう `Session::supersede` へ渡す)
pub fn claim_orphans_full(root: &Path, own: &Path) -> (Vec<Claimed>, Vec<PathBuf>) {
    let mut out = Vec::new();
    let mut unresolved = Vec::new();
    let Ok(rd) = fs::read_dir(root) else {
        return (out, unresolved);
    };
    // 先に、持ち主の終わったフォルダをすべて握る。握った後は、ほかのプロセスがその中の文書を
    // 復元して移すことはないので、その後で集めた「移し終えた元」の一覧は古くならない
    let mut held = Vec::new();
    for e in rd.flatten() {
        let dir = e.path();
        // RsEditor の作った名前のフォルダだけ (置き場 `broken` や、利用者が作ったフォルダには触らない)
        if dir == own || !dir.is_dir() || !is_session_name(&e.file_name()) {
            continue;
        }
        let lock_path = dir.join(LOCK_NAME);
        // 開けない (共有違反など) のは、動いているプロセスの分。`lock` の無いフォルダは、
        // 作っている途中かもしれないので、古いものだけを取る
        let lock = match open_lock(&lock_path, false) {
            Ok(l) => l,
            Err(e) if e.kind() == io::ErrorKind::NotFound && lockless_is_stale(&dir) => {
                match open_lock(&lock_path, true) {
                    Ok(l) => l,
                    Err(_) => continue,
                }
            }
            Err(_) => continue,
        };
        held.push((dir, lock));
    }
    let migrated = migrated_keys(root);
    if migrated.uncertain {
        // どれが移し終えた元か分からない: 古い版を出さないよう、今回は何も出さず、何も消さない
        // (握りを放す。次の起動で調べ直す)
        return (out, unresolved);
    }
    for (dir, lock) in held {
        let mut docs = read_docs(root, &dir, &migrated.keys, &mut unresolved);
        if docs.is_empty() {
            cleanup_held(&dir, lock);
            continue;
        }
        let layout = match read_layout(&dir.join(LAYOUT_NAME)) {
            l if l.is_empty() => read_layout(&dir.join(OLD_LAYOUT_NAME)),
            l => l,
        };
        // 並びの順 (並びに無いものは後ろ、その中は退避した順)
        let pos = |id: u64| {
            layout
                .iter()
                .flatten()
                .position(|&x| x == id)
                .unwrap_or(usize::MAX)
        };
        docs.sort_by_key(|f| (pos(f.rec.doc_id), f.rec.saved_at, f.rec.doc_id));
        out.push(Claimed {
            dir,
            lock: Some(lock),
            migrating: Vec::new(),
            docs,
            layout,
        });
    }
    // 片付けられなかった元のうち、どの `superseded` にも載っていないものは、除く根拠が
    // 移した先の文書だけ。その先を一覧から捨てられると根拠が消えるので、記録を書いてもらう
    // この起動では一覧を出さない (握りを放す。次の起動では記録があるので出せる)
    if unresolved.iter().any(|p| !migrated.listed.contains(&file_key(p))) {
        out.clear();
    }
    // 移した元が、消えても印も記録も無く残っている文書は出さない (元のフォルダをほかのプロセスが
    // 握っていて片付けられなかった。ここで捨てられると、元を除く根拠が消える)。ファイルは残す
    for c in &mut out {
        c.docs.retain(|f| {
            f.rec.restored_from.as_deref().is_none_or(|k| {
                let a = key_path(root, k);
                surely_absent(&a) || marked(&a) || migrated.listed.contains(k)
            })
        });
    }
    out.retain(|c| !c.docs.is_empty());
    // 古い退避分から
    out.sort_by_key(|c| c.docs.iter().map(|f| f.rec.saved_at).min().unwrap_or(0));
    (out, unresolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tmp(PathBuf);
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    impl Tmp {
        fn new() -> Self {
            let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let d = std::env::temp_dir().join(format!("rs_editor_rec_{}_{}", std::process::id(), n));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            Tmp(d)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn rec(id: u64, text: &str) -> Record {
        Record {
            doc_id: id,
            title: format!("無題 {id}"),
            path: None,
            untitled_no: id as usize,
            enc: Enc::Utf8,
            eol: Eol::CrLf,
            lossy_load: false,
            mixed_eol: false,
            fingerprint: None,
            plain_digest: None,
            disk_unverified: false,
            markdown: false,
            protect_pending: false,
            json_edit: None,
            restored_from: None,
            cursor: 0,
            saved_at: 1000 + id,
            text: text.into(),
        }
    }

    fn docs_in(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| is_doc_name(n))
            .collect();
        v.sort();
        v
    }

    /// `protect_pending` の印: 書いて読める。印の無い前の版の退避は false
    #[test]
    fn protect_pending_round_trip_and_old_format() {
        let r = Record { protect_pending: true, ..rec(1, "x") };
        assert!(decode(&encode(&r)).unwrap().protect_pending);
        let s = String::from_utf8(encode(&rec(1, "x"))).unwrap();
        assert!(s.contains("\npending=0\n"));
        let old = s.replace("pending=0\n", "");
        assert!(!decode(old.as_bytes()).unwrap().protect_pending);
        // 不正な値 (2・空) は受け付けない
        for bad in ["pending=2\n", "pending=\n"] {
            let s2 = s.replace("pending=0\n", bad);
            assert!(decode(s2.as_bytes()).is_err(), "{bad}");
        }
    }

    /// `markdown` の印: 書いて読める。印の無い前の版の退避は Markdown でない
    #[test]
    fn markdown_flag_round_trip_and_old_format() {
        let r = Record { markdown: true, ..rec(1, "# x") };
        assert!(decode(&encode(&r)).unwrap().markdown);
        let plain = encode(&rec(2, "y"));
        let s = String::from_utf8(plain).unwrap();
        assert!(s.contains("\nmarkdown=0\n"));
        let old = s.replace("markdown=0\n", "");
        let back = decode(old.as_bytes()).unwrap();
        assert!(!back.markdown);
        assert_eq!(back.text, "y");
    }

    /// JSON のツリーの入力欄の内容: 書いて読める (改行・「:」・日本語も)。印の無い前の版の退避・読めない印は、入力欄なし
    #[test]
    fn json_edit_round_trip_and_old_format() {
        let e = PendingSnap { byte: 12, field: Field::Key, raw: true, stale: false, buf: "a:b\n日本語\"".into() };
        let r = Record { json_edit: Some(e.clone()), ..rec(1, "{}") };
        assert_eq!(decode(&encode(&r)).unwrap().json_edit, Some(e));
        let s = String::from_utf8(encode(&rec(2, "y"))).unwrap();
        assert!(s.contains("\njedit=\n"));
        let old = s.replace("jedit=\n", "");
        assert_eq!(decode(old.as_bytes()).unwrap().json_edit, None);
        let bad = s.replace("jedit=\n", "jedit=x:y\n");
        assert_eq!(decode(bad.as_bytes()).unwrap().json_edit, None, "本文は復元できる");
    }

    #[test]
    fn encode_decode_roundtrip() {
        let t = Tmp::new();
        let p = t.0.join("a b\u{3042}.txt");
        fs::write(&p, b"x").unwrap();
        let fp = fileio::fingerprint_digested(&p).unwrap();
        let encs = [
            Enc::Utf8,
            Enc::Utf8Bom,
            Enc::Utf16Le,
            Enc::Utf16Be,
            Enc::Utf16LeNoBom,
            Enc::Utf16BeNoBom,
            Enc::Legacy(encoding_rs::SHIFT_JIS),
            Enc::Legacy(encoding_rs::EUC_KR),
        ];
        for (i, enc) in encs.into_iter().enumerate() {
            for eol in [Eol::Lf, Eol::CrLf, Eol::Cr] {
                let r = Record {
                    doc_id: 7,
                    title: "a\nb".into(),
                    path: Some(p.clone()),
                    untitled_no: 0,
                    enc,
                    eol,
                    lossy_load: i % 2 == 0,
                    mixed_eol: i % 3 == 0,
                    fingerprint: Some(fp.clone()),
                    plain_digest: Some(u64::MAX - 1),
                    disk_unverified: i % 2 == 1,
                    markdown: false,
                    protect_pending: false,
                    json_edit: None,
                    restored_from: Some("123-4-0/doc-5.txt".into()),
                    cursor: 3,
                    saved_at: 42,
                    text: "本文\n\n二行目\r\n=x".into(),
                };
                let back = decode(&encode(&r)).unwrap();
                assert_eq!(back.title, "a b");
                assert_eq!(back, Record { title: "a b".into(), ..r });
                assert_eq!(back.fingerprint.unwrap().to_record(), fp.to_record());
            }
        }
        // 元のファイルの無い文書
        let r = rec(1, "");
        assert_eq!(decode(&encode(&r)).unwrap(), r);
    }

    #[cfg(windows)]
    #[test]
    fn path_with_unpaired_surrogate_survives() {
        use std::os::windows::ffi::OsStringExt;
        let p = PathBuf::from(std::ffi::OsString::from_wide(&[0x44, 0x3A, 0x5C, 0xD800, 0x61]));
        let r = Record {
            path: Some(p.clone()),
            ..rec(1, "x")
        };
        assert_eq!(decode(&encode(&r)).unwrap().path, Some(p));
    }

    #[test]
    fn broken_data_is_rejected() {
        let good = encode(&rec(1, "hello"));
        // 途中で切れている (書きかけ)
        assert!(decode(&good[..good.len() - 1]).is_err());
        // 本文が長すぎる
        let mut long = good.clone();
        long.push(b'x');
        assert!(decode(&long).is_err());
        // 見出しが違う
        assert!(decode(b"hello\n\nworld").is_err());
        assert!(decode(b"").is_err());
        // 値が壊れている
        let s = String::from_utf8(good.clone()).unwrap();
        assert!(decode(s.replace("enc=utf8", "enc=nope").as_bytes()).is_err());
        assert!(decode(s.replace("eol=crlf", "eol=?").as_bytes()).is_err());
        assert!(decode(s.replace("lossy=0", "lossy=2").as_bytes()).is_err());
        // 本文が UTF-8 でない
        let mut bad = encode(&rec(1, "ab"));
        let n = bad.len();
        bad[n - 1] = 0xFF;
        assert!(decode(&bad).is_err());
    }

    #[test]
    fn session_writes_and_removes() {
        for thread in [false, true] {
            let t = Tmp::new();
            let s = Session::create_with(&t.0, thread).unwrap();
            s.write_doc(rec(1, "one"), 0);
            s.write_doc(rec(2, "two"), 0);
            s.write_doc(rec(1, "one v2"), 0);
            s.write_layout(vec![vec![2, 1]]);
            s.flush();
            assert_eq!(docs_in(s.dir()), vec!["doc-1.txt", "doc-2.txt"]);
            let back = decode(&fs::read(s.dir().join("doc-1.txt")).unwrap()).unwrap();
            assert_eq!(back.text, "one v2");
            assert_eq!(
                decode_layout(&fs::read_to_string(s.dir().join(LAYOUT_NAME)).unwrap()),
                vec![vec![2, 1]]
            );
            // 一時ファイルは残らない
            assert!(!fs::read_dir(s.dir())
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().contains(TMP_MARK)));
            s.remove_doc(1);
            s.flush();
            assert_eq!(docs_in(s.dir()), vec!["doc-2.txt"]);
            let dir = s.dir().to_path_buf();
            s.finish(true);
            assert!(!dir.exists());
        }
    }

    #[test]
    fn finish_without_remove_leaves_files_for_next_start() {
        let t = Tmp::new();
        let s = Session::create(&t.0).unwrap();
        s.write_doc(rec(1, "keep"), 0);
        let dir = s.dir().to_path_buf();
        s.finish(false);
        assert_eq!(docs_in(&dir), vec!["doc-1.txt"]);
        // 次の起動では、終わったプロセスの分として見える
        let me = Session::create_sync(&t.0).unwrap();
        let found = claim_orphans(&t.0, me.dir());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].docs[0].rec.text, "keep");
    }

    #[cfg(windows)]
    #[test]
    fn running_process_is_not_claimed() {
        let t = Tmp::new();
        // 動いているプロセスの分 (握りを放していない)
        let other = Session::create_sync(&t.0).unwrap();
        other.write_doc(rec(1, "alive"), 0);
        let me = Session::create_sync(&t.0).unwrap();
        assert!(claim_orphans(&t.0, me.dir()).is_empty());
        // 自分のフォルダも出さない
        me.write_doc(rec(5, "mine"), 0);
        assert!(claim_orphans(&t.0, me.dir()).is_empty());
        assert!(other.dir().join("doc-1.txt").exists());
        // 終わったら出る
        let odir = other.dir().to_path_buf();
        other.finish(false);
        let found = claim_orphans(&t.0, me.dir());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].dir(), odir);
    }

    #[cfg(windows)]
    #[test]
    fn claimed_session_cannot_be_claimed_twice() {
        let t = Tmp::new();
        let dead = Session::create_sync(&t.0).unwrap();
        dead.write_doc(rec(1, "x"), 0);
        dead.finish(false);
        let a = Session::create_sync(&t.0).unwrap();
        let b = Session::create_sync(&t.0).unwrap();
        let first = claim_orphans(&t.0, a.dir());
        assert_eq!(first.len(), 1);
        // 握っている間は、ほかのプロセスには出ない
        assert!(claim_orphans(&t.0, b.dir()).is_empty());
        // 「あとで」(握りを放すだけ) なら、また出る
        for c in first {
            c.close();
        }
        assert_eq!(claim_orphans(&t.0, b.dir()).len(), 1);
    }

    #[test]
    fn broken_and_temp_files_are_not_listed() {
        let t = Tmp::new();
        let dead = Session::create_sync(&t.0).unwrap();
        dead.write_doc(rec(1, "good"), 0);
        let dir = dead.dir().to_path_buf();
        dead.finish(false);
        fs::write(dir.join("doc-2.txt"), b"garbage").unwrap();
        let mut half = encode(&rec(3, "half written"));
        half.truncate(half.len() - 3);
        fs::write(dir.join("doc-3.txt"), &half).unwrap();
        fs::write(dir.join("doc-4~tmp.txt"), encode(&rec(4, "tmp"))).unwrap();
        let me = Session::create_sync(&t.0).unwrap();
        let found = claim_orphans(&t.0, me.dir());
        assert_eq!(found.len(), 1);
        let texts: Vec<&str> = found[0].docs.iter().map(|f| f.rec.text.as_str()).collect();
        assert_eq!(texts, vec!["good"]);
    }

    /// フォルダの更新時刻を古くする (Windows)
    #[cfg(windows)]
    fn age_dir(dir: &Path) {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        let f = fs::OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(dir)
            .unwrap();
        f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
            .unwrap();
    }

    #[test]
    fn only_broken_files_cleans_the_folder_and_keeps_them_aside() {
        let t = Tmp::new();
        let dead = Session::create_sync(&t.0).unwrap();
        let dir = dead.dir().to_path_buf();
        dead.finish(false);
        fs::write(dir.join("doc-2.txt"), b"garbage").unwrap();
        let me = Session::create_sync(&t.0).unwrap();
        assert!(claim_orphans(&t.0, me.dir()).is_empty());
        assert!(!dir.exists());
        // 壊れたファイルは消さずに、一覧に出ない置き場へ移す
        let aside: Vec<_> = fs::read_dir(t.0.join(BROKEN_DIR)).unwrap().flatten().collect();
        assert_eq!(aside.len(), 1);
        assert_eq!(fs::read(aside[0].path()).unwrap(), b"garbage");
        // 置き場はフォルダとして扱わない
        assert!(claim_orphans(&t.0, me.dir()).is_empty());
        assert!(t.0.join(BROKEN_DIR).exists());
    }

    /// `lock` の無いフォルダは、作っている途中かもしれないので、新しいうちは触らない
    #[cfg(windows)]
    #[test]
    fn lockless_folder_is_left_alone_while_young() {
        let t = Tmp::new();
        let me = Session::create_sync(&t.0).unwrap();
        let young = t.0.join("123-0-0");
        fs::create_dir(&young).unwrap();
        fs::write(young.join("doc-1.txt"), encode(&rec(1, "x"))).unwrap();
        assert!(claim_orphans(&t.0, me.dir()).is_empty());
        assert!(young.join("doc-1.txt").exists());
        assert!(!young.join(LOCK_NAME).exists(), "lock を作らない");
        // 古くなったら、終わったプロセスの分として取る
        age_dir(&young);
        let found = claim_orphans(&t.0, me.dir());
        assert_eq!(found.len(), 1);
        // 中身の無い古いフォルダは片付ける
        let empty = t.0.join("456-0-0");
        fs::create_dir(&empty).unwrap();
        age_dir(&empty);
        assert!(claim_orphans(&t.0, me.dir()).is_empty());
        assert!(!empty.exists());
    }

    /// 開けない (一時的に読めない) 退避のファイルは消さずに残し、次の起動で読み直す
    #[cfg(windows)]
    #[test]
    fn unreadable_file_is_kept_for_next_time() {
        use std::os::windows::fs::OpenOptionsExt;
        let t = Tmp::new();
        let dead = Session::create_sync(&t.0).unwrap();
        dead.write_doc(rec(1, "precious"), 0);
        let dir = dead.dir().to_path_buf();
        dead.finish(false);
        let f = dir.join("doc-1.txt");
        let me = Session::create_sync(&t.0).unwrap();
        {
            // 読み取りを共有しないで開いている
            let _busy = fs::OpenOptions::new().read(true).share_mode(0).open(&f).unwrap();
            assert!(claim_orphans(&t.0, me.dir()).is_empty());
        }
        assert!(f.exists());
        let found = claim_orphans(&t.0, me.dir());
        assert_eq!(found[0].docs[0].rec.text, "precious");
    }

    /// 復元して移した後、元のファイルを消す前に落ちた: 次の起動では元のほうを出さずに消す
    #[test]
    fn migrated_original_is_not_listed_twice() {
        let t = Tmp::new();
        let a = Session::create_sync(&t.0).unwrap();
        a.write_doc(rec(1, "original"), 0);
        let orig = a.dir().join("doc-1.txt");
        a.finish(false);
        let b = Session::create_sync(&t.0).unwrap();
        b.write_doc(
            Record {
                restored_from: Some(file_key(&orig)),
                ..rec(9, "original")
            },
            0,
        );
        b.finish(false);
        let me = Session::create_sync(&t.0).unwrap();
        let found = claim_orphans(&t.0, me.dir());
        let ids: Vec<u64> = found.iter().flat_map(|c| c.docs.iter().map(|f| f.rec.doc_id)).collect();
        assert_eq!(ids, vec![9]);
        assert!(!orig.exists());
    }

    #[test]
    fn write_results_are_reported() {
        let t = Tmp::new();
        for thread in [false, true] {
            let s = Session::create_with(&t.0, thread).unwrap();
            s.write_doc(rec(1, "a"), 5);
            fs::create_dir(s.dir().join("doc-2.txt")).unwrap();
            s.write_doc(rec(2, "b"), 6);
            s.flush();
            assert_eq!(s.poll_results(), vec![(1, 5, true), (2, 6, false)]);
            assert!(s.poll_results().is_empty());
            s.finish(true);
        }
    }

    /// 普通の終了では、握ったまま中身を消してから放す
    #[test]
    fn finish_removes_everything() {
        let t = Tmp::new();
        let s = Session::create(&t.0).unwrap();
        s.write_doc(rec(1, "a"), 0);
        s.write_layout(vec![vec![1]]);
        let dir = s.dir().to_path_buf();
        s.finish(true);
        assert!(!dir.exists());
    }

    #[cfg(windows)]
    #[test]
    fn discard_failure_keeps_entry() {
        use std::os::windows::fs::OpenOptionsExt;
        let t = Tmp::new();
        let dead = Session::create_sync(&t.0).unwrap();
        dead.write_doc(rec(1, "x"), 0);
        dead.finish(false);
        let me = Session::create_sync(&t.0).unwrap();
        let mut c = claim_orphans(&t.0, me.dir()).remove(0);
        let f = c.docs[0].file.clone();
        {
            let _busy = fs::OpenOptions::new().read(true).share_mode(0).open(&f).unwrap();
            assert!(c.discard(&f).is_err());
            assert_eq!(c.docs.len(), 1, "消せなければ一覧に残す");
        }
        assert!(c.discard(&f).unwrap());
        assert!(c.docs.is_empty());
    }

    #[test]
    fn discard_and_close() {
        let t = Tmp::new();
        let dead = Session::create_sync(&t.0).unwrap();
        dead.write_doc(rec(1, "a"), 0);
        dead.write_doc(rec(2, "b"), 0);
        dead.write_layout(vec![vec![2], vec![1]]);
        let dir = dead.dir().to_path_buf();
        dead.finish(false);
        let me = Session::create_sync(&t.0).unwrap();
        let mut found = claim_orphans(&t.0, me.dir());
        let mut c = found.remove(0);
        // 並びの順
        assert_eq!(c.docs.iter().map(|f| f.rec.doc_id).collect::<Vec<_>>(), vec![2, 1]);
        assert_eq!(c.layout, vec![vec![2], vec![1]]);
        let f2 = c.docs[0].file.clone();
        assert!(c.discard(&f2).unwrap());
        assert!(!f2.exists());
        assert!(!c.discard(&f2).unwrap());
        // 1 つ残したまま閉じる: フォルダは残る
        c.close();
        assert!(dir.exists());
        let mut found = claim_orphans(&t.0, me.dir());
        let mut c = found.remove(0);
        let f1 = c.docs[0].file.clone();
        // 復元: 自分のフォルダへ書いてから元を消す
        let got = c.take(&f1).unwrap();
        me.write_restored(Record { doc_id: 9, ..got.rec }, 0, got.file);
        me.flush();
        assert!(!f1.exists());
        assert_eq!(docs_in(me.dir()), vec!["doc-9.txt"]);
        c.close();
        assert!(!dir.exists());
    }

    #[test]
    fn restore_keeps_old_file_if_write_fails() {
        let t = Tmp::new();
        let me = Session::create_sync(&t.0).unwrap();
        let old = t.0.join("old.rsr");
        fs::write(&old, b"x").unwrap();
        // 書く先にフォルダがあって書けない
        fs::create_dir(me.dir().join("doc-3.txt")).unwrap();
        me.write_restored(rec(3, "y"), 7, old.clone());
        assert!(old.exists());
        assert_eq!(me.poll_results(), vec![(3, 7, false)], "書けなかったことを知らせる");
    }

    #[test]
    fn disk_state_detects_changes() {
        let t = Tmp::new();
        let p = t.0.join("f.txt");
        fs::write(&p, b"one").unwrap();
        let r = Record {
            path: Some(p.clone()),
            fingerprint: fileio::fingerprint(&p),
            ..rec(1, "x")
        };
        assert_eq!(disk_state(&r), DiskState::Same);
        fs::write(&p, b"changed!").unwrap();
        assert_eq!(disk_state(&r), DiskState::Changed);
        fs::remove_file(&p).unwrap();
        assert_eq!(disk_state(&r), DiskState::Missing);
        // 退避の時点で無かったファイルができた
        let r2 = Record {
            path: Some(p.clone()),
            fingerprint: None,
            ..rec(2, "x")
        };
        assert_eq!(disk_state(&r2), DiskState::Same);
        fs::write(&p, b"new").unwrap();
        assert_eq!(disk_state(&r2), DiskState::Changed);
        assert_eq!(disk_state(&rec(3, "x")), DiskState::Same);
    }

    /// 属性 (更新日時) だけ変わって内容が同じなら、変わっていないものとして扱う。
    /// 内容の要約を知らないときは、これまでどおり属性で判断する
    #[test]
    fn disk_state_ignores_attribute_only_change() {
        let t = Tmp::new();
        let p = t.0.join("f.txt");
        fs::write(&p, b"one").unwrap();
        let digested = Record {
            path: Some(p.clone()),
            fingerprint: fileio::fingerprint_digested(&p),
            ..rec(1, "x")
        };
        let bare = Record {
            path: Some(p.clone()),
            fingerprint: fileio::fingerprint(&p),
            ..rec(2, "x")
        };
        let f = fs::OpenOptions::new().write(true).open(&p).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7);
        f.set_modified(old).unwrap();
        drop(f);
        assert_eq!(disk_state(&digested), DiskState::Same);
        assert_eq!(disk_state(&bare), DiskState::Changed);
        // (大きさも変える: 同じ大きさだと、更新日時の細かさによっては属性が同じに見える)
        fs::write(&p, b"three").unwrap();
        assert_eq!(disk_state(&digested), DiskState::Changed);
    }

    #[test]
    fn layout_roundtrip() {
        let g = vec![vec![3, 1, 2], vec![9]];
        assert_eq!(decode_layout(&encode_layout(&g)), g);
        assert_eq!(decode_layout("x\n\n4 y 5\n"), vec![vec![4, 5]]);
    }

    /// 見出しだけ正しくて本文の欠けた移し先を根拠に、正しい元を消さない
    #[test]
    fn broken_migration_target_does_not_remove_original() {
        let t = Tmp::new();
        let a = Session::create_sync(&t.0).unwrap();
        a.write_doc(rec(1, "original"), 0);
        let orig = a.dir().join("doc-1.txt");
        a.finish(false);
        let b = Session::create_sync(&t.0).unwrap();
        let mut bytes = encode(&Record {
            restored_from: Some(file_key(&orig)),
            ..rec(9, "original text")
        });
        bytes.truncate(bytes.len() - 4);
        fs::write(b.dir().join("doc-9.txt"), bytes).unwrap();
        b.finish(false);
        // 置き場に移したファイルも根拠にしない
        let me = Session::create_sync(&t.0).unwrap();
        let found = claim_orphans(&t.0, me.dir());
        let texts: Vec<&str> = found.iter().flat_map(|c| c.docs.iter().map(|f| f.rec.text.as_str())).collect();
        assert_eq!(texts, vec!["original"]);
        assert!(orig.exists());
        drop(found);
        let found = claim_orphans(&t.0, me.dir());
        assert_eq!(found.iter().map(|c| c.docs.len()).sum::<usize>(), 1);
    }

    /// RsEditor の作った名前でないフォルダ (利用者が作ったものなど) には触らない
    #[cfg(windows)]
    #[test]
    fn foreign_folders_are_left_alone() {
        let t = Tmp::new();
        let me = Session::create_sync(&t.0).unwrap();
        let manual = t.0.join("manual");
        fs::create_dir(&manual).unwrap();
        fs::write(manual.join("note.txt"), b"keep").unwrap();
        age_dir(&manual);
        assert!(claim_orphans(&t.0, me.dir()).is_empty());
        assert!(manual.join("note.txt").exists());
        assert!(!manual.join(LOCK_NAME).exists());
        // 退避のフォルダにある見知らぬファイルも消さない (フォルダは残る)
        let odd = t.0.join("1-2-3");
        fs::create_dir(&odd).unwrap();
        fs::write(odd.join("note.txt"), b"keep").unwrap();
        age_dir(&odd);
        assert!(claim_orphans(&t.0, me.dir()).is_empty());
        assert!(odd.join("note.txt").exists());
        assert!(is_session_name(std::ffi::OsStr::new("12-345-0")));
        assert!(is_session_name(std::ffi::OsStr::new("12-345-0-txt")));
        assert!(!is_session_name(std::ffi::OsStr::new("12-345-0-rsr")));
        assert!(!is_session_name(std::ffi::OsStr::new("12-345-txt")));
        assert!(!is_session_name(std::ffi::OsStr::new("12-345")));
        assert!(!is_session_name(std::ffi::OsStr::new("a-1-2")));
        assert!(!is_session_name(std::ffi::OsStr::new("broken")));
    }

    /// `unverified` の無い古い形: 元のファイルがあって指紋が無ければ、確かめられなかった扱い
    #[test]
    fn old_format_without_unverified_is_treated_safely() {
        let strip = |r: &Record| {
            let s = String::from_utf8(encode(r)).unwrap();
            let s: String = s.split_inclusive('\n').filter(|l| !l.starts_with("unverified=")).collect();
            decode(s.as_bytes()).unwrap()
        };
        let p = PathBuf::from("D:\\x\\a.txt");
        let no_fp = Record { path: Some(p.clone()), ..rec(1, "x") };
        assert!(strip(&no_fp).disk_unverified);
        let t = Tmp::new();
        let f = t.0.join("a.txt");
        fs::write(&f, b"x").unwrap();
        let with_fp = Record { path: Some(f.clone()), fingerprint: fileio::fingerprint(&f), ..rec(1, "x") };
        assert!(!strip(&with_fp).disk_unverified);
        assert!(!strip(&rec(1, "x")).disk_unverified);
    }

    /// 消せなかった退避のファイルは、後で消し直す。同じ文書を書き直したら取り消す
    #[cfg(windows)]
    #[test]
    fn failed_remove_is_retried() {
        use std::os::windows::fs::OpenOptionsExt;
        let t = Tmp::new();
        let s = Session::create(&t.0).unwrap();
        s.write_doc(rec(1, "a"), 0);
        s.write_doc(rec(2, "b"), 0);
        s.flush();
        let f1 = s.dir().join("doc-1.txt");
        let f2 = s.dir().join("doc-2.txt");
        {
            let _b1 = fs::OpenOptions::new().read(true).share_mode(0).open(&f1).unwrap();
            let _b2 = fs::OpenOptions::new().read(true).share_mode(0).open(&f2).unwrap();
            s.remove_doc(1);
            s.remove_doc(2);
            s.flush();
            assert!(f1.exists() && f2.exists());
        }
        // 2 は書き直した (また退避の対象になった): 消し直さない
        s.write_doc(rec(2, "b2"), 1);
        s.flush();
        assert!(!f1.exists(), "消し直した");
        assert!(f2.exists());
        s.finish(true);
    }

    /// 移しに失敗している間は、片付けを頼まれても元のフォルダを握ったまま
    #[test]
    fn close_waits_for_migration() {
        let t = Tmp::new();
        let dead = Session::create_sync(&t.0).unwrap();
        dead.write_doc(rec(1, "x"), 0);
        let ddir = dead.dir().to_path_buf();
        dead.finish(false);
        let me = Session::create_sync(&t.0).unwrap();
        let mut c = claim_orphans(&t.0, me.dir()).remove(0);
        let old = c.docs[0].file.clone();
        let got = c.take(&old).unwrap();
        fs::create_dir(me.dir().join("doc-9.txt")).unwrap();
        me.write_restored(Record { doc_id: 9, ..got.rec.clone() }, 0, old.clone());
        me.close_claimed(c);
        assert!(old.exists());
        let other = Session::create_sync(&t.0).unwrap();
        #[cfg(windows)]
        assert!(claim_orphans(&t.0, other.dir()).is_empty(), "握ったまま");
        fs::remove_dir(me.dir().join("doc-9.txt")).unwrap();
        me.write_restored(Record { doc_id: 9, ..got.rec }, 1, old.clone());
        assert!(!old.exists());
        assert!(!ddir.exists(), "移しが済んだので片付けた");
    }

    /// 復元して移した後に元を消せなかったら、後で消し直す
    #[cfg(windows)]
    #[test]
    fn failed_original_removal_is_retried() {
        use std::os::windows::fs::OpenOptionsExt;
        let t = Tmp::new();
        let old = t.0.join("old.rsr");
        fs::write(&old, b"x").unwrap();
        let s = Session::create(&t.0.join("r")).unwrap();
        {
            let _busy = fs::OpenOptions::new().read(true).share_mode(0).open(&old).unwrap();
            s.write_restored(rec(3, "y"), 0, old.clone());
            s.flush();
            assert!(old.exists());
            assert_eq!(s.poll_results(), vec![(3, 0, true)]);
        }
        s.flush();
        assert!(!old.exists(), "消し直した");
        s.finish(true);
    }

    /// 並びを書けなかったら、後で書き直す
    #[test]
    fn failed_layout_is_retried() {
        let t = Tmp::new();
        let s = Session::create(&t.0).unwrap();
        let lp = s.dir().join(LAYOUT_NAME);
        fs::create_dir(&lp).unwrap();
        s.write_layout(vec![vec![1, 2]]);
        s.flush();
        assert!(lp.is_dir());
        fs::remove_dir(&lp).unwrap();
        s.flush();
        assert_eq!(decode_layout(&fs::read_to_string(&lp).unwrap()), vec![vec![1, 2]]);
        s.finish(true);
    }

    /// 長いパスの文書でも、移した先の見出しを読んで、元を見分ける
    #[cfg(windows)]
    #[test]
    fn long_path_migration_is_detected() {
        let t = Tmp::new();
        let a = Session::create_sync(&t.0).unwrap();
        a.write_doc(rec(1, "original"), 0);
        let orig = a.dir().join("doc-1.txt");
        a.finish(false);
        let long = PathBuf::from(format!("D:/{}", "x".repeat(30000)));
        let b = Session::create_sync(&t.0).unwrap();
        b.write_doc(
            Record {
                path: Some(long),
                restored_from: Some(file_key(&orig)),
                ..rec(9, "original")
            },
            0,
        );
        b.finish(false);
        let me = Session::create_sync(&t.0).unwrap();
        let found = claim_orphans(&t.0, me.dir());
        let ids: Vec<u64> = found.iter().flat_map(|c| c.docs.iter().map(|f| f.rec.doc_id)).collect();
        assert_eq!(ids, vec![9]);
    }

    /// 上限を超える (壊れた巨大な) ファイルは、読み込まずに置き場へ移す
    #[test]
    fn oversized_file_is_set_aside_without_reading() {
        let t = Tmp::new();
        let dead = Session::create_sync(&t.0).unwrap();
        let dir = dead.dir().to_path_buf();
        dead.finish(false);
        let f = File::create(dir.join("doc-5.txt")).unwrap();
        f.set_len(MAX_FILE_BYTES + 1).unwrap();
        drop(f);
        let me = Session::create_sync(&t.0).unwrap();
        assert!(claim_orphans(&t.0, me.dir()).is_empty());
        assert_eq!(fs::read_dir(t.0.join(BROKEN_DIR)).unwrap().count(), 1);
    }

    /// RsEditor の作った名前のファイルだけを扱う (拡張子が同じでも、ほかのファイルには触らない)
    #[test]
    fn only_own_file_names_are_handled() {
        assert!(is_doc_name("doc-12.rsr"));
        assert!(is_doc_name("doc-12.txt"));
        assert!(!is_doc_name("doc-.txt"));
        assert!(!is_doc_name("notes.txt"));
        assert!(!is_doc_name("doc-1a.txt"));
        assert!(!is_doc_name("doc-1~tmp.txt"));
        assert!(!is_doc_name("doc-.rsr"));
        assert!(!is_doc_name("notes.rsr"));
        assert!(!is_doc_name("doc-1a.rsr"));
        let t = Tmp::new();
        let dead = Session::create_sync(&t.0).unwrap();
        let dir = dead.dir().to_path_buf();
        dead.finish(false);
        fs::write(dir.join("notes.txt"), b"mine").unwrap();
        fs::write(dir.join("notes~tmp.txt"), b"mine").unwrap();
        let me = Session::create_sync(&t.0).unwrap();
        assert!(claim_orphans(&t.0, me.dir()).is_empty());
        assert_eq!(fs::read(dir.join("notes.txt")).unwrap(), b"mine");
        assert_eq!(fs::read(dir.join("notes~tmp.txt")).unwrap(), b"mine");
        assert!(!dir.join(LOCK_NAME).exists(), "lock は消した");
        // 自分のフォルダの終了でも消さない
        let s = Session::create_sync(&t.0).unwrap();
        fs::write(s.dir().join("notes.txt"), b"mine").unwrap();
        let sd = s.dir().to_path_buf();
        s.finish(true);
        assert!(sd.join("notes.txt").exists());
    }

    /// 移した後に元を消せないまま終わっても、次の起動で古い版を出さない。
    /// 移した先がさらに復元・保存されて無くなっても同じ
    #[cfg(windows)]
    #[test]
    fn unremovable_original_is_never_offered_again() {
        use std::os::windows::fs::OpenOptionsExt;
        let t = Tmp::new();
        let a = Session::create_sync(&t.0).unwrap();
        a.write_doc(rec(1, "old version"), 0);
        let orig = a.dir().join("doc-1.txt");
        a.finish(false);
        let me = Session::create_sync(&t.0).unwrap();
        let mut c = claim_orphans(&t.0, me.dir()).remove(0);
        let got = c.take(&orig).unwrap();
        let busy = fs::OpenOptions::new().read(true).share_mode(0).open(&orig).unwrap();
        me.write_restored(Record { doc_id: 9, ..got.rec }, 0, orig.clone());
        assert!(orig.exists());
        assert!(done_marker(&orig).exists(), "消せなかったので印を付けた");
        me.close_claimed(c);
        // 移した先を (保存したなどで) 消して終わる
        me.remove_doc(9);
        me.finish(true);
        // 次の起動: 元は消せないままだが、一覧に出さない
        let next = Session::create_sync(&t.0).unwrap();
        assert!(claim_orphans(&t.0, next.dir()).is_empty());
        drop(busy);
        // 消せるようになったら、元も印も消える
        assert!(claim_orphans(&t.0, next.dir()).is_empty());
        assert!(!orig.exists());
        assert!(!done_marker(&orig).exists());
    }

    /// 起動時に、移し終えた元を消せなかったら印を付ける (さらに復元し直しても、古い版を出さない)
    #[cfg(windows)]
    #[test]
    fn unremovable_migrated_original_found_at_scan_gets_marker() {
        use std::os::windows::fs::OpenOptionsExt;
        let t = Tmp::new();
        let a = Session::create_sync(&t.0).unwrap();
        a.write_doc(rec(1, "original"), 0);
        let orig = a.dir().join("doc-1.txt");
        a.finish(false);
        let b = Session::create_sync(&t.0).unwrap();
        b.write_doc(Record { restored_from: Some(file_key(&orig)), ..rec(9, "original") }, 0);
        b.finish(false);
        let me = Session::create_sync(&t.0).unwrap();
        let busy = fs::OpenOptions::new().read(true).share_mode(0).open(&orig).unwrap();
        let mut found = claim_orphans(&t.0, me.dir());
        assert_eq!(found.len(), 1);
        assert!(done_marker(&orig).exists());
        // B を C (自分) へ移し、B は消える。A との対応が消えても、印で A を出さない
        let mut c = found.remove(0);
        let f = c.docs[0].file.clone();
        let got = c.take(&f).unwrap();
        me.write_restored(Record { doc_id: 20, restored_from: Some(file_key(&f)), ..got.rec }, 0, f);
        me.close_claimed(c);
        let other = Session::create_sync(&t.0).unwrap();
        assert!(claim_orphans(&t.0, other.dir()).is_empty());
        drop(busy);
    }

    /// 起動時に、移し終えた元を消すことも印を付けることもできなければ、自分の `superseded` に
    /// 残す。移した先をさらに移して消えても、元を出さない
    #[cfg(windows)]
    #[test]
    fn scan_double_failure_is_recorded_in_superseded() {
        use std::os::windows::fs::OpenOptionsExt;
        let t = Tmp::new();
        let a = Session::create_sync(&t.0).unwrap();
        a.write_doc(rec(1, "original"), 0);
        let orig = a.dir().join("doc-1.txt");
        a.finish(false);
        let b = Session::create_sync(&t.0).unwrap();
        b.write_doc(Record { restored_from: Some(file_key(&orig)), ..rec(9, "original") }, 0);
        b.finish(false);
        let me = Session::create_sync(&t.0).unwrap();
        let busy = fs::OpenOptions::new().read(true).share_mode(0).open(&orig).unwrap();
        fs::create_dir(done_marker(&orig)).unwrap();
        fs::write(done_marker(&orig).join("x"), b"").unwrap();
        let (found, unresolved) = claim_orphans_full(&t.0, me.dir());
        assert_eq!(unresolved, vec![orig.clone()]);
        // 記録がまだ無いので、この起動では一覧を出さない (B を捨てられて根拠が消えないように)
        assert!(found.is_empty());
        me.supersede(unresolved);
        let sup = me.dir().join(SUPERSEDED_NAME);
        assert_eq!(fs::read_to_string(&sup).unwrap().trim(), file_key(&orig));
        // 記録があれば、出す
        let (mut found, unresolved) = claim_orphans_full(&t.0, me.dir());
        assert_eq!(unresolved, vec![orig.clone()]);
        assert_eq!(found.len(), 1);
        let mut c = found.remove(0);
        let f = c.docs[0].file.clone();
        let got = c.take(&f).unwrap();
        me.write_restored(Record { doc_id: 20, restored_from: Some(file_key(&f)), ..got.rec }, 0, f);
        me.close_claimed(c);
        let other = Session::create_sync(&t.0).unwrap();
        assert!(claim_orphans(&t.0, other.dir()).is_empty());
        drop(busy);
    }

    /// 元のフォルダをほかのプロセスが握っていて元を片付けられないとき、移した先は出さない
    #[cfg(windows)]
    #[test]
    fn restored_doc_is_held_while_origin_is_held_by_another_process() {
        let t = Tmp::new();
        let a = Session::create_sync(&t.0).unwrap();
        a.write_doc(rec(1, "original"), 0);
        let orig = a.dir().join("doc-1.txt");
        a.finish(false);
        let b = Session::create_sync(&t.0).unwrap();
        b.write_doc(Record { restored_from: Some(file_key(&orig)), ..rec(9, "original") }, 0);
        let bdir = b.dir().to_path_buf();
        b.finish(false);
        // P が A のフォルダを握る
        let p = Session::create_sync(&t.0).unwrap();
        let held_a = open_lock(&orig.parent().unwrap().join(LOCK_NAME), false).unwrap();
        // Q は B だけを握れる。B は出さず、残す
        let q = Session::create_sync(&t.0).unwrap();
        assert!(claim_orphans(&t.0, q.dir()).is_empty());
        assert!(bdir.join("doc-9.txt").exists());
        drop(held_a);
        // A を握れれば、A を片付けて B を出す
        let found = claim_orphans(&t.0, q.dir());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].docs[0].rec.doc_id, 9);
        assert!(!orig.exists());
        drop(p);
    }

    /// 印があるか調べられない文書は、出さずに残す
    #[test]
    fn unknown_mark_state_keeps_doc_hidden() {
        let t = Tmp::new();
        let a = Session::create_sync(&t.0).unwrap();
        a.write_doc(rec(1, "x"), 0);
        let orig = a.dir().join("doc-1.txt");
        a.finish(false);
        // 調べられない状態は作りにくいので、状態の関数だけを確かめる
        assert_eq!(mark_state(&orig), Some(false));
        fs::write(done_marker(&orig), b"").unwrap();
        assert_eq!(mark_state(&orig), Some(true));
        fs::remove_file(done_marker(&orig)).unwrap();
        fs::create_dir(done_marker(&orig)).unwrap();
        assert_eq!(mark_state(&orig), Some(false));
    }

    /// 読めない `superseded` は、中身が分からないので消さない
    #[test]
    fn unreadable_superseded_is_kept() {
        let t = Tmp::new();
        let d = t.0.join("1-2-3");
        fs::create_dir(&d).unwrap();
        assert_eq!(read_superseded(&d), Ok(Vec::new()));
        let f = File::create(d.join(SUPERSEDED_NAME)).unwrap();
        f.set_len(MAX_SUPERSEDED_BYTES + 1).unwrap();
        drop(f);
        assert_eq!(read_superseded(&d), Err(()));
        // 読めない一覧がある間は、どの文書も出さない (古い版を出さない)
        let a = Session::create_sync(&t.0).unwrap();
        a.write_doc(rec(1, "x"), 0);
        let adir = a.dir().to_path_buf();
        a.finish(false);
        let me = Session::create_sync(&t.0).unwrap();
        assert!(claim_orphans(&t.0, me.dir()).is_empty());
        assert!(adir.join("doc-1.txt").exists());
        fs::remove_file(d.join(SUPERSEDED_NAME)).unwrap();
        assert_eq!(claim_orphans(&t.0, me.dir()).len(), 1);
    }

    /// 壊れた大きな並びのファイルは使わない (本文は一覧に出す)
    #[test]
    fn oversized_layout_is_ignored() {
        let t = Tmp::new();
        let dead = Session::create_sync(&t.0).unwrap();
        dead.write_doc(rec(1, "x"), 0);
        let dir = dead.dir().to_path_buf();
        dead.finish(false);
        let f = File::create(dir.join(LAYOUT_NAME)).unwrap();
        f.set_len(MAX_LAYOUT_BYTES + 1).unwrap();
        drop(f);
        let me = Session::create_sync(&t.0).unwrap();
        let found = claim_orphans(&t.0, me.dir());
        assert_eq!(found[0].docs.len(), 1);
        assert!(found[0].layout.is_empty());
    }

    /// 元を消すことも印を付けることもできなければ、自分のフォルダの `superseded` に残し、
    /// 終了しても、元が残っている間は消さない。走査では、その元を出さない
    #[test]
    fn superseded_list_survives_until_original_is_gone() {
        let t = Tmp::new();
        let a = Session::create_sync(&t.0).unwrap();
        a.write_doc(rec(1, "old"), 0);
        let orig = a.dir().join("doc-1.txt");
        a.finish(false);
        let me = Session::create_sync(&t.0).unwrap();
        let mut c = claim_orphans(&t.0, me.dir()).remove(0);
        c.take(&orig).unwrap();
        // 消せない・印も付けられない状態を、印の場所にフォルダを置き、元の場所もフォルダにして作る
        fs::remove_file(&orig).unwrap();
        fs::create_dir(&orig).unwrap();
        fs::write(orig.join("x"), b"").unwrap();
        fs::create_dir(done_marker(&orig)).unwrap();
        fs::write(done_marker(&orig).join("x"), b"").unwrap();
        me.retire_origin(orig.clone());
        let sup = me.dir().join(SUPERSEDED_NAME);
        assert_eq!(fs::read_to_string(&sup).unwrap().trim(), file_key(&orig));
        me.close_claimed(c);
        let mdir = me.dir().to_path_buf();
        me.finish(true);
        assert!(sup.exists(), "元が残っているので、一覧は残す");
        // 元が無くなれば、次の走査で片付く
        fs::remove_dir_all(&orig).unwrap();
        fs::remove_dir_all(done_marker(&orig)).unwrap();
        let next = Session::create_sync(&t.0).unwrap();
        // 自分のフォルダ (lock の無い新しいフォルダ) なので、古くなるまでは残る
        assert!(claim_orphans(&t.0, next.dir()).is_empty());
        #[cfg(windows)]
        {
            age_dir(&mdir);
            assert!(claim_orphans(&t.0, next.dir()).is_empty());
            assert!(!mdir.exists());
        }
    }

    /// `superseded` に載った元は、走査で出さない
    #[test]
    fn superseded_original_is_not_offered() {
        let t = Tmp::new();
        let a = Session::create_sync(&t.0).unwrap();
        a.write_doc(rec(1, "old"), 0);
        let orig = a.dir().join("doc-1.txt");
        a.finish(false);
        let b = Session::create_sync(&t.0).unwrap();
        fs::write(b.dir().join(SUPERSEDED_NAME), file_key(&orig) + "
").unwrap();
        let me = Session::create_sync(&t.0).unwrap();
        assert!(claim_orphans(&t.0, me.dir()).is_empty());
        assert!(!orig.exists());
        drop(b);
    }

    /// 片付けで消すのは、どちらかの版が実際に作る名前だけ
    #[test]
    fn own_files_are_only_names_either_version_makes() {
        for n in [
            "lock", "layout.txt", "superseded.txt", "doc-7.txt", "layout~tmp.txt", "superseded~tmp.txt",
            "doc-7~tmp.txt", "layout", "superseded", "doc-7.rsr", "layout.tmp", "superseded.tmp",
            "doc-7.rsr.tmp", "doc-7.done",
        ] {
            assert!(is_own_file(Path::new(n)), "{n}");
        }
        for n in ["doc-7.txt.tmp", "doc-7~tmp.rsr", "layout~tmp", "lock.tmp", "notes.txt", "notes~tmp.txt", "layout.txt.tmp"] {
            assert!(!is_own_file(Path::new(n)), "{n}");
        }
    }

    /// いまの版のフォルダは、前の版が自分のフォルダと見なさない名前 (前の版の判定は 3 つの数)
    #[test]
    fn new_session_folders_are_invisible_to_the_old_version() {
        let old_is_session = |s: &str| {
            let parts: Vec<&str> = s.split('-').collect();
            parts.len() == 3 && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        };
        let t = Tmp::new();
        let s = Session::create_sync(&t.0).unwrap();
        let name = s.dir().file_name().unwrap().to_str().unwrap().to_owned();
        assert!(!old_is_session(&name), "{name}");
        assert!(is_session_name(std::ffi::OsStr::new(&name)));
        s.finish(true);
    }

    /// 一時ファイルは、置き換え先と同じ拡張子 (改名で拡張子が変わらない)
    #[test]
    fn temp_names_keep_the_extension() {
        assert_eq!(tmp_name("doc-1.txt"), "doc-1~tmp.txt");
        assert_eq!(tmp_name("layout.txt"), "layout~tmp.txt");
        assert_eq!(tmp_name("lock"), "lock~tmp");
        assert_eq!(untmp_name("doc-1~tmp.txt").as_deref(), Some("doc-1.txt"));
        assert_eq!(untmp_name("superseded~tmp.txt").as_deref(), Some("superseded.txt"));
        assert_eq!(untmp_name("doc-1.txt"), None);
        assert_eq!(untmp_name("notes.txt"), None);
        for name in [LAYOUT_NAME, SUPERSEDED_NAME, "doc-7.txt"] {
            let ext = |n: &str| Path::new(n).extension().map(|e| e.to_owned());
            assert_eq!(ext(&tmp_name(name)), ext(name), "{name}");
        }
    }

    /// 書くのは新しい名前だけ (`.rsr`・拡張子の無い `layout`・`.tmp` を作らない)
    #[test]
    fn writes_only_txt_names() {
        let t = Tmp::new();
        let s = Session::create_sync(&t.0).unwrap();
        s.write_doc(rec(1, "one"), 0);
        s.write_layout(vec![vec![1]]);
        let mut names: Vec<String> = fs::read_dir(s.dir())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["doc-1.txt", "layout.txt", "lock"]);
        s.finish(true);
    }

    /// v1.0.9 までの退避分 (`doc-<id>.rsr`・`layout`・`superseded`・`.tmp`) も、復元の一覧に
    /// 並びのとおり出し、片付けで消す
    #[test]
    fn old_version_files_are_listed_and_cleaned() {
        let t = Tmp::new();
        // 前の版が作る名前 (3 つの数) のフォルダと、落ちたプロセスが残した `lock`
        let dir = old_session_dir(&t.0, "12-345-0");
        fs::write(dir.join("doc-1.rsr"), encode(&rec(1, "one"))).unwrap();
        fs::write(dir.join("doc-2.rsr"), encode(&rec(2, "two"))).unwrap();
        fs::write(dir.join("doc-3.rsr.tmp"), encode(&rec(3, "tmp"))).unwrap();
        fs::write(dir.join("layout"), encode_layout(&[vec![2, 1]])).unwrap();
        fs::write(dir.join("layout.tmp"), b"2").unwrap();
        fs::write(dir.join("superseded"), b"").unwrap();
        let me = Session::create_sync(&t.0).unwrap();
        let mut found = claim_orphans(&t.0, me.dir());
        assert_eq!(found.len(), 1);
        let ids: Vec<u64> = found[0].docs.iter().map(|f| f.rec.doc_id).collect();
        assert_eq!(ids, vec![2, 1], "前の版の layout の並び");
        let mut c = found.remove(0);
        for f in c.docs.iter().map(|f| f.file.clone()).collect::<Vec<_>>() {
            assert!(c.discard(&f).unwrap());
        }
        c.close();
        assert!(!dir.exists(), "前の版の一時ファイル・layout・superseded も片付ける");
    }

    /// 前の版 (v1.0.9 まで) が作る形の、持ち主が終わった退避のフォルダ
    fn old_session_dir(root: &Path, name: &str) -> PathBuf {
        let dir = root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(LOCK_NAME), b"").unwrap();
        dir
    }

    /// 前の版のフォルダどうしで、元を除く根拠が前の版の `superseded` だけでも、元を出さずに片付ける
    #[test]
    fn old_superseded_alone_hides_an_old_origin() {
        let t = Tmp::new();
        let a = old_session_dir(&t.0, "1-1-0");
        fs::write(a.join("doc-1.rsr"), encode(&rec(1, "old original"))).unwrap();
        let b = old_session_dir(&t.0, "2-2-0");
        fs::write(b.join(OLD_SUPERSEDED_NAME), "1-1-0/doc-1.rsr\n").unwrap();
        let me = Session::create_sync(&t.0).unwrap();
        assert!(claim_orphans(&t.0, me.dir()).is_empty(), "移し終えた元は出さない");
        assert!(!a.join("doc-1.rsr").exists(), "移し終えた元を消す");
    }

    /// 前の版の `superseded` に載った元は、移し終えたものとして出さない
    #[test]
    fn old_version_superseded_list_is_read() {
        let t = Tmp::new();
        let a = Session::create_sync(&t.0).unwrap();
        a.write_doc(rec(1, "original"), 0);
        let orig = a.dir().join("doc-1.txt");
        a.finish(false);
        let b = Session::create_sync(&t.0).unwrap();
        let bdir = b.dir().to_path_buf();
        b.finish(false);
        fs::write(bdir.join("doc-9.rsr"), encode(&Record { restored_from: Some(file_key(&orig)), ..rec(9, "moved") })).unwrap();
        fs::write(bdir.join(OLD_SUPERSEDED_NAME), file_key(&orig) + "\n").unwrap();
        let me = Session::create_sync(&t.0).unwrap();
        let found = claim_orphans(&t.0, me.dir());
        let texts: Vec<&str> = found.iter().flat_map(|c| c.docs.iter().map(|f| f.rec.text.as_str())).collect();
        assert_eq!(texts, vec!["moved"]);
        assert!(!orig.exists());
    }
}
