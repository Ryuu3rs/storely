//! Where things live. Folders that admin/SYSTEM code relies on come from Windows itself, never from environment
//! variables (which the user can change).

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::Win32::UI::Shell::{
    FOLDERID_LocalAppData, FOLDERID_ProgramData, FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
};
use windows::core::GUID;

pub const APP_NAME: &str = "Storely";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Windows AppUserModelID: groups the taskbar button under our icon.
pub const APP_ID: &str = "Storely.App";

fn known_folder(id: &GUID) -> Option<PathBuf> {
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None::<HANDLE>).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        s.filter(|s| !s.is_empty()).map(PathBuf::from)
    }
}

fn system_dir() -> Option<PathBuf> {
    let mut buf = [0u16; 260];
    let n = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
    (n > 0 && n < buf.len()).then(|| PathBuf::from(String::from_utf16_lossy(&buf[..n])))
}

pub static SYSTEM32: LazyLock<PathBuf> = LazyLock::new(|| system_dir().unwrap_or_else(|| r"C:\Windows\System32".into()));
pub static PROGRAM_FILES: LazyLock<PathBuf> =
    LazyLock::new(|| known_folder(&FOLDERID_ProgramFiles).unwrap_or_else(|| r"C:\Program Files".into()));
pub static PROGRAM_DATA: LazyLock<PathBuf> =
    LazyLock::new(|| known_folder(&FOLDERID_ProgramData).unwrap_or_else(|| r"C:\ProgramData".into()));
/// Admin/SYSTEM work area: only SYSTEM + Administrators can write here (see `secure::ensure_protected_dir`).
pub static MACHINE_DIR: LazyLock<PathBuf> = LazyLock::new(|| PROGRAM_DATA.join("Storely"));
pub static RESULTS_DIR: LazyLock<PathBuf> = LazyLock::new(|| MACHINE_DIR.join("results"));

static LOCAL: LazyLock<PathBuf> = LazyLock::new(|| {
    std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| known_folder(&FOLDERID_LocalAppData))
        .unwrap_or_else(std::env::temp_dir)
});

pub static DATA_DIR: LazyLock<PathBuf> = LazyLock::new(|| {
    let local = if cfg!(test) { test_sandbox() } else { LOCAL.clone() };
    let data = local.join("Storely");
    let _ = migrate(&data, &[local.join("Unjammed"), local.join("MyStore")]);
    for d in ["", "cache", "cache/img", "downloads", "rollback"] {
        let _ = std::fs::create_dir_all(data.join(d));
    }
    data
});
pub static CACHE_DIR: LazyLock<PathBuf> = LazyLock::new(|| DATA_DIR.join("cache"));
pub static DOWNLOAD_DIR: LazyLock<PathBuf> = LazyLock::new(|| DATA_DIR.join("downloads"));
pub static ROLLBACK_DIR: LazyLock<PathBuf> = LazyLock::new(|| DATA_DIR.join("rollback"));

/// Tests never touch the real user's data.
fn test_sandbox() -> PathBuf {
    std::env::temp_dir().join(format!("storely-rs-tests-{}", std::process::id()))
}

/// Folder this copy runs from.
pub static EXE: LazyLock<PathBuf> = LazyLock::new(|| {
    let p = std::env::current_exe().unwrap_or_default();
    p.canonicalize().map(plain).unwrap_or(p)
});
pub static ROOT: LazyLock<PathBuf> = LazyLock::new(|| EXE.parent().map(Path::to_path_buf).unwrap_or_default());

/// The installed copy (under Program Files), as opposed to one run from a build folder.
pub static INSTALLED: LazyLock<bool> = LazyLock::new(|| {
    let root = ROOT.to_string_lossy().to_lowercase();
    root.starts_with(&format!("{}\\", PROGRAM_FILES.to_string_lossy().to_lowercase()))
});

/// `\\?\C:\x` -> `C:\x`
pub fn plain(p: PathBuf) -> PathBuf {
    match p.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(s) if s.as_bytes().get(1) == Some(&b':') => PathBuf::from(s),
        _ => p,
    }
}

/// The window exe, whichever of our two programs is running.
pub fn app_exe() -> PathBuf {
    ROOT.join("Storely.exe")
}

const MIGRATE_FILES: [&str; 7] = [
    "settings.json", "history.json", "changelog.json", "desktop_apps.json", "removed.json", "volume.json", "queue.json",
];

/// Carry settings, history, holds and wishlist over from the app's earlier names: the whole folder if nothing has it
/// open, else a copy of the user's own records - never downloads or caches, never over something already there.
pub fn migrate(data: &Path, old_dirs: &[PathBuf]) -> std::io::Result<()> {
    let Some(old) = old_dirs.iter().find(|d| d.is_dir()) else { return Ok(()) };
    if !data.exists() && std::fs::rename(old, data).is_ok() {
        return Ok(());
    }
    std::fs::create_dir_all(data)?;
    for name in MIGRATE_FILES {
        let (src, dst) = (old.join(name), data.join(name));
        if src.is_file() && !dst.exists() {
            std::fs::copy(src, dst)?;
        }
    }
    Ok(())
}

/// Write whole, then swap, so a file is never left half-written.
pub fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

pub fn write_json<T: serde::Serialize>(path: &Path, v: &T) -> std::io::Result<()> {
    write_atomic(path, &serde_json::to_vec_pretty(v)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let (new, old) = (t.path().join("Storely"), t.path().join("MyStore"));
        std::fs::create_dir_all(old.join("downloads")).unwrap();
        std::fs::write(old.join("settings.json"), r#"{"theme": "light"}"#).unwrap();
        std::fs::write(old.join("history.json"), "[1]").unwrap();
        std::fs::write(old.join("downloads/huge.msixbundle"), [0u8; 1000]).unwrap();
        (t, new, old)
    }

    #[test]
    fn whole_folder_moves_when_nothing_holds_it() {
        let (t, new, old) = setup();
        migrate(&new, &[t.path().join("Unjammed"), old.clone()]).unwrap();
        assert_eq!(std::fs::read_to_string(new.join("settings.json")).unwrap(), r#"{"theme": "light"}"#);
        assert!(!old.exists());
    }

    #[test]
    fn existing_folder_still_gets_missing_records() {
        let (_t, new, old) = setup();
        std::fs::create_dir(&new).unwrap();
        std::fs::write(new.join("history.json"), "[2]").unwrap();
        migrate(&new, &[old.clone()]).unwrap();
        assert_eq!(std::fs::read_to_string(new.join("settings.json")).unwrap(), r#"{"theme": "light"}"#);
        assert_eq!(std::fs::read_to_string(new.join("history.json")).unwrap(), "[2]");
        assert!(!new.join("downloads").exists() && old.exists());
    }

    #[test]
    fn system_folders_come_from_windows() {
        assert!(SYSTEM32.join("kernel32.dll").exists());
        assert!(PROGRAM_FILES.is_dir() && PROGRAM_DATA.is_dir());
    }
}
