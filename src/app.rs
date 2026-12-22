//! The window's state and everything a click can do. No drawing here: `pages` turns this into blocks, and slow work runs
//! on other threads that post their result back.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::browse::{Browse, Card, Details, Review};
use crate::catalog::Product;
use crate::engine::{self, App, Engine, OfflineItem, Report};
use crate::error::{Error, Result};
use crate::fe3::PackageFile;
use crate::links::{self, Link};
use crate::paths::{APP_NAME, DATA_DIR, INSTALLED, ROOT, VERSION};
use crate::perms::{self, Perm};
use crate::queue::{Event, Item, Kind as QueueKind, Queue, State};
use crate::settings::{self, Settings, Wish};
use crate::updater::{self, Release};
use crate::view::{Answer, Dialog, MenuItem, plural, size};
use crate::volumes::{self, Volume};
use crate::winapps::Installed;
use crate::winget::{self, Upgrade};
use crate::wpm::{self, DesktopApp};
use crate::{admin, background, debloat, health, log, records, storequeue, tasks, unjam, win, winapps};

pub type Task = Box<dyn FnOnce(&mut Main) + Send>;
/// Runs a task on the window's thread, from any thread.
pub type Post = Arc<dyn Fn(Task) + Send + Sync>;

/// The real window (or a stand-in for tests).
pub trait Host {
    fn show(&self);
    fn hide(&self);
    fn quit(&self);
    fn visible(&self) -> bool;
    fn active(&self) -> bool;
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Page {
    #[default]
    Home,
    Updates,
    Library,
    Downloads,
    Wishlist,
    Health,
    Settings,
    Search,
    App,
    Chart(String, String),
    Category(String),
}

impl Page {
    pub fn key(&self) -> &'static str {
        match self {
            Page::Home => "home",
            Page::Updates => "updates",
            Page::Library => "library",
            Page::Downloads => "downloads",
            Page::Wishlist => "wishlist",
            Page::Health => "health",
            Page::Settings => "settings",
            Page::Search => "search",
            Page::App => "app",
            Page::Chart(..) => "chart",
            Page::Category(_) => "category",
        }
    }

    fn named(key: &str) -> Page {
        match key {
            "updates" => Page::Updates,
            "library" => Page::Library,
            "downloads" => Page::Downloads,
            "wishlist" => Page::Wishlist,
            "health" => Page::Health,
            "settings" => Page::Settings,
            _ => Page::Home,
        }
    }
}

pub struct Job {
    pub msg: String,
    pub done: u64,
    pub total: u64,
    cancel: Arc<AtomicBool>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum WingetState {
    #[default]
    Unknown,
    Ok,
    Missing,
    Error(String),
}

/// Something being fetched.
pub enum Load<T> {
    Busy,
    Done(T),
    Failed(String),
}

#[derive(Default)]
pub struct Search {
    pub query: String,
    pub dept: usize,
    pub price: usize,
    pub sort: usize,
    pub cards: Vec<Card>,
    pub cursor: Option<String>,
    pub busy: bool,
    pub error: String,
    round: u64,
}

/// The app page.
pub struct Detail {
    pub id: String,
    pub product: Option<Arc<Product>>,
    /// a Store package (as it was when the page opened, for apps that aren't installed)
    pub app: Option<App>,
    /// a desktop installer
    pub desk: Option<DesktopApp>,
    pub details: Load<Details>,
    pub reviews: Vec<Review>,
    pub perms: Vec<Perm>,
    /// the whole description is showing
    pub more: bool,
}

impl Detail {
    pub fn key(&self) -> &str {
        self.app.as_ref().map_or(&self.id, |a| &a.family)
    }
}

enum Found {
    Store(App),
    Desk(Product, DesktopApp),
}

type OnAnswer = Box<dyn FnOnce(&mut Main, Answer)>;

pub struct Main {
    pub settings: Arc<Mutex<Settings>>,
    pub engine: Arc<Engine>,
    pub browse: Arc<Browse>,
    pub queue: Arc<Queue>,
    post: Post,
    host: Box<dyn Host>,

    pub page: Page,
    stack: Vec<Page>,
    /// changes whenever another page opens (the window then scrolls to the top)
    pub visit: u64,
    pub status: String,
    status_no: u64,
    pub menu: Vec<MenuItem>,
    pub menu_at: (f32, f32),
    dialogs: VecDeque<(Dialog, OnAnswer)>,

    pub scanned: bool,
    pub scanning: bool,
    pub checking: bool,
    pub last_check: u64,
    pub jobs: HashMap<String, Job>,
    /// key -> (in plain words, the full error)
    pub failures: HashMap<String, (String, String)>,
    pub sizes: HashMap<String, u64>,
    pub desktop: BTreeMap<String, DesktopApp>,
    pub frameworks: Vec<(Installed, PackageFile)>,
    pub winget: Vec<Upgrade>,
    pub winget_state: WingetState,
    pub health: Option<health::Status>,
    auto_unjammed: bool,
    update_all_soon: bool,
    /// to retry once the installer has been cleared
    after_fix: Vec<App>,
    pub release: Option<Release>,
    /// downloaded + verified, installs as Storely closes
    pub ready: Option<(String, PathBuf)>,

    pub charts: HashMap<String, Load<Vec<Card>>>,
    pub search: Search,
    pub detail: Option<Detail>,
    /// the screenshot filling the window
    pub viewer: Option<usize>,
    pub filter: String,
    pub sort: usize,
    pub tech: bool,
    pub extras_open: bool,
    pub extras: BTreeSet<String>,
    pub selftest: Option<Load<Vec<health::Check>>>,
    pub caches: Option<[u64; 3]>,
    pub volumes: Load<Vec<Volume>>,
    pub background: Option<(Option<tasks::Info>, Option<background::Run>)>,
    pub untrusted: Option<bool>,
}

pub fn chart_key(chart: &str, category: &str, size: usize) -> String {
    format!("{chart}|{category}|{size}")
}

pub const HOME_CHARTS: [&str; 4] = ["top_free_apps", "top_free_games", "trending_apps", "best_games"];
pub const CATEGORY_CHARTS: [&str; 2] = ["top_free_apps", "trending_apps"];
pub const HOURS: usize = 24;
pub const SPEEDS: [u32; 5] = [0, 2, 5, 10, 20];
pub const SORTS: [&str; 4] = ["Name", "Updates first", "Publisher", "Size (biggest first)"];
pub const DEPTS: [&str; 3] = ["All", "Apps", "Games"];
pub const PRICES: [&str; 3] = ["Any price", "Free", "Paid"];
pub const RESULT_SORTS: [&str; 3] = ["Best match", "Highest rated", "Name"];
pub const SELF_UPDATE: [(&str, &str); 3] =
    [("notify", "Tell me"), ("on_close", "Get it ready and install it when I close Storely"), ("off", "Don't check")];
pub const THEMES: [(&str, &str); 3] = [("system", "Same as Windows"), ("dark", "Dark"), ("light", "Light")];

impl Main {
    pub fn new(s: Settings, post: Post, host: Box<dyn Host>) -> Self {
        s.apply_speed_limit();
        let engine = Arc::new(Engine::new(&s));
        let browse = Arc::new(Browse::new(&s.market));
        let settings = Arc::new(Mutex::new(s));
        let p = post.clone();
        let queue = Queue::new(engine.clone(), settings.clone(), move |e| p(Box::new(move |m| m.on_queue(e))));
        Main {
            settings, engine, browse, queue, post, host,
            page: Page::Home, stack: vec![], visit: 0, status: String::new(), status_no: 0, menu: vec![], menu_at: (0.0, 0.0),
            dialogs: VecDeque::new(), scanned: false, scanning: false, checking: false, last_check: 0, jobs: HashMap::new(),
            failures: HashMap::new(), sizes: HashMap::new(), desktop: BTreeMap::new(), frameworks: vec![], winget: vec![],
            winget_state: WingetState::Unknown, health: None, auto_unjammed: false, update_all_soon: false, after_fix: vec![], release: None,
            ready: None, charts: HashMap::new(), search: Search::default(), detail: None, filter: String::new(), sort: 0,
            viewer: None, tech: false, extras_open: false, extras: BTreeSet::new(), selftest: None, caches: None, volumes: Load::Busy,
            background: None, untrusted: None,
        }
    }

    /// Called once the window is up.
    pub fn start(&mut self) {
        self.rescan();
        self.entered();
        self.run(background::refresh, |_, _| {});
        self.run(|| std::thread::sleep(Duration::from_secs(20)), |m, _| m.check_self_update(false));
        let post = self.post.clone();
        let _ = std::thread::Builder::new().name("watch".into()).spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(300));
                post(Box::new(|m| {
                    if m.with(|s| s.watchdog || s.auto_unjam) {
                        m.check_health();
                    }
                }));
            }
        });
    }

    // --------------------------------------------------------------------------------------------------- plumbing

    /// Do slow work on another thread, then `done` back here.
    pub fn run<T: Send + 'static>(&self, work: impl FnOnce() -> T + Send + 'static, done: impl FnOnce(&mut Main, T) + Send + 'static) {
        let post = self.post.clone();
        let r = std::thread::Builder::new().name("work".into()).spawn(move || {
            let r = work();
            post(Box::new(move |m| done(m, r)));
        });
        if let Err(e) = r {
            log::error(&format!("couldn't start work: {e}"));
        }
    }

    pub fn with<T>(&self, f: impl FnOnce(&Settings) -> T) -> T {
        f(&self.settings.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn change(&mut self, f: impl FnOnce(&mut Settings)) {
        let mut s = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut s);
        if let Err(e) = settings::save(&s) {
            log::error(&format!("couldn't save the settings: {e}"));
        }
    }

    pub fn say(&mut self, msg: impl Into<String>) {
        self.status = msg.into();
        self.status_no += 1;
        let no = self.status_no;
        self.run(|| std::thread::sleep(Duration::from_secs(12)), move |m, _| {
            if m.status_no == no {
                m.status.clear();
            }
        });
    }

    /// Stays until something else is said.
    fn busy(&mut self, msg: impl Into<String>) {
        self.status = msg.into();
        self.status_no += 1;
    }

    fn quiet(&mut self) {
        self.status.clear();
        self.status_no += 1;
    }

    fn ask(&mut self, d: Dialog, then: impl FnOnce(&mut Main, Answer) + 'static) {
        self.dialogs.push_back((d, Box::new(then)));
    }

    fn confirm(&mut self, text: impl Into<String>, ok: &str, then: impl FnOnce(&mut Main) + 'static) {
        let danger = matches!(ok, "Reset" | "Uninstall" | "Remove" | "Quit");
        let d = Dialog { text: text.into(), ok: ok.into(), cancel: "Cancel".into(), danger, ..Default::default() };
        self.ask(d, |m, a| {
            if a.ok {
                then(m)
            }
        });
    }

    fn tell(&mut self, text: impl Into<String>) {
        let text: String = text.into().chars().take(2500).collect();
        self.ask(Dialog { text, ok: "OK".into(), ..Default::default() }, |_, _| {});
    }

    pub fn theme(&self) -> String {
        self.with(|s| s.theme.clone())
    }

    pub fn dialog(&self) -> Option<&Dialog> {
        self.dialogs.front().map(|d| &d.0)
    }

    pub fn answer(&mut self, a: Answer) {
        if let Some((_, then)) = self.dialogs.pop_front() {
            then(self, a);
        }
    }

    fn notify(&self, body: &str, warn: bool) {
        let ok = self.with(|s| s.notify && (warn || !s.quiet_now()));
        if ok && !cfg!(test) {
            let b = body.to_string();
            std::thread::spawn(move || win::toast(APP_NAME, &b, &[], "storely://updates"));
        }
    }

    pub fn find_app(&self, family: &str) -> Option<App> {
        self.engine.app(family).or_else(|| self.detail.as_ref()?.app.clone().filter(|a| a.family == family))
    }

    // ------------------------------------------------------------------------------------------------- navigation

    pub fn can_go_back(&self) -> bool {
        !self.stack.is_empty()
    }

    pub fn go(&mut self, p: Page) {
        if self.page != p {
            let old = std::mem::replace(&mut self.page, p);
            self.stack.push(old);
            let extra = self.stack.len().saturating_sub(30);
            self.stack.drain(..extra);
        }
        self.arrive();
    }

    fn back(&mut self) {
        if let Some(p) = self.stack.pop() {
            self.page = p;
            self.arrive();
        }
    }

    fn arrive(&mut self) {
        self.visit += 1;
        self.menu.clear();
        self.viewer = None;
        self.entered();
    }

    /// The open app's screenshots: address, and size as published (0 = not known).
    pub fn shots(&self) -> Vec<(String, (u32, u32))> {
        let Some(p) = self.detail.as_ref().and_then(|d| d.product.as_ref()) else { return vec![] };
        let sizes = p.shot_sizes.iter().copied().chain(std::iter::repeat((0, 0)));
        p.screenshots.iter().cloned().zip(sizes).collect()
    }

    fn view_shot(&mut self, to: usize) {
        if self.page == Page::App && to < self.shots().len() {
            self.viewer = Some(to);
        }
    }

    /// Fetch what the page now on screen needs.
    fn entered(&mut self) {
        match self.page.clone() {
            Page::Home => HOME_CHARTS.iter().for_each(|c| self.load_chart(c, "", 16)),
            Page::Chart(c, cat) => self.load_chart(&c, &cat, 60),
            Page::Category(cat) => CATEGORY_CHARTS.iter().for_each(|c| self.load_chart(c, &cat, 20)),
            Page::Health => self.run(|| records::CACHES.map(|(k, _)| records::cache_size(k)), |m, c| m.caches = Some(c)),
            Page::Settings => {
                self.load_volumes();
                self.run(|| (background::task(), background::last_run()), |m, b| m.background = Some(b));
                self.run(|| !admin::untrusted_code().is_empty(), |m, u| m.untrusted = Some(u));
            }
            _ => {}
        }
    }

    fn load_volumes(&self) {
        self.run(volumes::volumes, |m, v| m.volumes = v.map_or_else(|e| Load::Failed(e.to_string()), Load::Done));
    }

    fn load_chart(&mut self, chart: &str, category: &str, n: usize) {
        let key = chart_key(chart, category, n);
        if matches!(self.charts.get(&key), Some(Load::Busy | Load::Done(_))) {
            return;
        }
        self.charts.insert(key.clone(), Load::Busy);
        let (b, c, cat) = (self.browse.clone(), chart.to_string(), category.to_string());
        self.run(
            move || b.chart(&c, (!cat.is_empty()).then_some(cat.as_str()), n),
            |m, r| {
                m.charts.insert(key, r.map_or_else(|e| Load::Failed(e.to_string()), |r| Load::Done(r.1)));
            },
        );
    }

    fn do_search(&mut self, text: &str) {
        let q = text.trim();
        // a pasted Store web link opens that app
        if let Some(Link::Product(id)) = links::parse(q) {
            return self.open_product(&id, "");
        }
        if !q.is_empty() {
            self.search.query = q.into();
            self.find(false);
            self.go(Page::Search);
        }
    }

    fn find(&mut self, more: bool) {
        let s = &mut self.search;
        if !more {
            (s.cards, s.cursor) = (vec![], None);
        }
        s.round += 1;
        s.busy = true;
        s.error.clear();
        let (b, q, round, cursor) = (self.browse.clone(), s.query.clone(), s.round, s.cursor.clone());
        let (media, price) = (["all", "apps", "games"][s.dept], ["all", "Free", "Paid"][s.price]);
        self.run(
            move || b.search(&q, media, price, cursor.as_deref()),
            move |m, r| {
                let s = &mut m.search;
                if s.round != round {
                    return; // the user searched for something else meanwhile
                }
                s.busy = false;
                match r {
                    Ok((cards, next)) => {
                        let new = cards.into_iter().filter(|c| !s.cards.iter().any(|h| h.product_id == c.product_id));
                        let new: Vec<Card> = new.collect();
                        s.cards.extend(new);
                        s.cursor = next;
                    }
                    Err(e) => s.error = format!("Search failed: {e}"),
                }
            },
        );
    }

    fn open_product(&mut self, id: &str, installer: &str) {
        self.busy("Loading...");
        let (e, b, id, hint) = (self.engine.clone(), self.browse.clone(), id.to_string(), installer.to_string());
        self.run(
            move || -> Result<Found> {
                let p = match e.catalog.product(&id, false) {
                    Ok(p) => p,
                    // desktop-installer apps aren't in Microsoft's catalogue
                    Err(_) => return Ok(Found::Desk(b.as_product(&id)?, wpm::resolve(&b, &id)?)),
                };
                let kind = if hint.is_empty() { b.details(&id).map(|d| d.installer).unwrap_or_default() } else { hint };
                if kind == "WPM" || (p.wu_category.is_none() && p.pfn.is_none()) {
                    return Ok(Found::Desk(p, wpm::resolve(&b, &id)?));
                }
                let mut a = e.app_for_product(p);
                if a.latest.is_none() && a.check_error.is_empty() {
                    e.check(&mut a);
                }
                Ok(Found::Store(a))
            },
            |m, r| {
                m.quiet();
                match r {
                    Ok(Found::Store(a)) => m.open_app(a),
                    Ok(Found::Desk(p, d)) => m.show_detail(d.product_id.clone(), Some(Arc::new(p)), None, Some(d)),
                    Err(e) => m.say(format!("Couldn't load it: {e}")),
                }
            },
        );
    }

    fn open_app(&mut self, a: App) {
        let id = a.product.as_ref().map(|p| p.product_id.clone()).unwrap_or_default();
        self.show_detail(id, a.product.clone(), Some(a), None);
    }

    fn show_detail(&mut self, id: String, product: Option<Arc<Product>>, app: Option<App>, desk: Option<DesktopApp>) {
        let place = app.as_ref().and_then(|a| a.installed.as_ref()).map(|i| i.location.clone());
        self.detail =
            Some(Detail { id: id.clone(), product, app, desk, details: Load::Busy, reviews: vec![], perms: vec![], more: false });
        // opening another app from an app's page is still a new page
        self.go(Page::App);
        if let Some(place) = place {
            let i = id.clone();
            self.run(
                move || {
                    let mut p: Vec<Perm> = perms::of_installed(&place).iter().map(|c| perms::describe(c)).collect();
                    p.sort_by(|a, b| (a.risk, &a.label).cmp(&(b.risk, &b.label)));
                    p
                },
                move |m, p| m.on_detail(&i, |d| d.perms = p),
            );
        }
        if id.is_empty() {
            return self.on_detail("", |d| d.details = Load::Done(Details::default()));
        }
        let (b, i, j) = (self.browse.clone(), id.clone(), id.clone());
        self.run(
            move || b.details(&i),
            move |m, r| m.on_detail(&j, |d| d.details = r.map_or_else(|e| Load::Failed(e.to_string()), Load::Done)),
        );
        let (b, i) = (self.browse.clone(), id.clone());
        self.run(move || b.reviews(&i, None), move |m, r| {
            if let Ok((v, _)) = r {
                m.on_detail(&id, |d| d.reviews = v)
            }
        });
    }

    /// Only if that app's page is still the one open.
    fn on_detail(&mut self, id: &str, f: impl FnOnce(&mut Detail)) {
        if let Some(d) = self.detail.as_mut().filter(|d| d.id == id) {
            f(d)
        }
    }

    /// A link from Windows, a notification or another copy of Storely.
    pub fn open_link(&mut self, text: &str) {
        self.host.show();
        match links::parse(text) {
            Some(Link::Product(id)) => self.open_product(&id, ""),
            Some(Link::Family(f)) => {
                if let Some(a) = self.engine.app(&f) {
                    return self.open_app(a);
                }
                let e = self.engine.clone();
                self.run(move || e.catalog.by_family(&f), |m, r| match r {
                    Ok(Some(p)) => m.open_product(&p.product_id, ""),
                    _ => m.go(Page::Home),
                });
            }
            Some(Link::Search(q)) => self.do_search(&q),
            Some(Link::Updates) => self.go(Page::Updates),
            Some(Link::Library) => self.go(Page::Library),
            Some(Link::Home) => self.go(Page::Home),
            Some(Link::UpdateAll(token)) => {
                self.go(Page::Updates);
                if win::take_action_token("update-all", &token) {
                    self.update_all_soon = true; // after the first check, or it would find nothing yet
                    self.run_update_all_soon();
                }
            }
            None => {}
        }
    }

    // --------------------------------------------------------------------------------------------- reading and checking

    pub fn rescan(&mut self) {
        if self.scanning {
            return;
        }
        self.scanning = true;
        self.busy("Reading installed apps...");
        let e = self.engine.clone();
        self.run(move || e.scan(|_, _| {}), Self::on_scanned);
    }

    fn on_scanned(&mut self, r: Result<()>) {
        self.scanning = false;
        if let Err(e) = r {
            return self.busy(format!("Couldn't read installed apps: {e}"));
        }
        self.scanned = true;
        self.say(plural(self.engine.apps().len(), "Store app"));
        self.queue.set_ready(false); // saved downloads may start now that we know what's installed
        if self.with(|s| s.check_on_start) || self.last_check > 0 || self.update_all_soon {
            self.check_updates();
        }
        self.check_health();
        self.refresh_desktop();
        let e = self.engine.clone();
        self.run(
            move || {
                let places = e.apps().into_iter().filter_map(|a| Some((a.family, a.installed?.location)));
                places.filter(|p| !p.1.is_empty()).map(|(f, l)| (f, win::folder_size(Path::new(&l)))).collect()
            },
            |m, s| m.sizes = s,
        );
    }

    fn refresh_desktop(&self) {
        let b = self.browse.clone();
        self.run(
            move || wpm::tracked().into_keys().filter_map(|id| Some((id.clone(), wpm::resolve(&b, &id).ok()?))).collect(),
            |m, d| m.desktop = d,
        );
    }

    pub fn check_updates(&mut self) {
        if self.checking || !self.scanned {
            return;
        }
        self.checking = true;
        self.busy("Checking Microsoft for updates...");
        let e = self.engine.clone();
        self.run(move || e.check_all(|_, _| {}), |m, _| m.on_checked());
        if self.with(|s| s.winget) {
            let list = || if winget::exe().is_some() { winget::list_upgrades().map(Some) } else { Ok(None) };
            self.run(list, |m, r| {
                (m.winget, m.winget_state) = match r {
                    Ok(Some(u)) => (u, WingetState::Ok),
                    Ok(None) => (vec![], WingetState::Missing),
                    Err(e) => (vec![], WingetState::Error(e.to_string())),
                };
            });
        }
    }

    fn on_checked(&mut self) {
        self.checking = false;
        self.last_check = win::unix_now();
        self.frameworks = self.engine.framework_updates();
        self.queue.set_ready(true);
        let n = self.engine.apps().iter().filter(|a| a.update_available()).count() + self.frameworks.len();
        self.say(format!("Checked {} - {}", win::local_time(self.last_check, "%H:%M"), plural(n, "update")));
        if n > 0 && !self.host.visible() {
            self.notify(&format!("{} available for your apps", plural(n, "update")), false);
        }
        let auto = self.with(|s| s.auto_update.clone());
        for a in self.engine.apps().iter().filter(|a| a.update_available() && auto.contains(&a.family)) {
            if !is_open(a) {
                self.queue.add_store(a, false, "");
            }
        }
        self.run_update_all_soon();
    }

    fn run_update_all_soon(&mut self) {
        if self.update_all_soon && self.last_check > 0 && !self.checking {
            self.update_all_soon = false;
            self.update_all();
        }
    }

    /// (your apps: Store apps, desktop apps from the Store and Windows runtimes; other programs via winget). One source
    /// for every number on screen, and exactly what each "Update all" button queues.
    pub fn counts(&self) -> (usize, usize) {
        let apps = self.engine.apps().iter().filter(|a| a.update_available()).count();
        let desk = self.desktop.values().filter(|d| d.update_available()).count();
        (apps + desk + self.frameworks.len(), self.winget.len())
    }

    // ---------------------------------------------------------------------------------------------------- updating

    fn start_update(&mut self, a: App, asked: bool) {
        let close = self.with(|s| s.close_apps);
        if !asked && !close && is_open(&a) {
            return self.confirm(
                format!("{} is open. Close it when the update is ready to install?", a.title()),
                "Close it and update",
                move |m| m.enqueue(&a, true),
            );
        }
        self.enqueue(&a, close);
    }

    fn enqueue(&mut self, a: &App, close: bool) {
        self.failures.remove(&a.family);
        self.queue.add_store(a, close, "");
        self.say(format!("{} added to Downloads", a.title()));
    }

    fn primary(&mut self, family: &str) {
        if let Some(q) = self.queue.find(family) {
            return match q.state {
                State::Downloading => self.queue.pause(&q.id),
                State::Paused => self.queue.resume(&q.id),
                _ => self.queue.cancel(&q.id),
            };
        }
        if let Some(j) = self.jobs.get(family) {
            return j.cancel.store(true, Ordering::SeqCst);
        }
        let Some(a) = self.find_app(family) else { return };
        if a.update_available() || a.installed.is_none() || self.failures.contains_key(family) {
            self.start_update(a, false);
        } else {
            self.launch(&a);
        }
    }

    fn launch(&mut self, a: &App) {
        if let Some(e) = a.entries.first()
            && let Err(x) = winapps::launch(&a.family, &e.app_id)
        {
            self.say(format!("{} didn't open: {x}", a.title()));
        }
    }

    /// Your apps and Windows runtimes. Other programs (winget) have their own button: their installers can ask for
    /// admin, so they're never added behind an "Update all (6)" that would really start 70 installs.
    fn update_all(&mut self) {
        let apps: Vec<App> = self.engine.apps().into_iter().filter(|a| a.update_available()).collect();
        if self.counts().0 == 0 {
            return self.say("Nothing to update");
        }
        let open: Vec<String> =
            apps.iter().filter(|a| self.queue.find(&a.family).is_none() && is_open(a)).map(App::title).collect();
        let close = self.with(|s| s.close_apps);
        if open.is_empty() || close {
            return self.update_these(apps, close);
        }
        let d = Dialog {
            text: format!("These are open: {}.\n\nClose them when their update is ready?", open[..open.len().min(8)].join(", ")),
            ok: "Close them and update".into(),
            cancel: "Update the rest".into(),
            way_out: true,
            ..Default::default()
        };
        self.ask(d, move |m, a| {
            if !a.dismissed {
                m.update_these(apps, a.ok)
            }
        });
    }

    fn update_these(&mut self, mut apps: Vec<App>, close: bool) {
        apps.sort_by_key(|a| a.latest.as_ref().map_or(0, |l| l.size));
        for a in apps.iter().filter(|a| close || !is_open(a)) {
            self.failures.remove(&a.family);
            self.queue.add_store(a, close, "");
        }
        for d in self.desktop.values().filter(|d| d.update_available()) {
            self.queue.add_desktop(&d.product_id, &d.title, None);
        }
        for (h, p) in &self.frameworks {
            self.queue.add_framework(h, p);
        }
        self.go(Page::Downloads);
    }

    fn update_others(&mut self) {
        let names: Vec<&str> = self.winget.iter().map(|u| u.name.as_str()).collect();
        let more = if names.len() > 15 { "\n..." } else { "" };
        let text = format!(
            "Update {}?\n\nSome of their installers will ask for admin permission themselves - Windows shows a prompt for \
             each of those.\n\n{}{more}",
            plural(names.len(), "other program"),
            names[..names.len().min(15)].join("\n")
        );
        self.confirm(text, "Update them", |m| {
            m.winget.iter().for_each(|u| {
                m.queue.add_winget(u);
            });
            m.go(Page::Downloads);
        });
    }

    fn on_queue(&mut self, e: Event) {
        match e {
            Event::Changed(_) => {}
            Event::Approval(i) => {
                let what = i.msg.trim_start_matches("New permissions: ").to_string();
                let t = format!("{}'s update wants new permissions ({what}). Open Downloads to allow or skip it.", i.title);
                self.notify(&t, true);
            }
            Event::Finished(i) => self.on_finished(i),
        }
    }

    fn on_finished(&mut self, i: Item) {
        if i.state == State::Failed {
            let short = winapps::explain(&i.result);
            if !self.host.visible() {
                self.notify(&format!("{} didn't update: {short}", i.title), true);
            }
            self.failures.insert(i.key.clone(), (short, i.result.clone()));
        } else {
            self.failures.remove(&i.key);
            match i.kind {
                // it was on the "put back" list: it's back (not for "not out yet")
                QueueKind::Store if i.state == State::Done => debloat::forget(&i.key),
                QueueKind::Winget => self.winget.retain(|u| u.id != i.key),
                QueueKind::Framework => self.frameworks.retain(|(h, _)| format!("{}|{}", h.name, h.arch) != i.key),
                _ => {}
            }
        }
        if i.kind == QueueKind::Desktop {
            self.refresh_desktop();
        }
        if let Some(d) = self.detail.as_mut().filter(|d| d.key() == i.key) {
            d.app = self.engine.app(&i.key).or(d.app.take());
        }
        let items = self.queue.items();
        if !self.host.active() && !items.iter().any(|x| x.state.active() || x.state == State::Queued) {
            let now = win::now_f();
            let done: Vec<&str> =
                items.iter().filter(|x| x.state == State::Done && now - x.finished < 600.0).map(|x| x.title.as_str()).collect();
            if !done.is_empty() {
                let more = if done.len() > 4 { " ..." } else { "" };
                self.notify(&format!("Finished: {}{more}", done[..done.len().min(4)].join(", ")), false);
            }
        }
    }

    // ------------------------------------------------------------------------------------------------ one-app jobs

    fn job(
        &mut self, app: App, label: &'static str,
        work: impl FnOnce(&Engine, &mut App, Report, &AtomicBool) -> Result<String> + Send + 'static,
    ) {
        let key = app.family.clone();
        if self.jobs.contains_key(&key) {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.jobs.insert(key.clone(), Job { msg: format!("{label}..."), done: 0, total: 0, cancel: cancel.clone() });
        let (e, post, k, mut app) = (self.engine.clone(), self.post.clone(), key.clone(), app);
        let title = if key.is_empty() { "Windows' installer".to_string() } else { app.title() };
        self.run(
            move || {
                let last = Mutex::new((Instant::now(), String::new()));
                let report = |stage: &str, done: u64, total: u64, msg: &str| {
                    let mut l = last.lock().unwrap_or_else(|e| e.into_inner());
                    if l.1 == stage && l.0.elapsed().as_millis() < 250 {
                        return;
                    }
                    *l = (Instant::now(), stage.into());
                    let (k, msg) = (k.clone(), msg.to_string());
                    post(Box::new(move |m| {
                        if let Some(j) = m.jobs.get_mut(&k) {
                            (j.msg, j.done, j.total) = (msg, done, total);
                        }
                    }));
                };
                work(&e, &mut app, &report, &cancel)
            },
            move |m, r| m.job_done(&key, &title, label, r),
        );
    }

    fn job_done(&mut self, key: &str, title: &str, label: &str, r: Result<String>) {
        self.jobs.remove(key);
        records::add(title, label, r.is_ok(), r.as_ref().map_or_else(|e| e.to_string(), String::clone).as_str());
        match r {
            Ok(m) | Err(Error::Msg(m)) if key.is_empty() => {
                self.tell(m);
                self.check_health();
                for a in std::mem::take(&mut self.after_fix) {
                    self.enqueue(&a, false);
                }
            }
            Ok(m) => {
                self.failures.remove(key);
                self.say(format!("{title}: {}", m.lines().next().unwrap_or("done")));
                self.rescan_quietly();
            }
            Err(Error::Cancelled) => {}
            Err(e) => {
                let short = winapps::explain(&e.to_string());
                self.say(format!("{title}: {short}"));
                self.failures.insert(key.into(), (short, e.to_string()));
            }
        }
    }

    /// Read what's installed again without another update check.
    fn rescan_quietly(&mut self) {
        let e = self.engine.clone();
        self.run(move || e.rescan(), |m, r| {
            if let Err(e) = r {
                log::warn(&format!("couldn't read installed apps: {e}"));
            }
            if let Some(d) = m.detail.as_mut()
                && let Some(a) = d.app.as_mut()
            {
                match m.engine.app(&a.family) {
                    Some(now) => *a = now,
                    None => a.installed = None,
                }
            }
        });
    }

    fn simple(&mut self, family: &str, label: &'static str, act: impl FnOnce(&Engine, &Installed) -> Result<String> + Send + 'static) {
        let Some(a) = self.engine.app(family) else { return };
        self.job(a, label, move |e, a, _, _| {
            let i = a.installed.clone().ok_or_else(|| Error::msg("it isn't installed any more"))?;
            let r = act(e, &i)?;
            Ok(if r.is_empty() { format!("{label} done") } else { format!("{label} done ({r})") })
        });
    }

    fn fix_stuck(&mut self, family: &str, deep: bool) {
        let Some(a) = self.find_app(family) else { return };
        let close = self.with(|s| s.close_apps);
        self.job(a, "Unjam", move |e, a, r, c| unjam::unjam(e, Some(a), deep, close, r, c));
    }

    fn fix_everything(&mut self, then: Vec<App>) {
        self.after_fix = then;
        self.say("Clearing stuck installs - approve the admin prompt");
        self.job(App::default(), "Unjam", move |e, _, r, c| unjam::unjam(e, None, false, false, r, c));
    }

    pub fn check_health(&self) {
        self.run(health::status, Self::on_health);
    }

    fn on_health(&mut self, h: health::Status) {
        let was_ok = self.health.as_ref().is_none_or(health::Status::healthy);
        let ok = h.healthy();
        self.health = Some(h);
        if ok {
            self.auto_unjammed = false;
        } else if self.with(|s| s.auto_unjam) && !self.auto_unjammed {
            self.auto_unjammed = true; // cancel the Store's stuck items once, no prompt, then look again
            let work = || {
                storequeue::cancel_all();
                std::thread::sleep(Duration::from_secs(20));
            };
            self.run(work, |m, _| m.check_health());
        } else if self.with(|s| s.watchdog) && (was_ok || self.auto_unjammed) && !self.host.active() {
            self.notify(
                "Windows' app installer is stuck, so downloads won't finish. Open Storely > Health and press Fix stuck downloads.",
                true,
            );
        }
    }

    /// This app failed to install/update, or Windows' installer or the Store's queue has it stuck.
    pub fn is_stuck(&self, family: &str) -> bool {
        self.failures.contains_key(family)
            || self.health.as_ref().is_some_and(|h| {
                h.stuck.iter().any(|j| j.family().eq_ignore_ascii_case(family))
                    || h.store_queue.iter().any(|i| i.problem() && i.family.eq_ignore_ascii_case(family))
            })
    }

    // ------------------------------------------------------------------------------------------------ app menu items

    fn app_menu(&mut self, family: &str) {
        let Some(a) = self.find_app(family) else { return };
        let f = &a.family;
        let item = |t: &str, verb: &str| MenuItem::new(t, format!("{verb} {f}"));
        let mut m = vec![];
        if self.failures.contains_key(f) {
            m.extend([item("Show the full error", "error"), item("Dismiss this error", "dismiss"), MenuItem::line()]);
        }
        if a.installed.is_some() && !a.entries.is_empty() {
            m.push(item("Open", "launch"));
        }
        if a.update_available() {
            m.push(item("Update", "update"));
        }
        m.push(item("Fix stuck install", "unjam"));
        m.push(item("Fix stuck install - deep clean (needs admin)", "deep"));
        let hold = self.with(|s| s.holds.get(f).cloned()).unwrap_or_default();
        m.push(MenuItem::line());
        m.push(MenuItem::new("Never update this app", format!("hold {f}|all")).checked(hold == "all"));
        let v = a.latest_str();
        if a.update_available() || (!v.is_empty() && hold == v) {
            m.push(MenuItem::new(format!("Skip version {v}"), format!("hold {f}|{v}")).checked(hold == v));
        }
        if !hold.is_empty() {
            m.push(item("Release hold", "release"));
        }
        m.push(item("Update automatically (background)", "auto").checked(self.with(|s| s.auto_update.contains(f))));
        m.push(MenuItem::line());
        if a.product.as_ref().is_some_and(|p| p.wu_category.is_some()) {
            m.push(item("Install an older version...", "older"));
            m.push(item("Save offline copy...", "offline"));
        }
        if let Some(i) = &a.installed {
            m.push(item("Move to another drive...", "move"));
            m.push(MenuItem::line());
            m.push(item("Repair (keeps your data)", "repair"));
            m.push(item("Reset (clears its data)...", "reset").danger());
            if self.engine.rollback_file(&a).is_some() {
                m.push(item("Roll back to previous version", "rollback"));
            }
            if i.removable {
                m.push(item("Uninstall...", "uninstall").danger());
            }
        }
        m.push(MenuItem::line());
        if let Some(p) = &a.product {
            m.push(MenuItem::new("Copy Store ID", format!("copy {}", p.product_id)));
        }
        m.push(item("Details", "app"));
        self.menu = m;
    }

    fn set_hold(&mut self, family: &str, what: &str) {
        self.change(|s| {
            if what.is_empty() { s.holds.remove(family) } else { s.holds.insert(family.into(), what.into()) };
        });
        self.engine.set_holds(&self.with(|s| s.holds.clone()));
    }

    fn pick_version(&mut self, family: &str) {
        let Some(mut a) = self.find_app(family) else { return };
        self.busy(format!("Asking Microsoft which versions of {} it still has...", a.title()));
        let e = self.engine.clone();
        self.run(
            move || {
                let v = e.versions(&mut a);
                (a, v)
            },
            |m, (a, vers)| {
                m.quiet();
                if vers.is_empty() {
                    return m.tell(format!("Microsoft only offers the current version of {}.", a.title()));
                }
                let mine = |f: &PackageFile| a.installed.is_some() && *a.target(f) == a.base(Some(f));
                let options = vers
                    .iter()
                    .map(|f| {
                        let here = if mine(f) { "   (installed)" } else { "" };
                        format!("{}{here}   {}", crate::fe3::vstr(a.target(f)), size(f.size))
                    })
                    .collect();
                let d = Dialog {
                    text: format!("Install which version of {}?\nMicrosoft keeps only some older builds.", a.title()),
                    options,
                    ok: "Install".into(),
                    cancel: "Cancel".into(),
                    ..Default::default()
                };
                m.ask(d, move |m, x| {
                    if x.ok
                        && let Some(f) = vers.get(x.index).cloned()
                    {
                        m.install_version(a, f)
                    }
                });
            },
        );
    }

    fn install_version(&mut self, a: App, f: PackageFile) {
        let (want, have) = (a.target(&f).clone(), a.base(Some(&f)));
        if a.installed.is_some() && want == have {
            return;
        }
        let queued = self.queue.find(&a.family);
        if queued.as_ref().is_some_and(|q| !matches!(q.state, State::Queued | State::Paused)) {
            let t = format!("{} is already downloading or installing. Pick a version again once that has finished.", a.title());
            return self.tell(t);
        }
        match queued {
            Some(q) => self.queue.set_version(&q.id, &f.version_str()),
            None => {
                self.queue.add_store(&a, true, &f.version_str());
            }
        }
        self.go(Page::Downloads);
        if a.installed.is_some() && want < have {
            let t = format!("Hold {} at {} so it isn't updated straight back?", a.title(), crate::fe3::vstr(&want));
            self.confirm(t, "Hold it", move |m| m.set_hold(&a.family, "all"));
        }
    }

    fn move_app(&mut self, family: &str) {
        let Some(a) = self.engine.app(family) else { return };
        let Some(i) = a.installed.clone() else { return };
        self.run(volumes::volumes, move |m, v| {
            let here = i.location.chars().next().unwrap_or('?').to_ascii_uppercase();
            let v = match v {
                Ok(v) => v,
                Err(e) => return m.tell(format!("Couldn't read the drives: {e}")),
            };
            let to: Vec<Volume> = v.into_iter().filter(|v| v.usable() && v.drive.is_some_and(|d| d != here)).collect();
            if to.is_empty() {
                return m.tell("There's no other drive set up for apps. Pick one in Settings > Where apps install first.");
            }
            let d = Dialog {
                text: format!("Move {} (now on {here}:) to:", a.title()),
                options: to.iter().map(|v| format!("{}  ({} free)", v.label(), size(v.free))).collect(),
                ok: "Move".into(),
                cancel: "Cancel".into(),
                ..Default::default()
            };
            m.ask(d, move |m, x| {
                if x.ok
                    && let Some(v) = to.get(x.index)
                {
                    let path = v.path.clone();
                    m.simple(&a.family, "Move", move |e, i| e.exclusive(|| volumes::move_app(&i.full_name, &path))?);
                }
            });
        });
    }

    fn save_offline(&mut self, family: &str) {
        let Some(mut a) = self.find_app(family) else { return };
        let (e, t) = (self.engine.clone(), a.title());
        self.run(
            move || rfd::FileDialog::new().set_title(format!("Where should the offline copy of {t} go? (a USB stick works)")).pick_folder(),
            move |m, folder| {
                let Some(folder) = folder else { return };
                let title = a.title();
                let dest = folder.join(engine::file_name(&title));
                m.busy(format!("Saving {title} and its frameworks to {}...", dest.display()));
                let d = dest.clone();
                m.run(
                    move || e.export_offline(&mut a, &d, &engine::quiet, &AtomicBool::new(false)),
                    move |m, r| {
                        m.quiet();
                        match r {
                            Ok(f) => {
                                let names: Vec<_> = f.iter().filter_map(|p| p.file_name()).map(|n| n.to_string_lossy()).collect();
                                m.tell(format!(
                                    "Saved to {}:\n{}\n\nOn the other PC: Storely > Library > Install from folder.",
                                    dest.display(),
                                    names.join("\n")
                                ));
                            }
                            Err(e) => m.tell(format!("Couldn't save it: {e}")),
                        }
                    },
                );
            },
        );
    }

    fn install_folder(&mut self) {
        let pick = || rfd::FileDialog::new().set_title("Folder with an offline copy (app + frameworks)").pick_folder();
        self.run(pick, |m, folder| {
            let Some(folder) = folder else { return };
            m.busy("Copying and checking the packages - nothing is installed yet...");
            let e = m.engine.clone();
            m.run(move || e.review_folder(&folder), |m, r| {
                m.quiet();
                match r {
                    Ok(items) => m.review_offline(items),
                    Err(e) => m.tell(format!("Nothing was installed: {e}")),
                }
            });
        });
    }

    fn review_offline(&mut self, items: Vec<OfflineItem>) {
        let line = |i: &OfflineItem| {
            let what = if i.info.framework {
                "runtime".into()
            } else if i.same {
                "same version already installed - skipped".into()
            } else if i.downgrade {
                format!("OLDER than yours ({}) - a downgrade", i.installed)
            } else if i.installed.is_empty() {
                "new app".into()
            } else {
                format!("update from {}", i.installed)
            };
            let perm = if i.same || i.perms.added.is_empty() { String::new() } else { format!("\n    {}", i.perms.summary()) };
            let by = i.info.publisher.split(',').next().unwrap_or("").trim_start_matches("CN=").to_string();
            format!("- {} {}  ({what}){perm}\n    publisher: {by}", i.label(), crate::fe3::vstr(&i.info.version))
        };
        let older = items.iter().any(|i| i.downgrade);
        let d = Dialog {
            text: format!(
                "Install this offline copy?\n\nEach package's signature has been checked. Here is what it would do:\n\n{}",
                items.iter().map(line).collect::<Vec<_>>().join("\n")
            ),
            check: if older { "Also install the older versions (replaces your newer ones)".into() } else { String::new() },
            ok: "Install".into(),
            cancel: "Cancel".into(),
            ..Default::default()
        };
        self.ask(d, move |m, a| {
            if !a.ok {
                return engine::discard_review(&items);
            }
            m.busy("Installing the offline copy...");
            let e = m.engine.clone();
            m.run(move || e.install_reviewed(&items, a.checked, &engine::quiet), |m, r| {
                m.quiet();
                m.tell(match r {
                    Ok(v) if v.is_empty() => "Nothing needed installing.".into(),
                    Ok(v) => format!("Installed:\n{}", v.join("\n")),
                    Err(e) => format!("Install stopped: {e}"),
                });
                m.rescan();
            });
        });
    }

    fn export_list(&mut self) {
        let apps: Vec<Value> = self
            .engine
            .apps()
            .iter()
            .filter_map(|a| {
                let id = &a.product.as_ref()?.product_id;
                Some(json!({"family": a.family, "product_id": id, "title": a.title(), "kind": "store"}))
            })
            .collect();
        let desk: Vec<Value> =
            wpm::tracked().iter().map(|(id, t)| json!({"product_id": id, "title": t.title, "kind": "desktop"})).collect();
        let n = apps.len() + desk.len();
        let data = json!({"apps": apps, "desktop": desk});
        self.run(
            move || {
                let f = rfd::FileDialog::new().set_title("Export app list").set_file_name("my-apps.json").add_filter("JSON", &["json"]);
                let p = f.save_file()?;
                Some(std::fs::write(&p, serde_json::to_vec_pretty(&data).unwrap_or_default()).map(|()| p))
            },
            move |m, r| match r {
                Some(Ok(p)) => m.say(format!("Saved {} to {}", plural(n, "app"), p.display())),
                Some(Err(e)) => m.tell(format!("Couldn't save the list: {e}")),
                None => {}
            },
        );
    }

    fn import_list(&mut self) {
        let pick = || {
            let p = rfd::FileDialog::new().set_title("Import app list").add_filter("JSON", &["json"]).pick_file()?;
            Some(std::fs::read(p).map_err(Error::from).and_then(|b| Ok(serde_json::from_slice::<Value>(&b)?)))
        };
        self.run(pick, |m, r| match r {
            Some(Ok(v)) => m.offer_import(&v),
            Some(Err(e)) => m.tell(format!("Couldn't read that file: {e}")),
            None => {}
        });
    }

    fn offer_import(&mut self, v: &Value) {
        let read = |k: &str| -> Vec<(String, String, String)> {
            let field = |w: &Value, f: &str| w[f].as_str().unwrap_or("").to_string();
            let all = v[k].as_array().into_iter().flatten();
            all.map(|w| (field(w, "product_id"), field(w, "title"), field(w, "family"))).filter(|w| !w.0.is_empty()).collect()
        };
        let apps: Vec<_> = read("apps").into_iter().filter(|w| self.engine.app(&w.2).is_none()).collect();
        let desk: Vec<_> = read("desktop").into_iter().filter(|w| !self.desktop.contains_key(&w.0)).collect();
        if apps.is_empty() && desk.is_empty() {
            return self.tell("Everything in that list is already installed.");
        }
        let names: Vec<&str> = apps.iter().chain(&desk).map(|w| w.1.as_str()).take(25).collect();
        let t = format!(
            "Install {} and {} that aren't on this PC?\n\n{}",
            plural(apps.len(), "Store app"),
            plural(desk.len(), "desktop app"),
            names.join("\n")
        );
        self.confirm(t, "Install them", move |m| {
            let e = m.engine.clone();
            m.run(
                move || apps.iter().filter_map(|w| Some(e.app_for_product(e.catalog.product(&w.0, false).ok()?))).collect::<Vec<_>>(),
                move |m, apps| {
                    apps.iter().for_each(|a| {
                        m.queue.add_store(a, false, "");
                    });
                    desk.iter().for_each(|d| {
                        m.queue.add_desktop(&d.0, &d.1, None);
                    });
                    m.go(Page::Downloads);
                },
            );
        });
    }

    fn get_desktop(&mut self, id: &str) {
        let open = self.detail.as_ref().filter(|d| d.id == id);
        let icon = open.and_then(|d| d.product.as_ref()).and_then(|p| p.icon_url.clone());
        let Some(d) = open.and_then(|d| d.desk.clone()).or_else(|| self.desktop.get(id).cloned()) else { return };
        let terms: Vec<String> = d
            .agreements
            .iter()
            .filter(|a| !a.0.is_empty())
            .map(|(l, t, u)| format!("- {l}: {}", if t.is_empty() { u } else { t }.chars().take(200).collect::<String>()))
            .collect();
        let loud = d.installer.as_ref().is_none_or(|i| i.silent.is_empty() && !["msi", "wix", "msix", "appx"].contains(&i.kind.as_str()));
        let t = format!(
            "Install {} {}?\n\nThis app uses a desktop installer. Storely downloads it from the address in the Store's recipe \
             and only runs it if its SHA-256 matches and it's validly signed.{}\n\nPublisher terms:\n{}",
            d.title,
            d.version,
            if loud { "\n\nThis installer has no silent mode - its own window will appear." } else { "" },
            if terms.is_empty() { "None listed.".into() } else { terms.join("\n") }
        );
        self.confirm(t, "Install", move |m| {
            m.queue.add_desktop(&d.product_id, &d.title, icon);
            m.say(format!("{} added to Downloads", d.title));
        });
    }

    fn toggle_wish(&mut self, id: &str) {
        let Some(d) = self.detail.as_ref().filter(|d| d.id == id) else { return };
        let title = d.product.as_ref().map(|p| p.title.clone()).or(d.desk.as_ref().map(|x| x.title.clone())).unwrap_or_default();
        let (icon_url, tile_color) = d.product.as_ref().map(|p| (p.icon_url.clone(), p.tile_color.clone())).unwrap_or_default();
        let w = Wish { product_id: id.into(), title, icon_url, tile_color };
        self.change(|s| {
            let n = s.wishlist.len();
            s.wishlist.retain(|x| x.product_id != w.product_id);
            if s.wishlist.len() == n {
                s.wishlist.push(w);
            }
        });
    }

    fn remove_extras(&mut self) {
        let pick: Vec<debloat::Entry> = self.extras.iter().filter_map(|f| debloat::preset(f)).collect();
        if pick.is_empty() {
            return self.say("Tick the apps to remove first");
        }
        let names: Vec<&str> = pick.iter().map(|e| e.title).collect();
        let t = format!("Remove {} for your account?\n\n{}", plural(pick.len(), "app"), names.join("\n"));
        self.confirm(t, "Remove", move |m| {
            m.extras.clear();
            m.busy(format!("Removing {}...", plural(pick.len(), "app")));
            let e = m.engine.clone();
            m.run(
                move || {
                    let all = e.all_installed();
                    let one = |x: &debloat::Entry| {
                        let r = e.exclusive(|| debloat::remove(x.family, &all)).and_then(|r| r);
                        format!("{}: {}", x.title, r.map_or_else(|e| e.to_string(), |_| "removed".into()))
                    };
                    pick.iter().map(one).collect::<Vec<_>>().join("\n")
                },
                |m, t| {
                    m.quiet();
                    m.tell(t);
                    m.rescan();
                },
            );
        });
    }

    // --------------------------------------------------------------------------------------------- Storely's own update

    pub fn check_self_update(&mut self, manual: bool) {
        let mode = self.with(|s| s.self_update.clone());
        if !manual && (!*INSTALLED || mode == "off") {
            return;
        }
        self.run(updater::check, move |m, rel| {
            m.release = rel.clone();
            let Some(rel) = rel else {
                if manual {
                    m.tell(format!("No newer Storely found. You have {VERSION}."));
                }
                return;
            };
            if manual || m.with(|s| s.skipped_update == rel.version) {
                return;
            }
            if mode == "on_close" {
                m.get_self_update(true);
            } else {
                m.notify(&format!("Storely {} is available - see Settings > Storely updates", rel.version), false);
            }
        });
    }

    /// Install the new Storely now, or download it quietly and install it when Storely closes.
    fn get_self_update(&mut self, on_close: bool) {
        let Some(rel) = self.release.clone() else { return };
        if let Some((v, p)) = &self.ready
            && *v == rel.version
        {
            let p = p.clone();
            if !on_close {
                self.launch_update(&p);
            }
            return;
        }
        self.busy(format!("Downloading Storely {}...", rel.version));
        let r = rel.clone();
        self.run(
            move || updater::download(&r, &|_, _, _| {}, &AtomicBool::new(false)),
            move |m, r| match r {
                Ok(p) if on_close => {
                    m.say(format!("Storely {} is ready - it installs when you close Storely", rel.version));
                    m.ready = Some((rel.version, p));
                }
                Ok(p) => m.launch_update(&p),
                Err(e) if on_close => m.say(format!("The Storely update didn't download: {e}")),
                Err(e) => {
                    m.quiet();
                    m.tell(format!("The update didn't download: {e}"));
                }
            },
        );
    }

    fn launch_update(&mut self, p: &Path) {
        match updater::install(p, true) {
            Ok(()) => {
                self.ready = None;
                self.quit(); // setup replaces the files, then starts the new version
            }
            Err(e) => self.tell(e.to_string()),
        }
    }

    // --------------------------------------------------------------------------------------------------------- closing

    fn working(&self) -> bool {
        self.queue.active() > 0 || !self.jobs.is_empty()
    }

    /// The window's close button.
    pub fn close_window(&mut self) {
        if !self.working() {
            return self.quit();
        }
        let d = Dialog {
            text: "Downloads or installs are still running. Keep them going in the tray?\n\n\
                   (If you quit, paused downloads carry on where they left off next time.)"
                .into(),
            ok: "Keep going".into(),
            cancel: "Quit now".into(),
            way_out: true,
            ..Default::default()
        };
        self.ask(d, |m, a| {
            if a.ok {
                m.host.hide()
            } else if !a.dismissed {
                m.quit()
            }
        });
    }

    fn ask_quit(&mut self) {
        if !self.working() {
            return self.quit();
        }
        self.host.show();
        self.confirm("Downloads or installs are still running. Quit anyway?", "Quit", Self::quit);
    }

    fn quit(&mut self) {
        self.queue.shutdown();
        let _ = self.engine.catalog.save();
        if let Some((_, p)) = self.ready.take()
            && !win::shutting_down()
            && let Err(e) = updater::install(&p, false)
        {
            log::warn(&format!("the Storely update didn't start: {e}"));
        }
        self.host.quit();
    }

    // ---------------------------------------------------------------------------------------------------------- choices

    /// The options behind a drop-down: (texts, picked one).
    pub fn choices(&self, key: &str) -> (Vec<String>, usize) {
        let list = |o: &[&str], i: usize| (o.iter().map(|s| s.to_string()).collect(), i);
        let keyed = |o: &[(&str, &str)], v: &str| {
            (o.iter().map(|x| x.1.to_string()).collect(), o.iter().position(|x| x.0 == v).unwrap_or(0))
        };
        let s = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        let hours = |i: usize, or: u32| {
            ((0..HOURS).map(|h| format!("{h:02}:00")).collect(), *s.quiet_hours.get(i).unwrap_or(&or) as usize)
        };
        match key {
            "sort" => list(&SORTS, self.sort),
            "dept" => list(&DEPTS, self.search.dept),
            "price" => list(&PRICES, self.search.price),
            "result-sort" => list(&RESULT_SORTS, self.search.sort),
            "parallel" => list(
                &["1 at a time", "2 at a time", "3 at a time", "4 at a time"],
                (s.parallel_downloads.clamp(1, 4) - 1) as usize,
            ),
            "speed" => list(
                &["No speed limit", "2 MB/s", "5 MB/s", "10 MB/s", "20 MB/s"],
                SPEEDS.iter().position(|x| *x == s.speed_limit_mbps as u32).unwrap_or(0),
            ),
            "background-mode" => list(
                &["Only apps I tick (menu > Update automatically)", "All apps"],
                usize::from(s.background_mode == "all"),
            ),
            "quiet-from" => hours(0, 23),
            "quiet-to" => hours(1, 7),
            "theme" => keyed(&THEMES, &s.theme),
            "self-update" => keyed(&SELF_UPDATE, &s.self_update),
            "market" => {
                let all = markets(&s.market);
                (all.iter().map(|(c, n)| format!("{n} ({c})")).collect(), all.iter().position(|m| m.0 == s.market).unwrap_or(0))
            }
            "volume" => {
                let v = self.usable();
                let mine = volumes::preferred_path();
                let names = v.iter().map(|v| format!("{} ({} free)", v.label(), size(v.free)));
                let i = v.iter().position(|v| v.path == mine).map_or(0, |i| i + 1);
                (std::iter::once("Windows' default".to_string()).chain(names).collect(), i)
            }
            _ => (vec![], 0),
        }
    }

    pub fn usable(&self) -> Vec<Volume> {
        match &self.volumes {
            Load::Done(v) => v.iter().filter(|v| v.usable()).cloned().collect(),
            _ => vec![],
        }
    }

    fn pick(&mut self, key: &str, i: usize) {
        if i >= self.choices(key).0.len() {
            return;
        }
        match key {
            "sort" => self.sort = i,
            "dept" => self.search.dept = i,
            "price" => self.search.price = i,
            "result-sort" => self.search.sort = i,
            "parallel" => self.change(|s| s.parallel_downloads = i as u32 + 1),
            "speed" => {
                self.change(|s| s.speed_limit_mbps = SPEEDS[i].into());
                self.with(Settings::apply_speed_limit);
            }
            "background-mode" => self.change(|s| s.background_mode = ["ticked", "all"][i].into()),
            "quiet-from" | "quiet-to" => self.change(|s| {
                s.quiet_hours.resize(2, 7);
                s.quiet_hours[usize::from(key == "quiet-to")] = i as u32;
            }),
            "theme" => self.change(|s| s.theme = THEMES[i].0.into()),
            "self-update" => {
                self.change(|s| s.self_update = SELF_UPDATE[i].0.into());
                if SELF_UPDATE[i].0 == "on_close" {
                    self.get_self_update(true);
                }
            }
            "market" => {
                let code = markets(&self.with(|s| s.market.clone()))[i].0.clone();
                self.change(|s| s.market = code);
                self.say("The new region takes effect the next time Storely opens");
            }
            "volume" => {
                let path = if i == 0 { String::new() } else { self.usable()[i - 1].path.clone() };
                self.run(move || volumes::set_preferred(&path), |m, r| {
                    if let Err(e) = r {
                        m.tell(format!("Couldn't use that drive: {e}"));
                    }
                    m.load_volumes();
                });
            }
            _ => {}
        }
        if matches!(key, "dept" | "price") {
            self.find(false);
        }
    }

    fn toggle(&mut self, key: &str) {
        self.change(|s| {
            let v = match key {
                "auto_unjam" => &mut s.auto_unjam,
                "background_desktop" => &mut s.background_desktop,
                "check_on_start" => &mut s.check_on_start,
                "close_apps" => &mut s.close_apps,
                "keep_rollback" => &mut s.keep_rollback,
                "pause_on_metered" => &mut s.pause_on_metered,
                "pause_on_battery" => &mut s.pause_on_battery,
                "ask_new_permissions" => &mut s.ask_new_permissions,
                "winget" => &mut s.winget,
                "notify" => &mut s.notify,
                "watchdog" => &mut s.watchdog,
                "quiet" => {
                    s.quiet_hours = if s.quiet_hours.len() == 2 { vec![] } else { vec![23, 7] };
                    return;
                }
                _ => return,
            };
            *v = !*v;
        });
        match key {
            "keep_rollback" => self.engine.keep_rollback.store(self.with(|s| s.keep_rollback), Ordering::Relaxed),
            "winget" if !self.with(|s| s.winget) => (self.winget, self.winget_state) = (vec![], WingetState::Unknown),
            _ => {}
        }
    }

    // ----------------------------------------------------------------------------------------------------------- actions

    /// Do what a button, row, menu item or shortcut says. `at` = where it was, for menus.
    pub fn act(&mut self, act: &str, at: (f32, f32)) {
        let (verb, arg) = act.split_once(' ').unwrap_or((act, ""));
        let two = arg.split_once('|').unwrap_or((arg, ""));
        self.menu.clear();
        match verb {
            "" => {}
            "page" => self.go(Page::named(arg)),
            "back" => self.back(),
            "search" => self.do_search(arg),
            "more-results" => self.find(true),
            "filter" => self.filter = arg.into(),
            "rescan" => {
                self.charts.clear();
                self.last_check = self.last_check.max(1); // F5 means "look again", so check for updates too
                self.rescan();
                self.entered();
            }
            "check" => self.check_updates(),
            "chart" => self.go(Page::Chart(two.0.into(), two.1.into())),
            "category" => self.go(Page::Category(arg.into())),
            "product" => self.open_product(two.0, two.1),
            "app" => {
                if let Some(a) = self.find_app(arg) {
                    self.open_app(a);
                }
            }
            "menu" => {
                self.menu_at = at;
                self.app_menu(arg);
            }
            "choose" => {
                let (all, now) = self.choices(arg);
                let item = |(i, t): (usize, String)| MenuItem::new(t, format!("pick {arg}|{i}")).checked(i == now);
                self.menu_at = at;
                self.menu = all.into_iter().enumerate().map(item).collect();
            }
            "pick" => self.pick(two.0, two.1.parse().unwrap_or(usize::MAX)),
            "toggle" => self.toggle(arg),
            "primary" => self.primary(arg),
            "launch" => {
                if let Some(a) = self.engine.app(arg) {
                    self.launch(&a);
                }
            }
            "update" => {
                if let Some(a) = self.find_app(arg) {
                    self.start_update(a, false);
                }
            }
            "update-all" => self.update_all(),
            "update-others" => self.update_others(),
            "winget" => {
                if let Some(u) = self.winget.iter().find(|u| u.id == arg) {
                    self.queue.add_winget(u);
                }
            }
            "framework" => {
                if let Some((h, p)) = self.frameworks.iter().find(|(h, _)| format!("{}|{}", h.name, h.arch) == arg) {
                    self.queue.add_framework(h, p);
                }
            }
            "desk" => self.get_desktop(arg),
            "retry-all" | "fix-all" => {
                let failed: Vec<App> = self.engine.apps().into_iter().filter(|a| self.failures.contains_key(&a.family)).collect();
                if verb == "fix-all" {
                    return self.fix_everything(failed);
                }
                failed.into_iter().for_each(|a| self.start_update(a, true));
            }
            "unjam-all" => self.fix_everything(vec![]),
            "unjam" => self.fix_stuck(arg, false),
            "deep" => self.fix_stuck(arg, true),
            "error" => {
                if let Some((short, full)) = self.failures.get(arg).cloned() {
                    let more = if short.contains(full.trim()) { String::new() } else { format!("\n\nDetails:\n{full}") };
                    let t = self.find_app(arg).map(|a| a.title()).unwrap_or_default();
                    self.tell(format!("{t}\n\n{short}{more}"));
                }
            }
            "dismiss" => {
                self.failures.remove(arg);
            }
            "hold" => {
                let same = self.with(|s| s.holds.get(two.0).is_some_and(|h| h == two.1));
                self.set_hold(two.0, if same { "" } else { two.1 });
            }
            "release" => self.set_hold(arg, ""),
            "auto" => self.change(|s| match s.auto_update.iter().position(|f| f == arg) {
                Some(i) => drop(s.auto_update.remove(i)),
                None => s.auto_update.push(arg.into()),
            }),
            "older" => self.pick_version(arg),
            "offline" => self.save_offline(arg),
            "move" => self.move_app(arg),
            "repair" => self.simple(arg, "Repair", |e, i| deploy(e, || winapps::repair(i))),
            "reset" | "uninstall" => {
                let Some(a) = self.engine.app(arg) else { return };
                let (t, f) = (a.title(), a.family);
                if verb == "reset" {
                    let q = format!("Reset {t}? This deletes the app's data and sign-ins.");
                    return self.confirm(q, "Reset", move |m| m.simple(&f, "Reset", |e, i| deploy(e, || winapps::reset(i))));
                }
                self.confirm(format!("Uninstall {t}?"), "Uninstall", move |m| {
                    m.simple(&f, "Uninstall", |e, i| {
                        let r = deploy(e, || winapps::uninstall(i))?;
                        e.removed(&i.family);
                        Ok(r)
                    })
                });
            }
            "rollback" => {
                let Some(a) = self.engine.app(arg) else { return };
                self.job(a, "Roll back", |e, a, _, _| Ok(format!("Roll back done ({})", e.rollback(a)?)));
            }
            "copy" => win::copy_text(arg),
            "shot" => self.view_shot(arg.parse().unwrap_or(usize::MAX)),
            "shot-next" => self.view_shot(self.viewer.map_or(usize::MAX, |i| i + 1)),
            "shot-prev" => self.view_shot(self.viewer.and_then(|i| i.checked_sub(1)).unwrap_or(usize::MAX)),
            "shot-close" => self.viewer = None,
            "more-text" => {
                if let Some(d) = &mut self.detail {
                    d.more = !d.more;
                }
            }
            "url" => {
                // publisher-supplied: web links only
                if arg.starts_with("https://") || arg.starts_with("http://") {
                    win::open(arg);
                }
            }
            "wish" => self.toggle_wish(arg),
            "q-pause" => self.queue.pause(arg),
            "q-resume" => self.queue.resume(arg),
            "q-cancel" => self.queue.cancel(arg),
            "q-up" => self.queue.shift(arg, -1),
            "q-top" => self.queue.to_top(arg),
            "q-approve" => self.queue.approve(arg),
            "pause-all" => self.queue.pause_all(),
            "resume-all" => self.queue.resume_all(),
            "clear-finished" => self.queue.clear_finished(),
            "health" => self.check_health(),
            "store-cancel" => {
                let f = arg.to_string();
                self.run(move || if f.is_empty() { storequeue::cancel_all() } else { storequeue::cancel(&f) }, |m, _| m.check_health());
            }
            "store-auto" => {
                let on = arg == "on";
                self.run(move || admin::store_auto_updates(on), |m, r| {
                    if !r.ok {
                        m.tell(r.problem("that didn't work"));
                    }
                });
            }
            "selftest" => {
                self.selftest = Some(Load::Busy);
                let market = self.with(|s| s.market.clone());
                self.run(move || health::selftest(&market), |m, r| m.selftest = Some(Load::Done(r)));
            }
            "tech" => self.tech = !self.tech,
            "extras" => self.extras_open = !self.extras_open,
            "extra" => {
                if !self.extras.remove(arg) {
                    self.extras.insert(arg.into());
                }
            }
            "extras-remove" => self.remove_extras(),
            "put-back" => {
                let (e, id) = (self.engine.clone(), arg.to_string());
                self.run(move || e.catalog.product(&id, false).map(|p| e.app_for_product(p)), |m, r| match r {
                    Ok(a) => {
                        m.queue.add_store(&a, false, "");
                        m.go(Page::Downloads);
                    }
                    Err(e) => m.tell(format!("Couldn't find it in the Store: {e}")),
                });
            }
            "forget" => debloat::forget(arg),
            "clear-cache" => {
                let k = arg.to_string();
                self.run(move || records::clear_cache(&k), |m, n| {
                    m.say(format!("Freed {}", size(n)));
                    if m.page == Page::Health {
                        m.entered();
                    }
                });
            }
            "leftovers" => self.run(admin::cleanup, |m, r| {
                m.tell(if r.ok {
                    format!("Freed {} ({} still in use)", size(r.freed), size(r.left))
                } else {
                    format!("Clean-up didn't finish: {}", r.problem("no reason given"))
                })
            }),
            "background" => {
                let on = arg == "on";
                self.run(move || if on { background::register() } else { background::unregister() }, |m, r| {
                    if let Err(e) = r {
                        m.tell(format!("Couldn't change background updates: {e}"));
                    }
                    if m.page == Page::Settings {
                        m.entered();
                    }
                });
            }
            "volume-default" => {
                let d = arg.to_string();
                self.run(move || volumes::add_and_set_default(&d), |m, r| {
                    m.tell(r.unwrap_or_else(|e| e.to_string()));
                    m.load_volumes();
                });
            }
            "data-folder" => win::open(&DATA_DIR.to_string_lossy()),
            "licences" => win::open(&ROOT.join("THIRD-PARTY-NOTICES.txt").to_string_lossy()),
            "link-settings" => win::open("ms-settings:defaultapps?registeredAppMachine=Storely"),
            "export" => self.export_list(),
            "import" => self.import_list(),
            "folder" => self.install_folder(),
            "self-check" => self.check_self_update(true),
            "self-now" => self.get_self_update(false),
            "self-close" => self.get_self_update(true),
            "self-cancel" => self.ready = None,
            "self-skip" => {
                if let Some(r) = self.release.take() {
                    self.change(|s| s.skipped_update = r.version);
                    self.ready = None;
                }
            }
            "show" => self.host.show(),
            "show-downloads" => {
                self.host.show();
                self.go(Page::Downloads);
            }
            "quit" => self.ask_quit(),
            _ => log::warn(&format!("unknown action {verb:?}")),
        }
    }
}

fn deploy(e: &Engine, f: impl FnOnce() -> std::result::Result<(), String>) -> Result<String> {
    e.exclusive(f)?.map(|()| String::new()).map_err(Error::Msg)
}

pub fn is_open(a: &App) -> bool {
    a.installed.as_ref().is_some_and(|i| win::running(&i.location))
}

/// Every region we know plus the one in use, by name.
fn markets(now: &str) -> Vec<(String, String)> {
    let mut all: Vec<(String, String)> = win::MARKETS.iter().map(|(c, n)| (c.to_string(), n.to_string())).collect();
    if !all.iter().any(|m| m.0 == now) {
        all.insert(0, (now.into(), now.into()));
    }
    all
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::engine::tests::{file, inst};
    use std::sync::mpsc::{Receiver, channel};

    #[derive(Default)]
    pub struct Seen {
        pub shown: bool,
        pub hidden: bool,
        pub quit: bool,
    }

    struct Fake(Arc<Mutex<Seen>>);
    impl Host for Fake {
        fn show(&self) {
            self.0.lock().unwrap().shown = true
        }
        fn hide(&self) {
            self.0.lock().unwrap().hidden = true
        }
        fn quit(&self) {
            self.0.lock().unwrap().quit = true
        }
        fn visible(&self) -> bool {
            true
        }
        fn active(&self) -> bool {
            true
        }
    }

    pub fn product(id: &str, title: &str) -> Arc<Product> {
        Arc::new(Product {
            product_id: id.into(),
            title: title.into(),
            publisher: "Maker".into(),
            wu_category: Some("c".into()),
            ..Default::default()
        })
    }

    pub fn app(name: &str, from: &str, to: &str) -> App {
        let latest = file(name, to, "msix", "");
        App {
            family: format!("{name}_8wekyb3d8bbwe"),
            installed: Some(inst(name, from)),
            product: Some(product("9WZDNCRFJBMP", &format!("{name} title"))),
            entries: vec![winapps::AppEntry { app_id: "App".into(), ..Default::default() }],
            pool: Arc::new(vec![latest.clone()]),
            latest: Some(latest),
            ..Default::default()
        }
    }

    /// A window's worth of state with nothing real behind it: no scan, and the queue never starts.
    pub fn main_with(apps: Vec<App>) -> (Main, Receiver<Task>, Arc<Mutex<Seen>>) {
        let (tx, rx) = channel::<Task>();
        let seen = Arc::new(Mutex::new(Seen::default()));
        let s = Settings { market: "GB".into(), notify: false, ..Default::default() };
        let post: Post = Arc::new(move |t| {
            let _ = tx.send(t);
        });
        let mut m = Main::new(s, post, Box::new(Fake(seen.clone())));
        m.engine.put(apps);
        m.scanned = true;
        (m, rx, seen)
    }

    fn answer(m: &mut Main, ok: bool) {
        assert!(m.dialog().is_some(), "a question was expected");
        m.answer(Answer { ok, ..Default::default() });
    }

    #[test]
    fn update_all_queues_exactly_what_the_number_says() {
        let (mut m, _rx, _) = main_with(vec![app("A", "1.0.0.0", "2.0.0.0"), app("B", "1.0.0.0", "1.0.0.0")]);
        m.winget = vec![Upgrade { name: "Z".into(), id: "Z.Z".into(), ..Default::default() }];
        let fw = Installed { is_framework: true, ..inst("VCLibs", "14.0.0.0") };
        m.frameworks = vec![(fw, file("VCLibs", "14.1.0.0", "appx", ""))];
        assert_eq!(m.counts(), (2, 1));
        m.act("update-all", (0.0, 0.0));
        let keys: Vec<String> = m.queue.items().into_iter().filter(|i| !i.state.finished()).map(|i| i.key).collect();
        assert_eq!(keys, ["A_8wekyb3d8bbwe".to_string(), format!("VCLibs|{}", crate::fe3::ARCH)]);
        assert_eq!(m.page, Page::Downloads);
        m.act("update-others", (0.0, 0.0));
        answer(&mut m, false);
        assert_eq!(m.queue.pending(), 2, "other programs only after a yes");
        m.act("update-others", (0.0, 0.0));
        answer(&mut m, true);
        assert_eq!(m.queue.pending(), 3);
    }

    #[test]
    fn going_back() {
        let (mut m, _rx, _) = main_with(vec![]);
        for p in ["page updates", "page library", "category Music", "category Music"] {
            m.act(p, (0.0, 0.0));
        }
        assert_eq!(m.page, Page::Category("Music".into()));
        m.act("back", (0.0, 0.0));
        assert_eq!(m.page, Page::Library);
        m.act("back", (0.0, 0.0));
        m.act("back", (0.0, 0.0));
        assert!(m.page == Page::Home && !m.can_go_back());
        m.act("back", (0.0, 0.0));
        assert_eq!(m.page, Page::Home);
    }

    #[test]
    fn holds_from_the_menu() {
        let (mut m, _rx, _) = main_with(vec![app("A", "1.0.0.0", "2.0.0.0")]);
        let f = "A_8wekyb3d8bbwe";
        m.act(&format!("hold {f}|2.0.0.0"), (0.0, 0.0));
        assert_eq!(m.counts().0, 0);
        m.act(&format!("menu {f}"), (5.0, 6.0));
        assert_eq!(m.menu_at, (5.0, 6.0));
        assert!(m.menu.iter().any(|i| i.checked && i.text == "Skip version 2.0.0.0"));
        m.act(&format!("release {f}"), (0.0, 0.0));
        assert!(m.counts().0 == 1 && m.menu.is_empty());
    }

    #[test]
    fn only_a_newer_version_can_be_skipped() {
        let (mut m, _rx, _) = main_with(vec![app("A", "3.0.0.0", "2.0.0.0")]);
        m.act("menu A_8wekyb3d8bbwe", (0.0, 0.0));
        assert!(!m.menu.is_empty() && !m.menu.iter().any(|i| i.text.starts_with("Skip version")));
    }

    #[test]
    fn enter_cancels_a_question_that_loses_something() {
        let (mut m, _rx, _) = main_with(vec![app("A", "1.0.0.0", "2.0.0.0")]);
        m.act("reset A_8wekyb3d8bbwe", (0.0, 0.0));
        assert!(m.dialog().is_some_and(|d| d.danger));
        m.answer(Answer::default());
        assert!(m.dialog().is_none());
    }

    #[test]
    fn destructive_actions_ask_first() {
        let (mut m, _rx, _) = main_with(vec![app("A", "1.0.0.0", "1.0.0.0")]);
        for a in ["reset", "uninstall"] {
            m.act(&format!("{a} A_8wekyb3d8bbwe"), (0.0, 0.0));
            assert!(m.jobs.is_empty(), "{a}");
            answer(&mut m, false);
            assert!(m.jobs.is_empty() && m.dialog().is_none(), "{a}");
        }
        m.act("extra Microsoft.BingNews_8wekyb3d8bbwe", (0.0, 0.0));
        m.act("extras-remove", (0.0, 0.0));
        assert!(m.dialog().unwrap().text.contains("Microsoft News"));
        answer(&mut m, false);
        assert_eq!(m.extras.len(), 1);
    }

    #[test]
    fn choices_and_toggles_are_saved() {
        let (mut m, _rx, _) = main_with(vec![]);
        m.act("choose parallel", (0.0, 0.0));
        assert!(m.menu.len() == 4 && m.menu[1].checked);
        let a = m.menu[3].act.clone();
        m.act(&a, (0.0, 0.0));
        assert_eq!(m.with(|s| s.parallel_downloads), 4);
        m.act("pick parallel|99", (0.0, 0.0));
        m.act("pick parallel|x", (0.0, 0.0));
        assert_eq!(m.with(|s| s.parallel_downloads), 4);
        m.act("toggle quiet", (0.0, 0.0));
        m.act("pick quiet-to|6", (0.0, 0.0));
        assert_eq!(m.with(|s| s.quiet_hours.clone()), [23, 6]);
        m.act("toggle keep_rollback", (0.0, 0.0));
        assert!(m.engine.keep_rollback.load(Ordering::Relaxed));
        m.act("toggle nonsense", (0.0, 0.0));
        let gb = m.choices("market");
        assert_eq!(gb.0[gb.1], "United Kingdom (GB)");
    }

    #[test]
    fn update_all_can_be_cancelled_when_apps_are_open() {
        let mut open = app("A", "1.0.0.0", "2.0.0.0");
        let here = std::env::current_exe().unwrap().parent().unwrap().to_string_lossy().into_owned();
        open.installed.as_mut().unwrap().location = here;
        let (mut m, _rx, _) = main_with(vec![open, app("B", "1.0.0.0", "2.0.0.0")]);
        m.act("update-all", (0.0, 0.0));
        assert!(m.dialog().is_some_and(|d| d.text.starts_with("These are open: A title") && d.way_out));
        m.answer(Answer { dismissed: true, ..Default::default() });
        assert!(m.dialog().is_none() && m.queue.pending() == 0, "Cancel updates nothing");
        m.act("update-all", (0.0, 0.0));
        answer(&mut m, false);
        assert_eq!(m.queue.pending(), 1, "the rest = only the one that is not open");
    }

    #[test]
    fn closing_while_working_asks() {
        let (mut m, _rx, seen) = main_with(vec![]);
        let cancel = Arc::new(AtomicBool::new(false));
        m.jobs.insert("x".into(), Job { msg: String::new(), done: 0, total: 0, cancel });
        m.close_window();
        assert!(m.dialog().is_some_and(|d| d.way_out));
        m.answer(Answer { dismissed: true, ..Default::default() });
        assert!(!seen.lock().unwrap().quit && !seen.lock().unwrap().hidden);
        m.close_window();
        answer(&mut m, true);
        assert!(seen.lock().unwrap().hidden && !seen.lock().unwrap().quit);
        m.jobs.clear();
        m.close_window();
        assert!(seen.lock().unwrap().quit);
    }

    #[test]
    fn a_forged_update_all_link_does_nothing() {
        let (mut m, _rx, seen) = main_with(vec![app("A", "1.0.0.0", "2.0.0.0")]);
        m.last_check = 1;
        m.open_link("storely://update-all?token=guess");
        assert!(m.queue.pending() == 0 && m.page == Page::Updates && seen.lock().unwrap().shown);
        let link = win::action_link("update-all");
        m.open_link(&link);
        assert_eq!(m.queue.pending(), 1);
        m.queue.items().iter().for_each(|i| m.queue.cancel(&i.id));
        m.open_link(&link);
        assert_eq!(m.queue.pending(), 0, "works once");
    }

    #[test]
    fn older_version_offers_to_hold() {
        let (mut m, _rx, _) = main_with(vec![app("A", "2.0.0.0", "2.0.0.0")]);
        let a = m.engine.app("A_8wekyb3d8bbwe").unwrap();
        m.install_version(a.clone(), file("A", "2.0.0.0", "msix", ""));
        assert_eq!(m.queue.pending(), 0, "already installed");
        m.install_version(a, file("A", "1.0.0.0", "msix", ""));
        assert_eq!(m.queue.items()[0].version, "1.0.0.0");
        answer(&mut m, true);
        assert_eq!(m.with(|s| s.holds["A_8wekyb3d8bbwe"].clone()), "all");
    }

    #[test]
    fn failures_show_and_clear() {
        let (mut m, _rx, _) = main_with(vec![app("A", "1.0.0.0", "2.0.0.0")]);
        let f = "A_8wekyb3d8bbwe".to_string();
        let i = Item { key: f.clone(), title: "A".into(), state: State::Failed, result: "0x80073D02 x".into(), ..Default::default() };
        m.on_finished(i.clone());
        assert!(m.is_stuck(&f));
        m.act(&format!("error {f}"), (0.0, 0.0));
        assert!(m.dialog().unwrap().text.contains("0x80073D02"));
        answer(&mut m, true);
        m.on_finished(Item { state: State::Done, ..i });
        assert!(!m.is_stuck(&f));
    }

    #[test]
    fn importing_a_list_skips_what_is_here() {
        let (mut m, _rx, _) = main_with(vec![app("A", "1.0.0.0", "1.0.0.0")]);
        m.offer_import(&json!({"apps": [{"family": "A_8wekyb3d8bbwe", "product_id": "9A", "title": "A"}]}));
        assert!(m.dialog().unwrap().text.contains("already installed"));
        answer(&mut m, true);
        m.offer_import(&json!({"apps": [{"family": "B_x", "product_id": "9B", "title": "Bee"}, {"title": "no id"}, 5], "desktop": "?"}));
        assert!(m.dialog().unwrap().text.starts_with("Install 1 Store app and 0 desktop apps"));
    }

    #[test]
    fn retries_wait_until_the_installer_is_cleared() {
        let (mut m, _rx, _) = main_with(vec![app("A", "1.0.0.0", "2.0.0.0")]);
        m.after_fix = vec![m.engine.app("A_8wekyb3d8bbwe").unwrap()];
        assert_eq!(m.queue.pending(), 0);
        m.job_done("", "Windows' installer", "Unjam", Ok("cleared".into()));
        assert!(m.queue.pending() == 1 && m.dialog().unwrap().text == "cleared");
    }

    #[test]
    fn a_result_for_a_page_left_meanwhile_is_dropped() {
        let (mut m, _rx, _) = main_with(vec![app("A", "1.0.0.0", "2.0.0.0")]);
        m.act("app A_8wekyb3d8bbwe", (0.0, 0.0));
        m.on_detail("other", |_| panic!("not this page"));
        let mut hit = false;
        m.on_detail("9WZDNCRFJBMP", |_| hit = true);
        assert!(hit);
    }
}
