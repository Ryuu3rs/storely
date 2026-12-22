//! Store apps that ship as normal desktop installers (Discord, Teams, Zoom...): install and update them using the
//! Store's own install recipe - right installer for this PC, SHA-256 checked, run silently.

use std::collections::BTreeMap;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};
use windows_registry::{CURRENT_USER, LOCAL_MACHINE};

use crate::browse::Browse;
use crate::catalog::{list, opt, text};
use crate::download::{Algo, fetch};
use crate::engine::Report;
use crate::error::{Error, Result, bail};
use crate::fe3::{ARCH, vtuple};
use crate::paths::{DATA_DIR, DOWNLOAD_DIR, SYSTEM32, read_json, write_json};
use crate::winapps::{self, InstallOptions};
use crate::{secure, win};

const NEEDS_ADMIN: i32 = 740;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Installer {
    pub url: String,
    pub sha256: String,
    pub kind: String,
    pub scope: String,
    pub silent: String,
    pub product_code: String,
    pub success_codes: Vec<i64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DesktopApp {
    pub product_id: String,
    pub title: String,
    pub publisher: String,
    pub version: String,
    pub installer: Option<Installer>,
    /// names the app registers under in "Installed apps"
    pub names: Vec<String>,
    /// (label, text, link)
    pub agreements: Vec<(String, String, String)>,
    pub installed_version: String,
}

impl DesktopApp {
    pub fn update_available(&self) -> bool {
        !self.installed_version.is_empty()
            && !self.version.is_empty()
            && vtuple(&number(&self.version)) > vtuple(&number(&self.installed_version))
    }

    /// Installs for every user of the PC, so Windows will ask for admin.
    pub fn needs_admin(&self) -> bool {
        self.installer.as_ref().is_some_and(|i| !i.scope.eq_ignore_ascii_case("user"))
    }
}

/// First four numbers in a version text: "v1.2 (build 34)" -> "1.2.34"
fn number(v: &str) -> String {
    let n: Vec<&str> = v.split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty()).take(4).collect();
    if n.is_empty() { "0".into() } else { n.join(".") }
}

pub fn resolve(browse: &Browse, product_id: &str) -> Result<DesktopApp> {
    let mut app = read_recipe(&browse.manifest(product_id)?, product_id, &browse.market);
    app.installed_version = installed_version(&app);
    Ok(app)
}

fn read_recipe(data: &Value, product_id: &str, market: &str) -> DesktopApp {
    let v = &data["Versions"][0];
    let loc = &v["DefaultLocale"];
    let mut names: Vec<String> = vec![];
    let listed = list(&v["Installers"]).flat_map(|i| list(&i["AppsAndFeaturesEntries"])).map(|e| &e["DisplayName"]);
    for n in std::iter::once(&loc["PackageName"]).chain(listed).filter_map(opt) {
        if !names.contains(&n) {
            names.push(n);
        }
    }
    DesktopApp {
        product_id: product_id.into(),
        title: opt(&loc["PackageName"]).unwrap_or_else(|| product_id.into()),
        publisher: text(&loc["Publisher"]),
        version: text(&v["PackageVersion"]),
        installer: pick(&v["Installers"], market, ARCH),
        names,
        agreements: list(&loc["Agreements"])
            .map(|a| (text(&a["AgreementLabel"]), text(&a["Agreement"]), text(&a["AgreementUrl"])))
            .collect(),
        installed_version: String::new(),
    }
}

fn pick(installers: &Value, market: &str, arch: &str) -> Option<Installer> {
    let allowed: &[&str] = if arch == "x64" { &["x64", "x86", "neutral"] } else { &["arm64", "x64", "x86", "neutral"] };
    let arch_of = |i: &Value| opt(&i["Architecture"]).unwrap_or_else(|| "neutral".into()).to_lowercase();
    let sold_here = |i: &Value| {
        let has = |k: &str| list(&i["Markets"][k]).any(|m| m == market);
        if list(&i["Markets"]["AllowedMarkets"]).next().is_some() { has("AllowedMarkets") } else { !has("ExcludedMarkets") }
    };
    let i = list(installers).filter(|i| allowed.contains(&arch_of(i).as_str()) && sold_here(i)).min_by_key(|i| {
        (
            allowed.iter().position(|a| *a == arch_of(i)),
            opt(&i["Scope"]).is_some_and(|s| s != "user"),
            !text(&i["InstallerLocale"]).to_lowercase().starts_with("en"),
        )
    })?;
    let kind = opt(&i["InstallerType"]).unwrap_or_else(|| "exe".into()).to_lowercase();
    let sw = &i["InstallerSwitches"];
    let silent = opt(&sw["Silent"]).or_else(|| opt(&sw["SilentWithProgress"])).unwrap_or_else(|| {
        match kind.as_str() {
            "inno" => "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /SP-",
            "nullsoft" => "/S",
            "burn" => "/quiet /norestart",
            _ => "",
        }
        .into()
    });
    Some(Installer {
        url: text(&i["InstallerUrl"]),
        sha256: text(&i["InstallerSha256"]).to_lowercase(),
        scope: text(&i["Scope"]),
        silent,
        product_code: text(&i["ProductCode"]),
        success_codes: list(&i["InstallerSuccessCodes"]).filter_map(Value::as_i64).collect(),
        kind,
    })
}

// ------------------------------------------------------------------------------------------------- what's installed

/// (key, display name, version) of every program in "Installed apps"
fn programs() -> Vec<(String, String, String)> {
    const PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";
    const PATH32: &str = r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall";
    let mut out = vec![];
    for (hive, path) in [(CURRENT_USER, PATH), (LOCAL_MACHINE, PATH), (LOCAL_MACHINE, PATH32)] {
        let Ok(k) = hive.open(path) else { continue };
        for sub in k.keys().into_iter().flatten() {
            if let Ok(s) = k.open(&sub) {
                let val = |n: &str| s.get_string(n).unwrap_or_default();
                out.push((sub, val("DisplayName"), val("DisplayVersion")));
            }
        }
    }
    out
}

fn installed_version(app: &DesktopApp) -> String {
    find_installed(app, &programs())
}

fn find_installed(app: &DesktopApp, programs: &[(String, String, String)]) -> String {
    let code = app.installer.as_ref().map(|i| i.product_code.to_lowercase()).unwrap_or_default();
    let names: Vec<String> = app.names.iter().map(|n| n.to_lowercase()).collect();
    programs
        .iter()
        .find(|(key, name, _)| {
            let n = name.to_lowercase();
            (!code.is_empty() && key.to_lowercase() == code)
                || (!n.is_empty() && names.iter().any(|x| n == *x || n.starts_with(&format!("{x} "))))
        })
        .map(|(_, _, v)| if v.is_empty() { "installed".into() } else { v.clone() })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------------------- install

pub fn install(app: &mut DesktopApp, report: Report, cancel: &AtomicBool) -> Result<String> {
    let Some(inst) = app.installer.clone().filter(|i| !i.url.is_empty() && i.sha256.len() == 64) else {
        bail!("the Store's recipe has no verifiable installer for this PC");
    };
    let ext = match inst.kind.as_str() {
        "msi" | "wix" => "msi",
        "msix" | "appx" => &inst.kind,
        _ => "exe",
    };
    let safe: String =
        app.title.chars().map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' }).collect();
    let dest = DOWNLOAD_DIR.join(format!("{safe}_{}.{ext}", number(&app.version)));
    report("download", 0, 0, &format!("Downloading {} {}", app.title, app.version));
    let mb = |n: f64| n / 1048576.0;
    let show = |d: u64, t: u64, s: f64| {
        report("download", d, t, &format!("{:.0} / {:.0} MB  ({:.1} MB/s)", mb(d as f64), mb(t as f64), mb(s)))
    };
    fetch(&inst.url, &dest, 0, &inst.sha256, Algo::Sha256, &show, cancel)?;
    report("verify", 0, 0, "Checking the installer's signature");
    // held open so nothing can change the file between this check and the installer starting
    let (lock, digest) = secure::lock_and_hash(&dest)?;
    let (signed, why) = winapps::authenticode_valid(&dest);
    if !signed || digest != inst.sha256 {
        drop(lock);
        let _ = std::fs::remove_file(&dest);
        bail!("the installer isn't validly signed - deleted ({why})");
    }
    report("install", 0, 0, "Installing (SHA-256 matched the Store's recipe, signature valid)");
    match ext {
        "msi" => {
            let mut c = Command::new(SYSTEM32.join("msiexec.exe"));
            c.arg("/i").arg(&dest).args(["/qn", "/norestart"]);
            finish(win::run(&mut c, 1800, None)?.map(|r| r.0), &inst)?;
        }
        "exe" => finish(run_exe(&dest, &inst.silent)?, &inst)?,
        _ => winapps::install(&dest, &[], InstallOptions { timeout: 1800, ..Default::default() }, &|_| {}).map_err(Error::Msg)?,
    }
    drop(lock);
    let _ = std::fs::remove_file(&dest);
    track(app);
    let now = installed_version(app);
    app.installed_version = if now.is_empty() { app.version.clone() } else { now };
    report("done", 1, 1, &format!("Installed {}", app.installed_version));
    Ok(app.installed_version.clone())
}

fn run_exe(file: &Path, args: &str) -> Result<Option<i32>> {
    let mut c = Command::new(file);
    c.raw_arg(args).current_dir(&*DOWNLOAD_DIR);
    let child = match c.creation_flags(win::NO_WINDOW).spawn() {
        Ok(mut child) => {
            let end = std::time::Instant::now() + std::time::Duration::from_secs(1800);
            while std::time::Instant::now() < end {
                if let Some(s) = child.try_wait()? {
                    return Ok(s.code());
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            return Ok(None);
        }
        Err(e) if e.raw_os_error() != Some(NEEDS_ADMIN) => return Err(e.into()),
        // the installer itself insists on admin: let Windows show its normal prompt
        Err(_) => win::shell_exec("open", &file.to_string_lossy(), args, &DOWNLOAD_DIR.to_string_lossy(), 1, true),
    };
    match child {
        Err(1223) => bail!("cancelled at the admin prompt"),
        Err(e) => bail!("couldn't start the installer (error {e})"),
        Ok(h) => unsafe {
            let mut code = 0;
            let done = WaitForSingleObject(h, 1_800_000) == WAIT_OBJECT_0;
            let _ = GetExitCodeProcess(h, &mut code);
            let _ = CloseHandle(h);
            Ok(done.then_some(code as i32))
        },
    }
}

fn finish(code: Option<i32>, inst: &Installer) -> Result<()> {
    match code {
        // 3010 / 1641: done, wants a restart
        Some(0 | 3010 | 1641) => Ok(()),
        Some(c) if inst.success_codes.contains(&c.into()) => Ok(()),
        Some(c) => bail!("the installer ended with code {c}"),
        None => bail!("the installer took longer than 30 minutes"),
    }
}

// ----------------------------------------------------------------------------------- desktop apps Storely installed

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tracked {
    pub title: String,
    pub publisher: String,
    pub names: Vec<String>,
}

fn track_file() -> PathBuf {
    DATA_DIR.join("desktop_apps.json")
}

/// product id -> what it is
pub fn tracked() -> BTreeMap<String, Tracked> {
    read_json(&track_file()).unwrap_or_default()
}

fn track(app: &DesktopApp) {
    let mut t = tracked();
    let e = Tracked { title: app.title.clone(), publisher: app.publisher.clone(), names: app.names.clone() };
    t.insert(app.product_id.clone(), e);
    let _ = write_json(&track_file(), &t);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn right_installer_for_this_pc_and_country() {
        let i = json!([
            {"Architecture": "arm64", "InstallerUrl": "arm"},
            {"Architecture": "x86", "InstallerUrl": "x86", "Scope": "user"},
            {"Architecture": "x64", "InstallerUrl": "machine", "Scope": "machine"},
            {"Architecture": "x64", "InstallerUrl": "de", "Scope": "user", "InstallerLocale": "de-DE"},
            {"Architecture": "x64", "InstallerUrl": "en", "Scope": "user", "InstallerLocale": "en-US", "InstallerType": "Nullsoft"},
            {"Architecture": "x64", "InstallerUrl": "us-only", "InstallerLocale": "en-US", "Markets": {"AllowedMarkets": ["US"]}}]);
        let p = pick(&i, "GB", "x64").unwrap();
        assert_eq!((p.url.as_str(), p.silent.as_str()), ("en", "/S"));
        assert_eq!(pick(&i, "GB", "arm64").unwrap().url, "arm");
        let banned = json!([{"Markets": {"ExcludedMarkets": ["GB"]}}]);
        assert!(pick(&banned, "GB", "x64").is_none() && pick(&banned, "US", "x64").is_some());
    }

    #[test]
    fn recipe_and_versions() {
        let r = json!({"Versions": [{"PackageVersion": "2.0", "DefaultLocale": {"PackageName": "Foo", "Publisher": "Bar"},
            "Installers": [{"ProductCode": "{X}", "AppsAndFeaturesEntries": [{"DisplayName": "Foo Desktop"}, {"DisplayName": "Foo"}]}]}]});
        let mut a = read_recipe(&r, "XP1", "GB");
        assert_eq!(a.names, ["Foo", "Foo Desktop"]);
        let prog = |k: &str, n: &str, v: &str| (k.to_string(), n.to_string(), v.to_string());
        assert_eq!(find_installed(&a, &[prog("z", "Football", "9"), prog("y", "foo 1.9", "1.9")]), "1.9");
        assert_eq!(find_installed(&a, &[prog("{x}", "Renamed", "")]), "installed");
        assert_eq!(find_installed(&a, &[prog("z", "Football", "9")]), "");
        a.installed_version = "1.9".into();
        assert!(a.update_available());
        a.installed_version = "2.0.0 (x)".into();
        assert!(a.update_available() == (vtuple("2.0") > vtuple("2.0.0")));
        a.installed_version.clear();
        assert!(!a.update_available());
        assert_eq!((number("v1.2 (build 34)").as_str(), number("beta").as_str()), ("1.2.34", "0"));
    }

    #[test]
    fn nothing_without_a_checksum_is_installed() {
        let inst = Installer { url: "http://127.0.0.1:9/x".into(), ..Default::default() };
        let mut a = DesktopApp { installer: Some(inst), ..Default::default() };
        let e = install(&mut a, &crate::engine::quiet, &AtomicBool::new(false)).unwrap_err().to_string();
        assert!(e.contains("no verifiable installer"));
    }

    #[test]
    fn unsigned_installer_is_deleted_even_when_the_checksum_matches() {
        let data = std::sync::Arc::new(b"MZ not really".to_vec());
        let sha = crate::download::digest_of(&data[..], Algo::Sha256).unwrap();
        let (url, _) = crate::download::tests::serve(data, 0, 0);
        let inst = Installer { url, sha256: sha, kind: "exe".into(), ..Default::default() };
        let mut a = DesktopApp { title: "Un/signed".into(), version: "1".into(), installer: Some(inst), ..Default::default() };
        let e = install(&mut a, &crate::engine::quiet, &AtomicBool::new(false)).unwrap_err().to_string();
        assert!(e.contains("isn't validly signed") && !DOWNLOAD_DIR.join("Un_signed_1.exe").exists(), "{e}");
    }

    #[test]
    fn exit_codes() {
        let i = Installer { success_codes: vec![5], ..Default::default() };
        assert!([0, 3010, 1641, 5].iter().all(|c| finish(Some(*c), &i).is_ok()));
        assert!(finish(Some(1), &i).is_err() && finish(None, &i).is_err());
        assert!(!programs().is_empty());
    }
}
