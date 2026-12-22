//! Settings shared by the app, the background updater and the CLI. Same file as the Python version.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::Result;
use crate::paths::{DATA_DIR, write_json};
use crate::win;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Wish {
    pub product_id: String,
    pub title: String,
    pub icon_url: Option<String>,
    pub tile_color: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub close_apps: bool,
    pub keep_rollback: bool,
    pub check_on_start: bool,
    pub watchdog: bool,
    /// "" = from Windows' region
    pub market: String,
    /// families updated in the background ("ticked")
    pub auto_update: Vec<String>,
    /// "ticked" | "all"
    pub background_mode: String,
    pub background_desktop: bool,
    pub auto_unjam: bool,
    pub notify: bool,
    pub pause_on_metered: bool,
    pub parallel_downloads: u32,
    pub speed_limit_mbps: f64,
    /// family -> "all" | version to skip
    pub holds: BTreeMap<String, String>,
    pub wishlist: Vec<Wish>,
    /// "system" | "dark" | "light"
    pub theme: String,
    pub pause_on_battery: bool,
    /// [start_hour, end_hour]: no background installs or notifications
    pub quiet_hours: Vec<u32>,
    pub winget: bool,
    pub ask_new_permissions: bool,
    /// "notify" | "on_close" | "off"
    pub self_update: String,
    pub skipped_update: String,
    /// anything another version of Storely wrote: kept as it is
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            close_apps: false,
            keep_rollback: false,
            check_on_start: true,
            watchdog: true,
            market: String::new(),
            auto_update: vec![],
            background_mode: "ticked".into(),
            background_desktop: true,
            auto_unjam: true,
            notify: true,
            pause_on_metered: true,
            parallel_downloads: 2,
            speed_limit_mbps: 0.0,
            holds: BTreeMap::new(),
            wishlist: vec![],
            theme: "system".into(),
            pause_on_battery: false,
            quiet_hours: vec![],
            winget: true,
            ask_new_permissions: true,
            self_update: "notify".into(),
            skipped_update: String::new(),
            extra: Map::new(),
        }
    }
}

pub fn file() -> PathBuf {
    DATA_DIR.join("settings.json")
}

pub fn load() -> Settings {
    load_from(&file())
}

pub fn load_from(path: &Path) -> Settings {
    let mut s = crate::paths::read_json::<Map<String, Value>>(path).map(merge).unwrap_or_default();
    if s.market.is_empty() {
        s.market = win::windows_region().0;
    }
    s
}

/// One damaged value falls back to its default; the rest of the file still counts.
fn merge(saved: Map<String, Value>) -> Settings {
    if let Ok(s) = serde_json::from_value(Value::Object(saved.clone())) {
        return s;
    }
    let mut good = Map::new();
    for (k, v) in saved {
        let old = good.insert(k.clone(), v);
        if serde_json::from_value::<Settings>(Value::Object(good.clone())).is_err() {
            match old {
                Some(o) => good.insert(k, o),
                None => good.remove(&k),
            };
        }
    }
    serde_json::from_value(Value::Object(good)).unwrap_or_default()
}

pub fn save(s: &Settings) -> Result<()> {
    Ok(write_json(&file(), s)?)
}

impl Settings {
    pub fn apply_speed_limit(&self) {
        // megabytes per second, whatever the name says
        let bps = (self.speed_limit_mbps.max(0.0) * 1_048_576.0) as u64;
        crate::download::LIMIT_BPS.store(bps, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn quiet_now(&self) -> bool {
        win::in_quiet_hours(&self.quiet_hours, win::local_hour(win::unix_now()))
    }

    /// Why background work should wait right now ("" = go ahead).
    pub fn wait_reason(&self) -> &'static str {
        if self.pause_on_metered && win::metered() {
            "metered connection"
        } else if self.pause_on_battery && win::on_battery() {
            "on battery"
        } else {
            ""
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn m(v: Value) -> Settings {
        merge(v.as_object().unwrap().clone())
    }

    #[test]
    fn keeps_what_it_knows_and_what_it_doesnt() {
        let s = m(json!({"theme": "light", "holds": {"A_b": "all"}, "future": [1], "wishlist": [{"product_id": "9X", "title": "t", "icon_url": null}]}));
        assert_eq!((s.theme.as_str(), s.holds["A_b"].as_str(), s.wishlist.len()), ("light", "all", 1));
        assert!(s.notify && s.parallel_downloads == 2);
        assert_eq!(serde_json::to_value(&s).unwrap()["future"], json!([1]));
    }

    #[test]
    fn one_bad_value_does_not_lose_the_rest() {
        let s = m(json!({"theme": "light", "parallel_downloads": "lots", "notify": false}));
        assert_eq!((s.theme.as_str(), s.parallel_downloads, s.notify), ("light", 2, false));
    }

    #[test]
    fn whole_number_speed_limits_from_the_python_version_load() {
        assert_eq!(m(json!({"speed_limit_mbps": 50})).speed_limit_mbps, 50.0);
    }

    #[test]
    fn market_defaults_to_windows_region() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(load_from(&d.path().join("none.json")).market.len(), 2);
    }
}
