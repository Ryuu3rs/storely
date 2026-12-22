//! The log: same file and format as before, rotated at 2 MB with three old copies kept.

use std::io::Write;
use std::sync::Mutex;

use crate::paths::DATA_DIR;

const MAX: u64 = 2 * 1024 * 1024;
static LOCK: Mutex<()> = Mutex::new(());

pub fn file() -> std::path::PathBuf {
    DATA_DIR.join("storely.log")
}

fn write(level: &str, msg: &str) {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let f = file();
    if f.metadata().is_ok_and(|m| m.len() >= MAX) {
        for i in (1..3).rev() {
            let _ = std::fs::rename(f.with_extension(format!("log.{i}")), f.with_extension(format!("log.{}", i + 1)));
        }
        let _ = std::fs::rename(&f, f.with_extension("log.1"));
    }
    if let Ok(mut out) = std::fs::OpenOptions::new().create(true).append(true).open(f) {
        let _ = writeln!(out, "{}  {level}  {msg}", crate::win::local_time(crate::win::unix_now(), "%Y-%m-%d %H:%M:%S"));
    }
}

pub fn info(msg: &str) {
    write("INFO", msg);
}
pub fn warn(msg: &str) {
    write("WARNING", msg);
}
pub fn error(msg: &str) {
    write("ERROR", msg);
}

/// An installed windowed app has no console: record unexpected errors instead of letting them vanish.
pub fn install_crash_handler() {
    std::panic::set_hook(Box::new(|p| {
        let t = std::thread::current();
        write("CRITICAL", &format!("unhandled error in {}: {p}", t.name().unwrap_or("thread")));
    }));
}

#[cfg(test)]
mod tests {
    #[test]
    fn crashes_are_logged() {
        let old = std::panic::take_hook();
        super::install_crash_handler();
        let _ = std::thread::Builder::new().name("boomer".into()).spawn(|| panic!("boom 42")).unwrap().join();
        std::panic::set_hook(old);
        let t = std::fs::read_to_string(super::file()).unwrap();
        assert!(t.contains("CRITICAL") && t.contains("boomer") && t.contains("boom 42"));
    }
}
