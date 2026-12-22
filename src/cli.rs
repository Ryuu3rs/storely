//! Storely from a terminal.

use std::io::Write;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use storely::engine::{App, Engine};
use storely::error::{Error, Result};
use storely::{background, health, log, paths, settings, storequeue, winget};

const HELP: &str = "Storely from a terminal.
  storely-cli list | updates | update <name-or-family> [--close] | queue | health | selftest
  storely-cli auto                  one background pass (same as Storely.exe --auto)
  storely-cli export <file.json>    save the list of Store apps on this PC
  storely-cli import <file.json>    install everything in that list that is missing (Store apps)
Add --json to list, updates, queue, health or selftest for machine-readable output.";

/// println! that doesn't mind the reader going away (storely-cli list | more)
macro_rules! say {
    ($($t:tt)*) => {{ let _ = writeln!(std::io::stdout(), $($t)*); }};
}

fn emit(v: Value) -> i32 {
    say!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
    0
}

fn find(apps: Vec<App>, key: &str) -> Option<App> {
    let key = key.to_lowercase();
    let (title, family) = (|a: &App| a.title().to_lowercase(), |a: &App| a.family.to_lowercase());
    let hit = apps
        .iter()
        .find(|a| title(a) == key || family(a) == key)
        .or_else(|| apps.iter().find(|a| family(a).starts_with(&key)))
        .or_else(|| apps.iter().filter(|a| title(a).contains(&key) || family(a).contains(&key)).min_by_key(|a| title(a).len()));
    hit.cloned()
}

fn cut(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn main() {
    log::install_crash_handler();
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let n = args.len();
    args.retain(|a| a != "--json");
    let code = run(&args, args.len() != n).unwrap_or_else(|e| {
        eprintln!("{e}");
        1
    });
    std::process::exit(code);
}

fn run(args: &[String], as_json: bool) -> Result<i32> {
    let cmd = args.first().map_or("updates", String::as_str);
    let arg = || args.get(1).ok_or_else(|| Error::msg(HELP));
    let s = settings::load();
    match cmd {
        "--version" | "version" => {
            say!("Storely {}", paths::VERSION);
            return Ok(0);
        }
        "auto" => return Ok(emit(json!(background::run(&s)))),
        "selftest" => {
            let r = health::selftest(&s.market);
            if as_json {
                return Ok(emit(json!(r)));
            }
            for c in &r {
                say!("  {} {:48} {:6} ms  {}", if c.ok { "OK  " } else { "FAIL" }, c.name, c.ms, c.detail);
            }
            return Ok(i32::from(!r.iter().all(|c| c.ok)));
        }
        "queue" => {
            let q = storequeue::items();
            if as_json {
                return Ok(emit(json!(q)));
            }
            for i in q {
                say!("{}  {:55} {:20} {:5.1}%  {}", i.product_id, i.family, i.state, i.percent, i.error);
            }
            return Ok(0);
        }
        "health" => {
            let h = health::status();
            let services: serde_json::Map<String, Value> = h.services.iter().map(|(n, s)| (n.to_string(), json!(s))).collect();
            if as_json {
                return Ok(emit(json!({"services": services, "healthy": h.healthy(), "stuck": h.stuck, "store_queue": h.store_queue})));
            }
            say!("services: {}", h.services.iter().map(|(n, s)| format!("{n} {s}")).collect::<Vec<_>>().join(", "));
            say!("stuck installer jobs:{}", if h.stuck.is_empty() { " none" } else { "" });
            h.stuck.iter().for_each(|j| say!("  {}  {}  {:.0} min", j.package, j.operation, j.minutes));
            say!("store queue:{}", if h.store_queue.is_empty() { " empty" } else { "" });
            h.store_queue.iter().for_each(|i| say!("  {}  {}", i.family, i.state));
            return Ok(0);
        }
        "list" | "updates" => {}
        "update" | "export" | "import" => {
            arg()?;
        }
        _ => {
            say!("{HELP}");
            return Ok(2);
        }
    }
    let e = Engine::new(&s);
    let t = Instant::now();
    e.scan(|_, _| {})?;
    let sorted = || {
        let mut a = e.apps();
        a.sort_by_key(|a| a.title().to_lowercase());
        a
    };
    if !as_json {
        say!("{} Store apps ({:.1}s)", e.apps().len(), t.elapsed().as_secs_f64());
    }
    let version = |a: &App| a.installed.as_ref().map(|i| i.version_str()).unwrap_or_default();
    let product = |a: &App| a.product.as_ref().map(|p| p.product_id.clone()).unwrap_or_default();
    match cmd {
        "list" if as_json => {
            let row = |a: App| json!({"title": a.title(), "family": a.family, "version": version(&a), "product_id": product(&a)});
            return Ok(emit(sorted().into_iter().map(row).collect()));
        }
        "list" => {
            sorted().iter().for_each(|a| say!("  {:40} {:18} {}", cut(&a.title(), 40), version(a), a.family));
            return Ok(0);
        }
        "export" => {
            let apps: Vec<Value> = e
                .apps()
                .iter()
                .filter(|a| a.product.is_some())
                .map(|a| json!({"family": a.family, "product_id": product(a), "title": a.title()}))
                .collect();
            std::fs::write(arg()?, serde_json::to_vec_pretty(&json!({ "apps": apps }))?)?;
            say!("saved {} apps to {}", apps.len(), arg()?);
            return Ok(0);
        }
        "import" => return import(&e, &std::fs::read(arg()?)?),
        _ => {}
    }
    let t = Instant::now();
    e.check_all(|_, _| {});
    if !as_json {
        say!("checked ({:.1}s)", t.elapsed().as_secs_f64());
    }
    if cmd == "update" {
        let Some(mut app) = find(e.apps(), arg()?) else { return Err(Error::msg("no such app")) };
        let last = Mutex::new(None::<Instant>);
        let report = |stage: &str, done: u64, total: u64, msg: &str| {
            let mut l = last.lock().unwrap_or_else(|e| e.into_inner());
            if stage != "download" || done == total || l.is_none_or(|t| t.elapsed() > Duration::from_secs(3)) {
                say!("  [{stage}] {msg}");
                *l = Some(Instant::now());
            }
        };
        let v = e.update(&mut app, args.iter().any(|a| a == "--close"), &report, &AtomicBool::new(false))?;
        say!("OK {} {v}", app.title());
        return Ok(0);
    }
    let (apps, frameworks) = (sorted(), e.framework_updates());
    let others = if s.winget && winget::exe().is_some() { winget::list_upgrades()? } else { vec![] };
    let size = |a: &App| a.latest.as_ref().map_or(0, |l| l.size);
    if as_json {
        let up = |a: &App| json!({"title": a.title(), "family": a.family, "from": a.current_str(), "to": a.latest_str(), "size": size(a)});
        let held = |a: &App| json!({"title": a.title(), "family": a.family, "hold": a.held});
        return Ok(emit(json!({
            "store": apps.iter().filter(|a| a.update_available()).map(up).collect::<Vec<_>>(),
            "held": apps.iter().filter(|a| a.is_held()).map(held).collect::<Vec<_>>(),
            "frameworks": frameworks.iter()
                .map(|(h, p)| json!({"name": h.name, "arch": h.arch, "from": h.version_str(), "to": p.version_str()}))
                .collect::<Vec<_>>(),
            "winget": others,
        })));
    }
    for a in &apps {
        let title = cut(&a.title(), 36);
        if a.update_available() {
            say!("  UPDATE  {title:36} {} -> {}  ({:.0} MB)", a.current_str(), a.latest_str(), size(a) as f64 / 1048576.0);
        } else if a.is_held() {
            say!("  HELD    {title:36} {}", a.held);
        } else if !a.check_error.is_empty() && a.product.is_some() {
            say!("  ?       {title:36} {}", cut(&a.check_error, 80));
        }
    }
    for (h, p) in &frameworks {
        say!("  RUNTIME {:36} {} -> {}  ({})", cut(&h.name, 36), h.version_str(), p.version_str(), h.arch);
    }
    others.iter().for_each(|o| say!("  WINGET  {:36} {} -> {}", cut(&o.name, 36), o.version, o.available));
    Ok(0)
}

fn import(e: &Engine, file: &[u8]) -> Result<i32> {
    let v: Value = serde_json::from_slice(file)?;
    let want: Vec<(&str, &str, &str)> = v["apps"]
        .as_array()
        .ok_or_else(|| Error::msg("that isn't a list saved by Storely"))?
        .iter()
        .filter_map(|w| Some((w["family"].as_str()?, w["product_id"].as_str()?, w["title"].as_str().unwrap_or("?"))))
        .collect();
    let missing: Vec<_> = want.iter().filter(|w| !w.1.is_empty() && e.app(w.0).is_none()).collect();
    say!("{} of {} not installed here", missing.len(), want.len());
    let mut failed = 0;
    for (_, id, title) in missing {
        let go = || {
            let mut app = e.app_for_product(e.catalog.product(id, false)?);
            e.update(&mut app, false, &storely::engine::quiet, &AtomicBool::new(false))
        };
        match go() {
            Ok(v) => say!("  {title}: {v}"),
            Err(x) => {
                failed = 1;
                say!("  {title}: FAILED {x}");
            }
        }
    }
    Ok(failed)
}
