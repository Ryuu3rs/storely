//! Remove preinstalled clutter: a curated list of Windows 11 extras that are safe to remove for this user and can be
//! put back from the Store. Removal is per-user (no admin); Windows keeps its own copy, so new user accounts still get
//! them and a big Windows update can bring some back.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result, bail};
use crate::paths::{DATA_DIR, read_json, write_json};
use crate::win::now_f;
use crate::winapps::{self, Installed};

const EXTRAS: &str = "Microsoft extras";
const GAMES: &str = "Games";
const PROMOTED: &str = "Promoted third-party";
pub const GROUPS: [&str; 3] = [EXTRAS, GAMES, PROMOTED];

/// (family, title, description, product id, group) - every family + product id checked against Microsoft's catalogue
/// (lookup both ways) on 2026-10-03
#[rustfmt::skip]
pub const PRESETS: &[(&str, &str, &str, &str, &str)] = &[
    ("Clipchamp.Clipchamp_yxz26nhyzhsrt", "Microsoft Clipchamp", "Video editor", "9P1J8S7CCWWT", EXTRAS),
    ("Microsoft.BingNews_8wekyb3d8bbwe", "Microsoft News", "News headlines from MSN", "9WZDNCRFHVFW", EXTRAS),
    ("Microsoft.BingWeather_8wekyb3d8bbwe", "MSN Weather", "Weather forecasts from MSN", "9WZDNCRFJ3Q2", EXTRAS),
    ("Microsoft.BingSearch_8wekyb3d8bbwe", "Microsoft Bing", "Bing search app", "9NZBF4GT040C", EXTRAS),
    ("Microsoft.GetHelp_8wekyb3d8bbwe", "Get Help", "Microsoft support chat; some Settings troubleshooters open it", "9PKDZBMV1H3T", EXTRAS),
    ("Microsoft.Getstarted_8wekyb3d8bbwe", "Microsoft Tips", "Tips and tours for new Windows users", "9WZDNCRDTBJJ", EXTRAS),
    ("Microsoft.WindowsFeedbackHub_8wekyb3d8bbwe", "Feedback Hub", "Send feedback and bug reports to Microsoft", "9NBLGGH4R32N", EXTRAS),
    ("Microsoft.WindowsMaps_8wekyb3d8bbwe", "Windows Maps", "Maps and directions", "9WZDNCRDTBVB", EXTRAS),
    ("Microsoft.People_8wekyb3d8bbwe", "Microsoft People", "Old contacts app", "9NBLGGH10PG8", EXTRAS),
    ("Microsoft.PowerAutomateDesktop_8wekyb3d8bbwe", "Power Automate", "Desktop automation flows", "9NFTCH6J7FHV", EXTRAS),
    ("Microsoft.Todos_8wekyb3d8bbwe", "Microsoft To Do", "Task lists synced to a Microsoft account", "9NBLGGH5R558", EXTRAS),
    ("Microsoft.MicrosoftStickyNotes_8wekyb3d8bbwe", "Microsoft Sticky Notes", "Desktop sticky notes", "9NBLGGH4QGHW", EXTRAS),
    ("MicrosoftCorporationII.MicrosoftFamily_8wekyb3d8bbwe", "Microsoft Family Safety", "Parental controls dashboard (family settings still work online)", "9PDJDJS743XF", EXTRAS),
    ("Microsoft.OutlookForWindows_8wekyb3d8bbwe", "Outlook (new)", "The new Outlook mail and calendar app", "9NRX63209R7B", EXTRAS),
    ("microsoft.windowscommunicationsapps_8wekyb3d8bbwe", "Mail and Calendar", "Retired mail app replaced by Outlook", "9WZDNCRFHVQM", EXTRAS),
    ("Microsoft.Windows.DevHome_8wekyb3d8bbwe", "Dev Home", "Developer dashboard (now Windows Advanced Settings)", "9N8MHTPHNGVV", EXTRAS),
    ("Microsoft.Copilot_8wekyb3d8bbwe", "Copilot", "Microsoft's AI chat app", "9NHT9RB2F4HD", EXTRAS),
    ("Microsoft.MicrosoftOfficeHub_8wekyb3d8bbwe", "Microsoft 365 Copilot", "Office launcher and sign-up app", "9WZDNCRD29V9", EXTRAS),
    ("Microsoft.YourPhone_8wekyb3d8bbwe", "Phone Link", "Texts, calls and photos from your phone", "9NMPJ99VJBWV", EXTRAS),
    ("Microsoft.ZuneVideo_8wekyb3d8bbwe", "Films & TV", "Old video player and film store", "9WZDNCRFJ3P2", EXTRAS),
    ("Microsoft.SkypeApp_kzf8qxf38zg5c", "Skype", "Retired calling app (Microsoft closed Skype)", "9WZDNCRFJ364", EXTRAS),
    ("Microsoft.549981C3F5F10_8wekyb3d8bbwe", "Cortana", "Retired voice assistant", "9NFFX4SZZ23L", EXTRAS),
    ("Microsoft.Office.OneNote_8wekyb3d8bbwe", "OneNote for Windows 10", "Retired OneNote app (not the Office one)", "9WZDNCRFHVJL", EXTRAS),
    ("Microsoft.MixedReality.Portal_8wekyb3d8bbwe", "Mixed Reality Portal", "Windows Mixed Reality headset setup", "9NG1H8B3ZC7M", EXTRAS),
    ("Microsoft.Microsoft3DViewer_8wekyb3d8bbwe", "3D Viewer", "Viewer for 3D model files", "9NBLGGH42THS", EXTRAS),
    ("Microsoft.MicrosoftSolitaireCollection_8wekyb3d8bbwe", "Microsoft Solitaire Collection", "Card games with ads", "9WZDNCRFHWD2", GAMES),
    ("Microsoft.MicrosoftJigsaw_8wekyb3d8bbwe", "Microsoft Jigsaw", "Jigsaw puzzles", "9WZDNCRFJ9X2", GAMES),
    ("king.com.CandyCrushSaga_kgqvnymyfvs32", "Candy Crush Saga", "Promoted match-three game", "9NBLGGH18846", GAMES),
    ("king.com.CandyCrushSodaSaga_kgqvnymyfvs32", "Candy Crush Soda Saga", "Promoted match-three game", "9NBLGGH1ZRPV", GAMES),
    ("7EE7776C.LinkedInforWindows_w1wdnht996qgy", "LinkedIn", "LinkedIn app", "9WZDNCRFJ4Q7", PROMOTED),
    ("SpotifyAB.SpotifyMusic_zpdnekdrzrea0", "Spotify", "Music streaming", "9NCBCSZSJRSB", PROMOTED),
    ("Disney.37853FC22B2CE_6rarf9sa4v8jt", "Disney+", "Video streaming", "9NXQXXLFST89", PROMOTED),
    ("BytedancePte.Ltd.TikTok_6yccndn6064se", "TikTok", "Short video app", "9NH2GPH4JZS4", PROMOTED),
    ("Facebook.InstagramBeta_8xx8rvfyw5nnt", "Instagram", "Instagram app", "9NBLGGH5L9XT", PROMOTED),
    ("Facebook.Facebook_8xx8rvfyw5nnt", "Facebook", "Facebook app", "9WZDNCRFJ2WL", PROMOTED),
    ("FACEBOOK.317180B0BB486_8xx8rvfyw5nnt", "Messenger", "Facebook Messenger", "9WZDNCRF0083", PROMOTED),
    ("4DF9E0F8.Netflix_mcm4njqhnhss8", "Netflix", "Video streaming", "9WZDNCRFJ3TJ", PROMOTED),
    ("AmazonVideo.PrimeVideo_pwbj9vvecjh7j", "Prime Video", "Video streaming", "9P6RC76MSMMJ", PROMOTED),
];

/// Never offered, whatever the table says: Windows itself, the Store and its plumbing, frameworks, codecs, Xbox sign-in
#[rustfmt::skip]
const PROTECTED: &[&str] = &[
    "Microsoft.WindowsStore", "Microsoft.StorePurchaseApp", "Microsoft.DesktopAppInstaller", "Microsoft.Winget.",
    "Microsoft.SecHealthUI", "Microsoft.WindowsTerminal", "Microsoft.WindowsNotepad", "Microsoft.WindowsCalculator",
    "Microsoft.Windows.Photos", "Microsoft.Paint", "Microsoft.ScreenSketch", "Microsoft.XboxIdentityProvider",
    "Microsoft.GamingServices", "Microsoft.Xbox.TCUI", "Microsoft.MicrosoftEdge", "Microsoft.Edge",
    "MicrosoftWindows.Client.", "Microsoft.Windows.", "Microsoft.VCLibs", "Microsoft.UI.Xaml",
    "Microsoft.NET.", "Microsoft.WindowsAppRuntime", "MicrosoftCorporationII.WinAppRuntime", "Microsoft.Services.Store",
    "Microsoft.AAD.", "Microsoft.AccountsControl", "Microsoft.LockApp", "Microsoft.ECApp",
    "Microsoft.WebExperience", "Microsoft.HEIFImageExtension", "Microsoft.HEVCVideoExtension", "Microsoft.VP9VideoExtensions",
    "Microsoft.WebMediaExtensions", "Microsoft.WebpImageExtension", "Microsoft.RawImageExtension", "Microsoft.AV1VideoExtension",
    "Microsoft.MPEG2VideoExtension", "Microsoft.LanguageExperiencePack", "windows.immersivecontrolpanel", "Windows.",
];
/// Windows' own inbox components
const SYSTEM_PUBLISHER: &str = "_cw5n1h2txyewy";
/// an optional Store app under Microsoft.Windows.*
const ALLOWED: &str = "microsoft.windows.devhome_8wekyb3d8bbwe";

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub family: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub product_id: &'static str,
    pub group: &'static str,
}

fn entries() -> impl Iterator<Item = Entry> {
    PRESETS.iter().map(|&(family, title, description, product_id, group)| Entry { family, title, description, product_id, group })
}

pub fn protected(family: &str) -> bool {
    let f = family.to_lowercase();
    f != ALLOWED && (f.ends_with(SYSTEM_PUBLISHER) || PROTECTED.iter().any(|p| f.starts_with(&p.to_lowercase())))
}

pub fn preset(family: &str) -> Option<Entry> {
    entries().find(|e| e.family.eq_ignore_ascii_case(family))
}

/// Presets present for this user, in table order.
pub fn installed_clutter(installed: &[Installed]) -> Vec<Entry> {
    entries()
        .filter(|e| !protected(e.family))
        .filter(|e| installed.iter().any(|p| !p.is_framework && !p.is_resource && p.family.eq_ignore_ascii_case(e.family)))
        .collect()
}

fn explain(err: &str) -> String {
    let low = err.to_lowercase();
    for (code, text) in
        [("0x80073cfa", "Windows won't let this app be removed"), ("0x80070032", "Windows marks this app as part of the system")]
    {
        if low.contains(code) {
            return format!("{text} (0x{})", code[2..].to_uppercase());
        }
    }
    winapps::explain(err)
}

/// Remove a preset app for this user (no admin) and remember it for "Put back".
pub fn remove(family: &str, installed: &[Installed]) -> Result<String> {
    remove_with(family, installed, winapps::uninstall, &file())
}

fn remove_with(
    family: &str, installed: &[Installed], uninstall: impl Fn(&Installed) -> std::result::Result<(), String>, file: &Path,
) -> Result<String> {
    let Some(e) = preset(family) else { bail!("not one of Storely's removable presets") };
    if protected(e.family) {
        bail!("{} is part of Windows and is not removed", e.title);
    }
    let pkgs: Vec<&Installed> = installed
        .iter()
        .filter(|p| p.family.eq_ignore_ascii_case(e.family) && !p.is_bundle && !p.is_framework && !p.is_resource)
        .collect();
    let Some(newest) = pkgs.iter().max_by(|a, b| a.version.cmp(&b.version)) else {
        return Ok(format!("{} is not installed", e.title));
    };
    if pkgs.iter().any(|p| !p.removable) {
        bail!("Windows marks {} as not removable", e.title);
    }
    for p in &pkgs {
        uninstall(p).map_err(|m| Error::Msg(explain(&m)))?;
    }
    let mut all = load(file);
    all.insert(
        e.family.into(),
        Removed {
            family: e.family.into(),
            title: e.title.into(),
            product_id: e.product_id.into(),
            group: e.group.into(),
            version: newest.version_str(),
            t: now_f(),
        },
    );
    write_json(file, &all)?;
    Ok(format!("Removed {}", e.title))
}

// ------------------------------------------------------------------------------------------------ "Put back" record

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Removed {
    pub family: String,
    pub title: String,
    pub product_id: String,
    pub group: String,
    pub version: String,
    pub t: f64,
}

fn file() -> PathBuf {
    DATA_DIR.join("removed.json")
}

fn load(f: &Path) -> BTreeMap<String, Removed> {
    read_json(f).unwrap_or_default()
}

/// What Storely removed, newest first.
pub fn removed() -> Vec<Removed> {
    let mut v: Vec<Removed> = load(&file()).into_values().filter(|r| !r.product_id.is_empty()).collect();
    v.sort_by(|a, b| b.t.total_cmp(&a.t));
    v
}

/// Drop a family from the "Put back" list (after it was reinstalled, or the user dismissed it).
pub fn forget(family: &str) {
    let mut all = load(&file());
    let n = all.len();
    all.retain(|k, _| !k.eq_ignore_ascii_case(family));
    if all.len() != n {
        let _ = write_json(&file(), &all);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::tests::inst;

    #[test]
    fn table_is_sound() {
        let mut seen = std::collections::HashSet::new();
        for e in entries() {
            assert!(winapps::is_family(e.family) && !protected(e.family), "{}", e.family);
            assert!(e.product_id.len() == 12 && e.product_id.starts_with('9'), "{}", e.family);
            assert!(GROUPS.contains(&e.group) && !e.title.is_empty() && !e.description.is_empty());
            assert!(seen.insert(e.family.to_lowercase()) && seen.insert(e.product_id.to_string()), "{} twice", e.family);
        }
    }

    #[test]
    fn windows_parts_are_protected() {
        for f in ["Microsoft.WindowsStore_8wekyb3d8bbwe", "microsoft.vclibs.140.00_8wekyb3d8bbwe", "Anything_cw5n1h2txyewy",
                  "Microsoft.Windows.Photos_8wekyb3d8bbwe", "Microsoft.SecHealthUI_8wekyb3d8bbwe"] {
            assert!(protected(f), "{f}");
        }
        assert!(!protected("Microsoft.Windows.DevHome_8wekyb3d8bbwe") && !protected("SpotifyAB.SpotifyMusic_zpdnekdrzrea0"));
    }

    #[test]
    fn removes_only_presets_and_remembers_them() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("r.json");
        let fam = "Microsoft.BingNews_8wekyb3d8bbwe";
        let have = [inst("Microsoft.BingNews", "4.1.0.0"), inst("Other.App", "1.0.0.0")];
        let gone = std::sync::Mutex::new(vec![]);
        let un = |p: &Installed| { gone.lock().unwrap().push(p.name.clone()); Ok(()) };
        assert!(remove_with("Other.App_8wekyb3d8bbwe", &have, un, &f).is_err());
        assert!(gone.lock().unwrap().is_empty() && !f.exists());
        assert_eq!(remove_with(fam, &have, un, &f).unwrap(), "Removed Microsoft News");
        assert_eq!(*gone.lock().unwrap(), ["Microsoft.BingNews"]);
        assert_eq!(load(&f)[fam].version, "4.1.0.0");
        assert!(remove_with(fam, &[], un, &f).unwrap().contains("not installed"));
    }

    #[test]
    fn failures_are_not_recorded() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("r.json");
        let have = [inst("Microsoft.BingNews", "4.1.0.0")];
        let fam = "Microsoft.BingNews_8wekyb3d8bbwe";
        let e = remove_with(fam, &have, |_| Err("said 0x80073CFA: no".into()), &f).unwrap_err().to_string();
        assert!(e == "Windows won't let this app be removed (0x80073CFA)" && !f.exists());
        let fixed = [Installed { removable: false, ..have[0].clone() }];
        assert!(remove_with(fam, &fixed, |_| panic!("must not try"), &f).unwrap_err().to_string().contains("not removable"));
    }
}
