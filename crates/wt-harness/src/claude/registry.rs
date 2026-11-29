use std::{collections::BTreeMap, fs, path::Path};

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RegistryStatus {
    Busy,
    Shell,
    Idle,
    Waiting,
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistrySession {
    pub pid: u32,
    pub session_id: String,
    pub cwd: String,
    pub name: Option<String>,
    pub status: RegistryStatus,
    pub waiting_for: Option<String>,
    pub kind: String,
    pub entrypoint: String,
    pub started_at: i64,
    pub updated_at: i64,
    /// Claude's registry format is undocumented and can grow. Keep every
    /// field not modeled above so consumers can inspect future data.
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

pub fn read_registry(sessions_dir: &Path) -> Vec<RegistrySession> {
    let Ok(entries) = fs::read_dir(sessions_dir) else {
        return Vec::new();
    };
    let mut sessions = Vec::new();
    for entry in entries.flatten() {
        if entry.path().extension().is_none_or(|x| x != "json") {
            continue;
        }
        let Ok(bytes) = fs::read(entry.path()) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        let Some(pid) = value
            .get("pid")
            .and_then(Value::as_u64)
            .filter(|p| *p > 0 && *p <= u32::MAX as u64)
            .map(|p| p as u32)
        else {
            continue;
        };
        let Some(session_id) = value.get("sessionId").and_then(Value::as_str) else {
            continue;
        };
        let Some(cwd) = value.get("cwd").and_then(Value::as_str) else {
            continue;
        };
        let Some(raw_status) = value.get("status").and_then(Value::as_str) else {
            continue;
        };
        let status = match raw_status {
            "busy" => RegistryStatus::Busy,
            "shell" => RegistryStatus::Shell,
            "idle" => RegistryStatus::Idle,
            "waiting" => RegistryStatus::Waiting,
            _ => RegistryStatus::Unknown,
        };
        let known = [
            "pid",
            "sessionId",
            "cwd",
            "name",
            "status",
            "waitingFor",
            "kind",
            "entrypoint",
            "startedAt",
            "updatedAt",
        ];
        let extra = value
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(k, _)| !known.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let session = RegistrySession {
            pid,
            session_id: session_id.to_owned(),
            cwd: cwd.to_owned(),
            name: value.get("name").and_then(Value::as_str).map(str::to_owned),
            status,
            waiting_for: value
                .get("waitingFor")
                .and_then(Value::as_str)
                .map(str::to_owned),
            kind: value
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            entrypoint: value
                .get("entrypoint")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            started_at: value.get("startedAt").and_then(Value::as_i64).unwrap_or(0),
            updated_at: value.get("updatedAt").and_then(Value::as_i64).unwrap_or(0),
            extra,
        };
        if session.pid == 0 || !pid_alive(session.pid) {
            continue;
        }
        // A file left behind by a killed process names a pid another
        // process may reuse: its recorded start time must still match.
        if let Some(recorded) = session.extra.get("procStart").and_then(Value::as_str)
            && !same_process_start(session.pid, recorded)
        {
            continue;
        }
        sessions.push(session);
    }
    sessions
}

/// Whether the process `pid` started when `recorded` says, Claude Code's
/// `procStart` (`ps -o lstart` text, local time, `Sun Nov 29 02:08:32
/// 2026`). A start time that cannot be read or parsed is no evidence of
/// reuse, so it passes.
fn same_process_start(pid: u32, recorded: &str) -> bool {
    match (process_start_epoch(pid), parse_lstart(recorded)) {
        (Some(started), Some(recorded)) => (started - recorded).abs() <= 1,
        _ => true,
    }
}

/// `Sun Nov 29 02:08:32 2026` as epoch seconds in local time.
fn parse_lstart(text: &str) -> Option<i64> {
    let parts = text.split_whitespace().collect::<Vec<_>>();
    let [_, month, day, clock, year] = parts.as_slice() else {
        return None;
    };
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|name| name == month)?;
    let mut clock = clock.split(':').map(str::parse::<i32>);
    let (Some(Ok(hour)), Some(Ok(minute)), Some(Ok(second)), None) =
        (clock.next(), clock.next(), clock.next(), clock.next())
    else {
        return None;
    };
    #[cfg(unix)]
    {
        // SAFETY: an all-zero tm is valid input, and mktime only reads and
        // normalizes it.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        tm.tm_year = year.parse::<i32>().ok()? - 1900;
        tm.tm_mon = month as i32;
        tm.tm_mday = day.parse().ok()?;
        tm.tm_hour = hour;
        tm.tm_min = minute;
        tm.tm_sec = second;
        tm.tm_isdst = -1;
        // SAFETY: tm is a valid, initialized struct owned by this frame.
        let epoch = unsafe { libc::mktime(&mut tm) };
        (epoch != -1).then_some(epoch as i64)
    }
    #[cfg(not(unix))]
    {
        let _ = (month, year, day, hour, minute, second);
        None
    }
}

/// When the process `pid` started, epoch seconds.
#[cfg(target_os = "macos")]
fn process_start_epoch(pid: u32) -> Option<i64> {
    // SAFETY: proc_pidinfo writes at most `size` bytes into the zeroed
    // struct this frame owns.
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let written = libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        );
        (written == size).then_some(info.pbi_start_tvsec as i64)
    }
}

#[cfg(target_os = "linux")]
fn process_start_epoch(pid: u32) -> Option<i64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name may hold spaces and parentheses: fields follow the
    // last ')'. Start time is field 22, the 20th after it.
    let after = &stat[stat.rfind(')')? + 1..];
    let ticks: u64 = after.split_whitespace().nth(19)?.parse().ok()?;
    let boot: i64 = fs::read_to_string("/proc/stat")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()?;
    // SAFETY: sysconf has no preconditions.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    (hz > 0).then(|| boot + (ticks / hz as u64) as i64)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn process_start_epoch(_pid: u32) -> Option<i64> {
    None
}

/// The live registry entry of a wt slot: the one for its own conversation,
/// else, after `/clear` or `/resume` rewrote `sessionId` in place, the one
/// that still carries the slot's launch name in its directory. A primary
/// may also adopt a process with no name. More than one candidate is
/// ambiguous: `Err`.
pub fn live_entry_for<'a>(
    entries: &'a [RegistrySession],
    cwd: &Path,
    session_id: &str,
    tmux_name: &str,
    primary: bool,
) -> Result<Option<&'a RegistrySession>, ()> {
    let same_dir =
        |entry: &&RegistrySession| super::lifecycle::canonical(Path::new(&entry.cwd)) == cwd;
    let exact = entries
        .iter()
        .filter(|entry| entry.session_id == session_id)
        .filter(same_dir)
        .collect::<Vec<_>>();
    match exact.as_slice() {
        [one] => return Ok(Some(one)),
        [] => {}
        _ => return Err(()),
    }
    let named = entries
        .iter()
        .filter(same_dir)
        .filter(|entry| {
            entry.name.as_deref() == Some(tmux_name)
                || (primary && (entry.name.is_none() || entry.name.as_deref() == Some("primary")))
        })
        .collect::<Vec<_>>();
    match named.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(one)),
        _ => Err(()),
    }
}

fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: kill with signal zero only probes a positive pid and does not
        // access user memory. EPERM means the process exists but is protected.
        let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
        result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    /// A registry file left by a killed process whose pid a new process
    /// took is not the new process's: its recorded start differs.
    #[test]
    fn a_reused_pid_is_not_a_live_session() {
        let tmp = tempdir().unwrap();
        let entry = |proc_start: &str| {
            fs::write(
                tmp.path().join("me.json"),
                serde_json::json!({
                    "pid": std::process::id(), "sessionId": "s", "cwd": "/tmp",
                    "status": "idle", "procStart": proc_start
                })
                .to_string(),
            )
            .unwrap();
            read_registry(tmp.path()).len()
        };
        assert_eq!(entry("Mon Jan  1 00:00:00 2001"), 0);
        // This test process's own start, in `ps -o lstart` form.
        let lstart = std::process::Command::new("ps")
            .args(["-o", "lstart=", "-p", &std::process::id().to_string()])
            .env("LC_ALL", "C")
            .output()
            .unwrap();
        let lstart = String::from_utf8_lossy(&lstart.stdout).trim().to_owned();
        assert_eq!(entry(&lstart), 1, "{lstart}");
        assert_eq!(entry("not a date"), 1);
    }

    #[test]
    fn unknown_registry_status_and_future_fields_are_retained() {
        let tmp = tempdir().unwrap();
        fs::create_dir_all(tmp.path()).unwrap();
        let path = tmp.path().join("current.json");
        fs::write(
            &path,
            serde_json::json!({
                "pid": std::process::id(), "sessionId":"future-id", "cwd":"/tmp/demo",
                "status":"future-state", "futureField":{"x":2}
            })
            .to_string(),
        )
        .unwrap();
        let entries = read_registry(tmp.path());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].status, RegistryStatus::Unknown);
        assert_eq!(entries[0].extra["futureField"]["x"], 2);
    }
}
