//! Which drive Store apps install to, and moving installed apps between drives.
//!
//! Reading the list and moving an app need no admin; adding a drive, bringing one online and changing Windows' default
//! do (and Windows can report success for that last one without doing it, so the result is always re-read).
//! Windows identifies volumes by their GUID, and a stale record can carry another disk's GUID, so volumes are matched
//! by store path and checked against the drive's real GUID.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};
use windows::Management::Deployment::{DeploymentOptions, PackageManager, PackageVolume};
use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetVolumeInformationW, GetVolumeNameForVolumeMountPointW};
use windows::core::HSTRING;

use crate::error::{Error, Result, bail};
use crate::paths::{DATA_DIR, read_json, write_json};
use crate::{secure, win, winapps};

const ERRORS: [(&str, &str); 4] = [
    ("0x80073D0B", "Windows can't move apps that came with Windows"),
    ("0x80070005", "Windows needs admin rights for this"),
    ("0x80073D02", "The app is open - close it and try again"),
    ("0x80070070", "Not enough free space on that drive"),
];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Volume {
    /// \\?\Volume{guid} as Windows' app installer knows it
    pub name: String,
    /// package store, e.g. F:\WindowsApps
    pub path: String,
    /// 'F' (None when mounted without a letter)
    pub drive: Option<char>,
    pub is_default: bool,
    pub is_offline: bool,
    pub is_system: bool,
    /// the record's GUID isn't the disk now at that letter: a stale record
    pub wrong_disk: bool,
    pub free: u64,
    pub total: u64,
}

impl Volume {
    pub fn usable(&self) -> bool {
        !self.is_offline && !self.wrong_disk
    }

    pub fn label(&self) -> String {
        self.drive.map_or_else(|| self.path.clone(), |d| format!("{d}:"))
    }
}

/// 'g', 'G:', 'G:\' -> 'G'
pub fn drive_letter(s: &str) -> Result<char> {
    let mut c = s.chars();
    match (c.next(), c.as_str()) {
        (Some(d), "" | ":" | ":\\" | "\\") if d.is_ascii_alphabetic() => Ok(d.to_ascii_uppercase()),
        _ => bail!("not a drive letter: {s:?}"),
    }
}

fn drive_of(path: &str) -> Option<char> {
    win::anchor(path).and_then(|a| a.chars().next()).map(|c| c.to_ascii_uppercase())
}

/// The real \\?\Volume{guid} of the disk at a drive letter (None when there's no disk there).
fn volume_guid(d: char) -> Option<String> {
    let mut buf = [0u16; 64];
    unsafe { GetVolumeNameForVolumeMountPointW(&HSTRING::from(format!("{d}:\\")), &mut buf) }.ok()?;
    let n = buf.iter().position(|c| *c == 0)?;
    Some(String::from_utf16_lossy(&buf[..n]).trim_end_matches('\\').to_string())
}

/// name, path, offline, system, default - as Windows reports them
type Raw = (String, String, bool, bool, bool);

fn assess(raw: Vec<Raw>, guid_of: impl Fn(char) -> Option<String>, usage: impl Fn(char) -> Option<(u64, u64)>) -> Vec<Volume> {
    raw.into_iter()
        .map(|(name, path, is_offline, is_system, is_default)| {
            let drive = drive_of(&path);
            let real = drive.and_then(&guid_of);
            let wrong_disk =
                real.is_some_and(|r| !name.is_empty() && !r.eq_ignore_ascii_case(name.trim_end_matches('\\')));
            let (free, total) = drive.filter(|_| !is_offline && !wrong_disk).and_then(&usage).unwrap_or_default();
            Volume { name, path, drive, is_default, is_offline, is_system, wrong_disk, free, total }
        })
        .collect()
}

fn native() -> windows::core::Result<Vec<PackageVolume>> {
    Ok(PackageManager::new()?.FindPackageVolumes()?.into_iter().collect())
}

pub fn volumes() -> Result<Vec<Volume>> {
    let default = PackageManager::new()?.GetDefaultPackageVolume().and_then(|v| v.PackageStorePath()).unwrap_or_default();
    let raw = native()?
        .iter()
        .filter_map(|v| {
            let path = v.PackageStorePath().ok()?;
            let is_default = !path.is_empty() && path == default;
            Some((v.Name().ok()?.to_string(), path.to_string(), v.IsOffline().ok()?, v.IsSystemVolume().ok()?, is_default))
        })
        .collect();
    Ok(assess(raw, volume_guid, |d| win::disk_usage(Path::new(&format!("{d}:\\")))))
}

fn for_drive(d: char, vols: &[Volume]) -> Option<&Volume> {
    vols.iter().find(|v| v.drive == Some(d) && v.usable())
}

fn handle(path: &str) -> Result<PackageVolume> {
    native()?
        .into_iter()
        .find(|v| v.PackageStorePath().is_ok_and(|p| p.to_string().eq_ignore_ascii_case(path)))
        .ok_or_else(|| Error::msg(format!("{path} is not an app drive Windows knows")))
}

/// Why a drive can't hold Store apps: must be a local NTFS disk.
pub fn check_drive(d: char) -> Result<()> {
    let root = HSTRING::from(format!("{d}:\\"));
    // 2 = removable, 3 = fixed
    if !matches!(unsafe { GetDriveTypeW(&root) }, 2 | 3) {
        bail!("{d}: is not a local disk");
    }
    let mut fs = [0u16; 32];
    if unsafe { GetVolumeInformationW(&root, None, None, None, None, Some(&mut fs)) }.is_err() {
        bail!("{d}: can't be read");
    }
    let fs = String::from_utf16_lossy(&fs).trim_end_matches('\0').to_string();
    if !fs.eq_ignore_ascii_case("NTFS") {
        bail!("{d}: is {} - Store apps need an NTFS drive", if fs.is_empty() { "not formatted" } else { &fs });
    }
    Ok(())
}

fn plain(e: impl ToString) -> String {
    let text = e.to_string();
    let low = text.to_lowercase();
    match ERRORS.iter().find(|(c, _)| low.contains(&c.to_lowercase())) {
        Some((c, m)) => format!("{m} ({c})"),
        None => text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or(&text).chars().take(300).collect(),
    }
}

// ------------------------------------------------------------------------------------ default install drive (admin)

/// Make a drive Windows' default for new Store apps. Needs admin (one prompt).
pub fn add_and_set_default(letter: &str) -> Result<String> {
    let d = drive_letter(letter)?;
    check_drive(d)?;
    let vols = volumes()?;
    if vols.iter().any(|v| v.is_default && v.drive == Some(d) && v.usable()) {
        return Ok(format!("New apps already install to {d}:"));
    }
    if vols.iter().any(|v| v.drive == Some(d) && v.wrong_disk) && for_drive(d, &vols).is_none() {
        bail!(
            "Windows has an out-of-date app-storage record for {d}: that points at a different disk. Remove it in \
             Settings > System > Storage > Advanced storage settings > Where new content is saved, then try again"
        );
    }
    let r = crate::admin::app_volume(d);
    if !r.ok {
        bail!("{}", r.problem("couldn't change the install drive"));
    }
    Ok(format!("New apps will install to {d}:"))
}

/// The admin side of `add_and_set_default` (run by the helper). Returns what it did.
pub fn apply_default(d: char) -> Result<Vec<String>> {
    check_drive(d)?;
    let pm = PackageManager::new()?;
    let mut steps = vec![];
    let mut vols = volumes()?;
    if for_drive(d, &vols).is_none() && !vols.iter().any(|v| v.drive == Some(d) && !v.wrong_disk) {
        if vols.iter().any(|v| v.drive == Some(d)) {
            bail!("{d}: has an out-of-date app-storage record for another disk");
        }
        let store = format!("{d}:\\WindowsApps");
        // a WindowsApps folder that's already there but wasn't made by Windows/an admin could have been planted by a
        // standard user (with permissions of their choosing) to sit under every app installed to this drive
        let p = Path::new(&store);
        if p.symlink_metadata().is_ok()
            && (secure::is_reparse(p) || secure::untrusted_writers(p)?.iter().any(|w| w.starts_with("owner")))
        {
            bail!("{store} already exists and wasn't created by Windows - rename or remove it first, then try again");
        }
        pm.AddPackageVolumeAsync(&HSTRING::from(&store))
            .and_then(|op| op.get())
            .map_err(|e| Error::msg(format!("couldn't add {d}: for apps: {}", plain(Error::from(e)))))?;
        steps.push(format!("added {store}"));
        vols = volumes()?;
    }
    let target = vols
        .iter()
        .find(|v| v.drive == Some(d) && !v.wrong_disk)
        .ok_or_else(|| Error::msg(format!("Windows didn't register {d}: for apps")))?;
    let vol = handle(&target.path)?;
    if target.is_offline {
        pm.SetPackageVolumeOnlineAsync(&vol)
            .and_then(|op| op.get())
            .map_err(|e| Error::msg(format!("couldn't bring {d}: online: {}", plain(Error::from(e)))))?;
        steps.push(format!("mounted {}", target.path));
    }
    let set = pm.SetDefaultPackageVolume(&vol);
    let now = volumes()?.into_iter().find(|v| v.is_default).map(|v| v.path).unwrap_or_default();
    if set.is_err() || !now.eq_ignore_ascii_case(&target.path) {
        let why = set.err().map_or("unchanged".into(), |e| plain(Error::from(e)));
        bail!("Windows didn't accept {d}: as the install drive: {why}");
    }
    steps.push(format!("default install drive: {}", target.path));
    Ok(steps)
}

// ------------------------------------------------------------------------------------ moving an installed app

fn is_full_name(s: &str) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"\A[A-Za-z0-9.\-]{3,50}_\d{1,5}(\.\d{1,5}){3}_(x86|x64|arm|arm64|neutral)_[A-Za-z0-9.\-~]{0,30}_[0-9a-hjkmnp-tv-z]{13}\z",
        )
        .unwrap()
    });
    RE.is_match(s)
}

/// Move an installed app (and its data) to another app drive Windows already knows about.
pub fn move_app(full_name: &str, volume_path: &str) -> Result<String> {
    if !is_full_name(full_name) {
        bail!("not a Windows app package name: {full_name:?}");
    }
    let vols = volumes()?;
    let Some(target) = vols.iter().find(|v| v.usable() && v.path.eq_ignore_ascii_case(volume_path)) else {
        bail!("{volume_path} is not an app drive Windows can use right now");
    };
    let at = || -> Result<Option<String>> {
        Ok(winapps::installed()?.into_iter().find(|p| p.full_name.eq_ignore_ascii_case(full_name)).map(|p| p.location))
    };
    let Some(before) = at()? else { bail!("that app isn't installed for this user") };
    if drive_of(&before) == target.drive {
        return Ok(format!("already on {}", target.label()));
    }
    let vol = handle(&target.path)?;
    let op = PackageManager::new()?.MovePackageToVolumeAsync(&HSTRING::from(full_name), DeploymentOptions::None, &vol);
    winapps::wait(op, 3600, &|_| {}).map_err(|e| Error::Msg(plain(e)))?;
    let after = at()?.unwrap_or_default();
    if drive_of(&after) != target.drive {
        bail!("Windows reported success but the app is still at {}", if after.is_empty() { before } else { after });
    }
    Ok(format!("moved to {}", target.label()))
}

// ------------------------------------------------------------------------------------ Storely's own install target

fn pref_file() -> PathBuf {
    DATA_DIR.join("volume.json")
}

/// Store path of the drive the user picked in Storely for new installs ("" = Windows' default).
pub fn preferred_path() -> String {
    read_json::<Value>(&pref_file()).and_then(|v| v["path"].as_str().map(str::to_string)).unwrap_or_default()
}

pub fn set_preferred(path: &str) -> Result<()> {
    let mut path = path.to_string();
    if !path.is_empty() {
        match volumes()?.into_iter().find(|v| v.usable() && v.path.eq_ignore_ascii_case(&path)) {
            Some(v) => path = v.path,
            None => bail!("{path} is not an app drive Windows can use right now"),
        }
    }
    Ok(write_json(&pref_file(), &json!({"path": path}))?)
}

fn chosen<'a>(pref: &str, vols: &'a [Volume]) -> Option<&'a Volume> {
    vols.iter().find(|v| !pref.is_empty() && v.usable() && !v.is_default && v.path.eq_ignore_ascii_case(pref))
}

/// The drive the user picked when it's not Windows' default and is there right now. None = let Windows decide: a busy
/// Windows or an unplugged drive must never stop an install.
pub fn install_volume() -> Option<PackageVolume> {
    let pref = preferred_path();
    if pref.is_empty() {
        return None;
    }
    handle(&chosen(&pref, &volumes().ok()?)?.path).ok()
}

/// Root of the drive a NEW app unpacks to, e.g. "C:\".
pub fn install_drive() -> PathBuf {
    let system = win::anchor(&crate::paths::SYSTEM32.to_string_lossy()).unwrap_or_else(|| "C:\\".into());
    let pref = win::anchor(&preferred_path()).filter(|r| Path::new(r).exists());
    pref.unwrap_or(system).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(name: &str, path: &str, off: bool, default: bool) -> Raw {
        (name.into(), path.into(), off, false, default)
    }

    #[test]
    fn letters() {
        for ok in ["g", "G:", "G:\\"] {
            assert_eq!(drive_letter(ok).unwrap(), 'G');
        }
        for bad in ["", "GG", "1", "G:\\x", "G:;", "é"] {
            assert!(drive_letter(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn stale_and_offline_records_are_not_usable() {
        let vols = assess(
            vec![
                raw(r"\\?\Volume{c}", r"C:\Program Files\WindowsApps", false, true),
                raw(r"\\?\Volume{G}\", r"J:\WindowsApps", false, false),
                raw(r"\\?\Volume{g}", r"G:\WindowsApps", false, false),
                raw(r"\\?\Volume{h}", r"H:\WindowsApps", true, false),
            ],
            |d| Some(format!(r"\\?\Volume{{{}}}", d.to_ascii_lowercase())),
            |_| Some((5, 10)),
        );
        assert_eq!(vols.iter().map(Volume::usable).collect::<Vec<_>>(), [true, false, true, false]);
        assert!(vols[1].wrong_disk && vols[1].total == 0 && vols[2].total == 10);
        assert!(for_drive('J', &vols).is_none() && for_drive('G', &vols).is_some());
        assert_eq!(chosen(r"g:\windowsapps", &vols).unwrap().label(), "G:");
        assert!(chosen(r"C:\Program Files\WindowsApps", &vols).is_none(), "already Windows' default");
        assert!(chosen(r"H:\WindowsApps", &vols).is_none() && chosen("", &vols).is_none());
    }

    #[test]
    fn move_checks_its_input() {
        assert!(is_full_name("Foo.App_1.2.3.4_x64__8wekyb3d8bbwe"));
        for bad in ["Foo", "Foo.App_1.2.3.4_x64__8wekyb3d8bbwe'; x", ""] {
            assert!(move_app(bad, "x").unwrap_err().to_string().contains("not a Windows app"));
        }
    }

    #[test]
    fn errors_are_plain() {
        assert_eq!(plain("boom 0x80070005: x"), "Windows needs admin rights for this (0x80070005)");
        assert_eq!(plain("\n  odd\nmore"), "odd");
    }

    #[test]
    fn this_pcs_drives() {
        let v = volumes().unwrap();
        assert_eq!(v.iter().filter(|v| v.is_default).count(), 1);
        assert!(v.iter().any(|v| v.is_system && v.usable() && v.total > 0));
        assert!(check_drive('C').is_ok() && install_drive().exists());
    }
}
