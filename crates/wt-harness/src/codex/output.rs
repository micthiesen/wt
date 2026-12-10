//! Bounded incremental reads of exact Codex rollouts, for the time of their
//! latest activity.

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::output::has_text;
use crate::{HarnessOutputTarget, HarnessOutputUpdate};

use super::{CodexHarness, CodexHarnessError, find_rollout_cancellable};

const SEED_BYTES: u64 = 48 * 1024;
const MAX_READ_PER_TICK: usize = 32 * 1024;
const MAX_BACKLOG_BYTES: u64 = 8 * 1024 * 1024;
const MAX_PENDING_LINE: usize = 256 * 1024;

#[derive(Clone, Debug, Default)]
struct Cursor {
    path: Option<PathBuf>,
    offset: u64,
    pending: Vec<u8>,
    drop_first_fragment: bool,
}

#[derive(Clone, Debug, Default)]
pub struct CodexOutputTracker {
    by_session: HashMap<(String, String), Cursor>,
}

impl CodexHarness {
    /// Read one bounded incremental output slice per target. The caller should
    /// run this on a blocking worker. Cancellation is checked between targets,
    /// directory entries, and before each file read.
    pub fn poll_output(
        &self,
        tracker: &mut CodexOutputTracker,
        targets: &[HarnessOutputTarget],
        cancellation: &CancellationToken,
    ) -> Result<Vec<HarnessOutputUpdate>, CodexHarnessError> {
        let active = targets
            .iter()
            .map(|target| (target.slug.as_str(), target.session_id.as_str()))
            .collect::<HashSet<_>>();
        tracker
            .by_session
            .retain(|(slug, session_id), _| active.contains(&(slug.as_str(), session_id.as_str())));

        let mut updates = Vec::new();
        for target in targets {
            if cancellation.is_cancelled() {
                return Err(cancelled());
            }
            let key = (target.slug.clone(), target.session_id.clone());
            let cursor = tracker.by_session.entry(key).or_default();
            if let Some(update) =
                read_target(&self.paths().sessions_dir(), cursor, target, cancellation)?
            {
                updates.push(update);
            }
        }
        Ok(updates)
    }

    /// Async adapter for callers that do not already own a blocking worker.
    /// It returns the updated tracker with the batch so errors never silently
    /// discard cursor state. The synchronous operation checks cancellation at
    /// bounded intervals and reads no more than 32 KiB per target per call.
    pub async fn poll_output_async(
        &self,
        mut tracker: CodexOutputTracker,
        targets: Vec<HarnessOutputTarget>,
        cancellation: &CancellationToken,
    ) -> (
        CodexOutputTracker,
        Result<Vec<HarnessOutputUpdate>, CodexHarnessError>,
    ) {
        let harness = self.clone();
        let cancel = cancellation.clone();
        let fallback = tracker.clone();
        let task = tokio::task::spawn_blocking(move || {
            let result = harness.poll_output(&mut tracker, &targets, &cancel);
            (tracker, result)
        });
        match task.await {
            Ok(result) => result,
            Err(error) => (
                fallback,
                Err(CodexHarnessError::Operation {
                    operation: "read output",
                    detail: error.to_string(),
                }),
            ),
        }
    }
}

fn read_target(
    sessions_dir: &std::path::Path,
    cursor: &mut Cursor,
    target: &HarnessOutputTarget,
    cancellation: &CancellationToken,
) -> Result<Option<HarnessOutputUpdate>, CodexHarnessError> {
    let mut reset = false;
    let mut path = cursor.path.clone();
    if path.is_none() {
        let rollout = find_rollout_cancellable(
            sessions_dir,
            &target.cwd,
            &target.slug,
            &target.session_id,
            Some(cancellation),
        )?;
        let Some(rollout) = rollout else {
            return Ok(None);
        };
        path = Some(rollout.path);
        cursor.offset = rollout.size.saturating_sub(SEED_BYTES);
        cursor.drop_first_fragment = cursor.offset > 0;
        reset = true;
    }
    let path = path.expect("cursor path assigned above");
    if cancellation.is_cancelled() {
        return Err(cancelled());
    }
    let metadata = fs::metadata(&path).map_err(|error| CodexHarnessError::Operation {
        operation: "read output",
        detail: format!("{}: {error}", path.display()),
    })?;
    if cursor
        .path
        .as_ref()
        .is_some_and(|previous| previous != &path)
    {
        cursor.offset = 0;
        cursor.pending.clear();
        cursor.drop_first_fragment = false;
        reset = true;
    }
    cursor.path = Some(path.clone());
    if metadata.len() < cursor.offset {
        cursor.offset = 0;
        cursor.pending.clear();
        cursor.drop_first_fragment = false;
        reset = true;
    }
    if metadata.len().saturating_sub(cursor.offset) > MAX_BACKLOG_BYTES {
        cursor.offset = metadata.len().saturating_sub(SEED_BYTES);
        cursor.pending.clear();
        cursor.drop_first_fragment = cursor.offset > 0;
        reset = true;
    }
    let read_len = metadata
        .len()
        .saturating_sub(cursor.offset)
        .min(MAX_READ_PER_TICK as u64) as usize;
    let mut latest_ms = None;
    if read_len > 0 {
        if cancellation.is_cancelled() {
            return Err(cancelled());
        }
        let mut file = File::open(&path).map_err(|error| CodexHarnessError::Operation {
            operation: "read output",
            detail: format!("{}: {error}", path.display()),
        })?;
        file.seek(SeekFrom::Start(cursor.offset)).map_err(|error| {
            CodexHarnessError::Operation {
                operation: "seek output",
                detail: format!("{}: {error}", path.display()),
            }
        })?;
        let mut bytes = vec![0; read_len];
        let count = file
            .read(&mut bytes)
            .map_err(|error| CodexHarnessError::Operation {
                operation: "read output",
                detail: format!("{}: {error}", path.display()),
            })?;
        bytes.truncate(count);
        cursor.offset = cursor.offset.saturating_add(count as u64);
        for byte in bytes {
            if byte == b'\n' {
                if !cursor.drop_first_fragment
                    && !cursor.pending.iter().all(u8::is_ascii_whitespace)
                    && let Ok(value) = serde_json::from_slice::<Value>(&cursor.pending)
                {
                    latest_ms = latest_ms.max(activity_time(&value));
                }
                cursor.pending.clear();
                cursor.drop_first_fragment = false;
            } else if cursor.pending.len() < MAX_PENDING_LINE {
                cursor.pending.push(byte);
            } else {
                cursor.pending.clear();
                cursor.drop_first_fragment = true;
            }
        }
    }
    if !reset && latest_ms.is_none() {
        return Ok(None);
    }
    Ok(Some(HarnessOutputUpdate {
        slug: target.slug.clone(),
        session_id: target.session_id.clone(),
        reset,
        latest_ms,
    }))
}

/// The entry's time when it is one the rollout shows as activity: a prompt,
/// a reply, a tool call, a web search, an interruption or a reasoning summary.
fn activity_time(event: &Value) -> Option<i64> {
    let payload = &event["payload"];
    let has = |value: &Value| value.as_str().is_some_and(has_text);
    let counts = match event["type"].as_str() {
        Some("event_msg") => match payload["type"].as_str() {
            Some("user_message" | "agent_message") => has(&payload["message"]),
            Some("web_search_end") => payload["query"].is_string(),
            Some("turn_aborted") => true,
            _ => false,
        },
        Some("response_item") => match payload["type"].as_str() {
            Some("function_call") => true,
            Some("reasoning") => payload["summary"]
                .as_array()
                .and_then(|items| items.first())
                .is_some_and(|item| has(&item["text"])),
            _ => false,
        },
        _ => false,
    };
    counts.then(|| {
        event["timestamp"]
            .as_str()
            .and_then(parse_timestamp_ms)
            .unwrap_or_else(now_ms)
    })
}

fn parse_timestamp_ms(value: &str) -> Option<i64> {
    let parsed =
        time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339).ok()?;
    Some(
        (parsed.unix_timestamp_nanos() / 1_000_000).clamp(i64::MIN as i128, i64::MAX as i128)
            as i64,
    )
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

fn cancelled() -> CodexHarnessError {
    CodexHarnessError::Operation {
        operation: "read output",
        detail: "cancelled".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn rollout(root: &std::path::Path, id: &str, cwd: &str) -> PathBuf {
        let path = root
            .join("sessions/2021/01/02")
            .join(format!("rollout-2021-01-02T00-00-00-{id}.jsonl"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let header = serde_json::json!({
            "type":"session_meta", "timestamp":"2021-01-02T00:00:00Z",
            "payload":{"id":id,"cwd":cwd,"originator":"codex-tui","thread_source":"user"}
        });
        fs::write(&path, format!("{header}\n")).unwrap();
        path
    }

    #[test]
    fn exact_resumed_uuid_finds_old_day_and_carries_partial_jsonl_lines() {
        let dir = tempdir().unwrap();
        let id = "thread-resumed-uuid";
        let cwd = dir.path().join("repo");
        let path = rollout(dir.path(), id, cwd.to_str().unwrap());
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        use std::io::Write;
        writeln!(file, "{{\"type\":\"event_msg\",\"timestamp\":\"2021-01-02T00:00:01Z\",\"payload\":{{\"type\":\"user_message\",\"message\":\"first prompt\"}}}}").unwrap();
        let target = HarnessOutputTarget {
            slug: "feature".into(),
            cwd: cwd.clone(),
            session_id: id.into(),
        };
        let mut cursor = Cursor::default();
        let cancel = CancellationToken::new();
        let initial = read_target(&dir.path().join("sessions"), &mut cursor, &target, &cancel)
            .unwrap()
            .unwrap();
        assert!(initial.reset);
        assert_eq!(initial.session_id, id);
        assert_eq!(initial.latest_ms, Some(1_609_545_601_000));

        let partial = br#"{"type":"event_msg","timestamp":"2021-01-02T00:00:02Z","payload":{"type":"agent_message","message":"second answer"}}"#;
        file.write_all(partial).unwrap();
        file.flush().unwrap();
        assert!(
            read_target(&dir.path().join("sessions"), &mut cursor, &target, &cancel)
                .unwrap()
                .is_none()
        );
        file.write_all(b"\n").unwrap();
        let next = read_target(&dir.path().join("sessions"), &mut cursor, &target, &cancel)
            .unwrap()
            .unwrap();
        assert!(!next.reset);
        assert_eq!(next.latest_ms, Some(1_609_545_602_000));
    }

    #[test]
    fn truncation_resets_visible_tail_and_cancellation_is_reported() {
        let dir = tempdir().unwrap();
        let path = rollout(dir.path(), "thread-one", "/repo");
        use std::io::Write;
        writeln!(
            fs::OpenOptions::new().append(true).open(&path).unwrap(),
            "{}",
            serde_json::json!({
                "type":"event_msg","timestamp":"2021-01-02T00:00:01Z",
                "payload":{"type":"agent_message","message":"seed"}
            })
        )
        .unwrap();
        let target = HarnessOutputTarget {
            slug: "feature".into(),
            cwd: "/repo".into(),
            session_id: "thread-one".into(),
        };
        let mut cursor = Cursor::default();
        let cancel = CancellationToken::new();
        read_target(&dir.path().join("sessions"), &mut cursor, &target, &cancel).unwrap();
        fs::write(&path, b"\n").unwrap();
        let update = read_target(&dir.path().join("sessions"), &mut cursor, &target, &cancel)
            .unwrap()
            .unwrap();
        assert!(update.reset);

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(
            read_target(
                &dir.path().join("sessions"),
                &mut cursor,
                &target,
                &cancelled
            )
            .is_err()
        );
    }
}
