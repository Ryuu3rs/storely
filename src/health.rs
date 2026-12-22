//! Is Windows' app installer healthy? Finds jobs that started and never finished (the jam), service state, Store queue.
//! Reads Windows' event log directly instead of searching the message text through PowerShell.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;
use windows::Win32::System::EventLog::*;
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::core::PCWSTR;

use crate::error::{Error, Result};
use crate::storequeue::{self, QueueItem};
use crate::win;

const STUCK_MINUTES: f64 = 10.0;
pub const SERVICES: [&str; 5] = ["AppXSvc", "InstallService", "ClipSVC", "wuauserv", "DoSvc"];

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StuckJob {
    pub package: String,
    pub operation: String,
    /// seconds since 1970
    pub started: f64,
    pub minutes: f64,
}

impl StuckJob {
    pub fn family(&self) -> String {
        match (self.package.split('_').next(), self.package.rsplit('_').next()) {
            (Some(a), Some(b)) if self.package.contains('_') => format!("{a}_{b}"),
            _ => self.package.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Event {
    id: u32,
    time: f64,
    package: String,
    /// 1 = add, 6 = register...; None when the event doesn't say (404)
    operation: Option<u32>,
}

struct Handle(EVT_HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        let _ = unsafe { EvtClose(self.0) };
    }
}

/// 607 = a job was taken off the queue and is running; 400/401/404 = finished / failed.
fn events(hours: u64) -> Result<Vec<Event>> {
    let query = format!(
        "*[System[(EventID=607 or EventID=400 or EventID=401 or EventID=404) and TimeCreated[timediff(@SystemTime) <= {}]]]",
        hours * 3_600_000
    );
    let paths = [
        "Event/System/EventID", "Event/System/TimeCreated/@SystemTime", "Event/EventData/Data[@Name='PackageFullName']",
        "Event/EventData/Data[@Name='DeploymentOperation']",
    ]
    .map(win::wide);
    let paths = paths.each_ref().map(|p| PCWSTR(p.as_ptr()));
    let mut out = vec![];
    unsafe {
        let ctx = Handle(EvtCreateRenderContext(Some(&paths), EvtRenderContextValues.0)?);
        let q = Handle(EvtQuery(
            None,
            &win::wide("Microsoft-Windows-AppXDeploymentServer/Operational"),
            &win::wide(query),
            EvtQueryChannelPath.0 | EvtQueryReverseDirection.0,
        )?);
        let mut batch = [0isize; 64];
        while out.len() < 4000 {
            let mut n = 0;
            if EvtNext(q.0, &mut batch, 2000, 0, &mut n).is_err() {
                break;
            }
            for e in &batch[..n as usize] {
                let e = Handle(EVT_HANDLE(*e));
                out.extend(read(&ctx, &e));
            }
        }
    }
    Ok(out)
}

#[allow(non_upper_case_globals)] // Microsoft's names
unsafe fn read(ctx: &Handle, e: &Handle) -> Option<Event> {
    let mut buf = vec![0u64; 1024];
    let (mut used, mut count) = (0, 0);
    unsafe {
        let mut go = |b: &mut Vec<u64>| {
            EvtRender(Some(ctx.0), e.0, EvtRenderEventValues.0, (b.len() * 8) as u32, Some(b.as_mut_ptr() as _), &mut used, &mut count)
        };
        if go(&mut buf).is_err() {
            buf.resize(8192, 0);
            go(&mut buf).ok()?;
        }
        let v = std::slice::from_raw_parts(buf.as_ptr() as *const EVT_VARIANT, count as usize);
        let num = |v: &EVT_VARIANT| match EVT_VARIANT_TYPE(v.Type as i32) {
            EvtVarTypeUInt16 => Some(u32::from(v.Anonymous.UInt16Val)),
            EvtVarTypeUInt32 | EvtVarTypeInt32 | EvtVarTypeHexInt32 => Some(v.Anonymous.UInt32Val),
            EvtVarTypeUInt64 | EvtVarTypeInt64 | EvtVarTypeHexInt64 => Some(v.Anonymous.UInt64Val as u32),
            EvtVarTypeString => v.Anonymous.StringVal.to_string().ok()?.trim().parse().ok(),
            _ => None,
        };
        let text = match EVT_VARIANT_TYPE(v.get(2)?.Type as i32) {
            EvtVarTypeString => v[2].Anonymous.StringVal.to_string().ok()?,
            _ => return None,
        };
        Some(Event {
            id: num(v.first()?)?,
            time: v.get(1)?.Anonymous.FileTimeVal as f64 / 1e7 - 11_644_473_600.0,
            package: package_in(&text)?,
            operation: num(v.get(3)?),
        })
    }
}

fn package_in(s: &str) -> Option<String> {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)[A-Za-z0-9.\-]+_[\d.]+_[^_\s]*_[^_\s]*_[a-z0-9]{13}").unwrap());
    RE.find(s).map(|m| m.as_str().to_lowercase())
}

/// Jobs that started but never logged success or failure, oldest first. Matched by operation + package (activity ids
/// are not shared between the two), keeping only the latest start of each.
fn stuck(events: &[Event], now: f64, boot: f64) -> Vec<StuckJob> {
    let mut starts: HashMap<(&str, Option<u32>), f64> = HashMap::new();
    let mut ends: HashMap<(&str, Option<u32>), f64> = HashMap::new();
    let latest = |m: &mut HashMap<_, f64>, k, t: f64| {
        let e = m.entry(k).or_insert(t);
        *e = e.max(t);
    };
    for e in events {
        if e.id == 607 {
            latest(&mut starts, (e.package.as_str(), e.operation), e.time);
        } else {
            latest(&mut ends, (e.package.as_str(), None), e.time);
        }
    }
    let mut out: Vec<StuckJob> = starts
        .into_iter()
        .filter(|((p, _), t)| ends.get(&(*p, None)).is_none_or(|end| end < t) && *t >= boot)
        .map(|((p, op), t)| StuckJob {
            package: p.to_string(),
            operation: match op {
                Some(1) => "add",
                Some(6) => "register",
                _ => "install",
            }
            .into(),
            started: t,
            minutes: (now - t) / 60.0,
        })
        .filter(|j| j.minutes >= STUCK_MINUTES)
        .collect();
    out.sort_by(|a, b| a.started.total_cmp(&b.started));
    out
}

pub fn installer_jobs() -> Vec<StuckJob> {
    let now = win::now_f();
    let boot = now - unsafe { GetTickCount64() } as f64 / 1000.0;
    match events(12) {
        Ok(e) => stuck(&e, now, boot),
        Err(e) => {
            crate::log::warn(&format!("couldn't read the installer's event log: {e}"));
            vec![]
        }
    }
}

pub fn services() -> Vec<(&'static str, &'static str)> {
    SERVICES.iter().filter_map(|n| Some((*n, win::service_status(n)?.0))).collect()
}

pub struct Status {
    pub services: Vec<(&'static str, &'static str)>,
    pub stuck: Vec<StuckJob>,
    pub store_queue: Vec<QueueItem>,
}

impl Status {
    pub fn healthy(&self) -> bool {
        self.stuck.is_empty() && !self.store_queue.iter().any(QueueItem::problem)
    }
}

pub fn status() -> Status {
    let store_queue = storequeue::items().into_iter().filter(|i| !i.over()).collect();
    Status { services: services(), stuck: installer_jobs(), store_queue }
}

#[derive(Serialize)]
pub struct Check {
    pub name: &'static str,
    pub ok: bool,
    pub ms: u64,
    pub detail: String,
}

/// Can we reach each Microsoft service Storely depends on? (They're undocumented and can change.)
pub fn selftest(market: &str) -> Vec<Check> {
    let run = |name, f: &dyn Fn() -> Result<String>| {
        let t = std::time::Instant::now();
        let r = f();
        let ok = r.is_ok();
        Check { name, ok, ms: t.elapsed().as_millis() as u64, detail: r.unwrap_or_else(|e| e.to_string()) }
    };
    vec![
        run("Store catalogue (app details, update lookups)", &|| {
            let p = crate::catalog::Catalog::new(market).product("9WZDNCRFJBMP", true)?;
            if p.title.is_empty() { Err(Error::msg("answered, but without product details")) } else { Ok("ok".into()) }
        }),
        run("Store search and charts", &|| match crate::browse::Browse::new(market).search("calculator", "all", "all", None)?.0.len() {
            0 => Err(Error::msg("answered, but found nothing")),
            n => Ok(format!("{n} results")),
        }),
        run("Windows Update delivery (downloads)", &|| crate::fe3::cookie().map(|_| "ok".into())),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: &str = "foo.app_1.0.0.0_x64__8wekyb3d8bbwe";

    fn ev(id: u32, minutes_ago: f64, op: Option<u32>) -> Event {
        Event { id, time: 1e6 - minutes_ago * 60.0, package: P.into(), operation: op }
    }

    #[test]
    fn a_job_without_an_end_is_stuck() {
        let s = stuck(&[ev(607, 30.0, Some(1))], 1e6, 0.0);
        assert_eq!((s.len(), s[0].operation.as_str(), s[0].minutes.round()), (1, "add", 30.0));
        assert_eq!(s[0].family(), "foo.app_8wekyb3d8bbwe");
    }

    #[test]
    fn finished_failed_recent_or_before_restart_is_not() {
        for end in [400, 401, 404] {
            assert!(stuck(&[ev(607, 30.0, Some(1)), ev(end, 29.0, (end != 404).then_some(1))], 1e6, 0.0).is_empty());
        }
        assert!(stuck(&[ev(607, 5.0, Some(1))], 1e6, 0.0).is_empty(), "still within a normal install's time");
        assert!(stuck(&[ev(607, 30.0, Some(1))], 1e6, 1e6 - 60.0).is_empty(), "started before Windows restarted");
    }

    #[test]
    fn only_the_latest_start_counts() {
        assert!(stuck(&[ev(607, 90.0, Some(1)), ev(607, 30.0, Some(1)), ev(400, 29.0, Some(1))], 1e6, 0.0).is_empty());
        assert_eq!(stuck(&[ev(607, 90.0, Some(1)), ev(400, 89.0, Some(1)), ev(607, 30.0, Some(1))], 1e6, 0.0).len(), 1);
    }

    #[test]
    fn this_pcs_log_and_services_are_readable() {
        assert!(events(24 * 30).is_ok());
        assert!(services().iter().any(|s| s.0 == "AppXSvc"));
    }
}
