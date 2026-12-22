//! Update engine: what is installed, what is newer, and getting it installed - without the Store app or its queue.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

use crate::catalog::{Catalog, Product};
use crate::download::{Algo, fetch};
use crate::error::{Error, Result, bail};
use crate::fe3::{self, ARCH, PackageFile, Version, vstr};
use crate::paths::{DATA_DIR, DOWNLOAD_DIR, ROLLBACK_DIR, read_json, write_atomic};
use crate::perms::{self, Change};
use crate::win::{InstallLock, need_space};
use crate::winapps::{self, AppEntry, InstallOptions, Installed, already_newer, newest};
use crate::{admin, log, storequeue, volumes, win};

const SKIP_FAMILIES: [&str; 1] = ["Microsoft.WindowsStore_8wekyb3d8bbwe"];
const MB: u64 = 1 << 20;

/// (stage, done, total, message); stage = download, verify, deps, install, done
pub type Report<'a> = &'a (dyn Fn(&str, u64, u64, &str) + Sync);

pub fn quiet(_: &str, _: u64, _: u64, _: &str) {}

#[derive(Clone, Debug)]
pub struct Prepared {
    pub pkg: PackageFile,
    pub main: PathBuf,
    pub deps: Vec<PathBuf>,
    /// permissions the new version adds over the installed one
    pub perms: Change,
    /// the user chose an older version: only then may Windows go backwards
    pub older: bool,
}

/// One package from an offline copy, checked and ready for the user to approve.
#[derive(Clone, Debug)]
pub struct OfflineItem {
    /// private copy (DATA_DIR\offline\...), signature checked there
    pub path: PathBuf,
    pub info: winapps::PackageInfo,
    /// version on this PC now, "" if not installed
    pub installed: String,
    pub downgrade: bool,
    pub same: bool,
    pub perms: Change,
}

impl OfflineItem {
    pub fn label(&self) -> &str {
        if self.info.display_name.is_empty() { &self.info.name } else { &self.info.display_name }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Change1 {
    pub t: f64,
    pub from: String,
    pub to: String,
    pub size: u64,
    pub file: String,
}

fn changelog_file() -> PathBuf {
    DATA_DIR.join("changelog.json")
}

static CHANGELOG: Mutex<()> = Mutex::new(());

/// Per-app record of what Storely installed and when.
fn add_change(family: &str, c: Change1) {
    let _g = CHANGELOG.lock().unwrap_or_else(|e| e.into_inner());
    let mut all: BTreeMap<String, Vec<Change1>> = read_json(&changelog_file()).unwrap_or_default();
    let list = all.entry(family.into()).or_default();
    list.push(c);
    list.drain(..list.len().saturating_sub(50));
    if let Ok(b) = serde_json::to_vec(&all) {
        let _ = write_atomic(&changelog_file(), &b);
    }
}

pub fn changelog(family: &str) -> Vec<Change1> {
    read_json::<BTreeMap<String, Vec<Change1>>>(&changelog_file()).and_then(|mut m| m.remove(family)).unwrap_or_default()
}

#[derive(Clone, Debug, Default)]
pub struct App {
    pub family: String,
    pub installed: Option<Installed>,
    pub product: Option<Arc<Product>>,
    pub entries: Vec<AppEntry>,
    pub latest: Option<PackageFile>,
    pub check_error: String,
    pub files: Arc<Vec<PackageFile>>,
    pub bundle: Option<Installed>,
    pub pool: Arc<Vec<PackageFile>>,
    /// "all" = never update, or a version to skip
    pub held: String,
}

impl App {
    /// The version `f` would leave installed: for a bundle, the app inside it for this PC (bundles carry their own,
    /// unrelated number). Falls back to the bundle number only if Microsoft didn't say what's inside.
    pub fn target<'a>(&self, f: &'a PackageFile) -> &'a Version {
        f.app_version(ARCH).unwrap_or(&f.version)
    }

    /// What `target(f)` is compared against: the installed app's version, or - only when a bundle's contents are
    /// unknown - the installed bundle's own number.
    pub fn base(&self, f: Option<&PackageFile>) -> Version {
        if let (Some(f), Some(b)) = (f, &self.bundle)
            && f.is_bundle()
            && f.app_version(ARCH).is_none()
        {
            return b.version.clone();
        }
        self.installed.as_ref().map_or_else(|| vec![0], |i| i.version.clone())
    }

    pub fn current_str(&self) -> String {
        vstr(&self.base(self.latest.as_ref()))
    }

    pub fn latest_str(&self) -> String {
        self.latest.as_ref().map(|l| vstr(self.target(l))).unwrap_or_default()
    }

    pub fn title(&self) -> String {
        if let Some(p) = &self.product {
            return p.title.clone();
        }
        if let Some(e) = self.entries.first().filter(|e| !e.display_name.is_empty() && !e.display_name.starts_with("ms-resource")) {
            return e.display_name.clone();
        }
        let n = self.installed.as_ref().map_or(self.family.as_str(), |i| &i.name);
        n.rsplit('.').next().unwrap_or(n).to_string()
    }

    pub fn is_held(&self) -> bool {
        !self.held.is_empty()
            && (self.held == "all"
                || self.latest.as_ref().is_some_and(|l| self.held == l.version_str() || self.held == self.latest_str()))
    }

    /// Something newer exists, held or not.
    pub fn newer(&self) -> bool {
        self.installed.is_some() && self.latest.as_ref().is_some_and(|l| *self.target(l) > self.base(Some(l)))
    }

    pub fn update_available(&self) -> bool {
        self.newer() && !self.is_held()
    }

    pub fn package_name(&self) -> String {
        match &self.installed {
            Some(i) => i.name.clone(),
            None => self.family.rsplit_once('_').map_or(self.family.as_str(), |x| x.0).to_string(),
        }
    }

    fn publisher(&self) -> Option<&str> {
        self.installed.as_ref().map(|i| i.publisher.as_str())
    }

    /// From everything Microsoft offers, keep what fits this PC and this app's version line, and pick the newest.
    fn choose(&mut self, files: Vec<PackageFile>) {
        let name = self.package_name();
        let mine: Vec<&PackageFile> = files.iter().filter(|f| f.name.eq_ignore_ascii_case(&name)).collect();
        let bundles = mine.iter().any(|f| f.is_bundle());
        let mut pool: Vec<&PackageFile> = if self.bundle.is_some() && bundles {
            mine.iter().copied().filter(|f| f.is_bundle()).collect()
        } else {
            mine.iter().copied().filter(|f| !f.is_bundle()).collect()
        };
        if pool.is_empty() {
            pool = mine;
        }
        let none = pool.is_empty();
        pool.retain(|f| [ARCH, "neutral", ""].contains(&f.arch.as_str()));
        let offered = fe3::majors(pool.iter().map(|f| self.target(f)));
        if self.installed.is_some() {
            pool.retain(|f| fe3::same_line(self.target(f), &self.base(Some(f)), &offered));
        }
        let pool: Vec<PackageFile> = pool.into_iter().cloned().collect();
        self.latest = pool
            .iter()
            .max_by(|a, b| (self.target(a), a.arch == ARCH, &a.version).cmp(&(self.target(b), b.arch == ARCH, &b.version)))
            .cloned();
        if none {
            self.check_error = "no build for this edition of Windows in Microsoft's delivery service".into();
        }
        // a pool but nothing on this version line: Microsoft only has other-edition builds - nothing to update
        self.pool = Arc::new(pool);
        self.files = Arc::new(files);
    }
}

/// Run `f` over `items` on up to `threads` threads; progress(done, total) after each.
pub fn parallel<T: Sync, R: Send>(threads: usize, items: &[T], f: impl Fn(&T) -> R + Sync, progress: impl Fn(usize, usize) + Sync) -> Vec<R> {
    let (next, done) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let out: Mutex<Vec<Option<R>>> = Mutex::new(items.iter().map(|_| None).collect());
    std::thread::scope(|s| {
        for _ in 0..threads.min(items.len()) {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(x) = items.get(i) else { return };
                    let r = f(x);
                    out.lock().unwrap_or_else(|e| e.into_inner())[i] = Some(r);
                    progress(done.fetch_add(1, Ordering::Relaxed) + 1, items.len());
                }
            });
        }
    });
    out.into_inner().unwrap_or_else(|e| e.into_inner()).into_iter().flatten().collect()
}

pub struct Engine {
    pub catalog: Catalog,
    pub keep_rollback: AtomicBool,
    /// family -> "all" | version to skip
    pub holds: Mutex<BTreeMap<String, String>>,
    /// false in the background updater: no surprise admin prompts
    pub allow_admin: bool,
    apps: Mutex<BTreeMap<String, App>>,
    all: Mutex<Arc<Vec<Installed>>>,
    /// Windows' installer jams when jobs overlap: one at a time, PC-wide
    lock: InstallLock,
}

fn guard<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Engine {
    pub fn new(s: &crate::settings::Settings) -> Self {
        Engine {
            catalog: Catalog::new(&s.market),
            keep_rollback: s.keep_rollback.into(),
            holds: Mutex::new(s.holds.clone()),
            allow_admin: true,
            apps: Mutex::default(),
            all: Mutex::default(),
            lock: InstallLock::new(r"Local\Storely-Install"),
        }
    }

    /// For the background updater: never asks for admin.
    pub fn unattended(s: &crate::settings::Settings) -> Self {
        Engine { allow_admin: false, ..Self::new(s) }
    }

    pub fn apps(&self) -> Vec<App> {
        guard(&self.apps).values().cloned().collect()
    }

    #[cfg(test)]
    pub fn put(&self, apps: Vec<App>) {
        *guard(&self.apps) = apps.into_iter().map(|a| (a.family.clone(), a)).collect();
    }

    pub fn app(&self, family: &str) -> Option<App> {
        let a = guard(&self.apps);
        a.get(family).or_else(|| a.values().find(|x| x.family.eq_ignore_ascii_case(family))).cloned()
    }

    pub fn all_installed(&self) -> Arc<Vec<Installed>> {
        guard(&self.all).clone()
    }

    pub fn refresh_installed(&self) -> Result<Arc<Vec<Installed>>> {
        let all = Arc::new(winapps::installed()?);
        *guard(&self.all) = all.clone();
        Ok(all)
    }

    // ------------------------------------------------------------------------------------------------- inventory

    pub fn scan(&self, progress: impl Fn(usize, usize) + Sync) -> Result<()> {
        self.read(BTreeMap::new(), progress)
    }

    /// Read what's installed again, keeping what's already known about each app (its Store entry, the last check).
    pub fn rescan(&self) -> Result<()> {
        let known = guard(&self.apps).clone();
        self.read(known, |_, _| {})
    }

    fn read(&self, known: BTreeMap<String, App>, progress: impl Fn(usize, usize) + Sync) -> Result<()> {
        let all = self.refresh_installed()?;
        let bundles: HashMap<&str, &Installed> = all.iter().filter(|p| p.is_bundle).map(|p| (p.family.as_str(), p)).collect();
        let mut fams: BTreeMap<&str, &Installed> = BTreeMap::new();
        for p in all.iter() {
            if p.is_bundle || p.is_framework || p.is_resource || !p.is_store || SKIP_FAMILIES.contains(&p.family.as_str()) {
                continue;
            }
            let better = fams
                .get(p.family.as_str())
                .is_none_or(|c| [ARCH, "neutral"].contains(&p.arch.as_str()) && p.version >= c.version);
            if better {
                fams.insert(&p.family, p);
            }
        }
        let fams: Vec<&Installed> = fams.into_values().collect();
        let apps = parallel(
            8,
            &fams,
            |p| App {
                product: known.get(&p.family).and_then(|a| a.product.clone()).or_else(|| self.catalog.by_family(&p.family).unwrap_or_else(|e| {
                    log::warn(&format!("catalog lookup {}: {e}", p.family));
                    None
                }).map(Arc::new)),
                family: p.family.clone(),
                entries: winapps::manifest_apps(&p.location),
                bundle: bundles.get(p.family.as_str()).map(|b| (*b).clone()),
                held: guard(&self.holds).get(&p.family).cloned().unwrap_or_default(),
                installed: Some((*p).clone()),
                ..known.get(&p.family).cloned().unwrap_or_default()
            },
            progress,
        );
        if let Err(e) = self.catalog.save() {
            log::warn(&format!("couldn't save the catalogue cache: {e}"));
        }
        *guard(&self.apps) = apps.into_iter().map(|a| (a.family.clone(), a)).collect();
        Ok(())
    }

    pub fn check(&self, app: &mut App) {
        app.check_error.clear();
        app.held = guard(&self.holds).get(&app.family).cloned().unwrap_or_default();
        let Some((p, cat)) = app.product.clone().and_then(|p| p.wu_category.clone().map(|c| (p, c))) else {
            app.check_error = "not updatable from the Store catalogue".into();
            return;
        };
        match fe3::packages(&cat) {
            Ok(f) => app.choose(fe3::for_this_pc(f, &p.platforms, ARCH)),
            Err(e) => app.check_error = format!("check failed: {e}"),
        }
        // store only what a check finds out, so an install that finished meanwhile isn't undone
        if let Some(a) = guard(&self.apps).get_mut(&app.family) {
            a.check_error = app.check_error.clone();
            a.held = app.held.clone();
            a.latest = app.latest.clone();
            a.files = app.files.clone();
            a.pool = app.pool.clone();
        }
    }

    pub fn check_all(&self, progress: impl Fn(usize, usize) + Sync) {
        let apps: Vec<App> =
            self.apps().into_iter().filter(|a| a.product.as_ref().is_some_and(|p| p.wu_category.is_some())).collect();
        parallel(6, &apps, |a| self.check(&mut a.clone()), progress);
    }

    /// Change what's held back; takes effect at once.
    pub fn set_holds(&self, holds: &BTreeMap<String, String>) {
        *guard(&self.holds) = holds.clone();
        for a in guard(&self.apps).values_mut() {
            a.held = holds.get(&a.family).cloned().unwrap_or_default();
        }
    }

    // --------------------------------------------------------------------------------------------------- install

    fn get(&self, pkg: &PackageFile, publisher: Option<&str>, report: Report, cancel: &AtomicBool, url: Option<String>) -> Result<PathBuf> {
        let dest = DOWNLOAD_DIR.join(pkg.filename());
        report("download", 0, pkg.size, &format!("Downloading {} {}", pkg.name, pkg.version_str()));
        let url = url.map_or_else(|| fe3::download_url(pkg), Ok)?;
        let mb = |n: u64| n as f64 / MB as f64;
        let show = |d: u64, t: u64, s: f64| {
            report("download", d, t, &format!("{:.0} / {:.0} MB  ({:.1} MB/s)", mb(d), mb(t), s / MB as f64))
        };
        fetch(&url, &dest, pkg.size, &pkg.digest, Algo::Sha1, &show, cancel)?;
        report("verify", 0, 0, "Checking Microsoft signature");
        let (ok, why) = winapps::verify_signature(&dest, publisher);
        if !ok {
            let _ = std::fs::remove_file(&dest);
            bail!("signature check failed - deleted ({why})");
        }
        log::info(&format!("verified {}: {why}", pkg.filename()));
        Ok(dest)
    }

    /// Frameworks the package needs that this PC doesn't have (`everything`: all of them, for another PC).
    fn dependencies(&self, main: &Path, files: &[PackageFile], report: Report, cancel: &AtomicBool, everything: bool) -> Result<Vec<PathBuf>> {
        let all = self.all_installed();
        let mut out = vec![];
        for dep in winapps::package_dependencies(main) {
            if !everything && newest(&all, &dep.name).is_some_and(|h| h.version >= dep.min_version) {
                continue;
            }
            let want = vstr(&dep.min_version);
            report("deps", 0, 0, &format!("Needs {} {want}", dep.name));
            let enough = |c: &PackageFile| c.version >= dep.min_version;
            let mut cand = fe3::best(files, &dep.name, ARCH, None).filter(|c| enough(c)).cloned();
            if cand.is_none() {
                let cat = self.catalog.by_family(&dep.family())?.and_then(|p| p.wu_category);
                let Some(cat) = cat else { bail!("needs {} {want}, which is not in the Store catalogue", dep.name) };
                let more = fe3::packages(&cat)?;
                let best = fe3::best(&more, &dep.name, ARCH, None);
                if !best.is_some_and(enough) {
                    let have = best.map_or("nothing".into(), PackageFile::version_str);
                    bail!("needs {} >= {want}; Microsoft offers {have}", dep.name);
                }
                cand = best.cloned();
            }
            if let Some(c) = cand {
                out.push(self.get(&c, Some(&dep.publisher), report, cancel, None)?);
            }
        }
        Ok(out)
    }

    /// Every build Microsoft still serves for this app on this PC's version line, newest first (older-version
    /// picker). One entry per version, preferring this PC's processor over neutral.
    pub fn versions(&self, app: &mut App) -> Vec<PackageFile> {
        if app.pool.is_empty() {
            self.check(app);
        }
        let mut best: BTreeMap<&Version, &PackageFile> = BTreeMap::new();
        for f in app.pool.iter() {
            let e = best.entry(&f.version).or_insert(f);
            if f.arch == ARCH && e.arch != ARCH {
                *e = f;
            }
        }
        best.into_values().rev().cloned().collect()
    }

    /// Download + verify the newest downloadable version (or `pick`, e.g. an older one) and its frameworks.
    /// Safe to run several at once.
    pub fn prepare(&self, app: &mut App, pick: Option<&PackageFile>, report: Report, cancel: &AtomicBool) -> Result<Prepared> {
        if pick.is_none() && app.latest.is_none() {
            self.check(app);
        }
        let cands = self.candidates(app, pick)?;
        // newest first; a version can be announced before its download is live - fall back to the next one
        let mut found = None;
        for c in &cands {
            match fe3::download_url(c) {
                Ok(url) => {
                    found = Some((c.clone(), url));
                    break;
                }
                Err(Error::NotPublished(e)) => log::info(&e),
                Err(e) => return Err(e),
            }
        }
        let Some((pkg, url)) = found else {
            if let Some(p) = pick {
                bail!("Microsoft no longer serves version {}", p.version_str());
            }
            let why = format!("newest version announced but not downloadable yet ({})", cands[0].version_str());
            app.latest = None;
            app.check_error = why.clone();
            if let Some(a) = guard(&self.apps).get_mut(&app.family) {
                a.latest = None;
                a.check_error = why.clone();
            }
            return Err(Error::NotYetOut(why));
        };
        log::info(&format!("update {} -> {} (app {})", app.family, pkg.identity, vstr(app.target(&pkg))));
        need_space(&DOWNLOAD_DIR, pkg.size + 100 * MB, "the download")?;
        // unpacked is bigger than the download; an update unpacks where the app already lives, a new app on the
        // chosen drive
        let root = app
            .installed
            .as_ref()
            .and_then(|i| win::anchor(&i.location))
            .map_or_else(volumes::install_drive, PathBuf::from);
        need_space(&root, 2 * pkg.size + 500 * MB, "installing it")?;
        let stale = storequeue::cancel(&app.family); // the Store's own copy of this job would fight ours
        if !stale.is_empty() {
            log::info(&format!("cancelled Store queue items: {}", stale.join(", ")));
        }
        let main = self.get(&pkg, app.publisher(), report, cancel, Some(url))?;
        report("verify", 0, 0, "Checking permissions");
        let old = app.installed.as_ref().map(|i| perms::of_installed(&i.location)).unwrap_or_default();
        let change = perms::diff(&old, &perms::of_package(&main));
        if !change.added.is_empty() {
            let names: Vec<&str> = change.added.iter().map(|p| p.name.as_str()).collect();
            let verb = if app.installed.is_some() { "adds" } else { "wants" };
            log::info(&format!("{} {verb} permissions: {}", app.family, names.join(", ")));
        }
        let deps = self.dependencies(&main, &app.files, report, cancel, false)?;
        let older = pick.is_some_and(|p| app.installed.is_some() && *app.target(p) < app.base(Some(p)));
        Ok(Prepared { pkg, main, deps, perms: change, older })
    }

    fn candidates(&self, app: &App, pick: Option<&PackageFile>) -> Result<Vec<PackageFile>> {
        if let Some(p) = pick {
            return Ok(vec![p.clone()]);
        }
        let Some(latest) = &app.latest else {
            return Err(Error::msg(if app.check_error.is_empty() { "nothing to install" } else { &app.check_error }));
        };
        let pool: &[PackageFile] = if app.pool.is_empty() { std::slice::from_ref(latest) } else { &app.pool };
        let mut newer: Vec<PackageFile> =
            pool.iter().filter(|f| app.installed.is_none() || *app.target(f) > app.base(Some(f))).cloned().collect();
        newer.sort_by(|a, b| (app.target(b), b.arch == ARCH).cmp(&(app.target(a), a.arch == ARCH)));
        let mut seen = std::collections::HashSet::new();
        newer.retain(|f| seen.insert(f.identity.clone()));
        if newer.is_empty() {
            return Err(Error::NotYetOut(format!("nothing newer than {} for this PC", app.current_str())));
        }
        Ok(newer)
    }

    fn waiting_text(&self) -> &'static str {
        if self.lock.busy() { "Waiting for Windows' installer" } else { "Installing" }
    }

    /// Install a prepared download. Windows' installer jams when jobs overlap, so this is one at a time.
    pub fn install(&self, app: &mut App, prep: &Prepared, close_app: bool, report: Report, cancel: &AtomicBool) -> Result<String> {
        let Prepared { pkg, main, deps, older, .. } = prep;
        let older = *older;
        if !close_app && app.installed.as_ref().is_some_and(|i| win::running(&i.location)) {
            bail!("{} is open - close it, or choose 'close and update'", app.title());
        }
        // not open, but a service of its own keeps running: nobody can close that by hand, so Windows may
        let close_app = close_app || app.installed.as_ref().is_some_and(|i| win::service_running_from(&i.location));
        report("install", 0, 0, self.waiting_text());
        {
            let _g = self.lock.take(cancel)?;
            if cancel.load(Ordering::SeqCst) {
                return Err(Error::Cancelled);
            }
            report("install", 0, 0, "Installing");
            let percent = |p: u32| report("install", p.into(), 100, "Installing");
            for d in deps {
                if let Err(e) = winapps::install(d, &[], InstallOptions::default(), &|_| {})
                    && !already_newer(&e)
                {
                    bail!("dependency {}: {e}", d.file_name().unwrap_or_default().to_string_lossy());
                }
            }
            // updates stay where the app already is
            let vol = if app.installed.is_none() { volumes::install_volume() } else { None };
            let o = InstallOptions { close_app, force: older, volume: vol.as_ref(), timeout: 900 };
            let mut r = winapps::install(main, &[], o, &percent);
            if let Err(e) = &r
                && vol.is_some()
                && ["0x80070005", "0x800703EE"].iter().any(|c| e.contains(c))
            {
                log::info(&format!("installing to the chosen drive was refused ({e}) - using Windows' default"));
                r = winapps::install(main, &[], InstallOptions { volume: None, ..o }, &percent);
            }
            if r.as_ref().is_err_and(|e| e.contains("0x80073D28")) && self.allow_admin {
                // the package installs a Windows service (Codex does) - Windows insists on admin rights for that
                report("install", 0, 0, "This app installs a Windows service - approve the admin prompt");
                log::info(&format!("{} needs admin (packaged service) - elevating", pkg.identity));
                let a = admin::install(main, close_app, app.publisher(), older);
                r = if a.ok { Ok(()) } else { Err(a.problem("admin install failed")) };
            }
            r.map_err(Error::Msg)?;
        }
        self.confirm(app, pkg, older)?;
        self.after_install(app, prep)
    }

    /// Windows saying "done" is not proof: look at what is installed now.
    fn confirm(&self, app: &mut App, pkg: &PackageFile, older: bool) -> Result<()> {
        let expected = app.target(pkg).clone();
        let known = !pkg.is_bundle() || pkg.app_version(ARCH).is_some();
        let all = self.refresh_installed()?;
        let name = app.package_name();
        let now = newest(&all, &name).cloned();
        let bundle = all.iter().find(|p| p.is_bundle && p.family == app.family).cloned();
        let got = if known { &now } else { &bundle }.as_ref().map_or_else(|| vec![0], |p| p.version.clone());
        if now.is_none() || (if older { got != expected } else { got < expected }) {
            bail!("Windows reported success but {name} is {}, not {}", vstr(&got), vstr(&expected));
        }
        app.installed = now;
        app.bundle = bundle;
        Ok(())
    }

    fn after_install(&self, app: &mut App, prep: &Prepared) -> Result<String> {
        let old = self.app(&app.family).filter(|a| a.installed.is_some()).map(|a| a.current_str()).unwrap_or_default();
        let now = app.installed.as_ref().map(Installed::version_str).unwrap_or_default();
        app.entries = app.installed.as_ref().map(|i| winapps::manifest_apps(&i.location)).unwrap_or_default();
        {
            let mut apps = guard(&self.apps);
            let a = apps.entry(app.family.clone()).or_insert_with(|| app.clone());
            (a.installed, a.bundle, a.entries) = (app.installed.clone(), app.bundle.clone(), app.entries.clone());
        }
        if self.keep_rollback.load(Ordering::Relaxed) {
            let keep = ROLLBACK_DIR.join(app.package_name());
            let _ = std::fs::remove_dir_all(&keep);
            std::fs::create_dir_all(&keep)?;
            std::fs::rename(&prep.main, keep.join(prep.main.file_name().unwrap_or_default()))?;
        } else {
            let _ = std::fs::remove_file(&prep.main);
        }
        for d in &prep.deps {
            let _ = std::fs::remove_file(d);
        }
        log::info(&format!("installed {} {now}", app.package_name()));
        let c = Change1 { t: win::now_f(), from: old, to: now.clone(), size: prep.pkg.size, file: prep.pkg.filename() };
        add_change(&app.family, c);
        Ok(now)
    }

    /// Download, verify and install the newest version (or a fresh install). Returns the installed version.
    pub fn update(&self, app: &mut App, close_app: bool, report: Report, cancel: &AtomicBool) -> Result<String> {
        let prep = self.prepare(app, None, report, cancel)?;
        let v = self.install(app, &prep, close_app, report, cancel)?;
        report("done", 1, 1, &format!("Installed {v}"));
        Ok(v)
    }

    /// An App for a catalogue product - the installed one if present, else a fresh-install candidate.
    pub fn app_for_product(&self, p: Product) -> App {
        if let Some(a) = p.pfn.as_deref().and_then(|f| self.app(f)) {
            return a;
        }
        let family = p.pfn.clone().unwrap_or_else(|| p.product_id.clone());
        App { family, product: Some(Arc::new(p)), ..Default::default() }
    }

    /// Run `f` while holding Windows' installer for ourselves (moves, removals - anything that deploys).
    pub fn exclusive<R>(&self, f: impl FnOnce() -> R) -> Result<R> {
        let _g = self.lock.take(&AtomicBool::new(false))?;
        Ok(f())
    }

    /// Forget an app that was removed.
    pub fn removed(&self, family: &str) {
        guard(&self.apps).remove(family);
        let _ = self.refresh_installed();
    }

    // ------------------------------------------------------------------------------------------------ frameworks

    /// Shared runtimes (VCLibs, UI.Xaml, .NET Native, Windows App Runtime...) with a newer build in the delivery
    /// service. Uses what the app checks already fetched - each app's listing includes its frameworks.
    pub fn framework_updates(&self) -> Vec<(Installed, PackageFile)> {
        let apps = self.apps();
        find_framework_updates(&self.all_installed(), apps.iter().flat_map(|a| a.files.iter()))
    }

    pub fn update_framework(&self, have: &Installed, pkg: &PackageFile, report: Report, cancel: &AtomicBool) -> Result<String> {
        let root = win::anchor(&have.location).map_or_else(volumes::install_drive, PathBuf::from);
        need_space(&root, 2 * pkg.size + 200 * MB, "installing it")?;
        let path = self.get(pkg, Some(&have.publisher), report, cancel, None)?;
        report("install", 0, 0, self.waiting_text());
        let r = {
            let _g = self.lock.take(cancel)?;
            winapps::install(&path, &[], InstallOptions::default(), &|p| report("install", p.into(), 100, "Installing"))
        };
        let _ = std::fs::remove_file(&path);
        if let Err(e) = r
            && !already_newer(&e)
        {
            return Err(Error::Msg(e));
        }
        self.refresh_installed()?;
        log::info(&format!("framework {} {} -> {}", have.name, have.version_str(), pkg.version_str()));
        Ok(pkg.version_str())
    }

    // -------------------------------------------------------------------------------------------- offline copies

    /// Save the app's newest package plus every framework it needs into `folder`, to install on a PC without internet.
    pub fn export_offline(&self, app: &mut App, folder: &Path, report: Report, cancel: &AtomicBool) -> Result<Vec<PathBuf>> {
        if app.latest.is_none() && app.pool.is_empty() {
            self.check(app);
        }
        let Some(pkg) = app.latest.clone().or_else(|| self.versions(app).into_iter().next()) else {
            bail!("{}", if app.check_error.is_empty() { "Microsoft has no package for this app" } else { &app.check_error });
        };
        std::fs::create_dir_all(folder)?;
        need_space(folder, pkg.size + 300 * MB, "the offline copy")?;
        let main = self.get(&pkg, app.publisher(), report, cancel, None)?;
        let mut all = vec![main.clone()];
        all.extend(self.dependencies(&main, &app.files, report, cancel, true)?);
        let mut out = vec![];
        for p in &all {
            let dest = folder.join(p.file_name().unwrap_or_default());
            std::fs::copy(p, &dest)?;
            out.push(dest);
        }
        let names: Vec<String> = out.iter().map(|p| p.file_name().unwrap_or_default().to_string_lossy().into_owned()).collect();
        let title = app.title();
        std::fs::write(
            folder.join(format!("{} - how to install.txt", file_name(&title))),
            format!(
                "{title} {}, saved by Storely.\n\nInstall the frameworks first, then the app: in Storely use Library > \
                 Install from folder, or double-click each package (needs App Installer).\n\n{}\n",
                pkg.version_str(),
                names.join("\n")
            ),
        )?;
        Ok(out)
    }

    /// Step 1 of installing an offline copy: copy every package somewhere private (a USB stick or a share can change
    /// between checking and installing), check each signature THERE, and work out what each would do - new app, update,
    /// same version, or a downgrade - and which permissions it adds. Installs nothing.
    pub fn review_folder(&self, folder: &Path) -> Result<Vec<OfflineItem>> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(folder)?
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                let ext = p.extension().unwrap_or_default().to_string_lossy().to_lowercase();
                p.is_file() && ["appx", "msix", "appxbundle", "msixbundle"].contains(&ext.as_str())
            })
            .collect();
        files.sort();
        if files.is_empty() {
            bail!("no app packages in that folder");
        }
        let all = self.refresh_installed()?;
        let size: u64 = files.iter().filter_map(|p| p.metadata().ok()).map(|m| m.len()).sum();
        need_space(&DATA_DIR, size + 100 * MB, "checking the offline copy")?;
        let stage = DATA_DIR.join("offline").join(win::hex(&win::random::<8>()));
        std::fs::create_dir_all(&stage)?;
        let mut items: Vec<OfflineItem> = files.iter().map(|f| review(f, &stage, &all)).collect::<Result<_>>().inspect_err(|_| {
            let _ = std::fs::remove_dir_all(&stage);
        })?;
        items.sort_by_key(|i| (!i.info.framework, i.info.name.to_lowercase()));
        Ok(items)
    }

    /// Step 2: install what the user approved. Frameworks first; same-version copies skipped; a downgrade only if the
    /// user ticked it (then, and only then, Windows is allowed to go backwards).
    pub fn install_reviewed(&self, items: &[OfflineItem], allow_downgrade: bool, report: Report) -> Result<Vec<String>> {
        let go = || -> Result<Vec<String>> {
            let _g = self.lock.take(&AtomicBool::new(false))?;
            let mut done = vec![];
            for i in items.iter().filter(|i| !i.same && (allow_downgrade || !i.downgrade)) {
                report("install", 0, 0, &format!("Installing {}", i.label()));
                let o = InstallOptions { force: i.downgrade, ..Default::default() };
                if let Err(e) = winapps::install(&i.path, &[], o, &|_| {})
                    && !already_newer(&e)
                {
                    bail!("{}: {}", i.label(), winapps::explain(&e));
                }
                done.push(format!("{} {}", i.label(), vstr(&i.info.version)));
            }
            Ok(done)
        };
        let r = go();
        discard_review(items);
        self.refresh_installed()?;
        r
    }

    // ------------------------------------------------------------------------------------------------- roll back

    pub fn rollback_file(&self, app: &App) -> Option<PathBuf> {
        let mut f: Vec<PathBuf> =
            std::fs::read_dir(ROLLBACK_DIR.join(app.package_name())).ok()?.flatten().map(|e| e.path()).filter(|p| p.is_file()).collect();
        f.sort();
        f.pop()
    }

    pub fn rollback(&self, app: &App) -> Result<String> {
        let Some(f) = self.rollback_file(app) else { bail!("no saved previous version") };
        let (ok, why) = winapps::verify_signature(&f, app.publisher());
        if !ok {
            bail!("the saved previous version failed the signature check ({why})");
        }
        let o = InstallOptions { close_app: true, force: true, ..Default::default() }; // goes backwards on purpose
        self.exclusive(|| winapps::install(&f, &[], o, &|_| {}))?.map_err(Error::Msg)?;
        let now = newest(&self.refresh_installed()?, &app.package_name()).cloned();
        let v = now.as_ref().map_or("?".into(), Installed::version_str);
        if let Some(a) = guard(&self.apps).get_mut(&app.family) {
            a.installed = now;
        }
        log::info(&format!("rolled back {} to {v}", app.package_name()));
        Ok(v)
    }
}

/// Remove the private copies made by `review_folder` (also when the user says no).
pub fn discard_review(items: &[OfflineItem]) {
    if let Some(d) = items.first().and_then(|i| i.path.parent()).filter(|d| d.starts_with(DATA_DIR.join("offline"))) {
        let _ = std::fs::remove_dir_all(d);
    }
}

fn review(src: &Path, stage: &Path, all: &[Installed]) -> Result<OfflineItem> {
    let file = src.file_name().unwrap_or_default();
    let (path, name) = (stage.join(file), file.to_string_lossy());
    std::fs::copy(src, &path)?;
    let Some(info) = winapps::package_info(&path) else { bail!("{name} isn't a readable app package") };
    let have = newest(all, &info.name);
    let (ok, why) = winapps::verify_signature(&path, have.map(|h| h.publisher.as_str()));
    if !ok {
        bail!("{name}: signature check failed ({why})");
    }
    let old = have.map(|h| perms::of_installed(&h.location)).unwrap_or_default();
    Ok(OfflineItem {
        installed: have.map(Installed::version_str).unwrap_or_default(),
        downgrade: have.is_some_and(|h| info.version < h.version),
        same: have.is_some_and(|h| info.version == h.version),
        perms: perms::diff(&old, &perms::of_package(&path)),
        path,
        info,
    })
}

/// A safe file name made from an app's title.
pub fn file_name(title: &str) -> String {
    let s: String = title.chars().map(|c| if c.is_control() || r#"<>:"/\|?*"#.contains(c) { '_' } else { c }).collect();
    let s = s.trim_matches([' ', '.']);
    if s.is_empty() { "app".into() } else { s.into() }
}

fn find_framework_updates<'a>(installed: &[Installed], offered: impl Iterator<Item = &'a PackageFile>) -> Vec<(Installed, PackageFile)> {
    let mut have: BTreeMap<(String, &str), &Installed> = BTreeMap::new();
    for p in installed.iter().filter(|p| p.is_framework && p.is_store) {
        let e = have.entry((p.name.to_lowercase(), &p.arch)).or_insert(p);
        if p.version > e.version {
            *e = p;
        }
    }
    let mut best: BTreeMap<(String, &str), &PackageFile> = BTreeMap::new();
    for f in offered {
        let k = (f.name.to_lowercase(), f.arch.as_str());
        if have.get(&k).is_some_and(|h| f.version > h.version && f.version.first() == h.version.first()) {
            let e = best.entry(k).or_insert(f);
            if f.version > e.version {
                *e = f;
            }
        }
    }
    best.into_iter().map(|(k, f)| (have[&k].clone(), f.clone())).collect()
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::fe3::vtuple;

    pub fn inst(name: &str, version: &str) -> Installed {
        Installed {
            name: name.into(),
            family: format!("{name}_8wekyb3d8bbwe"),
            version: vtuple(version),
            arch: ARCH.into(),
            is_store: true,
            removable: true,
            status: "Ok".into(),
            ..Default::default()
        }
    }

    pub fn file(name: &str, version: &str, ext: &str, inner: &str) -> PackageFile {
        PackageFile {
            identity: format!("{name}_{version}_{ext}"),
            name: name.into(),
            version: vtuple(version),
            arch: if ext.ends_with("bundle") { "neutral".into() } else { ARCH.into() },
            ext: ext.into(),
            size: 1000,
            bundled: if inner.is_empty() { vec![] } else { vec![(ARCH.into(), vtuple(inner))] },
            ..Default::default()
        }
    }

    fn app(version: &str, bundle: Option<&str>, files: Vec<PackageFile>) -> App {
        let mut a = App {
            family: "A.App_8wekyb3d8bbwe".into(),
            installed: Some(inst("A.App", version)),
            bundle: bundle.map(|v| Installed { is_bundle: true, ..inst("A.App", v) }),
            ..Default::default()
        };
        a.choose(files);
        a
    }

    #[test]
    fn bundle_numbers_are_not_app_versions() {
        // Microsoft News: bundle 4.7 holds app 4.56 - comparing bundle numbers would offer a downgrade
        let a = app("4.56.1.0", Some("4.6.0.0"), vec![file("A.App", "4.7.0.0", "msixbundle", "4.55.0.0")]);
        assert!(!a.update_available());
        let a = app("4.56.1.0", Some("4.6.0.0"), vec![file("A.App", "4.5.0.0", "msixbundle", "4.57.0.0")]);
        assert!(a.update_available() && a.latest_str() == "4.57.0.0" && a.current_str() == "4.56.1.0");
    }

    #[test]
    fn unknown_bundle_contents_compare_bundle_to_bundle() {
        let a = app("1.0.0.0", Some("5.0.0.0"), vec![file("A.App", "5.0.0.0", "msixbundle", "")]);
        assert!(!a.update_available() && a.current_str() == "5.0.0.0");
        assert!(app("1.0.0.0", Some("5.0.0.0"), vec![file("A.App", "5.1.0.0", "msixbundle", "")]).update_available());
    }

    #[test]
    fn plain_packages_win_when_the_app_is_not_a_bundle() {
        let f = vec![file("A.App", "9.0.0.0", "msixbundle", ""), file("A.App", "1.1.0.0", "msix", "")];
        assert_eq!(app("1.0.0.0", None, f).latest_str(), "1.1.0.0");
    }

    #[test]
    fn nothing_for_this_pc_says_so_but_another_line_is_silent() {
        let a = app("1.0.0.0", None, vec![file("Other", "2.0.0.0", "msix", "")]);
        assert!(a.check_error.contains("no build for this edition") && a.latest.is_none());
        let a = app("11.0.0.0", None, vec![file("A.App", "2019.1.0.0", "msix", "")]);
        assert!(a.check_error.is_empty() && a.latest.is_none());
    }

    #[test]
    fn holds() {
        let mut a = app("1.0.0.0", None, vec![file("A.App", "1.1.0.0", "msix", "")]);
        a.held = "1.1.0.0".into();
        assert!(!a.update_available() && a.newer());
        a.held = "1.0.9.0".into();
        assert!(a.update_available(), "a newer version than the skipped one shows again");
        a.held = "all".into();
        assert!(!a.update_available());
    }

    fn engine() -> Engine {
        Engine::new(&crate::settings::Settings { market: "US".into(), ..Default::default() })
    }

    #[test]
    fn candidates_are_newest_first_and_never_older() {
        let v = ["1.0.0.0", "1.2.0.0", "0.9.0.0", "1.1.0.0", "1.2.0.0"];
        let a = app("1.0.0.0", None, v.iter().map(|v| file("A.App", v, "msix", "")).collect());
        let e = engine();
        let c: Vec<String> = e.candidates(&a, None).unwrap().iter().map(PackageFile::version_str).collect();
        assert_eq!(c, ["1.2.0.0", "1.1.0.0"]);
        let same = app("1.2.0.0", None, vec![file("A.App", "1.2.0.0", "msix", "")]);
        assert!(matches!(e.candidates(&same, None), Err(Error::NotYetOut(_))));
        let old = file("A.App", "0.9.0.0", "msix", "");
        assert_eq!(e.candidates(&a, Some(&old)).unwrap(), [old]);
    }

    #[test]
    fn framework_updates_stay_on_their_major_version() {
        let fw = |n: &str, v: &str| Installed { is_framework: true, ..inst(n, v) };
        let have = [fw("VCLibs", "14.0.1.0"), fw("VCLibs", "14.0.2.0"), fw("Runtime", "3.0.0.0")];
        let offered = [
            file("vclibs", "14.0.2.0", "appx", ""), file("vclibs", "14.0.5.0", "appx", ""), file("vclibs", "14.0.4.0", "appx", ""),
            file("Runtime", "4.0.0.0", "appx", ""), file("NotHere", "9.0.0.0", "appx", ""),
        ];
        let u = find_framework_updates(&have, offered.iter());
        assert_eq!(u.len(), 1);
        assert_eq!((u[0].0.version_str().as_str(), u[0].1.version_str().as_str()), ("14.0.2.0", "14.0.5.0"));
    }

    #[test]
    fn unsigned_offline_copies_are_refused_and_cleaned_up() {
        use crate::winapps::tests::{manifest, msix};
        let d = tempfile::tempdir().unwrap();
        let e = engine();
        assert!(e.review_folder(d.path()).unwrap_err().to_string().contains("no app packages"));
        std::fs::write(d.path().join("a.msix"), msix(&manifest("A.App", "1.0", "", ""))).unwrap();
        assert!(e.review_folder(d.path()).unwrap_err().to_string().contains("signature check failed"));
        let left = std::fs::read_dir(DATA_DIR.join("offline")).map(|r| r.count()).unwrap_or(0);
        assert_eq!(left, 0);
    }

    #[test]
    fn parallel_keeps_order_and_reports() {
        let n = AtomicUsize::new(0);
        let r = parallel(4, &(0..50).collect::<Vec<u32>>(), |x| x * 2, |_, t| {
            assert_eq!(t, 50);
            n.fetch_add(1, Ordering::Relaxed);
        });
        assert!(r == (0..50).map(|x| x * 2).collect::<Vec<_>>() && n.into_inner() == 50);
        assert!(parallel(4, &[] as &[u32], |x| *x, |_, _| {}).is_empty());
    }

    #[test]
    fn changelog_keeps_the_last_fifty() {
        for i in 0..55 {
            add_change("Test.Changelog_x", Change1 { to: i.to_string(), ..Default::default() });
        }
        let c = changelog("Test.Changelog_x");
        assert!(c.len() == 50 && c[0].to == "5" && c[49].to == "54" && changelog("none").is_empty());
    }

    #[test]
    fn titles_make_safe_file_names() {
        assert_eq!(file_name("A: B/C?"), "A_ B_C_");
        assert_eq!(file_name(" .. "), "app");
    }
}
