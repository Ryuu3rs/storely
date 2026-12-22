//! Permissions (capabilities) an app update adds - shown before it installs, which the Store never does.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use roxmltree::Document;

use crate::fe3::ARCH;
use crate::winapps::app_manifest;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Risk {
    High,
    Medium,
    Low,
}
use Risk::*;

/// (name, short label, plain-English label, risk)
#[rustfmt::skip]
const TABLE: &[(&str, &str, &str, Risk)] = &[
    ("runFullTrust", "full desktop access", "runs as a normal desktop program with full access as you", High),
    ("broadFileSystemAccess", "all your files", "full access to all your files", High),
    ("allowElevation", "admin rights", "can run as administrator", High),
    ("packagedServices", "Windows service", "installs a Windows service", High),
    ("localSystemServices", "Windows service", "installs a Windows service that runs as the system", High),
    ("customInstallActions", "setup program", "runs its own setup program during install", High),
    ("inputInjectionBrokered", "keyboard and mouse control", "can type and click for you", High),
    ("inputObservation", "keystroke watching", "can see everything you type", High),
    ("inputSuppression", "input blocking", "can block your keyboard and mouse input", High),
    ("uiAccess", "control of other windows", "can control other apps' windows", High),
    ("packageManagement", "app management", "can install and remove other apps", High),
    ("systemManagement", "system management", "can change system settings like the clock", High),
    ("emailSystem", "all your email", "full access to all your email accounts", High),
    ("unvirtualizedResources", "outside its sandbox", "writes to the registry and files outside its own sandbox", Medium),
    ("webcam", "webcam", "your camera", Medium),
    ("microphone", "microphone", "your microphone", Medium),
    ("location", "location", "your location", Medium),
    ("locationHistory", "location history", "your location history", Medium),
    ("contacts", "contacts", "your contacts", Medium),
    ("appointments", "calendar", "your calendar", Medium),
    ("phoneCall", "phone calls", "can make phone calls", Medium),
    ("phoneCallHistory", "call history", "your call history", Medium),
    ("chat", "text messages", "your text messages", Medium),
    ("smsSend", "send texts", "can send text messages", Medium),
    ("email", "email", "your email", Medium),
    ("userAccountInformation", "account info", "your name and account picture", Medium),
    ("userDataTasks", "tasks", "your to-do tasks", Medium),
    ("userNotificationListener", "notifications", "can read your notifications", Medium),
    ("picturesLibrary", "pictures", "your Pictures folder", Medium),
    ("videosLibrary", "videos", "your Videos folder", Medium),
    ("musicLibrary", "music", "your Music folder", Medium),
    ("documentsLibrary", "documents", "your Documents folder", Medium),
    ("removableStorage", "USB drives", "USB drives and memory cards", Medium),
    ("appDiagnostics", "other apps' activity", "can see what other apps are running", Medium),
    ("packageQuery", "installed apps list", "can see which apps you have installed", Medium),
    ("graphicsCapture", "screen capture", "can record your screen (you pick what)", Medium),
    ("graphicsCaptureProgrammatic", "screen capture", "can record your screen without asking each time", Medium),
    ("enterpriseAuthentication", "work sign-in", "signs in with your work account", Medium),
    ("sharedUserCertificates", "certificates", "your certificates and smart cards", Medium),
    ("modifiableApp", "modifiable files", "lets other programs change its files", Medium),
    ("smbios", "hardware IDs", "reads your PC's hardware and serial number info", Medium),
    ("appLicensing", "licence check", "checks its Store licence", Low),
    ("storeLicenseManagement", "licence check", "manages its Store licences", Low),
    ("systemAIModels", "Windows AI models", "uses the AI models built into Windows", Low),
    ("bluetooth", "Bluetooth", "Bluetooth devices", Low),
    ("internetClient", "internet", "the internet", Low),
    ("internetClientServer", "incoming connections", "accepts connections from the internet", Low),
    ("privateNetworkClientServer", "home network", "your home or work network", Low),
    ("extendedExecutionUnconstrained", "runs in background", "keeps running in the background", Low),
    ("extendedBackgroundTaskTime", "long background tasks", "runs long background tasks", Low),
    ("backgroundMediaPlayback", "background audio", "plays media in the background", Low),
    ("usb", "USB devices", "USB devices", Low),
    ("humaninterfacedevice", "game controllers", "game controllers and similar devices", Low),
    ("serialcommunication", "serial ports", "serial port devices", Low),
    ("proximity", "NFC", "nearby devices (NFC)", Low),
    ("radios", "radios", "can turn Wi-Fi and Bluetooth on or off", Low),
    ("wiFiControl", "Wi-Fi", "can scan and connect to Wi-Fi", Low),
    ("gazeInput", "eye tracking", "eye tracker input", Low),
    ("remoteSystem", "your other devices", "talks to your other devices", Low),
    ("spatialPerception", "surroundings", "maps your surroundings (mixed reality)", Low),
    ("globalMediaControl", "media control", "can control media playing in other apps", Low),
    ("confirmAppClose", "close prompt", "can ask before closing", Low),
    ("objects3D", "3D objects", "your 3D Objects folder", Low),
    ("voipCall", "calls", "can make internet calls", Low),
    ("codeGeneration", "code generation", "generates code at runtime", Low),
];

#[derive(Clone, Debug, PartialEq)]
pub struct Perm {
    pub name: String,
    pub label: String,
    pub short: String,
    pub risk: Risk,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Change {
    pub added: Vec<Perm>,
    pub removed: Vec<String>,
}

fn words(name: &str) -> String {
    static SPLIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"([a-z0-9])([A-Z])").unwrap());
    let s = SPLIT.replace_all(name, "$1 $2").replace(['.', '_', '-'], " ");
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    if s.is_empty() { name.into() } else { s }
}

pub fn describe(name: &str) -> Perm {
    if let Some((n, short, label, risk)) = TABLE.iter().find(|t| t.0.eq_ignore_ascii_case(name)) {
        return Perm { name: n.to_string(), label: label.to_string(), short: short.to_string(), risk: *risk };
    }
    let (label, short) = if name.starts_with('{') {
        ("a specific hardware device".into(), "a hardware device".into())
    } else {
        (words(name), words(name))
    };
    Perm { name: name.into(), label, short, risk: Medium }
}

pub type Caps = BTreeSet<String>;

/// Capability names declared in an AppxManifest.xml (any namespace: uap*, rescap, DeviceCapability).
/// None = the manifest can't be read.
pub fn capabilities(manifest: &str) -> Option<Caps> {
    let doc = Document::parse(manifest.trim_start_matches('\u{feff}')).ok()?;
    Some(
        doc.root_element()
            .children()
            .filter(|n| n.tag_name().name() == "Capabilities")
            .flat_map(|c| c.children())
            .filter(|n| ["Capability", "DeviceCapability"].contains(&n.tag_name().name()))
            .filter_map(|n| n.attribute("Name").map(str::trim).filter(|s| !s.is_empty()))
            .map(|n| TABLE.iter().find(|t| t.0.eq_ignore_ascii_case(n)).map_or(n, |t| t.0).to_string())
            .collect(),
    )
}

pub fn of_installed(location: &str) -> Caps {
    std::fs::read_to_string(Path::new(location).join("AppxManifest.xml"))
        .ok()
        .and_then(|m| capabilities(&m))
        .unwrap_or_default()
}

pub fn of_package(path: &Path) -> Caps {
    app_manifest(path, ARCH).and_then(|m| capabilities(&m)).unwrap_or_default()
}

/// What `new` asks for that `old` didn't (riskiest first), and what it dropped. Upper/lower case doesn't matter.
pub fn diff(old: &Caps, new: &Caps) -> Change {
    let by_low = |s: &Caps| s.iter().map(|x| (x.to_lowercase(), x.clone())).collect::<BTreeMap<_, _>>();
    let (o, n) = (by_low(old), by_low(new));
    let mut added: Vec<Perm> = n.iter().filter(|(k, _)| !o.contains_key(*k)).map(|(_, v)| describe(v)).collect();
    added.sort_by_key(|p| (p.risk, p.name.to_lowercase()));
    Change { added, removed: o.into_iter().filter(|(k, _)| !n.contains_key(k)).map(|(_, v)| v).collect() }
}

impl Change {
    /// One short line, e.g. "Adds: webcam, microphone, +2 more". Empty when nothing is added.
    pub fn summary(&self) -> String {
        const SHOW: usize = 2;
        let mut names: Vec<&str> = vec![];
        for p in &self.added {
            if !names.contains(&p.short.as_str()) {
                names.push(&p.short);
            }
        }
        if names.is_empty() {
            return String::new();
        }
        let more = names.len().saturating_sub(SHOW);
        let more = if more > 0 { format!(", +{more} more") } else { String::new() };
        format!("Adds: {}{more}", names[..names.len().min(SHOW)].join(", "))
    }

    pub fn risky(&self) -> bool {
        self.added.iter().any(|p| p.risk != Low)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::winapps::tests::{bundle, manifest, msix};

    fn set(x: &[&str]) -> Caps {
        x.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn reads_every_kind_of_capability() {
        let m = manifest("A", "1.0", r#"<Capability Name="internetClient"/><uap:Capability Name="PicturesLibrary"/><rescap:Capability Name="runFullTrust"/><DeviceCapability Name="webcam"/><Other Name="no"/><Capability/>"#, "");
        assert_eq!(capabilities(&m).unwrap(), set(&["internetClient", "picturesLibrary", "runFullTrust", "webcam"]));
        assert_eq!(capabilities("<nope"), None);
    }

    #[test]
    fn diff_is_riskiest_first_and_ignores_case() {
        let c = diff(&set(&["internetclient", "chat"]), &set(&["internetClient", "webcam", "bluetooth", "runFullTrust"]));
        assert_eq!(c.added.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["runFullTrust", "webcam", "bluetooth"]);
        assert_eq!(c.removed, ["chat"]);
        assert_eq!(c.summary(), "Adds: full desktop access, webcam, +1 more");
        assert!(c.risky());
        let low = diff(&set(&[]), &set(&["bluetooth"]));
        assert!(!low.risky() && low.summary() == "Adds: Bluetooth");
        assert_eq!(diff(&set(&["a"]), &set(&["a"])).summary(), "");
    }

    #[test]
    fn unknown_ones_are_described_and_treated_as_risky() {
        assert_eq!(describe("someNew.thingAPI").label, "some new thing api");
        assert_eq!(describe("{0000-11}").short, "a hardware device");
        assert!(diff(&set(&[]), &set(&["someNewThing"])).risky());
    }

    #[test]
    fn same_short_label_is_said_once() {
        let c = diff(&set(&[]), &set(&["packagedServices", "localSystemServices"]));
        assert_eq!(c.summary(), "Adds: Windows service");
    }

    #[test]
    fn looks_inside_bundles_and_survives_junk() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a.msixbundle");
        let m = |c: &str| msix(&manifest("A", "1.0", &format!(r#"<Capability Name="{c}"/>"#), ""));
        std::fs::write(&p, bundle(&[("x86", "x86.msix", m("chat")), (ARCH, "here.msix", m("webcam"))])).unwrap();
        assert_eq!(of_package(&p), set(&["webcam"]));
        std::fs::write(&p, "junk").unwrap();
        assert!(of_package(&p).is_empty() && of_installed(r"C:\no\such").is_empty());
    }
}
