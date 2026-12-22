//! Talks to Microsoft's real servers; installs nothing. Set LOCALAPPDATA to a scratch folder and STORELY_LIVE_OUT to
//! where the copy should go, then: cargo test --test live -- --ignored --nocapture

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use storely::engine::Engine;
use storely::settings::Settings;

const APP: &str = "Clipchamp.Clipchamp_yxz26nhyzhsrt";

#[test]
#[ignore = "downloads about 60 MB from Microsoft"]
fn offline_copy_is_downloaded_checked_and_refused_once_tampered_with() {
    let out = std::env::var("STORELY_LIVE_OUT").expect("STORELY_LIVE_OUT");
    let out = Path::new(&out);
    let e = Engine::new(&Settings { market: "GB".into(), ..Default::default() });
    e.scan(|_, _| {}).unwrap();
    let mut app = e.app(APP).expect("Clipchamp is installed");
    e.check(&mut app);

    // stop part-way, then carry on
    let stop = AtomicBool::new(false);
    let halfway = |stage: &str, done: u64, total: u64, _: &str| {
        if stage == "download" && total > 0 && done > total / 4 {
            stop.store(true, Ordering::SeqCst);
        }
    };
    let first = e.export_offline(&mut app, out, &halfway, &stop);
    println!("stopped part-way: {}", first.as_ref().map_or_else(|e| e.to_string(), |_| "no, it was too quick".into()));

    let t = Instant::now();
    let files = e.export_offline(&mut app, out, &|_, _, _, _| {}, &AtomicBool::new(false)).unwrap();
    println!("then finished in {:.1} s: {} files", t.elapsed().as_secs_f64(), files.len());

    let items = e.review_folder(out).unwrap();
    assert_eq!(items.len(), files.len());

    let bad = out.with_extension("tampered");
    std::fs::create_dir_all(&bad).unwrap();
    let copy = bad.join(files[0].file_name().unwrap());
    let mut data = std::fs::read(&files[0]).unwrap();
    let middle = data.len() / 2;
    data[middle] ^= 1;
    std::fs::write(&copy, data).unwrap();
    let r = e.review_folder(&bad);
    println!("one bit changed: {}", r.as_ref().map_or_else(|e| e.to_string(), |i| format!("ACCEPTED {} items", i.len())));
    assert!(r.is_err());
}

#[test]
#[ignore = "downloads the 38 MB 1.3.1 installer from GitHub"]
fn a_real_release_passes_the_self_update_checks_and_a_mislabelled_one_does_not() {
    use storely::updater::{Release, download};
    let at = |v: &str, f: &str| format!("https://github.com/Ryuu3rs/storely/releases/download/v{v}/{f}");
    let real = Release {
        version: "1.3.1".into(),
        notes: String::new(),
        installer_url: at("1.3.1", "Storely-Setup-1.3.1.0-x64.exe"),
        size: 0,
        sums_url: at("1.3.1", "SHA256SUMS"),
        sig_url: at("1.3.1", "SHA256SUMS.sig"),
        page_url: String::new(),
    };
    let go = |r: &Release| download(r, &|_, _, _| {}, &AtomicBool::new(false));
    let file = go(&real).unwrap();
    println!("signed release accepted: {}", file.file_name().unwrap().to_string_lossy());

    // another release's checksums, properly signed, but not for this file
    let mixed = Release { sums_url: at("1.2.1", "SHA256SUMS"), sig_url: at("1.2.1", "SHA256SUMS.sig"), ..real.clone() };
    println!("other release's checksums: {}", go(&mixed).unwrap_err());
    let crossed = Release { sig_url: at("1.2.1", "SHA256SUMS.sig"), ..real.clone() };
    println!("signature of something else: {}", go(&crossed).unwrap_err());
    let elsewhere = Release { sums_url: "https://example.com/SHA256SUMS".into(), ..real };
    println!("other website: {}", go(&elsewhere).unwrap_err());
}
