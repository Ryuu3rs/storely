//! Downloads & installs queue: pause / resume / cancel / reorder, survives restarts.
//!
//! Downloads run in parallel (default 2), installs go one at a time (PC-wide lock). Pausing stops the download and
//! keeps the partial file, so resuming carries on where it left off.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::browse::Browse;
use crate::engine::{App, Engine, Prepared};
use crate::error::{Error, Result, bail};
use crate::fe3::PackageFile;
use crate::paths::{DATA_DIR, read_json, write_atomic};
use crate::perms::Risk;
use crate::settings::Settings;
use crate::win::{hex, now_f, random};
use crate::winapps::Installed;
use crate::winget::{self, Upgrade};
use crate::{records, wpm};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    #[default]
    Queued,
    Downloading,
    Paused,
    Waiting,
    Approve,
    Installing,
    Done,
    Failed,
    Cancelled,
    Skipped,
}
use State::*;

impl State {
    pub fn finished(self) -> bool {
        matches!(self, Done | Failed | Cancelled | Skipped)
    }

    pub fn active(self) -> bool {
        matches!(self, Downloading | Installing | Waiting)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// MSIX through Microsoft's delivery service
    #[default]
    Store,
    /// a Store app with its own desktop installer
    Desktop,
    /// other programs, through winget
    Winget,
    /// shared runtime
    Framework,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Item {
    pub kind: Kind,
    /// package family (store), name|arch (framework), product id (desktop), winget id
    pub key: String,
    pub title: String,
    pub product_id: String,
    pub icon_url: Option<String>,
    pub close_app: bool,
    /// store: install this exact (e.g. older) version instead of the newest
    pub version: String,
    pub state: State,
    pub done: f64,
    pub total: f64,
    pub speed: f64,
    pub msg: String,
    pub error: String,
    pub result: String,
    pub added: f64,
    pub finished: f64,
    pub id: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// item id ("" = order/structure)
    Changed(String),
    Finished(Item),
    /// downloaded, but adds permissions the user should OK
    Approval(Item),
}

struct Ctl {
    cancel: Arc<AtomicBool>,
    pausing: bool,
}

#[derive(Default)]
struct Inner {
    items: Vec<Item>,
    ctl: HashMap<String, Ctl>,
    /// waiting for the user's OK
    approvals: HashMap<String, (App, Prepared)>,
    paused_all: bool,
    /// Nothing starts until the app list is read - a resumed item would otherwise run as a fresh install with no
    /// version-line or permission checks. Runtimes also need the update check.
    ready: bool,
    runtimes_ready: bool,
    stop: bool,
}

pub struct Queue {
    engine: Arc<Engine>,
    settings: Arc<Mutex<Settings>>,
    inner: Mutex<Inner>,
    wake: Condvar,
    tell: Box<dyn Fn(Event) + Send + Sync>,
    file: PathBuf,
}

#[cfg(not(test))]
fn file() -> PathBuf {
    DATA_DIR.join("queue.json")
}

/// Tests run side by side: each gets its own.
#[cfg(test)]
fn file() -> PathBuf {
    DATA_DIR.join(format!("queue-{}.json", crate::win::uuid4()))
}

impl Queue {
    pub fn new(engine: Arc<Engine>, settings: Arc<Mutex<Settings>>, tell: impl Fn(Event) + Send + Sync + 'static) -> Arc<Self> {
        let q = Self::at(file(), engine, settings, tell);
        let w = Arc::downgrade(&q);
        let _ = std::thread::Builder::new().name("queue".into()).spawn(move || {
            while let Some(q) = w.upgrade() {
                if !q.schedule() {
                    return;
                }
            }
        });
        q
    }

    fn at(file: PathBuf, engine: Arc<Engine>, settings: Arc<Mutex<Settings>>, tell: impl Fn(Event) + Send + Sync + 'static) -> Arc<Self> {
        let items = load(&file);
        Arc::new(Queue {
            engine,
            settings,
            inner: Mutex::new(Inner { items, ..Default::default() }),
            wake: Condvar::new(),
            tell: Box::new(tell),
            file,
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn setting<T>(&self, f: impl Fn(&Settings) -> T) -> T {
        f(&self.settings.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Save, wake the scheduler and tell the window.
    fn changed(&self, g: MutexGuard<Inner>, id: &str) {
        save(&self.file, &g.items);
        drop(g);
        self.wake.notify_all();
        (self.tell)(Event::Changed(id.into()));
    }

    // ---------------------------------------------------------------------------------------------------- looking

    pub fn items(&self) -> Vec<Item> {
        self.lock().items.clone()
    }

    pub fn find(&self, key: &str) -> Option<Item> {
        self.lock().items.iter().find(|i| i.key == key && !i.state.finished()).cloned()
    }

    pub fn pending(&self) -> usize {
        self.lock().items.iter().filter(|i| !i.state.finished()).count()
    }

    pub fn active(&self) -> usize {
        self.lock().items.iter().filter(|i| i.state.active()).count()
    }

    pub fn paused_all(&self) -> bool {
        self.lock().paused_all
    }

    // ----------------------------------------------------------------------------------------------------- adding

    fn add(&self, mut it: Item) -> String {
        let mut g = self.lock();
        if let Some(cur) = g.items.iter().find(|i| i.key == it.key && !i.state.finished()) {
            return cur.id.clone();
        }
        it.id = hex(&random::<5>());
        it.added = now_f();
        if it.msg.is_empty() {
            it.msg = "Queued".into();
        }
        let id = it.id.clone();
        g.items.push(it);
        self.changed(g, &id);
        id
    }

    pub fn add_store(&self, app: &App, close_app: bool, version: &str) -> String {
        self.add(Item {
            key: app.family.clone(),
            title: app.title(),
            product_id: app.product.as_ref().map(|p| p.product_id.clone()).unwrap_or_default(),
            icon_url: app.product.as_ref().and_then(|p| p.icon_url.clone()),
            close_app,
            version: version.into(),
            ..Default::default()
        })
    }

    /// Change what a not-yet-started store item installs (the user then picked an older version).
    pub fn set_version(&self, id: &str, version: &str) {
        self.edit(id, |i| {
            if matches!(i.state, Queued | Paused) {
                i.version = version.into();
                i.close_app = true;
                i.msg = format!("Queued (version {version})");
            }
        });
    }

    pub fn add_winget(&self, u: &Upgrade) -> String {
        let msg = format!("Queued ({} -> {})", u.version, u.available);
        self.add(Item { kind: Kind::Winget, key: u.id.clone(), title: u.name.clone(), msg, ..Default::default() })
    }

    pub fn add_framework(&self, have: &Installed, pkg: &PackageFile) -> String {
        self.add(Item {
            kind: Kind::Framework,
            key: format!("{}|{}", have.name, have.arch),
            title: format!("{} ({})", have.name, have.arch),
            version: pkg.version_str(),
            ..Default::default()
        })
    }

    pub fn add_desktop(&self, product_id: &str, title: &str, icon_url: Option<String>) -> String {
        self.add(Item {
            kind: Kind::Desktop,
            key: product_id.into(),
            title: title.into(),
            product_id: product_id.into(),
            icon_url,
            ..Default::default()
        })
    }

    // --------------------------------------------------------------------------------------------------- controls

    fn edit(&self, id: &str, f: impl FnOnce(&mut Item)) {
        let mut g = self.lock();
        if let Some(i) = g.items.iter_mut().find(|i| i.id == id) {
            f(i);
            self.changed(g, id);
        }
    }

    /// The app list has been read: start working.
    pub fn set_ready(&self, runtimes_too: bool) {
        let mut g = self.lock();
        g.ready = true;
        g.runtimes_ready |= runtimes_too;
        drop(g);
        self.wake.notify_all();
    }

    pub fn pause(&self, id: &str) {
        let mut g = self.lock();
        pause(&mut g, id);
        self.changed(g, id);
    }

    pub fn resume(&self, id: &str) {
        self.edit(id, |i| {
            if matches!(i.state, Paused | Failed | Cancelled) {
                (i.state, i.msg, i.error) = (Queued, "Queued".into(), String::new());
            }
        });
    }

    pub fn cancel(&self, id: &str) {
        let mut g = self.lock();
        if let Some(c) = g.ctl.get_mut(id) {
            c.pausing = false;
            c.cancel.store(true, Ordering::SeqCst);
            return;
        }
        let asked = g.approvals.remove(id).is_some();
        if let Some(i) = g.items.iter_mut().find(|i| i.id == id && matches!(i.state, Queued | Paused | Approve)) {
            i.state = Cancelled;
            i.msg = if asked { "Declined - not installed" } else { "Cancelled" }.into();
            i.finished = now_f();
            self.changed(g, id);
        }
    }

    /// Move up (-1) or down (+1) among the unfinished ones.
    pub fn shift(&self, id: &str, by: isize) {
        let mut g = self.lock();
        let live: Vec<usize> = (0..g.items.len()).filter(|i| !g.items[*i].state.finished()).collect();
        let Some(k) = live.iter().position(|i| g.items[*i].id == id) else { return };
        let Some(other) = k.checked_add_signed(by).and_then(|n| live.get(n)) else { return };
        g.items.swap(live[k], *other);
        self.changed(g, "");
    }

    pub fn to_top(&self, id: &str) {
        let mut g = self.lock();
        if let Some(k) = g.items.iter().position(|i| i.id == id) {
            let i = g.items.remove(k);
            g.items.insert(0, i);
            self.changed(g, "");
        }
    }

    pub fn pause_all(&self) {
        let mut g = self.lock();
        g.paused_all = true;
        let ids: Vec<String> = g.items.iter().map(|i| i.id.clone()).collect();
        ids.iter().for_each(|i| pause(&mut g, i));
        self.changed(g, "");
    }

    pub fn resume_all(&self) {
        let mut g = self.lock();
        g.paused_all = false;
        for i in g.items.iter_mut().filter(|i| i.state == Paused) {
            (i.state, i.msg, i.error) = (Queued, "Queued".into(), String::new());
        }
        self.changed(g, "");
    }

    pub fn clear_finished(&self) {
        let mut g = self.lock();
        g.items.retain(|i| !i.state.finished());
        self.changed(g, "");
    }

    /// The user OK'd the new permissions: install what's already downloaded and checked.
    pub fn approve(self: &Arc<Self>, id: &str) {
        let mut g = self.lock();
        let Some((app, prep)) = g.approvals.remove(id) else { return };
        let Some(i) = g.items.iter_mut().find(|i| i.id == id && i.state == Approve) else { return };
        (i.state, i.msg) = (Waiting, "Approved - waiting for Windows' installer".into());
        let it = i.clone();
        let cancel = track(&mut g, id);
        self.changed(g, id);
        self.work(it.id.clone(), move |q| q.install(&it, app, prep, &cancel));
    }

    pub fn shutdown(&self) {
        let mut g = self.lock();
        g.stop = true;
        for c in g.ctl.values_mut() {
            c.pausing = true;
            c.cancel.store(true, Ordering::SeqCst);
        }
        save(&self.file, &g.items);
        drop(g);
        self.wake.notify_all();
    }

    // -------------------------------------------------------------------------------------------------- scheduler

    /// Start what can start, then sleep until something changes. False = shut down.
    fn schedule(self: &Arc<Self>) -> bool {
        let mut g = self.lock();
        if g.stop {
            return false;
        }
        let waiting = g.ready && !g.paused_all && g.items.iter().any(|i| i.state == Queued);
        let mut nap = Duration::from_secs(3600);
        if waiting {
            drop(g);
            let why = self.setting(Settings::clone).wait_reason(); // asks Windows: not while holding the lock
            g = self.lock();
            if why.is_empty() {
                let limit = self.setting(|s| s.parallel_downloads).max(1) as usize;
                for it in startable(&g, limit) {
                    self.start(&mut g, it);
                }
            } else {
                nap = Duration::from_secs(15);
                let msg = format!("Waiting - {why}");
                let ids: Vec<String> = g
                    .items
                    .iter_mut()
                    .filter(|i| i.state == Queued && i.msg != msg)
                    .map(|i| {
                        i.msg = msg.clone();
                        i.id.clone()
                    })
                    .collect();
                if !ids.is_empty() {
                    drop(g);
                    ids.into_iter().for_each(|i| (self.tell)(Event::Changed(i)));
                    g = self.lock();
                }
            }
        }
        if !g.stop {
            // anything that arrived while the lock was free is picked up within a second
            let nap = if waiting { nap.min(Duration::from_secs(if nap.as_secs() > 60 { 1 } else { 15 })) } else { nap };
            let _ = self.wake.wait_timeout(g, nap);
        }
        true
    }

    fn start(self: &Arc<Self>, g: &mut Inner, id: String) {
        let Some(i) = g.items.iter_mut().find(|i| i.id == id) else { return };
        (i.state, i.msg, i.error) = (Downloading, "Starting".into(), String::new());
        let it = i.clone();
        let cancel = track(g, &id);
        save(&self.file, &g.items);
        self.work(id, move |q| {
            (q.tell)(Event::Changed(it.id.clone()));
            q.run(&it, &cancel)
        });
    }

    /// Run a job on its own thread; None = it's now waiting for the user.
    fn work(self: &Arc<Self>, id: String, f: impl FnOnce(&Self) -> Result<Option<(State, String)>> + Send + 'static) {
        let q = self.clone();
        let r = std::thread::Builder::new().name(format!("job {id}")).spawn(move || {
            // a bug in one job must not leave it "installing" for ever
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&q)))
                .unwrap_or_else(|_| Err(Error::msg("something went wrong - details are in Storely's log")));
            q.end(&id, r);
        });
        if let Err(e) = r {
            crate::log::error(&format!("couldn't start a job: {e}"));
        }
    }

    fn end(&self, id: &str, r: Result<Option<(State, String)>>) {
        let mut g = self.lock();
        let pausing = g.ctl.remove(id).is_some_and(|c| c.pausing);
        let Some(i) = g.items.iter_mut().find(|i| i.id == id) else { return };
        let mut over = true;
        match r {
            Ok(None) => {
                let i = i.clone();
                self.changed(g, id);
                return (self.tell)(Event::Approval(i));
            }
            Ok(Some((state, msg))) => {
                i.state = state;
                i.msg = if state == Skipped { "Not out yet".into() } else { first_line(&msg) };
                i.result = msg;
            }
            Err(Error::Cancelled) if pausing => {
                (i.state, i.msg, over) = (Paused, "Paused - resumes where it left off".into(), false)
            }
            Err(Error::Cancelled) => (i.state, i.msg) = (Cancelled, "Cancelled".into()),
            Err(e) => {
                let e = e.to_string();
                (i.state, i.msg, i.error, i.result) = (Failed, first_line(&e), e.clone(), e);
            }
        }
        if over {
            i.finished = now_f();
        }
        let i = i.clone();
        self.changed(g, id);
        if matches!(i.state, Done | Failed | Skipped) {
            let action = if i.kind == Kind::Framework { "Runtime" } else { "Install/update" };
            records::add(&i.title, action, i.state != Failed, &i.result);
            (self.tell)(Event::Finished(i));
        }
    }

    // ------------------------------------------------------------------------------------------------------- jobs

    fn reporter<'a>(&'a self, id: &'a str) -> impl Fn(&str, u64, u64, &str) + Sync + 'a {
        let last = Mutex::new((Instant::now() - Duration::from_secs(1), String::new()));
        move |stage, done, total, msg| {
            {
                let mut g = self.lock();
                let Some(i) = g.items.iter_mut().find(|i| i.id == id) else { return };
                if stage == "install" {
                    i.state = if msg.starts_with("Waiting") { Waiting } else { Installing };
                }
                (i.done, i.total, i.msg) = (done as f64, total as f64, msg.into());
            }
            let mut l = last.lock().unwrap_or_else(|e| e.into_inner());
            if l.0.elapsed().as_millis() > 250 || l.1 != stage {
                *l = (Instant::now(), stage.into());
                (self.tell)(Event::Changed(id.into()));
            }
        }
    }

    fn run(&self, it: &Item, cancel: &AtomicBool) -> Result<Option<(State, String)>> {
        let report = self.reporter(&it.id);
        let ok = |m: String| Ok(Some((Done, m)));
        match it.kind {
            Kind::Winget => {
                let v = winget::upgrade(&it.key, &report, cancel)?;
                let mut c = v.chars();
                ok(c.next().map_or("Updated".into(), |f| f.to_uppercase().collect::<String>() + c.as_str()))
            }
            Kind::Framework => {
                let hit = self.engine.framework_updates().into_iter().find(|(h, _)| format!("{}|{}", h.name, h.arch) == it.key);
                match hit {
                    None => ok("already up to date".into()),
                    Some((h, p)) => ok(format!("Installed {}", self.engine.update_framework(&h, &p, &report, cancel)?)),
                }
            }
            Kind::Desktop => {
                let mut d = wpm::resolve(&Browse::new(&self.engine.catalog.market), &it.product_id)?;
                ok(format!("Installed {}", wpm::install(&mut d, &report, cancel)?))
            }
            Kind::Store => {
                let mut app = match self.engine.app(&it.key) {
                    Some(a) => a,
                    None if !it.product_id.is_empty() => {
                        self.engine.app_for_product(self.engine.catalog.product(&it.product_id, false)?)
                    }
                    None => bail!("app not found"),
                };
                let mut pick = None;
                if !it.version.is_empty() {
                    pick = self.engine.versions(&mut app).into_iter().find(|f| f.version_str() == it.version);
                    if pick.is_none() {
                        bail!("Microsoft no longer serves version {}", it.version);
                    }
                }
                let prep = match self.engine.prepare(&mut app, pick.as_ref(), &report, cancel) {
                    Err(Error::NotYetOut(e)) => return Ok(Some((Skipped, format!("nothing to install yet - {e}")))),
                    r => r?,
                };
                if app.installed.is_some() && prep.perms.risky() && self.setting(|s| s.ask_new_permissions) {
                    self.ask(&it.id, app, prep);
                    return Ok(None);
                }
                self.install(it, app, prep, cancel)
            }
        }
    }

    /// Downloaded and verified; the user decides.
    fn ask(&self, id: &str, app: App, prep: Prepared) {
        let mut g = self.lock();
        if let Some(i) = g.items.iter_mut().find(|i| i.id == id) {
            i.state = Approve;
            i.msg = format!("New permissions: {}", prep.perms.summary().trim_start_matches("Adds: "));
            let risk = |r| match r {
                Risk::High => "high",
                Risk::Medium => "medium",
                Risk::Low => "low",
            };
            i.error = prep.perms.added.iter().map(|p| format!("{} ({})", p.label, risk(p.risk))).collect::<Vec<_>>().join("\n");
        }
        g.approvals.insert(id.into(), (app, prep));
    }

    fn install(&self, it: &Item, mut app: App, prep: Prepared, cancel: &AtomicBool) -> Result<Option<(State, String)>> {
        let report = self.reporter(&it.id);
        report("install", 0, 0, "Waiting for Windows' installer");
        let v = self.engine.install(&mut app, &prep, it.close_app, &report, cancel)?;
        Ok(Some((Done, format!("Installed {v}"))))
    }
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("Failed").chars().take(200).collect()
}

fn track(g: &mut Inner, id: &str) -> Arc<AtomicBool> {
    let cancel = Arc::new(AtomicBool::new(false));
    g.ctl.insert(id.into(), Ctl { cancel: cancel.clone(), pausing: false });
    cancel
}

fn pause(g: &mut Inner, id: &str) {
    match g.items.iter_mut().find(|i| i.id == id) {
        Some(i) if i.state == Queued => (i.state, i.msg) = (Paused, "Paused".into()),
        Some(i) if i.state == Downloading => {
            if let Some(c) = g.ctl.get_mut(id) {
                c.pausing = true;
                c.cancel.store(true, Ordering::SeqCst);
            }
        }
        _ => {}
    }
}

fn startable(g: &Inner, limit: usize) -> Vec<String> {
    let busy = g.items.iter().filter(|i| i.state == Downloading).count();
    g.items
        .iter()
        .filter(|i| i.state == Queued && !g.ctl.contains_key(&i.id) && (i.kind != Kind::Framework || g.runtimes_ready))
        .take(limit.saturating_sub(busy))
        .map(|i| i.id.clone())
        .collect()
}

fn load(file: &Path) -> Vec<Item> {
    let raw: Vec<serde_json::Value> = read_json(file).unwrap_or_default();
    let mut items: Vec<Item> = raw.into_iter().filter_map(|v| serde_json::from_value(v).ok()).collect();
    for i in items.iter_mut().filter(|i| i.state.active() || i.state == Approve) {
        (i.state, i.msg) = (Queued, "Queued (resumed after restart)".into());
    }
    items.retain(|i| !i.id.is_empty() && !i.key.is_empty());
    items
}

/// Everything unfinished plus the last 40 finished ones.
fn save(file: &Path, items: &[Item]) {
    let mut keep: Vec<&Item> = items.iter().filter(|i| !i.state.finished()).collect();
    let mut old: Vec<&Item> = items.iter().filter(|i| i.state.finished()).collect();
    old.sort_by(|a, b| b.finished.total_cmp(&a.finished));
    keep.extend(old.into_iter().take(40));
    if let Ok(b) = serde_json::to_vec(&keep) {
        let _ = write_atomic(file, &b);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue() -> (tempfile::TempDir, Arc<Queue>, Arc<Mutex<Vec<Event>>>) {
        let d = tempfile::tempdir().unwrap();
        let s = Settings { market: "US".into(), ..Default::default() };
        let seen = Arc::new(Mutex::new(vec![]));
        let s2 = seen.clone();
        let q = Queue::at(d.path().join("q.json"), Arc::new(Engine::new(&s)), Arc::new(Mutex::new(s)), move |e| {
            s2.lock().unwrap().push(e)
        });
        (d, q, seen)
    }

    fn add(q: &Queue, key: &str) -> String {
        q.add(Item { key: key.into(), title: key.into(), ..Default::default() })
    }

    fn state(q: &Queue, id: &str) -> State {
        q.items().iter().find(|i| i.id == id).unwrap().state
    }

    #[test]
    fn same_app_is_queued_once() {
        let (_d, q, _) = queue();
        let a = add(&q, "A");
        assert_eq!(add(&q, "A"), a);
        q.cancel(&a);
        assert_ne!(add(&q, "A"), a, "a finished one doesn't count");
    }

    #[test]
    fn nothing_starts_before_the_app_list_is_ready() {
        let (_d, q, _) = queue();
        add(&q, "A");
        assert!(!q.lock().ready);
        q.set_ready(false);
        let fw = q.add(Item { kind: Kind::Framework, key: "F|x64".into(), ..Default::default() });
        assert_eq!(startable(&q.lock(), 5).len(), 1);
        q.set_ready(true);
        assert!(startable(&q.lock(), 5).contains(&fw) && startable(&q.lock(), 1).len() == 1);
    }

    #[test]
    fn pause_resume_cancel_and_order() {
        let (_d, q, _) = queue();
        let (a, b, c) = (add(&q, "A"), add(&q, "B"), add(&q, "C"));
        q.pause(&a);
        assert_eq!(state(&q, &a), Paused);
        q.resume(&a);
        assert_eq!(state(&q, &a), Queued);
        q.cancel(&b);
        q.shift(&c, -1);
        let order = |q: &Queue| q.items().iter().map(|i| i.key.clone()).collect::<String>();
        assert_eq!(order(&q), "CBA", "skips over the finished one");
        q.shift(&c, -1);
        assert_eq!(order(&q), "CBA", "already first");
        q.to_top(&a);
        assert_eq!(order(&q), "ACB");
        q.pause_all();
        assert!(q.paused_all() && state(&q, &a) == Paused && state(&q, &c) == Paused);
        q.resume_all();
        q.clear_finished();
        assert!(!q.paused_all() && q.items().len() == 2 && q.pending() == 2);
    }

    #[test]
    fn survives_a_restart() {
        let (d, q, _) = queue();
        let (a, b) = (add(&q, "A"), add(&q, "B"));
        q.edit(&a, |i| i.state = Installing);
        q.edit(&b, |i| i.state = Approve);
        let back = load(&d.path().join("q.json"));
        assert!(back.len() == 2 && back.iter().all(|i| i.state == Queued && i.msg.contains("resumed")));
        std::fs::write(d.path().join("q.json"), r#"[{"kind":"store","key":"K","title":"T","id":"x","state":"done","new":1},{"state":"nonsense"},5]"#).unwrap();
        assert_eq!(load(&d.path().join("q.json")).len(), 1, "one bad entry doesn't lose the others");
    }

    #[test]
    fn only_forty_finished_are_kept() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("q.json");
        let mut v: Vec<Item> =
            (0..60).map(|n| Item { id: n.to_string(), key: "k".into(), state: Done, finished: n.into(), ..Default::default() }).collect();
        v.push(Item { id: "live".into(), key: "l".into(), ..Default::default() });
        save(&f, &v);
        let back = load(&f);
        assert!(back.len() == 41 && back[0].id == "live" && back[1].id == "59");
    }

    fn wait(q: &Queue, id: &str, s: State) {
        for _ in 0..200 {
            if state(q, id) == s {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!("still {:?}, expected {s:?}", state(q, id));
    }

    #[test]
    fn jobs_end_in_the_right_state() {
        let (_d, q, seen) = queue();
        for (r, s) in [
            (Ok(Some((Done, "Installed 2".to_string()))), Done), (Err(Error::msg("bad\nmore")), Failed),
            (Err(Error::Cancelled), Cancelled), (Ok(Some((Skipped, "later".into()))), Skipped),
        ] {
            let id = add(&q, &format!("{s:?}"));
            track(&mut q.lock(), &id);
            q.work(id.clone(), move |_| r);
            wait(&q, &id, s);
        }
        let id = add(&q, "P");
        track(&mut q.lock(), &id);
        q.edit(&id, |i| i.state = Downloading);
        q.pause(&id);
        q.work(id.clone(), |_| Err(Error::Cancelled));
        wait(&q, &id, Paused);
        let id = add(&q, "X");
        q.work(id.clone(), |_| panic!("a bug"));
        wait(&q, &id, Failed);
        let told = || seen.lock().unwrap().iter().filter(|e| matches!(e, Event::Finished(_))).count();
        for _ in 0..200 {
            if told() >= 4 {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(told(), 4, "done, failed, skipped and the bug");
        let i = q.items().into_iter().find(|i| i.key == "Failed").unwrap();
        assert_eq!((i.msg.as_str(), i.error.as_str()), ("bad", "bad\nmore"));
    }

    #[test]
    fn declined_permissions_are_not_installed() {
        let (_d, q, seen) = queue();
        let id = add(&q, "A");
        let perms = crate::perms::diff(&Default::default(), &["webcam".to_string()].into());
        let prep = Prepared { pkg: Default::default(), main: "x".into(), deps: vec![], perms, older: false };
        q.ask(&id, App::default(), prep);
        q.end(&id, Ok(None));
        assert!(matches!(seen.lock().unwrap().last(), Some(Event::Approval(i)) if i.msg.contains("webcam") && i.error.contains("your camera (medium)")));
        q.cancel(&id);
        assert!(state(&q, &id) == Cancelled && q.lock().approvals.is_empty());
        q.approve(&id);
        assert_eq!(state(&q, &id), Cancelled, "too late to approve");
    }
}
