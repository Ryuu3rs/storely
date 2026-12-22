//! The Storely window: draws what `pages` describes and passes clicks to `app`.
#![cfg_attr(not(test), windows_subsystem = "windows")]

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use slint::{Color, ComponentHandle, Image, Model, ModelRc, SharedPixelBuffer, Timer, VecModel, Weak};
use storely::app::{Host, Main, Page, Post};
use storely::pics::{self, Fit, Pixels, Style};
use storely::view::{self, Answer};
use storely::{background, helper, links, log, paths, settings, win};
use tray_icon::menu::{Menu, MenuEvent, MenuItem as TrayItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
use windows::core::HSTRING;

mod ui {
    slint::include_modules!();
}

const LOGO: &[u8] = include_bytes!("../assets/icon.ico");

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // the log is in the user's own folder: nothing running as admin or SYSTEM may write there
    if !matches!(args.first().map(String::as_str), Some("--elevated" | "--system-task")) {
        log::install_crash_handler();
    }
    let rest = args.get(1..).unwrap_or_default();
    let code = match args.first().map(String::as_str) {
        Some("--elevated") => helper::elevated_main(rest),
        Some("--system-task") => helper::system_main(rest),
        Some("--auto") => {
            background::run(&settings::load());
            0
        }
        Some("--enable-background") => match background::register() {
            Ok(()) => 0,
            Err(e) => {
                log::error(&format!("couldn't turn on background updates: {e}"));
                1
            }
        },
        // the build asks: does this copy start at all?
        Some("--import-check") => i32::from(decode_logo().is_none()),
        _ => window(&args).map_or_else(
            |e| {
                log::error(&format!("the window didn't open: {e}"));
                1
            },
            |()| 0,
        ),
    };
    std::process::exit(code);
}

fn is_link(a: &str) -> bool {
    let a = a.to_ascii_lowercase();
    a.starts_with("ms-windows-store:") || a.starts_with("storely:")
}

fn window(args: &[String]) -> Result<(), slint::PlatformError> {
    let link = args.iter().find(|a| is_link(a)).cloned();
    if links::hand_over(link.as_deref().unwrap_or("show")) {
        return Ok(());
    }
    win::keep_com();
    let _ = unsafe { SetCurrentProcessExplicitAppUserModelID(&HSTRING::from(paths::APP_ID)) };

    let s = settings::load();
    let w = ui::MainWindow::new()?;
    let theme = w.global::<ui::Theme>();
    let fluent = paths::SYSTEM32.with_file_name("Fonts").join("SegoeIcons.ttf").exists();
    theme.set_icons(if fluent { "Segoe Fluent Icons" } else { "Segoe MDL2 Assets" }.into());
    let logo = decode_logo();
    if let Some((px, n)) = &logo {
        w.set_logo(Image::from_rgba8(SharedPixelBuffer::clone_from_slice(px, *n, *n)));
    }

    let post: Post = Arc::new(|task| {
        let _ = slint::invoke_from_event_loop(move || {
            with(move |s| {
                task(&mut s.app);
                s.soon();
            })
        });
    });
    let app = Main::new(s, post, Box::new(Window(w.as_weak())));
    let shell = Shell::new(app, w.clone_strong());
    SHELL.with(|c| *c.borrow_mut() = Some(shell));

    w.global::<ui::Ui>().on_act(|act, x, y| {
        let act = act.to_string();
        with(move |s| {
            s.app.act(&act, (x, y));
            s.sync();
        })
    });
    w.on_answered(|ok, dismissed, index, checked| {
        with(move |s| {
            s.app.answer(Answer { ok, dismissed, index: index.max(0) as usize, checked });
            s.sync();
        })
    });
    w.on_viewer_size(|w, h| {
        with(move |s| {
            let k = s.win.window().scale_factor();
            s.viewer.size((w * k).round() as u32, (h * k).round() as u32);
        })
    });
    w.window().on_close_requested(|| {
        with(|s| {
            s.app.close_window();
            s.sync();
        });
        slint::CloseRequestResponse::KeepWindowShown
    });
    links::listen(|m| {
        let _ = slint::invoke_from_event_loop(move || {
            with(move |s| {
                s.app.open_link(&m);
                s.sync();
            })
        });
    });
    with(|s| s.sync());
    if let Some((x, y, width, height)) = win::place((1360, 900)) {
        w.window().set_position(slint::PhysicalPosition::new(x, y));
        w.window().set_size(slint::PhysicalSize::new(width, height));
    }
    w.show()?;
    Timer::single_shot(Duration::ZERO, move || {
        with(move |s| {
            s.tray = tray(logo);
            s.app.start();
            if let Some(l) = link {
                s.app.open_link(&l);
            }
            s.sync();
        })
    });
    let r = slint::run_event_loop_until_quit();
    // drop the tray icon now, or a ghost of it stays until the mouse passes over it
    SHELL.with(|c| c.borrow_mut().take());
    r
}

fn decode_logo() -> Option<(Vec<u8>, u32)> {
    let i = image::load_from_memory(LOGO).ok()?.resize_exact(64, 64, image::imageops::FilterType::Triangle).into_rgba8();
    let n = i.width();
    Some((i.into_raw(), n))
}

fn tray(logo: Option<(Vec<u8>, u32)>) -> Option<TrayIcon> {
    let (px, n) = logo?;
    let m = Menu::new();
    let item = |act: &str, text: &str| TrayItem::with_id(act, text, true, None);
    let line = PredefinedMenuItem::separator();
    m.append_items(&[
        &item("show", "Open Storely"),
        &item("check", "Check for updates"),
        &item("update-all", "Update all"),
        &item("show-downloads", "Downloads"),
        &line,
        &item("quit", "Quit"),
    ])
    .ok()?;
    let run = |act: String| {
        let _ = slint::invoke_from_event_loop(move || {
            with(move |s| {
                s.app.act(&act, (0.0, 0.0));
                s.sync();
            })
        });
    };
    MenuEvent::set_event_handler(Some(move |e: MenuEvent| run(e.id.0)));
    TrayIconEvent::set_event_handler(Some(move |e| {
        if matches!(e, TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. }) {
            run("show".into());
        }
    }));
    let icon = tray_icon::Icon::from_rgba(px, n, n).ok()?;
    let t = TrayIconBuilder::new().with_icon(icon).with_menu(Box::new(m)).with_menu_on_left_click(false).with_tooltip("Storely");
    t.build().inspect_err(|e| log::warn(&format!("no tray icon: {e}"))).ok()
}

struct Window(Weak<ui::MainWindow>);

impl Host for Window {
    fn show(&self) {
        if let Some(w) = self.0.upgrade() {
            let _ = w.show();
            w.window().set_minimized(false);
            win::to_front(paths::APP_NAME);
        }
    }

    fn hide(&self) {
        if let Some(w) = self.0.upgrade() {
            let _ = w.hide();
        }
    }

    fn quit(&self) {
        let _ = slint::quit_event_loop();
    }

    fn visible(&self) -> bool {
        self.0.upgrade().is_some_and(|w| w.window().is_visible() && !w.window().is_minimized())
    }

    fn active(&self) -> bool {
        self.visible() && win::in_front()
    }
}

// ------------------------------------------------------------------------------------------------- keeping it in sync

thread_local! {
    static SHELL: RefCell<Option<Shell>> = const { RefCell::new(None) };
}

/// Use the app from the window's thread. If it's in use right now (a click while it was showing a window), do it next.
fn with(f: impl FnOnce(&mut Shell) + 'static) {
    SHELL.with(|c| match c.try_borrow_mut() {
        Ok(mut s) => {
            if let Some(s) = s.as_mut() {
                f(s)
            }
        }
        Err(_) => Timer::single_shot(Duration::from_millis(1), move || with(f)),
    });
}

/// Between screenshots.
const GAP: f32 = 12.0;

/// What a row on screen shows now, with its own lists of buttons and tiles so an update changes them in place (a button
/// replaced while the mouse is down on it would lose the click).
struct Row {
    now: view::Block,
    pics: Vec<bool>,
    buttons: Rc<VecModel<ui::Btn>>,
    tiles: Rc<VecModel<ui::Tile>>,
}

fn is_dark(theme: &str) -> bool {
    match theme {
        "dark" => true,
        "light" => false,
        _ => win::dark_theme(),
    }
}

struct Shell {
    app: Main,
    theme: String,
    win: ui::MainWindow,
    tray: Option<TrayIcon>,
    tray_tip: String,
    due: bool,
    visit: u64,
    rows: Vec<Row>,
    blocks: Rc<VecModel<ui::Block>>,
    menu: Vec<view::MenuItem>,
    dialog: Option<view::Dialog>,
    pics: Pics,
    viewer: Viewer,
}

impl Shell {
    fn new(app: Main, win: ui::MainWindow) -> Self {
        let blocks = Rc::new(VecModel::default());
        win.set_blocks(blocks.clone().into());
        let viewer = Viewer::default();
        win.set_viewer(viewer.shown.clone().into());
        Shell {
            app,
            theme: String::new(),
            win,
            tray: None,
            tray_tip: String::new(),
            due: false,
            visit: 0,
            rows: vec![],
            blocks,
            menu: vec![],
            dialog: None,
            pics: Pics::new(),
            viewer,
        }
    }

    /// Many results can arrive together: draw once for all of them.
    fn soon(&mut self) {
        if !std::mem::replace(&mut self.due, true) {
            Timer::single_shot(Duration::from_millis(15), || with(|s| s.sync()));
        }
    }

    fn sync(&mut self) {
        self.due = false;
        let tip = self.app.tray_tip();
        if tip != self.tray_tip
            && let Some(t) = &self.tray
        {
            let _ = t.set_tooltip(Some(&tip));
            self.tray_tip = tip;
        }
        let w = self.win.clone_strong();
        if self.tray.is_some() && !w.window().is_visible() {
            return;
        }
        let theme = self.app.theme();
        if theme != self.theme {
            let dark = is_dark(&theme);
            self.theme = theme;
            w.global::<ui::Theme>().set_dark(dark);
            w.invoke_apply_theme();
            self.pics.set_dark(dark);
        }
        let (n, others) = self.app.counts();
        w.set_updates((n + others) as i32);
        w.set_downloads(self.app.queue.pending() as i32);
        w.set_page(self.app.page.key().into());
        w.set_can_go_back(self.app.can_go_back());
        w.set_status(self.app.status.as_str().into());
        let (chip, good) = self.app.chip();
        w.set_chip(chip.into());
        w.set_chip_good(good);

        let blocks = self.app.blocks();
        if self.app.visit != self.visit {
            self.visit = self.app.visit;
            self.pics.tidy();
            self.rows.clear();
            self.blocks = Rc::new(VecModel::default());
            w.set_blocks(self.blocks.clone().into());
            w.invoke_to_top();
            w.global::<ui::Ui>().set_tip("".into());
            if self.app.page == Page::Search {
                w.set_search_text(self.app.search.query.as_str().into());
            }
        }
        let scale = w.window().scale_factor();
        let keep = blocks.len();
        for (i, b) in blocks.into_iter().enumerate() {
            self.row(i, b, scale);
        }
        while self.rows.len() > keep {
            self.rows.pop();
            self.blocks.remove(self.rows.len());
        }

        if self.app.menu != self.menu {
            self.menu = self.app.menu.clone();
            let (x, y) = self.app.menu_at;
            w.set_menu_x(x);
            w.set_menu_y(y);
            let items: Vec<_> = self.menu.iter().map(menu_item).collect();
            w.set_menu(ModelRc::new(VecModel::from(items)));
        }
        if self.app.dialog() != self.dialog.as_ref() {
            self.dialog = self.app.dialog().cloned();
            let d: Vec<_> = self.dialog.iter().map(dialog).collect();
            w.set_dialogs(ModelRc::new(VecModel::from(d)));
        }
        if self.app.viewer != self.viewer.at {
            let shots = self.app.shots();
            match self.app.viewer.filter(|i| *i < shots.len()) {
                Some(i) => {
                    let title = self.app.detail.as_ref().and_then(|d| d.product.as_ref()).map(|p| p.title.clone());
                    // what the page already has, until the real one is here
                    let small = self.pics.any(&shots[i].0);
                    self.viewer.open(i, &shots, &title.unwrap_or_default(), small);
                }
                None => self.viewer.close(),
            }
        }
        w.global::<ui::Ui>().set_modal(!self.menu.is_empty() || self.dialog.is_some() || self.app.viewer.is_some());
    }

    fn row(&mut self, i: usize, b: view::Block, scale: f32) {
        let size = |dip: f32| (dip * scale).round() as u32;
        let square =
            |dip: f32| Fit { w: size(dip), h: size(dip), round: size((dip / 8.0).max(6.0)).max(1), style: Style::Icon };
        let own = square(if b.kind == view::Kind::App { 112.0 } else { 40.0 });
        let tile = |t: &view::Tile| match b.kind {
            view::Kind::Shots => Fit { w: size(t.wide), h: size(view::SHOT_H), round: size(8.0), style: Style::Shot },
            view::Kind::App => Fit { w: size(view::ART.0), h: size(view::ART.1), round: size(9.0), style: Style::Art },
            _ => square(84.0),
        };
        let mut pics = Vec::with_capacity(1 + b.tiles.len());
        let has_pic = matches!(b.kind, view::Kind::Row | view::Kind::App);
        pics.push(has_pic && self.pics.want(&b.pic, own));
        if !matches!(b.kind, view::Kind::Chips) {
            pics.extend(b.tiles.iter().map(|t| self.pics.want(&t.pic, tile(t))));
        }
        if self.rows.get(i).is_some_and(|r| r.now == b && r.pics == pics) {
            return;
        }
        // a different kind of row: start afresh rather than morph one into the other
        if self.rows.get(i).is_some_and(|r| r.now.kind != b.kind) {
            self.rows[i].buttons = Rc::default();
            self.rows[i].tiles = Rc::default();
        }
        let (buttons, tiles, old) = match self.rows.get(i) {
            Some(r) => (r.buttons.clone(), r.tiles.clone(), Some((&r.now, &r.pics))),
            None => (Rc::default(), Rc::default(), None),
        };
        update(&buttons, b.buttons.len(), |k| b.buttons.get(k) != old.and_then(|o| o.0.buttons.get(k)), |k| btn(&b.buttons[k]));
        let changed = |k: usize| {
            b.tiles.get(k) != old.and_then(|o| o.0.tiles.get(k)) || pics.get(k + 1) != old.and_then(|o| o.1.get(k + 1))
        };
        update(&tiles, b.tiles.len(), changed, |k| {
            let t = &b.tiles[k];
            ui::Tile {
                act: t.act.as_str().into(),
                title: t.title.as_str().into(),
                sub: t.sub.as_str().into(),
                rating: t.rating.as_str().into(),
                badge: t.badge.as_str().into(),
                tone: tone(t.tone),
                pic: self.pics.get(&t.pic, tile(t)),
                at: b.tiles[..k].iter().map(|t| t.wide + GAP).sum(),
                wide: t.wide,
            }
        });
        let data = ui::Block {
            kind: kind(b.kind),
            text: b.text.as_str().into(),
            sub: b.sub.as_str().into(),
            status: b.status.as_str().into(),
            tone: tone(b.tone),
            tip: b.tip.as_str().into(),
            pic: if has_pic { self.pics.get(&b.pic, own) } else { Default::default() },
            progress: b.progress.unwrap_or(-1.0),
            checked: b.checked,
            act: b.act.as_str().into(),
            buttons: buttons.clone().into(),
            tiles: tiles.clone().into(),
            extent: b.tiles.iter().map(|t| t.wide + GAP).sum::<f32>() - GAP,
        };
        let row = Row { now: b, pics, buttons, tiles };
        if i < self.rows.len() {
            self.rows[i] = row;
            self.blocks.set_row_data(i, data);
        } else {
            self.rows.push(row);
            self.blocks.push(data);
        }
    }
}

/// Make `m` have `n` entries, touching only those that changed.
fn update<T: Clone + 'static>(m: &VecModel<T>, n: usize, changed: impl Fn(usize) -> bool, make: impl Fn(usize) -> T) {
    while m.row_count() > n {
        m.remove(m.row_count() - 1);
    }
    for k in 0..n {
        if k >= m.row_count() {
            m.push(make(k));
        } else if changed(k) {
            m.set_row_data(k, make(k));
        }
    }
}

fn glyph(name: &str) -> &'static str {
    match name {
        "" => "",
        "refresh" => "\u{e72c}",
        "close" => "\u{e711}",
        "delete" => "\u{e74d}",
        "open" => "\u{e8a7}",
        "unjam" => "\u{ea80}",
        "download" => "\u{e896}",
        "shield" => "\u{ea18}",
        "more" => "\u{e712}",
        "up" => "\u{e74a}",
        "top" => "\u{e898}",
        "pause" => "\u{e769}",
        "play" => "\u{e768}",
        "down" => "\u{e70d}",
        "star" => "\u{e735}",
        "star-off" => "\u{e734}",
        _ => "\u{e946}",
    }
}

fn btn(b: &view::Btn) -> ui::Btn {
    ui::Btn {
        text: b.text.as_str().into(),
        icon: glyph(b.icon).into(),
        act: b.act.as_str().into(),
        accent: b.accent,
        flat: b.flat,
        disabled: b.disabled,
        tip: b.tip.as_str().into(),
    }
}

fn menu_item(m: &view::MenuItem) -> ui::MenuItem {
    ui::MenuItem { text: m.text.as_str().into(), act: m.act.as_str().into(), checked: m.checked, danger: m.danger, line: m.line }
}

fn dialog(d: &view::Dialog) -> ui::DialogData {
    let options: Vec<slint::SharedString> = d.options.iter().map(|o| o.as_str().into()).collect();
    ui::DialogData {
        text: d.text.as_str().into(),
        options: ModelRc::new(VecModel::from(options)),
        check: d.check.as_str().into(),
        ok: d.ok.as_str().into(),
        cancel: d.cancel.as_str().into(),
        way_out: d.way_out,
        danger: d.danger,
    }
}

fn tone(t: view::Tone) -> ui::Tone {
    match t {
        view::Tone::Normal => ui::Tone::Normal,
        view::Tone::Good => ui::Tone::Good,
        view::Tone::Bad => ui::Tone::Bad,
        view::Tone::Warn => ui::Tone::Warn,
        view::Tone::Accent => ui::Tone::Accent,
    }
}

fn kind(k: view::Kind) -> ui::BlockKind {
    use ui::BlockKind as B;
    use view::Kind as K;
    match k {
        K::Text => B::Text,
        K::Muted => B::Muted,
        K::Copy => B::Copy,
        K::Title => B::Title,
        K::Heading => B::Heading,
        K::Hero => B::Hero,
        K::Chips => B::Chips,
        K::Shelf => B::Shelf,
        K::Grid => B::Grid,
        K::Row => B::Row,
        K::Toggle => B::Toggle,
        K::App => B::App,
        K::Shots => B::Shots,
        K::Field => B::Field,
        K::MadeWith => B::MadeWith,
        K::Stats => B::Stats,
        K::Facts => B::Facts,
        K::Review => B::Review,
    }
}

// ---------------------------------------------------------------------------------------------------------- pictures

fn rgb(p: &image::RgbImage) -> Image {
    Image::from_rgb8(SharedPixelBuffer::clone_from_slice(p, p.width(), p.height()))
}

type Wanted = (view::Pic, Fit);

/// Pictures ready to draw, and a few threads that fetch the missing ones.
struct Pics {
    /// None = asked for, or there isn't one
    have: HashMap<Wanted, Option<Image>>,
    bytes: usize,
    dark: Arc<AtomicBool>,
    jobs: Arc<(Mutex<VecDeque<Wanted>>, Condvar)>,
}

impl Pics {
    const KEEP: usize = 24 << 20;

    fn new() -> Self {
        let jobs: Arc<(Mutex<VecDeque<Wanted>>, Condvar)> = Arc::default();
        let dark = Arc::new(AtomicBool::new(true));
        for _ in 0..4 {
            let (jobs, dark) = (jobs.clone(), dark.clone());
            let _ = std::thread::Builder::new().name("pictures".into()).spawn(move || {
                loop {
                    let mut q = jobs.0.lock().unwrap_or_else(|e| e.into_inner());
                    let next = loop {
                        match q.pop_front() {
                            Some(j) => break j,
                            None => q = jobs.1.wait(q).unwrap_or_else(|e| e.into_inner()),
                        }
                    };
                    drop(q);
                    let shade = dark.load(Ordering::Relaxed);
                    let Ok(px) = pics::load(&next.0, next.1, shade) else { continue };
                    let _ = slint::invoke_from_event_loop(move || {
                        with(move |s| {
                            if shade != s.pics.dark.load(Ordering::Relaxed) {
                                return;
                            }
                            let (img, n) = match px {
                                Pixels::Solid(p) => (rgb(&p), p.len()),
                                Pixels::Clear(p) => {
                                    let b = SharedPixelBuffer::clone_from_slice(&p, p.width(), p.height());
                                    (Image::from_rgba8_premultiplied(b), p.len())
                                }
                            };
                            s.pics.bytes += n;
                            s.pics.have.insert(next, Some(img));
                            s.soon();
                        })
                    });
                }
            });
        }
        Pics { have: HashMap::new(), bytes: 0, dark, jobs }
    }

    /// Apps can have different pictures for light and dark, so start again.
    fn set_dark(&mut self, dark: bool) {
        if self.dark.swap(dark, Ordering::Relaxed) != dark {
            self.jobs.0.lock().unwrap_or_else(|e| e.into_inner()).clear();
            self.have.clear();
            self.bytes = 0;
        }
    }

    /// Ready? If not, it's on its way.
    fn want(&mut self, p: &view::Pic, fit: Fit) -> bool {
        if p.url.is_none() && p.file.is_none() {
            return false;
        }
        let key = (p.clone(), fit);
        if let Some(h) = self.have.get(&key) {
            return h.is_some();
        }
        self.have.insert(key.clone(), None);
        self.jobs.0.lock().unwrap_or_else(|e| e.into_inner()).push_back(key);
        self.jobs.1.notify_one();
        false
    }

    /// Whatever size of this picture is at hand.
    fn any(&self, url: &str) -> Option<Image> {
        self.have.iter().find(|(k, v)| k.0.url.as_deref() == Some(url) && v.is_some()).and_then(|(_, v)| v.clone())
    }

    fn get(&self, p: &view::Pic, fit: Fit) -> ui::Pic {
        let image = self.have.get(&(p.clone(), fit)).cloned().flatten();
        let (letter, (r, g, b)) = pics::letter(&p.title);
        ui::Pic { ready: image.is_some(), image: image.unwrap_or_default(), letter: letter.into(), colour: Color::from_rgb_u8(r, g, b) }
    }

    /// On the way to another page: skip what nobody waits for any more, and don't keep pictures without end.
    fn tidy(&mut self) {
        for j in self.jobs.0.lock().unwrap_or_else(|e| e.into_inner()).drain(..) {
            self.have.remove(&j);
        }
        if self.bytes > Self::KEEP {
            self.have.clear();
            self.bytes = 0;
        }
    }
}

/// The screenshot filling the window. Its full-size copy lives only while it's open.
#[derive(Default)]
struct Viewer {
    at: Option<usize>,
    shown: Rc<VecModel<ui::ViewerData>>,
    job: Arc<Mutex<BigJob>>,
}

#[derive(Default)]
struct BigJob {
    url: String,
    published: (u32, u32),
    size: (u32, u32),
    near: Vec<(String, u32)>,
    /// a thread is working on `url`, and looks at `size` again before it stops
    busy: bool,
    picture: Option<Arc<image::RgbImage>>,
}

fn hold(job: &Mutex<BigJob>) -> MutexGuard<'_, BigJob> {
    job.lock().unwrap_or_else(|e| e.into_inner())
}

impl Viewer {
    fn open(&mut self, i: usize, shots: &[(String, (u32, u32))], title: &str, small: Option<Image>) {
        let (url, published) = shots[i].clone();
        let guess = small.as_ref().map(|s| s.size()).map_or((1920, 1080), |s| (s.width, s.height));
        let shape = if published.0 > 0 && published.1 > 0 { published } else { guess };
        let near = [i.checked_add(1), i.checked_sub(1)].into_iter().flatten().filter_map(|k| shots.get(k));
        let near = near.map(|(u, s)| (u.clone(), s.0)).collect();
        *hold(&self.job) = BigJob { url, published, near, ..Default::default() };
        let data = ui::ViewerData {
            picture: small.unwrap_or_default(),
            sharp: false,
            problem: "".into(),
            w: shape.0 as f32,
            h: shape.1 as f32,
            at: i as i32,
            count: shots.len() as i32,
            title: title.into(),
        };
        self.at = Some(i);
        // change it in place: a new one would lose the keyboard
        if self.shown.row_count() == 0 { self.shown.push(data) } else { self.shown.set_row_data(0, data) }
    }

    fn close(&mut self) {
        self.at = None;
        self.shown.set_vec(vec![]);
        *hold(&self.job) = BigJob::default();
    }

    fn size(&self, w: u32, h: u32) {
        let mut j = hold(&self.job);
        if j.url.is_empty() || w == 0 || h == 0 {
            return;
        }
        j.size = (w, h);
        if !std::mem::replace(&mut j.busy, true) {
            let (job, url) = (self.job.clone(), j.url.clone());
            let _ = std::thread::Builder::new().name("viewer".into()).spawn(move || sharpen(&job, &url));
        }
    }

    fn ready(&mut self, url: &str, img: Result<image::RgbImage, String>, real: (u32, u32)) {
        if hold(&self.job).url != url {
            return;
        }
        let Some(mut d) = self.shown.row_data(0) else { return };
        match img {
            Ok(px) => {
                d.picture = rgb(&px);
                d.sharp = true;
                // Microsoft didn't say, or said something else
                let (w, h) = (real.0 as f32, real.1 as f32);
                if (d.w / d.h - w / h).abs() > 0.02 {
                    (d.w, d.h) = (w, h);
                }
            }
            Err(e) => d.problem = e.as_str().into(),
        }
        self.shown.set_row_data(0, d);
    }
}

/// Get the picture once, then draw it at the size asked for until that stops changing.
fn sharpen(job: &Mutex<BigJob>, url: &str) {
    let post = |img, real| {
        let url = url.to_string();
        let _ = slint::invoke_from_event_loop(move || with(move |s| s.viewer.ready(&url, img, real)));
    };
    let near = loop {
        let (have, published, (w, h)) = {
            let j = hold(job);
            if j.url != url {
                return;
            }
            (j.picture.clone(), j.published, j.size)
        };
        let img = match have {
            Some(i) => i,
            None => {
                let got = pics::big(url, published.0).map(Arc::new);
                let mut j = hold(job);
                if j.url != url {
                    return;
                }
                match got {
                    Ok(i) => j.picture.insert(i).clone(),
                    Err(e) => {
                        j.busy = false;
                        return post(Err(e.to_string()), (0, 0));
                    }
                }
            }
        };
        post(Ok(pics::at_size(&img, w, h)), img.dimensions());
        let mut j = hold(job);
        if j.url != url {
            return;
        }
        if j.size == (w, h) {
            j.busy = false;
            break std::mem::take(&mut j.near);
        }
    };
    for (u, w) in near {
        if hold(job).url != url {
            return;
        }
        pics::fetch_big(&u, w);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use storely::admin;

    #[test]
    fn updates_touch_only_what_changed() {
        let m = VecModel::from(vec![1, 2, 3, 4]);
        update(&m, 3, |k| k == 1, |k| k as i32 * 10);
        assert_eq!(m.iter().collect::<Vec<_>>(), [1, 10, 3]);
        update(&m, 5, |_| false, |k| k as i32 * 10);
        assert_eq!(m.iter().collect::<Vec<_>>(), [1, 10, 3, 30, 40]);
    }

    #[test]
    fn links_are_recognised_whatever_their_case() {
        assert!(is_link("MS-Windows-Store://home") && is_link("storely://updates"));
        assert!(!is_link("https://x") && !is_link("--auto"));
    }

    #[test]
    fn every_icon_used_has_a_glyph() {
        let src = [include_str!("pages.rs"), include_str!("view.rs")].concat();
        let names = src.split(".icon(\"").skip(1).chain(src.split("Btn::glyph(\"").skip(1)).map(|s| s.split('"').next().unwrap());
        let names: Vec<_> = names.collect();
        assert!(names.len() > 15);
        for n in names {
            assert_ne!(glyph(n), glyph("no such icon"), "{n}");
        }
    }

    #[test]
    fn the_logo_loads() {
        assert_eq!(decode_logo().unwrap().1, 64);
    }

    #[test]
    fn build_folder_copies_never_run_admin_code() {
        assert!(!admin::untrusted_code().is_empty());
    }
}
