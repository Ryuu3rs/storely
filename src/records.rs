//! What Storely did (history) and the caches it keeps.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::paths::{CACHE_DIR, DATA_DIR, DOWNLOAD_DIR, ROLLBACK_DIR, read_json, write_atomic};
use crate::win::{folder_size, now_f};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Entry {
    pub t: f64,
    pub title: String,
    pub action: String,
    pub ok: bool,
    pub msg: String,
}

fn file() -> PathBuf {
    DATA_DIR.join("history.json")
}

static LOCK: Mutex<()> = Mutex::new(());

pub fn add(title: &str, action: &str, ok: bool, msg: &str) {
    add_to(&file(), title, action, ok, msg);
}

fn add_to(file: &Path, title: &str, action: &str, ok: bool, msg: &str) {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut h: Vec<Entry> = read_json(file).unwrap_or_default();
    h.push(Entry { t: now_f(), title: title.into(), action: action.into(), ok, msg: msg.chars().take(500).collect() });
    h.drain(..h.len().saturating_sub(500));
    if let Ok(b) = serde_json::to_vec(&h) {
        let _ = write_atomic(file, &b);
    }
    if !ok {
        crate::log::error(&format!("{action} {title} failed: {msg}"));
    }
}

/// Oldest first.
pub fn history() -> Vec<Entry> {
    read_json(&file()).unwrap_or_default()
}

pub const CACHES: [(&str, &str); 3] =
    [("downloads", "Downloads"), ("rollback", "Saved previous versions"), ("images", "Pictures")];

fn cache_dir(which: &str) -> Option<PathBuf> {
    match which {
        "downloads" => Some(DOWNLOAD_DIR.clone()),
        "rollback" => Some(ROLLBACK_DIR.clone()),
        "images" => Some(CACHE_DIR.join("img")),
        _ => None,
    }
}

pub fn cache_size(which: &str) -> u64 {
    cache_dir(which).map_or(0, |d| folder_size(&d))
}

/// Returns the bytes freed. Files in use are left alone.
pub fn clear_cache(which: &str) -> u64 {
    let Some(d) = cache_dir(which) else { return 0 };
    let before = folder_size(&d);
    for p in std::fs::read_dir(&d).into_iter().flatten().flatten().map(|e| e.path()) {
        let _ = if p.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
    }
    before.saturating_sub(folder_size(&d))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_is_capped_and_oldest_first() {
        let f = DATA_DIR.join("history-cap-test.json");
        std::fs::write(&f, serde_json::to_vec(&vec![Entry::default(); 499]).unwrap()).unwrap();
        add_to(&f, "A", "Update", true, "1 -> 2");
        add_to(&f, "B", "Update", false, &"x".repeat(900));
        let h: Vec<Entry> = read_json(&f).unwrap();
        assert_eq!((h.len(), h[499].title.as_str(), h[498].title.as_str(), h[499].msg.len()), (500, "B", "A", 500));
    }

    #[test]
    fn unknown_cache_names_touch_nothing() {
        assert_eq!((clear_cache("../.."), cache_size("x")), (0, 0));
    }
}
