//! wt's Claude Code hook recorder: `wt _claude-hook record --dir <dir>`,
//! installed for the sessions wt launches through a settings file passed
//! with `claude --settings`. Each hook event updates one small snapshot per
//! conversation, `<dir>/<session_id>.json`, written whole (temporary file
//! and rename) under a per-conversation lock. The snapshot is what the
//! registry cannot say: what the last turn left pending (background tasks,
//! scheduled wakes), the tool in the foreground, a compaction, the prompt a
//! permission request is for, an API error, and which conversation a
//! `/clear` or `/resume` replaced.
//!
//! The recorder runs on every hook, so it loads no configuration, opens no
//! network, prints nothing (a `UserPromptSubmit` hook's output reaches the
//! model) and never fails the hook: every error is swallowed.
//!
//! That output is also how notes reach an agent: a worktree with notes
//! waiting has a marker file beside the snapshots ([`note_marker_dir`]),
//! which is all the hook command reads to know a prompt has notes to carry.

use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::transcript::SessionTail;

/// The largest hook input parsed. A `PostToolUse` carries the tool's whole
/// response, so this is generous; a larger input is drained and records
/// nothing (the snapshot keeps its last state, and the next `Stop` resets
/// the turn).
pub const HOOK_INPUT_LIMIT: u64 = 16 * 1024 * 1024;

/// Where the settings file and the snapshots live under wt's cache.
pub fn hook_dir(cache_dir: &Path) -> PathBuf {
    cache_dir.join("claude-hooks")
}

/// The snapshots' directory, passed to the recorder on its command line.
pub fn hook_state_dir(cache_dir: &Path) -> PathBuf {
    hook_dir(cache_dir).join("state")
}

/// Where the worktrees with notes waiting for their agent are listed, one
/// file each. The hook command looks here on every prompt, before any
/// configuration is loaded, so a prompt costs one directory read while no
/// notes wait.
pub fn note_marker_dir(cache_dir: &Path) -> PathBuf {
    hook_dir(cache_dir).join("notes")
}

/// [`note_marker_dir`], from the snapshot directory the recorder is given.
pub fn note_markers_beside(state: &Path) -> Option<PathBuf> {
    Some(state.parent()?.join("notes"))
}

fn note_marker(dir: &Path, slug: &str) -> PathBuf {
    let name: String = slug
        .chars()
        .map(|ch| match ch {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' => ch,
            _ => '_',
        })
        .collect();
    dir.join(format!("{name}.note"))
}

/// List the worktree `slug`, checked out at `checkout`, as having notes
/// waiting.
pub fn mark_notes_waiting(dir: &Path, slug: &str, checkout: &Path) -> std::io::Result<()> {
    let body = format!("{slug}\n{}\n", checkout.display());
    let file = note_marker(dir, slug);
    if fs::read_to_string(&file).ok().as_deref() == Some(body.as_str()) {
        return Ok(());
    }
    fs::create_dir_all(dir)?;
    write_atomic(&file, body.as_bytes())
}

/// Stop listing `slug`: its notes were delivered or deleted. Returns the
/// listing it had, for [`relist_notes_waiting`].
pub fn clear_notes_waiting(dir: &Path, slug: &str) -> Option<String> {
    let file = note_marker(dir, slug);
    let listing = fs::read_to_string(&file).ok();
    let _ = fs::remove_file(file);
    listing
}

/// Put back the listing [`clear_notes_waiting`] took.
pub fn relist_notes_waiting(dir: &Path, slug: &str, listing: &str) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    write_atomic(&note_marker(dir, slug), listing.as_bytes())
}

/// How long a text wt delivered is remembered as wt's: a prompt queues
/// behind a running turn before its `UserPromptSubmit`.
const SENT_KEPT: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Where the texts wt delivers to sessions are listed, by digest, so the
/// hook command can tell a prompt a person typed from one wt sent.
pub fn sent_dir(cache_dir: &Path) -> PathBuf {
    hook_dir(cache_dir).join("sent")
}

/// [`sent_dir`], from the snapshot directory the recorder is given.
pub fn sent_beside(state: &Path) -> Option<PathBuf> {
    Some(state.parent()?.join("sent"))
}

/// List `text` as about to be delivered by wt. Best-effort: a text not
/// listed reads as a person's.
pub fn mark_sent(dir: &Path, text: &str) {
    if fs::create_dir_all(dir).is_err() {
        return;
    }
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age > SENT_KEPT);
        if old {
            let _ = fs::remove_file(entry.path());
        }
    }
    let _ = fs::write(dir.join(wt_core::follow::prompt_digest(text)), b"");
}

/// Whether wt listed `text` as its own delivery.
pub fn was_sent(dir: &Path, text: &str) -> bool {
    fs::metadata(dir.join(wt_core::follow::prompt_digest(text)))
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|at| at.elapsed().ok())
        .is_some_and(|age| age <= SENT_KEPT)
}

fn follow_links_file(hooks: &Path) -> PathBuf {
    hooks.join("follow-links")
}

/// List the link prefixes sessions may follow (`[automations.follow] link`),
/// one a line, so the hook command reads one small file per prompt and
/// loads configuration only for a prompt that carries such a link.
pub fn list_follow_links(cache_dir: &Path, links: &[String]) -> std::io::Result<()> {
    let file = follow_links_file(&hook_dir(cache_dir));
    if links.is_empty() {
        return match fs::remove_file(file) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        };
    }
    let body = links.join("\n") + "\n";
    if fs::read_to_string(&file).ok().as_deref() == Some(body.as_str()) {
        return Ok(());
    }
    fs::create_dir_all(hook_dir(cache_dir))?;
    write_atomic(&file, body.as_bytes())
}

/// The listed link prefixes, from the snapshot directory the recorder is
/// given.
pub fn follow_links_beside(state: &Path) -> Vec<String> {
    state
        .parent()
        .and_then(|hooks| fs::read_to_string(follow_links_file(hooks)).ok())
        .map(|body| {
            body.lines()
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// The slug of the worktree `cwd` is in, when that worktree is listed as
/// having notes waiting: the innermost one when checkouts nest.
pub fn notes_waiting_at(dir: &Path, cwd: &Path) -> Option<String> {
    let resolved = cwd.canonicalize().ok();
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "note"))
        .filter_map(|entry| {
            let body = fs::read_to_string(entry.path()).ok()?;
            let (slug, checkout) = body.trim_end().split_once('\n')?;
            let checkout = Path::new(checkout);
            let inside = cwd.starts_with(checkout)
                || resolved.as_ref().is_some_and(|cwd| {
                    checkout
                        .canonicalize()
                        .is_ok_and(|checkout| cwd.starts_with(checkout))
                });
            (inside && !slug.is_empty()).then(|| (checkout.as_os_str().len(), slug.to_owned()))
        })
        .max()
        .map(|(_, slug)| slug)
}

/// What the last stopped turn left: the `background_tasks` still running
/// and the `session_crons` scheduled, from `Stop`, `SubagentStop` or
/// `StopFailure`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HookPending {
    #[serde(default)]
    pub shells: u32,
    #[serde(default)]
    pub agents: u32,
    /// Monitors and background tasks of any other kind.
    #[serde(default)]
    pub monitors: u32,
    #[serde(default)]
    pub wakes: Vec<HookWake>,
    /// When it was taken, epoch ms.
    #[serde(default)]
    pub at: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HookWake {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default)]
    pub recurring: bool,
    /// The next fire, epoch ms, from the creating tool's result when it
    /// was seen. Display only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_at: Option<i64>,
}

/// One conversation's hook evidence.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HookSnapshot {
    pub session_id: String,
    /// The Claude Code process the hooks ran under.
    #[serde(default)]
    pub pid: u32,
    /// That process's `procStart` from its registry entry, when it could be
    /// read: with `pid` it tells this process from a later one that reused
    /// the pid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proc_start: Option<String>,
    /// Hook events recorded, in order.
    #[serde(default)]
    pub seq: u64,
    /// When the last event was recorded, epoch ms.
    #[serde(default)]
    pub at: i64,
    /// A turn started (`UserPromptSubmit`) and has not stopped.
    #[serde(default)]
    pub turn_open: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_since: Option<i64>,
    /// The tool running in the foreground of the turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default)]
    pub compacting: bool,
    /// When a compaction Claude Code started by itself began, epoch ms.
    /// It runs PreCompact for a summary prepared in the background too, so
    /// such a compaction is believed only while nothing contradicts it
    /// ([`HookSnapshot::compacting_now`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_compacting_since: Option<i64>,
    /// When the last compaction finished, epoch ms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compacted_at: Option<i64>,
    /// The tool a permission request is open for (`AskUserQuestion` and
    /// `ExitPlanMode` are a question and a plan).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub awaiting: Option<String>,
    /// What the last stopped turn left pending: crons and wakes persist
    /// across turns, so it holds through the next turn until that one
    /// stops. `None` until this conversation was seen to start fresh or a
    /// turn of it stopped with wt's hooks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<HookPending>,
    /// What the open turn did that changes what it leaves pending, for a
    /// turn that ends without a `Stop` (Esc) or with a `StopFailure` that
    /// carries no task lists.
    #[serde(default, skip_serializing_if = "TurnChanges::is_empty")]
    pub turn_changes: TurnChanges,
    /// `StopFailure.error` of the last turn, cleared by the next prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// The conversation this one replaced in the same process, on a
    /// `/clear` or `/resume`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_session_id: Option<String>,
    /// `SessionEnd.reason`, once the conversation ended in its process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<String>,
    /// Scheduling tools' results seen in this conversation, for the next
    /// fire times.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scheduled: Vec<HookWake>,
    /// Fields a newer recorder wrote that this build does not know, kept
    /// as they are when it rewrites the snapshot.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

impl HookSnapshot {
    /// Whether this snapshot is the hook evidence of the process `pid`
    /// with registry `proc_start`, in conversation `session_id`.
    pub fn belongs_to(&self, session_id: &str, pid: u32, proc_start: Option<&str>) -> bool {
        self.session_id == session_id
            && self.pid == pid
            && match (self.proc_start.as_deref(), proc_start) {
                (Some(seen), Some(now)) => seen == now,
                _ => true,
            }
    }
}

/// What one turn's hooks showed that changes pending work.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnChanges {
    /// Wakes the turn scheduled (`CronCreate`, `ScheduleWakeup` results).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wakes: Vec<HookWake>,
    /// Crons the turn deleted, by id.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deleted: Vec<String>,
    /// Background shells and agents the turn started.
    #[serde(default)]
    pub shells: u32,
    #[serde(default)]
    pub agents: u32,
    /// Subagents started and not stopped.
    #[serde(default)]
    pub open_subagents: u32,
}

impl TurnChanges {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

impl HookPending {
    /// What a turn that ended without telling leaves: this pending, with
    /// the wakes the turn scheduled added, the crons it deleted removed,
    /// and the background work it started.
    pub fn after(&self, changes: &TurnChanges) -> Self {
        let mut pending = self.clone();
        pending.wakes.retain(|wake| {
            wake.id
                .as_ref()
                .is_none_or(|id| !changes.deleted.contains(id))
        });
        pending.wakes.extend(changes.wakes.iter().cloned());
        pending.shells = pending.shells.saturating_add(changes.shells);
        pending.agents = pending
            .agents
            .saturating_add(changes.agents)
            .saturating_add(changes.open_subagents);
        pending
    }
}

/// The link a `SessionEnd` leaves for the `SessionStart` that follows it
/// in the same process.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EndedLink {
    session_id: String,
    reason: String,
}

fn str_field<'a>(event: &'a Value, key: &str) -> Option<&'a str> {
    event.get(key).and_then(Value::as_str)
}

/// The scheduling tools wt follows for the next fire times.
const SCHEDULING_TOOLS: [&str; 3] = ["CronCreate", "CronDelete", "ScheduleWakeup"];

fn epoch_ms(value: Option<&Value>) -> Option<i64> {
    value
        .and_then(Value::as_f64)
        .filter(|ms| ms.is_finite() && *ms > 0.0)
        .map(|ms| ms as i64)
}

fn pending_of(event: &Value, at: i64, scheduled: &[HookWake]) -> HookPending {
    let mut pending = HookPending {
        at,
        ..HookPending::default()
    };
    for task in event
        .get("background_tasks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if task
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|status| status != "running")
        {
            continue;
        }
        match task.get("type").and_then(Value::as_str) {
            Some("shell" | "bash") => pending.shells += 1,
            Some("subagent" | "agent") => pending.agents += 1,
            _ => pending.monitors += 1,
        }
    }
    for cron in event
        .get("session_crons")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let id = str_field(cron, "id").map(str::to_owned);
        let next_at = scheduled
            .iter()
            .rev()
            .find(|seen| seen.id.is_some() && seen.id == id)
            .and_then(|seen| seen.next_at);
        pending.wakes.push(HookWake {
            recurring: cron
                .get("recurring")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            id,
            next_at,
        });
    }
    pending
}

/// Apply one hook event to `snapshot`. `ended` is the conversation the
/// same process last ended, for a `SessionStart` after `/clear` or
/// `/resume`. `tasks_restorable` says the checkout's
/// `.claude/scheduled_tasks.json` may restore tasks at a fresh start
/// ([`scheduled_tasks_empty`]).
pub fn apply(
    snapshot: &mut HookSnapshot,
    event: &Value,
    now: i64,
    ended: Option<&str>,
    tasks_restorable: bool,
) {
    snapshot.seq = snapshot.seq.saturating_add(1);
    snapshot.at = now;
    let name = str_field(event, "hook_event_name").unwrap_or_default();
    let in_subagent = event.get("agent_id").is_some_and(|id| !id.is_null());
    // A subagent compacts its own context under the parent's session id.
    if in_subagent && matches!(name, "PreCompact" | "PostCompact") {
        return;
    }
    // Claude Code also runs PreCompact when it prepares a summary in the
    // background, long before the swap that ends with PostCompact, and may
    // never use it. The main conversation does nothing else while it really
    // compacts, so any of its own turn events means it is not compacting.
    if !in_subagent
        && matches!(
            name,
            "UserPromptSubmit"
                | "PreToolUse"
                | "PostToolUse"
                | "PostToolUseFailure"
                | "Stop"
                | "StopFailure"
        )
    {
        snapshot.compacting = false;
    }
    match name {
        "SessionStart" => {
            let source = str_field(event, "source").unwrap_or_default();
            snapshot.ended = None;
            snapshot.turn_open = false;
            snapshot.tool = None;
            snapshot.awaiting = None;
            if source == "compact" {
                snapshot.compacting = false;
                snapshot.compacted_at = Some(now);
            }
            // A fresh start has nothing pending unless the project's durable
            // scheduled tasks may be restored. A resumed conversation may
            // bring back its crons, and a cleared one is not known to drop
            // them: pending is known again at the first stop, which lists
            // them.
            if source == "startup" && !tasks_restorable {
                snapshot.pending = Some(HookPending {
                    at: now,
                    ..HookPending::default()
                });
            } else if matches!(source, "startup" | "clear" | "resume") {
                snapshot.pending = None;
                snapshot.previous_session_id = ended
                    .filter(|previous| *previous != snapshot.session_id)
                    .map(str::to_owned);
            }
        }
        "UserPromptSubmit" => {
            snapshot.turn_open = true;
            snapshot.turn_since = Some(now);
            snapshot.tool = None;
            snapshot.awaiting = None;
            snapshot.last_error = None;
            snapshot.turn_changes = TurnChanges::default();
        }
        "SubagentStart" => {
            snapshot.turn_changes.open_subagents =
                snapshot.turn_changes.open_subagents.saturating_add(1);
        }
        "PreToolUse" => {
            snapshot.tool = str_field(event, "tool_name").map(str::to_owned);
        }
        "PostToolUse" | "PostToolUseFailure" => {
            snapshot.tool = None;
            snapshot.awaiting = None;
            let tool = str_field(event, "tool_name").unwrap_or_default();
            let background = event
                .pointer("/tool_input/run_in_background")
                .and_then(Value::as_bool)
                == Some(true);
            let changes = &mut snapshot.turn_changes;
            match tool {
                "Bash" if background => changes.shells = changes.shells.saturating_add(1),
                "Agent" | "Task" if background => {
                    changes.agents = changes.agents.saturating_add(1);
                }
                // A delete that failed or was denied deleted nothing.
                "CronDelete" if str_field(event, "hook_event_name") == Some("PostToolUse") => {
                    if let Some(id) = event
                        .pointer("/tool_response/id")
                        .or_else(|| event.pointer("/tool_input/id"))
                        .and_then(Value::as_str)
                    {
                        changes.wakes.retain(|wake| wake.id.as_deref() != Some(id));
                        changes.deleted.push(id.to_owned());
                        snapshot
                            .scheduled
                            .retain(|wake| wake.id.as_deref() != Some(id));
                    }
                }
                "CronCreate" | "ScheduleWakeup"
                    if str_field(event, "hook_event_name") == Some("PostToolUse") =>
                {
                    let response = event.get("tool_response");
                    changes.wakes.push(HookWake {
                        id: response
                            .and_then(|response| response.get("id"))
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        recurring: response
                            .and_then(|response| response.get("recurring"))
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        next_at: response.and_then(|response| {
                            epoch_ms(response.get("nextFireAt"))
                                .or_else(|| epoch_ms(response.get("scheduledFor")))
                        }),
                    });
                }
                _ => {}
            }
            if SCHEDULING_TOOLS.contains(&tool) {
                let response = event.get("tool_response");
                let id = response
                    .and_then(|response| response.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let next_at = response.and_then(|response| {
                    epoch_ms(response.get("nextFireAt"))
                        .or_else(|| epoch_ms(response.get("scheduledFor")))
                });
                if next_at.is_some() {
                    snapshot.scheduled.push(HookWake {
                        id,
                        recurring: response
                            .and_then(|response| response.get("recurring"))
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        next_at,
                    });
                    let keep = snapshot.scheduled.len().saturating_sub(16);
                    snapshot.scheduled.drain(..keep);
                }
            }
        }
        "PermissionRequest" => {
            snapshot.awaiting = Some(
                str_field(event, "tool_name")
                    .unwrap_or("permission")
                    .to_owned(),
            );
        }
        "Stop" | "SubagentStop" => {
            let stop = str_field(event, "hook_event_name") == Some("Stop");
            if stop {
                snapshot.turn_open = false;
                snapshot.tool = None;
                snapshot.awaiting = None;
            } else {
                snapshot.turn_changes.open_subagents =
                    snapshot.turn_changes.open_subagents.saturating_sub(1);
            }
            if event.get("background_tasks").is_some() || event.get("session_crons").is_some() {
                snapshot.pending = Some(pending_of(event, now, &snapshot.scheduled));
                if stop {
                    snapshot.turn_changes = TurnChanges::default();
                }
            }
        }
        "StopFailure" => {
            snapshot.turn_open = false;
            snapshot.tool = None;
            snapshot.awaiting = None;
            snapshot.last_error = Some(
                str_field(event, "error")
                    .unwrap_or("unknown")
                    .chars()
                    .take(64)
                    .collect(),
            );
            if event.get("background_tasks").is_some() || event.get("session_crons").is_some() {
                snapshot.pending = Some(pending_of(event, now, &snapshot.scheduled));
            } else if let Some(pending) = &snapshot.pending {
                snapshot.pending = Some(pending.after(&snapshot.turn_changes));
            }
            snapshot.turn_changes = TurnChanges::default();
        }
        "PreCompact" => {
            snapshot.compacting = true;
            snapshot.auto_compacting_since =
                (str_field(event, "trigger") != Some("manual")).then_some(now);
        }
        "PostCompact" => {
            snapshot.compacting = false;
            snapshot.compacted_at = Some(now);
        }
        "SessionEnd" => {
            snapshot.ended = Some(
                str_field(event, "reason")
                    .unwrap_or("other")
                    .chars()
                    .take(32)
                    .collect(),
            );
            snapshot.turn_open = false;
            snapshot.tool = None;
            snapshot.awaiting = None;
            snapshot.compacting = false;
        }
        _ => {}
    }
    if !snapshot.compacting {
        snapshot.auto_compacting_since = None;
    }
}

impl HookSnapshot {
    /// Whether the conversation is compacting. One Claude Code started is
    /// not when the conversation has replied since, or a summary prepared in
    /// the background has been written since: both mean the PreCompact was
    /// for that summary, which ends with no hook. A compaction somebody
    /// asked for (`/compact`) is always believed until its hook ends it.
    /// Nor is one that did not start where the main conversation's can
    /// ([`SessionTail::could_start_compacting`]): a subagent's.
    pub fn compacting_now(&self, tail: &SessionTail) -> bool {
        self.compacting
            && self.auto_compacting_since.is_none_or(|since| {
                tail.last_assistant_ms.is_none_or(|at| at <= since)
                    && !tail.request_in_flight()
                    && tail.precomputed_ms.is_none_or(|at| at < since)
                    && tail.could_start_compacting(since)
            })
    }
}

/// A session id as a file name, or `None` for one that could name another
/// file.
pub(super) fn safe_id(id: &str) -> Option<&str> {
    (!id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'))
    .then_some(id)
}

/// The snapshot of the conversation process `pid` last ended for
/// `/clear` or `/resume`, as its `pid-<pid>.json` link names it.
pub fn ended_by_pid(dir: &Path, pid: u32) -> Option<HookSnapshot> {
    let bytes = fs::read(dir.join(format!("pid-{pid}.json"))).ok()?;
    let link = serde_json::from_slice::<EndedLink>(&bytes).ok()?;
    if !matches!(link.reason.as_str(), "clear" | "resume") {
        return None;
    }
    read_snapshot(dir, &link.session_id).filter(|snapshot| snapshot.pid == pid)
}

/// The snapshot of conversation `session_id` in `dir`, if one was recorded.
pub fn read_snapshot(dir: &Path, session_id: &str) -> Option<HookSnapshot> {
    let id = safe_id(session_id)?;
    let bytes = fs::read(dir.join(format!("{id}.json"))).ok()?;
    serde_json::from_slice::<HookSnapshot>(&bytes)
        .ok()
        .filter(|snapshot| snapshot.session_id == session_id)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut file = fs::File::create(&temporary)?;
    file.write_all(bytes)?;
    drop(file);
    fs::rename(&temporary, path).inspect_err(|_| {
        let _ = fs::remove_file(&temporary);
    })
}

/// An exclusive flock on `path`, released when the file closes on drop.
struct FileLock {
    _file: fs::File,
}

impl FileLock {
    /// Waits at most [`LOCK_WAIT`]: a recorder stuck holding the lock must
    /// not hold up every later hook of the conversation.
    fn take(path: &Path) -> std::io::Result<Self> {
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let deadline = std::time::Instant::now() + LOCK_WAIT;
            loop {
                // SAFETY: the descriptor is open for the duration of the call.
                if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                    break;
                }
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::WouldBlock {
                    return Err(error);
                }
                if std::time::Instant::now() >= deadline {
                    return Err(error);
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        Ok(Self { _file: file })
    }
}

/// Claude Code's session registry, from inside one of its hooks.
pub fn hook_sessions_dir() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".claude")))
        .map(|config| config.join("sessions"))
}

/// The `procStart` Claude Code's registry records for `pid`.
fn registry_proc_start(pid: u32) -> Option<String> {
    let bytes = fs::read(hook_sessions_dir()?.join(format!("{pid}.json"))).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    value
        .get("procStart")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// Record one hook event, read from `input`, under `dir`. `pid` is the
/// Claude Code process the hook runs under. Errors are returned for tests;
/// the command ignores them.
pub fn record(dir: &Path, input: impl Read, pid: u32, now: i64) -> std::io::Result<()> {
    let mut input = input;
    let mut bytes = Vec::new();
    (&mut input)
        .take(HOOK_INPUT_LIMIT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > HOOK_INPUT_LIMIT {
        // Claude Code waits for the hook to read its input: drain it.
        std::io::copy(&mut input, &mut std::io::sink())?;
        return Err(std::io::Error::other("hook input over the limit"));
    }
    let event: Value = serde_json::from_slice(&bytes)?;
    let Some(session_id) = str_field(&event, "session_id").and_then(safe_id) else {
        return Ok(());
    };
    fs::create_dir_all(dir)?;
    let _lock = FileLock::take(&dir.join(format!("{session_id}.lock")))?;
    let path = dir.join(format!("{session_id}.json"));
    let stored = fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<HookSnapshot>(&bytes).ok())
        .filter(|snapshot| snapshot.session_id == session_id);
    // This conversation's last process stopped a turn and recorded what it
    // left: a new process resuming it starts with none of that running.
    let earlier_known = stored
        .as_ref()
        .is_some_and(|snapshot| snapshot.pid != pid && snapshot.pending.is_some());
    let mut snapshot = stored
        .filter(|snapshot| snapshot.pid == pid)
        .unwrap_or_else(|| HookSnapshot {
            session_id: session_id.to_owned(),
            pid,
            ..HookSnapshot::default()
        });
    if snapshot.proc_start.is_none() {
        snapshot.proc_start = registry_proc_start(pid);
    }
    let event_name = str_field(&event, "hook_event_name").unwrap_or_default();
    let link = dir.join(format!("pid-{pid}.json"));
    let ended = (event_name == "SessionStart")
        .then(|| fs::read(&link).ok())
        .flatten()
        .and_then(|bytes| serde_json::from_slice::<EndedLink>(&bytes).ok())
        .filter(|link| matches!(link.reason.as_str(), "clear" | "resume"))
        .map(|link| link.session_id);
    let restorable = event_name == "SessionStart"
        && str_field(&event, "source") == Some("startup")
        && !str_field(&event, "cwd").is_some_and(|cwd| scheduled_tasks_empty(Path::new(cwd)));
    apply(&mut snapshot, &event, now, ended.as_deref(), restorable);
    // Resumed in a new process (`claude --resume`, as wt relaunches a slot):
    // background tasks and session crons die with the process that made
    // them, so pending work is known again when the conversation's last
    // stop recorded it and the checkout keeps no durable scheduled tasks.
    if event_name == "SessionStart"
        && str_field(&event, "source") == Some("resume")
        && ended.is_none()
        && earlier_known
        && str_field(&event, "cwd").is_some_and(|cwd| scheduled_tasks_empty(Path::new(cwd)))
    {
        snapshot.pending = Some(HookPending {
            at: now,
            ..HookPending::default()
        });
    }
    write_atomic(&path, &serde_json::to_vec(&snapshot)?)?;
    if event_name == "SessionEnd" {
        let _ = fs::remove_file(dir.join(format!("{session_id}.lock")));
        write_atomic(
            &link,
            &serde_json::to_vec(&EndedLink {
                session_id: session_id.to_owned(),
                reason: snapshot.ended.clone().unwrap_or_default(),
            })?,
        )?;
    }
    Ok(())
}

/// The hook events wt records, with the tool matcher each takes.
const EVENTS: [(&str, Option<&str>); 14] = [
    ("SessionStart", None),
    ("SessionEnd", None),
    ("UserPromptSubmit", None),
    ("PreToolUse", Some(TOOL_MATCHER)),
    ("PostToolUse", Some(TOOL_MATCHER)),
    ("PostToolUseFailure", Some(TOOL_MATCHER)),
    ("PermissionRequest", None),
    ("Stop", None),
    ("StopFailure", None),
    ("SubagentStart", None),
    ("SubagentStop", None),
    ("PreCompact", None),
    ("PostCompact", None),
    ("Notification", None),
];

/// The tools whose calls the recorder follows: the foreground work a
/// details line names, and the scheduling tools for the next fire times.
const TOOL_MATCHER: &str =
    "Bash|Agent|Task|CronCreate|CronDelete|ScheduleWakeup|ExitPlanMode|AskUserQuestion";

/// How long Claude Code waits for the recorder before it moves on. The
/// recorder bounds itself (it takes milliseconds, and [`LOCK_WAIT`] at
/// most), so this only has to outlast Claude Code: its timer counts its own
/// stalls too, and a busy event loop (resuming or compacting a transcript of
/// hundreds of megabytes) reported a 5 s timeout for a recorder that was
/// done long before.
const HOOK_TIMEOUT_SECONDS: u64 = 30;

/// How long the hook that follows an open prompt (`super::prompts`) may
/// wait: a prompt can stay open for days, and one whose hook timed out is
/// answered in the session.
const FOLLOW_TIMEOUT_SECONDS: u64 = 7 * 24 * 60 * 60;

/// The longest a recorder waits for another recorder of its conversation.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// The settings file content for recorder `wt` and snapshot dir `state`.
pub fn hook_settings(wt: &Path, state: &Path) -> String {
    let command = format!(
        "exec {} _claude-hook record --dir {}",
        shell_quote(&wt.to_string_lossy()),
        shell_quote(&state.to_string_lossy())
    );
    let follow = format!(
        "exec {} _claude-hook await --dir {}",
        shell_quote(&wt.to_string_lossy()),
        shell_quote(&state.to_string_lossy())
    );
    let mut hooks = serde_json::Map::new();
    for (event, matcher) in EVENTS {
        let mut group = serde_json::Map::new();
        if let Some(matcher) = matcher {
            group.insert("matcher".into(), Value::from(matcher));
        }
        let mut commands = vec![serde_json::json!({
            "type": "command",
            "command": command,
            "timeout": HOOK_TIMEOUT_SECONDS,
        })];
        if event == "PermissionRequest" {
            commands.push(serde_json::json!({
                "type": "command",
                "command": follow,
                "timeout": FOLLOW_TIMEOUT_SECONDS,
            }));
        }
        group.insert("hooks".into(), Value::Array(commands));
        hooks.insert(event.to_owned(), Value::Array(vec![Value::Object(group)]));
    }
    serde_json::to_string_pretty(&serde_json::json!({ "hooks": hooks }))
        .expect("settings serialize")
}

/// The most of a scheduled-tasks file read.
const SCHEDULED_TASKS_LIMIT: u64 = 1024 * 1024;

/// Whether the checkout at `cwd` keeps no durable scheduled tasks that a
/// fresh Claude Code start could restore: no `.claude/scheduled_tasks.json`,
/// or one that reads as an empty list, object or `null`, or an object whose
/// every value is one of those. Anything else (tasks, an unreadable or
/// oversized file, a form not known) may restore tasks.
pub fn scheduled_tasks_empty(cwd: &Path) -> bool {
    let path = cwd.join(".claude").join("scheduled_tasks.json");
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(error) => return error.kind() == std::io::ErrorKind::NotFound,
    };
    if !meta.is_file() || meta.len() > SCHEDULED_TASKS_LIMIT {
        return false;
    }
    let Ok(value) = fs::read(&path)
        .map_err(|_| ())
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).map_err(|_| ()))
    else {
        return false;
    };
    let empty = |value: &Value| match value {
        Value::Null => true,
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.is_empty(),
        _ => false,
    };
    match &value {
        Value::Object(fields) => fields.values().all(empty),
        other => empty(other),
    }
}

/// How long the state of a process that is gone is kept.
const DEAD_STATE_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Remove the hook state of processes that are gone: snapshots and links
/// of a dead pid not written for a day, and temporaries and locks a killed
/// recorder left behind. `alive` probes a pid. Bounded to the directory's
/// first few thousand entries; best-effort.
pub fn prune_hook_state(dir: &Path, alive: impl Fn(u32) -> bool) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    let older_than = |path: &Path, age: std::time::Duration| {
        fs::metadata(path)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|elapsed| elapsed > age)
    };
    for entry in entries.flatten().take(4096) {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let stale = if name.ends_with(".tmp") {
            older_than(&path, std::time::Duration::from_secs(60))
        } else if let Some(pid) = name
            .strip_prefix("pid-")
            .and_then(|rest| rest.strip_suffix(".json"))
            .and_then(|pid| pid.parse::<u32>().ok())
        {
            !alive(pid) && older_than(&path, DEAD_STATE_AGE)
        } else if let Some(id) = name.strip_suffix(".json") {
            read_snapshot(dir, id).is_none_or(|snapshot| !alive(snapshot.pid))
                && older_than(&path, DEAD_STATE_AGE)
        } else if let Some(id) = name.strip_suffix(".lock") {
            !dir.join(format!("{id}.json")).exists() || older_than(&path, DEAD_STATE_AGE)
        } else {
            false
        };
        if stale {
            let _ = fs::remove_file(&path);
            if let Some(id) = name.strip_suffix(".json") {
                let _ = fs::remove_file(dir.join(format!("{id}.lock")));
            }
        }
    }
}

/// Write the settings file wt passes with `claude --settings` and return
/// its path. It is wt's own file, replaced whole when its content would
/// change, so running sessions that read it at their start keep working.
pub fn ensure_hook_settings(cache_dir: &Path, wt: &Path) -> std::io::Result<PathBuf> {
    let dir = hook_dir(cache_dir);
    prune_hook_state(&hook_state_dir(cache_dir), super::registry::pid_alive);
    super::prompts::prune(&super::prompts::prompt_dir(cache_dir));
    let file = dir.join("settings.json");
    let body = hook_settings(wt, &hook_state_dir(cache_dir));
    if fs::read_to_string(&file).ok().as_deref() != Some(body.as_str()) {
        fs::create_dir_all(&dir)?;
        write_atomic(&file, body.as_bytes())?;
    }
    Ok(file)
}

/// `args` with every `--settings` folded into one, since Claude Code
/// reads only the last. Later ones win key by key, and hooks add up per
/// event. With one or none, or a value that is not a JSON object or a
/// readable file of one, `args` come back as they were.
pub fn one_settings_flag(cache_dir: &Path, args: Vec<String>) -> Vec<String> {
    let mut values = Vec::new();
    let mut rest = Vec::new();
    let mut first = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let value = if arg == "--settings" {
            iter.next().cloned()
        } else {
            arg.strip_prefix("--settings=").map(str::to_owned)
        };
        match value {
            Some(value) => {
                first.get_or_insert(rest.len());
                values.push(value);
            }
            None => rest.push(arg.clone()),
        }
    }
    let Some(at) = first.filter(|_| values.len() > 1) else {
        return args;
    };
    let mut merged = serde_json::Map::new();
    for value in &values {
        let text = if value.trim_start().starts_with('{') {
            Some(value.clone())
        } else {
            fs::read_to_string(value).ok()
        };
        let Some(Value::Object(settings)) =
            text.and_then(|text| serde_json::from_str::<Value>(&text).ok())
        else {
            tracing::warn!(
                settings = %value,
                "a --settings value wt cannot read replaces wt's hooks for this session"
            );
            return args;
        };
        for (key, new) in settings {
            match (merged.get_mut(&key), new) {
                (Some(Value::Object(old)), Value::Object(new)) if key == "hooks" => {
                    for (event, groups) in new {
                        match (old.get_mut(&event), groups) {
                            (Some(Value::Array(old)), Value::Array(groups)) => old.extend(groups),
                            (_, groups) => {
                                old.insert(event, groups);
                            }
                        }
                    }
                }
                (_, new) => {
                    merged.insert(key, new);
                }
            }
        }
    }
    let body = Value::Object(merged).to_string();
    let mut hasher = std::hash::DefaultHasher::new();
    std::hash::Hash::hash(&body, &mut hasher);
    let dir = hook_dir(cache_dir);
    let file = dir.join(format!(
        "settings-{:016x}.json",
        std::hash::Hasher::finish(&hasher)
    ));
    if fs::read_to_string(&file).ok().as_deref() != Some(body.as_str())
        && fs::create_dir_all(&dir)
            .and_then(|()| write_atomic(&file, body.as_bytes()))
            .is_err()
    {
        return args;
    }
    rest.splice(
        at..at,
        ["--settings".to_owned(), file.to_string_lossy().into_owned()],
    );
    rest
}

/// The `wt` the hooks run: the installed launcher, which always runs the
/// current release, so an update never leaves hooks pointing at a removed
/// build. Without a launcher, a build outside a release's `versions/`
/// directory (a development build) runs itself; a versioned build path is
/// never used.
pub fn hook_executable(launcher: Option<&Path>, current: Option<&Path>) -> Option<PathBuf> {
    if let Some(launcher) = launcher.filter(|path| path.is_file()) {
        return Some(launcher.to_owned());
    }
    current
        .filter(|path| !path.components().any(|part| part.as_os_str() == "versions"))
        .map(Path::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event(name: &str, extra: Value) -> Value {
        let mut event = json!({"hook_event_name": name, "session_id": "s1"});
        event
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        event
    }

    fn feed(dir: &Path, events: &[Value]) -> HookSnapshot {
        for (at, event) in events.iter().enumerate() {
            record(dir, event.to_string().as_bytes(), 42, at as i64 + 1).unwrap();
        }
        read_snapshot(dir, "s1").unwrap()
    }

    /// A turn's stop says what it left: background tasks and crons.
    #[test]
    fn a_stop_records_pending_work_and_a_prompt_forgets_it() {
        let dir = tempfile::tempdir().unwrap();
        let snapshot = feed(
            dir.path(),
            &[
                event("UserPromptSubmit", json!({"prompt": "x"})),
                event("PreToolUse", json!({"tool_name": "Bash"})),
                event(
                    "PostToolUse",
                    json!({"tool_name": "CronCreate", "tool_response": {"id": "c1", "nextFireAt": 1795918393445.161_f64, "recurring": true}}),
                ),
                event(
                    "Stop",
                    json!({"background_tasks": [{"id": "b", "type": "shell", "status": "running"}, {"id": "d", "type": "subagent", "status": "completed"}], "session_crons": [{"id": "c1", "recurring": true}]}),
                ),
            ],
        );
        assert!(!snapshot.turn_open);
        assert_eq!(snapshot.tool, None);
        let pending = snapshot.pending.unwrap();
        assert_eq!(
            (pending.shells, pending.agents, pending.monitors),
            (1, 0, 0)
        );
        assert_eq!(
            pending.wakes,
            vec![HookWake {
                id: Some("c1".into()),
                recurring: true,
                next_at: Some(1_795_918_393_445),
            }]
        );
        assert_eq!(snapshot.seq, 4);
        // Crons persist across turns: the next prompt keeps them until its
        // own stop, and starts a fresh record of its own changes.
        let snapshot = feed(dir.path(), &[event("UserPromptSubmit", json!({}))]);
        assert!(snapshot.turn_open && snapshot.pending.is_some());
        assert!(snapshot.turn_changes.is_empty());
    }

    /// A cron deleted with success leaves the snapshot's scheduled list;
    /// one whose delete failed stays.
    #[test]
    fn a_deleted_cron_is_no_longer_scheduled() {
        let create = |id: &str| {
            event(
                "PostToolUse",
                json!({"tool_name": "CronCreate", "tool_response": {"id": id, "nextFireAt": 1795918393445_i64}}),
            )
        };
        let dir = tempfile::tempdir().unwrap();
        let snapshot = feed(
            dir.path(),
            &[
                create("c1"),
                create("c2"),
                event(
                    "PostToolUse",
                    json!({"tool_name": "CronDelete", "tool_input": {"id": "c1"}}),
                ),
                event(
                    "PostToolUseFailure",
                    json!({"tool_name": "CronDelete", "tool_input": {"id": "c2"}}),
                ),
            ],
        );
        let ids = snapshot
            .scheduled
            .iter()
            .map(|wake| wake.id.as_deref())
            .collect::<Vec<_>>();
        assert_eq!(ids, [Some("c2")]);
    }

    /// A conversation resumed in a new process (wt relaunching a killed
    /// slot) starts with nothing pending when its last process recorded a
    /// stop and the checkout has no durable scheduled tasks; a `/resume`
    /// inside a running process, a conversation never seen stopping, or a
    /// checkout whose tasks may be restored stays unknown.
    #[test]
    fn a_resume_in_a_new_process_knows_it_has_nothing_pending() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("checkout");
        fs::create_dir_all(&cwd).unwrap();
        let state = dir.path().join("state");
        let event = |name: &str, extra: Value| {
            let mut event = json!({"hook_event_name": name, "session_id": "s1", "cwd": cwd});
            event
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            event
        };
        let resume = |pid: u32| {
            record(
                &state,
                event("SessionStart", json!({"source": "resume"}))
                    .to_string()
                    .as_bytes(),
                pid,
                50,
            )
            .unwrap();
            read_snapshot(&state, "s1").unwrap().pending
        };
        // Never seen stopping: unknown.
        assert!(resume(7).is_none());
        record(
            &state,
            event("UserPromptSubmit", json!({})).to_string().as_bytes(),
            7,
            60,
        )
        .unwrap();
        record(
            &state,
            event(
                "Stop",
                json!({"background_tasks": [], "session_crons": [{"id": "c1", "recurring": true}]}),
            )
            .to_string()
            .as_bytes(),
            7,
            70,
        )
        .unwrap();
        // Process 7 was killed; process 8 resumes the conversation.
        let pending = resume(8).expect("known after a restart");
        assert!(pending.wakes.is_empty() && pending.shells == 0);
        // Durable tasks may come back with it.
        fs::create_dir_all(cwd.join(".claude")).unwrap();
        fs::write(
            cwd.join(".claude/scheduled_tasks.json"),
            r#"{"tasks": [{"id": "d"}]}"#,
        )
        .unwrap();
        record(
            &state,
            event("Stop", json!({"background_tasks": [], "session_crons": []}))
                .to_string()
                .as_bytes(),
            8,
            80,
        )
        .unwrap();
        assert!(resume(9).is_none());
    }

    /// `/clear` ends one conversation and starts another in the same
    /// process; the new snapshot names the old one.
    #[test]
    fn a_clear_links_the_new_conversation_to_the_old_one() {
        let dir = tempfile::tempdir().unwrap();
        feed(
            dir.path(),
            &[event("SessionEnd", json!({"reason": "clear"}))],
        );
        let start =
            json!({"hook_event_name": "SessionStart", "session_id": "s2", "source": "clear"});
        record(dir.path(), start.to_string().as_bytes(), 42, 9).unwrap();
        let next = read_snapshot(dir.path(), "s2").unwrap();
        assert_eq!(next.previous_session_id.as_deref(), Some("s1"));
        assert_eq!(next.pid, 42);
        assert!(next.pending.is_none());
        assert_eq!(
            read_snapshot(dir.path(), "s1").unwrap().ended.as_deref(),
            Some("clear")
        );
    }

    /// A fresh start has nothing pending, unless the checkout keeps durable
    /// scheduled tasks a start may restore.
    #[test]
    fn a_fresh_start_is_quiet_unless_scheduled_tasks_may_be_restored() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("checkout");
        fs::create_dir_all(cwd.join(".claude")).unwrap();
        let start = |state: &Path| {
            let event = json!({"hook_event_name": "SessionStart", "session_id": "s1",
                "source": "startup", "cwd": cwd});
            record(state, event.to_string().as_bytes(), 7, 1).unwrap();
            read_snapshot(state, "s1").unwrap().pending
        };
        assert_eq!(start(&dir.path().join("a")).map(|p| p.wakes.len()), Some(0));
        let tasks = cwd.join(".claude/scheduled_tasks.json");
        fs::write(&tasks, r#"{"tasks": []}"#).unwrap();
        assert!(start(&dir.path().join("b")).is_some());
        fs::write(
            &tasks,
            r#"{"tasks": [{"id": "c1", "cron": "*/5 * * * *"}]}"#,
        )
        .unwrap();
        assert!(start(&dir.path().join("c")).is_none());
        fs::write(&tasks, "not json").unwrap();
        assert!(start(&dir.path().join("d")).is_none());
    }

    #[test]
    fn errors_prompts_and_compaction_are_followed() {
        let dir = tempfile::tempdir().unwrap();
        let snapshot = feed(
            dir.path(),
            &[
                event("UserPromptSubmit", json!({})),
                event("PermissionRequest", json!({"tool_name": "ExitPlanMode"})),
            ],
        );
        assert_eq!(snapshot.awaiting.as_deref(), Some("ExitPlanMode"));
        let snapshot = feed(
            dir.path(),
            &[event("StopFailure", json!({"error": "rate_limit"}))],
        );
        assert_eq!(snapshot.last_error.as_deref(), Some("rate_limit"));
        assert!(!snapshot.turn_open && snapshot.awaiting.is_none());
        let snapshot = feed(dir.path(), &[event("PreCompact", json!({}))]);
        assert!(snapshot.compacting && snapshot.compacted_at.is_none());
        let snapshot = feed(
            dir.path(),
            &[event("SessionStart", json!({"source": "compact"}))],
        );
        assert!(!snapshot.compacting);
        assert!(
            snapshot.compacted_at.is_some(),
            "a finished compaction is dated"
        );
    }

    /// A summary prepared in the background and a subagent's compaction
    /// both run PreCompact with no PostCompact for the main conversation.
    #[test]
    fn compacting_ends_at_the_next_turn_event_and_ignores_subagents() {
        let dir = tempfile::tempdir().unwrap();
        let snapshot = feed(
            dir.path(),
            &[
                event("UserPromptSubmit", json!({})),
                event("PreCompact", json!({"agent_id": "a1"})),
            ],
        );
        assert!(!snapshot.compacting, "a subagent's compaction");
        let snapshot = feed(dir.path(), &[event("PreCompact", json!({}))]);
        assert!(snapshot.compacting);
        let snapshot = feed(
            dir.path(),
            &[event(
                "PreToolUse",
                json!({"tool_name": "Bash", "agent_id": "a1"}),
            )],
        );
        assert!(snapshot.compacting, "a subagent's tool says nothing");
        let snapshot = feed(
            dir.path(),
            &[
                event("PostCompact", json!({"agent_id": "a1"})),
                event("PreToolUse", json!({"tool_name": "Bash"})),
            ],
        );
        assert!(!snapshot.compacting && snapshot.compacted_at.is_none());
        assert_eq!(snapshot.auto_compacting_since, None);
    }

    /// A summary prepared in the background ends with no hook: a reply or
    /// the written summary after its PreCompact says nothing is compacting.
    #[test]
    fn a_compaction_claude_started_is_believed_until_contradicted() {
        let dir = tempfile::tempdir().unwrap();
        let auto = feed(
            dir.path(),
            &[event("PreCompact", json!({"trigger": "auto"}))],
        );
        let since = auto.auto_compacting_since.unwrap();
        let tail = |replied: Option<i64>, precomputed: Option<i64>| SessionTail {
            last_assistant_ms: replied,
            precomputed_ms: precomputed,
            ..SessionTail::empty(None)
        };
        assert!(auto.compacting_now(&tail(None, None)));
        assert!(auto.compacting_now(&tail(Some(since - 1), Some(since - 1))));
        assert!(
            !auto.compacting_now(&tail(Some(since + 1), None)),
            "it replied"
        );
        assert!(
            !auto.compacting_now(&tail(None, Some(since))),
            "the summary is ready"
        );
        // Claude Code 2.1.346 runs the compaction hooks of a subagent
        // started from a script with no `agent_id`. The main conversation
        // compacts on its way to a request, right after its own prompt or
        // tool result.
        let asked = |asked_ms: Option<i64>| SessionTail {
            last_entry_ms: Some(since - 4_000),
            asked_ms,
            ..SessionTail::empty(None)
        };
        assert!(auto.compacting_now(&asked(Some(since - 30))));
        assert!(
            !auto.compacting_now(&asked(Some(since - 4_000))),
            "the main conversation had been waiting on the model for seconds"
        );
        assert!(
            !auto.compacting_now(&asked(None)),
            "the main conversation is running a tool or has ended its turn"
        );
        let sent = SessionTail {
            requested_ms: Some(since - 30),
            last_assistant_ms: Some(since - 60_000),
            ..asked(Some(since - 30))
        };
        assert!(
            !auto.compacting_now(&sent),
            "its request is out, so this summary is being prepared beside it"
        );
        let answered = SessionTail {
            last_assistant_ms: Some(since - 10),
            requested_ms: Some(since - 60_000),
            ..asked(Some(since - 30))
        };
        assert!(
            auto.compacting_now(&answered),
            "its last request was answered"
        );
        let manual = feed(
            dir.path(),
            &[event("PreCompact", json!({"trigger": "manual"}))],
        );
        assert_eq!(manual.auto_compacting_since, None);
        assert!(manual.compacting_now(&tail(Some(i64::MAX), Some(i64::MAX))));
        assert!(manual.compacting_now(&asked(None)));
    }

    /// Claude Code reads only the last `--settings`: a configured one
    /// must not drop wt's hooks.
    #[test]
    fn a_second_settings_flag_keeps_wts_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let ours = dir.path().join("ours.json");
        fs::write(
            &ours,
            r#"{"hooks":{"Stop":[{"hooks":[{"command":"wt"}]}]}}"#,
        )
        .unwrap();
        let args = |extra: &[&str]| -> Vec<String> {
            [
                "claude",
                "--settings",
                ours.to_str().unwrap(),
                "--name",
                "wt",
            ]
            .iter()
            .chain(extra)
            .map(|arg| (*arg).to_owned())
            .collect()
        };
        assert_eq!(one_settings_flag(dir.path(), args(&[])), args(&[]));
        let merged = one_settings_flag(
            dir.path(),
            args(&[
                "--settings",
                r#"{"remoteControlAtStartup":false,"hooks":{"Stop":[{"hooks":[{"command":"mine"}]}]}}"#,
                "--model=opus",
            ]),
        );
        assert_eq!(merged[0], "claude");
        assert_eq!(merged[1], "--settings");
        assert_eq!(merged[3..], ["--name", "wt", "--model=opus"]);
        let settings: Value =
            serde_json::from_str(&fs::read_to_string(&merged[2]).unwrap()).unwrap();
        assert_eq!(settings["remoteControlAtStartup"], false);
        let stops = settings["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stops[0]["hooks"][0]["command"], "wt");
        assert_eq!(stops[1]["hooks"][0]["command"], "mine");
        let unreadable = args(&["--settings=/nonexistent/settings.json"]);
        assert_eq!(
            one_settings_flag(dir.path(), unreadable.clone()),
            unreadable
        );
    }

    /// Garbage, an unsafe id or an oversized input records nothing and
    /// never panics.
    #[test]
    fn bad_input_records_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(record(dir.path(), &b"not json"[..], 1, 1).is_err());
        let escape = json!({"hook_event_name": "Stop", "session_id": "../x"});
        record(dir.path(), escape.to_string().as_bytes(), 1, 1).unwrap();
        let huge = vec![b' '; (HOOK_INPUT_LIMIT + 10) as usize];
        assert!(record(dir.path(), &huge[..], 1, 1).is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    /// A recorder stuck holding the conversation's lock costs a later one
    /// a bounded wait, then that event goes unrecorded.
    #[test]
    fn a_held_lock_is_waited_for_briefly() {
        let dir = tempfile::tempdir().unwrap();
        let _held = FileLock::take(&dir.path().join("s1.lock")).unwrap();
        let event = json!({"session_id": "s1", "hook_event_name": "UserPromptSubmit"});
        let started = std::time::Instant::now();
        assert!(record(dir.path(), event.to_string().as_bytes(), 1, 1).is_err());
        assert!(started.elapsed() < LOCK_WAIT * 3);
        assert!(read_snapshot(dir.path(), "s1").is_none());
    }

    /// A field a newer recorder wrote survives this build's rewrite.
    #[test]
    fn unknown_snapshot_fields_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        feed(dir.path(), &[event("UserPromptSubmit", json!({}))]);
        let path = dir.path().join("s1.json");
        let mut value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        value["futureField"] = json!({"x": 1});
        fs::write(&path, value.to_string()).unwrap();
        let snapshot = feed(dir.path(), &[event("PreCompact", json!({}))]);
        assert_eq!(snapshot.extra["futureField"]["x"], 1);
        let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["futureField"]["x"], 1);
    }

    /// A pid reused by another Claude starts a fresh snapshot.
    #[test]
    fn another_process_starts_a_fresh_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        feed(dir.path(), &[event("UserPromptSubmit", json!({}))]);
        record(
            dir.path(),
            event("PreCompact", json!({})).to_string().as_bytes(),
            43,
            5,
        )
        .unwrap();
        let snapshot = read_snapshot(dir.path(), "s1").unwrap();
        assert_eq!((snapshot.pid, snapshot.seq), (43, 1));
        assert!(!snapshot.turn_open);
    }

    #[test]
    fn the_settings_name_the_stable_recorder_for_every_event() {
        let dir = tempfile::tempdir().unwrap();
        let wt = Path::new("/opt/wt it's/bin/wt");
        let file = ensure_hook_settings(dir.path(), wt).unwrap();
        let settings: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        let hooks = settings["hooks"].as_object().unwrap();
        for name in [
            "Stop",
            "StopFailure",
            "SessionStart",
            "UserPromptSubmit",
            "PreToolUse",
        ] {
            let command = hooks[name][0]["hooks"][0]["command"].as_str().unwrap();
            assert!(
                command.starts_with(r"exec '/opt/wt it'\''s/bin/wt' _claude-hook record --dir '"),
                "{command}"
            );
        }
        assert_eq!(hooks["PreToolUse"][0]["matcher"], TOOL_MATCHER);
        assert!(hooks["Stop"][0].get("matcher").is_none());
        assert_eq!(hooks.len(), 14);
        let versioned = Path::new("/home/me/.local/share/wt/versions/0.1.83/bin/wt");
        assert_eq!(hook_executable(None, Some(versioned)), None);
        let dev = Path::new("/src/wt/target/release/wt");
        assert_eq!(hook_executable(None, Some(dev)), Some(dev.to_owned()));
        let launcher = dir.path().join("bin-wt");
        fs::write(&launcher, "").unwrap();
        assert_eq!(
            hook_executable(Some(&launcher), Some(versioned)),
            Some(launcher)
        );
    }

    #[test]
    fn a_delivered_text_and_the_followed_links_are_found_from_the_snapshot_directory() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let state = hook_state_dir(&cache);
        let sent = sent_beside(&state).unwrap();
        assert_eq!(sent, sent_dir(&cache));
        assert!(!was_sent(&sent, "look at this"));
        mark_sent(&sent, "look at\n  this");
        assert!(was_sent(&sent, "look at this"));
        assert!(!was_sent(&sent, "look at that"));

        assert!(follow_links_beside(&state).is_empty());
        let links = [
            "https://a.example/chats".to_owned(),
            "https://b.example/t".to_owned(),
        ];
        list_follow_links(&cache, &links).unwrap();
        list_follow_links(&cache, &links).unwrap();
        assert_eq!(follow_links_beside(&state), links);
        list_follow_links(&cache, &[]).unwrap();
        list_follow_links(&cache, &[]).unwrap();
        assert!(follow_links_beside(&state).is_empty());
    }

    #[test]
    fn a_worktree_with_notes_waiting_is_found_from_any_directory_inside_it() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let dir = note_marker_dir(&cache);
        assert_eq!(
            note_markers_beside(&hook_state_dir(&cache)).as_deref(),
            Some(dir.as_path())
        );
        let (outer, inner) = (
            root.path().join("wt/one"),
            root.path().join("wt/one/nested"),
        );
        fs::create_dir_all(inner.join("src")).unwrap();
        // No directory yet: nothing waits anywhere.
        assert_eq!(notes_waiting_at(&dir, &outer), None);
        mark_notes_waiting(&dir, "one", &outer).unwrap();
        mark_notes_waiting(&dir, "one", &outer).unwrap();
        mark_notes_waiting(&dir, "feature/two", &inner).unwrap();
        assert_eq!(notes_waiting_at(&dir, &outer).as_deref(), Some("one"));
        assert_eq!(
            notes_waiting_at(&dir, &inner.join("src")).as_deref(),
            Some("feature/two")
        );
        assert_eq!(notes_waiting_at(&dir, root.path()), None);
        assert_eq!(
            notes_waiting_at(&dir, &root.path().join("wt/one-more")),
            None
        );
        let listing = clear_notes_waiting(&dir, "feature/two").unwrap();
        assert_eq!(
            notes_waiting_at(&dir, &inner.join("src")).as_deref(),
            Some("one")
        );
        relist_notes_waiting(&dir, "feature/two", &listing).unwrap();
        assert_eq!(
            notes_waiting_at(&dir, &inner.join("src")).as_deref(),
            Some("feature/two")
        );
        clear_notes_waiting(&dir, "feature/two");
        assert!(clear_notes_waiting(&dir, "one").is_some());
        assert_eq!(clear_notes_waiting(&dir, "one"), None);
        assert_eq!(notes_waiting_at(&dir, &outer), None);
    }
}
