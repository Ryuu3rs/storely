//! Self-update from GitHub releases. The installers aren't Authenticode-signed, so each release carries a SHA256SUMS
//! file signed with our own Ed25519 key; an installer is only used if its hash is in a file whose signature checks out
//! against PUBLIC_KEY below.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{LazyLock, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use ed25519_dalek::{Signature, VerifyingKey};
use regex::Regex;
use serde_json::Value;
use ureq::http::Uri;
use windows::Win32::System::SystemInformation::IMAGE_FILE_MACHINE;
use windows::Win32::System::Threading::{GetCurrentProcess, IsWow64Process2};

use crate::catalog::{int, list, text};
use crate::download::{Algo, Progress, file_digest, save_hashed};
use crate::error::{Error, Result, bail};
use crate::paths::{DATA_DIR, VERSION};
use crate::{net, secure, win};

const PUBLIC_KEY: &str = "ubvt+a62M+KViQMsqAg8PqL3P0ru7s65A/DzH/B/3rM=";
const REPO: &str = "Ryuu3rs/storely";
const HOSTS: [&str; 4] =
    ["github.com", "api.github.com", "objects.githubusercontent.com", "release-assets.githubusercontent.com"];
const INSTALLER_ARGS: &str = "/SP- /SILENT /SUPPRESSMSGBOXES /NORESTART /CLOSEAPPLICATIONS";
const MAX_REDIRECTS: usize = 5;
const MAX_SMALL: u64 = 64 * 1024;

pub static UPDATE_DIR: LazyLock<PathBuf> = LazyLock::new(|| DATA_DIR.join("updates"));

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: String,
    pub notes: String,
    pub installer_url: String,
    pub size: u64,
    pub sums_url: String,
    pub sig_url: String,
    pub page_url: String,
}

fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\Av?(\d+)\.(\d+)\.(\d+)\z").unwrap());
    let m = RE.captures(s.trim())?;
    Some((m[1].parse().ok()?, m[2].parse().ok()?, m[3].parse().ok()?))
}

/// "arm64" on an ARM PC (even when this copy runs under x64 emulation), else "x64".
fn machine_arch() -> &'static str {
    let (mut p, mut native) = (IMAGE_FILE_MACHINE::default(), IMAGE_FILE_MACHINE::default());
    let ok = unsafe { IsWow64Process2(GetCurrentProcess(), &mut p, Some(&mut native)) }.is_ok();
    if ok && native.0 == 0xAA64 { "arm64" } else { "x64" }
}

fn allowed(url: &str) -> bool {
    let Ok(u) = url.parse::<Uri>() else { return false };
    u.scheme_str() == Some("https")
        && u.host().is_some_and(|h| HOSTS.contains(&h.to_lowercase().as_str()))
        && u.authority().is_some_and(|a| !a.as_str().contains('@'))
        && matches!(u.port_u16(), None | Some(443))
}

/// GET that follows redirects itself, refusing any hop outside HOSTS.
fn get(url: &str, accept: Option<&str>, timeout: u64) -> Result<ureq::http::Response<ureq::Body>> {
    let mut url = url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        if !allowed(&url) {
            bail!("the update came from an unexpected address ({}) - not used", net::host(&url).unwrap_or(url));
        }
        let r = net::get_once(&url, accept, timeout)?;
        if !r.status().is_redirection() {
            return Ok(r);
        }
        let to = r.headers().get("location").and_then(|l| l.to_str().ok()).unwrap_or("").to_string();
        // GitHub always gives full addresses, or a path on the same site
        url = if to.starts_with('/') && !to.starts_with("//") {
            format!("https://{}{to}", net::host(&url).unwrap_or_default())
        } else {
            to
        };
    }
    bail!("too many redirects while fetching the update")
}

/// The release in a GitHub API answer, if it is newer than `current` and has everything needed for `arch`.
fn parse_release(d: &Value, current: &str, arch: &str) -> Option<Release> {
    if d["draft"] == true || d["prerelease"] == true {
        return None;
    }
    let v = parse_version(d["tag_name"].as_str()?)?;
    if v <= parse_version(current)? {
        return None;
    }
    let version = format!("{}.{}.{}", v.0, v.1, v.2);
    let asset = |name: &str| list(&d["assets"]).find(|a| a["name"] == name);
    let url = |a: &Value| a["browser_download_url"].as_str().filter(|u| allowed(u)).map(str::to_string);
    let inst = asset(&installer_name(&version, arch))?;
    Some(Release {
        installer_url: url(inst)?,
        size: int(&inst["size"]),
        sums_url: url(asset("SHA256SUMS")?)?,
        sig_url: url(asset("SHA256SUMS.sig")?)?,
        notes: text(&d["body"]).trim().chars().take(4000).collect(),
        page_url: d["html_url"]
            .as_str()
            .filter(|u| allowed(u))
            .map_or_else(|| format!("https://github.com/{REPO}/releases"), str::to_string),
        version,
    })
}

fn installer_name(version: &str, arch: &str) -> String {
    format!("Storely-Setup-{version}.0-{arch}.exe")
}

/// The newest release if it is newer than this copy and has an installer for this PC. None when there is nothing
/// newer, no releases yet, GitHub is rate-limiting us, or we're offline.
pub fn check() -> Option<Release> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let mut r = get(&url, Some("application/vnd.github+json"), 15).ok()?;
    if !r.status().is_success() {
        return None;
    }
    let b = r.body_mut().with_config().limit(4 << 20).read_to_vec().ok()?;
    parse_release(&serde_json::from_slice(&b).ok()?, VERSION, machine_arch())
}

fn small(url: &str, what: &str) -> Result<Vec<u8>> {
    let mut r = get(url, None, 30)?;
    if !r.status().is_success() {
        bail!("couldn't download the update's {what} (HTTP {})", r.status().as_u16());
    }
    r.body_mut()
        .with_config()
        .limit(MAX_SMALL)
        .read_to_vec()
        .map_err(|_| Error::msg(format!("the update's {what} couldn't be read - not used")))
}

/// Err unless `sig` (base64) is `key`'s signature of `sums`.
fn verify_sums(key: &str, sums: &[u8], sig: &[u8]) -> Result<()> {
    let ok = || -> Option<()> {
        let key: [u8; 32] = B64.decode(key).ok()?.try_into().ok()?;
        let sig: Vec<u8> = sig.iter().copied().filter(|b| !b.is_ascii_whitespace()).collect();
        let sig = Signature::from_slice(&B64.decode(sig).ok()?).ok()?;
        VerifyingKey::from_bytes(&key).ok()?.verify_strict(sums, &sig).ok()
    };
    ok().ok_or_else(|| Error::msg("the update's signature doesn't check out, so it was not used"))
}

/// The hash listed for `name` in a (verified) SHA256SUMS file.
fn sha256_for(sums: &[u8], name: &str) -> Result<String> {
    for l in String::from_utf8_lossy(sums).lines() {
        if let Some((h, n)) = l.trim().split_once(' ')
            && h.len() == 64
            && h.bytes().all(|b| b.is_ascii_hexdigit())
            && n.strip_prefix([' ', '*']) == Some(name)
        {
            return Ok(h.to_lowercase());
        }
    }
    bail!("{name} isn't listed in the update's signed checksum file - not used")
}

/// installer file name -> sha256 it was verified against (this session)
static VERIFIED: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

fn remember(name: &str, digest: &str) {
    VERIFIED.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default().insert(name.into(), digest.into());
}

/// Download and verify `rel`'s installer; returns its path. Nothing unverified is left behind.
pub fn download(rel: &Release, progress: Progress, cancel: &AtomicBool) -> Result<PathBuf> {
    let name = rel.installer_url.rsplit('/').next().unwrap_or("").to_string();
    if ![installer_name(&rel.version, "x64"), installer_name(&rel.version, "arm64")].contains(&name) {
        bail!("unexpected installer name {name:?} - not used");
    }
    let (sums, sig) = (small(&rel.sums_url, "checksum file")?, small(&rel.sig_url, "signature")?);
    verify_sums(PUBLIC_KEY, &sums, &sig)?;
    let digest = sha256_for(&sums, &name)?;

    std::fs::create_dir_all(&*UPDATE_DIR)?;
    if secure::is_reparse(&UPDATE_DIR) {
        bail!("{} is a link, not a folder - not downloading there", UPDATE_DIR.display());
    }
    // older updates are of no use any more
    for e in std::fs::read_dir(&*UPDATE_DIR)?.flatten().filter(|e| e.file_name() != name.as_str()) {
        let _ = std::fs::remove_file(e.path());
    }
    let (dest, part) = (UPDATE_DIR.join(&name), UPDATE_DIR.join(format!("{name}.part")));
    if dest.is_file() && file_digest(&dest, Algo::Sha256)? == digest {
        remember(&name, &digest);
        return Ok(dest);
    }
    let _ = std::fs::remove_file(&dest);
    let go = || -> Result<()> {
        let r = get(&rel.installer_url, None, 3600)?;
        if !r.status().is_success() {
            bail!("couldn't download the update (HTTP {})", r.status().as_u16());
        }
        let total = if rel.size > 0 { rel.size } else { net::length(&r) };
        let max = if rel.size > 0 { rel.size } else { 500 << 20 };
        if save_hashed(r.into_body().into_reader(), &part, max, total, progress, cancel)? != digest {
            bail!("the downloaded update doesn't match its signed checksum - deleted");
        }
        Ok(std::fs::rename(&part, &dest)?)
    };
    go().inspect_err(|_| {
        let _ = std::fs::remove_file(&part);
    })?;
    remember(&name, &digest);
    Ok(dest)
}

/// Start a downloaded installer silently (it shows its own admin prompt and closes Storely); the caller should quit
/// right after. relaunch = false when the user is closing Storely: setup then doesn't open it again.
/// Re-checks the hash at launch while holding the file so nobody can swap it.
pub fn install(path: &Path, relaunch: bool) -> Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    if path.parent() != Some(UPDATE_DIR.as_path()) || !path.is_file() || secure::is_reparse(path) || secure::is_reparse(&UPDATE_DIR) {
        bail!("not a downloaded Storely update: {}", path.display());
    }
    let expected = VERIFIED.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|v| v.get(&name).cloned());
    let Some(expected) = expected else { bail!("that update wasn't verified in this session - download it again") };
    let (_lock, got) = secure::lock_and_hash(path)?;
    if got != expected {
        bail!("the update changed after it was checked - not installing it");
    }
    let args = format!("{INSTALLER_ARGS}{}", if relaunch { "" } else { " /NORELAUNCH=1" });
    match win::shell_exec("open", &path.to_string_lossy(), &args, &UPDATE_DIR.to_string_lossy(), 1, false) {
        Ok(_) => Ok(()),
        Err(1223) => bail!("the update was cancelled at the admin prompt"),
        Err(e) => bail!("couldn't start the update installer (error {e})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use serde_json::json;

    fn release(tag: &str) -> Value {
        let base = "https://github.com/Ryuu3rs/storely/releases/download/v2.1.0";
        let a = |n: &str| json!({"name": n, "size": 5, "browser_download_url": format!("{base}/{n}")});
        json!({"tag_name": tag, "body": " notes ", "html_url": "https://github.com/Ryuu3rs/storely/releases/tag/v2.1.0", "assets": [
            a("Storely-Setup-2.1.0.0-x64.exe"), a("Storely-Setup-2.1.0.0-arm64.exe"), a("SHA256SUMS"), a("SHA256SUMS.sig")]})
    }

    #[test]
    fn versions() {
        assert_eq!(parse_version("v1.10.2"), Some((1, 10, 2)));
        for bad in ["1.2", "1.2.3.4", "1.2.3-beta", "", "x"] {
            assert_eq!(parse_version(bad), None);
        }
    }

    #[test]
    fn only_a_complete_newer_release_counts() {
        let r = parse_release(&release("v2.1.0"), "2.0.9", "x64").unwrap();
        assert!(r.version == "2.1.0" && r.notes == "notes" && r.installer_url.ends_with("-x64.exe"));
        assert!(parse_release(&release("v2.1.0"), "2.0.0", "arm64").unwrap().installer_url.ends_with("-arm64.exe"));
        assert_eq!(parse_release(&release("v2.1.0"), "2.1.0", "x64"), None);
        assert_eq!(parse_release(&release("v2.1.0"), "2.10.0", "x64"), None);
        for (k, v) in [("draft", json!(true)), ("prerelease", json!(true)), ("tag_name", json!("nightly")), ("assets", json!([]))] {
            let mut d = release("v2.1.0");
            d[k] = v;
            assert_eq!(parse_release(&d, "2.0.0", "x64"), None, "{k}");
        }
        for i in [0, 2, 3] {
            let mut d = release("v2.1.0");
            d["assets"][i]["browser_download_url"] = json!("https://evil.example/x");
            assert_eq!(parse_release(&d, "2.0.0", "x64"), None, "asset {i}");
        }
    }

    #[test]
    fn addresses() {
        assert!(allowed("https://github.com/x") && allowed("https://release-assets.githubusercontent.com:443/x"));
        for bad in [
            "http://github.com/x", "https://github.com.evil.example/x", "https://github.com@evil.example/x",
            "https://user:pw@github.com/x", "https://github.com:8443/x", "https://evil.example/github.com", "file:///c:/x", "",
        ] {
            assert!(!allowed(bad), "{bad}");
        }
        assert!(get("https://evil.example/x", None, 5).unwrap_err().to_string().contains("unexpected address (evil.example)"));
    }

    #[test]
    fn signatures() {
        let k = SigningKey::from_bytes(&[7; 32]);
        let public = B64.encode(k.verifying_key().to_bytes());
        let sums = b"abc";
        let sig = B64.encode(k.sign(sums).to_bytes());
        assert!(verify_sums(&public, sums, format!("{sig}\r\n").as_bytes()).is_ok());
        assert!(verify_sums(&public, b"abd", sig.as_bytes()).is_err());
        assert!(verify_sums(PUBLIC_KEY, sums, sig.as_bytes()).is_err(), "someone else's key");
        for bad in ["", "!!!!", "AAAA"] {
            assert!(verify_sums(&public, sums, bad.as_bytes()).is_err());
        }
    }

    #[test]
    fn checksum_lines() {
        let h = "AB".repeat(32);
        let f = format!("{}  other.exe\r\n{h} *a.exe\r\nzz  b.exe\n", "0".repeat(64));
        assert_eq!(sha256_for(f.as_bytes(), "a.exe").unwrap(), h.to_lowercase());
        assert!(sha256_for(f.as_bytes(), "b.exe").is_err() && sha256_for(f.as_bytes(), ".exe").is_err());
    }

    #[test]
    fn install_refuses_anything_not_verified_here() {
        std::fs::create_dir_all(&*UPDATE_DIR).unwrap();
        assert!(install(Path::new(r"C:\Windows\System32\cmd.exe"), true).unwrap_err().to_string().contains("not a downloaded"));
        let p = UPDATE_DIR.join("Storely-Setup-9.9.9.0-x64.exe");
        std::fs::write(&p, "x").unwrap();
        assert!(install(&p, true).unwrap_err().to_string().contains("wasn't verified"));
        remember("Storely-Setup-9.9.9.0-x64.exe", &"0".repeat(64));
        assert!(install(&p, true).unwrap_err().to_string().contains("changed after it was checked"));
        std::fs::remove_file(p).unwrap();
    }
}
