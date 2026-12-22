//! ポータブル版からインストーラ版へ移ったときの、関連付けの引き継ぎ (Windows のみ)。
//!
//! 「プログラムから開く」で exe を選ぶと、Windows はその場所をユーザーの登録に残す
//! (`Applications\RsEditor.exe` と、`json_auto_file` のような `<拡張子>_auto_file`)。ポータブル版の
//! フォルダを消しても登録は残り、開けないものが一覧に出続ける。
//! インストーラ版の起動時に、指す先の RsEditor.exe がもう無いものだけを、インストーラ版へ付け替える。
//! 既定のアプリの選択は種類の名前で残っているので、選び直さなくても開けるようになる。
//! アンインストーラは、インストーラ版を指すものを消す (tools\installer.nsi の un.DropChosen)。

use std::ffi::{c_void, OsStr, OsString};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{GetLastError, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND};
use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetFileAttributesW, INVALID_FILE_ATTRIBUTES};
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNF_IDLIST};

const EXE: &str = "RsEditor.exe";
const COMMAND: &str = r"shell\open\command";
/// GetDriveTypeW の戻り値: PC に付いたままのドライブ
const DRIVE_FIXED: u32 = 3;

/// インストーラ版なら、古い登録を付け替える。登録を読むので、画面のスレッドでは呼ばない
pub fn adopt_stale() {
    if !crate::update::is_installed() {
        return;
    }
    let Ok(exe) = std::env::current_exe() else { return };
    if !is_our_name(&exe) {
        return;
    }
    if adopt_in(r"Software\Classes", &exe, &is_gone) > 0 {
        // SAFETY: この通知では、項目を渡さない (NULL)
        unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED as i32, SHCNF_IDLIST, null(), null()) };
    }
}

fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

fn is_our_name(p: &Path) -> bool {
    p.file_name().is_some_and(|n| n.eq_ignore_ascii_case(EXE))
}

/// Windows が作る形 (`"<場所>" "%1"`) のときだけ、場所を取り出す
fn target(cmd: &OsStr) -> Option<PathBuf> {
    let c: Vec<u16> = cmd.encode_wide().collect();
    let tail: Vec<u16> = "\" \"%1\"".encode_utf16().collect();
    let q = b'"' as u16;
    let path = c.strip_prefix(&[q][..])?.strip_suffix(&tail[..])?;
    (!path.contains(&q)).then(|| OsString::from_wide(path).into())
}

/// 消されたと言い切れるか。取り外せる・ネットワークのドライブや、読めないだけの場所は含めない
fn is_gone(p: &Path) -> bool {
    let w: Vec<u16> = p.as_os_str().encode_wide().collect();
    let letter = w.first().is_some_and(|&c| c < 128 && (c as u8).is_ascii_alphabetic());
    if !letter || w.get(1) != Some(&(b':' as u16)) || w.get(2) != Some(&(b'\\' as u16)) {
        return false;
    }
    let root = [w[0], w[1], w[2], 0];
    let path = wide(p);
    // SAFETY: どちらも NUL 終端の文字列。GetLastError は失敗の直後に呼ぶ
    unsafe {
        GetDriveTypeW(root.as_ptr()) == DRIVE_FIXED
            && GetFileAttributesW(path.as_ptr()) == INVALID_FILE_ATTRIBUTES
            && matches!(GetLastError(), ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND)
    }
}

/// `root` (HKEY_CURRENT_USER の下) の登録のうち、無くなった RsEditor.exe を指すものを `exe` に付け替え、
/// その数を返す
fn adopt_in(root: &str, exe: &Path, gone: &dyn Fn(&Path) -> bool) -> usize {
    let mut keys = vec![OsString::from(format!(r"Applications\{EXE}"))];
    keys.extend(auto_files(root));
    let mut new = OsString::from("\"");
    new.push(exe);
    new.push("\" \"%1\"");
    let mut n = 0;
    for k in keys {
        let mut key = OsString::from(format!(r"{root}\"));
        key.push(k);
        key.push(format!(r"\{COMMAND}"));
        let Some(old) = read(&key).as_deref().and_then(target) else { continue };
        if is_our_name(&old) && gone(&old) && write(&key, &new) {
            n += 1;
        }
    }
    n
}

/// `<拡張子>_auto_file` の名前の一覧
fn auto_files(root: &str) -> Vec<OsString> {
    let mut out = Vec::new();
    let root = wide(root);
    let mut h: HKEY = 0;
    // SAFETY: 文字列は NUL 終端。開けたキーは最後に一度だけ閉じる。出力先の大きさは渡した長さのとおり
    unsafe {
        if RegOpenKeyExW(HKEY_CURRENT_USER, root.as_ptr(), 0, KEY_ENUMERATE_SUB_KEYS, &mut h) != 0 {
            return out;
        }
        for i in 0.. {
            // キーの名前は 255 文字まで
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            if RegEnumKeyExW(h, i, name.as_mut_ptr(), &mut len, null(), null_mut(), null_mut(), null_mut()) != 0 {
                break;
            }
            let name = OsString::from_wide(&name[..len as usize]);
            if name.to_string_lossy().to_ascii_lowercase().ends_with("_auto_file") {
                out.push(name);
            }
        }
        RegCloseKey(h);
    }
    out
}

/// 既定の値 (REG_SZ のときだけ)
fn read(key: &OsStr) -> Option<OsString> {
    let key = wide(key);
    let mut buf = vec![0u16; 32768];
    let mut bytes = (buf.len() * 2) as u32;
    // SAFETY: 文字列は NUL 終端。出力先は `bytes` バイトの有効な領域
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            null(),
            RRF_RT_REG_SZ,
            null_mut(),
            buf.as_mut_ptr() as *mut c_void,
            &mut bytes,
        )
    };
    let n = buf.iter().position(|&c| c == 0)?;
    (r == 0 && n > 0).then(|| OsString::from_wide(&buf[..n]))
}

/// すでにあるキーの既定の値を書き換える (キーは作らない)
fn write(key: &OsStr, value: &OsStr) -> bool {
    let (key, value) = (wide(key), wide(value));
    let mut h: HKEY = 0;
    // SAFETY: 文字列は NUL 終端で、長さは終端を含むバイト数。開けたキーは一度だけ閉じる
    unsafe {
        if RegOpenKeyExW(HKEY_CURRENT_USER, key.as_ptr(), 0, KEY_SET_VALUE, &mut h) != 0 {
            return false;
        }
        let r = RegSetValueExW(h, null(), 0, REG_SZ, value.as_ptr() as *const u8, (value.len() * 2) as u32);
        RegCloseKey(h);
        r == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 試験用の登録の置き場所 (終わったら消す)
    struct Root(String);
    impl Root {
        fn new() -> Self {
            Root(format!(r"Software\RsEditorTest_assoc_{}", std::process::id()))
        }
        fn key(&self, name: &str) -> OsString {
            format!(r"{}\{name}\{COMMAND}", self.0).into()
        }
        fn put(&self, name: &str, cmd: &str) {
            let key = wide(self.key(name));
            let mut h: HKEY = 0;
            // SAFETY: 文字列は NUL 終端。作ったキーはすぐに閉じる
            unsafe {
                assert_eq!(RegCreateKeyW(HKEY_CURRENT_USER, key.as_ptr(), &mut h), 0);
                RegCloseKey(h);
            }
            assert!(write(&self.key(name), OsStr::new(cmd)));
        }
        fn get(&self, name: &str) -> String {
            read(&self.key(name)).unwrap().into_string().unwrap()
        }
    }
    impl Drop for Root {
        fn drop(&mut self) {
            let k = wide(&self.0);
            // SAFETY: 文字列は NUL 終端。自分で作ったキーだけを消す
            unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, k.as_ptr()) };
        }
    }

    #[test]
    fn only_dead_rseditor_is_adopted() {
        let r = Root::new();
        let app = r"Applications\RsEditor.exe";
        let new = r#""D:\new\RsEditor.exe" "%1""#;
        r.put(app, r#""D:\old\RsEditor.exe" "%1""#);
        r.put("json_auto_file", r#""D:\日本 語\rseditor.EXE" "%1""#);
        let keep = [
            ("log_auto_file", r#""D:\alive\RsEditor.exe" "%1""#),
            ("md_auto_file", r#""D:\old\Other.exe" "%1""#),
            ("csv_auto_file", r#""D:\old\RsEditor.exe" -x "%1""#),
            ("txt_auto_file", r"D:\old\RsEditor.exe %1"),
            ("Mine.txt", r#""D:\old\RsEditor.exe" "%1""#),
            (r"Applications\Other.exe", r#""D:\old\RsEditor.exe" "%1""#),
        ];
        for (k, v) in keep {
            r.put(k, v);
        }
        let gone = |p: &Path| !p.starts_with(r"D:\alive") && !p.starts_with(r"D:\new");
        let exe = Path::new(r"D:\new\RsEditor.exe");
        assert_eq!(adopt_in(&r.0, exe, &gone), 2);
        assert_eq!((r.get(app).as_str(), r.get("json_auto_file").as_str()), (new, new));
        for (k, v) in keep {
            assert_eq!(r.get(k), v);
        }
        assert_eq!(adopt_in(&r.0, exe, &gone), 0, "2 回目は何もしない");
    }

    #[test]
    fn missing_keys_are_not_created() {
        let root = format!(r"Software\RsEditorTest_none_{}", std::process::id());
        assert_eq!(adopt_in(&root, Path::new(r"D:\new\RsEditor.exe"), &|_| true), 0);
        assert!(!write(OsStr::new(&root), OsStr::new("x")));
    }

    #[test]
    fn gone_only_when_certain() {
        let exe = std::env::current_exe().unwrap();
        assert!(!is_gone(&exe));
        // 試験の exe のあるドライブが固定ディスクのときだけ、「消された」と言い切れる
        let root = wide(&exe.to_string_lossy()[..3]);
        // SAFETY: NUL 終端の文字列
        let fixed = unsafe { GetDriveTypeW(root.as_ptr()) } == DRIVE_FIXED;
        assert_eq!(is_gone(&exe.with_file_name("no_such_file.exe")), fixed);
        assert_eq!(is_gone(&exe.with_file_name("no_such_dir").join(EXE)), fixed);
        for p in [r"\\server\share\RsEditor.exe", r"RsEditor.exe", r"C:RsEditor.exe", ""] {
            assert!(!is_gone(Path::new(p)), "{p}");
        }
        // 付いていないドライブ
        let free = (b'D'..=b'Z').map(|c| format!("{}:\\", c as char)).find(|d| {
            // SAFETY: NUL 終端の文字列
            unsafe { GetDriveTypeW(wide(d).as_ptr()) == 1 }
        });
        if let Some(d) = free {
            assert!(!is_gone(&Path::new(&d).join(EXE)));
        }
    }
}
