//! Who can change a file or folder? Makes sure admin/SYSTEM work only ever runs code and reads results that standard
//! users cannot tamper with (installed copy under Program Files, protected ProgramData folder).

use std::fs::File;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
    GetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
};
use windows::Win32::Storage::FileSystem::CreateDirectoryW;
use windows::core::PWSTR;

use crate::download::{Algo, digest_of};
use crate::error::{Result, bail};
use crate::win::wide;

const SYSTEM: &str = "S-1-5-18";
const ADMINS: &str = "S-1-5-32-544";
const TRUSTED_INSTALLER: &str = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";
/// write data / append, write EA, delete child, delete, change permissions, take ownership, generic all/write
const WRITE_MASK: u32 = 0x2 | 0x4 | 0x10 | 0x40 | 0x10000 | 0x40000 | 0x80000 | 0x1000_0000 | 0x4000_0000;
/// SYSTEM + Administrators full; Users read; inheritance from ProgramData blocked
pub const PROTECTED_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)";

fn sid(token: &str) -> &str {
    match token {
        "SY" => SYSTEM,
        "BA" => ADMINS,
        "AU" => "S-1-5-11",
        "BU" => "S-1-5-32-545",
        "WD" => "S-1-1-0",
        "IU" => "S-1-5-4",
        "CO" => "S-1-3-0",
        "OW" => "S-1-3-4",
        "AC" => "S-1-15-2-1",
        t => t,
    }
}

fn trusted(s: &str) -> bool {
    [SYSTEM, ADMINS, TRUSTED_INSTALLER].contains(&s)
}

/// Rights text -> access mask. None = something this check doesn't know, which callers treat as "can write".
fn mask(rights: &str) -> Option<u32> {
    if let Some(h) = rights.strip_prefix("0x").or_else(|| rights.strip_prefix("0X")) {
        return u32::from_str_radix(h, 16).ok();
    }
    if rights.len() % 2 != 0 || !rights.is_ascii() {
        return None;
    }
    rights.as_bytes().chunks(2).try_fold(0, |m, r| {
        Some(
            m | match r {
                b"GA" => 0x1000_0000,
                b"GW" => 0x4000_0000,
                b"GR" => 0x8000_0000,
                b"GX" => 0x2000_0000,
                b"RC" => 0x20000,
                b"SD" => 0x10000,
                b"WD" => 0x40000,
                b"WO" => 0x80000,
                b"FA" => 0x1F01FF,
                b"FR" => 0x120089,
                b"FW" => 0x120116,
                b"FX" => 0x1200A0,
                b"CC" => 0x1,
                b"DC" => 0x2,
                b"LC" => 0x4,
                b"SW" => 0x8,
                b"RP" => 0x10,
                b"WP" => 0x20,
                b"DT" => 0x40,
                b"LO" => 0x80,
                b"CR" => 0x100,
                _ => return None,
            },
        )
    })
}

fn sddl(path: &Path) -> Result<String> {
    let info = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    unsafe {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let e = GetNamedSecurityInfoW(&wide(path), SE_FILE_OBJECT, info, None, None, None, None, &mut sd);
        if e.0 != 0 {
            bail!("can't read permissions of {} (error {})", path.display(), e.0);
        }
        let mut s = PWSTR::null();
        let r = ConvertSecurityDescriptorToStringSecurityDescriptorW(sd, SDDL_REVISION_1, info, &mut s, None);
        LocalFree(Some(HLOCAL(sd.0)));
        r?;
        let out = s.to_string().unwrap_or_default();
        LocalFree(Some(HLOCAL(s.0 as _)));
        Ok(out)
    }
}

/// Accounts other than SYSTEM / Administrators / TrustedInstaller that can change `path` (or own it).
/// Empty = only admins can change it.
pub fn untrusted_writers(path: &Path) -> Result<Vec<String>> {
    Ok(writers_in(&sddl(path)?))
}

pub fn writers_in(sddl: &str) -> Vec<String> {
    static OWNER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^O:([^:]+?)(?:[DGS]:|$)").unwrap());
    static ACE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\(([^;()]*);([^;()]*);([^;()]*);[^;()]*;[^;()]*;([^;()]*)(?:;[^()]*)?\)").unwrap()
    });
    let mut out = Vec::new();
    match OWNER.captures(sddl).map(|m| sid(m.get(1).unwrap().as_str()).to_string()) {
        Some(o) if trusted(&o) => {}
        Some(o) => out.push(format!("owner {o}")),
        None => out.push("owner unknown".into()),
    }
    let dacl = sddl.find("D:").map_or("", |i| &sddl[i..]);
    if dacl.is_empty() || dacl.starts_with("D:NO_ACCESS_CONTROL") {
        out.push("no permissions set (everyone has full access)".into());
        return out;
    }
    let aces: Vec<_> = ACE.captures_iter(dacl).collect();
    // an entry we couldn't read: assume the worst
    if aces.len() != dacl.matches('(').count() {
        out.push("permissions this check can't read".into());
        return out;
    }
    for a in aces {
        // deny / inherit-only entries grant nothing here; any other type is judged by what it grants
        if ["D", "OD", "XD"].contains(&&a[1]) || a[2].as_bytes().chunks(2).any(|f| f == b"IO") {
            continue;
        }
        let who = sid(&a[4]);
        if !trusted(who) && mask(&a[3]).is_none_or(|m| m & WRITE_MASK != 0) {
            out.push(who.to_string());
        }
    }
    out
}

pub fn is_reparse(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|m| m.file_attributes() & 0x400 != 0)
}

pub fn protected(path: &Path) -> bool {
    path.exists() && !is_reparse(path) && untrusted_writers(path).is_ok_and(|w| w.is_empty())
}

/// Open a file so nobody can write to, replace or delete it while the handle lives, and hash (SHA-256) what's in it.
pub fn lock_and_hash(path: &Path) -> Result<(File, String)> {
    const FILE_SHARE_READ: u32 = 1;
    let f = File::options().read(true).share_mode(FILE_SHARE_READ).open(path)?;
    let digest = digest_of(&f, Algo::Sha256)?;
    Ok((f, digest))
}

/// Create `path` so only SYSTEM/Administrators can write to it (must run elevated). A folder already there that could
/// have been tampered with is moved aside untouched - never deleted - and a fresh one made. Returns what was done.
pub fn ensure_protected_dir(path: &Path) -> Result<Vec<String>> {
    let mut notes = Vec::new();
    if path.symlink_metadata().is_ok() {
        if protected(path) {
            return Ok(notes);
        }
        let stamp = crate::win::local_time(crate::win::unix_now(), "%Y%m%d-%H%M%S");
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let aside = path.with_file_name(format!("{name}.untrusted-{stamp}"));
        std::fs::rename(path, &aside)?;
        notes.push(format!("moved an unsafe {} aside to {}", path.display(), aside.display()));
    }
    unsafe {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        ConvertStringSecurityDescriptorToSecurityDescriptorW(&wide(PROTECTED_SDDL), SDDL_REVISION_1, &mut sd, None)?;
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        let r = CreateDirectoryW(&wide(path), Some(&sa));
        LocalFree(Some(HLOCAL(sd.0)));
        r?;
    }
    if !protected(path) {
        bail!("{} was created but is not protected: {:?}", path.display(), untrusted_writers(path));
    }
    Ok(notes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::{PROGRAM_DATA, SYSTEM32};

    #[test]
    fn writers_table() {
        let none: [&str; 0] = [];
        assert_eq!(writers_in("O:BAD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICIIO;GA;;;CO)(A;OICI;0x1200a9;;;BU)"), none);
        assert_eq!(
            writers_in("O:S-1-5-21-1-2-3-1001D:AI(A;ID;FA;;;BA)(A;OICIID;0x1301bf;;;AU)(A;ID;0x1200a9;;;BU)"),
            ["owner S-1-5-21-1-2-3-1001", "S-1-5-11"]
        );
        assert_eq!(writers_in("O:SYD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;CI;DCLCRPCR;;;BU)"), ["S-1-5-32-545"]);
        assert!(!writers_in("O:BAD:NO_ACCESS_CONTROL").is_empty());
        assert_eq!(writers_in("O:BAD:(A;;FA;;;WD)"), ["S-1-1-0"]);
    }

    #[test]
    fn unusual_entries_fail_closed() {
        assert!(!writers_in("O:BAD:(A;;FA;;;SY)(XA;;FA;;;BU;(Exists X))").is_empty());
        assert!(!writers_in("O:BAD:(A;;FA;;;SY)(garbled)").is_empty());
        assert!(writers_in("O:BAD:(A;;FA;;;SY)(D;;FA;;;BU)").is_empty());
        assert!(!writers_in("D:(A;;FA;;;SY)").is_empty(), "no owner");
        assert!(!writers_in("O:BAD:(A;;ZZ;;;BU)").is_empty(), "rights this check doesn't know");
        assert!(!writers_in("").is_empty());
    }

    #[test]
    fn a_locked_file_cannot_be_swapped() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.exe");
        std::fs::write(&p, "abc").unwrap();
        let (lock, digest) = lock_and_hash(&p).unwrap();
        assert_eq!(digest, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert!(std::fs::write(&p, "x").is_err() && std::fs::remove_file(&p).is_err());
        assert!(std::fs::rename(&p, d.path().join("b.exe")).is_err() && std::fs::read(&p).is_ok());
        drop(lock);
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn protected_sddl_is_itself_protected() {
        assert!(writers_in(&format!("O:BA{PROTECTED_SDDL}")).is_empty());
    }

    #[test]
    fn real_acls() {
        assert!(untrusted_writers(&SYSTEM32).unwrap().is_empty());
        assert!(untrusted_writers(&PROGRAM_DATA).unwrap().contains(&"S-1-5-32-545".to_string()));
        assert!(!protected(&std::env::temp_dir()));
        assert!(untrusted_writers(Path::new(r"C:\no\such\thing")).is_err());
    }
}
