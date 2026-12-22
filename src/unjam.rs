//! Getting a stuck install moving again: cancel the Store's stuck item, clear stuck installer jobs (admin), update.

use std::sync::atomic::AtomicBool;

use crate::engine::{App, Engine, Report};
use crate::error::Result;
use crate::health::{self, StuckJob};
use crate::{admin, storequeue};

/// `app` None = everything. `deep` = clear the installer even when no stuck job is seen. Returns what was done.
pub fn unjam(e: &Engine, app: Option<&mut App>, deep: bool, close_app: bool, report: Report, cancel: &AtomicBool) -> Result<String> {
    let mut steps = vec![];
    report("unjam", 0, 0, "Cancelling the Store's stuck item");
    let family = app.as_ref().map(|a| a.family.clone());
    let cancelled = family.as_deref().map_or_else(storequeue::cancel_all, storequeue::cancel);
    if !cancelled.is_empty() {
        steps.push(format!("Cancelled in the Store's queue: {}", cancelled.join(", ")));
    }
    report("unjam", 0, 0, "Looking for stuck installer jobs");
    let name = app.as_ref().map(|a| a.package_name());
    if deep || needs_admin(name.as_deref(), &health::installer_jobs()) {
        report("unjam", 0, 0, "Clearing the installer (approve the admin prompt)");
        let r = admin::unjam(family.as_deref());
        steps.extend(r.steps);
        steps.extend(r.errors.iter().map(|e| format!("problem: {e}")));
    } else {
        steps.push("Windows' installer had no stuck job for this app".into());
    }
    if let Some(a) = app
        && a.product.is_some()
    {
        e.check(a);
        if a.update_available() || a.installed.is_none() {
            report("unjam", 0, 0, "Updating");
            steps.push(format!("Updated to {}", e.update(a, close_app, report, cancel)?));
        }
    }
    Ok(steps.join("\n"))
}

/// Only bother the user with an admin prompt when something of this app's is stuck (or they asked for everything).
fn needs_admin(package_name: Option<&str>, stuck: &[StuckJob]) -> bool {
    let Some(name) = package_name else { return true };
    let start = format!("{}_", name.to_lowercase());
    stuck.iter().any(|j| j.package.to_lowercase().starts_with(&start))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asks_for_admin_only_when_this_app_is_stuck() {
        let j = |p: &str| StuckJob { package: p.into(), operation: "add".into(), started: 0.0, minutes: 20.0 };
        let stuck = [j("Foo.Bar_1.0.0.0_x64__abc")];
        assert!(needs_admin(Some("foo.bar"), &stuck) && needs_admin(None, &[]));
        assert!(!needs_admin(Some("Foo.Ba"), &stuck) && !needs_admin(Some("Foo.Bar"), &[]));
    }
}
