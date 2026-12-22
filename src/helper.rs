//! The admin / SYSTEM half of Storely.
//!
//!   Storely.exe --elevated <action> --job <id> ...      started through one UAC prompt by `admin`
//!   Storely.exe --system-task <action> --job <id> ...   one-off SYSTEM task started by the elevated half
//!
//! No scripts anywhere: SYSTEM runs this same installed program, which only admins can modify. Every input is checked,
//! and all work files/results live in a folder only SYSTEM + Administrators can write to.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use windows::Management::Deployment::{PackageInstallState, PackageManager, RemovalOptions};
use windows::core::HSTRING;
use windows_registry::LOCAL_MACHINE;

use crate::admin::{self, Outcome};
use crate::error::{Error, Result, bail};
use crate::paths::{MACHINE_DIR, PROGRAM_DATA, PROGRAM_FILES, RESULTS_DIR, ROOT, app_exe, read_json, write_atomic};
use crate::win::{self, cmdline, folder_size};
use crate::winapps::{self, InstallOptions, is_family};
use crate::{secure, tasks, volumes};

const PKG_EXT: [&str; 8] =
    ["appx", "msix", "appxbundle", "msixbundle", "eappx", "emsix", "eappxbundle", "emsixbundle"];
const SERVICES: [&str; 3] = ["InstallService", "ClipSVC", "AppXSvc"];

#[derive(Debug, Default, PartialEq)]
struct Args {
    action: String,
    job: String,
    family: String,
    path: String,
    publisher: String,
    on: bool,
    drive: Option<char>,
    close: bool,
    force: bool,
}

/// None for anything unexpected: unknown action or option, malformed id, family or drive.
fn parse(argv: &[String], actions: &[&str]) -> Option<Args> {
    let mut it = argv.iter();
    let mut a = Args { action: it.next().filter(|x| actions.contains(&x.as_str()))?.clone(), ..Default::default() };
    while let Some(k) = it.next() {
        match k.as_str() {
            "--close" => a.close = true,
            "--force" => a.force = true,
            "--job" => a.job = it.next()?.clone(),
            "--family" => a.family = it.next()?.clone(),
            "--path" => a.path = it.next()?.clone(),
            "--publisher" => a.publisher = it.next()?.clone(),
            "--value" => {
                a.on = match it.next()?.as_str() {
                    "on" => true,
                    "off" => false,
                    _ => return None,
                }
            }
            "--drive" => {
                let v = it.next()?;
                a.drive = Some(v.chars().next().filter(|c| c.is_ascii_uppercase() && v.len() == 1)?);
            }
            _ => return None,
        }
    }
    let job_ok = a.job.len() == 32 && a.job.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    let ok = job_ok
        && (a.family.is_empty() || is_family(&a.family))
        && (a.action != "app-volume" || a.drive.is_some())
        && (a.action != "install" || !a.path.is_empty());
    ok.then_some(a)
}

// --------------------------------------------------------------------------------------------- elevated (admin) side

pub fn elevated_main(argv: &[String]) -> i32 {
    win::trust_system_modules();
    let Some(a) = parse(argv, &["unjam", "install", "cleanup", "store-auto-update", "app-volume"]) else { return 2 };
    let mut res = Outcome::default();
    let r = (|| {
        res.steps = secure::ensure_protected_dir(&MACHINE_DIR)?;
        std::fs::create_dir_all(&*RESULTS_DIR)?;
        match a.action.as_str() {
            "unjam" => unjam(&a, &mut res),
            "install" => install(&a, &mut res),
            "cleanup" => {
                let r: SystemResult = system_task("cleanup-deleted", &a.job, &[], 300)?;
                (res.freed, res.left) = (r.freed, r.left);
                res.steps.push(format!("freed {} bytes", r.freed));
                Ok(())
            }
            "store-auto-update" => store_auto(a.on, &mut res),
            _ => {
                res.steps.extend(volumes::apply_default(a.drive.unwrap_or('?'))?);
                Ok(())
            }
        }
    })();
    if let Err(e) = r {
        res.errors.push(e.to_string());
    }
    res.ok = res.errors.is_empty();
    if secure::protected(&MACHINE_DIR) && secure::protected(&RESULTS_DIR) {
        let _ = write_atomic(&RESULTS_DIR.join(format!("{}.json", a.job)), &serde_json::to_vec(&res).unwrap_or_default());
    }
    if res.ok { 0 } else { 1 }
}

fn stop_service(name: &str, res: &mut Outcome) {
    let Some((state, pid)) = win::service_status(name) else { return };
    if state == "Stopped" {
        return;
    }
    let _ = win::service_stop(name);
    if win::service_wait(name, "Stopped", 10) {
        res.steps.push(format!("stopped {name}"));
        return;
    }
    if win::service_status(name).is_some_and(|s| s.1 != 0 && s.1 != pid) {
        res.steps.push(format!("restarted {name}")); // something needed it again before we looked
        return;
    }
    // hung: end its process, but only when it hosts nothing else
    let hosted = win::services_in(pid);
    if pid == 0 || hosted.len() != 1 || !hosted[0].eq_ignore_ascii_case(name) {
        res.errors.push(format!("could not stop {name}"));
        return;
    }
    match win::end_process(pid) {
        Ok(()) => {
            win::service_wait(name, "Stopped", 10);
            res.steps.push(format!("ended hung {name} (process {pid})"));
        }
        // AppXSvc is a protected process: not even an admin may end it
        Err(e) if e.to_string().contains("0x80070005") => res.steps.push(format!(
            "{name} was busy and Windows doesn't allow ending it. If installs are still stuck, restart the PC"
        )),
        Err(e) => res.errors.push(format!("could not end {name}: {e}")),
    }
}

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct SystemResult {
    moved: u32,
    backup: String,
    freed: u64,
    left: u64,
    fails: Vec<String>,
}

fn system_task(action: &str, job: &str, extra: &[&str], timeout: u64) -> Result<SystemResult> {
    if let Some(bad) = admin::untrusted_code().first() {
        bail!("won't run a SYSTEM task from a copy others can modify: {bad}");
    }
    let mut args = vec!["--system-task", action, "--job", job];
    args.extend(extra);
    let name = format!("Storely-{action}-{}", &job[..8]);
    let out = RESULTS_DIR.join(format!("{job}.system.json"));
    let started = tasks::run_as_system(&name, &app_exe().to_string_lossy(), &cmdline(&args), &ROOT.to_string_lossy());
    let end = Instant::now() + Duration::from_secs(timeout);
    while started.is_ok() && !out.exists() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(250));
    }
    let _ = tasks::delete(&name);
    started.map_err(|e| Error::msg(format!("couldn't start the SYSTEM task: {e}")))?;
    let r = read_json(&out).ok_or_else(|| Error::msg("the SYSTEM task did not finish"));
    let _ = std::fs::remove_file(&out);
    r
}

fn unjam(a: &Args, res: &mut Outcome) -> Result<()> {
    for s in SERVICES {
        stop_service(s, res);
    }
    // saved queue jobs (*.rslc) are restored at every boot - that's why restarts never clear a jam. Their folder
    // belongs to SYSTEM (admins get 'access denied'), so a one-off SYSTEM task moves them to a backup folder.
    let fam = ["--family", a.family.as_str()];
    match system_task("move-rslc", &a.job, if a.family.is_empty() { &[] } else { &fam }, 60) {
        Ok(r) => {
            res.steps.push(format!("queue files moved {} (backup: {})", r.moved, r.backup));
            res.errors.extend(r.fails.iter().map(|f| format!("queue file {f}")));
        }
        Err(e) => res.errors.push(e.to_string()),
    }
    if !a.family.is_empty()
        && let Err(e) = remove_half_installed(&a.family, res)
    {
        res.errors.push(format!("couldn't look for half-installed copies: {e}"));
    }
    for s in SERVICES.iter().rev() {
        match win::service_start(s) {
            Ok(()) => {
                win::service_wait(s, "Running", 15);
            }
            Err(e) => res.errors.push(format!("could not start {s} ({e})")),
        }
    }
    let now: Vec<String> =
        SERVICES.iter().rev().map(|s| format!("{s}={}", win::service_status(s).map_or("?", |x| x.0))).collect();
    res.steps.push(format!("services: {}", now.join(", ")));
    Ok(())
}

/// Leftovers of this app that are staged for the system but installed for nobody.
fn remove_half_installed(family: &str, res: &mut Outcome) -> Result<()> {
    let pm = PackageManager::new()?;
    for p in pm.FindPackagesByPackageFamilyName(&HSTRING::from(family))? {
        let full = p.Id()?.FullName()?;
        let used = pm.FindUsers(&full)?.into_iter().any(|u| u.InstallState().is_ok_and(|s| s == PackageInstallState::Installed));
        if used {
            continue;
        }
        let op = pm.RemovePackageWithOptionsAsync(&full, RemovalOptions::RemoveForAllUsers);
        match winapps::wait(op, 600, &|_| {}) {
            Ok(()) => res.steps.push(format!("removed half-installed {full}")),
            Err(e) => res.errors.push(format!("could not remove {full}: {e}")),
        }
    }
    Ok(())
}

/// Copy a package where standard users can't swap it, then check its signature there.
fn stage(src: &Path, dir: &Path, publisher: Option<&str>) -> Result<PathBuf> {
    let ext = src.extension().unwrap_or_default().to_string_lossy().to_lowercase();
    if !PKG_EXT.contains(&ext.as_str()) || !src.is_file() || secure::is_reparse(src) {
        bail!("not a Windows app package: {}", src.display());
    }
    let dest = dir.join(src.file_name().unwrap_or_default());
    std::fs::copy(src, &dest)?;
    let (ok, why) = winapps::verify_signature(&dest, publisher);
    if !ok {
        bail!("signature check failed for {} ({why})", dest.file_name().unwrap_or_default().to_string_lossy());
    }
    Ok(dest)
}

fn install(a: &Args, res: &mut Outcome) -> Result<()> {
    let dir = MACHINE_DIR.join("staging").join(&a.job);
    std::fs::create_dir_all(&dir)?;
    let r = (|| {
        let main = stage(Path::new(&a.path), &dir, (!a.publisher.is_empty()).then_some(a.publisher.as_str()))?;
        let o = InstallOptions { close_app: a.close, force: a.force, timeout: 1700, volume: None };
        winapps::install(&main, &[], o, &|_| {}).map_err(Error::Msg)?;
        res.steps.push(format!("installed {}", main.file_name().unwrap_or_default().to_string_lossy()));
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&dir);
    r
}

fn store_auto(on: bool, res: &mut Outcome) -> Result<()> {
    let k = LOCAL_MACHINE.create(r"SOFTWARE\Policies\Microsoft\WindowsStore").map_err(|e| Error::msg(e.to_string()))?;
    if on {
        let _ = k.remove_value("AutoDownload");
        res.steps.push("Store automatic updates: Windows default".into());
    } else {
        k.set_u32("AutoDownload", 2).map_err(|e| Error::msg(e.to_string()))?;
        res.steps.push("Store automatic updates: off".into());
    }
    Ok(())
}

// ------------------------------------------------------------------------------------------------------ SYSTEM side

pub fn system_main(argv: &[String]) -> i32 {
    win::trust_system_modules();
    let Some(a) = parse(argv, &["move-rslc", "cleanup-deleted"]) else { return 2 };
    if !secure::protected(&MACHINE_DIR) || !secure::protected(&RESULTS_DIR) {
        return 2;
    }
    let r = if a.action == "move-rslc" {
        let stamp = win::local_time(win::unix_now(), "%Y%m%d-%H%M%S");
        let repo = PROGRAM_DATA.join(r"Microsoft\Windows\AppRepository");
        move_rslc(&repo, &MACHINE_DIR.join("rslc-backup").join(stamp), &a.family)
    } else {
        Ok(cleanup_deleted(&PROGRAM_FILES.join(r"WindowsApps\Deleted")))
    };
    let out = r.unwrap_or_else(|e| SystemResult { fails: vec![e.to_string()], ..Default::default() });
    let _ = write_atomic(&RESULTS_DIR.join(format!("{}.system.json", a.job)), &serde_json::to_vec(&out).unwrap_or_default());
    0
}

fn mentions(data: &[u8], name: &str) -> bool {
    let low = data.to_ascii_lowercase();
    let wide: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let has = |n: &[u8]| low.windows(n.len()).any(|w| w == n);
    has(name.as_bytes()) || has(&wide)
}

fn move_rslc(repo: &Path, backup: &Path, family: &str) -> Result<SystemResult> {
    let pkg = family.rsplit_once('_').map(|x| x.0.to_lowercase()).unwrap_or_default();
    std::fs::create_dir_all(backup)?;
    let mut r = SystemResult { backup: backup.display().to_string(), ..Default::default() };
    for f in std::fs::read_dir(repo)?.flatten().map(|e| e.path()) {
        if !f.extension().is_some_and(|e| e.eq_ignore_ascii_case("rslc")) {
            continue;
        }
        let name = f.file_name().unwrap_or_default();
        let go = || -> std::io::Result<bool> {
            if !pkg.is_empty() && !mentions(&std::fs::read(&f)?, &pkg) {
                return Ok(false);
            }
            std::fs::rename(&f, backup.join(name))?;
            Ok(true)
        };
        match go() {
            Ok(moved) => r.moved += u32::from(moved),
            Err(e) => r.fails.push(format!("{}: {e}", name.to_string_lossy())),
        }
    }
    Ok(r)
}

fn cleanup_deleted(dir: &Path) -> SystemResult {
    let Ok(rd) = std::fs::read_dir(dir) else { return SystemResult::default() };
    let before = folder_size(dir);
    for p in rd.flatten().map(|e| e.path()) {
        // a link is removed itself, never what it points at
        let _ = if secure::is_reparse(&p) {
            std::fs::remove_dir(&p).or_else(|_| std::fs::remove_file(&p))
        } else if p.is_dir() {
            std::fs::remove_dir_all(&p)
        } else {
            std::fs::remove_file(&p)
        };
    }
    let left = folder_size(dir);
    SystemResult { freed: before.saturating_sub(left), left, ..Default::default() }
}

#[cfg(test)]
mod tests {
    use super::*;

    const JOB: &str = "0123456789abcdef0123456789abcdef";

    fn p(line: &str) -> Option<Args> {
        let v: Vec<String> = line.replace("JOB", JOB).split_whitespace().map(str::to_string).collect();
        parse(&v, &["unjam", "install", "app-volume", "store-auto-update"])
    }

    #[test]
    fn only_well_formed_requests_are_accepted() {
        assert!(p("unjam --job JOB").is_some());
        assert!(p("unjam --job JOB --family Foo.App_8wekyb3d8bbwe").is_some());
        assert_eq!(p("app-volume --job JOB --drive G").unwrap().drive, Some('G'));
        assert!(p("store-auto-update --job JOB --value on").unwrap().on);
        for bad in [
            "", "format --job JOB", "unjam", "unjam --job ..\\..\\x", "unjam --job JOBx", "unjam --job",
            "unjam --job JOB --family x;y", "unjam --job JOB --other 1", "app-volume --job JOB",
            "app-volume --job JOB --drive GG", "app-volume --job JOB --drive g", "store-auto-update --job JOB --value maybe",
            "install --job JOB", "unjam --job 0123456789ABCDEF0123456789ABCDEF",
        ] {
            assert_eq!(p(bad), None, "{bad}");
        }
    }

    #[test]
    fn bad_requests_do_nothing() {
        assert_eq!(elevated_main(&["unjam".into(), "--job".into(), "x".into()]), 2);
        assert_eq!(system_main(&["move-rslc".into()]), 2);
        // never a well-formed one here: run as admin with Storely installed, it would act on the real queue files
    }

    #[test]
    fn queue_files_of_one_app_are_backed_up_not_deleted() {
        let d = tempfile::tempdir().unwrap();
        let (repo, bak) = (d.path().join("repo"), d.path().join("bak"));
        std::fs::create_dir(&repo).unwrap();
        let wide: Vec<u8> = "xx FOO.App yy".encode_utf16().flat_map(u16::to_le_bytes).collect();
        std::fs::write(repo.join("a.rslc"), wide).unwrap();
        std::fs::write(repo.join("b.rslc"), "something Else.App").unwrap();
        std::fs::write(repo.join("c.srd"), "Foo.App").unwrap();
        let r = move_rslc(&repo, &bak, "Foo.App_8wekyb3d8bbwe").unwrap();
        assert_eq!((r.moved, r.fails.len()), (1, 0));
        assert!(bak.join("a.rslc").exists() && repo.join("b.rslc").exists() && repo.join("c.srd").exists());
        assert_eq!(move_rslc(&repo, &bak, "").unwrap().moved, 1);
    }

    #[test]
    fn cleanup_never_follows_links() {
        let d = tempfile::tempdir().unwrap();
        let (del, keep) = (d.path().join("Deleted"), d.path().join("keep"));
        std::fs::create_dir_all(del.join("old")).unwrap();
        std::fs::create_dir(&keep).unwrap();
        std::fs::write(del.join("old/x"), [0u8; 500]).unwrap();
        std::fs::write(keep.join("precious"), "x").unwrap();
        let ok = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(del.join("link")).arg(&keep).output().unwrap();
        assert!(ok.status.success());
        let r = cleanup_deleted(&del);
        assert_eq!((r.freed, r.left), (500, 0));
        assert!(keep.join("precious").exists() && !del.join("link").exists());
    }

    #[test]
    fn staging_refuses_non_packages_and_unsigned_ones() {
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let exe = d.path().join("a.exe");
        std::fs::write(&exe, "x").unwrap();
        assert!(stage(&exe, &out, None).unwrap_err().to_string().contains("not a Windows app package"));
        let pkg = d.path().join("a.msix");
        std::fs::write(&pkg, "x").unwrap();
        assert!(stage(&pkg, &out, None).unwrap_err().to_string().contains("signature check failed"));
    }
}
