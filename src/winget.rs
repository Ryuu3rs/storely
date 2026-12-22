//! Your other programs (Chrome, 7-Zip, Steam...) through winget, Microsoft's package manager.
//!
//! Runs as you, never elevated: an installer that needs admin asks for it itself. winget checks each installer's SHA-256
//! against its manifest. Every call has a hard time limit - winget can sit waiting for input forever.

use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, mpsc};
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::engine::Report;
use crate::error::{Error, Result, bail};
use crate::win::{self, NO_WINDOW};

const COMMON: [&str; 2] = ["--accept-source-agreements", "--disable-interactivity"];

/// winget's own result codes -> plain words
const ERRORS: [(u32, &str); 16] = [
    (0x8A15002B, "No newer version applies to this PC any more"),
    (0x8A150011, "The download didn't match winget's checksum - not installed"),
    (0x8A150014, "winget can't find this program any more"),
    (0x8A150101, "The program is open - close it and try again"),
    (0x8A150102, "Another installation is already running - try again in a moment"),
    (0x8A150103, "A file the installer needs is in use - close the program and try again"),
    (0x8A150104, "The installer needs something else installed first"),
    (0x8A150105, "Not enough disk space"),
    (0x8A150107, "No internet connection"),
    (0x8A150109, "Installed - restart Windows to finish"),
    (0x8A15010A, "Restart Windows first, then update this"),
    (0x8A15010C, "Cancelled (the installer's admin prompt was declined?)"),
    (0x8A15010D, "This version is already installed"),
    (0x8A15010F, "Blocked by a policy on this PC"),
    (0x800704C7, "Cancelled at the admin prompt"),
    (1223, "Cancelled at the admin prompt"),
];
/// result codes that mean it worked: what to tell the user instead
const SUCCESS: [(u32, &str); 3] =
    [(0, ""), (0x8A150109, "updated - restart Windows to finish"), (0x8A15010D, "already up to date")];

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Upgrade {
    pub name: String,
    pub id: String,
    pub version: String,
    pub available: String,
    pub source: String,
}

/// winget by full path: the App Installer alias in your WindowsApps folder, else a folder on PATH - never the current
/// folder.
pub fn exe() -> Option<PathBuf> {
    let alias = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join(r"Microsoft\WindowsApps\winget.exe");
    // the alias is a special link that "exists" checks can't follow
    if alias.symlink_metadata().is_ok() {
        return Some(alias);
    }
    let here = std::env::current_dir().ok();
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|d| d.is_absolute() && Some(d) != here.as_ref())
        .map(|d| d.join("winget.exe"))
        .find(|p| p.symlink_metadata().is_ok())
}

pub fn valid_id(id: &str) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\A[A-Za-z0-9][A-Za-z0-9.\-_+]{0,127}\z").unwrap());
    RE.is_match(id)
}

/// winget's table -> rows. Column starts come from the header line; a row that doesn't fit them is split on runs of 2+
/// spaces. Rows whose id is cut short (an ellipsis) are dropped, never guessed.
pub fn parse_upgrades(text: &str) -> Vec<Upgrade> {
    static GAP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s{2,}").unwrap());
    static FOOTER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d+ (upgrades?|package)").unwrap());
    static WORD: LazyLock<[Regex; 4]> =
        LazyLock::new(|| ["Id", "Version", "Available", "Source"].map(|w| Regex::new(&format!(r"\b{w}\b")).unwrap()));
    // the progress spinner ends lines with a bare \r
    let lines: Vec<&str> = text.split(['\r', '\n']).map(str::trim_end).collect();
    let Some(head) = lines.iter().position(|l| [0, 1, 3].iter().all(|i| WORD[*i].is_match(l))) else { return vec![] };
    // columns are counted in characters, not bytes
    let col = |i: usize| WORD[i].find(lines[head]).map(|m| lines[head][..m.start()].chars().count());
    let (Some(id), Some(ver), Some(av), Some(src)) = (col(0), col(1), col(2), col(3)) else { return vec![] };
    let mut out = vec![];
    for l in &lines[head + 1..] {
        let t = l.trim();
        if t.chars().all(|c| c == '-') || FOOTER.is_match(t) {
            continue;
        }
        let c: Vec<char> = l.chars().collect();
        let part = |a: usize, b: usize| c[a..b].iter().collect::<String>().trim().to_string();
        let mut row = vec![];
        if id > 0 && id < ver && ver < av && av < src && c.len() > src && [id, ver, av, src].iter().all(|i| c[i - 1] == ' ') {
            row = vec![part(0, id), part(id, ver), part(ver, av), part(av, src), part(src, c.len())];
        }
        if row.len() != 5 || !valid_id(&row[1]) || row[4].is_empty() {
            row = GAP.split(t).map(str::to_string).collect();
        }
        if let [name, id, version, available, source] = &row[..]
            && valid_id(id)
            && !version.is_empty()
            && !available.is_empty()
        {
            out.push(Upgrade {
                name: name.clone(),
                id: id.clone(),
                version: version.clone(),
                available: available.clone(),
                source: source.clone(),
            });
        }
    }
    out
}

fn missing() -> Error {
    Error::msg("winget isn't installed (it comes with 'App Installer' from the Store)")
}

/// Programs winget can update. Store ('msstore') rows are left to Storely's own Store engine.
pub fn list_upgrades() -> Result<Vec<Upgrade>> {
    let mut c = Command::new(exe().ok_or_else(missing)?);
    c.arg("upgrade").args(COMMON);
    let Some((_, out, _)) = win::run(&mut c, 180, None)? else { bail!("winget didn't answer within 180 s") };
    Ok(parse_upgrades(&out).into_iter().filter(|u| u.source.eq_ignore_ascii_case("winget")).collect())
}

fn spinner(l: &str) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[\s\-\\|/\x{2588}\x{2592}\x{2591}]*$|^\s*[\d.]+ (KB|MB|GB) / [\d.]+ (KB|MB|GB)\s*$").unwrap()
    });
    RE.is_match(l)
}

pub fn explain(code: u32, seen: &[String]) -> String {
    if let Some((_, t)) = ERRORS.iter().find(|e| e.0 == code) {
        return t.to_string();
    }
    let last: String = seen.last().map(|l| l.chars().take(200).collect()).unwrap_or_default();
    format!("winget failed (0x{code:08X}){}", if last.is_empty() { last } else { format!(": {last}") })
}

/// Update one program; returns a remark, usually "" (winget doesn't say the new version).
pub fn upgrade(id: &str, report: Report, cancel: &AtomicBool) -> Result<String> {
    if !valid_id(id) {
        bail!("not a winget package id: {id:?}");
    }
    let mut c = Command::new(exe().ok_or_else(missing)?);
    c.args(["upgrade", "--id", id, "--exact", "--source", "winget", "--silent", "--accept-package-agreements"]).args(COMMON);
    let (code, seen) = stream(&mut c, Duration::from_secs(3600), report, cancel)?;
    match SUCCESS.iter().find(|s| s.0 == code) {
        Some((_, t)) => Ok(t.to_string()),
        None => Err(Error::Msg(explain(code, &seen))),
    }
}

/// Run and pass on each meaningful line as it appears. Cancel or time-out ends the installer it started too.
fn stream(c: &mut Command, timeout: Duration, report: Report, cancel: &AtomicBool) -> Result<(u32, Vec<String>)> {
    let mut p = c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).creation_flags(NO_WINDOW).spawn()?;
    let mut out = p.stdout.take().ok_or_else(missing)?;
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let (mut line, mut buf) = (Vec::new(), [0u8; 4096]);
        while let Ok(n @ 1..) = out.read(&mut buf) {
            for b in &buf[..n] {
                if !matches!(b, b'\r' | b'\n') {
                    line.push(*b);
                } else if !line.is_empty() && tx.send(String::from_utf8_lossy(&line).trim().to_string()).is_ok() {
                    line.clear();
                }
            }
        }
    });
    let (end, mut seen) = (Instant::now() + timeout, vec![]);
    loop {
        while let Ok(l) = rx.recv_timeout(Duration::from_millis(100)) {
            if !spinner(&l) {
                report("install", 0, 0, &l.chars().take(120).collect::<String>());
                seen.push(l);
            }
        }
        if let Some(st) = p.try_wait()? {
            return Ok((st.code().unwrap_or(-1) as u32, seen));
        }
        let stop = cancel.load(Ordering::SeqCst);
        if stop || Instant::now() > end {
            win::kill_tree(p.id());
            let _ = p.kill();
            let _ = p.wait();
            if stop {
                return Err(Error::Cancelled);
            }
            bail!("winget took longer than {} minutes - stopped", timeout.as_secs() / 60);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::quiet;

    const TABLE: &str = "\r   - \r   \\ \rName              Id                Version   Available Source\r\n\
        ----------------------------------------------------------------\r\n\
        Google Chrome     Google.Chrome     1.0       2.0       winget\r\n\
        7-Zip \u{e9}\u{e9}          7zip.7zip         22.01     24.08     winget\r\n\
        Store thing       9NBLGGH4NNS1      1.0       1.1       msstore\r\n\
        Very long one     Some.Very.Lon\u{2026}    1.0       2.0       winget\r\n\
        3 upgrades available.\r\n";

    #[test]
    fn table_is_read() {
        let u = parse_upgrades(TABLE);
        assert_eq!(u.iter().map(|x| x.id.as_str()).collect::<Vec<_>>(), ["Google.Chrome", "7zip.7zip", "9NBLGGH4NNS1"]);
        assert_eq!((u[1].name.as_str(), u[1].version.as_str(), u[1].available.as_str()), ("7-Zip \u{e9}\u{e9}", "22.01", "24.08"));
        assert!(parse_upgrades("No installed package found.").is_empty() && parse_upgrades("").is_empty());
    }

    #[test]
    fn long_version_is_not_cut_in_two() {
        let rows = parse_upgrades(
            "Name       Id          Version   Available  Source\n\
             --------------------------------------------------\n\
             Good App   Good.App    1.0       2.0        winget\n\
             Long Ver   Long.Ver    1.2.3.456789  2.0    winget",
        );
        let got: Vec<_> = rows.iter().map(|u| (u.id.as_str(), u.version.as_str(), u.available.as_str())).collect();
        assert_eq!(got, [("Good.App", "1.0", "2.0"), ("Long.Ver", "1.2.3.456789", "2.0")]);
    }

    #[test]
    fn rows_that_overflow_their_column_are_split_on_gaps() {
        let t = "Name   Id    Version  Available  Source\n----\nA much longer name  Foo.Bar  1.0  2.0  winget\n";
        let u = parse_upgrades(t);
        assert_eq!((u.len(), u[0].id.as_str(), u[0].name.as_str()), (1, "Foo.Bar", "A much longer name"));
    }

    /// Prints the rows found in a saved `winget upgrade` listing (WINGET_TXT), to compare with another version.
    #[test]
    #[ignore = "needs a saved listing"]
    fn compare_live() {
        let t = std::fs::read_to_string(std::env::var("WINGET_TXT").unwrap()).unwrap();
        for u in parse_upgrades(&t) {
            println!("ROW {}|{}|{}|{}|{}", u.name, u.id, u.version, u.available, u.source);
        }
    }

    #[test]
    fn ids_are_checked() {
        for bad in ["", "--all", "a b", "a;b", "x\u{2026}", "a\n"] {
            assert!(!valid_id(bad) && upgrade(bad, &quiet, &AtomicBool::new(false)).is_err(), "{bad:?}");
        }
        assert!(valid_id("Notepad++.Notepad++"));
    }

    #[test]
    fn codes_in_words() {
        assert!(explain(0x8A150101, &[]).contains("close it"));
        assert_eq!(explain(0x1234, &["odd".into()]), "winget failed (0x00001234): odd");
        assert!(spinner("  | ") && spinner(" 1.5 MB / 20 MB ") && !spinner("Installing"));
    }

    #[test]
    fn output_is_passed_on_and_cancel_ends_everything() {
        let cmd = |a: &str| {
            let mut c = Command::new("cmd");
            c.args(["/c", a]);
            c
        };
        let no = AtomicBool::new(false);
        let (code, seen) = stream(&mut cmd("echo hello& echo -& exit 7"), Duration::from_secs(20), &quiet, &no).unwrap();
        assert_eq!((code, seen), (7, vec!["hello".to_string()]));
        let t = Instant::now();
        let r = stream(&mut cmd("ping -n 30 127.0.0.1"), Duration::from_secs(20), &quiet, &AtomicBool::new(true));
        assert!(r == Err(Error::Cancelled) && t.elapsed().as_secs() < 10);
        let r = stream(&mut cmd("ping -n 30 127.0.0.1 >nul"), Duration::from_secs(1), &quiet, &no);
        assert!(r.unwrap_err().to_string().contains("took longer"));
    }
}
