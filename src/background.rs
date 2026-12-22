//! Background updates without the app open: a scheduled task (runs as you, no admin) at sign-in and every few hours. It
//! updates ticked apps (or all) while they're closed, watches for installer jams, and sends a notification.
//!
//! Deliberately NOT elevated. Updates that need admin (e.g. Codex's service) wait for the app.

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

use serde::{Deserialize, Serialize};

use crate::browse::Browse;
use crate::engine::{Engine, quiet};
use crate::error::{Error, Result};
use crate::paths::{DATA_DIR, INSTALLED, ROOT, app_exe, read_json, write_json};
use crate::settings::Settings;
use crate::{health, storequeue, tasks, win, winapps, winget, wpm};

pub const TASK: &str = "Storely background updates";
/// this app's name before 1.2
const OLD_TASK: &str = "My Store background updates";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Run {
    pub started: f64,
    pub updated: Vec<String>,
    pub failed: Vec<String>,
    pub skipped_open: Vec<String>,
    pub needs_admin: Vec<String>,
    pub needs_ok: Vec<String>,
    pub waiting: Vec<String>,
    pub jam: String,
    pub desktop: Vec<String>,
    pub others: usize,
    pub note: String,
    pub took: u64,
}

fn status_file() -> PathBuf {
    DATA_DIR.join("background_status.json")
}

pub fn last_run() -> Option<Run> {
    read_json(&status_file())
}

pub fn task() -> Option<tasks::Info> {
    tasks::info(TASK)
}

pub fn register() -> Result<()> {
    let sid = win::user_sid().ok_or_else(|| Error::msg("couldn't read your account from Windows"))?;
    tasks::register_for_user(TASK, &app_exe().to_string_lossy(), "--auto", &ROOT.to_string_lossy(), &sid, 6)
}

pub fn unregister() -> Result<()> {
    if task().is_some() { tasks::delete(TASK) } else { Ok(()) }
}

/// Keep the task pointing at this installed copy (after a move or the rename) and carry the pre-1.2 task over. Only the
/// installed app does this - a copy run from a build folder must not take over the real one's task.
pub fn refresh() {
    if !*INSTALLED {
        return;
    }
    let old = tasks::info(OLD_TASK).is_some();
    let moved = task().is_some_and(|t| !t.program.trim_matches('"').eq_ignore_ascii_case(&app_exe().to_string_lossy()));
    if !old && !moved {
        return;
    }
    match register() {
        Ok(()) => {
            if old {
                let _ = tasks::delete(OLD_TASK);
            }
            crate::log::info("background updates moved to this copy");
        }
        Err(e) => crate::log::warn(&format!("couldn't update the background task: {e}")),
    }
}

/// One background pass (`Storely.exe --auto`, or `storely-cli auto`).
pub fn run(s: &Settings) -> Run {
    let t = std::time::Instant::now();
    let mut out = Run { started: win::now_f(), ..Default::default() };
    let why = if s.quiet_now() { "quiet hours" } else { s.wait_reason() };
    if !why.is_empty() {
        out.note = format!("{why} - skipped");
    } else {
        s.apply_speed_limit();
        store_apps(s, &mut out);
        if s.background_mode == "all" || s.background_desktop {
            desktop_apps(s, &mut out);
        }
        if s.winget && winget::exe().is_some() {
            match winget::list_upgrades() {
                Ok(u) => out.others = u.len(),
                Err(e) => out.failed.push(format!("winget: {e}")),
            }
        }
        if s.watchdog {
            watch_for_jams(s, &mut out);
        }
        out.took = t.elapsed().as_secs();
    }
    let _ = write_json(&status_file(), &out);
    let text = summary(&out);
    if !text.is_empty() && s.notify {
        let mut actions = vec![];
        if !out.waiting.is_empty() || out.others > 0 {
            actions.push(("Update all", win::action_link("update-all")));
        }
        actions.push(("Open", "storely://updates".to_string()));
        win::toast("Storely", &text, &actions, "storely://updates");
    }
    out
}

fn store_apps(s: &Settings, out: &mut Run) {
    let e = Engine::unattended(s);
    if let Err(x) = e.scan(|_, _| {}) {
        out.failed.push(x.to_string());
        return;
    }
    e.check_all(|_, _| {});
    let no = AtomicBool::new(false);
    for mut a in e.apps().into_iter().filter(|a| a.update_available()) {
        let title = a.title();
        if s.background_mode == "ticked" && !s.auto_update.contains(&a.family) {
            out.waiting.push(title);
            continue;
        }
        if a.installed.as_ref().is_some_and(|i| win::running(&i.location)) {
            out.skipped_open.push(title);
            continue;
        }
        let r = e.prepare(&mut a, None, &quiet, &no).and_then(|p| {
            if s.ask_new_permissions && p.perms.risky() {
                out.needs_ok.push(format!("{title}: {}", p.perms.summary())); // the user decides, in the app
                return Ok(None);
            }
            e.install(&mut a, &p, false, &quiet, &no).map(Some)
        });
        match r {
            Ok(Some(v)) => out.updated.push(format!("{title} {v}")),
            Ok(None) | Err(Error::NotYetOut(_)) => {}
            Err(x) => {
                let m = x.to_string();
                let admin = m.contains("0x80073D28") || m.to_lowercase().contains("admin");
                let list = if admin { &mut out.needs_admin } else { &mut out.failed };
                list.push(format!("{title}: {}", winapps::explain(&m)));
            }
        }
    }
}

fn desktop_apps(s: &Settings, out: &mut Run) {
    let b = Browse::new(&s.market);
    for (id, t) in wpm::tracked() {
        match wpm::resolve(&b, &id) {
            Ok(d) if !d.update_available() => {}
            // no surprise admin prompts
            Ok(d) if d.needs_admin() => {
                out.needs_admin.push(format!("{}: installs for every user, which needs admin", d.title))
            }
            Ok(mut d) => match wpm::install(&mut d, &quiet, &AtomicBool::new(false)) {
                Ok(v) => out.desktop.push(format!("{} {v}", d.title)),
                Err(e) => out.failed.push(format!("{}: {e}", d.title)),
            },
            Err(e) => out.failed.push(format!("{}: {e}", if t.title.is_empty() { id } else { t.title })),
        }
    }
}

fn watch_for_jams(s: &Settings, out: &mut Run) {
    let mut stuck = health::installer_jobs().len();
    if stuck == 0 {
        return;
    }
    if s.auto_unjam {
        storequeue::cancel_all();
        stuck = health::installer_jobs().len();
    }
    out.jam = if stuck > 0 { format!("{stuck} stuck job(s)") } else { "cleared the Store's stuck queue items".into() };
}

fn summary(r: &Run) -> String {
    let mut l = vec![];
    let done: Vec<&str> = r.updated.iter().chain(&r.desktop).map(String::as_str).collect();
    if !done.is_empty() {
        l.push(format!("Updated {}: {}", done.len(), done[..done.len().min(4)].join(", ")));
    }
    let waiting = r.waiting.len() + r.needs_ok.len() + r.others;
    if waiting > 0 {
        let ok = if r.needs_ok.is_empty() { String::new() } else { format!(", {} want new permissions", r.needs_ok.len()) };
        l.push(format!("{waiting} update(s) waiting{ok}"));
    }
    if !r.needs_admin.is_empty() {
        l.push(format!("{} need admin - open Storely", r.needs_admin.len()));
    }
    if !r.failed.is_empty() {
        l.push(format!("{} failed - see Storely", r.failed.len()));
    }
    if r.jam.contains("stuck job") {
        l.push(format!("Windows' installer jammed ({}) - open Storely > Health", r.jam));
    }
    l.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_text() {
        assert_eq!(summary(&Run::default()), "");
        let r = Run {
            updated: vec!["A 1".into(), "B 2".into()],
            desktop: vec!["C 3".into()],
            waiting: vec!["D".into()],
            needs_ok: vec!["E: Adds: webcam".into()],
            others: 2,
            jam: "2 stuck job(s)".into(),
            ..Default::default()
        };
        assert_eq!(
            summary(&r),
            "Updated 3: A 1, B 2, C 3\n4 update(s) waiting, 1 want new permissions\nWindows' installer jammed (2 stuck job(s)) - open Storely > Health"
        );
        assert_eq!(summary(&Run { jam: "cleared the Store's stuck queue items".into(), ..Default::default() }), "");
    }

    #[test]
    fn quiet_hours_skip_everything() {
        let h = win::local_hour(win::unix_now());
        let s = Settings { quiet_hours: vec![h, (h + 2) % 24], notify: false, ..Default::default() };
        let r = run(&s);
        assert!(r.note == "quiet hours - skipped" && r.updated.is_empty());
        assert_eq!(last_run().unwrap().note, r.note);
    }

    #[test]
    fn a_build_folder_copy_leaves_the_real_task_alone() {
        let before = task();
        refresh();
        assert_eq!(task().map(|t| t.program), before.map(|t| t.program));
    }
}
