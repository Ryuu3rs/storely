//! Windows Task Scheduler, spoken to directly.

use windows::Win32::Foundation::{VARIANT_FALSE, VARIANT_TRUE};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::TaskScheduler::*;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{BSTR, Interface};

use crate::error::Result;
use crate::win::{self, xml_escape};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Info {
    pub state: String,
    pub program: String,
    pub last_run: String,
    pub next_run: String,
    pub last_result: i32,
}

fn folder() -> Result<ITaskFolder> {
    unsafe {
        win::keep_com();
        let s: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
        let no = VARIANT::default();
        s.Connect(&no, &no, &no, &no)?;
        Ok(s.GetFolder(&BSTR::from("\\"))?)
    }
}

/// Task Scheduler's day-number dates (local time) -> text; "" = never.
fn date(d: f64) -> String {
    if d < 36526.0 {
        return String::new();
    }
    let (y, m, day, h, mi, _) = win::civil(((d - 25569.0) * 86400.0).round() as i64);
    format!("{y:04}-{m:02}-{day:02} {h:02}:{mi:02}")
}

pub fn info(name: &str) -> Option<Info> {
    unsafe {
        let t = folder().ok()?.GetTask(&BSTR::from(name)).ok()?;
        let program = || -> windows::core::Result<String> {
            let mut path = BSTR::new();
            t.Definition()?.Actions()?.get_Item(1)?.cast::<IExecAction>()?.Path(&mut path)?;
            Ok(path.to_string())
        };
        Some(Info {
            state: match t.State().ok()? {
                TASK_STATE_DISABLED => "Disabled",
                TASK_STATE_QUEUED => "Queued",
                TASK_STATE_RUNNING => "Running",
                _ => "Ready",
            }
            .into(),
            program: program().unwrap_or_default(),
            last_run: t.LastRunTime().map(date).unwrap_or_default(),
            next_run: t.NextRunTime().map(date).unwrap_or_default(),
            last_result: t.LastTaskResult().unwrap_or(0),
        })
    }
}

pub enum RunAs<'a> {
    /// this user, when signed in, without admin
    User { sid: &'a str },
    System,
}

fn definition(program: &str, args: &str, dir: &str, who: &RunAs, triggers: &str, limit: &str) -> String {
    let e = xml_escape;
    let principal = match who {
        RunAs::User { sid } => format!(
            "<UserId>{}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel>",
            e(sid)
        ),
        RunAs::System => "<UserId>S-1-5-18</UserId><RunLevel>HighestAvailable</RunLevel>".into(),
    };
    format!(
        r#"<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task"><Triggers>{triggers}</Triggers><Principals><Principal id="Author">{principal}</Principal></Principals><Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy><DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries><StopIfGoingOnBatteries>false</StopIfGoingOnBatteries><StartWhenAvailable>true</StartWhenAvailable><ExecutionTimeLimit>{limit}</ExecutionTimeLimit></Settings><Actions Context="Author"><Exec><Command>{}</Command><Arguments>{}</Arguments><WorkingDirectory>{}</WorkingDirectory></Exec></Actions></Task>"#,
        e(program),
        e(args),
        e(dir)
    )
}

fn register(name: &str, xml: &str, logon: TASK_LOGON_TYPE) -> Result<()> {
    let no = VARIANT::default();
    unsafe { folder()?.RegisterTask(&BSTR::from(name), &BSTR::from(xml), TASK_CREATE_OR_UPDATE.0, &no, &no, logon, &no)? };
    Ok(())
}

/// Runs as you, without admin: five minutes after sign-in and every `hours` hours.
pub fn register_for_user(name: &str, program: &str, args: &str, dir: &str, sid: &str, hours: u32) -> Result<()> {
    let start = win::local_time(win::unix_now() + 1800, "%Y-%m-%dT%H:%M:%S");
    let triggers = format!(
        "<LogonTrigger><Enabled>true</Enabled><UserId>{}</UserId><Delay>PT5M</Delay></LogonTrigger><TimeTrigger>\
         <Repetition><Interval>PT{hours}H</Interval></Repetition><StartBoundary>{start}</StartBoundary>\
         <Enabled>true</Enabled></TimeTrigger>",
        xml_escape(sid)
    );
    let xml = definition(program, args, dir, &RunAs::User { sid }, &triggers, "PT3H");
    register(name, &xml, TASK_LOGON_INTERACTIVE_TOKEN)
}

/// A one-off SYSTEM task, started right away (needs admin). The caller removes it afterwards.
pub fn run_as_system(name: &str, program: &str, args: &str, dir: &str) -> Result<()> {
    register(name, &definition(program, args, dir, &RunAs::System, "", "PT1H"), TASK_LOGON_SERVICE_ACCOUNT)?;
    unsafe { folder()?.GetTask(&BSTR::from(name))?.Run(&VARIANT::default())? };
    Ok(())
}

pub fn delete(name: &str) -> Result<()> {
    unsafe { folder()?.DeleteTask(&BSTR::from(name), 0)? };
    Ok(())
}

/// Turn a task on or off (used to leave the user's own schedule alone while testing).
pub fn enable(name: &str, on: bool) -> Result<()> {
    unsafe { folder()?.GetTask(&BSTR::from(name))?.SetEnabled(if on { VARIANT_TRUE } else { VARIANT_FALSE })? };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definitions_are_valid_xml_even_with_odd_paths() {
        let x = definition(r"C:\A & B\x.exe", "--auto \"q\"", r"C:\A & B", &RunAs::System, "", "PT1H");
        let d = roxmltree::Document::parse(&x).unwrap();
        let get = |n: &str| d.descendants().find(|e| e.tag_name().name() == n).and_then(|e| e.text()).unwrap().to_string();
        assert_eq!((get("Command").as_str(), get("Arguments").as_str()), (r"C:\A & B\x.exe", "--auto \"q\""));
    }

    #[test]
    fn user_task_round_trip() {
        let name = format!("Storely test {}", std::process::id());
        let sid = win::user_sid().unwrap();
        register_for_user(&name, r"C:\Windows\System32\cmd.exe", "/c exit 0", r"C:\Windows", &sid, 6).unwrap();
        let i = info(&name).unwrap();
        delete(&name).unwrap();
        assert_eq!((i.state.as_str(), i.program.as_str()), ("Ready", r"C:\Windows\System32\cmd.exe"));
        assert!(!i.next_run.is_empty() && i.last_run.is_empty(), "{i:?}");
        assert_eq!(info(&name), None);
    }

    /// COM starts on one thread, others use Windows objects, the first thread ends, and those objects are used again.
    /// Without `win::keep_com` that ends the program (access violation), but only when run on its own:
    /// `cargo test threads_ending`.
    #[test]
    fn threads_ending_do_not_break_other_threads() {
        use std::sync::mpsc::channel;
        let on_a_thread = || {
            std::thread::spawn(|| {
                crate::win::metered();
                crate::storequeue::items();
                assert!(crate::volumes::volumes().is_ok() && crate::winapps::installed().is_ok());
            })
            .join()
            .unwrap()
        };
        for _ in 0..3 {
            let ((started, wait_started), (end, wait_end)) = (channel(), channel::<()>());
            let first = std::thread::spawn(move || {
                info("no such task");
                started.send(()).unwrap();
                let _ = wait_end.recv();
            });
            wait_started.recv().unwrap();
            on_a_thread();
            end.send(()).unwrap();
            first.join().unwrap();
            on_a_thread();
        }
    }

    #[test]
    fn dates() {
        assert_eq!(date(0.0), "");
        assert_eq!(date(46379.5), "2026-12-23 12:00");
    }
}
