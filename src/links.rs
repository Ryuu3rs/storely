//! Links that open Storely, and handing one to the copy that's already open.

use std::io::{Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::sync::LazyLock;

use regex::Regex;
use windows::Win32::Foundation::{ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_INBOUND};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeServerProcessId, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_WAIT, WaitNamedPipeW,
};
use windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

use crate::error::{Error, Result};
use crate::paths::INSTALLED;
use crate::win::{user_sid, wide};
use crate::{log, win, winapps};

#[derive(Clone, Debug, PartialEq)]
pub enum Link {
    Product(String),
    Family(String),
    Search(String),
    Updates,
    Library,
    Home,
    /// from our own notification, with its one-time token
    UpdateAll(String),
}

fn product_id(s: &str) -> Option<String> {
    // Store packages: 9 + 11 characters; desktop-installer apps (Discord, PowerToys...): XP + 12
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\A(9[A-Z0-9]{11}|XP[A-Z0-9]{12})\z").unwrap());
    RE.is_match(s).then(|| s.to_uppercase())
}

fn decode(s: &str) -> String {
    let (b, mut out, mut i) = (s.as_bytes(), vec![], 0);
    while i < b.len() {
        let hex = (b[i] == b'%').then(|| s.get(i + 1..i + 3)).flatten().and_then(|h| u8::from_str_radix(h, 16).ok());
        match hex {
            Some(v) => {
                out.push(v);
                i += 2;
            }
            None => out.push(if b[i] == b'+' { b' ' } else { b[i] }),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// ms-windows-store://pdp/?ProductId=9WZDNCRFJBMP, PFN=, search, updates, library; Store web pages
/// (apps.microsoft.com/detail/<id>, microsoft.com/store/productId/<id>); and our own storely://updates,
/// storely://update-all?token=... None = not a link we know (just show the window).
pub fn parse(text: &str) -> Option<Link> {
    let (scheme, rest) = text.trim().split_once(':')?;
    let rest = rest.trim_start_matches("//").split('#').next()?;
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (host, tail) = path.split_once('/').unwrap_or((path, ""));
    let host = host.to_lowercase();
    match scheme.to_lowercase().as_str() {
        "http" | "https" => {
            if !["apps.microsoft.com", "www.microsoft.com", "microsoft.com"].contains(&host.as_str()) {
                return None;
            }
            // only what follows /detail/, /productId/ or /p/ - never e.g. /collections/productivity
            let mut parts = tail.split('/').skip_while(|p| !["detail", "productid", "p"].contains(&p.to_lowercase().as_str()));
            parts.next()?;
            parts.find_map(product_id).map(Link::Product)
        }
        kind @ ("storely" | "ms-windows-store") => {
            let q = |name: &str| {
                let hit = query.split('&').filter_map(|p| p.split_once('=')).find(|(k, _)| k.eq_ignore_ascii_case(name));
                hit.map(|(_, v)| decode(v).trim().to_string()).filter(|v| !v.is_empty())
            };
            if kind == "storely" {
                return Some(match host.as_str() {
                    "update-all" => Link::UpdateAll(q("token").unwrap_or_default()),
                    "updates" => Link::Updates,
                    "library" => Link::Library,
                    _ => Link::Home,
                });
            }
            if let Some(id) = q("productid").as_deref().and_then(product_id) {
                return Some(Link::Product(id));
            }
            if let Some(f) = q("pfn").filter(|f| winapps::is_family(f)) {
                return Some(Link::Family(f));
            }
            Some(match host.as_str() {
                "downloadsandupdates" | "updates" => Link::Updates,
                "library" => Link::Library,
                "search" => q("query").map_or(Link::Home, |s| Link::Search(s.chars().take(200).collect())),
                _ => Link::Home,
            })
        }
        _ => None,
    }
}

// -------------------------------------------------------------------------------------------------- one copy at a time

/// A copy run from a build folder is its own thing: it neither answers for the installed Storely nor is answered by it.
fn pipe_name() -> Result<String> {
    let sid = user_sid().ok_or_else(|| Error::msg("couldn't read your account from Windows"))?;
    Ok(format!(r"\\.\pipe\Storely-{sid}{}", if *INSTALLED { "" } else { "-dev" }))
}

/// Pass a link to the copy that's already open. True if one was - and only if that copy is really this account's Storely
/// (another account could create a pipe with this name first).
pub fn hand_over(msg: &str) -> bool {
    pipe_name().is_ok_and(|n| send(&n, msg))
}

fn send(name: &str, msg: &str) -> bool {
    // the other end may look at who we are, but not act as us
    const SQOS_IDENTIFICATION: u32 = 0x0010_0000 | 0x0001_0000;
    let open = || std::fs::OpenOptions::new().write(true).security_qos_flags(SQOS_IDENTIFICATION).open(name);
    let pipe = match open() {
        Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) => {
            let _ = unsafe { WaitNamedPipeW(&wide(name), 1000) };
            open()
        }
        r => r,
    };
    let Ok(mut pipe) = pipe else { return false };
    let mut pid = 0;
    let ok = unsafe { GetNamedPipeServerProcessId(HANDLE(pipe.as_raw_handle()), &mut pid) }.is_ok();
    if !ok || win::process_sid(pid).is_none_or(|s| Some(s) != user_sid()) {
        return false;
    }
    let _ = unsafe { AllowSetForegroundWindow(pid) };
    let cut = msg.char_indices().map(|(i, c)| i + c.len_utf8()).take_while(|n| *n <= 4096).last().unwrap_or(0);
    pipe.write_all(&msg.as_bytes()[..cut]).is_ok()
}

/// Receive links from copies started later. Only this Windows account can talk to it.
pub fn listen(got: impl Fn(String) + Send + 'static) {
    let _ = std::thread::Builder::new().name("links".into()).spawn(move || {
        if let Err(e) = pipe_name().and_then(|n| serve(&n, &got)) {
            log::warn(&format!("can't receive links from other copies: {e}"));
        }
    });
}

fn serve(name: &str, got: &dyn Fn(String)) -> Result<()> {
    let sid = user_sid().ok_or_else(|| Error::msg("no account"))?;
    unsafe {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let sddl = wide(format!("D:P(A;;GA;;;{sid})"));
        ConvertStringSecurityDescriptorToSecurityDescriptorW(&sddl, SDDL_REVISION_1, &mut sd, None)?;
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        let mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
        let open = PIPE_ACCESS_INBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE;
        let h = CreateNamedPipeW(&wide(name), open, mode, 1, 0, 4096, 0, Some(&sa));
        LocalFree(Some(HLOCAL(sd.0)));
        if h.is_invalid() {
            return Err(windows::core::Error::from_win32().into());
        }
        // one connection at a time on the same pipe, so nobody can slip in between two of them
        let mut pipe = std::fs::File::from_raw_handle(h.0);
        loop {
            match ConnectNamedPipe(h, None) {
                Err(e) if e.code() != ERROR_PIPE_CONNECTED.to_hresult() => return Err(e.into()),
                _ => {}
            }
            let mut buf = vec![];
            let _ = (&mut pipe).take(4096).read_to_end(&mut buf);
            let _ = windows::Win32::System::Pipes::DisconnectNamedPipe(h);
            got(String::from_utf8_lossy(&buf).into_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_links() {
        let p = |id: &str| Some(Link::Product(id.into()));
        for (t, want) in [
            ("ms-windows-store://pdp/?ProductId=9wzdncrfjbmp", p("9WZDNCRFJBMP")),
            ("ms-windows-store://pdp?hl=en&productid=XP89DCGQ3K6VLD&x=1", p("XP89DCGQ3K6VLD")),
            ("ms-windows-store:pdp?ProductId=9WZDNCRFJBMP", p("9WZDNCRFJBMP")),
            ("ms-windows-store://pdp/?PFN=A.B_8wekyb3d8bbwe", Some(Link::Family("A.B_8wekyb3d8bbwe".into()))),
            ("ms-windows-store://search/?query=paint%20net", Some(Link::Search("paint net".into()))),
            ("ms-windows-store://search/?query=a+b%C3%A9%", Some(Link::Search("a b\u{e9}%".into()))),
            ("ms-windows-store://downloadsandupdates", Some(Link::Updates)),
            ("ms-windows-store:updates", Some(Link::Updates)),
            ("ms-windows-store://library", Some(Link::Library)),
            ("ms-windows-store://", Some(Link::Home)),
            ("https://apps.microsoft.com/detail/9wzdncrfjbmp?hl=en-gb&gl=GB", p("9WZDNCRFJBMP")),
            ("https://www.microsoft.com/en-gb/p/some-app/9wzdncrfjbmp#x", p("9WZDNCRFJBMP")),
            ("https://www.microsoft.com/store/productId/9WZDNCRFJBMP", p("9WZDNCRFJBMP")),
            ("storely://updates", Some(Link::Updates)),
            ("storely://update-all?token=abc", Some(Link::UpdateAll("abc".into()))),
            ("STORELY://nonsense", Some(Link::Home)),
        ] {
            assert_eq!(parse(t), want, "{t}");
        }
    }

    #[test]
    fn everything_else_is_not_a_link() {
        for t in [
            "", "calculator", "show", "file:///c:/x", "https://evil.example/detail/9WZDNCRFJBMP",
            "https://apps.microsoft.com.evil.example/detail/9WZDNCRFJBMP", "https://apps.microsoft.com/collections/productivity",
            "https://apps.microsoft.com/detail/9WZDNCRFJBMP0", "https://apps.microsoft.com/detail/", "javascript:alert(1)",
            "https://apps.microsoft.com@evil.example/detail/9WZDNCRFJBMP",
        ] {
            assert_eq!(parse(t), None, "{t}");
        }
        assert_eq!(parse("ms-windows-store://pdp/?PFN=../../x"), Some(Link::Home));
    }

    #[test]
    fn a_link_reaches_the_open_copy() {
        let name = format!(r"\\.\pipe\Storely-test-{}", std::process::id());
        assert!(!send(&name, "nobody there"));
        let (tx, rx) = std::sync::mpsc::channel();
        let n = name.clone();
        std::thread::spawn(move || serve(&n, &move |m| tx.send(m).unwrap()));
        std::thread::sleep(std::time::Duration::from_millis(300));
        for m in ["storely://updates", "show", &"\u{e9}".repeat(3000)] {
            assert!(send(&name, m), "{}", m.len());
            let r = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            assert!(m.starts_with(&r) && r.len() <= 4096 && !r.is_empty());
        }
        assert!(serve(&name, &|_| {}).is_err(), "a second listener can't take the name");
    }
}
