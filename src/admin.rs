//! Admin actions through one UAC prompt. The elevated side is this same program (see `helper`) - no scripts are written
//! or run from disk - and it is only ever started from a copy that standard users can't modify (the installed one under
//! Program Files). Results come back through a folder only SYSTEM/Administrators can write to.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
use windows_registry::LOCAL_MACHINE;

use crate::paths::{RESULTS_DIR, ROOT, app_exe, read_json};
use crate::win::{self, cmdline, hex, random};
use crate::{secure, winapps};

const ERROR_CANCELLED: u32 = 1223;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Outcome {
    pub ok: bool,
    pub steps: Vec<String>,
    pub errors: Vec<String>,
    /// bytes, for clean-up
    pub freed: u64,
    pub left: u64,
}

impl Outcome {
    fn fail(msg: impl Into<String>) -> Self {
        Outcome { errors: vec![msg.into()], ..Default::default() }
    }

    pub fn problem(&self, otherwise: &str) -> String {
        if self.errors.is_empty() { otherwise.into() } else { self.errors.join("; ") }
    }
}

/// Why this copy must not be run as admin/SYSTEM (empty = safe: only admins can change its files).
pub fn untrusted_code() -> Vec<String> {
    let exe = app_exe();
    let mut at: Vec<PathBuf> = vec![exe.clone(), ROOT.clone()];
    at.extend(ROOT.parent().map(Path::to_path_buf));
    at.iter()
        .filter_map(|p| {
            let who = secure::untrusted_writers(p).unwrap_or_else(|e| vec![e.to_string()]);
            let link = secure::is_reparse(p);
            (link || !who.is_empty())
                .then(|| format!("{} ({})", p.display(), if who.is_empty() { "link".into() } else { who.join(", ") }))
        })
        .collect()
}

fn elevated(action: &str, args: &[&str], timeout: u32) -> Outcome {
    if let Some(bad) = untrusted_code().first() {
        return Outcome::fail(format!(
            "Admin actions only run from the installed Storely, because this copy's files can be changed without admin \
             rights: {bad}"
        ));
    }
    let job = hex(&random::<16>());
    let mut all = vec!["--elevated", action, "--job", &job];
    all.extend(args);
    let h = match win::shell_exec("runas", &app_exe().to_string_lossy(), &cmdline(&all), &ROOT.to_string_lossy(), 0, true) {
        Ok(h) => h,
        Err(ERROR_CANCELLED) => return Outcome::fail("cancelled at the admin prompt"),
        Err(e) => return Outcome::fail(format!("couldn't start the admin helper ({e})")),
    };
    let mut code = 0;
    let slow = unsafe {
        let w = WaitForSingleObject(h, timeout * 1000);
        let _ = GetExitCodeProcess(h, &mut code);
        let _ = CloseHandle(h);
        w == WAIT_TIMEOUT
    };
    if slow {
        return Outcome::fail("timed out");
    }
    let out = RESULTS_DIR.join(format!("{job}.json"));
    if !out.exists() {
        return Outcome::fail(format!("the admin helper ended without a result (exit code {code})"));
    }
    if !secure::protected(&RESULTS_DIR) || !secure::protected(&out) {
        return Outcome::fail(format!("ignored the admin helper's result: {} is not protected", RESULTS_DIR.display()));
    }
    read_json(&out).unwrap_or_else(|| Outcome::fail("unreadable result from the admin helper"))
}

pub fn unjam(family: Option<&str>) -> Outcome {
    match family {
        Some(f) if !winapps::is_family(f) => Outcome::fail(format!("not a Windows app family name: {f:?}")),
        Some(f) => elevated("unjam", &["--family", f], 300),
        None => elevated("unjam", &[], 300),
    }
}

pub fn install(path: &Path, close_app: bool, publisher: Option<&str>, force: bool) -> Outcome {
    let p = path.to_string_lossy();
    let mut args = vec!["--path", &*p];
    if close_app {
        args.push("--close");
    }
    if force {
        args.push("--force");
    }
    if let Some(x) = publisher {
        args.extend(["--publisher", x]);
    }
    elevated("install", &args, 1800)
}

pub fn cleanup() -> Outcome {
    elevated("cleanup", &[], 600)
}

pub fn store_auto_updates(on: bool) -> Outcome {
    elevated("store-auto-update", &["--value", if on { "on" } else { "off" }], 120)
}

/// Add a drive for Store apps (if needed) and make it Windows' default install drive.
pub fn app_volume(drive: char) -> Outcome {
    if !drive.is_ascii_uppercase() {
        return Outcome::fail(format!("not a drive letter: {drive:?}"));
    }
    elevated("app-volume", &["--drive", &drive.to_string()], 600)
}

pub fn store_auto_updates_off() -> bool {
    LOCAL_MACHINE.open(r"SOFTWARE\Policies\Microsoft\WindowsStore").and_then(|k| k.get_u32("AutoDownload")).is_ok_and(|v| v == 2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_build_folder_copy_never_asks_for_admin() {
        assert!(!untrusted_code().is_empty());
        for r in [unjam(None), cleanup(), store_auto_updates(true), app_volume('D'), install(Path::new("x"), false, None, false)] {
            assert!(!r.ok && r.errors[0].contains("only run from the installed Storely"), "{r:?}");
        }
    }

    #[test]
    fn input_is_checked_first() {
        assert!(unjam(Some("x'; whoami")).errors[0].contains("not a Windows app family"));
        assert!(app_volume('1').errors[0].contains("not a drive letter"));
    }
}
