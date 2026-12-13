// Windows 向けビルドのときだけ exe にアイコンとバージョン情報を埋め込む。
// ターゲットの判定はホストの cfg ではなく、実行時の CARGO_CFG_TARGET_OS で行う。
// リリースビルドでは埋め込みの失敗をエラーにして、アイコンやバージョン情報の
// 無い exe を配布してしまわないようにする (デバッグビルドは警告だけ)。

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=build.rs");

    // ヘルプの画像の表は、ターゲットによらず作る
    generate_help_images();

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let release = std::env::var("PROFILE").as_deref() == Ok("release");
    embed_windows_resources(release);
}

/// Windows 以外のホストでは winresource (Windows 専用のビルド依存) が使えない。
#[cfg(not(windows))]
fn embed_windows_resources(release: bool) {
    let msg = "Windows resources (icon/version info) cannot be embedded when cross-compiling from a non-Windows host";
    if release {
        panic!("{msg}");
    }
    println!("cargo:warning={msg}");
}

#[cfg(windows)]
fn embed_windows_resources(release: bool) {
    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/icon.ico");
    res.set("FileDescription", "RsEditor");
    res.set("ProductName", "RsEditor");
    if let Err(e) = res.compile() {
        let msg = format!("failed to embed Windows resources: {e}");
        if release {
            panic!("{msg}");
        }
        println!("cargo:warning={msg}");
    }
}

/// `help/images/` の PNG を exe に埋め込む表 (`OUT_DIR/help_images.rs`) を作る。
/// フォルダが無い・空のときは空の表にする。
fn generate_help_images() {
    use std::fmt::Write as _;
    let manifest = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let dir = manifest.join("help").join("images");
    println!("cargo:rerun-if-changed=help/images");
    let mut files: Vec<String> = Vec::new();
    match std::fs::read_dir(&dir) {
        Ok(rd) => {
            for e in rd {
                let e = e.unwrap_or_else(|err| panic!("{} の読み取りに失敗: {err}", dir.display()));
                let path = e.path();
                let ft = e.file_type().unwrap_or_else(|err| panic!("{} の種類を取得できない: {err}", path.display()));
                let is_png = path.extension().is_some_and(|x| x.eq_ignore_ascii_case("png"));
                if ft.is_file() && is_png {
                    let name = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or_else(|| panic!("{} のファイル名が UTF-8 ではない", path.display()));
                    files.push(name.to_owned());
                }
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => panic!("{} を読めない: {err}", dir.display()),
    }
    files.sort();
    let mut out = String::from("pub static HELP_IMAGES: &[(&str, &[u8])] = &[\n");
    for name in &files {
        let abs = dir.join(name);
        println!("cargo:rerun-if-changed=help/images/{name}");
        let _ = writeln!(out, "    ({:?}, include_bytes!({:?})),", format!("images/{name}"), abs.to_string_lossy());
    }
    out.push_str("];\n");
    let dest = std::path::PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR")).join("help_images.rs");
    std::fs::write(dest, out).expect("write help_images.rs");
}
