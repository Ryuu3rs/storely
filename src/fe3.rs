//! Windows Update FE3 delivery service - the same backend the Store uses to find and download packages.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::error::{Error, Result, bail};
use crate::net;

const FE3: &str = "https://fe3cr.delivery.mp.microsoft.com/ClientWebService/client.asmx";
const KNOWN_IDS: &[u32] = &[
    1, 2, 3, 11, 19, 544, 549, 2359974, 2359977, 5169044, 8788830, 23110993, 23110994, 54341900, 54343656, 59830006,
    59830007, 59830008, 60484010, 62450018, 62450019, 62450020, 66027979, 66053150, 97657898, 98822896, 98959022,
    98959023, 98959024, 98959025, 98959026, 104433538, 104900364, 105489019, 117765322, 129905029, 130040030, 132387090,
    132393049, 133399034, 138537048, 140377312, 143747671, 158941041, 158941042, 158941043, 158941044, 159123858,
    159130928, 164836897, 164847386, 164848327, 164852241, 164852246, 164852252, 164852253,
];

/// This PC's processor in Store terms.
pub const ARCH: &str = if cfg!(target_arch = "aarch64") { "arm64" } else { "x64" };

pub type Version = Vec<u64>;

pub fn vtuple(v: &str) -> Version {
    v.split('.').map(|x| x.parse().ok()).collect::<Option<Vec<u64>>>().unwrap_or_else(|| vec![0])
}

pub fn vstr(v: &[u64]) -> String {
    v.iter().map(u64::to_string).collect::<Vec<_>>().join(".")
}

static OS_VERSION: LazyLock<String> = LazyLock::new(crate::win::os_version);
static OS_ULONG: LazyLock<u64> = LazyLock::new(|| {
    vtuple(&OS_VERSION).iter().zip([48, 32, 16, 0]).map(|(x, s)| x << s).sum()
});

static DEVICE_ATTRS: LazyLock<String> = LazyLock::new(|| {
    let v = OS_VERSION.as_str();
    format!(
        "E:BranchReadinessLevel=CBB&amp;DchuNvidiaGrfxExists=1&amp;CurrentBranch=ge_release&amp;FlightRing=Retail\
         &amp;AttrDataVer=57&amp;InstallLanguage=en-US&amp;OSUILocale=en-US&amp;InstallationType=Client\
         &amp;FlightingBranchName=&amp;OSSkuId=48&amp;App=WU&amp;ProcessorManufacturer=GenuineIntel\
         &amp;AppVer={v}&amp;OSArchitecture=AMD64&amp;UpdateManagementGroup=2&amp;IsDeviceRetailDemo=0\
         &amp;IsFlightingEnabled=0&amp;TelemetryLevel=1&amp;DefaultUserRegion=244&amp;WuClientVer={v}\
         &amp;OSVersion={v}&amp;DeviceFamily=Windows.Desktop"
    )
});

pub fn runnable(arch: &str) -> &'static [&'static str] {
    match arch {
        "arm64" => &["arm64", "neutral", "arm", "x64", "x86"],
        _ => &["x64", "neutral", "x86"],
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PackageFile {
    /// e.g. OpenAI.Codex_26.930.2377.0_x64__2p2nqsd0c76g0
    pub identity: String,
    pub name: String,
    pub version: Version,
    pub arch: String,
    pub ext: String,
    pub size: u64,
    /// base64 SHA1, as published by Microsoft
    pub digest: String,
    pub update_id: String,
    pub revision: String,
    /// processor types actually inside a bundle (from Microsoft's applicability blob)
    pub bundled_archs: Vec<String>,
    /// (platform code, min Windows version): 0 universal, 3 desktop, 5 Xbox
    pub targets: Vec<(i64, u64)>,
    /// (arch, version) of the app packages inside a bundle
    pub bundled: Vec<(String, Version)>,
}

impl PackageFile {
    pub fn filename(&self) -> String {
        format!("{}.{}", self.identity, self.ext)
    }

    pub fn is_bundle(&self) -> bool {
        self.ext.ends_with("bundle")
    }

    pub fn version_str(&self) -> String {
        vstr(&self.version)
    }

    /// Version of the app this file actually installs on a PC with `arch`. A bundle's own version is a separate
    /// number (Microsoft News: bundle 4.7 holds app 4.56), and comparing bundles offers downgrades as "updates".
    pub fn app_version(&self, arch: &str) -> Option<&Version> {
        if !self.is_bundle() {
            return Some(&self.version);
        }
        // a later entry for the same processor wins, like a dictionary built from the list
        runnable(arch).iter().find_map(|a| self.bundled.iter().rev().find(|(x, _)| x == a).map(|(_, v)| v))
    }
}

/// Drop builds that can't run here: other devices (Xbox, HoloLens), a newer Windows, or bundles whose contents are
/// only for other processors.
pub fn for_this_pc(
    files: Vec<PackageFile>, platforms: &HashMap<String, Vec<(String, u64)>>, arch: &str,
) -> Vec<PackageFile> {
    let os = *OS_ULONG;
    let run = runnable(arch);
    files
        .into_iter()
        .filter(|f| {
            platforms.get(&f.identity).is_none_or(|ps| {
                ps.iter().any(|(p, mv)| {
                    *mv <= os && ["windows.desktop", "windows.universal"].contains(&p.to_lowercase().as_str())
                })
            }) && (f.targets.is_empty() || f.targets.iter().any(|(t, mv)| matches!(t, 0 | 3) && *mv <= os))
                && (f.bundled_archs.is_empty() || f.bundled_archs.iter().any(|a| run.contains(&a.as_str())))
        })
        .collect()
}

fn envelope(action: &str, to: &str, body: &str) -> String {
    let now = crate::win::unix_now();
    let (created, expires) = (iso(now), iso(now + 300));
    let id = crate::win::uuid4();
    format!(
        r#"<s:Envelope xmlns:a="http://www.w3.org/2005/08/addressing" xmlns:s="http://www.w3.org/2003/05/soap-envelope">
<s:Header>
 <a:Action s:mustUnderstand="1">http://www.microsoft.com/SoftwareDistribution/Server/ClientWebService/{action}</a:Action>
 <a:MessageID>urn:uuid:{id}</a:MessageID>
 <a:To s:mustUnderstand="1">{to}</a:To>
 <o:Security s:mustUnderstand="1" xmlns:o="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd">
  <Timestamp xmlns="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd"><Created>{created}</Created><Expires>{expires}</Expires></Timestamp>
  <wuws:WindowsUpdateTicketsToken wsu:id="ClientMSA" xmlns:wsu="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd" xmlns:wuws="http://schemas.microsoft.com/msus/2014/10/WindowsUpdateAuthorization">
   <TicketType Name="MSA" Version="1.0" Policy="MBI_SSL"></TicketType>
  </wuws:WindowsUpdateTicketsToken>
 </o:Security>
</s:Header>
<s:Body>{body}</s:Body>
</s:Envelope>"#
    )
}

fn iso(t: u64) -> String {
    let (y, mo, d, h, mi, s) = crate::win::civil(t as i64);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.000Z")
}

fn soap(action: &str, url: &str, body: &str) -> Result<String> {
    net::post_xml(url, &envelope(action, url, body))
}

pub fn cookie() -> Result<String> {
    let now = iso(crate::win::unix_now());
    let x = soap(
        "GetCookie",
        FE3,
        &format!(
            r#"<GetCookie xmlns="http://www.microsoft.com/SoftwareDistribution/Server/ClientWebService"><oldCookie></oldCookie><lastChange>2015-10-21T17:01:07.1472913Z</lastChange><currentTime>{now}</currentTime><protocolVersion>1.40</protocolVersion></GetCookie>"#
        ),
    )?;
    between(&x, "<EncryptedData>", "</EncryptedData>")
        .map(str::to_string)
        .ok_or_else(|| Error::msg("delivery service gave no cookie"))
}

fn between<'a>(s: &'a str, a: &str, b: &str) -> Option<&'a str> {
    let i = s.find(a)? + a.len();
    Some(&s[i..i + s[i..].find(b)?])
}

macro_rules! re {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pat).unwrap());
    };
}
re!(RE_UPDATE, r"(?s)<Update><ID>(\d+)</ID><Xml>(.*?)</Xml></Update>");
re!(RE_INFO, r"(?s)<UpdateInfo><ID>(\d+)</ID>.*?<Xml>(.*?)</Xml></UpdateInfo>");
re!(
    RE_FILE,
    r#"(?i)<File FileName="[^"]+\.((?:e?appx|e?msix)(?:bundle)?)"[^>]*?Digest="([^"]+)"[^>]*?Size="(\d+)"[^>]*?InstallerSpecificIdentifier="([^"]+)""#
);
re!(RE_IDENT, r#"UpdateID="([^"]+)" RevisionNumber="(\d+)""#);
re!(RE_PKG, r"^([^_]+)_([\d.]+)_([^_]*)_");
re!(RE_BLOB, r"(?s)<ApplicabilityBlob>(\{.*?\})</ApplicabilityBlob>");
re!(RE_LOCATION, r"(?s)<FileLocation><FileDigest>(.*?)</FileDigest><Url>(.*?)</Url>");
re!(RE_CATEGORY, r"\A[0-9A-Fa-f-]{36}\z");

/// `&lt;` etc. -> characters (the only entities these services use).
pub fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let hit = rest.find(';').filter(|e| *e <= 10).and_then(|e| {
            let c = match &rest[1..e] {
                "lt" => '<',
                "gt" => '>',
                "amp" => '&',
                "quot" => '"',
                "apos" => '\'',
                n if n.starts_with("#x") => char::from_u32(u32::from_str_radix(&n[2..], 16).ok()?)?,
                n if n.starts_with('#') => char::from_u32(n[1..].parse().ok()?)?,
                _ => return None,
            };
            Some((c, e))
        });
        match hit {
            Some((c, e)) => {
                out.push(c);
                rest = &rest[e + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Every package file the delivery service offers for a Store category (the app and usually its frameworks).
pub fn packages(wu_category: &str) -> Result<Vec<PackageFile>> {
    if !RE_CATEGORY.is_match(wu_category) {
        bail!("unexpected delivery category {wu_category:?}");
    }
    let ids: String = KNOWN_IDS.iter().map(|i| format!("<int>{i}</int>")).collect();
    let (cookie, attrs) = (cookie()?, DEVICE_ATTRS.as_str());
    let body = format!(
        r#"<SyncUpdates xmlns="http://www.microsoft.com/SoftwareDistribution/Server/ClientWebService">
 <cookie><Expiration>2045-03-11T02:02:48Z</Expiration><EncryptedData>{cookie}</EncryptedData></cookie>
 <parameters>
  <ExpressQuery>false</ExpressQuery>
  <InstalledNonLeafUpdateIDs>{ids}</InstalledNonLeafUpdateIDs>
  <OtherCachedUpdateIDs></OtherCachedUpdateIDs>
  <SkipSoftwareSync>false</SkipSoftwareSync>
  <NeedTwoGroupOutOfScopeUpdates>true</NeedTwoGroupOutOfScopeUpdates>
  <FilterAppCategoryIds><CategoryIdentifier><Id>{wu_category}</Id></CategoryIdentifier></FilterAppCategoryIds>
  <TreatAppCategoryIdsAsInstalled>true</TreatAppCategoryIdsAsInstalled>
  <AlsoPerformRegularSync>false</AlsoPerformRegularSync>
  <ComputerSpec/>
  <ExtendedUpdateInfoParameters>
   <XmlUpdateFragmentTypes><XmlUpdateFragmentType>Extended</XmlUpdateFragmentType></XmlUpdateFragmentTypes>
   <Locales><string>en-US</string><string>en</string></Locales>
  </ExtendedUpdateInfoParameters>
  <ClientPreferredLanguages><string>en-US</string></ClientPreferredLanguages>
  <ProductsParameters>
   <SyncCurrentVersionOnly>false</SyncCurrentVersionOnly>
   <DeviceAttributes>{attrs}</DeviceAttributes>
   <CallerAttributes>E:Interactive=1&amp;IsSeeker=1&amp;</CallerAttributes>
   <Products/>
  </ProductsParameters>
 </parameters>
</SyncUpdates>"#
    );
    Ok(parse_sync(&unescape(&soap("SyncUpdates", FE3, &body)?)))
}

pub fn parse_sync(sync: &str) -> Vec<PackageFile> {
    let mut files = HashMap::new();
    for m in RE_UPDATE.captures_iter(sync) {
        if let Some(f) = RE_FILE.captures(m.get(2).unwrap().as_str()) {
            files.insert(m.get(1).unwrap().as_str(), f);
        }
    }
    let mut out = Vec::new();
    for m in RE_INFO.captures_iter(sync) {
        let x = m.get(2).unwrap().as_str();
        let (Some(f), Some(ident)) = (files.get(m.get(1).unwrap().as_str()), RE_IDENT.captures(x)) else { continue };
        if !x.contains("SecuredFragment") {
            continue;
        }
        let Some(p) = RE_PKG.captures(&f[4]) else { continue };
        let mut pkg = PackageFile {
            identity: f[4].to_string(),
            name: p[1].to_string(),
            version: vtuple(&p[2]),
            arch: p[3].to_lowercase(),
            ext: f[1].to_lowercase(),
            size: f[3].parse().unwrap_or(0),
            digest: f[2].to_string(),
            update_id: ident[1].to_string(),
            revision: ident[2].to_string(),
            ..Default::default()
        };
        // the identity becomes a file name: never let a path through
        if pkg.identity.contains(['/', '\\', ':']) || pkg.identity.contains("..") {
            continue;
        }
        if let Some(b) = RE_BLOB.captures(x).and_then(|b| serde_json::from_str::<Value>(&b[1]).ok()) {
            read_blob(&mut pkg, &b);
        }
        out.push(pkg);
    }
    out
}

fn num(v: &Value) -> Option<i128> {
    v.as_i64().map(i128::from).or_else(|| v.as_u64().map(i128::from)).or_else(|| v.as_str()?.parse().ok())
}

fn read_blob(pkg: &mut PackageFile, b: &Value) {
    let inner: Vec<&str> =
        b["content.bundledPackages"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let archs: BTreeSet<String> =
        inner.iter().filter_map(|s| s.split('_').nth(2)).map(str::to_lowercase).collect();
    pkg.bundled_archs = archs.into_iter().collect();
    for s in inner {
        let parts: Vec<&str> = s.split('_').collect();
        if parts.len() == 5 && parts[3].is_empty() && parts[0].eq_ignore_ascii_case(&pkg.name) {
            pkg.bundled.push((parts[2].to_lowercase(), vtuple(parts[1])));
        }
    }
    pkg.targets = b["content.targetPlatforms"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| {
            (
                num(&t["platform.target"]).unwrap_or(-1) as i64,
                num(&t["platform.minVersion"]).unwrap_or(0) as u64,
            )
        })
        .collect();
}

/// Is version `v` an update on the installed version's line? Microsoft serves parallel lines under one name: builds
/// for other Windows editions (2019.x Groove next to 11.x Media Player) and per-hardware lines (Realtek 1.x and 2.x).
/// While Microsoft still offers builds with your first number, stay on it. Once it doesn't, the line has moved on
/// (XBOX 2608 -> 2609): follow it upward, same number of digits or a small step only.
pub fn same_line(v: &[u64], line: &[u64], offered_majors: &HashSet<u64>) -> bool {
    let (Some(&new), Some(&old)) = (v.first(), line.first()) else { return true };
    if old == new {
        return true;
    }
    if offered_majors.contains(&old) {
        return false;
    }
    new > old && (new.to_string().len() == old.to_string().len() || new - old <= 2)
}

pub fn majors<'a>(versions: impl IntoIterator<Item = &'a Version>) -> HashSet<u64> {
    versions.into_iter().filter_map(|v| v.first().copied()).collect()
}

/// Newest package for this PC. `line` = installed version: stay on its version line (see `same_line`).
pub fn best<'a>(files: &'a [PackageFile], name: &str, arch: &str, line: Option<&[u64]>) -> Option<&'a PackageFile> {
    let mut ok: Vec<&PackageFile> = files
        .iter()
        .filter(|f| f.name.eq_ignore_ascii_case(name) && [arch, "neutral", ""].contains(&f.arch.as_str()))
        .collect();
    if let Some(line) = line {
        let offered = majors(ok.iter().map(|f| &f.version));
        ok.retain(|f| same_line(&f.version, line, &offered));
    }
    ok.into_iter().max_by(|a, b| (&a.version, a.arch == arch).cmp(&(&b.version, b.arch == arch)))
}

/// `Error::NotPublished` when a version is listed but its download isn't live yet.
pub fn download_url(pkg: &PackageFile) -> Result<String> {
    let body = format!(
        r#"<GetExtendedUpdateInfo2 xmlns="http://www.microsoft.com/SoftwareDistribution/Server/ClientWebService"><updateIDs><UpdateIdentity><UpdateID>{}</UpdateID><RevisionNumber>{}</RevisionNumber></UpdateIdentity></updateIDs><infoTypes><XmlUpdateFragmentType>FileUrl</XmlUpdateFragmentType><XmlUpdateFragmentType>FileDecryption</XmlUpdateFragmentType></infoTypes><deviceAttributes>{}</deviceAttributes></GetExtendedUpdateInfo2>"#,
        pkg.update_id, pkg.revision, *DEVICE_ATTRS
    );
    let x = soap("GetExtendedUpdateInfo2", &format!("{FE3}/secured"), &body)?;
    pick_url(&x, &pkg.digest).ok_or_else(|| {
        Error::NotPublished(format!(
            "Microsoft has announced {} {} but hasn't published its download yet",
            pkg.name,
            pkg.version_str()
        ))
    })
}

/// One update carries several files (package + block-map cab): take the one whose digest is the package's.
fn pick_url(x: &str, digest: &str) -> Option<String> {
    RE_LOCATION.captures_iter(x).find_map(|m| {
        let url = unescape(&m[2]);
        let host = net::host(&url)?;
        (&m[1] == digest && (host == "microsoft.com" || host.ends_with(".microsoft.com"))).then_some(url)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn pkg(name: &str, version: &str, arch: &str) -> PackageFile {
        PackageFile {
            identity: format!("{name}_{version}_{arch}__8wekyb3d8bbwe"),
            name: name.into(),
            version: vtuple(version),
            arch: arch.into(),
            ext: "msix".into(),
            size: 1,
            ..Default::default()
        }
    }

    #[test]
    fn best_stays_on_installed_version_line() {
        let n = "Microsoft.ZuneMusic";
        let files =
            [pkg(n, "2019.22.1", "x64"), pkg(n, "11.2409.5", "x64"), pkg(n, "11.2410.1", "x64"), pkg(n, "11.2411.0", "arm64")];
        assert_eq!(best(&files, n, "x64", Some(&[11, 2400])).unwrap().version_str(), "11.2410.1");
        assert_eq!(best(&files, n, "x64", None).unwrap().version_str(), "2019.22.1");
    }

    #[test]
    fn same_line_table() {
        let t: &[(&[u64], &[u64], &[u64], bool)] = &[
            (&[2609, 1001, 16], &[2608, 1001, 17], &[2609], true),
            (&[22608, 1401, 1], &[22606, 1401, 3], &[22608], true),
            (&[11, 2410], &[11, 2409], &[11], true),
            (&[2, 54, 397], &[1, 54, 398], &[1, 2], false),
            (&[2019, 22], &[11, 2409], &[11, 2019], false),
            (&[2019, 22], &[11, 2409], &[2019], false),
            (&[1, 21], &[2024, 203], &[1], false),
            (&[2, 0], &[1, 9], &[2], true),
            (&[10, 0], &[9, 5], &[10], true),
            (&[10, 0], &[9, 5], &[9, 10], false),
        ];
        for (new, old, offered, ok) in t {
            assert_eq!(same_line(new, old, &offered.iter().copied().collect()), *ok, "{new:?} from {old:?}");
        }
    }

    #[test]
    fn best_finds_date_style_update_and_stays_on_realtek_line() {
        let f = [pkg("Microsoft.GamingApp", "2609.1001.16.0", "x64")];
        assert!(best(&f, "Microsoft.GamingApp", "x64", Some(&[2608, 1001, 17, 0])).is_some());
        let f = [pkg("Realtek", "1.54.398.0", "x64"), pkg("Realtek", "2.54.397.0", "x64")];
        assert_eq!(best(&f, "Realtek", "x64", Some(&[1, 54, 398, 0])).unwrap().version_str(), "1.54.398.0");
    }

    #[test]
    fn inner_version_prefers_this_pcs_processor() {
        let f = PackageFile {
            ext: "appxbundle".into(),
            bundled: vec![("x86".into(), vec![1, 1]), ("x64".into(), vec![1, 2]), ("arm".into(), vec![1, 3])],
            ..Default::default()
        };
        assert_eq!(f.app_version("x64"), Some(&vec![1, 2]));
        assert_eq!(PackageFile { ext: "msixbundle".into(), ..Default::default() }.app_version("x64"), None);
    }

    #[test]
    fn for_this_pc_drops_xbox_and_arm_only() {
        let xbox = PackageFile { targets: vec![(5, 0)], ..pkg("A", "1.0", "x64") };
        let arm = PackageFile { bundled_archs: vec!["arm64".into()], ext: "msixbundle".into(), ..pkg("A", "1.0", "neutral") };
        let future = PackageFile { targets: vec![(3, u64::MAX)], ..pkg("A", "1.0", "x64") };
        let ok = PackageFile { targets: vec![(3, 0)], ..pkg("A", "1.0", "x64") };
        assert_eq!(for_this_pc(vec![xbox, arm, future, ok.clone()], &HashMap::new(), "x64"), [ok]);
    }

    #[test]
    fn sync_answer_is_parsed_and_paths_refused() {
        let one = |id: u32, ident: &str| {
            format!(
                r#"<Update><ID>{id}</ID><Xml><File FileName="x.msixbundle" Digest="abc=" Size="42" InstallerSpecificIdentifier="{ident}"/></Xml></Update>
                <UpdateInfo><ID>{id}</ID><Deployment/><Xml><UpdateIdentity UpdateID="u-{id}" RevisionNumber="3"/><SecuredFragment/><ApplicabilityBlob>{{"content.bundledPackages":["Foo.App_1.5.0.0_x64__abc","Foo.App_1.5.0.0_neutral_split.scale-200_abc"],"content.targetPlatforms":[{{"platform.minVersion":2814750438195200,"platform.target":3}}]}}</ApplicabilityBlob></Xml></UpdateInfo>"#
            )
        };
        let out = parse_sync(&(one(1, "Foo.App_9.0.0.0_neutral_~_abc") + &one(2, r"Foo\..\x_1.0_x64__abc")));
        assert_eq!(out.len(), 1);
        let f = &out[0];
        assert_eq!((f.version_str().as_str(), f.size, f.revision.as_str()), ("9.0.0.0", 42, "3"));
        assert_eq!(f.app_version("x64"), Some(&vec![1, 5, 0, 0]));
        assert_eq!(f.targets, [(3, 2814750438195200)]);
    }

    #[test]
    fn download_address_must_match_digest_and_host() {
        let loc = |d: &str, u: &str| format!("<FileLocation><FileDigest>{d}</FileDigest><Url>{u}</Url></FileLocation>");
        let good = "http://tlu.dl.delivery.mp.microsoft.com/f?a=1&amp;b=2";
        let x = loc("cab", good) + &loc("pkg", "http://microsoft.com.evil.example/f") + &loc("pkg", good);
        assert_eq!(pick_url(&x, "pkg").unwrap(), "http://tlu.dl.delivery.mp.microsoft.com/f?a=1&b=2");
        assert_eq!(pick_url(&x, "other"), None);
    }

    #[test]
    fn entities() {
        assert_eq!(unescape("&lt;a b=&quot;1&quot;&gt; &amp;amp; &#39;&#x41; & x &nope;"), "<a b=\"1\"> &amp; 'A & x &nope;");
    }

    #[test]
    fn categories_are_checked_before_use() {
        assert!(packages("</Id><x>").is_err());
    }
}
