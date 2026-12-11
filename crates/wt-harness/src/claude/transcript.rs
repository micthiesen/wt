use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

use serde_json::Value;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LastEntryKind {
    ToolUse,
    ToolResult,
    Paused,
    EndTurn,
    Other,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionTail {
    pub name: Option<String>,
    pub has_jsonl: bool,
    pub last_entry_ms: Option<i64>,
    pub last_entry_kind: Option<LastEntryKind>,
    /// When the main conversation last handed the model something (a
    /// prompt or a tool's result) that it has not answered: the time of its
    /// last entry when that is the user's side.
    pub asked_ms: Option<i64>,
    /// The oldest and the newest dated entry this read reached.
    pub first_entry_ms: Option<i64>,
    pub newest_entry_ms: Option<i64>,
    /// When the main conversation last compacted, among the entries read.
    pub compacted_ms: Option<i64>,
    /// When the main conversation last wrote a reply.
    pub last_assistant_ms: Option<i64>,
    /// When Claude Code last finished preparing a compaction summary in the
    /// background (`<session>/precompact.json`).
    pub precomputed_ms: Option<i64>,
    pub queued: u32,
    pub pending_ask: Option<String>,
    pub last_assistant_text: Option<String>,
    pub session_summary: Option<String>,
    pub context_usage: Option<SessionContextUsage>,
    /// A compaction boundary follows the conversation's last reply: it was
    /// compacted since it last ran.
    pub compacted: bool,
    /// The last turn ended on an API error (`isApiErrorMessage`): its type
    /// (`rate_limit_error`, `invalid_request_error`) or error text. For
    /// display; the hook's `StopFailure` is the live signal.
    pub api_error: Option<String>,
    /// Whether the conversation ever scheduled a wake that is still live,
    /// from [`scan_scheduling`]; `None` when not scanned.
    pub scheduling: Option<SchedulingScan>,
}

/// What a scan of a whole conversation found about scheduled wakes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SchedulingScan {
    /// No scheduling tool use, or every cron it created was deleted.
    Absent,
    /// A cron, a wakeup or a `/loop` that nothing cancelled.
    Present,
    /// The transcript could not be read whole within the bound.
    Unreadable,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionContextUsage {
    /// Prompt tokens currently occupying the conversation window.
    pub tokens: u64,
    pub model: Option<String>,
    /// When the reply that reported it was written, epoch ms: the last
    /// request, which the prompt cache's lifetime counts from.
    pub at_ms: Option<i64>,
}

impl SessionContextUsage {
    pub fn percent(&self) -> u8 {
        let window = self
            .model
            .as_deref()
            .filter(|model| model.to_ascii_lowercase().contains("haiku"))
            .map_or(1_000_000u128, |_| 200_000u128);
        let scaled = (u128::from(self.tokens) * 100 + window / 2) / window;
        scaled.min(100) as u8
    }
}

/// How long after the main conversation hands the model something its
/// own compaction can start: Claude Code compacts on the way to that
/// request (30 ms measured), and the rest is the hook's own start.
const COMPACTION_FOLLOWS_WITHIN_MS: i64 = 1_500;
/// How far a compaction's hook and its transcript boundary sit apart
/// (the boundary is written about 10 ms after the hook runs).
const BOUNDARY_SLACK_MS: i64 = 5_000;

impl SessionTail {
    /// Whether a compaction Claude Code started at `since` can be the main
    /// conversation's. A subagent's compaction can reach the hooks looking
    /// like the main one's, so one is the main conversation's only when it
    /// starts right after that conversation handed the model something.
    /// A transcript not read refutes nothing.
    pub fn could_start_compacting(&self, since: i64) -> bool {
        match (self.last_entry_ms, self.asked_ms) {
            (None, _) => true,
            (Some(_), Some(asked)) => since.saturating_sub(asked) <= COMPACTION_FOLLOWS_WITHIN_MS,
            (Some(_), None) => false,
        }
    }

    /// When the main conversation finished the compaction the hooks dated
    /// `at`. A read that spans `at`, with entries on both sides of it and
    /// no boundary there, saw a subagent's: the answer is then the last
    /// boundary it does hold. The boundary is the first thing written
    /// after the hook runs, so a read with nothing newer refutes nothing.
    pub fn compaction_finished(&self, at: i64) -> Option<i64> {
        let near = |boundary: i64| (boundary - at).abs() <= BOUNDARY_SLACK_MS;
        let spans = self
            .first_entry_ms
            .is_some_and(|first| first < at - BOUNDARY_SLACK_MS)
            && self.newest_entry_ms.is_some_and(|newest| newest > at);
        if spans && !self.compacted_ms.is_some_and(near) {
            return self.compacted_ms;
        }
        Some(at)
    }

    pub fn empty(name: Option<String>) -> Self {
        Self {
            name,
            has_jsonl: false,
            last_entry_ms: None,
            last_entry_kind: None,
            asked_ms: None,
            first_entry_ms: None,
            newest_entry_ms: None,
            compacted_ms: None,
            last_assistant_ms: None,
            precomputed_ms: None,
            queued: 0,
            pending_ask: None,
            last_assistant_text: None,
            session_summary: None,
            context_usage: None,
            compacted: false,
            api_error: None,
            scheduling: None,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ClaudeStatus {
    pub sessions: Vec<SessionTail>,
}

/// Incremental, bounded-memory JSONL reader for live Claude transcripts.
/// Partial final records are retained until a later poll completes the line.
#[derive(Debug, Default)]
pub struct TranscriptFollower {
    path: Option<PathBuf>,
    offset: u64,
    pending: Vec<u8>,
    max_line_bytes: usize,
    dropping_oversized_line: bool,
}

impl TranscriptFollower {
    pub fn new(max_line_bytes: usize) -> Self {
        Self {
            path: None,
            offset: 0,
            pending: Vec::new(),
            max_line_bytes: max_line_bytes.max(1024),
            dropping_oversized_line: false,
        }
    }

    pub fn read_new(&mut self, path: &Path) -> std::io::Result<Vec<Value>> {
        let meta = match std::fs::metadata(path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                self.reset(Some(path.to_owned()));
                return Ok(Vec::new());
            }
            Err(err) => return Err(err),
        };
        if self.path.as_deref() != Some(path) || meta.len() < self.offset {
            self.reset(Some(path.to_owned()));
        }
        let mut file = File::open(path)?;
        file.seek(SeekFrom::Start(self.offset))?;
        let mut fresh = Vec::new();
        file.read_to_end(&mut fresh)?;
        self.offset = self.offset.saturating_add(fresh.len() as u64);
        let mut entries = Vec::new();
        for byte in fresh {
            if byte == b'\n' {
                if !self.dropping_oversized_line
                    && let Ok(value) = serde_json::from_slice::<Value>(&self.pending)
                {
                    entries.push(value);
                }
                self.pending.clear();
                self.dropping_oversized_line = false;
            } else if !self.dropping_oversized_line {
                if self.pending.len() < self.max_line_bytes {
                    self.pending.push(byte);
                } else {
                    self.pending.clear();
                    self.dropping_oversized_line = true;
                }
            }
        }
        Ok(entries)
    }

    fn reset(&mut self, path: Option<PathBuf>) {
        self.path = path;
        self.offset = 0;
        self.pending.clear();
        self.dropping_oversized_line = false;
    }
}

const TAIL_BYTES: u64 = 64 * 1024;
const AWAY_HINT: &str = " (disable recaps in ";

pub fn read_session_tail(path: &Path, name: Option<String>) -> SessionTail {
    let Ok(mut file) = File::open(path) else {
        return SessionTail::empty(name);
    };
    let Ok(meta) = file.metadata() else {
        return SessionTail::empty(name);
    };
    if !meta.is_file() {
        return SessionTail::empty(name);
    }
    let size = meta.len();
    let start = size.saturating_sub(TAIL_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return SessionTail::empty(name);
    }
    let mut bytes = Vec::with_capacity((size - start) as usize);
    if file.read_to_end(&mut bytes).is_err() {
        return SessionTail::empty(name);
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.lines();
    if start > 0 {
        let _ = lines.next();
    }
    let entries: Vec<Value> = lines
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let mut tail = SessionTail {
        has_jsonl: true,
        name,
        ..SessionTail::empty(None)
    };
    let mut enqueued = 0i64;
    let mut dequeued = 0i64;
    for entry in &entries {
        if entry.get("type").and_then(Value::as_str) == Some("queue-operation") {
            match entry.get("operation").and_then(Value::as_str) {
                Some("enqueue") => enqueued += 1,
                // A queued message taken back (`remove`) leaves the queue
                // as a dequeue does.
                Some("dequeue" | "remove") => dequeued += 1,
                _ => {}
            }
        }
    }
    tail.queued = (enqueued - dequeued).max(0) as u32;
    tail.last_entry_kind = classify(&entries, &mut tail.last_entry_ms);
    let dated = |entry: &Value| {
        entry
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_timestamp_ms)
    };
    let main = |entry: &&Value| entry.get("isSidechain").and_then(Value::as_bool) != Some(true);
    tail.asked_ms = entries
        .iter()
        .rev()
        .filter(main)
        .find(|entry| {
            matches!(
                entry.get("type").and_then(Value::as_str),
                Some("user" | "assistant")
            )
        })
        .filter(|entry| entry.get("type").and_then(Value::as_str) == Some("user"))
        .and_then(dated);
    tail.first_entry_ms = entries.iter().find_map(dated);
    tail.newest_entry_ms = entries.iter().rev().find_map(dated);
    tail.compacted_ms = entries
        .iter()
        .rev()
        .filter(main)
        .filter(|entry| entry.get("subtype").and_then(Value::as_str) == Some("compact_boundary"))
        .find_map(dated);
    tail.last_assistant_ms = entries
        .iter()
        .rev()
        .filter(|entry| {
            entry.get("type").and_then(Value::as_str) == Some("assistant")
                && entry.get("isSidechain").and_then(Value::as_bool) != Some(true)
        })
        .find_map(|entry| {
            entry
                .get("timestamp")
                .and_then(Value::as_str)
                .and_then(parse_timestamp_ms)
        });
    tail.precomputed_ms = std::fs::metadata(path.with_extension("").join("precompact.json"))
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|at| at.as_millis().min(i64::MAX as u128) as i64);
    tail.pending_ask = pending_ask(&entries);
    tail.last_assistant_text = last_assistant_text(&entries);
    tail.session_summary = current_summary(&entries);
    (tail.context_usage, tail.compacted) = context_usage(&entries);
    tail.api_error = api_error(&entries);
    tail
}

/// The API error the last turn ended on, if the last user or assistant
/// record is Claude Code's error message.
fn api_error(entries: &[Value]) -> Option<String> {
    let last = entries.iter().rev().find(|entry| {
        matches!(
            entry.get("type").and_then(Value::as_str),
            Some("user" | "assistant")
        ) && entry.get("isSidechain").and_then(Value::as_bool) != Some(true)
    })?;
    if last.get("isApiErrorMessage").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let text = last
        .get("apiErrorType")
        .or_else(|| last.get("error"))
        .and_then(|value| match value {
            Value::String(text) => Some(text.clone()),
            Value::Object(object) => object
                .get("type")
                .and_then(Value::as_str)
                .map(str::to_owned),
            _ => None,
        })
        .unwrap_or_else(|| "api_error".to_owned());
    Some(sanitize_line(&text).chars().take(64).collect())
}

/// The most of a conversation [`scan_scheduling`] reads. A longer one is
/// `Unreadable`: doubt keeps the session.
pub const SCHEDULING_SCAN_LIMIT: u64 = 64 * 1024 * 1024;

/// Whether the conversation at `path` has a scheduled wake that nothing
/// cancelled, for a session launched without wt's hooks: `Absent` only
/// when the whole file was read and holds no `CronCreate` without its
/// `CronDelete`, no `ScheduleWakeup`, no `/loop` and no scheduled fire.
/// It proves absence and nothing else. Results are kept per file length
/// and modification time.
pub fn scan_scheduling(path: &Path) -> SchedulingScan {
    let mut found = scan_one(path);
    // Crons a subagent creates belong to the session it runs in (its
    // `SubagentStop` lists them as the parent's), so its transcript counts.
    let subagents = path.with_extension("").join("subagents");
    if let Ok(entries) = std::fs::read_dir(&subagents) {
        for entry in entries.flatten().take(256) {
            let path = entry.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "jsonl")
            {
                found = match (found, scan_one(&path)) {
                    (SchedulingScan::Present, _) | (_, SchedulingScan::Present) => {
                        SchedulingScan::Present
                    }
                    (SchedulingScan::Unreadable, _) | (_, SchedulingScan::Unreadable) => {
                        SchedulingScan::Unreadable
                    }
                    _ => SchedulingScan::Absent,
                };
            }
        }
    }
    found
}

fn scan_one(path: &Path) -> SchedulingScan {
    use std::sync::Mutex;
    type Key = (PathBuf, u64, Option<std::time::SystemTime>);
    static CACHE: Mutex<Vec<(Key, SchedulingScan)>> = Mutex::new(Vec::new());
    // A missing file proves nothing: it may be the wrong path for this
    // conversation. Only a session that never had a prompt loses by this.
    let Ok(meta) = std::fs::metadata(path) else {
        return SchedulingScan::Unreadable;
    };
    if !meta.is_file() || meta.len() > SCHEDULING_SCAN_LIMIT {
        return SchedulingScan::Unreadable;
    }
    let key = (path.to_owned(), meta.len(), meta.modified().ok());
    let cache = CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((_, found)) = cache.iter().find(|(seen, _)| *seen == key) {
        return *found;
    }
    drop(cache);
    let found = match std::fs::read(path) {
        Ok(bytes) if bytes.len() as u64 <= SCHEDULING_SCAN_LIMIT => scheduling_in(&bytes),
        _ => SchedulingScan::Unreadable,
    };
    let mut cache = CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.retain(|(seen, _)| seen.0 != key.0);
    cache.push((key, found));
    if cache.len() > 256 {
        cache.remove(0);
    }
    found
}

/// [`scan_scheduling`] over a transcript's bytes.
pub fn scheduling_in(bytes: &[u8]) -> SchedulingScan {
    let text = String::from_utf8_lossy(bytes);
    // CronCreate calls by tool_use id, and CronDelete calls with the cron
    // they name: a delete counts once its result says it worked.
    let mut creating: std::collections::HashSet<String> = Default::default();
    let mut deleting: std::collections::HashMap<String, String> = Default::default();
    let mut live_crons: Vec<String> = Vec::new();
    let mut deleted: Vec<String> = Vec::new();
    let mut unmatched_creates = 0usize;
    for line in text.lines() {
        if ![
            "CronCreate",
            "CronDelete",
            "ScheduleWakeup",
            "/loop",
            "scheduled_task_fire",
            "tool_result",
        ]
        .iter()
        .any(|word| line.contains(word))
        {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            // A record that names a scheduling word but cannot be read is
            // doubt.
            if !line.contains("tool_result") {
                return SchedulingScan::Unreadable;
            }
            continue;
        };
        if entry.get("type").and_then(Value::as_str) == Some("system")
            && entry.get("subtype").and_then(Value::as_str) == Some("scheduled_task_fire")
            && live_crons.is_empty()
            && unmatched_creates == 0
        {
            return SchedulingScan::Present;
        }
        let blocks = entry
            .pointer("/message/content")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for block in &blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("tool_use") => match block.get("name").and_then(Value::as_str) {
                    Some("ScheduleWakeup") => return SchedulingScan::Present,
                    Some("CronCreate") => {
                        unmatched_creates += 1;
                        if let Some(id) = block.get("id").and_then(Value::as_str) {
                            creating.insert(id.to_owned());
                        }
                    }
                    Some("CronDelete") => {
                        if let (Some(use_id), Some(cron)) = (
                            block.get("id").and_then(Value::as_str),
                            block.pointer("/input/id").and_then(Value::as_str),
                        ) {
                            deleting.insert(use_id.to_owned(), cron.to_owned());
                        }
                    }
                    _ => {}
                },
                Some("tool_result") => {
                    let use_id = block.get("tool_use_id").and_then(Value::as_str);
                    let failed = block.get("is_error").and_then(Value::as_bool) == Some(true);
                    if let Some(cron) = use_id.and_then(|id| deleting.remove(id))
                        && !failed
                    {
                        live_crons.retain(|live| *live != cron);
                        deleted.push(cron);
                    }
                    let created = use_id.is_some_and(|id| creating.remove(id));
                    let cron = entry
                        .pointer("/toolUseResult/id")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    if created {
                        unmatched_creates = unmatched_creates.saturating_sub(1);
                        match cron {
                            Some(cron) if !deleted.contains(&cron) => live_crons.push(cron),
                            Some(_) => {}
                            // Created, but which cron is not known.
                            None => return SchedulingScan::Present,
                        }
                    }
                }
                Some("text")
                    if block
                        .get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|text| {
                            text.contains("<command-name>/loop</command-name>")
                        }) =>
                {
                    return SchedulingScan::Present;
                }
                _ => {}
            }
        }
        if let Some(text) = entry.pointer("/message/content").and_then(Value::as_str)
            && text.contains("<command-name>/loop</command-name>")
        {
            return SchedulingScan::Present;
        }
    }
    if live_crons.is_empty() && unmatched_creates == 0 {
        SchedulingScan::Absent
    } else {
        SchedulingScan::Present
    }
}

/// The context the last reply reported, and whether a compaction followed
/// it.
fn context_usage(entries: &[Value]) -> (Option<SessionContextUsage>, bool) {
    let mut latest = None;
    let mut compacted = false;
    for entry in entries {
        if entry.get("type").and_then(Value::as_str) == Some("system")
            && entry.get("subtype").and_then(Value::as_str) == Some("compact_boundary")
        {
            latest = None;
            compacted = true;
            continue;
        }
        if entry.get("type").and_then(Value::as_str) != Some("assistant")
            || entry.get("isSidechain").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let Some(message) = entry.get("message").and_then(Value::as_object) else {
            continue;
        };
        let Some(usage) = message.get("usage").and_then(Value::as_object) else {
            continue;
        };
        let Some(input_tokens) = usage.get("input_tokens").and_then(Value::as_u64) else {
            continue;
        };
        let cache_read = usage
            .get("cache_read_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        let cache_create = usage
            .get("cache_creation_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        latest = Some(SessionContextUsage {
            tokens: input_tokens
                .saturating_add(cache_read)
                .saturating_add(cache_create),
            model: message
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_owned),
            at_ms: entry
                .get("timestamp")
                .and_then(Value::as_str)
                .and_then(parse_timestamp_ms),
        });
        compacted = false;
    }
    (latest, compacted)
}

fn classify(entries: &[Value], timestamp: &mut Option<i64>) -> Option<LastEntryKind> {
    for e in entries.iter().rev() {
        let Some(ty) = e.get("type").and_then(Value::as_str) else {
            continue;
        };
        if ty != "assistant" && ty != "user" {
            continue;
        }
        *timestamp = e
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_timestamp_ms);
        if ty == "assistant" {
            return Some(
                match e.pointer("/message/stop_reason").and_then(Value::as_str) {
                    Some("tool_use") => LastEntryKind::ToolUse,
                    Some("pause_turn") => LastEntryKind::Paused,
                    Some("end_turn" | "max_tokens" | "stop_sequence" | "refusal") => {
                        LastEntryKind::EndTurn
                    }
                    Some(_) => LastEntryKind::EndTurn,
                    None => LastEntryKind::Other,
                },
            );
        }
        let tool_result = e
            .pointer("/message/content")
            .and_then(Value::as_array)
            .is_some_and(|blocks| {
                blocks
                    .iter()
                    .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
            });
        return Some(if tool_result {
            LastEntryKind::ToolResult
        } else {
            LastEntryKind::Other
        });
    }
    None
}

fn current_summary(entries: &[Value]) -> Option<String> {
    for e in entries.iter().rev() {
        let Some(ty) = e.get("type").and_then(Value::as_str) else {
            continue;
        };
        if ty == "user" || ty == "assistant" {
            return None;
        }
        let raw = if ty == "summary" {
            e.get("summary").and_then(Value::as_str)
        } else if ty == "system" && e.get("subtype").and_then(Value::as_str) == Some("away_summary")
        {
            e.get("content").and_then(Value::as_str)
        } else {
            continue;
        };
        let mut line = raw?
            .lines()
            .map(str::trim)
            .find(|s| !s.is_empty())?
            .to_owned();
        if let Some(i) = line.to_ascii_lowercase().rfind(AWAY_HINT) {
            line.truncate(i);
        }
        let clean = sanitize_line(&line);
        return (!clean.is_empty()).then_some(clean);
    }
    None
}

fn last_assistant_text(entries: &[Value]) -> Option<String> {
    for e in entries.iter().rev() {
        if e.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let content = e.pointer("/message/content")?.as_array()?;
        for block in content.iter().rev() {
            if block.get("type").and_then(Value::as_str) == Some("text") {
                let text = block.get("text")?.as_str()?;
                return text
                    .lines()
                    .map(str::trim)
                    .find(|s| !s.is_empty())
                    .map(sanitize_line)
                    .filter(|s| !s.is_empty());
            }
        }
    }
    None
}

fn pending_ask(entries: &[Value]) -> Option<String> {
    let assistant = entries
        .iter()
        .rev()
        .find(|e| e.get("type").and_then(Value::as_str) == Some("assistant"))?;
    if assistant
        .pointer("/message/stop_reason")
        .and_then(Value::as_str)
        != Some("tool_use")
    {
        return None;
    }
    let blocks = assistant.pointer("/message/content")?.as_array()?;
    let block = blocks
        .iter()
        .rev()
        .find(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))?;
    let name = block.get("name")?.as_str()?;
    let input = block.get("input")?;
    let text = match name {
        "ExitPlanMode" => input
            .get("plan")
            .and_then(Value::as_str)
            .and_then(|s| s.lines().map(str::trim).find(|s| !s.is_empty()))
            .map(|s| format!("approve plan: {}", s.trim_start_matches('#').trim()))
            .unwrap_or_else(|| "approve plan".to_owned()),
        "AskUserQuestion" => input
            .pointer("/questions/0/question")
            .or_else(|| input.get("question"))
            .and_then(Value::as_str)
            .map(|s| format!("question: {s}"))?,
        _ => {
            let mut pieces = Vec::new();
            if let Some(v) = input.as_object() {
                for key in ["command", "description", "pattern", "file_path", "query"] {
                    if let Some(s) = v.get(key).and_then(Value::as_str) {
                        pieces.push(format!("{key}: {}", compact(s)));
                    }
                }
            }
            if pieces.is_empty() {
                format!("allow {name}")
            } else {
                format!("allow {name}: {}", pieces.join(", "))
            }
        }
    };
    let clean = sanitize_line(&text);
    Some(clean.chars().take(180).collect())
}

fn compact(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(80)
        .collect()
}

pub fn sanitize_line(s: &str) -> String {
    strip_ansi(s)
        .chars()
        .filter(|c| !c.is_control() || *c == '\t')
        .collect::<String>()
        .replace('\t', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('[') => {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            Some(']') => {
                let mut esc = false;
                for c in chars.by_ref() {
                    if c == '\u{7}' || (esc && c == '\\') {
                        break;
                    }
                    esc = c == '\u{1b}';
                }
            }
            Some(_) => {}
            None => {}
        }
    }
    out
}

/// Parse an RFC3339 timestamp into epoch milliseconds without a time crate.
pub(crate) fn parse_timestamp_ms(s: &str) -> Option<i64> {
    let bytes = s.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let n = |a: usize, b: usize| s.get(a..b)?.parse::<i64>().ok();
    let (year, month, day, hour, minute, second) = (
        n(0, 4)?,
        n(5, 7)?,
        n(8, 10)?,
        n(11, 13)?,
        n(14, 16)?,
        n(17, 19)?,
    );
    let days = days_from_civil(year, month, day)?;
    let mut millis = ((days * 24 + hour) * 60 + minute) * 60_000 + second * 1000;
    let mut i = 19;
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        let start = i;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        let frac = s.get(start..i).unwrap_or("");
        let padded = format!("{frac:0<3}");
        millis += padded.get(..3)?.parse::<i64>().ok()?;
    }
    match bytes.get(i).copied()? {
        b'Z' | b'z' => {}
        sign @ (b'+' | b'-') => {
            let zone = s.get(i + 1..i + 6)?;
            let zh = zone.get(..2)?.parse::<i64>().ok()?;
            let zm = zone.get(3..5)?.parse::<i64>().ok()?;
            let off = (zh * 60 + zm) * 60_000;
            millis += if sign == b'+' { -off } else { off };
        }
        _ => return None,
    }
    Some(millis)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> Option<i64> {
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = m + if m > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146097 + doe - 719468)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    /// A queued message taken back is not still queued, and a turn that
    /// ended on Claude Code's API error record says so.
    #[test]
    fn a_removed_message_leaves_the_queue_and_an_api_error_is_read() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("s.jsonl");
        fs::write(
            &path,
            [
                r#"{"type":"queue-operation","operation":"enqueue"}"#,
                r#"{"type":"queue-operation","operation":"remove"}"#,
                r#"{"type":"user","message":{"content":[{"type":"text","text":"hi"}]}}"#,
                r#"{"type":"assistant","isApiErrorMessage":true,"apiErrorType":"rate_limit_error","message":{"stop_reason":"stop_sequence","content":[{"type":"text","text":"x"}]}}"#,
            ]
            .join("\n"),
        )
        .unwrap();
        let tail = read_session_tail(&path, None);
        assert_eq!(tail.queued, 0);
        assert_eq!(tail.api_error.as_deref(), Some("rate_limit_error"));
    }

    /// Only a conversation that never scheduled a wake, or deleted every
    /// cron it created, is proven to have none.
    #[test]
    fn scheduling_is_absent_only_when_nothing_scheduled_is_left() {
        let line = |value: serde_json::Value| value.to_string() + "\n";
        let create = line(
            serde_json::json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"CronCreate","input":{}}]}}),
        );
        let created = line(
            serde_json::json!({"type":"user","toolUseResult":{"id":"c1"},"message":{"content":[{"type":"tool_result","tool_use_id":"t1"}]}}),
        );
        let delete = line(
            serde_json::json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"t2","name":"CronDelete","input":{"id":"c1"}}]}}),
        ) + &line(
            serde_json::json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t2"}]}}),
        );
        let failed_delete = line(
            serde_json::json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"t4","name":"CronDelete","input":{"id":"c1"}}]}}),
        ) + &line(
            serde_json::json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t4","is_error":true}]}}),
        );
        let wakeup = line(
            serde_json::json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"t3","name":"ScheduleWakeup","input":{}}]}}),
        );
        let looped = line(
            serde_json::json!({"type":"user","message":{"content":"<command-name>/loop</command-name>"}}),
        );
        assert_eq!(
            scheduling_in(b"{\"type\":\"user\"}\n"),
            SchedulingScan::Absent
        );
        assert_eq!(scheduling_in(create.as_bytes()), SchedulingScan::Present);
        assert_eq!(
            scheduling_in(format!("{create}{created}").as_bytes()),
            SchedulingScan::Present
        );
        assert_eq!(
            scheduling_in(format!("{create}{created}{delete}").as_bytes()),
            SchedulingScan::Absent
        );
        // A delete that failed or was denied leaves the cron.
        assert_eq!(
            scheduling_in(format!("{create}{created}{failed_delete}").as_bytes()),
            SchedulingScan::Present
        );
        assert_eq!(scheduling_in(wakeup.as_bytes()), SchedulingScan::Present);
        assert_eq!(scheduling_in(looped.as_bytes()), SchedulingScan::Present);
        assert_eq!(
            scheduling_in(b"{\"type\":\"assistant\",\"name\":\"CronCreate\""),
            SchedulingScan::Unreadable
        );
        let tmp = tempdir().unwrap();
        // A missing file is no proof: it may be the wrong path.
        assert_eq!(
            scan_scheduling(&tmp.path().join("none.jsonl")),
            SchedulingScan::Unreadable
        );
        // A subagent's cron counts for its session.
        let main = tmp.path().join("s.jsonl");
        fs::write(&main, "{\"type\":\"user\"}\n").unwrap();
        assert_eq!(scan_scheduling(&main), SchedulingScan::Absent);
        let subagents = tmp.path().join("s").join("subagents");
        fs::create_dir_all(&subagents).unwrap();
        fs::write(subagents.join("agent-a.jsonl"), &wakeup).unwrap();
        assert_eq!(scan_scheduling(&main), SchedulingScan::Present);
    }

    #[test]
    fn reads_bounded_tail_classification_queue_and_current_recap() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("s.jsonl");
        fs::write(&path, concat!(
            "{\"type\":\"assistant\",\"timestamp\":\"2026-08-09T00:40:00.172Z\",\"message\":{\"stop_reason\":\"tool_use\"}}\n",
            "{\"type\":\"queue-operation\",\"operation\":\"enqueue\"}\n",
            "{\"type\":\"queue-operation\",\"operation\":\"dequeue\"}\n",
            "{\"type\":\"system\",\"subtype\":\"away_summary\",\"content\":\"Done. (disable recaps in /config)\"}\n"
        )).unwrap();
        let tail = read_session_tail(&path, None);
        assert!(tail.has_jsonl);
        assert_eq!(tail.last_entry_kind, Some(LastEntryKind::ToolUse));
        assert_eq!(tail.queued, 0);
        assert_eq!(tail.session_summary.as_deref(), Some("Done."));
        assert_eq!(tail.last_entry_ms, Some(1786236000172));
    }

    #[test]
    fn context_usage_includes_cache_buckets_ignores_sidechains_and_resets_on_compact() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("context.jsonl");
        fs::write(
            &path,
            concat!(
                "{\"type\":\"assistant\",\"message\":{\"model\":\"claude-sonnet\",\"usage\":{\"input_tokens\":400000,\"cache_read_input_tokens\":100000,\"cache_creation_input_tokens\":200000}}}\n",
                "{\"type\":\"assistant\",\"isSidechain\":true,\"message\":{\"model\":\"claude-haiku\",\"usage\":{\"input_tokens\":1}}}\n",
                "{\"type\":\"assistant\",\"timestamp\":\"2026-08-08T00:00:00.000Z\",\"message\":{\"model\":\"claude-haiku\",\"usage\":{\"input_tokens\":100000,\"cache_read_input_tokens\":20000}}}\n"
            ),
        )
        .unwrap();
        let tail = read_session_tail(&path, None);
        let usage = tail.context_usage.unwrap();
        assert_eq!(usage.tokens, 120_000);
        assert_eq!(usage.model.as_deref(), Some("claude-haiku"));
        assert_eq!(usage.percent(), 60);
        assert_eq!(usage.at_ms, parse_timestamp_ms("2026-08-08T00:00:00.000Z"));
        assert!(!tail.compacted);

        fs::write(
            &path,
            concat!(
                "{\"type\":\"assistant\",\"message\":{\"model\":\"claude-sonnet\",\"usage\":{\"input_tokens\":400000,\"cache_read_input_tokens\":100000,\"cache_creation_input_tokens\":200000}}}\n",
                "{\"type\":\"system\",\"subtype\":\"compact_boundary\"}\n"
            ),
        )
        .unwrap();
        let compacted = read_session_tail(&path, None);
        assert!(compacted.context_usage.is_none());
        assert!(compacted.compacted, "compacted since its last reply");
    }

    /// A subagent's compaction can reach the hooks as the main
    /// conversation's; the main transcript says whose it was.
    #[test]
    fn the_transcript_says_whether_a_compaction_was_the_main_conversations() {
        let at = parse_timestamp_ms("2026-12-11T23:29:48.182Z").unwrap();
        let read = |lines: &str| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("s.jsonl");
            std::fs::write(&path, lines).unwrap();
            read_session_tail(&path, None)
        };
        let asked = "{\"type\":\"user\",\"timestamp\":\"2026-12-11T23:28:57.850Z\",\"message\":{\"content\":[{\"type\":\"tool_result\"}]}}\n";
        let waiting = read(asked);
        assert_eq!(
            waiting.compaction_finished(at),
            Some(at),
            "nothing written since: the boundary may not be yet"
        );
        let later = "{\"type\":\"assistant\",\"timestamp\":\"2026-12-11T23:29:50.000Z\"}\n";
        assert_eq!(
            read(&format!("{asked}{later}")).compaction_finished(at),
            None,
            "it went on with no boundary there"
        );
        assert!(waiting.could_start_compacting(waiting.asked_ms.unwrap() + 30));
        assert!(!waiting.could_start_compacting(waiting.asked_ms.unwrap() + 3_700));
        let boundary = "{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"timestamp\":\"2026-12-11T23:29:48.193Z\"}\n";
        assert_eq!(
            read(&format!("{asked}{boundary}{later}")).compaction_finished(at),
            Some(at)
        );
        let earlier = "{\"type\":\"system\",\"subtype\":\"compact_boundary\",\"timestamp\":\"2026-12-11T23:27:21.717Z\"}\n";
        assert_eq!(
            read(&format!("{earlier}{asked}{later}")).compaction_finished(at),
            parse_timestamp_ms("2026-12-11T23:27:21.717Z"),
            "the main conversation's own, earlier one"
        );
        assert_eq!(
            read(boundary).compaction_finished(at - 60_000),
            Some(at - 60_000),
            "a read that starts after the moment refutes nothing"
        );
        assert_eq!(SessionTail::empty(None).compaction_finished(at), Some(at));
        assert!(SessionTail::empty(None).could_start_compacting(at));
    }

    #[test]
    fn timestamp_accounts_for_time_zone() {
        assert_eq!(parse_timestamp_ms("1970-01-01T01:00:00+01:00"), Some(0));
    }

    #[test]
    fn follower_keeps_partial_records_and_restarts_after_truncation() {
        use std::io::Write;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("live.jsonl");
        let mut f = File::create(&path).unwrap();
        f.write_all(b"{\"n\":1}\n{\"n\":").unwrap();
        let mut follower = TranscriptFollower::new(1024);
        assert_eq!(
            follower.read_new(&path).unwrap(),
            vec![serde_json::json!({"n":1})]
        );
        f.write_all(b"2}\n").unwrap();
        assert_eq!(
            follower.read_new(&path).unwrap(),
            vec![serde_json::json!({"n":2})]
        );
        std::fs::write(&path, b"{\"fresh\":true}\n").unwrap();
        assert_eq!(
            follower.read_new(&path).unwrap(),
            vec![serde_json::json!({"fresh":true})]
        );
    }
}
