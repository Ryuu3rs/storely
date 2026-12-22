//! The Microsoft Store's own install queue (the one that gets stuck on "Preparing"): read it and cancel items.

use std::sync::mpsc;
use std::time::Duration;

use crate::installcontrol::{AppInstallItem, AppInstallManager};
use crate::log;

/// The Store's service can take over a minute to answer just after it restarts; nothing of ours waits that long.
const PATIENCE: Duration = Duration::from_secs(15);

fn within<T: Send + 'static>(limit: Duration, ask: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(ask()));
    rx.recv_timeout(limit).inspect_err(|_| log::warn("the Store's install service isn't answering - carrying on without it")).ok()
}

const STATES: [&str; 14] = [
    "Pending", "Starting", "Acquiring licence", "Downloading", "Restoring data", "Installing", "Completed", "Cancelled",
    "Paused", "Error", "Paused (low battery)", "Paused (Wi-Fi recommended)", "Paused (Wi-Fi required)", "Ready to download",
];

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct QueueItem {
    pub product_id: String,
    pub family: String,
    pub state: String,
    pub percent: f64,
    pub error: String,
}

impl QueueItem {
    /// Actually in trouble (an error), not simply waiting or downloading.
    pub fn problem(&self) -> bool {
        !self.error.is_empty() || self.state == "Error"
    }

    pub fn over(&self) -> bool {
        self.state == "Completed" || self.state == "Cancelled"
    }
}

fn raw() -> windows::core::Result<Vec<AppInstallItem>> {
    Ok(AppInstallManager::new()?.AppInstallItems()?.into_iter().collect())
}

fn read(i: &AppInstallItem) -> windows::core::Result<QueueItem> {
    let st = i.GetCurrentStatus()?;
    let (state, err) = (st.InstallState()?.0, st.ErrorCode()?.0);
    Ok(QueueItem {
        product_id: i.ProductId()?.to_string(),
        family: i.PackageFamilyName()?.to_string(),
        state: STATES.get(state as usize).map_or_else(|| state.to_string(), |s| s.to_string()),
        percent: st.PercentComplete().unwrap_or(0.0),
        error: if err != 0 { format!("0x{err:08X}") } else { String::new() },
    })
}

pub fn items() -> Vec<QueueItem> {
    within(PATIENCE, items_now).unwrap_or_default()
}

fn items_now() -> Vec<QueueItem> {
    raw().unwrap_or_default().iter().filter_map(|i| read(i).ok()).collect()
}

/// Cancel every Store queue item for a package family (or product id). Returns what was cancelled.
pub fn cancel(family_or_product: &str) -> Vec<String> {
    let key = family_or_product.to_string();
    within(PATIENCE, move || cancel_now(&key)).unwrap_or_default()
}

fn cancel_now(family_or_product: &str) -> Vec<String> {
    let key = family_or_product.to_lowercase();
    let mut done = vec![];
    for i in raw().unwrap_or_default() {
        let (Ok(id), Ok(fam)) = (i.ProductId(), i.PackageFamilyName()) else { continue };
        let (id, fam) = (id.to_string(), fam.to_string());
        if !key.is_empty() && matches(&key, &id, &fam) && i.Cancel().is_ok() {
            done.push(format!("{id} ({fam})"));
        }
    }
    done
}

fn matches(key: &str, id: &str, family: &str) -> bool {
    let (id, fam) = (id.to_lowercase(), family.to_lowercase());
    key == id || key == fam || (!key.contains('_') && fam.starts_with(&format!("{key}_")))
}

/// Cancel everything unfinished; returns what was cancelled.
pub fn cancel_all() -> Vec<String> {
    let all = || {
        let key = |i: &QueueItem| if i.family.is_empty() { i.product_id.clone() } else { i.family.clone() };
        items_now().iter().filter(|i| !i.over()).flat_map(|i| cancel_now(&key(i))).collect()
    };
    within(PATIENCE, all).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_counts_as_the_same_app() {
        assert!(matches("9abc", "9ABC", ""));
        assert!(matches("foo.app_x", "", "Foo.App_X"));
        assert!(matches("foo.app", "", "Foo.App_x"));
        assert!(!matches("foo.app_y", "", "Foo.App_x") && !matches("foo", "", "Foo.App_x"));
    }

    #[test]
    fn a_silent_store_is_not_waited_for() {
        assert_eq!(within(Duration::from_secs(5), || 7), Some(7));
        let t = std::time::Instant::now();
        assert_eq!(within(Duration::from_millis(50), || std::thread::sleep(Duration::from_secs(3))), None);
        assert!(t.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn waiting_is_not_a_problem() {
        let q = |s: &str, e: &str| QueueItem { product_id: "".into(), family: "".into(), state: s.into(), percent: 0.0, error: e.into() };
        assert!(!q("Pending", "").problem() && !q("Downloading", "").problem());
        assert!(q("Error", "").problem() && q("Paused", "0x80070005").problem());
    }

    #[test]
    fn reading_the_real_queue_works() {
        assert!(raw().is_ok());
    }
}
