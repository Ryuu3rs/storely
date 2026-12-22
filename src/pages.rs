//! Turns the app's state into the blocks each page shows.

use serde_json::Value;

use crate::app::{CATEGORY_CHARTS, HOME_CHARTS, Load, Main, Page, THEMES, WingetState, chart_key};
use crate::browse::{CATEGORIES, CHARTS, Card};
use crate::catalog::Product;
use crate::engine::{self, App};
use crate::paths::{INSTALLED, ROOT, VERSION};
use crate::queue::{Item, Kind as QueueKind, State};
use crate::view::*;
use crate::wpm::DesktopApp;
use crate::{admin, debloat, records, win, winapps};

fn chart_title(key: &str) -> &'static str {
    CHARTS.iter().find(|c| c.0 == key).map_or("", |c| c.3)
}

/// Just the number: the star is an icon, as the symbol only exists in Windows' colour emoji font.
fn stars(rating: Option<f64>) -> String {
    rating.filter(|r| *r > 0.0).map(|r| format!("{r:.1}")).unwrap_or_default()
}

fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// "PARENTAL GUIDANCE" -> "Parental guidance"; ratings like "PEGI 3" stay as they are.
fn sentence(s: &str) -> String {
    if s.len() < 9 || s.chars().any(|c| c.is_lowercase()) {
        return s.into();
    }
    let low = s.to_lowercase();
    let mut c = low.chars();
    c.next().map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
}

/// The start of a long text, ending at a line or a word.
fn opening(text: &str) -> String {
    let end = text.match_indices('\n').nth(7).map_or(text.len(), |(i, _)| i);
    let end = text.char_indices().nth(700).map_or(end, |(i, _)| end.min(i));
    // not worth a button for the last few words
    if text.len() - end < 80 {
        return text.into();
    }
    let part = &text[..end];
    let stop = if text[end..].starts_with('\n') { end } else { part.rfind(char::is_whitespace).unwrap_or(end) };
    format!("{}...", part[..stop].trim_end().trim_end_matches('.'))
}

/// Publishers' text comes with Windows line ends and rows of empty lines.
fn tidy(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut empty = 0;
    for l in text.lines().map(str::trim_end) {
        empty = if l.trim().is_empty() { empty + 1 } else { 0 };
        if empty < 2 {
            out.push_str(l);
            out.push('\n');
        }
    }
    out.trim().into()
}

/// What the app needs, without the lines that say nothing, and "recommended" only where it differs.
fn needs(all: &[(String, String, String)]) -> Vec<(String, String)> {
    let useful = |v: &str| !v.is_empty() && !v.eq_ignore_ascii_case("not specified");
    let least = |name: &str| all.iter().find(|(l, n, _)| l == "Minimum" && n == name).map(|x| x.2.as_str());
    all.iter()
        .filter(|(l, n, v)| useful(v) && (l == "Minimum" || least(n) != Some(v)))
        .map(|(l, n, v)| (if l == "Minimum" { n.clone() } else { format!("{n} (recommended)") }, v.clone()))
        .collect()
}

fn price(p: &Product) -> String {
    if p.is_free() { "Free".into() } else { format!("{:.2} {}", p.price, p.currency) }
}

fn pic(a: &App) -> Pic {
    let p = a.product.as_ref();
    Pic {
        url: p.and_then(|p| p.icon_url.clone()),
        file: a.entries.first().and_then(|e| e.logo.clone()),
        title: a.title(),
        tint: p.and_then(|p| p.tile_color.clone()),
    }
}

fn letter(title: &str) -> Pic {
    Pic { title: title.into(), ..Default::default() }
}

fn date(t: u64) -> String {
    win::local_time(t, "%d %b %Y")
}

impl Main {
    pub fn blocks(&self) -> Vec<Block> {
        match &self.page {
            Page::Home => self.home(),
            Page::Updates => self.updates(),
            Page::Library => self.library(),
            Page::Downloads => self.downloads(),
            Page::Wishlist => self.wishlist(),
            Page::Health => self.health_page(),
            Page::Settings => self.settings_page(),
            Page::Search => self.search_page(),
            Page::App => self.app_page(),
            Page::Chart(c, cat) => self.chart_page(c, cat),
            Page::Category(cat) => self.category_page(cat),
        }
    }

    fn choice(&self, key: &str) -> Btn {
        let (all, i) = self.choices(key);
        Btn::choice(all.get(i).cloned().unwrap_or_default(), key)
    }

    /// (text, all well) for the chip next to the search box.
    pub fn chip(&self) -> (String, bool) {
        match &self.health {
            None => (String::new(), true),
            Some(h) if h.healthy() => ("Installer healthy".into(), true),
            Some(h) => {
                let n = if h.stuck.is_empty() { h.store_queue.iter().filter(|i| i.problem()).count() } else { h.stuck.len() };
                (format!("Downloads stuck ({n})"), false)
            }
        }
    }

    pub fn tray_tip(&self) -> String {
        let ((n, others), live) = (self.counts(), self.queue.pending());
        let mut t = format!("Storely - {}", plural(n, "app update"));
        if others > 0 {
            t += &format!(", {}", plural(others, "other program"));
        }
        if live > 0 {
            t += &format!(", {live} in Downloads");
        }
        t
    }

    // --------------------------------------------------------------------------------------------------- shared pieces

    fn chips(&self) -> Block {
        let tiles = CATEGORIES.iter().map(|c| Tile { act: format!("category {c}"), title: c.to_string(), ..Default::default() });
        Block { tiles: tiles.collect(), ..Block::new(Kind::Chips, "") }
    }

    /// "Update" / "Installed" / "" for a Store tile, using what's on this PC.
    fn card_state(&self, c: &Card) -> (&'static str, Tone) {
        for f in &c.families {
            if let Some(a) = self.engine.app(f) {
                return if a.update_available() { ("Update", Tone::Accent) } else { ("Installed", Tone::Good) };
            }
        }
        match self.desktop.get(&c.product_id) {
            Some(d) if d.update_available() => ("Update", Tone::Accent),
            Some(d) if !d.installed_version.is_empty() => ("Installed", Tone::Good),
            _ => ("", Tone::Normal),
        }
    }

    fn tile(&self, c: &Card) -> Tile {
        let (state, tone) = self.card_state(c);
        Tile {
            act: format!("product {}|{}", c.product_id, c.installer),
            title: c.title.clone(),
            sub: if c.category.is_empty() { c.publisher.clone() } else { c.category.clone() },
            rating: stars(c.rating),
            badge: if state.is_empty() { c.price_text.clone() } else { state.into() },
            tone,
            pic: Pic { url: c.icon_url.clone(), file: None, title: c.title.clone(), tint: c.tile_color.clone() },
            ..Default::default()
        }
    }

    fn shelf(&self, chart: &str, category: &str, n: usize) -> Block {
        let b = Block::new(Kind::Shelf, chart_title(chart))
            .with(vec![Btn::new("See all", format!("chart {chart}|{category}")).flat()]);
        self.fill(b, &chart_key(chart, category, n))
    }

    fn fill(&self, b: Block, key: &str) -> Block {
        match self.charts.get(key) {
            None | Some(Load::Busy) => Block { sub: "Loading...".into(), ..b },
            Some(Load::Failed(e)) => Block { sub: format!("Couldn't load: {e}"), ..b },
            Some(Load::Done(c)) if c.is_empty() => Block { sub: "Nothing here right now.".into(), ..b },
            Some(Load::Done(c)) => Block { tiles: c.iter().map(|c| self.tile(c)).collect(), ..b },
        }
    }

    /// An installed app: icon, name, version / progress, main button, menu.
    fn row(&self, a: &App) -> Block {
        let f = &a.family;
        let maker = match (&a.product, &a.installed) {
            (Some(p), _) => p.publisher.clone(),
            (None, Some(i)) => i.publisher.split(',').next().unwrap_or("").replace("CN=", ""),
            _ => String::new(),
        };
        let mut ver = if a.installed.is_some() { format!("Version {}", a.current_str()) } else { "Not installed".into() };
        if a.update_available() {
            ver += &format!("  \u{2192}  {}", a.latest_str());
        }
        if a.is_held() {
            ver += &if a.held == "all" { "   \u{b7}   held".to_string() } else { format!("   \u{b7}   skipping {}", a.held) };
        }
        if let Some(s) = self.sizes.get(f).filter(|_| self.page == Page::Library) {
            ver += &format!("   \u{b7}   {}", size(*s));
        }
        let mut b = Block {
            sub: if maker.is_empty() { ver } else { format!("{maker}  \u{b7}  {ver}") },
            pic: pic(a),
            act: format!("app {f}"),
            ..Block::new(Kind::Row, a.title())
        };
        let mut main = Btn::new("Open", format!("primary {f}"));
        let download = a.latest.as_ref().map(|l| size(l.size)).unwrap_or_default();
        if let Some(q) = self.queue.find(f) {
            b.status = cut(&q.msg, 60);
            b.progress = progress(&q);
            main.text = match q.state {
                State::Downloading => "Pause",
                State::Paused => "Resume",
                _ => "Cancel",
            }
            .into();
        } else if let Some(j) = self.jobs.get(f) {
            b.status = cut(&j.msg, 60);
            b.progress = Some(if j.total > 0 { j.done as f32 / j.total as f32 } else { BUSY });
            main.text = "Cancel".into();
        } else if let Some((short, full)) = self.failures.get(f) {
            (b.status, b.tone, b.tip) = (cut(short, 70), Tone::Bad, cut(full, 600));
            main = Btn { text: "Retry".into(), accent: true, ..main };
        } else if a.update_available() || a.installed.is_none() {
            b.status = download;
            main = Btn { text: if a.installed.is_some() { "Update" } else { "Get" }.into(), accent: true, ..main };
        } else {
            b.status = if !a.check_error.is_empty() && a.product.is_some() && !a.is_held() {
                cut(&a.check_error, 60)
            } else if a.latest.is_some() {
                "Up to date".into()
            } else {
                String::new()
            };
            main.disabled = a.entries.is_empty();
        }
        b.buttons = vec![main, Btn::glyph("more", "More: fix stuck install, repair, hold, versions, reset, uninstall...", format!("menu {f}"))];
        b
    }

    fn rows(&self, out: &mut Vec<Block>, mut apps: Vec<App>) {
        apps.sort_by_key(|a| a.title().to_lowercase());
        out.extend(apps.iter().map(|a| self.row(a)));
    }

    /// Something with one Update button: a runtime, another program.
    fn simple_row(&self, name: &str, sub: String, key: &str, act: String) -> Block {
        let q = self.queue.find(key);
        let b = match &q {
            Some(i) => Btn::new(cut(&i.msg, 30), "page downloads"),
            None if self.failures.contains_key(key) => Btn::new("Retry", act).accent(true),
            None => Btn::new("Update", act).accent(true),
        };
        let failed = self.failures.get(key).filter(|_| q.is_none());
        Block {
            sub,
            pic: letter(name),
            status: failed.map(|f| cut(&f.0, 70)).unwrap_or_default(),
            tone: if failed.is_some() { Tone::Bad } else { Tone::Normal },
            tip: failed.map(|f| cut(&f.1, 600)).unwrap_or_default(),
            ..Block::new(Kind::Row, name).with(vec![b])
        }
    }

    fn desktop_row(&self, d: &DesktopApp) -> Block {
        let have = if d.installed_version.is_empty() { "-" } else { &d.installed_version };
        let to = if d.update_available() { format!("  \u{2192}  {}", d.version) } else { String::new() };
        let sub = format!("{}  \u{b7}  Version {have}{to}  \u{b7}  desktop installer", d.publisher);
        let open = format!("product {}|WPM", d.product_id);
        if d.update_available() {
            return Block { act: open, ..self.simple_row(&d.title, sub, &d.product_id, format!("desk {}", d.product_id)) };
        }
        let b = Btn::new("Open page", open.clone());
        Block { sub, pic: letter(&d.title), act: open, ..Block::new(Kind::Row, &d.title).with(vec![b]) }
    }

    /// "WhatsApp" rather than "5319275A.WhatsAppDesktop_cv1g1gvanyjgm".
    fn app_name(&self, family: &str) -> String {
        if let Some(a) = self.engine.app(family) {
            return a.title();
        }
        let name = family.split('_').next().unwrap_or("").rsplit('.').next().unwrap_or("");
        let mut out = String::new();
        for c in name.chars() {
            if c.is_ascii_uppercase() && out.ends_with(|p: char| p.is_ascii_lowercase()) {
                out.push(' ');
            }
            out.push(c);
        }
        if out.is_empty() { family.into() } else { out }
    }

    // ----------------------------------------------------------------------------------------------------------- browsing

    fn home(&self) -> Vec<Block> {
        let apps = self.engine.apps();
        let ((n, others), pending) = (self.counts(), self.queue.pending());
        let stuck = self.health.as_ref().is_some_and(|h| !h.healthy());
        let hello = match win::local_hour(win::unix_now()) {
            0..=11 => "Good morning",
            12..=17 => "Good afternoon",
            _ => "Good evening",
        };
        let name = self.with(|s| s.extra.get("display_name").and_then(Value::as_str).map(str::to_string));
        let name = name.unwrap_or_else(win::first_name);
        let waiting = if pending > 0 { format!(" {pending} in Downloads.") } else { String::new() };
        let status = if !self.scanned {
            "Reading your apps...".into()
        } else if stuck {
            "Windows' app installer is stuck - downloads won't finish until it's cleared.".into()
        } else if n > 0 {
            format!("{} ready for your apps.{waiting}", plural(n, "update"))
        } else if self.checking {
            "Checking for updates...".into()
        } else if self.last_check == 0 {
            format!("Not checked for updates yet.{waiting}")
        } else {
            format!("Your apps are up to date.{waiting}")
        };
        let mut buttons = vec![if stuck {
            Btn::new("Fix stuck downloads", "page health").icon("shield").accent(true).tip("Needs one admin prompt")
        } else if n > 0 {
            Btn::new(format!("Update all ({n})"), "update-all").icon("download").accent(true)
        } else {
            Btn::new("Check for updates", "check").icon("refresh").enabled(!self.checking)
        }];
        if others > 0 {
            let b = Btn::new(format!("Other programs ({others})"), "page updates");
            buttons.push(b.tip("Updates for programs that didn't come from the Store"));
        }
        let hello = if name.is_empty() { hello.into() } else { format!("{hello}, {name}") };
        let mut out = vec![Block { sub: status, ..Block::new(Kind::Hero, hello).with(buttons) }, self.chips()];
        let mut ups: Vec<&App> = apps.iter().filter(|a| a.update_available()).collect();
        if !ups.is_empty() {
            ups.sort_by_key(|a| std::cmp::Reverse(a.latest.as_ref().map_or(0, |l| l.size)));
            let tile = |a: &&App| Tile {
                act: format!("app {}", a.family),
                title: a.title(),
                sub: a.latest.as_ref().map(|l| size(l.size)).unwrap_or_default(),
                rating: stars(a.product.as_ref().and_then(|p| p.rating)),
                badge: "Update".into(),
                tone: Tone::Accent,
                pic: pic(a),
                ..Default::default()
            };
            let see = Btn::new("See all", "page updates").flat();
            let b = Block::new(Kind::Shelf, format!("Updates for your apps ({})", ups.len())).with(vec![see]);
            out.push(Block { tiles: ups.iter().take(12).map(tile).collect(), ..b });
        }
        let wishes = self.wishes();
        if !wishes.is_empty() {
            let see = Btn::new("See all", "page wishlist").flat();
            out.push(Block { tiles: wishes, ..Block::new(Kind::Shelf, "Your wishlist").with(vec![see]) });
        }
        out.extend(HOME_CHARTS.iter().map(|c| self.shelf(c, "", 16)));
        out
    }

    fn wishes(&self) -> Vec<Tile> {
        let card = |w: crate::settings::Wish| Card {
            product_id: w.product_id,
            title: w.title,
            icon_url: w.icon_url,
            tile_color: w.tile_color,
            ..Default::default()
        };
        self.with(|s| s.wishlist.clone()).into_iter().map(|w| self.tile(&card(w))).collect()
    }

    fn wishlist(&self) -> Vec<Block> {
        let tiles = self.wishes();
        let mut out = vec![title("Wishlist")];
        if tiles.is_empty() {
            out.push(muted("Nothing here yet - open any app and press Wishlist."));
        } else {
            out.push(Block { tiles, ..Block::new(Kind::Grid, "") });
        }
        out
    }

    fn chart_page(&self, chart: &str, category: &str) -> Vec<Block> {
        let t = chart_title(chart);
        let t = if category.is_empty() { t.to_string() } else { format!("{t} - {category}") };
        vec![title(t), self.fill(Block::new(Kind::Grid, ""), &chart_key(chart, category, 60))]
    }

    fn category_page(&self, cat: &str) -> Vec<Block> {
        let mut out = vec![title(cat), self.chips()];
        out.extend(CATEGORY_CHARTS.iter().map(|c| self.shelf(c, cat, 20)));
        out
    }

    fn search_page(&self) -> Vec<Block> {
        let s = &self.search;
        let q = s.query.to_lowercase();
        let mut out = vec![title(format!("Results for \u{201c}{}\u{201d}", s.query))];
        let mine: Vec<App> = self.engine.apps().into_iter().filter(|a| a.title().to_lowercase().contains(&q)).take(5).collect();
        if !mine.is_empty() {
            out.push(heading("On this PC"));
            self.rows(&mut out, mine);
        }
        let filters = ["dept", "price", "result-sort"].map(|k| self.choice(k));
        out.push(heading("Microsoft Store").with(filters.to_vec()));
        let mut cards: Vec<&Card> = s.cards.iter().collect();
        match s.sort {
            1 => cards.sort_by(|a, b| b.rating.unwrap_or(0.0).total_cmp(&a.rating.unwrap_or(0.0))),
            2 => cards.sort_by_key(|c| c.title.to_lowercase()),
            _ => {}
        }
        if !cards.is_empty() {
            out.push(Block { tiles: cards.iter().map(|c| self.tile(c)).collect(), ..Block::new(Kind::Grid, "") });
        }
        let note = if !s.error.is_empty() {
            s.error.clone()
        } else if s.busy {
            "Searching...".into()
        } else if cards.is_empty() {
            "Nothing found".into()
        } else {
            plural(cards.len(), "result")
        };
        let more = if s.cursor.is_some() && !s.busy { vec![Btn::new("Load more results", "more-results")] } else { vec![] };
        out.push(muted(note).with(more));
        out
    }

    // ----------------------------------------------------------------------------------------------------------- app page

    fn app_page(&self) -> Vec<Block> {
        let Some(d) = &self.detail else { return vec![] };
        let a = d.app.as_ref().map(|a| self.engine.app(&a.family).unwrap_or_else(|| a.clone()));
        let (p, desk) = (d.product.as_deref(), d.desk.as_ref());
        let name = a.as_ref().map(App::title).or(p.map(|p| p.title.clone())).or(desk.map(|d| d.title.clone())).unwrap_or_default();
        let free = p.is_none_or(Product::is_free);
        let mut line = vec![];
        if let Some(a) = &a {
            if a.installed.is_some() {
                line.push(format!("Installed {}", a.current_str()));
            }
            if let Some(l) = &a.latest {
                line.push(format!("Latest {} ({})", a.latest_str(), size(l.size)));
            }
        } else if let Some(d) = desk {
            line.push(format!("Desktop installer  \u{b7}  version {}", d.version));
            line.push(if d.installed_version.is_empty() { "Not installed".into() } else { format!("Installed {}", d.installed_version) });
        }
        line.extend(p.map(price));

        let key = d.key();
        let queued = self.queue.find(key);
        let mut b = vec![];
        if let Some(q) = &queued {
            b.push(Btn::new(format!("In Downloads - {}", cut(&q.msg, 40)), "page downloads"));
        } else if let Some(a) = &a {
            b.push(if a.update_available() {
                Btn::new("Update", format!("update {key}")).icon("download").accent(true)
            } else if a.installed.is_none() {
                let get = Btn::new("Get", format!("update {key}")).icon("download").accent(true).enabled(a.latest.is_some() && free);
                if free { get } else { get.tip("Paid apps need a licence from the Microsoft Store") }
            } else {
                Btn::new("Open", format!("launch {key}")).icon("open").accent(true).enabled(!a.entries.is_empty())
            });
        } else if let Some(d) = desk {
            let new = d.installed_version.is_empty();
            let t = if d.update_available() { "Update" } else if new { "Get" } else { "Reinstall" };
            let get = Btn::new(t, format!("desk {}", d.product_id)).icon("download");
            b.push(get.accent(new || d.update_available()).enabled(d.installer.is_some() && free));
        }
        if !free {
            // can't buy here: send people to the Store's own page instead of a dead button
            let page = format!("url https://apps.microsoft.com/detail/{}", d.id);
            b.push(Btn::new("Open in Microsoft Store", page).tip("Paid apps need a licence from your Microsoft account"));
        }
        if a.is_some() && self.is_stuck(key) {
            let t = "Cancels the Store's stuck job for this app, clears stuck installer jobs, then updates it";
            b.push(Btn::new("Fix stuck install", format!("unjam {key}")).icon("unjam").tip(t));
        }
        if !d.id.is_empty() {
            let wished = self.with(|s| s.wishlist.iter().any(|w| w.product_id == d.id));
            let (t, icon) = if wished { ("On wishlist", "star") } else { ("Wishlist", "star-off") };
            b.push(Btn { icon, ..Btn::new(t, format!("wish {}", d.id)) });
        }
        if a.is_some() {
            b.push(Btn { flat: false, ..Btn::glyph("more", "More", format!("menu {key}")) });
        }
        let (mut status, mut tone, mut bar) = (String::new(), Tone::Normal, None);
        if let Some(q) = &queued {
            (status, bar) = (q.msg.clone(), progress(q));
        } else if let Some(j) = self.jobs.get(key) {
            (status, bar) = (j.msg.clone(), Some(if j.total > 0 { j.done as f32 / j.total as f32 } else { BUSY }));
        } else if let Some(f) = self.failures.get(key) {
            (status, tone) = (f.0.clone(), Tone::Bad);
        } else if let Some(a) = a.as_ref().filter(|a| a.product.is_some()) {
            status = a.check_error.clone();
        } else if desk.is_some_and(|d| d.installer.is_none()) {
            status = "no installer for this PC in the Store's recipe".into();
        }
        let icon = a.as_ref().map(pic).unwrap_or_else(|| Pic {
            url: p.and_then(|p| p.icon_url.clone()),
            file: None,
            title: name.clone(),
            tint: p.and_then(|p| p.tile_color.clone()),
        });
        let art = p.and_then(|p| p.hero_url.clone()).map(|u| Pic { url: Some(u), ..Default::default() });
        let mut out = vec![Block {
            sub: line.join("   \u{b7}   "),
            tip: p.map(|p| p.publisher.clone()).unwrap_or_default(),
            tiles: art.into_iter().map(|pic| Tile { pic, ..Default::default() }).collect(),
            pic: icon,
            status,
            tone,
            progress: bar,
            ..Block::new(Kind::App, name).with(b)
        }];
        out.push(Block { tiles: self.numbers(a.as_ref()), ..Block::new(Kind::Stats, "") });
        let shots = self.shots();
        if !shots.is_empty() {
            let shot = |(i, (u, (w, h))): (usize, (String, (u32, u32)))| {
                let shape = if w > 0 && h > 0 { w as f32 / h as f32 } else { 16.0 / 9.0 };
                let wide = (SHOT_H * shape).clamp(SHOT_H * 0.4, SHOT_H * 2.4).round();
                Tile { act: format!("shot {i}"), wide, pic: Pic { url: Some(u), ..Default::default() }, ..Default::default() }
            };
            out.push(Block { tiles: shots.into_iter().enumerate().map(shot).collect(), ..Block::new(Kind::Shots, "Screenshots") });
        }
        if let Some(p) = p {
            let text = &tidy(if p.description.is_empty() { &p.short_description } else { &p.description });
            let short = opening(text);
            if !text.is_empty() {
                let more = Btn::new(if d.more { "Show less" } else { "Show more" }, "more-text").flat();
                out.push(heading("Description").with(if short.len() < text.len() { vec![more] } else { vec![] }));
                out.push(Block::new(Kind::Copy, if d.more { cut(text, 6000) } else { short }));
            }
        }
        self.facts(&mut out, a.as_ref());
        if !d.reviews.is_empty() {
            out.push(heading("Ratings and reviews"));
            for r in d.reviews.iter().take(8) {
                out.push(Block {
                    sub: cut(&r.text, 600),
                    status: r.date.clone(),
                    progress: Some(r.rating.min(5) as f32),
                    ..Block::new(Kind::Review, &r.title)
                });
            }
        }
        out
    }

    /// The numbers people look for first, side by side.
    fn numbers(&self, a: Option<&App>) -> Vec<Tile> {
        let Some(d) = &self.detail else { return vec![] };
        let p = d.product.as_deref();
        let mut out = vec![];
        let mut add = |title: String, sub: String| {
            if !title.is_empty() {
                out.push(Tile { title, sub, ..Default::default() })
            }
        };
        if let Some(p) = p {
            add(stars(p.rating), format!("{} ratings", thousands(p.rating_count)));
            add(p.category.clone(), "Category".into());
        }
        let det = if let Load::Done(x) = &d.details { Some(x) } else { None };
        let n = a.and_then(|a| a.latest.as_ref()).map(|l| l.size).filter(|n| *n > 0).or(det.map(|x| x.size)).unwrap_or(0);
        add(if n > 0 { size(n) } else { String::new() }, "Download".into());
        add(a.map(|a| if a.latest.is_some() { a.latest_str() } else { a.current_str() }).unwrap_or_default(), "Version".into());
        add(det.and_then(|x| x.updated).map(date).unwrap_or_default(), "Updated".into());
        if let Some(t) = out.first_mut().filter(|_| p.is_some_and(|p| !stars(p.rating).is_empty())) {
            t.badge = "star".into();
        }
        out
    }

    fn facts(&self, out: &mut Vec<Block>, a: Option<&App>) {
        let Some(d) = &self.detail else { return };
        let det = match &d.details {
            Load::Busy => return out.push(muted("Loading details...")),
            Load::Failed(_) => return,
            Load::Done(x) => x,
        };
        out.push(heading("What's new"));
        let mut l = vec![];
        if let Some(a) = a.filter(|a| a.update_available()) {
            let n = a.latest.as_ref().map_or(0, |l| l.size);
            l.push(format!("New version {} (you have {}) - {} download", a.latest_str(), a.current_str(), size(n)));
        }
        for h in a.map(|a| engine::changelog(&a.family)).unwrap_or_default().iter().rev().take(5) {
            let from = if h.from.is_empty() { "new" } else { &h.from };
            l.push(format!("{}  -  Storely updated it {from} \u{2192} {}", win::local_time(h.t as u64, "%d %b %Y %H:%M"), h.to));
        }
        if l.is_empty() {
            l.push("Microsoft doesn't publish release notes for this app.".into());
        }
        out.push(muted(l.join("\n")));
        let links = [("Publisher website", &det.website), ("Support", &det.support), ("Privacy policy", &det.privacy)];
        let web = |u: &str| u.starts_with("https://") || u.starts_with("http://"); // publisher-supplied: web links only
        let links: Vec<Btn> =
            links.iter().filter(|(_, u)| web(u)).map(|(t, u)| Btn::new(*t, format!("url {u}")).flat().tip(u.as_str())).collect();
        out.push(heading("Details").with(links));
        let mut r: Vec<Tile> = vec![];
        let mut add = |k: &str, v: String| {
            if !v.is_empty() {
                r.push(Tile { title: v, sub: k.into(), ..Default::default() })
            }
        };
        add("Age rating", sentence(&det.age));
        add("Approximate size", if det.size > 0 { size(det.size) } else { String::new() });
        add("Released", det.released.map(date).unwrap_or_default());
        let desk = "Desktop installer, SHA-256 and signature checked";
        add("Installs as", if d.desk.is_some() { desk } else { "Store package, signed by Microsoft" }.into());
        for (name, value) in needs(&det.requirements).into_iter().take(9) {
            add(&name, value);
        }
        out.push(Block { tiles: r, ..Block::new(Kind::Facts, "") });
        let mut l = vec![];
        if !d.perms.is_empty() {
            l.push(format!("Permissions:   {}", d.perms.iter().map(|p| p.short.as_str()).collect::<Vec<_>>().join(", ")));
        }
        if let Some(a) = a {
            l.push(format!("Package family:   {}", a.family));
            l.extend(a.installed.as_ref().map(|i| format!("Installed at:   {}", i.location)));
        }
        if !l.is_empty() {
            out.push(Block::new(Kind::Copy, l.join("\n")));
        }
    }

    // ------------------------------------------------------------------------------------------------- updates and library

    fn updates(&self) -> Vec<Block> {
        let (n, _) = self.counts();
        let when = if self.checking {
            "Checking...".into()
        } else if self.last_check > 1 {
            format!("Last checked {}", win::local_time(self.last_check, "%H:%M"))
        } else {
            "Not checked yet".into()
        };
        let all = Btn::new(if n > 0 { format!("Update all ({n})") } else { "Update all".into() }, "update-all")
            .icon("download")
            .accent(n > 0)
            .enabled(n > 0)
            .tip("Your apps and Windows runtimes. Other programs have their own button below.");
        let check = Btn::new("Check for updates", "check").icon("refresh").enabled(!self.checking && self.scanned);
        let mut out = vec![Block { status: when, ..title("Updates").with(vec![check, all]) }];

        let (mut failed, mut busy, mut ups, mut held) = (vec![], vec![], vec![], vec![]);
        for a in self.engine.apps() {
            if self.queue.find(&a.family).is_some() || self.jobs.contains_key(&a.family) {
                busy.push(a);
            } else if self.failures.contains_key(&a.family) {
                failed.push(a);
            } else if a.update_available() {
                ups.push(a);
            } else if a.is_held() {
                held.push(a);
            }
        }
        if !failed.is_empty() {
            let fix = "Cancels the Store's stuck jobs and clears the installer (one admin prompt), then retries each failed app";
            out.push(heading(format!("Needs attention ({})", failed.len())).with(vec![
                Btn::new("Retry all", "retry-all").icon("refresh"),
                Btn::new("Fix & retry all", "fix-all").icon("shield").tip(fix),
            ]));
            self.rows(&mut out, failed);
        }
        if !busy.is_empty() {
            out.push(heading(format!("In progress ({})", busy.len())).with(vec![Btn::new("Open Downloads", "page downloads")]));
            self.rows(&mut out, busy);
        }
        out.push(heading(format!("Available ({})", ups.len())));
        if ups.is_empty() {
            out.push(muted(if self.last_check > 1 { "Everything is up to date." } else { "Press 'Check for updates'." }));
        }
        self.rows(&mut out, ups);
        let desk: Vec<&DesktopApp> = self.desktop.values().filter(|d| d.update_available()).collect();
        if !desk.is_empty() {
            out.push(heading(format!("Desktop apps from the Store ({})", desk.len())));
            out.extend(desk.iter().map(|d| self.desktop_row(d)));
        }
        if !self.frameworks.is_empty() {
            out.push(heading(format!("Windows runtimes ({})", self.frameworks.len())));
            out.push(muted(
                "Shared parts that Store apps run on (Visual C++ runtime, UI libraries, .NET Native...). Updating them is \
                 safe: apps keep working, and Windows tidies up old versions.",
            ));
            for (h, p) in &self.frameworks {
                let sub = format!("{}  \u{b7}  Version {}  \u{2192}  {}  \u{b7}  {}", h.arch, h.version_str(), p.version_str(), size(p.size));
                let key = format!("{}|{}", h.name, h.arch);
                out.push(self.simple_row(&h.name, sub, &key, format!("framework {key}")));
            }
        }
        if self.with(|s| s.winget) {
            self.other_programs(&mut out);
        }
        if !held.is_empty() {
            out.push(heading(format!("Held back ({})", held.len())));
            self.rows(&mut out, held);
        }
        let bad: Vec<_> = self.health.iter().flat_map(|h| &h.store_queue).filter(|i| i.problem()).collect();
        if !bad.is_empty() {
            out.push(heading("Failed in the Microsoft Store's own queue"));
            out.extend(bad.iter().map(|i| self.store_item(i, "Cancel it")));
        }
        out
    }

    fn other_programs(&self, out: &mut Vec<Block>) {
        let n = self.winget.len();
        if n == 0 {
            out.push(heading("Other programs"));
            out.push(muted(match &self.winget_state {
                WingetState::Unknown if self.checking => "Checking your other programs (Chrome, 7-Zip, Steam...) with winget...".into(),
                WingetState::Unknown => "Your other programs (Chrome, 7-Zip, Steam...) are checked together with your apps.".into(),
                WingetState::Ok => "Your other programs are up to date.".into(),
                WingetState::Missing => "winget (Microsoft's App Installer) isn't on this PC - get 'App Installer' from the \
                                         Store to update your other programs here too."
                    .into(),
                WingetState::Error(e) => format!("winget couldn't check: {e}"),
            }));
            return;
        }
        let all = Btn::new(format!("Update all {}", plural(n, "program")), "update-others").icon("download");
        out.push(heading(format!("Other programs ({n})")).with(vec![all]));
        for u in &self.winget {
            let sub = format!("Version {}  \u{2192}  {}  \u{b7}  {}  \u{b7}  winget", u.version, u.available, u.id);
            out.push(self.simple_row(&u.name, sub, &u.id, format!("winget {}", u.id)));
        }
    }

    fn library(&self) -> Vec<Block> {
        let mut sort = self.choice("sort");
        sort.tip = "Sort".into();
        let mut out = vec![title("Library").with(vec![
            sort,
            Btn::new("Export list", "export").tip("Save the list of your Store apps - import it on another PC to install them all"),
            Btn::new("Import list", "import"),
            Btn::new("Install from folder", "folder").tip("Install an offline copy saved with menu > Save offline copy (no internet needed)"),
        ])];
        let mut apps = self.engine.apps();
        if !self.scanned {
            out.push(muted("Reading your apps..."));
            return out;
        }
        let total: u64 = self.sizes.values().sum();
        let disk = if total > 0 { format!("{} on disk", size(total)) } else { "measuring sizes...".into() };
        let mut line = format!("{}  \u{b7}  {disk}", plural(apps.len(), "Store app"));
        if !self.desktop.is_empty() {
            line += &format!("  \u{b7}  {} from the Store", plural(self.desktop.len(), "desktop app"));
        }
        out.push(Block { text: self.filter.clone(), sub: "Filter your apps".into(), act: "filter".into(), ..Block::new(Kind::Field, "") });
        out.push(muted(line));
        let q = self.filter.trim().to_lowercase();
        let maker = |a: &App| a.product.as_ref().map_or("~".into(), |p| p.publisher.to_lowercase());
        apps.retain(|a| q.is_empty() || a.title().to_lowercase().contains(&q) || a.family.to_lowercase().contains(&q) || maker(a).contains(&q));
        apps.sort_by_cached_key(|a| {
            let t = a.title().to_lowercase();
            match self.sort {
                1 => (u64::from(!a.update_available()), String::new(), t),
                2 => (0, maker(a), t),
                3 => (u64::MAX - self.sizes.get(&a.family).copied().unwrap_or(0), String::new(), t),
                _ => (0, String::new(), t),
            }
        });
        out.extend(apps.iter().map(|a| self.row(a)));
        if !self.desktop.is_empty() {
            out.push(heading("Desktop apps installed from the Store"));
            out.extend(self.desktop.values().map(|d| self.desktop_row(d)));
        }
        out
    }

    // ----------------------------------------------------------------------------------------------------------- downloads

    fn downloads(&self) -> Vec<Block> {
        let all = if self.queue.paused_all() {
            Btn::new("Resume all", "resume-all").icon("play")
        } else {
            Btn::new("Pause all", "pause-all").icon("pause")
        };
        let par = self.choice("parallel").tip("How many downloads run at once. Installs always go one at a time - that is what stops jams.");
        let mut out = vec![title("Downloads").with(vec![par, self.choice("speed"), all, Btn::new("Clear finished", "clear-finished")])];
        let (mut fin, live): (Vec<Item>, Vec<Item>) = self.queue.items().into_iter().partition(|i| i.state.finished());
        out.push(heading(format!("Queue ({})", live.len())));
        if live.is_empty() {
            out.push(muted("Nothing queued. Updates and installs you start appear here - pause, reorder or cancel them."));
        }
        out.extend(live.iter().map(|i| self.queue_row(i)));
        if !fin.is_empty() {
            fin.sort_by(|a, b| b.finished.total_cmp(&a.finished));
            out.push(heading("Finished"));
            out.extend(fin.iter().take(30).map(|i| self.queue_row(i)));
        }
        out
    }

    fn queue_row(&self, i: &Item) -> Block {
        let kind = match i.kind {
            QueueKind::Store => "Store package",
            QueueKind::Desktop => "Desktop installer",
            QueueKind::Winget => "Other program",
            QueueKind::Framework => "Windows runtime",
        };
        let (state, tone) = match i.state {
            State::Queued => ("Queued", Tone::Normal),
            State::Downloading => ("Downloading", Tone::Normal),
            State::Paused => ("Paused", Tone::Normal),
            State::Waiting => ("Waiting for installer", Tone::Normal),
            State::Approve => ("Needs your OK", Tone::Warn),
            State::Installing => ("Installing", Tone::Normal),
            State::Done => ("Done", Tone::Good),
            State::Failed => ("Failed", Tone::Bad),
            State::Cancelled => ("Cancelled", Tone::Normal),
            State::Skipped => ("Not out yet", Tone::Normal),
        };
        let ver = if i.kind == QueueKind::Store && !i.version.is_empty() { format!("  \u{b7}  version {}", i.version) } else { String::new() };
        let msg = if i.state == State::Failed { winapps::explain(&i.msg) } else { i.msg.clone() };
        let id = &i.id;
        let mut b = vec![];
        if i.state == State::Approve {
            b.push(Btn::new("Allow and install", format!("q-approve {id}")).accent(true).tip(format!("New permissions:\n{}", i.error)));
            b.push(Btn::new("Don't update", format!("q-cancel {id}")));
        } else {
            if matches!(i.state, State::Queued | State::Paused) {
                b.push(Btn::glyph("up", "Move up", format!("q-up {id}")));
                b.push(Btn::glyph("top", "Move to the top", format!("q-top {id}")));
            }
            if i.state == State::Downloading && i.kind != QueueKind::Winget {
                b.push(Btn::glyph("pause", "Pause (keeps what's downloaded)", format!("q-pause {id}"))); // winget can't resume
            }
            if matches!(i.state, State::Paused | State::Failed | State::Cancelled) {
                b.push(Btn::glyph("play", "Resume / retry", format!("q-resume {id}")));
            }
            if !i.state.finished() {
                b.push(Btn::glyph("close", "Cancel", format!("q-cancel {id}")));
            }
        }
        Block {
            sub: format!("{}  \u{b7}  {kind}{ver}", cut(&msg, 110)),
            status: state.into(),
            tone,
            tip: cut(&i.error, 600),
            pic: Pic { url: i.icon_url.clone(), title: i.title.clone(), ..Default::default() },
            progress: progress(i),
            ..Block::new(Kind::Row, &i.title).with(b)
        }
    }

    // -------------------------------------------------------------------------------------------------------------- health

    fn store_item(&self, i: &crate::storequeue::QueueItem, button: &str) -> Block {
        let err = if i.error.is_empty() { String::new() } else { format!("  \u{b7}  {}", winapps::explain(&i.error)) };
        let name = self.app_name(&i.family);
        let b = Btn::new(button, format!("store-cancel {}", i.family));
        Block { sub: format!("{} {:.0}%{err}", i.state, i.percent), pic: letter(&name), ..Block::new(Kind::Row, name).with(vec![b]) }
    }

    fn health_page(&self) -> Vec<Block> {
        let mut out = vec![title("Health & clean-up").with(vec![Btn::new("Re-check", "health").icon("refresh")])];
        match &self.health {
            None => out.push(muted("Checking...")),
            Some(h) => {
                let (stuck, bad) = (h.stuck.len(), h.store_queue.iter().filter(|i| i.problem()).count());
                let (t, why) = if h.healthy() {
                    ("Windows' app installer is working".to_string(), "Nothing is stuck, and the Store's own queue has no errors.")
                } else if stuck > 0 {
                    (
                        format!("Downloads are stuck - {} never finished", plural(stuck, "install")),
                        "Everything else waits behind them, and Windows reloads them every time it starts - so restarting \
                         doesn't help. Fixing it clears them properly.",
                    )
                } else {
                    (
                        format!("{} in the Store's queue failed", plural(bad, "item")),
                        "They can block other downloads. Fixing it cancels them and resets Windows' installer.",
                    )
                };
                let fixing = self.jobs.get("");
                let fix = Btn::new("Fix stuck downloads", "unjam-all")
                    .icon("shield")
                    .accent(!h.healthy())
                    .enabled(fixing.is_none())
                    .tip("Needs one admin prompt. Cancels the Store's stuck items, ends hung install services, clears saved stuck jobs and restarts the services.");
                out.push(Block {
                    sub: fixing.map_or(why.into(), |j| j.msg.clone()),
                    tone: if h.healthy() { Tone::Good } else { Tone::Bad },
                    ..Block::new(Kind::Hero, t).with(vec![fix])
                });
                for j in &h.stuck {
                    let since = win::local_time(j.started as u64, "%d %b %H:%M");
                    out.push(muted(format!("{}  -  {}, stuck for {:.0} min (since {since})", self.app_name(&j.family()), j.operation, j.minutes)));
                }
                let q = &h.store_queue;
                let tip = "Storely updates these apps itself - the Store's copies only compete with it";
                let all = Btn::new(format!("Cancel all {}", q.len()), "store-cancel").tip(tip);
                out.push(heading("Microsoft Store queue").with(if q.len() > 1 { vec![all] } else { vec![] }));
                if q.is_empty() {
                    out.push(muted("Empty - nothing waiting in the Store."));
                }
                out.extend(q.iter().map(|i| self.store_item(i, "Cancel")));
                out.push(Block { checked: self.tech, act: "tech".into(), ..Block::new(Kind::Toggle, "Show technical details") });
                if self.tech {
                    let s: Vec<String> = h.services.iter().map(|(n, s)| format!("{n}: {s}")).collect();
                    out.push(muted(format!(
                        "Windows services (\"Stopped\" is normal for some of these - they start when needed): {}",
                        s.join("    ")
                    )));
                    out.extend(h.stuck.iter().map(|j| Block::new(Kind::Copy, &j.package)));
                }
            }
        }
        out.push(self.switch(
            "auto_unjam",
            self.with(|s| s.auto_unjam),
            "Fix jams automatically",
            "When a jam is seen, cancel the Store's stuck items straight away (no prompt). If it's still stuck, you get a \
             notification with a one-click fix.",
        ));
        out.push(heading("Stop the Microsoft Store fighting Storely"));
        let off = admin::store_auto_updates_off();
        let (t, b, v) = if off {
            ("OFF - Storely handles updates.", "Turn Store auto-updates back on", "on")
        } else {
            ("ON - the Store can start its own jobs for the same apps and jam them.", "Turn Store auto-updates off", "off")
        };
        out.push(muted(format!("Microsoft Store automatic updates are {t}")).with(vec![Btn::new(b, format!("store-auto {v}")).icon("shield")]));
        out.push(heading("Microsoft's services"));
        out.push(
            muted(
                "Storely uses the Store's own (undocumented) services. If something stops working, this shows whether \
                 Microsoft changed or blocked one of them.",
            )
            .with(vec![Btn::new("Test them", "selftest")]),
        );
        match &self.selftest {
            None => {}
            Some(Load::Done(r)) => out.extend(r.iter().map(|c| {
                let how = if c.ok { "working".into() } else { format!("NOT working: {}", c.detail) };
                muted(format!("{}  -  {how} ({} ms)", c.name, c.ms))
            })),
            Some(_) => out.push(muted("Testing...")),
        }
        self.extras_list(&mut out);
        out.push(heading("Clean-up"));
        let what = ["Download cache (leftover / paused downloads)", "Saved previous versions (roll back)", "Store pictures cache"];
        for (i, (k, _)) in records::CACHES.iter().enumerate() {
            let n = self.caches.map(|c| c[i]);
            let b = Btn::new("Clear", format!("clear-cache {k}")).enabled(n.is_some_and(|n| n > 0));
            out.push(muted(format!("{}:  {}", what[i], n.map_or("measuring...".into(), size))).with(vec![b]));
        }
        out.push(
            muted("Old app versions Windows failed to delete (WindowsApps\\Deleted) - needs one admin prompt")
                .with(vec![Btn::new("Clean up", "leftovers").icon("shield")]),
        );
        out
    }

    /// Preinstalled apps people usually don't want, removable for you and put back any time.
    fn extras_list(&self, out: &mut Vec<Block>) {
        out.push(heading("Preinstalled extras"));
        let found = debloat::installed_clutter(&self.engine.all_installed());
        let gone = debloat::removed();
        if found.is_empty() && gone.is_empty() {
            return out.push(muted("None of the usual preinstalled extras are on this PC."));
        }
        if !found.is_empty() {
            out.push(
                muted(format!(
                    "{} that came with Windows or were pushed onto it. Removing one only affects your account, and you can put \
                     it back here any time. (New accounts still get them, and a big Windows update can bring some back.)",
                    plural(found.len(), "app")
                ))
                .with(vec![Btn::new(if self.extras_open { "Hide list" } else { "Choose..." }, "extras")]),
            );
            if self.extras_open {
                for g in debloat::GROUPS {
                    let mine: Vec<_> = found.iter().filter(|e| e.group == g).collect();
                    if !mine.is_empty() {
                        out.push(text(g));
                    }
                    out.extend(mine.iter().map(|e| Block {
                        checked: self.extras.contains(e.family),
                        act: format!("extra {}", e.family),
                        ..Block::new(Kind::Toggle, format!("{}  -  {}", e.title, e.description))
                    }));
                }
                let b = Btn::new("Remove selected", "extras-remove").icon("delete").enabled(!self.extras.is_empty());
                out.push(muted("").with(vec![b]));
            }
        }
        if !gone.is_empty() {
            out.push(text("Removed by Storely - put back:"));
            out.extend(gone.iter().map(|r| {
                muted(&r.title).with(vec![Btn::new("Put back", format!("put-back {}", r.product_id)), Btn::new("Forget", format!("forget {}", r.family)).flat()])
            }));
        }
    }

    // ------------------------------------------------------------------------------------------------------------ settings

    fn switch(&self, key: &str, on: bool, t: &str, hint: &str) -> Block {
        Block { sub: hint.into(), checked: on, act: format!("toggle {key}"), ..Block::new(Kind::Toggle, t) }
    }

    fn settings_page(&self) -> Vec<Block> {
        let s = self.with(Clone::clone);
        let mut out = vec![title("Settings"), heading("Background updates")];
        match &self.background {
            None => out.push(muted("Checking...")),
            Some((task, run)) => {
                let on = task.is_some();
                let (t, b) = if on {
                    ("ON - runs at sign-in and every 6 hours, even when Storely is closed.", Btn::new("Turn off", "background off"))
                } else {
                    ("OFF - updates only happen while Storely is open.", Btn::new("Turn on", "background on").accent(true))
                };
                out.push(text(t).with(vec![b]));
                let mut l = vec![];
                if let Some(r) = run {
                    let when = win::local_time(r.started as u64, "%d %b %H:%M");
                    let mut t = format!(
                        "Last run {when}: updated {}, failed {}, skipped (open) {}",
                        r.updated.len() + r.desktop.len(),
                        r.failed.len(),
                        r.skipped_open.len()
                    );
                    if !r.needs_admin.is_empty() {
                        t += &format!(", needs admin {}", r.needs_admin.len());
                    }
                    if !r.note.is_empty() {
                        t += &format!(" ({})", r.note);
                    }
                    l.push(t);
                }
                l.extend(task.iter().filter(|t| !t.next_run.is_empty()).map(|t| format!("Next run: {}", t.next_run)));
                if !l.is_empty() {
                    out.push(muted(l.join("\n")));
                }
                out.push(text("What to update").with(vec![self.choice("background-mode")]));
                out.push(muted(
                    "Runs as you (no admin). Apps that are open are skipped. Updates that need admin (apps that install a Windows \
                     service) wait for you to open Storely.",
                ));
            }
        }
        #[rustfmt::skip]
        out.extend([
            self.switch("background_desktop", s.background_desktop, "Also update desktop apps installed from the Store",
                "Discord, Teams and the like - using the Store's own installer recipe (SHA-256 checked)."),
            heading("Updating"),
            self.switch("check_on_start", s.check_on_start, "Check for updates when Storely opens",
                "Asks Microsoft for new versions of every app (~10 s)."),
            self.switch("close_apps", s.close_apps, "Close apps automatically to update them", "Otherwise you're asked when an app is open."),
            self.switch("keep_rollback", s.keep_rollback, "Keep the previous version so I can roll back",
                "Saves each installed package (uses disk space - big apps can be several hundred MB each)."),
            self.switch("pause_on_metered", s.pause_on_metered, "Wait for an unmetered connection",
                "Downloads pause on metered or capped connections (phone hotspot) and carry on later."),
            self.switch("pause_on_battery", s.pause_on_battery, "Wait until the PC is plugged in",
                "On a laptop running on battery, downloads and background updates wait for the charger."),
            self.switch("ask_new_permissions", s.ask_new_permissions, "Ask me before updates that add permissions",
                "If a new version wants more access (camera, microphone, your files, full desktop access...), it waits in Downloads \
                 for your OK. The Microsoft Store never tells you this."),
            self.switch("winget", s.winget, "Also update my other programs (winget)",
                "Chrome, 7-Zip, Steam, Zoom... through winget, Microsoft's package manager. Installers that need admin ask for it \
                 themselves."),
            self.switch("notify", s.notify, "Notifications", "Tell me when updates finish, fail, or the installer jams."),
            self.switch("watchdog", s.watchdog, "Watch for installer jams", "Checks every 5 minutes."),
        ]);
        let quiet = s.quiet_hours.len() == 2;
        let mut q = self.switch("quiet", quiet, "Quiet hours", "No background installs or notifications between these times.");
        if quiet {
            q.buttons = vec![self.choice("quiet-from"), self.choice("quiet-to")];
        }
        out.push(q);
        self.drives(&mut out);
        out.push(heading("Appearance"));
        debug_assert!(THEMES.len() == 3);
        out.push(text("Theme").with(vec![self.choice("theme")]));
        self.own_updates(&mut out);
        out.push(heading("Held-back apps"));
        if s.holds.is_empty() {
            out.push(muted("None. Use Hold in any app's menu to stop it updating, or to skip one bad version."));
        }
        for (f, what) in &s.holds {
            let t = self.engine.app(f).map_or_else(|| f.clone(), |a| a.title());
            let how = if what == "all" { "never update".into() } else { format!("skip version {what}") };
            out.push(muted(format!("{t}  -  {how}")).with(vec![Btn::new("Release", format!("release {f}"))]));
        }
        out.push(heading("Region"));
        out.push(muted("Prices, charts and which apps you can get. Normally the same as Windows' region.").with(vec![self.choice("market")]));
        if *INSTALLED {
            out.push(heading("Store links"));
            let to = if win::store_links_ours() {
                "Storely."
            } else {
                "the Microsoft Store. Pick Storely for 'ms-windows-store' to open them here instead."
            };
            out.push(
                muted(format!("Links to the Microsoft Store (on websites, in Settings, in other apps) open in {to}"))
                    .with(vec![Btn::new("Choose in Windows Settings...", "link-settings")]),
            );
        }
        out.push(heading("Files"));
        out.push(muted("Logs, history and cache").with(vec![Btn::new("Open Storely's data folder", "data-folder")]));
        out.push(heading("About").with(vec![
            Btn::new("Licences", "licences").flat(),
            Btn::new("Storely on GitHub", "url https://github.com/Ryuu3rs/storely").flat(),
        ]));
        let ready = match self.untrusted {
            None => "checking...",
            Some(false) => "ready (only admins can change these files).",
            Some(true) => "off - this copy can be changed without admin rights. Use the installed Storely.",
        };
        out.push(muted(format!(
            "Storely {VERSION}\nInstalled in {}\nAdmin actions: {ready}\nUses Microsoft's own Store catalogue and delivery servers; \
             not affiliated with Microsoft.",
            ROOT.display()
        )));
        out.push(Block::new(Kind::MadeWith, ""));
        out
    }

    fn drives(&self, out: &mut Vec<Block>) {
        out.push(heading("Where apps install"));
        let all = match &self.volumes {
            Load::Busy => return out.push(muted("Reading drives...")),
            Load::Failed(e) => return out.push(muted(format!("Couldn't read Windows' app drives: {e}"))),
            Load::Done(v) => v,
        };
        let line = |v: &crate::volumes::Volume| {
            let mut t = format!("{}  {} free", v.label(), size(v.free));
            for (on, what) in [
                (v.is_default, "Windows' default"),
                (v.is_offline, "offline"),
                (v.wrong_disk, "stale record (another disk has this drive's ID - fix in Settings > Apps > Advanced app settings)"),
            ] {
                if on {
                    t += &format!("  \u{b7}  {what}");
                }
            }
            t
        };
        out.push(muted(all.iter().map(line).collect::<Vec<_>>().join("\n")));
        out.push(text("Storely installs new apps to").with(vec![self.choice("volume")]));
        out.push(muted(
            "Updates stay wherever the app already is. Big games are the usual reason to pick another drive. To move an installed \
             app, use Move to another drive in its menu.",
        ));
        let others = self.usable().into_iter().filter(|v| !v.is_default);
        let b: Vec<Btn> = others
            .filter_map(|v| Some(Btn::new(format!("Use {}:", v.drive?), format!("volume-default {}", v.drive?)).icon("shield")))
            .collect();
        if !b.is_empty() {
            out.push(muted("Windows' default drive for every app (needs admin: Windows asks once)").with(b));
        }
    }

    fn own_updates(&self, out: &mut Vec<Block>) {
        out.push(heading("Storely updates"));
        let mut b = vec![];
        let t = match &self.release {
            None => {
                b.push(Btn::new("Check now", "self-check"));
                format!("You have Storely {VERSION}. New versions come from GitHub, checked against Storely's own signature before they install.")
            }
            Some(r) => {
                let ready = self.ready.as_ref().is_some_and(|x| x.0 == r.version);
                b.push(Btn::new("Install now", "self-now").icon("shield").accent(true));
                b.push(if ready { Btn::new("Don't install it", "self-cancel") } else { Btn::new("Install when I close Storely", "self-close") });
                b.push(Btn::new("Skip this version", "self-skip"));
                if ready {
                    format!("Storely {} is downloaded and checked. It installs when you close Storely (Windows asks for admin once).", r.version)
                } else {
                    format!("Storely {} is available.", r.version)
                }
            }
        };
        out.push(muted(t).with(b));
        if let Some(r) = self.release.as_ref().filter(|r| !r.notes.is_empty()) {
            out.push(Block::new(Kind::Copy, cut(&r.notes, 1500)));
        }
        out.push(text("When there's a new Storely").with(vec![self.choice("self-update")]));
    }
}

fn cut(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn progress(i: &Item) -> Option<f32> {
    match i.state {
        State::Downloading if i.total > 0.0 => Some((i.done / i.total).clamp(0.0, 1.0) as f32),
        State::Downloading | State::Waiting | State::Installing => Some(BUSY),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::{app, main_with};
    use crate::view::Kind;

    fn all(b: &[Block]) -> String {
        b.iter().map(|b| format!("{}|{}|{}\n", b.text, b.sub, b.status)).collect()
    }

    #[test]
    fn every_page_draws_with_and_without_data() {
        for apps in [vec![], vec![app("A", "1.0.0.0", "2.0.0.0"), app("B", "1.0.0.0", "1.0.0.0")]] {
            let (mut m, _rx, _) = main_with(apps);
            for p in ["home", "updates", "library", "downloads", "wishlist", "health", "settings"] {
                m.act(&format!("page {p}"), (0.0, 0.0));
                assert_eq!(m.page.key(), p);
                assert!(m.blocks().len() >= 2, "{p}");
            }
            m.act("chart top_free_apps|Music", (0.0, 0.0));
            assert_eq!(m.blocks()[0].text, "Top free apps - Music");
            m.act("category Music", (0.0, 0.0));
            assert!(m.blocks().len() == 4);
            m.page = Page::Search;
            assert!(all(&m.blocks()).contains("Nothing found"));
        }
    }

    /// An app's page with everything on it, without asking Microsoft.
    fn on_app_page(m: &mut Main) {
        let a = m.engine.app("A_8wekyb3d8bbwe").unwrap();
        let mut p = (*a.product.clone().unwrap()).clone();
        p.screenshots = ["a", "b", "c"].map(|n| format!("https://i/{n}")).to_vec();
        p.shot_sizes = vec![(1920, 1080), (1080, 1920)];
        p.hero_url = Some("https://i/art".into());
        (p.rating, p.rating_count, p.category) = (Some(4.5), 12_345, "Music".into());
        p.description = "words ".repeat(300);
        m.detail = Some(crate::app::Detail {
            id: p.product_id.clone(),
            product: Some(p.into()),
            app: Some(a),
            desk: None,
            details: Load::Done(crate::browse::Details { age: "PEGI 3".into(), ..Default::default() }),
            reviews: vec![crate::browse::Review { rating: 4, title: "Good".into(), ..Default::default() }],
            perms: vec![],
            more: false,
        });
        m.go(Page::App);
    }

    #[test]
    fn app_page_shows_pictures_in_their_own_shape() {
        let (mut m, _rx, _) = main_with(vec![app("A", "1.0.0.0", "2.0.0.0")]);
        on_app_page(&mut m);
        let b = m.blocks();
        let of = |k: Kind| b.iter().find(|b| b.kind == k).unwrap();
        assert_eq!(of(Kind::App).tiles[0].pic.url.as_deref(), Some("https://i/art"));
        assert_eq!(of(Kind::Shots).tiles.iter().map(|t| t.wide).collect::<Vec<_>>(), [533.0, 169.0, 533.0]);
        let n = &of(Kind::Stats).tiles;
        assert_eq!((n[0].title.as_str(), n[0].sub.as_str(), n[0].badge.as_str()), ("4.5", "12,345 ratings", "star"));
        assert_eq!((of(Kind::Review).progress, of(Kind::Facts).tiles[0].title.as_str()), (Some(4.0), "PEGI 3"));
        let long = |m: &Main| m.blocks().iter().filter(|b| b.kind == Kind::Copy).map(|b| b.text.len()).max().unwrap();
        assert!(long(&m) < 710);
        m.act("more-text", (0.0, 0.0));
        assert!(long(&m) > 1700);
    }

    #[test]
    fn the_viewer_stays_within_the_pictures() {
        let (mut m, _rx, _) = main_with(vec![app("A", "1.0.0.0", "2.0.0.0")]);
        m.act("shot 0", (0.0, 0.0));
        assert_eq!(m.viewer, None, "no app open");
        on_app_page(&mut m);
        for (act, at) in [
            ("shot 9", None), ("shot x", None), ("shot-next", None), ("shot-prev", None), ("shot 1", Some(1)), ("shot-next", Some(2)),
            ("shot-next", Some(2)), ("shot-prev", Some(1)), ("shot-prev", Some(0)), ("shot-prev", Some(0)), ("shot-close", None),
        ] {
            m.act(act, (0.0, 0.0));
            assert_eq!(m.viewer, at, "{act}");
        }
        m.act("shot 1", (0.0, 0.0));
        m.act("page home", (0.0, 0.0));
        assert_eq!(m.viewer, None, "gone with the page");
    }

    /// Every button on every page must do something `act` knows.
    #[test]
    fn no_dead_buttons() {
        let (mut m, _rx, _) = main_with(vec![app("A", "1.0.0.0", "2.0.0.0")]);
        m.extras_open = true;
        let source = include_str!("app.rs");
        let mut acts = std::collections::BTreeSet::new();
        for p in ["home", "updates", "library", "downloads", "health", "settings", "app"] {
            if p == "app" { on_app_page(&mut m) } else { m.act(&format!("page {p}"), (0.0, 0.0)) }
            for b in m.blocks() {
                acts.insert(b.act.clone());
                acts.extend(b.buttons.iter().map(|x| x.act.clone()));
                acts.extend(b.tiles.iter().map(|x| x.act.clone()));
            }
        }
        m.act("menu A_8wekyb3d8bbwe", (0.0, 0.0));
        acts.extend(m.menu.iter().map(|i| i.act.clone()));
        acts.remove("");
        assert!(acts.len() > 40);
        for a in acts {
            let verb = a.split(' ').next().unwrap();
            assert!(source.contains(&format!("\"{verb}\"")), "{a}");
        }
    }

    #[test]
    fn rows_say_what_is_going_on() {
        let (mut m, _rx, _) = main_with(vec![app("A", "1.0.0.0", "2.0.0.0")]);
        let a = m.engine.app("A_8wekyb3d8bbwe").unwrap();
        let r = m.row(&a);
        assert!(r.sub.contains("Maker") && r.sub.contains("1.0.0.0  \u{2192}  2.0.0.0") && r.buttons[0].text == "Update");
        m.failures.insert(a.family.clone(), ("short".into(), "full".into()));
        let r = m.row(&a);
        assert_eq!((r.status.as_str(), r.tone, r.buttons[0].text.as_str(), r.tip.as_str()), ("short", Tone::Bad, "Retry", "full"));
        m.queue.add_store(&a, false, "");
        let r = m.row(&a);
        assert_eq!((r.status.as_str(), r.buttons[0].text.as_str(), r.progress), ("Queued", "Cancel", None));
    }

    #[test]
    fn numbers_agree_everywhere() {
        let (mut m, _rx, _) = main_with(vec![app("A", "1.0.0.0", "2.0.0.0"), app("B", "1.0.0.0", "3.0.0.0")]);
        m.last_check = 1_700_000_000;
        let (home, _) = (m.home(), ());
        assert!(home[0].sub.starts_with("2 updates ready") && home[0].buttons[0].text == "Update all (2)");
        assert!(m.updates()[0].buttons[1].text == "Update all (2)" && m.tray_tip().contains("2 app updates"));
        m.act("hold A_8wekyb3d8bbwe|all", (0.0, 0.0));
        assert!(all(&m.updates()).contains("Held back (1)") && m.home()[0].sub.starts_with("1 update ready"));
    }

    #[test]
    fn library_filters_and_sorts() {
        let (mut m, _rx, _) = main_with(vec![app("Bee", "1.0.0.0", "1.0.0.0"), app("Ant", "1.0.0.0", "1.0.0.0"), app("Cat", "1.0.0.0", "2.0.0.0")]);
        let names = |m: &Main| m.library().iter().filter(|b| b.kind == Kind::Row).map(|b| b.text[..3].to_string()).collect::<Vec<_>>();
        assert_eq!(names(&m), ["Ant", "Bee", "Cat"]);
        m.sort = 1;
        assert_eq!(names(&m), ["Cat", "Ant", "Bee"]);
        m.sort = 3;
        m.sizes = [("Bee_8wekyb3d8bbwe".to_string(), 9 << 30)].into();
        assert_eq!(names(&m)[0], "Bee");
        m.act("filter an", (0.0, 0.0));
        assert_eq!(names(&m), ["Ant"]);
    }

    #[test]
    fn long_descriptions_open_short() {
        assert_eq!(tidy("a \r\n\r\n\r\n\r\nb\r\n"), "a\n\nb");
        assert_eq!(opening("short"), "short");
        let long = "word ".repeat(400);
        let o = opening(&long);
        assert!(o.ends_with("word...") && o.len() <= 703);
        let lines = "a line of text.\n".repeat(40);
        assert_eq!(opening(&lines).lines().count(), 8);
        assert!(opening(&lines).ends_with("text..."));
        let odd = "\u{1f600}".repeat(900);
        assert!(opening(&odd).chars().count() == 703, "no spaces, and never cut inside a character");
    }

    #[test]
    fn facts_read_well() {
        assert_eq!((thousands(7), thousands(1234), thousands(136_622), thousands(1_000_000)), ("7".into(), "1,234".into(), "136,622".into(), "1,000,000".into()));
        assert_eq!((sentence("PARENTAL GUIDANCE").as_str(), sentence("PEGI 3").as_str(), sentence("For all").as_str()), ("Parental guidance", "PEGI 3", "For all"));
        let r = |l: &str, n: &str, v: &str| (l.to_string(), n.to_string(), v.to_string());
        let all = [r("Minimum", "OS", "Windows 10"), r("Minimum", "Mouse", "Not specified"), r("Minimum", "Memory", "4 GB"), r("Recommended", "OS", "Windows 10"), r("Recommended", "Memory", "8 GB")];
        let want = [("OS", "Windows 10"), ("Memory", "4 GB"), ("Memory (recommended)", "8 GB")];
        assert_eq!(needs(&all), want.map(|(a, b)| (a.to_string(), b.to_string())));
    }

    #[test]
    fn package_names_become_readable() {
        let (m, _rx, _) = main_with(vec![app("A", "1.0.0.0", "1.0.0.0")]);
        assert_eq!(m.app_name("5319275A.WhatsAppDesktop_cv1g1gvanyjgm"), "Whats App Desktop");
        assert_eq!(m.app_name("a_8wekyb3d8bbwe"), "A title");
        assert_eq!(m.app_name(""), "");
    }

    #[test]
    fn unsafe_publisher_links_are_not_offered() {
        use crate::app::Detail;
        use crate::browse::Details;
        let (mut m, _rx, _) = main_with(vec![]);
        let det = Details { website: "file:///c:/x.exe".into(), support: "https://ok.example".into(), ..Default::default() };
        m.detail = Some(Detail {
            id: "9X".into(),
            product: None,
            app: None,
            desk: None,
            details: Load::Done(det),
            reviews: vec![],
            perms: vec![], more: false,
        });
        m.page = Page::App;
        let acts: Vec<String> = m.blocks().iter().flat_map(|b| b.buttons.iter().map(|x| x.act.clone())).collect();
        assert!(acts.contains(&"url https://ok.example".to_string()) && !acts.iter().any(|a| a.contains("file:")));
    }
}
