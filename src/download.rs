//! Fast, resumable, verified downloads: parallel byte ranges, digest checked against what Microsoft published.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use serde_json::json;
use sha1::Digest;

use crate::error::{Error, Result, bail};
use crate::{net, win};

const SEGMENTS: u64 = 6;
const MIN_SEGMENTED: u64 = 32 << 20;
const CHUNK: usize = 256 * 1024;
/// A connection that delivers nothing for this long is dropped and retried.
const STALL: Duration = Duration::from_secs(60);

pub type Progress<'a> = &'a (dyn Fn(u64, u64, f64) + Sync);

#[derive(Clone, Copy, PartialEq)]
pub enum Algo {
    /// base64 SHA1: how Microsoft's delivery service publishes it
    Sha1,
    /// lower-case hex SHA256: Store manifests
    Sha256,
}

/// Shared speed limit across every download thread (bytes per second; 0 = unlimited).
pub static LIMIT_BPS: AtomicU64 = AtomicU64::new(0);
static NEXT: Mutex<Option<Instant>> = Mutex::new(None);

fn throttle(n: usize) {
    let bps = LIMIT_BPS.load(Ordering::Relaxed);
    if bps == 0 {
        return;
    }
    let wait = {
        let mut next = NEXT.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let t = next.unwrap_or(now).max(now) + Duration::from_secs_f64(n as f64 / bps as f64);
        *next = Some(t);
        t - now
    };
    std::thread::sleep(wait.min(Duration::from_secs(5)));
}

pub fn file_digest(path: &Path, algo: Algo) -> Result<String> {
    digest_of(File::open(path)?, algo)
}

pub fn digest_of(mut f: impl Read, algo: Algo) -> Result<String> {
    fn feed<D: Digest>(f: &mut impl Read) -> Result<Vec<u8>> {
        let (mut h, mut buf) = (D::new(), vec![0; 1 << 20]);
        loop {
            match f.read(&mut buf)? {
                0 => return Ok(h.finalize().to_vec()),
                n => h.update(&buf[..n]),
            }
        }
    }
    Ok(match algo {
        Algo::Sha1 => B64.encode(feed::<sha1::Sha1>(&mut f)?),
        Algo::Sha256 => win::hex(&feed::<sha2::Sha256>(&mut f)?),
    })
}

fn sibling(dest: &Path, ext: &str) -> PathBuf {
    let mut s = dest.as_os_str().to_owned();
    s.push(ext);
    s.into()
}

/// Only one downloader per file, across threads AND processes. Opened without sharing, so Windows itself refuses a
/// second one and frees it if the holder dies.
fn lock_file(dest: &Path, cancel: &AtomicBool, wait: Duration) -> Result<File> {
    let end = Instant::now() + wait;
    loop {
        match OpenOptions::new().read(true).write(true).create(true).truncate(false).share_mode(0).open(sibling(dest, ".lock")) {
            Ok(f) => return Ok(f),
            Err(e) if e.raw_os_error() != Some(32) => return Err(e.into()),
            Err(_) if cancel.load(Ordering::SeqCst) => return Err(Error::Cancelled),
            Err(_) if Instant::now() > end => bail!("another download of this file is still running"),
            Err(_) => std::thread::sleep(Duration::from_millis(500)),
        }
    }
}

/// Download `url` to `dest` (`size` bytes; 0 = ask the server), resuming a previous partial download, and check the
/// digest. If someone else is already downloading the same file, waits and uses their result.
pub fn fetch(
    url: &str, dest: &Path, size: u64, digest: &str, algo: Algo, progress: Progress, cancel: &AtomicBool,
) -> Result<()> {
    let _lock = lock_file(dest, cancel, Duration::from_secs(3600))?;
    let digest = if algo == Algo::Sha1 { digest.to_string() } else { digest.to_lowercase() };
    let (part, state) = (sibling(dest, ".part"), sibling(dest, ".state"));
    if dest.metadata().is_ok_and(|m| size == 0 || m.len() == size) && file_digest(dest, algo)? == digest {
        return Ok(());
    }
    let size = if size > 0 { size } else { net::content_length(url) };
    if size == 0 {
        bail!("the server didn't say how big the file is");
    }
    if !part.exists() {
        win::need_space(dest.parent().unwrap_or(dest), size + (50 << 20), "the download")?;
    }
    let n = if size >= MIN_SEGMENTED { SEGMENTS } else { 1 };
    let bounds: Vec<(u64, u64)> = (0..n).map(|i| (i * size / n, (i + 1) * size / n)).collect();
    let done = resume_point(&part, &state, size, &digest, &bounds);
    let file = OpenOptions::new().write(true).create(true).truncate(false).open(&part)?;
    file.set_len(size)?;

    let total = || done.iter().map(|d| d.load(Ordering::Relaxed)).sum::<u64>();
    let save = || {
        let d: Vec<u64> = done.iter().map(|d| d.load(Ordering::Relaxed)).collect();
        let _ = std::fs::write(&state, json!({"size": size, "digest": digest, "done": d}).to_string());
    };
    let failed: Mutex<Option<Error>> = Mutex::new(None);
    std::thread::scope(|s| {
        let (tx, rx) = mpsc::channel::<()>();
        for (i, (start, end)) in bounds.iter().enumerate() {
            let (tx, file, done, failed) = (tx.clone(), &file, &done[i], &failed);
            s.spawn(move || {
                let _tx = tx;
                if let Err(e) = segment(url, file, *start, *end, done, cancel) {
                    failed.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert(e);
                }
            });
        }
        drop(tx);
        let (mut t, mut b) = (Instant::now(), total());
        // woken when every segment has ended; otherwise report twice a second
        while rx.recv_timeout(Duration::from_millis(500)) == Err(mpsc::RecvTimeoutError::Timeout) {
            let got = total();
            progress(got, size, (got - b) as f64 / t.elapsed().as_secs_f64());
            (t, b) = (Instant::now(), got);
            save();
        }
    });
    save();
    drop(file);
    if cancel.load(Ordering::SeqCst) {
        return Err(Error::Cancelled);
    }
    if let Some(e) = failed.into_inner().unwrap_or_else(|e| e.into_inner()) {
        bail!("Download failed: {e}");
    }
    progress(size, size, 0.0);
    let got = file_digest(&part, algo)?;
    if got != digest {
        let _ = std::fs::remove_file(&part);
        let _ = std::fs::remove_file(&state);
        bail!("download corrupt (checksum {got}, Microsoft says {digest}) - deleted");
    }
    std::fs::rename(&part, dest)?;
    let _ = std::fs::remove_file(&state);
    Ok(())
}

fn resume_point(part: &Path, state: &Path, size: u64, digest: &str, bounds: &[(u64, u64)]) -> Vec<AtomicU64> {
    let saved = || -> Option<Vec<u64>> {
        let st: serde_json::Value = crate::paths::read_json(state)?;
        let d: Vec<u64> = serde_json::from_value(st["done"].clone()).ok()?;
        (st["size"] == size
            && st["digest"] == digest
            && d.len() == bounds.len()
            && d.iter().zip(bounds).all(|(d, (a, b))| *d <= b - a)
            && part.metadata().ok()?.len() == size)
            .then_some(d)
    };
    saved().unwrap_or_else(|| vec![0; bounds.len()]).into_iter().map(AtomicU64::new).collect()
}

fn segment(url: &str, file: &File, start: u64, end: u64, done: &AtomicU64, cancel: &AtomicBool) -> Result<()> {
    let mut attempt = 0;
    loop {
        let before = done.load(Ordering::Relaxed);
        match segment_once(url, file, start, end, done, cancel) {
            Ok(()) => return Ok(()),
            Err(Error::Cancelled) => return Err(Error::Cancelled),
            Err(e) => {
                // network blip: carry on from where it got to; only tries that got nothing count against it
                attempt = if done.load(Ordering::Relaxed) > before { 1 } else { attempt + 1 };
                if attempt >= 5 {
                    return Err(e);
                }
                for _ in 0..attempt * 8 {
                    if cancel.load(Ordering::SeqCst) {
                        return Err(Error::Cancelled);
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
        }
    }
}

fn segment_once(url: &str, file: &File, start: u64, end: u64, done: &AtomicU64, cancel: &AtomicBool) -> Result<()> {
    let mut pos = start + done.load(Ordering::Relaxed);
    if pos >= end {
        return Ok(());
    }
    let body = net::get_range(url, pos, end - 1)?;
    // reading blocks, so it happens on its own thread: a dead connection or a cancel is noticed here right away
    let (tx, rx) = mpsc::sync_channel::<std::io::Result<Vec<u8>>>(2);
    std::thread::spawn(move || {
        let mut body = body;
        loop {
            let mut buf = vec![0; CHUNK];
            let r = body.read(&mut buf).map(|n| {
                buf.truncate(n);
                buf
            });
            let last = r.as_ref().map_or(true, Vec::is_empty);
            if tx.send(r).is_err() || last {
                return;
            }
        }
    });
    let mut heard = Instant::now();
    while pos < end {
        if cancel.load(Ordering::SeqCst) {
            return Err(Error::Cancelled);
        }
        let mut chunk = match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(r) => r.map_err(|_| Error::msg("The download was interrupted - try again"))?,
            Err(mpsc::RecvTimeoutError::Timeout) if heard.elapsed() < STALL => continue,
            Err(_) => bail!("Microsoft's servers stopped sending - try again in a minute"),
        };
        heard = Instant::now();
        if chunk.is_empty() {
            bail!("The download was interrupted - try again");
        }
        chunk.truncate((end - pos) as usize); // never past our own part of the file
        throttle(chunk.len());
        let mut off = 0;
        while off < chunk.len() {
            off += file.seek_write(&chunk[off..], pos + off as u64)?;
        }
        pos += chunk.len() as u64;
        done.fetch_add(chunk.len() as u64, Ordering::Relaxed);
    }
    Ok(())
}

/// Copy a stream to a file while hashing it, refusing more than `max` bytes. Returns the SHA256.
pub fn save_hashed(
    mut r: impl Read, dest: &Path, max: u64, total: u64, progress: Progress, cancel: &AtomicBool,
) -> Result<String> {
    let (mut out, mut h, mut got, mut buf) = (File::create(dest)?, sha2::Sha256::new(), 0u64, vec![0; CHUNK]);
    let (mut t, mut b) = (Instant::now(), 0);
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(Error::Cancelled);
        }
        let n = r.read(&mut buf).map_err(|_| Error::msg("The download was interrupted - try again"))?;
        if n == 0 {
            out.flush()?;
            return Ok(win::hex(&h.finalize()));
        }
        got += n as u64;
        if got > max {
            bail!("the update is bigger than GitHub said it would be - deleted");
        }
        h.update(&buf[..n]);
        out.write_all(&buf[..n])?;
        if t.elapsed().as_millis() >= 500 {
            progress(got, total, (got - b) as f64 / t.elapsed().as_secs_f64());
            (t, b) = (Instant::now(), got);
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::Arc;

    /// A tiny web server that understands byte ranges and can drop connections part-way.
    pub fn serve(data: Arc<Vec<u8>>, drop_after: usize, drops: usize) -> (String, Arc<AtomicU64>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/f", l.local_addr().unwrap());
        let sent = Arc::new(AtomicU64::new(0));
        let (left, sent2) = (Arc::new(AtomicU64::new(drops as u64)), sent.clone());
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                let (data, left, sent) = (data.clone(), left.clone(), sent2.clone());
                std::thread::spawn(move || {
                    let mut r = BufReader::new(c.try_clone().unwrap());
                    let (mut line, mut head, mut range) = (String::new(), false, None);
                    while r.read_line(&mut line).unwrap_or(0) > 2 {
                        head |= line.starts_with("HEAD");
                        if let Some(v) = line.to_lowercase().strip_prefix("range: bytes=") {
                            let (a, b) = v.trim().split_once('-').unwrap();
                            range = Some((a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap()));
                        }
                        line.clear();
                    }
                    let (a, b) = range.unwrap_or((0, data.len() - 1));
                    let mut c = c;
                    let code = if range.is_some() { "206 Partial" } else { "200 OK" };
                    let _ = write!(c, "HTTP/1.1 {code}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", b - a + 1);
                    if head {
                        return;
                    }
                    let cut = drop_after > 0
                        && left.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |x| x.checked_sub(1)).is_ok();
                    let body = &data[a..=b];
                    let body = if cut { &body[..drop_after.min(body.len())] } else { body };
                    let _ = c.write_all(body);
                    sent.fetch_add(body.len() as u64, Ordering::SeqCst);
                });
            }
        });
        (url, sent)
    }

    fn noise(n: usize) -> Arc<Vec<u8>> {
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        Arc::new((0..n).map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x as u8 }).collect())
    }

    const NO: AtomicBool = AtomicBool::new(false);

    #[test]
    fn segmented_download_survives_dropped_connections() {
        let data = noise((MIN_SEGMENTED + 12345) as usize);
        let (url, _) = serve(data.clone(), 700_000, 4);
        let d = tempfile::tempdir().unwrap();
        let dest = d.path().join("a.msix");
        let digest = digest_of(&data[..], Algo::Sha1).unwrap();
        fetch(&url, &dest, data.len() as u64, &digest, Algo::Sha1, &|_, _, _| {}, &NO).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), *data);
        assert!(!sibling(&dest, ".part").exists() && !sibling(&dest, ".state").exists());
    }

    #[test]
    fn size_is_asked_for_and_wrong_digest_is_deleted() {
        let data = noise(100_000);
        let (url, _) = serve(data.clone(), 0, 0);
        let d = tempfile::tempdir().unwrap();
        let dest = d.path().join("a.exe");
        let e = fetch(&url, &dest, 0, &"0".repeat(64), Algo::Sha256, &|_, _, _| {}, &NO).unwrap_err();
        assert!(e.to_string().contains("corrupt") && !dest.exists() && !sibling(&dest, ".part").exists());
        let digest = digest_of(&data[..], Algo::Sha256).unwrap().to_uppercase();
        fetch(&url, &dest, 0, &digest, Algo::Sha256, &|_, _, _| {}, &NO).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), *data);
    }

    #[test]
    fn resumes_where_it_left_off() {
        let data = noise(3_000_000);
        let (url, sent) = serve(data.clone(), 0, 0);
        let d = tempfile::tempdir().unwrap();
        let dest = d.path().join("a.msix");
        let digest = digest_of(&data[..], Algo::Sha1).unwrap();
        let mut part = data[..2_000_000].to_vec();
        part.resize(data.len(), 0);
        std::fs::write(sibling(&dest, ".part"), part).unwrap();
        std::fs::write(sibling(&dest, ".state"), json!({"size": data.len(), "digest": digest, "done": [2_000_000]}).to_string()).unwrap();
        fetch(&url, &dest, data.len() as u64, &digest, Algo::Sha1, &|_, _, _| {}, &NO).unwrap();
        assert_eq!(sent.load(Ordering::SeqCst), 1_000_000);
        assert_eq!(std::fs::read(&dest).unwrap(), *data);
    }

    #[test]
    fn cancel_stops_it() {
        let data = noise(100_000);
        let (url, _) = serve(data.clone(), 0, 0);
        let d = tempfile::tempdir().unwrap();
        let r = fetch(&url, &d.path().join("a"), 100_000, "x", Algo::Sha1, &|_, _, _| {}, &AtomicBool::new(true));
        assert_eq!(r, Err(Error::Cancelled));
    }

    #[test]
    fn one_downloader_per_file() {
        let d = tempfile::tempdir().unwrap();
        let dest = d.path().join("app.msix");
        let held = lock_file(&dest, &NO, Duration::ZERO).unwrap();
        let e = lock_file(&dest, &NO, Duration::from_millis(600)).unwrap_err();
        assert!(e.to_string().contains("still running"));
        drop(held);
        lock_file(&dest, &NO, Duration::ZERO).unwrap();
    }
}
