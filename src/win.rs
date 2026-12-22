//! Small Windows helpers: time, PowerShell, the PC-wide install lock, processes, services, toasts, action tokens.

use std::ffi::c_void;
use std::io::Read;
use std::marker::PhantomData;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::json;
use windows::Win32::Foundation::{
    CloseHandle, FILETIME, GetLastError, HANDLE, HLOCAL, LocalFree, SYSTEMTIME, WAIT_ABANDONED, WAIT_OBJECT_0,
};
use windows::Win32::Globalization::{GetUserDefaultGeoName, GetUserDefaultLocaleName};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::Services::*;
use windows::Win32::System::Threading::*;
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
use windows::Win32::UI::Shell::{SEE_MASK_FLAG_NO_UI, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows::core::{HSTRING, PCWSTR, PWSTR};
use windows_registry::{CURRENT_USER, LOCAL_MACHINE};

use crate::error::{Error, Result, bail};
use crate::paths::{APP_ID, DATA_DIR, INSTALLED, PROGRAM_FILES, SYSTEM32};

pub const NO_WINDOW: u32 = 0x0800_0000;

// ------------------------------------------------------------------------------------------------------- time, ids

pub fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

pub fn now_f() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64()
}

/// Seconds since 1970 -> (year, month, day, hour, minute, second), UTC.
pub fn civil(t: i64) -> (i64, u32, u32, u32, u32, u32) {
    let (days, s) = (t.div_euclid(86400), t.rem_euclid(86400) as u32);
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d, s / 3600, s / 60 % 60, s % 60)
}

/// "2026-10-03T12:30:00..." (UTC) -> seconds since 1970.
pub fn parse_iso(s: &str) -> Option<u64> {
    let n = |a: usize, b: usize| s.get(a..b)?.parse::<i64>().ok();
    let (y, m, d) = (n(0, 4)?, n(5, 7)?, n(8, 10)?);
    let (h, mi, sec) = (n(11, 13).unwrap_or(0), n(14, 16).unwrap_or(0), n(17, 19).unwrap_or(0));
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2.rem_euclid(400);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let days = era * 146097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719468;
    u64::try_from(days * 86400 + h * 3600 + mi * 60 + sec).ok()
}

fn local_parts(t: u64) -> SYSTEMTIME {
    let ticks = (t + 11_644_473_600) * 10_000_000;
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc).is_ok() && SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).is_ok() {
            return local;
        }
    }
    utc
}

/// strftime for the few codes this app uses.
pub fn local_time(t: u64, fmt: &str) -> String {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let l = local_parts(t);
    fmt.replace("%Y", &format!("{:04}", l.wYear))
        .replace("%m", &format!("{:02}", l.wMonth))
        .replace("%d", &format!("{:02}", l.wDay))
        .replace("%H", &format!("{:02}", l.wHour))
        .replace("%M", &format!("{:02}", l.wMinute))
        .replace("%S", &format!("{:02}", l.wSecond))
        .replace("%b", MONTHS.get((l.wMonth as usize).wrapping_sub(1)).unwrap_or(&""))
}

pub fn local_hour(t: u64) -> u32 {
    u32::from(local_parts(t).wHour)
}

pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("Windows' random generator");
    b
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn uuid4() -> String {
    let mut b = random::<16>();
    b[6] = b[6] & 0x0f | 0x40;
    b[8] = b[8] & 0x3f | 0x80;
    let h = hex(&b);
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

pub fn wide(s: impl AsRef<std::ffi::OsStr>) -> HSTRING {
    HSTRING::from(s.as_ref())
}

pub fn os_version() -> String {
    let k = LOCAL_MACHINE.open(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");
    let build = k.as_ref().ok().and_then(|k| k.get_string("CurrentBuildNumber").ok()).unwrap_or_else(|| "26100".into());
    let ubr = k.as_ref().ok().and_then(|k| k.get_u32("UBR").ok()).unwrap_or(0);
    format!("10.0.{build}.{ubr}")
}

// ------------------------------------------------------------------------------------------------------ PowerShell

pub struct Output {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    /// Whatever the command complained about, cut to `n` characters.
    pub fn complaint(&self, n: usize) -> String {
        let s = if self.stderr.trim().is_empty() { &self.stdout } else { &self.stderr };
        s.trim().chars().take(n).collect()
    }

    /// Our scripts end with 'OK' when every step before it worked.
    pub fn said_ok(&self) -> bool {
        self.stdout.trim().ends_with("OK")
    }
}

/// PowerShell 7 if it's installed in its normal (admin-only) place, else Windows PowerShell 5.1 - always by full path,
/// never whatever 'pwsh' a PATH entry happens to point at.
static PWSH: LazyLock<PathBuf> = LazyLock::new(|| {
    let p = PROGRAM_FILES.join(r"PowerShell\7\pwsh.exe");
    if p.exists() { p } else { SYSTEM32.join(r"WindowsPowerShell\v1.0\powershell.exe") }
});
/// Set by the admin/SYSTEM helper: load the modules it uses from System32 by path, so a same-named module planted in
/// the user's Documents\PowerShell\Modules can't stand in for them.
static TRUSTED_ONLY: AtomicBool = AtomicBool::new(false);

pub fn trust_system_modules() {
    TRUSTED_ONLY.store(true, Ordering::SeqCst);
}

fn prelude() -> String {
    let mut s = "[Console]::OutputEncoding = [Text.Encoding]::UTF8; if ($PSStyle) { $PSStyle.OutputRendering = 'PlainText' }; "
        .to_string();
    if TRUSTED_ONLY.load(Ordering::SeqCst) {
        for m in ["Appx", "ScheduledTasks"] {
            let p = SYSTEM32.join(format!(r"WindowsPowerShell\v1.0\Modules\{m}\{m}.psd1"));
            s += &format!("Import-Module -Name {} -ErrorAction Stop; ", q(p.to_string_lossy()));
        }
    }
    s
}

/// A PowerShell string literal.
pub fn q(s: impl AsRef<str>) -> String {
    // PowerShell also accepts the typographic quotes as string delimiters
    let mut out = String::from("'");
    for c in s.as_ref().chars() {
        out.push(c);
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

pub fn ps(script: &str, timeout: u64) -> Result<Output> {
    let mut c = Command::new(&*PWSH);
    c.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command"]).arg(prelude() + script);
    if !PWSH.ends_with("pwsh.exe") {
        // an inherited PSModulePath from PowerShell 7 makes 5.1 load 7's modules and fail
        c.env_remove("PSModulePath");
    }
    run(&mut c, timeout, None)?.map(|(ok, stdout, stderr)| Output { ok: ok == 0, stdout, stderr }).ok_or_else(|| {
        Error::Msg(format!(
            "Windows didn't answer within {timeout} seconds - it may still be busy (for example just after a jam was \
             cleared). Try again in a minute."
        ))
    })
}

/// Run hidden with a hard time limit: (exit code, stdout, stderr), or None if it took too long (then it's ended).
pub fn run(c: &mut Command, timeout: u64, cancel: Option<&AtomicBool>) -> Result<Option<(i32, String, String)>> {
    let mut child =
        c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).creation_flags(NO_WINDOW).spawn()?;
    let reader = |mut r: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut b = Vec::new();
            let _ = r.read_to_end(&mut b);
            strip_ansi(&String::from_utf8_lossy(&b))
        })
    };
    let out = reader(Box::new(child.stdout.take().unwrap()));
    let err = reader(Box::new(child.stderr.take().unwrap()));
    let end = Instant::now() + Duration::from_secs(timeout);
    let mut nap = 5;
    loop {
        if let Some(st) = child.try_wait()? {
            return Ok(Some((st.code().unwrap_or(-1), out.join().unwrap_or_default(), err.join().unwrap_or_default())));
        }
        let cancelled = cancel.is_some_and(|c| c.load(Ordering::SeqCst));
        if cancelled || Instant::now() > end {
            kill_tree(child.id());
            let _ = child.kill();
            let _ = child.wait();
            return if cancelled { Err(Error::Cancelled) } else { Ok(None) };
        }
        std::thread::sleep(Duration::from_millis(nap));
        nap = (nap * 2).min(50);
    }
}

/// End a process and everything it started.
pub fn kill_tree(pid: u32) {
    let _ = Command::new(SYSTEM32.join("taskkill.exe"))
        .args(["/T", "/F", "/PID", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(NO_WINDOW)
        .status();
}

fn strip_ansi(s: &str) -> String {
    static RE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\x1b\[[0-9;?]*[A-Za-z]").unwrap());
    RE.replace_all(s, "").into_owned()
}

/// Quote arguments the way Windows programs split them again.
pub fn cmdline(args: &[impl AsRef<str>]) -> String {
    let one = |a: &str| {
        if !a.is_empty() && !a.contains([' ', '\t', '"']) {
            return a.to_string();
        }
        let (mut out, mut slashes) = (String::from("\""), 0);
        for c in a.chars() {
            match c {
                '\\' => slashes += 1,
                '"' => {
                    out.push_str(&"\\".repeat(slashes + 1));
                    slashes = 0;
                }
                _ => slashes = 0,
            }
            out.push(c);
        }
        out + &"\\".repeat(slashes) + "\""
    };
    args.iter().map(|a| one(a.as_ref())).collect::<Vec<_>>().join(" ")
}

/// ShellExecuteEx. Returns the started process when `wait` (caller closes it), Err(code) if Windows refused.
pub fn shell_exec(verb: &str, file: &str, params: &str, dir: &str, show: i32, wait: bool) -> Result<HANDLE, u32> {
    let (verb, file, params, dir) = (wide(verb), wide(file), wide(params), wide(dir));
    let mut sei = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_FLAG_NO_UI | if wait { SEE_MASK_NOCLOSEPROCESS } else { 0 },
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        lpDirectory: PCWSTR(dir.as_ptr()),
        nShow: show,
        ..Default::default()
    };
    use windows::Win32::System::Com::*;
    unsafe {
        let co = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let r = ShellExecuteExW(&mut sei).map_err(|_| GetLastError().0.max(1));
        if co.is_ok() {
            CoUninitialize();
        }
        r.map(|_| sei.hProcess)
    }
}

/// Start COM once, for as long as the program runs. Starting it per thread (CoInitializeEx) would shut it down, and unload
/// Windows' libraries, as soon as that thread ends, while other threads still use them.
pub fn keep_com() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = unsafe { windows::Win32::System::Com::CoIncrementMTAUsage() };
    });
}

/// Open a web page, settings page or folder. Only for addresses we built or checked.
pub fn open(target: &str) {
    let _ = shell_exec("open", target, "", "", 1, false);
}

/// Windows is signing out or shutting down.
pub fn shutting_down() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_SHUTTINGDOWN};
    unsafe { GetSystemMetrics(SM_SHUTTINGDOWN) != 0 }
}

pub fn copy_text(s: &str) {
    use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
    const CF_UNICODETEXT: u32 = 13;
    let w: Vec<u16> = s.encode_utf16().chain([0]).collect();
    unsafe {
        if OpenClipboard(None).is_err() {
            return;
        }
        let _ = EmptyClipboard();
        if let Ok(h) = GlobalAlloc(GMEM_MOVEABLE, w.len() * 2) {
            let p = GlobalLock(h) as *mut u16;
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
                let _ = GlobalUnlock(h);
                let _ = SetClipboardData(CF_UNICODETEXT, Some(HANDLE(h.0))); // Windows owns the memory now
            }
        }
        let _ = CloseClipboard();
    }
}

/// Is one of our windows the one the user is working in?
pub fn in_front() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid)) };
    pid == std::process::id()
}

/// Bring this thread's window with that title to the front.
pub fn to_front(title: &str) {
    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{EnumThreadWindows, GetWindowTextW, SetForegroundWindow};
    unsafe extern "system" fn each(h: HWND, want: LPARAM) -> windows::core::BOOL {
        unsafe {
            let mut buf = [0u16; 64];
            let n = GetWindowTextW(h, &mut buf) as usize;
            let want = &*(want.0 as *const String);
            if String::from_utf16_lossy(&buf[..n]) == *want {
                let _ = SetForegroundWindow(h);
            }
        }
        true.into()
    }
    let title = title.to_string();
    unsafe {
        let _ = EnumThreadWindows(GetCurrentThreadId(), Some(each), LPARAM(&title as *const String as isize));
    }
}

// ---------------------------------------------------------------------------------------------------- install lock

/// One install at a time across the window, the background updater, the CLI and the Python version (Windows' installer
/// jams when jobs overlap). A named mutex: Windows frees it if the holder dies, and the same thread may take it twice.
pub struct InstallLock(HANDLE);
pub struct LockGuard<'a>(&'a InstallLock, PhantomData<*const ()>);
unsafe impl Send for InstallLock {}
unsafe impl Sync for InstallLock {}

impl InstallLock {
    pub fn new(name: &str) -> Self {
        let name = wide(name);
        InstallLock(unsafe { CreateMutexW(None, false, &name) }.unwrap_or_default())
    }

    fn try_take(&self, ms: u32) -> bool {
        let r = unsafe { WaitForSingleObject(self.0, ms) };
        r == WAIT_OBJECT_0 || r == WAIT_ABANDONED
    }

    pub fn busy(&self) -> bool {
        if self.try_take(0) {
            let _ = unsafe { ReleaseMutex(self.0) };
            return false;
        }
        true
    }

    pub fn take(&self, cancel: &AtomicBool) -> Result<LockGuard<'_>> {
        if self.0.is_invalid() {
            bail!("couldn't reserve Windows' installer - restart Storely and try again");
        }
        let end = Instant::now() + Duration::from_secs(2 * 3600);
        while !self.try_take(250) {
            if cancel.load(Ordering::SeqCst) {
                return Err(Error::Cancelled);
            }
            if Instant::now() > end {
                bail!("another install has been holding Windows' installer for over 2 hours - try again later");
            }
        }
        Ok(LockGuard(self, PhantomData))
    }
}

impl Drop for LockGuard<'_> {
    fn drop(&mut self) {
        let _ = unsafe { ReleaseMutex(self.0.0) };
    }
}

impl Drop for InstallLock {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

// ------------------------------------------------------------------------------------------------------ disk space

/// (free, total) bytes of the disk holding `path`.
pub fn disk_usage(path: &Path) -> Option<(u64, u64)> {
    let (mut free, mut total) = (0, 0);
    unsafe { GetDiskFreeSpaceExW(&wide(path), Some(&mut free), Some(&mut total), None) }.ok()?;
    Some((free, total))
}

/// Fail early, in plain words, instead of halfway through a download or an install.
pub fn need_space(at: &Path, needed: u64, what: &str) -> Result<()> {
    let Some((free, _)) = disk_usage(at) else { return Ok(()) };
    if free < needed {
        let gb = |n: u64| format!("{:.1} GB", n as f64 / 1073741824.0);
        let drive: String = at.to_string_lossy().chars().take(2).collect();
        bail!("Not enough space on {drive} for {what}: needs about {}, {} free", gb(needed), gb(free));
    }
    Ok(())
}

pub fn anchor(path: &str) -> Option<String> {
    let b = path.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\').then(|| path[..3].to_string())
}

pub fn folder_size(path: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(path) else { return 0 };
    rd.flatten()
        .map(|e| match e.metadata() {
            // a link to another folder reports itself as neither a plain file nor a folder: not followed
            Ok(m) if m.is_dir() => folder_size(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

// -------------------------------------------------------------------------------------------------------- accounts

fn sid_of(process: HANDLE) -> Option<String> {
    unsafe {
        let mut tok = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut tok).ok()?;
        let mut n = 0;
        let _ = GetTokenInformation(tok, TokenUser, None, 0, &mut n);
        let mut buf = vec![0u64; (n as usize).div_ceil(8)];
        let r = GetTokenInformation(tok, TokenUser, Some(buf.as_mut_ptr() as *mut c_void), n, &mut n);
        let _ = CloseHandle(tok);
        r.ok()?;
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut s = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut s).ok()?;
        let out = s.to_string().ok();
        LocalFree(Some(HLOCAL(s.0 as _)));
        out
    }
}

/// The signed-in account's SID, e.g. S-1-5-21-...-1001.
pub fn user_sid() -> Option<String> {
    sid_of(unsafe { GetCurrentProcess() })
}

pub fn process_sid(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let s = sid_of(h);
        let _ = CloseHandle(h);
        s
    }
}

/// First name of the signed-in person, or their account name.
pub fn first_name() -> String {
    use windows::Win32::Security::Authentication::Identity::{GetUserNameExW, NameDisplay};
    let (mut buf, mut n) = ([0u16; 256], 256u32);
    let named = unsafe { GetUserNameExW(NameDisplay, Some(PWSTR(buf.as_mut_ptr())), &mut n) };
    let full = if named { String::from_utf16_lossy(&buf[..(n as usize).min(256)]) } else { String::new() };
    let name = full.split_whitespace().next().map(str::to_string).unwrap_or_else(|| {
        std::env::var("USERNAME").unwrap_or_default().split('.').next().unwrap_or_default().to_string()
    });
    let mut c = name.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

/// (Store market, language) from Windows' own region settings, e.g. ("US", "en-US").
pub fn windows_region() -> (String, String) {
    let (mut geo, mut loc) = ([0u16; 16], [0u16; 85]);
    let text = |b: &[u16], n: i32| String::from_utf16_lossy(&b[..(n.max(1) - 1) as usize]);
    let g = unsafe { GetUserDefaultGeoName(&mut geo) };
    let l = unsafe { GetUserDefaultLocaleName(&mut loc) };
    let (g, l) = (text(&geo, g).to_uppercase(), text(&loc, l));
    let market = if g.len() == 2 && g.bytes().all(|b| b.is_ascii_alphabetic()) { g } else { "US".into() };
    (market, if l.is_empty() { "en-US".into() } else { l })
}

pub const MARKETS: &[(&str, &str)] = &[
    ("AR", "Argentina"), ("AU", "Australia"), ("AT", "Austria"), ("BE", "Belgium"), ("BR", "Brazil"), ("CA", "Canada"),
    ("CL", "Chile"), ("CO", "Colombia"), ("CZ", "Czechia"), ("DK", "Denmark"), ("EG", "Egypt"), ("FI", "Finland"),
    ("FR", "France"), ("DE", "Germany"), ("GR", "Greece"), ("HK", "Hong Kong"), ("HU", "Hungary"), ("IN", "India"),
    ("ID", "Indonesia"), ("IE", "Ireland"), ("IL", "Israel"), ("IT", "Italy"), ("JP", "Japan"), ("KE", "Kenya"),
    ("LU", "Luxembourg"), ("MY", "Malaysia"), ("MX", "Mexico"), ("NL", "Netherlands"), ("NZ", "New Zealand"),
    ("NG", "Nigeria"), ("NO", "Norway"), ("PE", "Peru"), ("PH", "Philippines"), ("PL", "Poland"), ("PT", "Portugal"),
    ("RO", "Romania"), ("SA", "Saudi Arabia"), ("SG", "Singapore"), ("SK", "Slovakia"), ("ZA", "South Africa"),
    ("KR", "South Korea"), ("ES", "Spain"), ("SE", "Sweden"), ("CH", "Switzerland"), ("TW", "Taiwan"),
    ("TH", "Thailand"), ("TR", "Turkey"), ("UA", "Ukraine"), ("AE", "United Arab Emirates"), ("GB", "United Kingdom"),
    ("US", "United States"), ("VN", "Vietnam"),
];

/// Has the user picked Storely for ms-windows-store:// links (Settings > Default apps)?
pub fn store_links_ours() -> bool {
    CURRENT_USER
        .open(r"Software\Microsoft\Windows\Shell\Associations\UrlAssociations\ms-windows-store\UserChoice")
        .and_then(|k| k.get_string("ProgId"))
        .is_ok_and(|p| p == "Storely.StoreLink" || p == "MyStore.StoreLink")
}

/// Where a new window goes: centred on the main screen, clear of the taskbar and never bigger than what's free.
/// `want` is the size without the frame, in 96-dpi pixels; the answer is (left, top, width, height), width and height
/// again without the frame, in real pixels.
pub fn place(want: (i32, i32)) -> Option<(i32, i32, u32, u32)> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::HiDpi::GetDpiForSystem;
    use windows::Win32::UI::WindowsAndMessaging::{SPI_GETWORKAREA, SystemParametersInfoW};
    let mut r = RECT::default();
    let dpi = unsafe {
        SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut r as *mut _ as *mut _), Default::default()).ok()?;
        GetDpiForSystem()
    };
    Some(centre((r.left, r.top, r.right, r.bottom), dpi, want))
}

fn centre((left, top, right, bottom): (i32, i32, i32, i32), dpi: u32, want: (i32, i32)) -> (i32, i32, u32, u32) {
    let real = |v: i32| (i64::from(v) * i64::from(dpi) / 96) as i32;
    // title bar and borders
    let (fw, fh) = (real(16), real(40));
    let w = real(want.0).min(right - left - fw).max(1);
    let h = real(want.1).min(bottom - top - fh).max(1);
    (left + (right - left - w - fw) / 2, top + (bottom - top - h - fh) / 2, w as u32, h as u32)
}

pub fn dark_theme() -> bool {
    CURRENT_USER
        .open(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize")
        .and_then(|k| k.get_u32("AppsUseLightTheme"))
        .map(|v| v == 0)
        .unwrap_or(true)
}

// --------------------------------------------------------------------------------------------- processes, services

struct Snapshot(HANDLE);
impl Drop for Snapshot {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

fn exe_of(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let (mut buf, mut n) = ([0u16; 1024], 1024u32);
        let r = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut n);
        let _ = CloseHandle(h);
        r.ok()?;
        Some(String::from_utf16_lossy(&buf[..n as usize]))
    }
}

/// Lower-cased program paths of everything running now.
pub fn running_exes() -> Vec<String> {
    let mut out = Vec::new();
    unsafe {
        let Ok(h) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return out };
        let snap = Snapshot(h);
        let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut more = Process32FirstW(snap.0, &mut e).is_ok();
        while more {
            out.extend(exe_of(e.th32ProcessID).map(|s| s.to_lowercase()));
            more = Process32NextW(snap.0, &mut e).is_ok();
        }
    }
    out
}

/// Is anything from this install folder running?
pub fn running(location: &str) -> bool {
    any_running(location, &running_exes())
}

pub fn any_running(location: &str, exes: &[String]) -> bool {
    let root = format!("{}\\", location.trim_end_matches('\\').to_lowercase());
    root.len() > 4 && exes.iter().any(|e| e.starts_with(&root))
}

/// Does this install folder hold a Windows service that is running now? (ChatGPT has one: it runs all the time, open or not.)
pub fn service_running_from(location: &str) -> bool {
    let root = format!("{}\\", location.trim_end_matches('\\').to_lowercase());
    if root.len() <= 4 {
        return false;
    }
    let Ok(all) = LOCAL_MACHINE.open(r"SYSTEM\CurrentControlSet\Services") else { return false };
    let Ok(names) = all.keys() else { return false };
    names.into_iter().any(|n| {
        let path = all.open(&n).and_then(|k| k.get_string("ImagePath")).unwrap_or_default().to_lowercase();
        path.trim_start_matches('"').starts_with(&root) && service_status(&n).is_some_and(|s| s.0 == "Running")
    })
}

struct Scm(SC_HANDLE);
impl Drop for Scm {
    fn drop(&mut self) {
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

fn service(name: &str, access: u32) -> Result<Scm> {
    unsafe {
        let m = Scm(OpenSCManagerW(None, None, SC_MANAGER_CONNECT)?);
        Ok(Scm(OpenServiceW(m.0, &wide(name), access)?))
    }
}

/// (state in plain words, process id)
pub fn service_status(name: &str) -> Option<(&'static str, u32)> {
    let s = service(name, SERVICE_QUERY_STATUS).ok()?;
    let mut b = [0u8; size_of::<SERVICE_STATUS_PROCESS>()];
    let mut n = 0;
    unsafe { QueryServiceStatusEx(s.0, SC_STATUS_PROCESS_INFO, Some(&mut b), &mut n) }.ok()?;
    let st = unsafe { std::ptr::read_unaligned(b.as_ptr() as *const SERVICE_STATUS_PROCESS) };
    let text = match st.dwCurrentState {
        SERVICE_RUNNING => "Running",
        SERVICE_STOPPED => "Stopped",
        SERVICE_START_PENDING => "Starting",
        SERVICE_STOP_PENDING => "Stopping",
        SERVICE_PAUSED => "Paused",
        SERVICE_PAUSE_PENDING => "Pausing",
        _ => "Resuming",
    };
    Some((text, st.dwProcessId))
}

pub fn service_wait(name: &str, state: &str, seconds: u64) -> bool {
    let end = Instant::now() + Duration::from_secs(seconds);
    loop {
        if service_status(name).is_some_and(|s| s.0 == state) {
            return true;
        }
        if Instant::now() > end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

pub fn service_stop(name: &str) -> Result<()> {
    let s = service(name, SERVICE_STOP)?;
    let mut st = SERVICE_STATUS::default();
    Ok(unsafe { ControlService(s.0, SERVICE_CONTROL_STOP, &mut st) }?)
}

pub fn service_start(name: &str) -> Result<()> {
    let s = service(name, SERVICE_START)?;
    match unsafe { StartServiceW(s.0, None) } {
        // 1056 = already running
        Err(e) if e.code().0 as u32 & 0xFFFF != 1056 => Err(e.into()),
        _ => Ok(()),
    }
}

/// Names of every service hosted by a process.
pub fn services_in(pid: u32) -> Vec<String> {
    let mut out = Vec::new();
    unsafe {
        let Ok(m) = OpenSCManagerW(None, None, SC_MANAGER_ENUMERATE_SERVICE).map(Scm) else { return out };
        let (mut need, mut count) = (0, 0);
        let _ = EnumServicesStatusExW(
            m.0, SC_ENUM_PROCESS_INFO, SERVICE_WIN32, SERVICE_ACTIVE, None, &mut need, &mut count, None, PCWSTR::null(),
        );
        let mut buf = vec![0u64; need as usize / 8 + 1024];
        let bytes = std::slice::from_raw_parts_mut(buf.as_mut_ptr() as *mut u8, buf.len() * 8);
        if EnumServicesStatusExW(
            m.0, SC_ENUM_PROCESS_INFO, SERVICE_WIN32, SERVICE_ACTIVE, Some(bytes), &mut need, &mut count, None, PCWSTR::null(),
        )
        .is_ok()
        {
            for s in std::slice::from_raw_parts(buf.as_ptr() as *const ENUM_SERVICE_STATUS_PROCESSW, count as usize) {
                if s.ServiceStatusProcess.dwProcessId == pid {
                    out.extend(s.lpServiceName.to_string());
                }
            }
        }
    }
    out
}

pub fn end_process(pid: u32) -> Result<()> {
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE, false, pid)?;
        let r = TerminateProcess(h, 1);
        let _ = CloseHandle(h);
        Ok(r?)
    }
}

// ----------------------------------------------------------------------------------------------- when not to work

/// True on a metered/capped connection (phone hotspot etc.) - big downloads should wait.
pub fn metered() -> bool {
    use windows::Networking::Connectivity::{NetworkCostType, NetworkInformation};
    let f = || -> windows::core::Result<bool> {
        let c = NetworkInformation::GetInternetConnectionProfile()?.GetConnectionCost()?;
        let t = c.NetworkCostType()?;
        Ok(t == NetworkCostType::Fixed || t == NetworkCostType::Variable || c.ApproachingDataLimit()? || c.OverDataLimit()?)
    };
    f().unwrap_or(false)
}

pub fn on_battery() -> bool {
    let mut s = SYSTEM_POWER_STATUS::default();
    unsafe { GetSystemPowerStatus(&mut s) }.is_ok() && s.ACLineStatus == 0
}

/// `quiet` = [start_hour, end_hour], e.g. [23, 7]; [] = off.
pub fn in_quiet_hours(quiet: &[u32], hour: u32) -> bool {
    match quiet {
        [a, b] if a < b => (*a..*b).contains(&hour),
        [a, b] if a > b => hour >= *a || hour < *b,
        _ => false,
    }
}

// --------------------------------------------------------------------------------------------------- notifications

pub fn xml_escape(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .map(|c| match c {
            '&' => "&amp;".into(),
            '<' => "&lt;".into(),
            '>' => "&gt;".into(),
            '"' => "&quot;".into(),
            '\'' => "&apos;".into(),
            c => c.to_string(),
        })
        .collect()
}

fn toast_xml(title: &str, body: &str, actions: &[(&str, String)], launch: &str) -> String {
    let e = xml_escape;
    let acts: String = actions
        .iter()
        .map(|(l, u)| format!("<action content=\"{}\" activationType=\"protocol\" arguments=\"{}\"/>", e(l), e(u)))
        .collect();
    let head = if launch.is_empty() {
        "<toast>".to_string()
    } else {
        format!("<toast activationType=\"protocol\" launch=\"{}\">", e(launch))
    };
    let acts = if acts.is_empty() { acts } else { format!("<actions>{acts}</actions>") };
    format!(
        "{head}<visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual>{acts}</toast>",
        e(title),
        e(body)
    )
}

/// Windows notification (works without a window). actions = (label, storely://... link); links only work in the
/// installed app, which registers that link type.
pub fn toast(title: &str, body: &str, actions: &[(&str, String)], launch: &str) -> bool {
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
    let (id, actions, launch) = if *INSTALLED {
        (APP_ID, actions, launch)
    } else {
        // a build folder has no Start menu shortcut carrying our identity: borrow PowerShell's
        (r"{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe", &[][..], "")
    };
    let f = || -> windows::core::Result<()> {
        let doc = XmlDocument::new()?;
        doc.LoadXml(&HSTRING::from(toast_xml(title, body, actions, launch)))?;
        ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(id))?
            .Show(&ToastNotification::CreateToastNotification(&doc)?)
    };
    f().is_ok()
}

// ----------------------------------------------------------------------------------------- one-time action links
// storely:// links can be opened by any web page, so links that DO something (not just open a page) carry a random
// token that only Storely's own notifications know, valid once and for a day.

fn token_file() -> PathBuf {
    DATA_DIR.join("action_token.json")
}

pub fn action_link(action: &str) -> String {
    let tok = hex(&random::<24>());
    let _ = crate::paths::write_json(
        &token_file(),
        &json!({"token": tok, "action": action, "expires": now_f() + 86400.0}),
    );
    format!("storely://{action}?token={tok}")
}

pub fn take_action_token(action: &str, token: &str) -> bool {
    take_token_at(&token_file(), action, token, now_f())
}

fn take_token_at(file: &Path, action: &str, token: &str, now: f64) -> bool {
    let Some(d) = crate::paths::read_json::<serde_json::Value>(file) else { return false };
    let want = d["token"].as_str().unwrap_or("");
    let same = want.len() == token.len() && want.bytes().zip(token.bytes()).fold(0, |a, (x, y)| a | (x ^ y)) == 0;
    let ok = !want.is_empty() && same && d["action"] == action && now < d["expires"].as_f64().unwrap_or(0.0);
    ok && std::fs::remove_file(file).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_open_fully_on_screen() {
        assert_eq!(centre((0, 0, 1920, 1032), 96, (1360, 900)), (272, 46, 1360, 900));
        for (area, dpi) in [((0, 0, 1366, 720), 96), ((0, 0, 1920, 1020), 144), ((-1280, 48, 0, 1024), 96), ((0, 0, 3840, 2100), 192)] {
            let (x, y, w, h) = centre(area, dpi, (1360, 900));
            let (fw, fh) = ((16 * dpi / 96) as i32, (40 * dpi / 96) as i32);
            assert!(x >= area.0 && y >= area.1, "{area:?}");
            assert!(x + w as i32 + fw <= area.2 && y + h as i32 + fh <= area.3, "{area:?}");
        }
        assert!(place((1360, 900)).is_some());
    }

    #[test]
    fn dates_round_trip() {
        assert_eq!(civil(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(civil(1_798_000_496), (2026, 12, 23, 4, 34, 56));
        assert_eq!(parse_iso("2026-12-23T04:34:56.123Z"), Some(1_798_000_496));
        assert_eq!(parse_iso("2024-02-29"), Some(1_709_164_800));
        assert_eq!(parse_iso("nope"), None);
    }

    #[test]
    fn quoting_is_injection_proof() {
        assert_eq!(q("a'; whoami; 'b"), "'a''; whoami; ''b'");
        assert_eq!(q("x\u{2019}; whoami #"), "'x\u{2019}\u{2019}; whoami #'");
        let evil = "x\u{2019}; 'PWNED' #";
        assert_eq!(ps(&format!("Write-Output {}", q(evil)), 60).unwrap().stdout.trim(), evil);
    }

    #[test]
    fn command_lines_like_windows_expects() {
        assert_eq!(cmdline(&["a", "b c", "", r#"say "hi""#, r"C:\a b\"]), r#"a "b c" "" "say \"hi\"" "C:\a b\\""#);
    }

    #[test]
    fn slow_powershell_is_ended_and_says_so_plainly() {
        let t = Instant::now();
        let e = ps("Start-Sleep 30", 1).err().unwrap().to_string();
        assert!(t.elapsed().as_secs() < 10 && e.contains("1 seconds") && !e.contains("Start-Sleep"));
    }

    #[test]
    fn install_lock_is_exclusive_and_reentrant() {
        let name = format!("Local\\Storely-Test-{}", std::process::id());
        let (a, no) = (InstallLock::new(&name), AtomicBool::new(false));
        let g = a.take(&no).unwrap();
        let _again = a.take(&no).unwrap();
        let n2 = name.clone();
        std::thread::spawn(move || {
            let b = InstallLock::new(&n2);
            assert!(b.busy());
            assert_eq!(b.take(&AtomicBool::new(true)).err(), Some(Error::Cancelled));
        })
        .join()
        .unwrap();
        drop(_again);
        drop(g);
        std::thread::spawn(move || assert!(!InstallLock::new(&name).busy())).join().unwrap();
    }

    #[test]
    fn space_check_in_plain_words() {
        let t = std::env::temp_dir();
        assert!(need_space(&t, 10u64.pow(18), "the download").unwrap_err().to_string().contains("Not enough space on"));
        assert!(need_space(&t, 1, "the download").is_ok());
    }

    #[test]
    fn action_token_is_one_time_bound_and_expires() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("t.json");
        let put = || std::fs::write(&f, r#"{"token":"abc","action":"update-all","expires":100}"#).unwrap();
        put();
        assert!(!take_token_at(&f, "other", "abc", 1.0));
        assert!(!take_token_at(&f, "update-all", "guess", 1.0));
        assert!(!take_token_at(&f, "update-all", "", 1.0));
        assert!(!take_token_at(&f, "update-all", "abc", 101.0));
        assert!(take_token_at(&f, "update-all", "abc", 1.0));
        assert!(!take_token_at(&f, "update-all", "abc", 1.0));
        std::fs::write(&f, r#"{"token":"","action":"update-all","expires":100}"#).unwrap();
        assert!(!take_token_at(&f, "update-all", "", 1.0));
    }

    #[test]
    fn quiet_hours_table() {
        for (q, h, want) in [
            (&[23, 7][..], 23, true), (&[23, 7], 3, true), (&[23, 7], 7, false), (&[23, 7], 12, false),
            (&[9, 17], 12, true), (&[9, 17], 17, false), (&[], 3, false), (&[5, 5], 5, false),
        ] {
            assert_eq!(in_quiet_hours(q, h), want, "{q:?} at {h}");
        }
    }

    #[test]
    fn toast_text_is_escaped() {
        let x = toast_xml("<b>", "a & \"b\"", &[("Go", "storely://x?a=1&b=2".into())], "storely://updates");
        assert!(roxmltree::Document::parse(&x).is_ok() && x.contains("&lt;b&gt;") && x.contains("a=1&amp;b=2"));
    }

    #[test]
    fn services_and_processes_are_readable() {
        let (st, _) = service_status("AppXSvc").unwrap();
        assert!(["Running", "Stopped", "Starting", "Stopping"].contains(&st));
        let me = std::env::current_exe().unwrap();
        assert!(running(&me.parent().unwrap().to_string_lossy()));
        assert!(!running("") && !running(r"C:\No\Such\Folder"));
        assert!(!service_running_from("") && !service_running_from(r"C:\No\Such\Folder"));
        assert!(service_running_from(&crate::paths::SYSTEM32.to_string_lossy()));
        assert!(user_sid().unwrap().starts_with("S-1-5-"));
        assert_eq!(process_sid(std::process::id()), user_sid());
    }
}
