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

impl RegistrySession {
    /// The Claude Code build the process runs, as it recorded itself.
    pub fn version(&self) -> Option<&str> {
        self.extra.get("version").and_then(Value::as_str)
    }
}

pub fn read_registry(sessions_dir: &Path) -> Vec<RegistrySession> {
    read_entries(sessions_dir, true)
}

/// The entries a process that is gone left behind (`kill -9`, a crash):
/// Claude Code removes its own on a clean exit, and another Claude may
/// prune them later.
pub fn read_dead_registry(sessions_dir: &Path) -> Vec<RegistrySession> {
    read_entries(sessions_dir, false)
}

fn read_entries(sessions_dir: &Path, alive: bool) -> Vec<RegistrySession> {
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
        if session.pid == 0 || pid_alive(session.pid) != alive {
            continue;
        }
        sessions.push(session);
    }
    sessions
}

/// Whether the registry entry's recorded process start disagrees with the
/// live process at its pid: a file left by a killed process whose pid
/// another process took. Only a disagreement both sides prove counts; an
/// unreadable or unparseable start is no evidence. Callers that decide
/// from the entry (`C`, `S`) treat a mismatch as unknown and keep the
/// session; finding, starting and messaging a slot never drop an entry
/// for it.
pub fn proc_start_mismatch(entry: &RegistrySession) -> bool {
    let Some(recorded) = entry.extra.get("procStart").and_then(Value::as_str) else {
        return false;
    };
    match (process_start_epoch(entry.pid), parse_proc_start(recorded)) {
        (Some(started), Some(recorded)) => {
            let difference = started - recorded;
            // A second or two either way: the text has whole seconds, and
            // the two clocks are read at different moments.
            if difference.abs() <= 2 {
                return false;
            }
            // Off by a whole number of quarter hours, within the span of
            // time zones (UTC-12 to UTC+14): the same instant written in
            // another zone (a Claude Code build that wrote local time), not
            // another process.
            let off_quarter = difference.rem_euclid(QUARTER_HOUR);
            if difference.abs() <= ZONE_SPAN + 2
                && (off_quarter <= 2 || off_quarter >= QUARTER_HOUR - 2)
            {
                static TOLD: std::sync::Once = std::sync::Once::new();
                TOLD.call_once(|| {
                    tracing::warn!(
                        pid = entry.pid,
                        procStart = recorded,
                        offset_seconds = difference,
                        "Claude Code's procStart differs from the process start by whole quarter hours; read as a time-zone difference"
                    );
                });
                return false;
            }
            true
        }
        _ => false,
    }
}

const QUARTER_HOUR: i64 = 15 * 60;
const ZONE_SPAN: i64 = 14 * 3600;

/// Claude Code's `procStart`: `ps -o lstart` text in UTC,
/// `Thu Nov 26 16:05:05 2026`, as epoch seconds. The day may also come
/// before the month (`Thu 26 Nov 16:05:05 2026`), as some `ps` locales
/// print it. Anything else is `None`.
pub fn parse_proc_start(text: &str) -> Option<i64> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let parts = text.split_whitespace().collect::<Vec<_>>();
    let [_, first, second, clock, year] = parts.as_slice() else {
        return None;
    };
    let month_of = |word: &str| MONTHS.iter().position(|name| *name == word);
    let (month, day) = match (month_of(first), month_of(second)) {
        (Some(month), None) => (month, second.parse::<u32>().ok()?),
        (None, Some(month)) => (month, first.parse::<u32>().ok()?),
        _ => return None,
    };
    let mut clock = clock.split(':').map(str::parse::<i64>);
    let (Some(Ok(hour)), Some(Ok(minute)), Some(Ok(second)), None) =
        (clock.next(), clock.next(), clock.next(), clock.next())
    else {
        return None;
    };
    let year = year.parse::<i64>().ok()?;
    if !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    Some(
        days_from_civil(year, month as i64 + 1, i64::from(day)) * 86_400
            + hour * 3600
            + minute * 60
            + second,
    )
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's
/// algorithm), so the parse needs no time zone.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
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
/// may also adopt a process with no name. Failing both, the one whose
/// conversation is another account's copy of the slot's: Claude Code gives
/// the copy a new id and a new name. More than one candidate is ambiguous:
/// `Err`.
pub fn live_entry_for<'a>(
    entries: &'a [RegistrySession],
    config_dir: &Path,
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
        [] => {}
        [one] => return Ok(Some(one)),
        _ => return Err(()),
    }
    let copies = entries
        .iter()
        .filter(same_dir)
        .filter(|entry| {
            holds_account_copy(
                config_dir,
                Path::new(&entry.cwd),
                &entry.session_id,
                session_id,
            )
        })
        .collect::<Vec<_>>();
    match copies.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(one)),
        _ => Err(()),
    }
}

/// Whether the process in `cwd` holding conversation `held` holds an
/// account copy of the slot conversation `session_id`.
pub(super) fn holds_account_copy(
    config_dir: &Path,
    cwd: &Path,
    held: &str,
    session_id: &str,
) -> bool {
    super::identity::locate_transcript(config_dir, cwd, held)
        .path()
        .is_some_and(|transcript| super::identity::is_account_copy_of(transcript, session_id))
}

pub(super) fn pid_alive(pid: u32) -> bool {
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

    /// Claude Code writes `procStart` in UTC. A pair captured on a machine
    /// in MST: the registry said "Thu Nov 26 16:05:05 2026" for a process
    /// the OS says started at epoch 1795709105 (`ps -o lstart` with TZ=UTC
    /// gave the same text; local `ps` gave 09:05:05). Reading it as local
    /// time hid every live session.
    #[test]
    fn proc_start_is_read_as_utc_whatever_the_zone() {
        assert_eq!(
            parse_proc_start("Thu Nov 26 16:05:05 2026"),
            Some(1_795_709_105)
        );
        assert_eq!(
            parse_proc_start("Thu 26 Nov 16:05:05 2026"),
            Some(1_795_709_105)
        );
        assert_eq!(
            parse_proc_start("Sun Nov 29 02:53:13 2026"),
            Some(1_795_920_793)
        );
        assert_eq!(parse_proc_start("Thu Jan  1 00:00:00 1970"), Some(0));
        assert_eq!(
            parse_proc_start("Tue Feb 29 12:00:00 2028"),
            Some(1_835_438_400)
        );
        for bad in [
            "",
            "1795709105",
            "Thu Nov 26 16:05 2026",
            "Thu Foo 26 16:05:05 2026",
        ] {
            assert_eq!(parse_proc_start(bad), None, "{bad}");
        }
    }

    /// A stale entry whose pid another process took is flagged for the
    /// deciders, never dropped: finding and messaging a slot keep it.
    #[test]
    fn a_reused_pid_is_flagged_and_still_listed() {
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
            let entries = read_registry(tmp.path());
            assert_eq!(entries.len(), 1, "{proc_start}");
            proc_start_mismatch(&entries[0])
        };
        assert!(entry("Mon Jan  1 00:00:00 2001"));
        // The same start written in another zone: not another process.
        let started = process_start_epoch(std::process::id()).unwrap();
        let shifted = |seconds: i64| {
            let text = std::process::Command::new("date")
                .args([
                    "-u",
                    "-r",
                    &(started + seconds).to_string(),
                    "+%a %b %e %H:%M:%S %Y",
                ])
                .env("LC_ALL", "C")
                .output()
                .unwrap();
            String::from_utf8_lossy(&text.stdout).trim().to_owned()
        };
        if cfg!(target_os = "macos") {
            assert!(!entry(&shifted(-7 * 3600)), "seven hours off");
            assert!(!entry(&shifted(5 * 3600 + 1800 + 1)), "a half-hour zone");
            assert!(entry(&shifted(-7 * 3600 + 400)), "not a zone");
            assert!(entry(&shifted(3 * 24 * 3600)), "days apart, not a zone");
        }
        let started = process_start_epoch(std::process::id()).unwrap();
        // This process's own start, written the way Claude Code writes it.
        let text = std::process::Command::new("date")
            .args(["-u", "-r", &started.to_string(), "+%a %b %e %H:%M:%S %Y"])
            .env("LC_ALL", "C")
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            // GNU date takes `-d @<epoch>` instead of `-r`.
            .or_else(|| {
                std::process::Command::new("date")
                    .args(["-u", "-d", &format!("@{started}"), "+%a %b %e %H:%M:%S %Y"])
                    .env("LC_ALL", "C")
                    .output()
                    .ok()
                    .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            })
            .unwrap();
        assert!(!entry(&text), "{text}");
        assert!(!entry("not a date"));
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
