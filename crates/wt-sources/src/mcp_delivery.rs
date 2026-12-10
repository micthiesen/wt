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
    /// `stream`, `poll` or `reconnecting`.
    pub mode: String,
    /// Why it polls, or what the stream waits for.
    pub reason: Option<String>,
    /// The last event, heartbeat, confirmation or successful poll.
    pub last_ok_ms: Option<i64>,
    pub last_event_ms: Option<i64>,
    pub last_error: Option<String>,
    pub last_error_ms: Option<i64>,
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

/// One line per configured server with `mcp.event` rules: the delivery in
/// use (stream, or poll and why), how long since the server was last heard
/// from, and the last error.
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
    servers
        .into_iter()
        .map(|(server, rules)| {
            let label = format!("mcp {server:<10}");
            let Some(report) = &report else {
                return format!(
                    "{label} not delivering: no running wt engine has reported (the wt service runs it)"
                );
            };
            let entries = rules
                .iter()
                .filter_map(|rule| Some((rule.id.as_str(), report.rules.get(&rule.id)?)))
                .collect::<Vec<_>>();
            let ago = |ms: Option<i64>| ms.map(|ms| wt_core::age(now_ms.saturating_sub(ms)));
            // The rule that holds or wants the stream speaks for the server.
            let lead = entries
                .iter()
                .find(|(_, entry)| entry.mode != "poll")
                .or_else(|| {
                    entries
                        .iter()
                        .find(|(_, entry)| entry.reason.as_deref() != Some("delivery = \"poll\""))
                })
                .or_else(|| entries.first());
            let Some((rule, entry)) = lead else {
                return format!("{label} not started yet");
            };
            let mut line = match entry.mode.as_str() {
                "stream" => format!("{label} stream for rule {rule}"),
                "reconnecting" => format!(
                    "{label} stream reconnecting for rule {rule} ({})",
                    entry.reason.as_deref().unwrap_or("after an error")
                ),
                _ => format!(
                    "{label} poll ({})",
                    entry.reason.as_deref().unwrap_or("delivery = \"poll\"")
                ),
            };
            if let Some(heard) = ago(entry.last_ok_ms) {
                line.push_str(&format!(", last heard from {heard} ago"));
            }
            if let Some(event) = ago(entry.last_event_ms) {
                line.push_str(&format!(", last event {event} ago"));
            }
            let others = entries.len() - 1;
            if others > 0 {
                line.push_str(&format!("; {others} other rule(s) poll"));
            }
            if let Some((error, at)) = entries
                .iter()
                .filter_map(|(_, entry)| Some((entry.last_error.as_deref()?, entry.last_error_ms)))
                .max_by_key(|(_, at)| *at)
            {
                let when = ago(at).map_or_else(String::new, |ago| format!(" {ago} ago"));
                line.push_str(&format!("; last error{when}: {error}"));
            }
            line
        })
        .collect()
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
            let summary = wt_automations::mcp_filter_summary(&rule.filter)?;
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
    fn doctor_names_the_delivery_in_use_per_server() {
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
                "mcp boo        poll (delivery = \"poll\"); last error 1m ago: events/poll to https://boo failed".to_owned(),
                "mcp orbit      stream for rule qa-chat, last heard from 12s ago, last event 1m ago; 1 other rule(s) poll".to_owned(),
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
