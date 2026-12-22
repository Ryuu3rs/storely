//! Installed Windows apps (MSIX/AppX): list, install, repair, reset, uninstall, launch, verify, dependencies.
//! Talks to Windows' own package manager directly - the Python version started PowerShell for every one of these.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use regex::Regex;
use roxmltree::{Document, Node};
use windows::ApplicationModel::{Package, PackageSignatureKind};
use windows::Foundation::Uri;
use windows::Management::Deployment::{
    AddPackageOptions, DeploymentOptions, DeploymentProgress, DeploymentResult, PackageManager, PackageTypes, PackageVolume,
};
use windows::System::ProcessorArchitecture as Pa;
use windows::core::HSTRING;
use windows_future::{AsyncOperationProgressHandler, AsyncStatus, IAsyncOperationWithProgress};

use crate::error::{Result, bail};
use crate::fe3::{ARCH, Version, vstr, vtuple};
use crate::win::{ps, q};

/// family names are Name_PublisherId: letters/digits/dots/dashes, then 13 base32 characters
pub fn is_family(s: &str) -> bool {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\A[A-Za-z0-9.\-]{3,50}_[0-9a-hjkmnp-tv-z]{13}\z").unwrap());
    RE.is_match(s)
}

const KNOWN_ERRORS: [(&str, &str); 12] = [
    ("0x80073CF1", "This version has no build for this PC's processor/Windows edition - nothing to install"),
    ("0x80073D02", "The app (or something using it) is open - close it and try again"),
    ("0x80073D28", "This app installs a Windows service, which needs admin rights"),
    ("0x80073CF3", "A framework this app needs is missing or too old"),
    ("0x80073CFB", "This exact version is already installed"),
    ("0x80073CF8", "Another install of the same app cancelled this one - try again"),
    ("0x80073CF9", "Windows' installer refused it"),
    ("0x80070490", "Windows' package records for this app are damaged - try Repair, or Unjam (deep clean)"),
    ("0x80073CFA", "Windows won't remove this app - it's part of Windows or needed by another app"),
    ("0x80073D0B", "This app came with Windows and can't be moved to another drive"),
    ("0x800703EE", "That drive's app storage is mixed up with another drive's - see Settings > Where apps install"),
    ("0x80070005", "Windows said no - that needs admin rights"),
];

/// Short plain-English reason (+ code) for a Windows install error; the raw text goes to the log.
pub fn explain(err: &str) -> String {
    let low = err.to_lowercase();
    if let Some((code, text)) = KNOWN_ERRORS.iter().find(|(c, _)| low.contains(&c.to_lowercase())) {
        return format!("{text} ({code})");
    }
    let first = err.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or(err);
    first.replace("Add-AppxPackage: ", "").chars().take(200).collect()
}

/// Windows already has something newer: fine for a framework.
pub fn already_newer(err: &str) -> bool {
    let e = err.to_lowercase();
    e.contains("higher version") || e.contains("0x80073d06")
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Installed {
    pub name: String,
    pub full_name: String,
    pub family: String,
    pub version: Version,
    pub arch: String,
    pub publisher: String,
    pub is_framework: bool,
    pub is_resource: bool,
    pub is_store: bool,
    pub location: String,
    /// "Ok", or what Windows says is wrong with it
    pub status: String,
    pub removable: bool,
    pub is_bundle: bool,
}

impl Installed {
    pub fn version_str(&self) -> String {
        vstr(&self.version)
    }
}

fn read(p: &Package) -> windows::core::Result<Installed> {
    let id = p.Id()?;
    let v = id.Version()?;
    let kind = p.SignatureKind().unwrap_or(PackageSignatureKind::None);
    let name = id.Name()?.to_string();
    let st = p.Status()?;
    let mut bad = vec![];
    if !st.VerifyIsOK().unwrap_or(true) {
        for (flag, word) in [
            (st.NotAvailable(), "NotAvailable"), (st.PackageOffline(), "PackageOffline"), (st.DataOffline(), "DataOffline"),
            (st.Disabled(), "Disabled"), (st.NeedsRemediation(), "NeedsRemediation"), (st.LicenseIssue(), "LicenseIssue"),
            (st.Modified(), "Modified"), (st.Tampered(), "Tampered"), (st.DependencyIssue(), "DependencyIssue"),
            (st.Servicing(), "Servicing"), (st.DeploymentInProgress(), "DeploymentInProgress"),
        ] {
            if flag.unwrap_or(false) {
                bad.push(word);
            }
        }
    }
    Ok(Installed {
        full_name: id.FullName()?.to_string(),
        family: id.FamilyName()?.to_string(),
        version: vec![v.Major.into(), v.Minor.into(), v.Build.into(), v.Revision.into()],
        arch: match id.Architecture()? {
            Pa::X64 => "x64",
            Pa::X86 => "x86",
            Pa::Arm64 => "arm64",
            Pa::Arm => "arm",
            Pa::Neutral => "neutral",
            Pa::X86OnArm64 => "x86onarm64",
            _ => "unknown",
        }
        .into(),
        publisher: id.Publisher()?.to_string(),
        is_framework: p.IsFramework()?,
        is_resource: p.IsResourcePackage()?,
        is_bundle: p.IsBundle()?,
        is_store: kind == PackageSignatureKind::Store,
        location: p.InstalledPath().map(|s| s.to_string()).unwrap_or_default(),
        status: if bad.is_empty() { "Ok".into() } else { bad.join(", ") },
        // Windows' own parts, and the two Store-signed ones it protects the same way
        removable: kind != PackageSignatureKind::System
            && !["Microsoft.DesktopAppInstaller", "Microsoft.SecHealthUI"].contains(&name.as_str()),
        name,
    })
}

pub fn installed() -> Result<Vec<Installed>> {
    let types = PackageTypes::Main | PackageTypes::Framework | PackageTypes::Bundle;
    let all = PackageManager::new()?.FindPackagesByUserSecurityIdWithPackageTypes(&HSTRING::new(), types)?;
    // a package being removed right now can fail to describe itself: leave it out rather than fail the whole list
    let out: Vec<_> = all.into_iter().filter_map(|p| read(&p).ok()).collect();
    if out.is_empty() {
        bail!("Windows returned no installed apps - it may be busy, try again in a minute");
    }
    Ok(out)
}

pub fn newest<'a>(pkgs: &'a [Installed], name: &str) -> Option<&'a Installed> {
    let mine = || pkgs.iter().filter(|p| !p.is_bundle && p.name.eq_ignore_ascii_case(name));
    mine().filter(|p| [ARCH, "neutral"].contains(&p.arch.as_str())).max_by(|a, b| a.version.cmp(&b.version))
        .or_else(|| mine().max_by(|a, b| a.version.cmp(&b.version)))
}

// --------------------------------------------------------------------------------------------------- manifest info

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AppEntry {
    pub app_id: String,
    pub display_name: String,
    pub logo: Option<PathBuf>,
}

fn child<'a, 'i>(n: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    n.children().find(|c| c.tag_name().name() == name)
}

/// Launchable entries + logo of an installed package (read straight from its AppxManifest.xml).
pub fn manifest_apps(location: &str) -> Vec<AppEntry> {
    let dir = Path::new(location);
    let Ok(xml) = std::fs::read_to_string(dir.join("AppxManifest.xml")) else { return vec![] };
    let Ok(doc) = Document::parse(xml.trim_start_matches('\u{feff}')) else { return vec![] };
    let root = doc.root_element();
    let props_logo = child(root, "Properties").and_then(|p| child(p, "Logo")).and_then(|l| l.text());
    child(root, "Applications")
        .into_iter()
        .flat_map(|a| a.children().filter(|c| c.tag_name().name() == "Application"))
        .filter_map(|app| {
            let ve = child(app, "VisualElements");
            if ve.and_then(|v| v.attribute("AppListEntry")) == Some("none") {
                return None;
            }
            let logo = ve.and_then(|v| v.attribute("Square44x44Logo").or_else(|| v.attribute("Square150x150Logo")));
            Some(AppEntry {
                app_id: app.attribute("Id").unwrap_or("").into(),
                display_name: ve.and_then(|v| v.attribute("DisplayName")).unwrap_or("").into(),
                logo: logo.or(props_logo).and_then(|l| resolve_logo(dir, l)),
            })
        })
        .collect()
}

fn resolve_logo(dir: &Path, rel: &str) -> Option<PathBuf> {
    let p = dir.join(rel.trim());
    if p.is_file() {
        return Some(p);
    }
    let (stem, ext) = (p.file_stem()?.to_string_lossy().to_lowercase(), p.extension()?.to_string_lossy().to_lowercase());
    let mut cands: Vec<PathBuf> = std::fs::read_dir(p.parent()?)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|c| {
            let n = c.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
            n.starts_with(&stem) && n.ends_with(&format!(".{ext}"))
        })
        .collect();
    cands.sort();
    let good = cands.iter().position(|c| {
        let n = c.to_string_lossy();
        n.contains("targetsize-48") || n.contains("scale-200")
    });
    (!cands.is_empty()).then(|| cands.swap_remove(good.unwrap_or(0)))
}

pub fn launch(family: &str, app_id: &str) -> Result<()> {
    if !is_family(family) || app_id.contains(['"', '\\', '/']) {
        bail!("can't open {family}");
    }
    crate::win::open(&format!(r"shell:AppsFolder\{family}!{app_id}"));
    Ok(())
}

// --------------------------------------------------------------------------------------------------- package files

/// The 13-character publisher hash used in package family names (e.g. 8wekyb3d8bbwe for Microsoft).
pub fn publisher_id(publisher: &str) -> String {
    use sha2::Digest;
    let utf16: Vec<u8> = publisher.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let d = sha2::Sha256::digest(&utf16);
    let bits = u128::from(u64::from_be_bytes(d[..8].try_into().unwrap())) << 1;
    (0..13).map(|i| b"0123456789abcdefghjkmnpqrstvwxyz"[(bits >> (60 - 5 * i) & 31) as usize] as char).collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct Dependency {
    pub name: String,
    pub min_version: Version,
    pub publisher: String,
}

impl Dependency {
    pub fn family(&self) -> String {
        format!("{}_{}", self.name, publisher_id(&self.publisher))
    }
}

/// Part of a file, readable and seekable like a file of its own.
struct Slice {
    f: File,
    start: u64,
    len: u64,
    pos: u64,
}

impl Read for Slice {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = (self.len.saturating_sub(self.pos)).min(buf.len() as u64) as usize;
        self.f.seek(SeekFrom::Start(self.start + self.pos))?;
        let n = self.f.read(&mut buf[..n])?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for Slice {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let p = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(d) => self.len.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        };
        self.pos = p.ok_or(std::io::ErrorKind::InvalidInput)?;
        Ok(self.pos)
    }
}

const MAX_MANIFEST: u64 = 16 << 20;

fn entry<R: Read + Seek>(z: &mut zip::ZipArchive<R>, name: &str) -> Option<String> {
    let mut b = Vec::new();
    z.by_name(name).ok()?.take(MAX_MANIFEST).read_to_end(&mut b).ok()?;
    let s = String::from_utf8_lossy(&b);
    Some(s.trim_start_matches('\u{feff}').to_string())
}

/// AppxManifest.xml of a .msix/.appx, or of the app package inside a bundle that this PC would install.
/// The inner package is read in place (it's stored uncompressed) - big bundles are never loaded into memory.
pub fn app_manifest(path: &Path, arch: &str) -> Option<String> {
    let mut z = zip::ZipArchive::new(File::open(path).ok()?).ok()?;
    let Some(bm) = entry(&mut z, "AppxMetadata/AppxBundleManifest.xml") else {
        return entry(&mut z, "AppxManifest.xml");
    };
    let inner = pick_inner(&bm, arch)?;
    let (start, len) = {
        let f = z.by_name(&inner).ok()?;
        if f.compression() != zip::CompressionMethod::Stored {
            return None;
        }
        (f.data_start()?, f.size())
    };
    let slice = Slice { f: File::open(path).ok()?, start, len, pos: 0 };
    entry(&mut zip::ZipArchive::new(slice).ok()?, "AppxManifest.xml")
}

fn pick_inner(bundle_manifest: &str, arch: &str) -> Option<String> {
    let doc = Document::parse(bundle_manifest).ok()?;
    let pkgs: Vec<(String, String)> = doc
        .descendants()
        .filter(|n| n.tag_name().name() == "Package" && n.attribute("Type").unwrap_or("application") == "application")
        .map(|n| {
            let file = n.attribute("FileName").unwrap_or("").replace('\\', "/");
            (n.attribute("Architecture").unwrap_or("").to_lowercase(), file)
        })
        // stub packages (AppxMetadata\Stub\...) are placeholders, not the real app
        .filter(|(_, f)| !f.to_lowercase().split('/').rev().skip(1).any(|d| d == "stub"))
        .collect();
    let by = |a: &str| pkgs.iter().find(|p| p.0 == a);
    by(arch).or_else(|| by("neutral")).or(pkgs.first()).map(|p| p.1.clone())
}

/// Framework dependencies declared by a package, or by the matching package inside a bundle.
pub fn package_dependencies(path: &Path) -> Vec<Dependency> {
    // can't see inside: let Windows' installer report any missing dependency itself
    app_manifest(path, ARCH).map(|m| dependencies_in(&m)).unwrap_or_default()
}

fn dependencies_in(manifest: &str) -> Vec<Dependency> {
    let Ok(doc) = Document::parse(manifest) else { return vec![] };
    doc.descendants()
        .filter(|n| n.tag_name().name() == "PackageDependency")
        .filter_map(|n| {
            Some(Dependency {
                name: n.attribute("Name")?.into(),
                min_version: vtuple(n.attribute("MinVersion").unwrap_or("0")),
                publisher: n.attribute("Publisher").unwrap_or("").into(),
            })
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct PackageInfo {
    pub name: String,
    /// the app's own version (inside a bundle: the package this PC would install)
    pub version: Version,
    pub publisher: String,
    pub framework: bool,
    pub display_name: String,
}

pub fn package_info(path: &Path) -> Option<PackageInfo> {
    info_in(&app_manifest(path, ARCH)?)
}

fn info_in(manifest: &str) -> Option<PackageInfo> {
    let doc = Document::parse(manifest).ok()?;
    let ident = child(doc.root_element(), "Identity")?;
    let props = child(doc.root_element(), "Properties");
    let text = |n: &str| props.and_then(|p| child(p, n)).and_then(|t| t.text()).unwrap_or("").trim().to_string();
    let title = text("DisplayName");
    Some(PackageInfo {
        name: ident.attribute("Name").unwrap_or("").into(),
        version: vtuple(ident.attribute("Version").unwrap_or("0")),
        publisher: ident.attribute("Publisher").unwrap_or("").into(),
        framework: text("Framework").eq_ignore_ascii_case("true"),
        display_name: if title.starts_with("ms-resource") { String::new() } else { title },
    })
}

// ------------------------------------------------------------------------------------------------------ signatures

/// `CN=Microsoft Corporation, O="Contoso, Ltd", C=US` -> [(CN, ...), (O, Contoso, Ltd), (C, US)], first of each kept.
fn dn(s: &str) -> std::collections::BTreeMap<String, String> {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"\s*([A-Za-z0-9.]+)=("(?:[^"]|"")*"|[^,]*)\s*(?:,|$)"#).unwrap());
    let mut out = std::collections::BTreeMap::new();
    for m in RE.captures_iter(s) {
        let v = m[2].trim();
        let v = match v.strip_prefix('"').and_then(|x| x.strip_suffix('"')) {
            Some(inner) => inner.replace("\"\"", "\""),
            None => v.to_string(),
        };
        out.entry(m[1].to_uppercase()).or_insert(v);
    }
    out
}

const MS: &str = "Microsoft Corporation";
/// Microsoft's own package/code-signing CAs. Exact names on purpose: Microsoft also runs CAs that sign other people's
/// code ("Microsoft ID Verified ..."), so "the issuer mentions Microsoft" is not enough.
const MS_CODE_CAS: [&str; 8] = [
    "Microsoft Code Signing PCA", "Microsoft Code Signing PCA 2010", "Microsoft Code Signing PCA 2011",
    "Microsoft Code Signing PCA 2024", "Microsoft Windows Production PCA 2011", "Microsoft Windows PCA 2010",
    "Microsoft Windows Third Party Component CA 2012", "Microsoft Windows Third Party Component CA 2014",
];

pub fn signature_trusted(valid: bool, signer: &str, issuer: &str, expected_publisher: Option<&str>) -> bool {
    static MARKET: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\AMicrosoft Marketplace CA( G \d+)?\z").unwrap());
    if !valid {
        return false;
    }
    let (s, i) = (dn(signer), dn(issuer));
    let is = |m: &std::collections::BTreeMap<String, String>, k: &str, v: &str| m.get(k).is_some_and(|x| x == v);
    let cn = i.get("CN").map(String::as_str).unwrap_or("");
    let store_signed = is(&i, "O", MS) && MARKET.is_match(cn);
    let ms_signed = is(&i, "O", MS) && MS_CODE_CAS.contains(&cn) && is(&s, "O", MS);
    match expected_publisher {
        // update: Store-signed for the same publisher as the copy already installed, or Microsoft
        Some(p) => (store_signed && dn(p) == s) || ms_signed || (store_signed && is(&s, "O", MS)),
        // new install: the Store signed it, or Microsoft itself did
        None => store_signed || ms_signed,
    }
}

struct Signature {
    valid: bool,
    status: String,
    signer: String,
    issuer: String,
}

impl Signature {
    fn describe(&self) -> String {
        let first = |s: &str| s.split(',').next().unwrap_or("").to_string();
        format!("{} signer={} issuer={}", self.status, first(&self.signer), first(&self.issuer))
    }
}

/// Ask Windows (WinVerifyTrust) whether the file's embedded signature is intact and trusted, and who signed it.
fn signature(path: &Path) -> Signature {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Security::Cryptography::*;
    use windows::Win32::Security::WinTrust::*;
    use windows::core::{PCWSTR, PWSTR};

    unsafe fn name(blob: &CRYPT_INTEGER_BLOB) -> String {
        let how = CERT_STRING_TYPE(CERT_X500_NAME_STR.0 | CERT_NAME_STR_REVERSE_FLAG);
        let mut buf = vec![0u16; 2048];
        let n = unsafe { CertNameToStrW(X509_ASN_ENCODING, blob, how, Some(&mut buf)) } as usize;
        String::from_utf16_lossy(&buf[..n.saturating_sub(1).min(2047)])
    }

    let file = crate::win::wide(path);
    let mut info = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: PCWSTR(file.as_ptr()),
        ..Default::default()
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 { pFile: &mut info },
        dwStateAction: WTD_STATEACTION_VERIFY,
        pwszURLReference: PWSTR::null(),
        dwProvFlags: WTD_REVOCATION_CHECK_NONE | WTD_DISABLE_MD2_MD4,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // no window to ask questions in, and none may be opened
    let nobody = HWND(-1isize as *mut _);
    unsafe {
        let r = WinVerifyTrust(nobody, &mut action, &mut data as *mut _ as *mut _);
        let (mut signer, mut issuer) = (String::new(), String::new());
        let prov = WTHelperProvDataFromStateData(data.hWVTStateData);
        if !prov.is_null() {
            let sgnr = WTHelperGetProvSignerFromChain(prov, 0, false, 0);
            if !sgnr.is_null() {
                let cert = WTHelperGetProvCertFromChain(sgnr, 0);
                if !cert.is_null() && !(*cert).pCert.is_null() {
                    let ci = (*(*cert).pCert).pCertInfo;
                    signer = name(&(*ci).Subject);
                    issuer = name(&(*ci).Issuer);
                }
            }
        }
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        WinVerifyTrust(nobody, &mut action, &mut data as *mut _ as *mut _);
        let status = match r as u32 {
            0 => "Valid".to_string(),
            0x800B0100 => "NotSigned".into(),
            0x80096010 => "HashMismatch".into(),
            0x800B0109 | 0x800B010A | 0x800B0111 => "NotTrusted".into(),
            e => format!("0x{e:08X}"),
        };
        Signature { valid: r == 0 && !signer.is_empty(), status, signer, issuer }
    }
}

/// (trusted, what was found)
pub fn verify_signature(path: &Path, expected_publisher: Option<&str>) -> (bool, String) {
    let s = signature(path);
    (signature_trusted(s.valid, &s.signer, &s.issuer, expected_publisher), s.describe())
}

/// Any valid, trusted Authenticode signature (desktop installers from other publishers).
pub fn authenticode_valid(path: &Path) -> (bool, String) {
    let s = signature(path);
    (s.valid, s.describe())
}

// --------------------------------------------------------------------------------------------------------- actions

type Deployment = IAsyncOperationWithProgress<DeploymentResult, DeploymentProgress>;
/// Called with 0-100 while Windows works.
pub type Percent<'a> = &'a dyn Fn(u32);

pub fn wait(op: windows::core::Result<Deployment>, timeout: u64, percent: Percent) -> std::result::Result<(), String> {
    let text = |e: windows::core::Error| format!("Windows' installer said 0x{:08X}: {}", e.code().0, e.message().trim());
    let op = op.map_err(text)?;
    let pc = Arc::new(AtomicU32::new(0));
    let pc2 = pc.clone();
    let _ = op.SetProgress(&AsyncOperationProgressHandler::new(move |_, p: windows::core::Ref<DeploymentProgress>| {
        pc2.store(p.percentage, Ordering::Relaxed);
        Ok(())
    }));
    let (end, mut shown) = (Instant::now() + Duration::from_secs(timeout), 0);
    while op.Status().map_err(text)? == AsyncStatus::Started {
        if Instant::now() > end {
            let _ = op.Cancel();
            return Err(format!("TIMEOUT after {timeout}s - Windows' installer is probably jammed"));
        }
        let now = pc.load(Ordering::Relaxed);
        if now != shown {
            percent(now);
            shown = now;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    if op.Status().map_err(text)? == AsyncStatus::Completed {
        return Ok(());
    }
    let code = op.ErrorCode().unwrap_or_default();
    let said = op.GetResults().and_then(|r| r.ErrorText()).map(|s| s.to_string()).unwrap_or_default();
    let said = if said.trim().is_empty() { code.message().to_string() } else { said };
    Err(format!("Windows' installer said 0x{:08X}: {}", code.0, said.trim()).chars().take(1500).collect())
}

fn file_uri(p: &Path) -> windows::core::Result<Uri> {
    // Windows' URI parser wants forward slashes, and the few characters that mean something in a URI escaped
    let s = p.to_string_lossy().replace('%', "%25").replace('#', "%23").replace('?', "%3F").replace('\\', "/");
    let s = if s.starts_with("//") { format!("file:{s}") } else { format!("file:///{s}") };
    Uri::CreateUri(&HSTRING::from(s))
}

#[derive(Clone, Copy, Default)]
pub struct InstallOptions<'a> {
    pub close_app: bool,
    /// Lets Windows install an OLDER (or the same) version - only for a version the user picked, or a roll back.
    /// Normal updates leave it off, so Windows itself refuses anything that would go backwards.
    pub force: bool,
    pub volume: Option<&'a PackageVolume>,
    pub timeout: u64,
}

pub fn install(path: &Path, deps: &[PathBuf], o: InstallOptions, percent: Percent) -> std::result::Result<(), String> {
    let start = || -> windows::core::Result<Deployment> {
        let opts = AddPackageOptions::new()?;
        for d in deps {
            opts.DependencyPackageUris()?.Append(&file_uri(d)?)?;
        }
        opts.SetForceAppShutdown(o.close_app)?;
        opts.SetForceUpdateFromAnyVersion(o.force)?;
        if let Some(v) = o.volume {
            opts.SetTargetVolume(v)?;
        }
        PackageManager::new()?.AddPackageByUriAsync(&file_uri(path)?, &opts)
    };
    wait(start(), if o.timeout == 0 { 900 } else { o.timeout }, percent)
}

pub fn repair(p: &Installed) -> std::result::Result<(), String> {
    let start = || {
        let m = file_uri(&Path::new(&p.location).join("AppxManifest.xml"))?;
        PackageManager::new()?.RegisterPackageAsync(&m, None, DeploymentOptions::ForceApplicationShutdown)
    };
    wait(start(), 600, &|_| {})
}

/// Clears the app's data. Windows only offers this through its PowerShell module.
pub fn reset(p: &Installed) -> std::result::Result<(), String> {
    let r = ps(&format!("$ErrorActionPreference='Stop'; Reset-AppxPackage -Package {}; 'OK'", q(&p.full_name)), 300)
        .map_err(|e| e.to_string())?;
    if !(r.ok && r.said_ok()) {
        return Err(r.complaint(1500));
    }
    let there = || {
        PackageManager::new()
            .and_then(|m| m.FindPackageByUserSecurityIdPackageFullName(&HSTRING::new(), &HSTRING::from(&p.full_name)))
            .is_ok()
    };
    if back_again(there, Duration::from_millis(100), 30, 600) {
        Ok(())
    } else {
        Err("Windows cleared the app but hasn't put it back yet. Check for it again in a minute.".into())
    }
}

/// Windows says a reset is done, then takes the app away for a second or two while it registers it again. Wait for it to
/// go and come back, or to stay put for `steady` looks; false when it isn't back after `most` looks.
fn back_again(there: impl Fn() -> bool, every: Duration, steady: u32, most: u32) -> bool {
    let (mut gone, mut seen) = (false, 0);
    for _ in 0..most {
        if there() {
            seen += 1;
            if gone || seen >= steady {
                return true;
            }
        } else {
            gone = true;
        }
        std::thread::sleep(every);
    }
    false
}

pub fn uninstall(p: &Installed) -> std::result::Result<(), String> {
    wait(PackageManager::new().and_then(|m| m.RemovePackageAsync(&HSTRING::from(&p.full_name))), 600, &|_| {})
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn a_reset_app_is_waited_for() {
        let run = |looks: &'static [bool]| {
            let n = std::cell::Cell::new(0);
            let there = || {
                n.set(n.get() + 1);
                looks.get(n.get() - 1).copied().unwrap_or(*looks.last().unwrap())
            };
            (back_again(there, Duration::ZERO, 5, 20), n.get())
        };
        assert_eq!(run(&[true, true, false, false, true]), (true, 5)); // goes, comes back
        assert_eq!(run(&[true]), (true, 5)); // never went
        assert_eq!(run(&[true, false]), (false, 20)); // never came back
    }

    #[test]
    fn family_names() {
        assert!(is_family("Microsoft.WindowsStore_8wekyb3d8bbwe"));
        for bad in ["x'; whoami; '_8wekyb3d8bbwe", "Microsoft.WindowsStore", "a_8wekyb3d8bbwe\n", "Foo.App_8wekyb3d8bbwel", ""] {
            assert!(!is_family(bad), "{bad:?}");
        }
    }

    #[test]
    fn publisher_hash() {
        assert_eq!(publisher_id("CN=Microsoft Corporation, O=Microsoft Corporation, L=Redmond, S=Washington, C=US"), "8wekyb3d8bbwe");
        assert_eq!(publisher_id("CN=Microsoft Windows, O=Microsoft Corporation, L=Redmond, S=Washington, C=US"), "cw5n1h2txyewy");
    }

    const MARKET: &str = "CN=Microsoft Marketplace CA G 026, OU=EOC, O=Microsoft Corporation, L=Redmond, S=Washington, C=US";
    const CODE: &str = "CN=Microsoft Code Signing PCA 2011, O=Microsoft Corporation, L=Redmond, S=Washington, C=US";
    const MSFT: &str = "CN=Microsoft Corporation, O=Microsoft Corporation, L=Redmond, S=Washington, C=US";
    const APP: &str = "CN=50BDFD77-8903-4850-9FFE-6E8522F64D5B";

    #[test]
    fn signature_rules() {
        let t = signature_trusted;
        assert!(t(true, APP, MARKET, Some(APP)) && t(true, APP, MARKET, None) && t(true, MSFT, CODE, Some(APP)));
        assert!(!t(false, APP, MARKET, Some(APP)));
        assert!(!t(true, "CN=Someone Else", MARKET, Some(APP)), "Store-signed, wrong publisher");
        let id_verified = "CN=Microsoft ID Verified CS EOC CA 01, O=Microsoft Corporation, C=US";
        assert!(!t(true, "CN=Evil, O=Microsoft Corporation", id_verified, None));
        assert!(!t(true, APP, "CN=Microsoft Marketplace CA G 026 Fake, O=Microsoft Corporation", None));
        assert!(!t(true, APP, "CN=Microsoft Marketplace CA G 026, O=Evil", None));
        assert!(!t(true, "CN=Evil", CODE, None), "Microsoft's CA, not Microsoft's certificate");
        assert!(!t(true, "CN=\"x, O=Microsoft Corporation\"", CODE, None), "a comma inside a quoted name");
    }

    #[test]
    fn names_with_quotes() {
        let d = dn(r#"CN="Contoso, ""Ltd""", O=X, C=US, O=Second"#);
        assert_eq!((d["CN"].as_str(), d["O"].as_str(), d["C"].as_str()), ("Contoso, \"Ltd\"", "X", "US"));
    }

    #[test]
    fn windows_own_signatures() {
        let me = std::env::current_exe().unwrap();
        assert!(!authenticode_valid(&me).0 && authenticode_valid(&me).1.starts_with("NotSigned"));
        // Edge's updater ships on every Windows 11 PC with an embedded Microsoft signature
        let edge = Path::new(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe");
        if edge.exists() {
            let (ok, why) = verify_signature(edge, None);
            assert!(ok && why.contains("Microsoft Corporation"), "{why}");
            let d = tempfile::tempdir().unwrap();
            let bad = d.path().join("bad.exe");
            let mut b = std::fs::read(edge).unwrap();
            let mid = b.len() / 2;
            b[mid] ^= 0xFF;
            std::fs::write(&bad, b).unwrap();
            assert!(!verify_signature(&bad, None).0, "a changed byte must break the signature");
        }
    }

    #[test]
    fn errors_in_plain_words() {
        assert!(explain("Windows' installer said 0x80073D02: blah").starts_with("The app (or something using it) is open"));
        assert_eq!(explain("\n Add-AppxPackage: odd thing \nmore"), "odd thing");
        assert!(already_newer("... 0x80073D06: ...") && already_newer("a higher version is there") && !already_newer("no"));
    }

    pub fn manifest(name: &str, version: &str, caps: &str, deps: &str) -> String {
        format!(
            r#"<?xml version="1.0"?><Package xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10" xmlns:uap="u" xmlns:rescap="r"><Identity Name="{name}" Version="{version}" Publisher="CN=T"/><Properties><DisplayName>{name} app</DisplayName></Properties><Dependencies>{deps}</Dependencies><Capabilities>{caps}</Capabilities></Package>"#
        )
    }

    pub fn msix(manifest: &str) -> Vec<u8> {
        let mut z = zip::ZipWriter::new(std::io::Cursor::new(vec![]));
        z.start_file("AppxManifest.xml", zip::write::SimpleFileOptions::default()).unwrap();
        z.write_all(manifest.as_bytes()).unwrap();
        z.finish().unwrap().into_inner()
    }

    /// (architecture, file name, package) for each package in the bundle
    pub fn bundle(inner: &[(&str, &str, Vec<u8>)]) -> Vec<u8> {
        let mut z = zip::ZipWriter::new(std::io::Cursor::new(vec![]));
        let stored = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        let list: String = inner
            .iter()
            .map(|(a, f, _)| format!(r#"<Package Type="application" Architecture="{a}" FileName="{}"/>"#, f.replace('/', "\\")))
            .collect();
        for (_, f, b) in inner {
            z.start_file(*f, stored).unwrap();
            z.write_all(b).unwrap();
        }
        z.start_file("AppxMetadata/AppxBundleManifest.xml", stored).unwrap();
        write!(z, r#"<Bundle xmlns="b"><Packages>{list}</Packages></Bundle>"#).unwrap();
        z.finish().unwrap().into_inner()
    }

    #[test]
    fn bundle_opens_the_right_inner_package() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.msixbundle");
        let m = |n: &str| msix(&manifest(n, "1.2.3.4", "", r#"<PackageDependency Name="Microsoft.VCLibs" MinVersion="14.0.0.0" Publisher="CN=M"/>"#));
        std::fs::write(&p, bundle(&[
            (ARCH, "AppxMetadata/Stub/s.msix", m("Stub")), ("x86", "x86.msix", m("X86")), (ARCH, "main.msix", m("Real")),
        ])).unwrap();
        let i = package_info(&p).unwrap();
        assert_eq!((i.name.as_str(), i.version, i.framework, i.display_name.as_str()), ("Real", vec![1, 2, 3, 4], false, "Real app"));
        let dep = &package_dependencies(&p)[0];
        assert_eq!((dep.name.as_str(), &dep.min_version), ("Microsoft.VCLibs", &vec![14, 0, 0, 0]));
        std::fs::write(&p, b"not a zip").unwrap();
        assert!(package_info(&p).is_none() && package_dependencies(&p).is_empty());
    }

    #[test]
    fn installed_apps_of_this_pc() {
        let all = installed().unwrap();
        assert!(all.len() > 20 && all.iter().any(|p| p.is_framework) && all.iter().any(|p| !p.removable));
        assert!(all.iter().filter(|p| p.is_store && !p.is_bundle).all(|p| is_family(&p.family) && p.version.len() == 4));
        assert!(all.iter().any(|p| !manifest_apps(&p.location).is_empty()));
    }

    #[test]
    fn install_of_a_non_package_fails_plainly() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("100% odd #name?.msix".replace('?', "").as_str());
        std::fs::write(&p, msix(&manifest("Storely.Test", "1.0.0.0", "", ""))).unwrap();
        let e = install(&p, &[], InstallOptions { timeout: 60, ..Default::default() }, &|_| {}).unwrap_err();
        assert!(e.contains("0x80"), "unsigned package must be refused: {e}");
    }
}
