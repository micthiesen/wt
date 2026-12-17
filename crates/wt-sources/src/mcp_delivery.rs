//! What each `mcp.event` rule's delivery is doing, for `wt doctor`: a
//! display-only report the engine rewrites as it goes. Nothing reads it to
//! decide anything; the cursor and pending events live in the state database.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// A report whose only change is a newer timestamp is written at most this
/// often.
const REWRITE: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuleDelivery {
    pub server: String,
    pub event: String,
    /// The server's `delivery` setting.
    pub configured: String,
    /// `stream`, `poll`, `reconnecting`, or `idle` for a rule that follows
    /// links while no session follows one.
    pub mode: String,
    /// Why it polls, or what the stream waits for.
    pub reason: Option<String>,
    /// The last event, heartbeat, confirmation or successful poll.
    pub last_ok_ms: Option<i64>,
    pub last_event_ms: Option<i64>,
    pub last_error: Option<String>,
    pub last_error_ms: Option<i64>,
    /// When the stream started failing, while it reconnects.
    pub down_since_ms: Option<i64>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct DeliveryReport {
    pub pid: u32,
    pub updated_at_ms: i64,
    pub rules: BTreeMap<String, RuleDelivery>,
}

/// Per repository, beside the automation queue report.
pub fn report_path(config: &wt_config::Config) -> PathBuf {
    let queue = crate::automation_source::queue_report_path(config);
    let name = queue
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("automations-queue.json")
        .replacen("automations-queue", "mcp-delivery", 1);
    queue.with_file_name(name)
}

pub(crate) struct DeliveryBoard {
    path: PathBuf,
    state: Mutex<BoardState>,
}

#[derive(Default)]
struct BoardState {
    rules: BTreeMap<String, RuleDelivery>,
    written: Option<(BTreeMap<String, RuleDelivery>, Instant)>,
}

impl DeliveryBoard {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self {
            path,
            state: Mutex::default(),
        }
    }

    pub(crate) fn update(&self, rule: &str, change: impl FnOnce(&mut RuleDelivery)) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        change(state.rules.entry(rule.to_owned()).or_default());
        let shape = state
            .rules
            .iter()
            .map(|(rule, entry)| {
                let mut entry = entry.clone();
                entry.last_ok_ms = None;
                entry.last_event_ms = None;
                (rule.clone(), entry)
            })
            .collect::<BTreeMap<_, _>>();
        if state
            .written
            .as_ref()
            .is_some_and(|(written, at)| *written == shape && at.elapsed() < REWRITE)
        {
            return;
        }
        let report = DeliveryReport {
            pid: std::process::id(),
            updated_at_ms: wt_app_core::feeds::epoch_ms() as i64,
            rules: state.rules.clone(),
        };
        if let Err(error) = write(&self.path, &report) {
            tracing::debug!(error = %error, path = %self.path.display(), "cannot write the MCP delivery report");
        }
        state.written = Some((shape, Instant::now()));
    }

    #[cfg(test)]
    pub(crate) fn get(&self, rule: &str) -> Option<RuleDelivery> {
        self.state.lock().ok()?.rules.get(rule).cloned()
    }
}

fn write(path: &std::path::Path, report: &DeliveryReport) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&temp, serde_json::to_vec_pretty(report)?)?;
    std::fs::rename(&temp, path)
}

/// One line per `mcp.event` rule, grouped by server: the delivery in use
/// (stream, reconnecting and for how long, or poll and why), how long since
/// the server was last heard from for it, and its last error.
pub fn doctor_lines(
    rules: &[wt_config::AutomationDef],
    raw: Option<&str>,
    now_ms: i64,
    alive: impl Fn(u32) -> bool,
) -> Vec<String> {
    let mut servers = BTreeMap::<&str, Vec<&wt_config::AutomationDef>>::new();
    for rule in rules
        .iter()
        .filter(|rule| rule.on == wt_config::AutomationTrigger::McpEvent)
    {
        if let Some(server) = rule.server.as_deref() {
            servers.entry(server).or_default().push(rule);
        }
    }
    let report = raw
        .and_then(|raw| serde_json::from_str::<DeliveryReport>(raw).ok())
        .filter(|report| alive(report.pid));
    let ago = |ms: Option<i64>| ms.map(|ms| wt_core::age(now_ms.saturating_sub(ms)));
    let mut lines = Vec::new();
    for (server, rules) in servers {
        let label = format!("mcp {server:<10}");
        let Some(report) = &report else {
            lines.push(format!(
                "{label} not delivering: no running wt engine has reported (the wt service runs it)"
            ));
            continue;
        };
        for rule in rules {
            let Some(entry) = report.rules.get(&rule.id) else {
                lines.push(format!("{label} rule {} not started yet", rule.id));
                continue;
            };
            let reason = entry.reason.as_deref();
            let mut line = format!("{label} rule {} ", rule.id);
            match entry.mode.as_str() {
                "stream" => line.push_str("stream"),
                "idle" => line.push_str(&format!(
                    "idle ({})",
                    reason.unwrap_or("no session follows a link")
                )),
                "reconnecting" => {
                    line.push_str("stream down");
                    if let Some(down) = ago(entry.down_since_ms) {
                        line.push_str(&format!(" for {down}"));
                    }
                    line.push_str(&format!(
                        ", reconnecting ({})",
                        reason.unwrap_or("after an error")
                    ));
                }
                _ => line.push_str(&format!(
                    "poll ({})",
                    reason.unwrap_or("delivery = \"poll\"")
                )),
            }
            if let Some(heard) = ago(entry.last_ok_ms) {
                line.push_str(&format!(", last heard from {heard} ago"));
            }
            if let Some(event) = ago(entry.last_event_ms) {
                line.push_str(&format!(", last event {event} ago"));
            }
            if let Some(error) = &entry.last_error {
                let when =
                    ago(entry.last_error_ms).map_or_else(String::new, |ago| format!(" {ago} ago"));
                line.push_str(&format!("; last error{when}: {error}"));
            }
            lines.push(line);
        }
    }
    lines
}

/// One line per `mcp.event` rule with a `where` or `exclude` filter: the
/// filter, and how many events it dropped today and over the days wt state
/// keeps, so a rule that never fires shows why.
pub fn filter_lines(
    rules: &[wt_config::AutomationDef],
    state: &serde_json::Value,
    now_ms: i64,
) -> Vec<String> {
    let now = time::OffsetDateTime::from_unix_timestamp(now_ms.div_euclid(1000))
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    let today = now.date().to_string();
    let since = (now - time::Duration::days(6)).date().to_string();
    rules
        .iter()
        .filter(|rule| rule.on == wt_config::AutomationTrigger::McpEvent)
        .filter_map(|rule| {
            let follows = rule
                .follow
                .as_ref()
                .map(|_| "only what a session follows".to_owned());
            let summary = match (wt_automations::mcp_filter_summary(&rule.filter), follows) {
                (Some(filter), Some(follows)) => format!("{filter}; {follows}"),
                (filter, follows) => filter.or(follows)?,
            };
            let days = state["mcpEvents"][&rule.id]["filtered"].as_object();
            let total = |day: &serde_json::Value| {
                day.as_object()
                    .into_iter()
                    .flatten()
                    .filter_map(|(_, count)| count.as_u64())
                    .sum::<u64>()
            };
            let week = days
                .into_iter()
                .flatten()
                .filter(|(day, _)| **day >= since)
                .map(|(_, day)| total(day))
                .sum::<u64>();
            let counted = if week == 0 {
                "nothing filtered in 7 days".to_owned()
            } else {
                let today = days.and_then(|days| days.get(&today)).map_or(0, total);
                format!("filtered {today} today (UTC), {week} in 7 days")
            };
            Some(format!("mcp rule {} {summary}; {counted}", rule.id))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Vec<wt_config::AutomationDef> {
        [
            ("qa-chat", "orbit"),
            ("feedback", "orbit"),
            ("dms", "orbit"),
            ("mentions", "orbit"),
            ("guides", "boo"),
        ]
        .into_iter()
        .map(|(id, server)| wt_config::AutomationDef {
            id: id.into(),
            on: wt_config::AutomationTrigger::McpEvent,
            server: Some(server.into()),
            ..wt_config::AutomationDef::default()
        })
        .collect()
    }

    #[test]
    fn doctor_names_each_rules_delivery() {
        let report = DeliveryReport {
            pid: 7,
            updated_at_ms: 100_000,
            rules: BTreeMap::from([
                (
                    "qa-chat".into(),
                    RuleDelivery {
                        mode: "stream".into(),
                        last_ok_ms: Some(88_000),
                        last_event_ms: Some(40_000),
                        ..RuleDelivery::default()
                    },
                ),
                (
                    "feedback".into(),
                    RuleDelivery {
                        mode: "poll".into(),
                        reason: Some(
                            "orbit does not offer feedback.submitted over events/stream".into(),
                        ),
                        ..RuleDelivery::default()
                    },
                ),
                (
                    "dms".into(),
                    RuleDelivery {
                        mode: "reconnecting".into(),
                        reason: Some("retrying the stream in 30s".into()),
                        last_error: Some("the event stream from orbit went silent for 90s".into()),
                        last_error_ms: Some(70_000),
                        down_since_ms: Some(40_000),
                        ..RuleDelivery::default()
                    },
                ),
                (
                    "guides".into(),
                    RuleDelivery {
                        mode: "poll".into(),
                        reason: Some("delivery = \"poll\"".into()),
                        last_error: Some("events/poll to https://boo failed".into()),
                        last_error_ms: Some(40_000),
                        ..RuleDelivery::default()
                    },
                ),
            ]),
        };
        let raw = serde_json::to_string(&report).unwrap();
        let lines = doctor_lines(&config(), Some(&raw), 100_000, |pid| pid == 7);
        assert_eq!(
            lines,
            vec![
                "mcp boo        rule guides poll (delivery = \"poll\"); last error 1m ago: events/poll to https://boo failed",
                "mcp orbit      rule qa-chat stream, last heard from 12s ago, last event 1m ago",
                "mcp orbit      rule feedback poll (orbit does not offer feedback.submitted over events/stream)",
                "mcp orbit      rule dms stream down for 1m, reconnecting (retrying the stream in 30s); last error 30s ago: the event stream from orbit went silent for 90s",
                "mcp orbit      rule mentions not started yet",
            ]
        );
        assert!(
            doctor_lines(&config(), Some(&raw), 100_000, |_| false)[0].contains("not delivering"),
            "a report from a process that has exited says nothing is delivering"
        );
    }

    #[test]
    fn a_timestamp_alone_waits_for_the_rewrite_interval() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp-delivery.json");
        let board = DeliveryBoard::new(path.clone());
        board.update("r", |entry| entry.mode = "stream".into());
        let first = std::fs::read_to_string(&path).unwrap();
        board.update("r", |entry| entry.last_ok_ms = Some(5));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), first);
        board.update("r", |entry| entry.mode = "poll".into());
        let report: DeliveryReport =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(report.rules["r"].mode, "poll");
        assert_eq!(report.rules["r"].last_ok_ms, Some(5));
    }
}
