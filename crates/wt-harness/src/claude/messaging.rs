use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde_json::Value;
use tokio_util::sync::CancellationToken;
use wt_tmux::PaneTarget;

use super::{
    ClaudeInjectFailureKind, ClaudeInjectOutcome, ClaudeInjector, ClaudeSessionManager,
    ClaudeSessionManagerError, ClaudeSessionTarget, RegistryStatus,
    identity::session_jsonl_path,
    lifecycle::{SessionLock, canonical},
    transcript::parse_timestamp_ms,
};

const HUMAN_WAIT_POLL: Duration = Duration::from_millis(250);
/// The default bound on each part of a send's turn at the slot: queueing for
/// the send lock, and holding it while the session waits on a human.
const SEND_TURN_MAX: Duration = Duration::from_secs(24 * 60 * 60);
/// One missing registry read may be Claude rewriting its entry, not an exit;
/// absence lasting this long is treated as one.
const GONE_GRACE: Duration = Duration::from_secs(2);
const WARM_SETTLE: Duration = Duration::from_millis(300);
const READY_POLL: Duration = Duration::from_millis(350);
const READY_MAX: Duration = Duration::from_secs(12);
const PASTE_VERIFY: Duration = Duration::from_secs(5);
const PASTE_RETRIES: usize = 3;
const SUBMIT_GAP: Duration = Duration::from_millis(250);
const CONFIRM_POLL: Duration = Duration::from_millis(250);
const CONFIRM_MAX: Duration = Duration::from_secs(8);
const CONFIRM_TAIL_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClaudeMessageTransport {
    Inspector,
    Terminal,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ClaudeMessageOutcome {
    Sent {
        transport: ClaudeMessageTransport,
        cold_started: bool,
        delivered: Option<bool>,
        resent: bool,
        fallback: Option<ClaudeInjectFailureKind>,
        /// Why the prompt route was not used, when `fallback` is set.
        fallback_reason: Option<String>,
    },
    Failed {
        reason: String,
        maybe_submitted: bool,
    },
}

#[derive(Clone)]
pub struct ClaudeMessenger {
    sessions: ClaudeSessionManager,
    injector: ClaudeInjector,
    human_wait: Duration,
    queue_wait: Duration,
}

impl ClaudeMessenger {
    pub fn new(sessions: ClaudeSessionManager, injector: ClaudeInjector) -> Self {
        Self {
            sessions,
            injector,
            human_wait: SEND_TURN_MAX,
            queue_wait: SEND_TURN_MAX,
        }
    }

    /// Bound a send for a caller that cannot wait out a person. `human` is
    /// how long the session may keep waiting on a person, whether this send
    /// holds the slot's turn or queues behind the send that does. `queue`
    /// is how long it queues behind another send that is being delivered,
    /// which legitimately takes a cold start, a submit and a confirmation.
    /// Past either the send ends with nothing submitted and says which.
    pub fn with_turn_limits(mut self, human: Duration, queue: Duration) -> Self {
        self.human_wait = human.min(SEND_TURN_MAX);
        self.queue_wait = queue.min(SEND_TURN_MAX);
        self
    }

    /// Serialize, cold-start if needed, prefer Inspector submission, and use
    /// guarded literal terminal paste only before the Inspector submit may
    /// have reached Claude.
    pub async fn send(
        &self,
        target: &ClaudeSessionTarget,
        text: &str,
        cancel: &CancellationToken,
    ) -> Result<ClaudeMessageOutcome, ClaudeSessionManagerError> {
        let sender = std::env::var("WT_AGENT").ok();
        self.send_with_sender(target, text, sender.as_deref(), cancel)
            .await
    }

    pub async fn send_with_sender(
        &self,
        target: &ClaudeSessionTarget,
        text: &str,
        sender: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<ClaudeMessageOutcome, ClaudeSessionManagerError> {
        if text.trim().is_empty() {
            return Ok(ClaudeMessageOutcome::Failed {
                reason: "message is empty".into(),
                maybe_submitted: false,
            });
        }
        let tmux_name = self.sessions.tmux_name(target);
        let Some(_gate) =
            crate::locks::CheckoutGate::enter(&self.sessions.paths().lock_dir, &target.slug)?
        else {
            return Ok(ClaudeMessageOutcome::Failed {
                reason: format!("{tmux_name}: {}", crate::locks::RESTACK_RUNNING),
                maybe_submitted: false,
            });
        };
        // Nothing is typed or submitted before the session is up, so an
        // error until then is a send that provably did not happen. Callers
        // treat an `Err` as possibly submitted and never retry it.
        let unsent = |error: ClaudeSessionManagerError| ClaudeMessageOutcome::Failed {
            reason: error.to_string(),
            maybe_submitted: false,
        };
        let _send_lock = match self.queue_for_turn(target, &tmux_name, cancel).await {
            Ok(Ok(lock)) => lock,
            Ok(Err(reason)) => {
                return Ok(ClaudeMessageOutcome::Failed {
                    reason,
                    maybe_submitted: false,
                });
            }
            Err(error) => return Ok(unsent(error)),
        };
        let text = stamp_sender(text, sender);
        let (session, cold_started) = match self.sessions.ensure(target, cancel).await {
            Ok(ensured) => ensured,
            Err(error) => return Ok(unsent(error)),
        };
        // The person's time starts once there is a session to wait on: a
        // cold start is not time they were given.
        let turn_ends = tokio::time::Instant::now() + self.human_wait;

        let mut snapshot = Some(session.clone());
        let mut require_ready = session.status == RegistryStatus::Waiting;
        let inspector_enabled =
            !std::env::var("WT_INSPECT").is_ok_and(|v| v.eq_ignore_ascii_case("off"));
        if inspector_enabled {
            loop {
                snapshot = match self
                    .wait_until_unblocked(
                        target,
                        tmux_name.as_str(),
                        snapshot,
                        require_ready,
                        turn_ends,
                        cancel,
                    )
                    .await?
                {
                    Ok(snapshot) => snapshot,
                    Err(reason) => {
                        return Ok(ClaudeMessageOutcome::Failed {
                            reason,
                            maybe_submitted: false,
                        });
                    }
                };
                let since_ms = now_ms();
                let outcome = self
                    .injector
                    .deliver(
                        &tmux_name,
                        &text,
                        if cold_started {
                            Duration::from_secs(20)
                        } else {
                            Duration::from_secs(4)
                        },
                        cancel,
                        || match self.sessions.find(target) {
                            Ok(Some(session)) if session.status == RegistryStatus::Waiting => {
                                Some(format!(
                                    "{} is waiting on a human{}",
                                    tmux_name,
                                    session
                                        .waiting_for
                                        .map(|x| format!(" ({x})"))
                                        .unwrap_or_default()
                                ))
                            }
                            Err(error) => Some(format!(
                                "cannot establish safe Claude session readiness: {error}"
                            )),
                            _ => None,
                        },
                    )
                    .await;
                if let ClaudeInjectOutcome::Failed {
                    kind: ClaudeInjectFailureKind::Blocked,
                    ..
                } = &outcome
                {
                    snapshot = self.sessions.find(target)?;
                    require_ready = true;
                    continue;
                }
                let idle_at_submit = snapshot
                    .as_ref()
                    .is_some_and(|s| s.status == RegistryStatus::Idle);
                match outcome {
                    ClaudeInjectOutcome::Submitted { .. } => {
                        let delivered = self
                            .confirm(target, &text, since_ms, idle_at_submit, cancel)
                            .await;
                        return Ok(ClaudeMessageOutcome::Sent {
                            transport: ClaudeMessageTransport::Inspector,
                            cold_started,
                            delivered,
                            resent: false,
                            fallback: None,
                            fallback_reason: None,
                        });
                    }
                    ClaudeInjectOutcome::Failed {
                        kind: ClaudeInjectFailureKind::SubmittedUnknown,
                        reason,
                    } => {
                        if self.confirm(target, &text, since_ms, true, cancel).await == Some(true) {
                            return Ok(ClaudeMessageOutcome::Sent {
                                transport: ClaudeMessageTransport::Inspector,
                                cold_started,
                                delivered: Some(true),
                                resent: false,
                                fallback: None,
                                fallback_reason: None,
                            });
                        }
                        return Ok(ClaudeMessageOutcome::Failed {
                            reason: format!(
                                "{reason}; message was not confirmed in the transcript. Resend only if it is still missing because a duplicate is possible."
                            ),
                            maybe_submitted: true,
                        });
                    }
                    ClaudeInjectOutcome::Failed { kind, reason } => {
                        let delivered = self
                            .terminal_send(target, &tmux_name, &text, cold_started, cancel)
                            .await?;
                        return Ok(match delivered {
                            TerminalOutcome::Sent { delivered, resent } => {
                                ClaudeMessageOutcome::Sent {
                                    transport: ClaudeMessageTransport::Terminal,
                                    cold_started,
                                    delivered,
                                    resent,
                                    fallback: Some(kind),
                                    fallback_reason: Some(reason),
                                }
                            }
                            TerminalOutcome::Failed {
                                reason: terminal_reason,
                                maybe_submitted,
                            } => ClaudeMessageOutcome::Failed {
                                reason: format!(
                                    "Inspector unavailable ({reason}); terminal fallback failed: {terminal_reason}"
                                ),
                                maybe_submitted,
                            },
                        });
                    }
                }
            }
        }
        if let Err(reason) = self
            .wait_until_unblocked(
                target,
                &tmux_name,
                snapshot,
                require_ready,
                turn_ends,
                cancel,
            )
            .await?
        {
            return Ok(ClaudeMessageOutcome::Failed {
                reason,
                maybe_submitted: false,
            });
        }
        match self
            .terminal_send(target, &tmux_name, &text, cold_started, cancel)
            .await?
        {
            TerminalOutcome::Sent { delivered, resent } => Ok(ClaudeMessageOutcome::Sent {
                transport: ClaudeMessageTransport::Terminal,
                cold_started,
                delivered,
                resent,
                fallback: Some(ClaudeInjectFailureKind::Failed),
                fallback_reason: Some("WT_INSPECT=off disables prompt delivery".into()),
            }),
            TerminalOutcome::Failed {
                reason,
                maybe_submitted,
            } => Ok(ClaudeMessageOutcome::Failed {
                reason,
                maybe_submitted,
            }),
        }
    }

    /// Queue for the slot's send lock. The holder may be delivering (its cold
    /// start, submit and confirmation) or waiting on a person; the registry
    /// says which, so the inner error blames a person only when the session
    /// has been waiting on one for the whole human limit.
    async fn queue_for_turn(
        &self,
        target: &ClaudeSessionTarget,
        name: &str,
        cancel: &CancellationToken,
    ) -> Result<Result<SessionLock, String>, ClaudeSessionManagerError> {
        let key = crate::locks::claude_send_lock_key(name);
        let queued_until = tokio::time::Instant::now() + self.queue_wait;
        let mut waiting_since = None;
        loop {
            let slice = HUMAN_WAIT_POLL.min(self.queue_wait);
            if let Some(lock) =
                SessionLock::acquire_within(&self.sessions.paths().lock_dir, &key, slice, cancel)
                    .await?
            {
                return Ok(Ok(lock));
            }
            let now = tokio::time::Instant::now();
            // An unreadable registry is not evidence of a person.
            let waiting = self
                .sessions
                .find(target)
                .ok()
                .flatten()
                .filter(|session| session.status == RegistryStatus::Waiting);
            match waiting {
                Some(session) => {
                    if now.duration_since(*waiting_since.get_or_insert(now)) >= self.human_wait {
                        return Ok(Err(format!(
                            "{name} is waiting on a human{} and another message is already queued for it. Nothing was sent",
                            session
                                .waiting_for
                                .map(|what| format!(" ({what})"))
                                .unwrap_or_default()
                        )));
                    }
                }
                None => waiting_since = None,
            }
            if now >= queued_until {
                return Ok(Err(format!(
                    "another message to {name} was still being delivered after {}. Nothing was sent, so a retry is safe",
                    turn_length(self.queue_wait)
                )));
            }
        }
    }

    /// Wait while the session waits on a human. The inner error is why the
    /// wait ended with nothing submitted: the session exited (no later poll
    /// can find it again, and the caller holds the slot's send lock), or the
    /// human never answered.
    async fn wait_until_unblocked(
        &self,
        target: &ClaudeSessionTarget,
        name: &str,
        mut snapshot: Option<super::ClaudeSessionInfo>,
        require_ready: bool,
        deadline: tokio::time::Instant,
        cancel: &CancellationToken,
    ) -> Result<Result<Option<super::ClaudeSessionInfo>, String>, ClaudeSessionManagerError> {
        let mut gone_since = None;
        loop {
            let now = tokio::time::Instant::now();
            match &snapshot {
                Some(session) if session.status == RegistryStatus::Waiting => {
                    gone_since = None;
                    if now >= deadline {
                        return Ok(Err(format!(
                            "{name} was still waiting on a human{} after {}. Nothing was sent",
                            session
                                .waiting_for
                                .as_ref()
                                .map(|what| format!(" ({what})"))
                                .unwrap_or_default(),
                            turn_length(self.human_wait)
                        )));
                    }
                }
                None if require_ready => {
                    if now.duration_since(*gone_since.get_or_insert(now)) >= GONE_GRACE {
                        return Ok(Err(format!(
                            "{name} exited while the message waited for a human. Nothing was sent, so a retry is safe and starts a new session"
                        )));
                    }
                }
                _ => return Ok(Ok(snapshot)),
            }
            tokio::select! { biased; _ = cancel.cancelled() => return Err(ClaudeSessionManagerError::Operation { operation: "send", detail: format!("cancelled while {name} waits for a human") }), _ = tokio::time::sleep(HUMAN_WAIT_POLL) => {} }
            snapshot = self.sessions.find(target)?;
        }
    }

    async fn terminal_send(
        &self,
        target: &ClaudeSessionTarget,
        name: &str,
        text: &str,
        cold_started: bool,
        cancel: &CancellationToken,
    ) -> Result<TerminalOutcome, ClaudeSessionManagerError> {
        let tmux = self.sessions.tmux();
        let pane = PaneTarget::active_session_pane(name);
        if !tmux.session_exists(name, cancel).await? {
            return Ok(TerminalOutcome::Failed {
                reason: format!(
                    "{name} stopped before terminal delivery; no replacement session was started"
                ),
                maybe_submitted: false,
            });
        }
        if let Err(error) = self
            .sessions
            .refuse_foreign_slot("send", target, cancel)
            .await
        {
            return Ok(TerminalOutcome::Failed {
                reason: error.to_string(),
                maybe_submitted: false,
            });
        }
        if let Some(session) = self.sessions.find(target)?
            && session.status == RegistryStatus::Waiting
        {
            return Ok(TerminalOutcome::Failed {
                reason: format!(
                    "{name} is waiting on a human{}",
                    session
                        .waiting_for
                        .map(|x| format!(" ({x})"))
                        .unwrap_or_default()
                ),
                maybe_submitted: false,
            });
        }
        if cold_started {
            let _ = wait_for_pane_ready(tmux, &pane, cancel).await;
            if cancel.is_cancelled() {
                return Ok(TerminalOutcome::Failed {
                    reason: "cancelled while waiting for the pane to settle".into(),
                    maybe_submitted: false,
                });
            }
        } else {
            tokio::select! { biased; _ = cancel.cancelled() => return Ok(TerminalOutcome::Failed { reason: "cancelled before terminal paste".into(), maybe_submitted: false }), _ = tokio::time::sleep(WARM_SETTLE) => {} }
        }
        if self
            .sessions
            .find(target)?
            .is_some_and(|s| s.status == RegistryStatus::Waiting)
        {
            return Ok(TerminalOutcome::Failed {
                reason: format!("{name} began waiting for a human before terminal paste"),
                maybe_submitted: false,
            });
        }
        let idle_at_submit = self
            .sessions
            .find(target)?
            .is_some_and(|s| s.status == RegistryStatus::Idle);
        let since_ms = now_ms();
        let baseline = tmux
            .capture_pane(&pane, None, cancel)
            .await
            .unwrap_or_default()
            .trim()
            .to_owned();
        if let Err(error) = tmux.send_literal(&pane, text, cancel).await {
            return Ok(TerminalOutcome::Failed {
                reason: error.to_string(),
                maybe_submitted: true,
            });
        }
        tokio::select! { biased; _ = cancel.cancelled() => return Ok(TerminalOutcome::Failed { reason: "cancelled after terminal paste".into(), maybe_submitted: true }), _ = tokio::time::sleep(Duration::from_millis(500)) => {} }
        let deadline = tokio::time::Instant::now() + PASTE_VERIFY;
        let mut resent = false;
        let mut changed = tmux
            .capture_pane(&pane, None, cancel)
            .await
            .unwrap_or_default()
            .trim()
            != baseline;
        for _ in 0..PASTE_RETRIES {
            if changed || tokio::time::Instant::now() >= deadline {
                break;
            }
            let _ = wait_for_pane_ready(tmux, &pane, cancel).await;
            if cancel.is_cancelled() {
                return Ok(TerminalOutcome::Failed {
                    reason: "cancelled while verifying terminal paste".into(),
                    maybe_submitted: true,
                });
            }
            if tmux
                .capture_pane(&pane, None, cancel)
                .await
                .unwrap_or_default()
                .trim()
                != baseline
            {
                break;
            }
            if let Err(error) = tmux.send_literal(&pane, text, cancel).await {
                return Ok(TerminalOutcome::Failed {
                    reason: error.to_string(),
                    maybe_submitted: true,
                });
            }
            resent = true;
            tokio::select! { biased; _ = cancel.cancelled() => return Ok(TerminalOutcome::Failed { reason: "cancelled after terminal paste".into(), maybe_submitted: true }), _ = tokio::time::sleep(Duration::from_millis(500)) => {} }
            changed = tmux
                .capture_pane(&pane, None, cancel)
                .await
                .unwrap_or_default()
                .trim()
                != baseline;
        }
        // A paste may have been accepted despite a delayed pane refresh; the
        // bounded retry checks above only run before submitting, never after.
        tokio::select! { biased; _ = cancel.cancelled() => return Ok(TerminalOutcome::Failed { reason: "cancelled before submit keys".into(), maybe_submitted: true }), _ = tokio::time::sleep(SUBMIT_GAP) => {} }
        for i in 0..2 {
            if i > 0 {
                tokio::select! { biased; _ = cancel.cancelled() => return Ok(TerminalOutcome::Failed { reason: "cancelled between submit keys".into(), maybe_submitted: true }), _ = tokio::time::sleep(SUBMIT_GAP) => {} }
            }
            if let Err(error) = tmux.send_keys(&pane, &["Enter"], cancel).await {
                return Ok(TerminalOutcome::Failed {
                    reason: error.to_string(),
                    maybe_submitted: true,
                });
            }
        }
        let delivered = self
            .confirm(target, text, since_ms, idle_at_submit, cancel)
            .await;
        Ok(TerminalOutcome::Sent { delivered, resent })
    }

    async fn confirm(
        &self,
        target: &ClaudeSessionTarget,
        text: &str,
        since_ms: i64,
        idle: bool,
        cancel: &CancellationToken,
    ) -> Option<bool> {
        let deadline = tokio::time::Instant::now() + CONFIRM_MAX;
        // The live process writes to the conversation it holds now, which is
        // not the deterministic one after `/clear` or `/resume`.
        let live_id = self
            .sessions
            .find(target)
            .ok()
            .flatten()
            .map(|session| session.session_id);
        loop {
            // Each check may read and parse up to 16 MiB of transcript; keep it
            // off the async workers.
            let (paths, target_owned, text_owned, live_id) = (
                self.sessions.paths().clone(),
                target.clone(),
                text.to_owned(),
                live_id.clone(),
            );
            let found = tokio::task::spawn_blocking(move || {
                transcript_has_prompt(
                    &paths,
                    &target_owned,
                    live_id.as_deref(),
                    &text_owned,
                    since_ms,
                )
            });
            let found = tokio::select! {
                biased;
                _ = cancel.cancelled() => return None,
                found = found => found.unwrap_or(false),
            };
            if found {
                return Some(true);
            }
            if tokio::time::Instant::now() >= deadline {
                // Not every command leaves a transcript record, so a missing
                // one proves nothing.
                return if idle && !is_harness_command(text) {
                    Some(false)
                } else {
                    None
                };
            }
            tokio::select! { biased; _ = cancel.cancelled() => return None, _ = tokio::time::sleep(CONFIRM_POLL) => {} }
        }
    }
}

enum TerminalOutcome {
    Sent {
        delivered: Option<bool>,
        resent: bool,
    },
    Failed {
        reason: String,
        maybe_submitted: bool,
    },
}

async fn wait_for_pane_ready(
    tmux: &wt_tmux::TmuxClient,
    pane: &PaneTarget,
    cancel: &CancellationToken,
) -> bool {
    let deadline = tokio::time::Instant::now() + READY_MAX;
    tokio::select! { biased; _ = cancel.cancelled() => return false, _ = tokio::time::sleep(READY_POLL) => {} }
    let mut previous = None;
    while tokio::time::Instant::now() < deadline {
        let current = tmux
            .capture_pane(pane, None, cancel)
            .await
            .unwrap_or_default()
            .trim()
            .to_owned();
        if !current.is_empty() && previous.as_deref() == Some(current.as_str()) {
            return true;
        }
        previous = Some(current);
        tokio::select! { biased; _ = cancel.cancelled() => return false, _ = tokio::time::sleep(READY_POLL) => {} }
    }
    false
}

fn transcript_has_prompt(
    paths: &super::ClaudePaths,
    target: &ClaudeSessionTarget,
    live_id: Option<&str>,
    text: &str,
    since_ms: i64,
) -> bool {
    // Claude names the project directory after the resolved cwd it runs in.
    let cwd = canonical(&target.cwd);
    let id = match live_id {
        Some(id) => id.to_owned(),
        None => target.conversation_id(&cwd),
    };
    let path = session_jsonl_path(&paths.home, &cwd, &id);
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let Ok(size) = file.metadata().map(|m| m.len()) else {
        return false;
    };
    let start = size.saturating_sub(CONFIRM_TAIL_BYTES);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return false;
    }
    let mut bytes = Vec::with_capacity((size - start) as usize);
    if file.read_to_end(&mut bytes).is_err() {
        return false;
    }
    let body = String::from_utf8_lossy(&bytes);
    let needle = normalize_for_match(text);
    if needle.is_empty() {
        return false;
    }
    // Claude records a slash command as a tagged user turn, not as its text.
    let command = text
        .split_whitespace()
        .next()
        .filter(|token| token.starts_with('/') && is_harness_command(text))
        .map(|token| format!("<command-name>{token}</command-name>"));
    body.lines()
        .skip(usize::from(start > 0))
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .any(|entry| {
            if entry
                .get("timestamp")
                .and_then(Value::as_str)
                .and_then(parse_timestamp_ms)
                .is_some_and(|time| time < since_ms)
            {
                return false;
            }
            received_prompt(&entry).is_some_and(|found| {
                [Some(found.as_str()), pasted(&found)]
                    .into_iter()
                    .flatten()
                    .any(|found| {
                        let found = normalize_for_match(found);
                        found.contains(&needle)
                            || command
                                .as_ref()
                                .is_some_and(|command| found.contains(command))
                    })
            })
        })
}

/// The prompt text a record proves Claude received: a user turn, or a
/// message queued while the session was busy. Claude records the queue entry
/// at once but writes the user turn only when the turn takes it, which can
/// be long after confirmation gives up.
fn received_prompt(entry: &Value) -> Option<String> {
    match entry.get("type").and_then(Value::as_str)? {
        "user" => user_body(entry),
        "queue-operation" if entry.get("operation").and_then(Value::as_str) == Some("enqueue") => {
            entry
                .get("content")
                .and_then(Value::as_str)
                .map(str::to_owned)
        }
        _ => None,
    }
}

/// What was pasted, when the record holds a paste. A message typed into the
/// pane arrives as a bracketed paste, and Claude Code records one as
/// `<pasted_content id="a42f">`, the text, and a closing tag, after whatever
/// was already in the input box. The opening tag is not part of what was
/// sent, and with it in front a message longer than the compared prefix
/// never matched: every such send to an idle session was reported as not
/// observed. The record is compared as it stands too, so a message that
/// only mentions the tag still matches.
fn pasted(body: &str) -> Option<&str> {
    let (_, tag) = body.split_once("<pasted_content")?;
    Some(tag.split_once('>')?.1)
}

fn user_body(entry: &Value) -> Option<String> {
    match entry.pointer("/message/content")? {
        Value::String(text) => Some(text.clone()),
        Value::Array(blocks) => Some(
            blocks
                .iter()
                .filter_map(|b| {
                    if b.get("type").and_then(Value::as_str) == Some("text") {
                        b.get("text").and_then(Value::as_str)
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        _ => None,
    }
}
fn normalize_for_match(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
        .chars()
        .take(160)
        .collect()
}
fn is_harness_command(text: &str) -> bool {
    let token = text.split_whitespace().next().unwrap_or("");
    let Some(rest) = token.strip_prefix('/').or_else(|| token.strip_prefix('$')) else {
        return false;
    };
    !rest.is_empty()
        && rest
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}
fn stamp_sender(text: &str, sender: Option<&str>) -> String {
    let Some(tag) = sender.map(str::trim).filter(|x| !x.is_empty()) else {
        return text.to_owned();
    };
    if text.trim_start().starts_with('[') || is_harness_command(text) {
        text.to_owned()
    } else {
        format!("[{tag}] {text}")
    }
}
fn turn_length(limit: Duration) -> String {
    match limit.as_secs() {
        seconds if seconds >= 3600 => format!("{} hours", seconds / 3600),
        seconds => format!("{seconds} seconds"),
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn transcript(home: &Path, target: &ClaudeSessionTarget, lines: &[Value]) {
        let id = crate::claude_session_id(&target.cwd, target.managed_name.as_deref());
        let path = session_jsonl_path(home, &target.cwd, &id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let body: Vec<String> = lines.iter().map(Value::to_string).collect();
        std::fs::write(path, body.join("\n") + "\n").unwrap();
    }

    #[test]
    fn a_message_queued_behind_a_busy_turn_counts_as_received() {
        let home = tempfile::tempdir().unwrap();
        let paths = super::super::ClaudePaths::new(home.path(), home.path().join("cache"));
        let target = ClaudeSessionTarget {
            generation: 0,
            slug: "manager".into(),
            cwd: home.path().join("repo"),
            managed_name: Some("manager".into()),
        };
        let since = parse_timestamp_ms("2026-10-29T20:48:00.000Z").unwrap();
        transcript(
            home.path(),
            &target,
            &[
                serde_json::json!({"type": "queue-operation", "operation": "enqueue",
                    "timestamp": "2026-10-29T20:47:00.000Z", "content": "[a] old note"}),
                serde_json::json!({"type": "queue-operation", "operation": "remove",
                    "timestamp": "2026-10-29T20:48:20.000Z", "content": "[a] removed note"}),
                serde_json::json!({"type": "queue-operation", "operation": "enqueue",
                    "timestamp": "2026-10-29T20:48:05.000Z", "content": "[a]  peer1 needs\nsigning in"}),
            ],
        );

        assert!(transcript_has_prompt(
            &paths,
            &target,
            None,
            "[a] peer1 needs signing in",
            since
        ));
        assert!(!transcript_has_prompt(
            &paths,
            &target,
            None,
            "[a] old note",
            since
        ));
        assert!(!transcript_has_prompt(
            &paths,
            &target,
            None,
            "[a] removed note",
            since
        ));
    }

    #[test]
    fn a_slash_command_is_confirmed_by_its_tagged_user_turn() {
        let home = tempfile::tempdir().unwrap();
        let paths = super::super::ClaudePaths::new(home.path(), home.path().join("cache"));
        let target = ClaudeSessionTarget {
            generation: 0,
            slug: "task".into(),
            cwd: home.path().join("repo"),
            managed_name: Some("task".into()),
        };
        let since = parse_timestamp_ms("2026-11-23T17:10:00.000Z").unwrap();
        transcript(
            home.path(),
            &target,
            &[
                serde_json::json!({"type": "user", "timestamp": "2026-11-23T17:10:11.903Z",
                "message": {"role": "user", "content":
                    "<command-message>start</command-message>\n<command-name>/start</command-name>"}}),
            ],
        );

        assert!(transcript_has_prompt(
            &paths, &target, None, "/start", since
        ));
        assert!(!transcript_has_prompt(
            &paths, &target, None, "/babysit", since
        ));
    }

    /// A terminal send is a paste, recorded inside a tag as Claude Code
    /// 2.1.339 wrote these two records: a user turn, and a queue entry for a
    /// busy session.
    #[test]
    fn a_pasted_message_is_confirmed_inside_its_tag() {
        let home = tempfile::tempdir().unwrap();
        let paths = super::super::ClaudePaths::new(home.path(), home.path().join("cache"));
        let target = ClaudeSessionTarget {
            generation: 0,
            slug: "task".into(),
            cwd: home.path().join("repo"),
            managed_name: Some("task".into()),
        };
        let since = parse_timestamp_ms("2026-12-08T01:30:00.000Z").unwrap();
        let long = format!(
            "This branch has merged and owes a post-merge check.\n{}",
            "Run each step and record what you saw. ".repeat(12)
        );
        let queued = format!(
            "[manager] The review has landed. {}",
            "Address it. ".repeat(20)
        );
        transcript(
            home.path(),
            &target,
            &[
                serde_json::json!({"type": "user", "timestamp": "2026-12-08T01:30:04.640Z",
                "message": {"role": "user", "content":
                    format!("\n\n<pasted_content id=\"a42f\">\n{long}\n</pasted_content id=\"a42f\">\n")}}),
                serde_json::json!({"type": "queue-operation", "operation": "enqueue",
                "timestamp": "2026-12-08T01:58:48.657Z",
                "content": format!("<pasted_content id=\"fe91\">\n{queued}\n</pasted_content id=\"fe91\">")}),
            ],
        );
        assert!(long.len() > 160 && queued.len() > 160);
        assert!(transcript_has_prompt(&paths, &target, None, &long, since));
        assert!(transcript_has_prompt(&paths, &target, None, &queued, since));
        assert!(!transcript_has_prompt(
            &paths,
            &target,
            None,
            "This branch has merged and owes nothing.",
            since
        ));
        assert_eq!(pasted("typed, no paste"), None);
    }

    /// The paste follows what was already typed in the session's input box,
    /// and a message that only mentions the tag is still its own text.
    #[test]
    fn a_paste_after_a_draft_and_a_message_naming_the_tag_are_both_confirmed() {
        let home = tempfile::tempdir().unwrap();
        let paths = super::super::ClaudePaths::new(home.path(), home.path().join("cache"));
        let target = ClaudeSessionTarget {
            generation: 0,
            slug: "task".into(),
            cwd: home.path().join("repo"),
            managed_name: Some("task".into()),
        };
        let since = parse_timestamp_ms("2026-12-08T01:30:00.000Z").unwrap();
        let sent = format!("[manager] Rebase onto main. {}", "Then push. ".repeat(20));
        let naming = format!(
            "Messages now arrive inside <pasted_content id=\"x\"> tags. {}",
            "Read them as before. ".repeat(10)
        );
        transcript(
            home.path(),
            &target,
            &[
                serde_json::json!({"type": "user", "timestamp": "2026-12-08T01:30:04.640Z",
                "message": {"role": "user", "content":
                    format!("a half-typed thought about the migration and its order\n\n<pasted_content id=\"a42f\">\n{sent}\n</pasted_content id=\"a42f\">\n")}}),
                serde_json::json!({"type": "user", "timestamp": "2026-12-08T01:31:04.640Z",
                "message": {"role": "user", "content": naming.clone()}}),
            ],
        );
        assert!(sent.len() > 160 && naming.len() > 160);
        assert!(transcript_has_prompt(&paths, &target, None, &sent, since));
        assert!(transcript_has_prompt(&paths, &target, None, &naming, since));
    }

    #[cfg(unix)]
    #[test]
    fn confirmation_reads_the_transcript_of_the_resolved_cwd() {
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().canonicalize().unwrap();
        let paths = super::super::ClaudePaths::new(&home_path, home_path.join("cache"));
        let real = home_path.join("repo");
        std::fs::create_dir_all(&real).unwrap();
        let link = home_path.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let resolved = ClaudeSessionTarget {
            generation: 0,
            slug: "repo".into(),
            cwd: real,
            managed_name: None,
        };
        // Claude runs in, and names its project directory after, the path
        // `find` and the spawn resolve.
        transcript(
            &home_path,
            &resolved,
            &[
                serde_json::json!({"type": "queue-operation", "operation": "enqueue",
                "timestamp": "2026-10-29T20:48:05.000Z", "content": "[a] note"}),
            ],
        );
        let through_link = ClaudeSessionTarget {
            cwd: link,
            ..resolved
        };
        let since = parse_timestamp_ms("2026-10-29T20:48:00.000Z").unwrap();
        assert!(transcript_has_prompt(
            &paths,
            &through_link,
            None,
            "[a] note",
            since
        ));
    }

    /// A registry entry for this test process, so the pid is alive.
    fn register(home: &Path, target: &ClaudeSessionTarget, status: &str) -> std::path::PathBuf {
        let dir = home.join(".claude/sessions");
        std::fs::create_dir_all(&dir).unwrap();
        let cwd = target.cwd.canonicalize().unwrap();
        let id = crate::claude_session_id(&cwd, target.managed_name.as_deref());
        let file = dir.join(format!("{}.json", std::process::id()));
        let entry = serde_json::json!({"pid": std::process::id(), "sessionId": id,
            "cwd": cwd, "name": "repo~review", "status": status, "waitingFor": "permission",
            "startedAt": 1, "updatedAt": 2});
        std::fs::write(&file, entry.to_string()).unwrap();
        file
    }

    #[tokio::test]
    async fn a_session_that_exits_while_a_send_waits_on_a_human_fails_the_send() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let cwd = tmp.path().join("repo");
        std::fs::create_dir_all(&cwd).unwrap();
        let paths = super::super::ClaudePaths::new(&home, tmp.path().join("cache"));
        let tmux = wt_tmux::TmuxClient::new(
            wt_platform::process::ProcessRunner::default(),
            wt_tmux::TmuxServer::at(tmp.path().join("tmux.sock")).with_config_file("/dev/null"),
        );
        let sessions =
            ClaudeSessionManager::new(super::super::ClaudeHarness::new(paths.clone()), tmux);
        let messenger = ClaudeMessenger::new(sessions, ClaudeInjector::new(&paths.cache_dir));
        let target = ClaudeSessionTarget {
            generation: 0,
            slug: "repo".into(),
            cwd,
            managed_name: Some("review".into()),
        };
        let entry = register(&home, &target, "waiting");
        let cancel = CancellationToken::new();
        let send = messenger.send_with_sender(&target, "hello", None, &cancel);
        let exit = async {
            tokio::time::sleep(Duration::from_millis(600)).await;
            std::fs::remove_file(&entry).unwrap();
        };
        let (outcome, ()) = tokio::join!(tokio::time::timeout(Duration::from_secs(10), send), exit);
        let outcome = outcome
            .expect("send still waits after its session exited")
            .unwrap();
        assert!(
            matches!(&outcome, ClaudeMessageOutcome::Failed { reason, maybe_submitted: false }
                if reason.contains("exited")),
            "{outcome:?}"
        );
        // The send lock is free again for the next sender.
        SessionLock::acquire(
            &paths.lock_dir,
            "__claude_send__repo~review",
            Duration::from_millis(200),
            &cancel,
        )
        .await
        .unwrap();
    }

    fn isolated_tmux(tmp: &Path) -> wt_tmux::TmuxClient {
        wt_tmux::TmuxClient::new(
            wt_platform::process::ProcessRunner::default(),
            wt_tmux::TmuxServer::at(tmp.join("tmux.sock"))
                .with_cwd(tmp)
                .with_config_file("/dev/null"),
        )
    }

    /// A session that cannot be brought up fails the send as not submitted.
    /// An error would read as "may have been submitted" to every caller, and
    /// a wake would be marked told and never sent again.
    #[tokio::test]
    async fn a_send_that_cannot_start_its_session_is_reported_as_not_submitted() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = tmp.path().join("repo");
        std::fs::create_dir_all(&cwd).unwrap();
        let paths =
            super::super::ClaudePaths::new(tmp.path().join("home"), tmp.path().join("cache"));
        let tmux = isolated_tmux(tmp.path());
        let cancel = CancellationToken::new();
        // The slot's name is held by a session recorded as another slot's.
        tmux.create_session_with_options(
            &wt_tmux::CreateSession {
                name: "repo~review".into(),
                cwd: cwd.clone(),
                command: vec!["/bin/sleep".into(), "30".into()],
                width: None,
                height: None,
            },
            &[("@wt-harness-session-id", "another-thread")],
            &cancel,
        )
        .await
        .unwrap();
        let sessions = ClaudeSessionManager::new(
            super::super::ClaudeHarness::new(paths.clone()),
            tmux.clone(),
        )
        .with_start_timeout(Duration::from_millis(300));
        let messenger = ClaudeMessenger::new(sessions, ClaudeInjector::new(&paths.cache_dir));
        let target = ClaudeSessionTarget {
            generation: 0,
            slug: "repo".into(),
            cwd,
            managed_name: Some("review".into()),
        };
        let outcome = messenger
            .send_with_sender(&target, "hello", None, &cancel)
            .await;
        let _ = tmux.kill_server(&cancel).await;
        let outcome = outcome.expect("a start failure surfaced as an error");
        assert!(
            matches!(&outcome, ClaudeMessageOutcome::Failed { reason, maybe_submitted: false }
                if reason.contains("left running")),
            "{outcome:?}"
        );
    }

    /// The human limit is the person's time, not the cold start's: a session
    /// that takes longer than the limit to start and comes up waiting is
    /// still given the whole limit.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_human_limit_starts_once_the_session_is_up() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let cwd = tmp.path().join("repo");
        let bin = tmp.path().join("bin");
        for dir in [&cwd, &bin, &home.join(".claude/sessions")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        // Registers a second after it starts, already waiting on a person.
        let fake = bin.join("claude");
        std::fs::write(
            &fake,
            r##"#!/bin/sh
id=
name=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --session-id|--resume) id="$2"; shift 2 ;;
    --name) name="$2"; shift 2 ;;
    *) shift ;;
  esac
done
/bin/sleep 1
printf '{"pid":%s,"sessionId":"%s","cwd":"%s","name":"%s","status":"waiting","waitingFor":"permission","startedAt":1,"updatedAt":2}\n' "$$" "$id" "$PWD" "$name" > "$HOME/.claude/sessions/$$.json.tmp"
mv "$HOME/.claude/sessions/$$.json.tmp" "$HOME/.claude/sessions/$$.json"
exec /bin/sleep 30
"##,
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();
        let paths = super::super::ClaudePaths::new(&home, tmp.path().join("cache"));
        let tmux = isolated_tmux(tmp.path());
        let sessions = ClaudeSessionManager::new(
            super::super::ClaudeHarness::new(paths.clone()),
            tmux.clone(),
        )
        .with_spawn_path(format!("{}:/usr/bin:/bin", bin.display()));
        let limit = Duration::from_millis(700);
        let messenger = ClaudeMessenger::new(sessions, ClaudeInjector::new(&paths.cache_dir))
            .with_turn_limits(limit, Duration::from_secs(30));
        let target = ClaudeSessionTarget {
            generation: 0,
            slug: "repo".into(),
            cwd,
            managed_name: Some("review".into()),
        };
        let cancel = CancellationToken::new();
        let outcome = messenger
            .send_with_sender(&target, "hello", None, &cancel)
            .await;
        let registered = std::fs::read_dir(home.join(".claude/sessions"))
            .unwrap()
            .flatten()
            .find_map(|entry| entry.metadata().ok()?.modified().ok());
        let waited = registered.and_then(|at| at.elapsed().ok());
        let _ = tmux.kill_server(&cancel).await;
        let outcome = outcome.unwrap();
        assert!(
            matches!(&outcome, ClaudeMessageOutcome::Failed { reason, maybe_submitted: false }
                if reason.contains("waiting on a human (permission)")),
            "{outcome:?}"
        );
        let waited = waited.expect("the fake Claude never registered");
        assert!(waited >= limit, "the person was given only {waited:?}");
    }

    #[tokio::test]
    async fn a_limited_turn_ends_unsent_while_the_session_or_its_queue_waits_on_a_person() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let cwd = tmp.path().join("repo");
        std::fs::create_dir_all(&cwd).unwrap();
        let paths = super::super::ClaudePaths::new(&home, tmp.path().join("cache"));
        let tmux = wt_tmux::TmuxClient::new(
            wt_platform::process::ProcessRunner::default(),
            wt_tmux::TmuxServer::at(tmp.path().join("tmux.sock")).with_config_file("/dev/null"),
        );
        let sessions =
            ClaudeSessionManager::new(super::super::ClaudeHarness::new(paths.clone()), tmux);
        let messenger = ClaudeMessenger::new(sessions, ClaudeInjector::new(&paths.cache_dir))
            .with_turn_limits(Duration::from_millis(400), Duration::from_millis(1500));
        let target = ClaudeSessionTarget {
            generation: 0,
            slug: "repo".into(),
            cwd,
            managed_name: Some("review".into()),
        };
        // The registered session stays alive and waiting for the whole send.
        register(&home, &target, "waiting");
        let cancel = CancellationToken::new();
        let waiting = tokio::time::timeout(
            Duration::from_secs(10),
            messenger.send_with_sender(&target, "hello", None, &cancel),
        )
        .await
        .expect("a limited send outlived its turn")
        .unwrap();
        assert!(
            matches!(&waiting, ClaudeMessageOutcome::Failed { reason, maybe_submitted: false }
                if reason.contains("waiting on a human") && reason.contains("Nothing was sent")),
            "{waiting:?}"
        );
        // Queued behind another sender while the session waits on a person,
        // the person is still the reason.
        let held = SessionLock::acquire(
            &paths.lock_dir,
            "__claude_send__repo~review",
            Duration::from_millis(200),
            &cancel,
        )
        .await
        .unwrap();
        let queued = tokio::time::timeout(
            Duration::from_secs(10),
            messenger.send_with_sender(&target, "hello", None, &cancel),
        )
        .await
        .expect("a limited send outlived its turn")
        .unwrap();
        assert!(
            matches!(&queued, ClaudeMessageOutcome::Failed { reason, maybe_submitted: false }
                if reason.contains("waiting on a human (permission)")
                    && reason.contains("Nothing was sent")),
            "{queued:?}"
        );
        // A holder that is delivering to a session nobody is blocking is
        // waited for past the human limit and never blamed on a person.
        register(&home, &target, "idle");
        let started = tokio::time::Instant::now();
        let delivering = tokio::time::timeout(
            Duration::from_secs(10),
            messenger.send_with_sender(&target, "hello", None, &cancel),
        )
        .await
        .expect("a limited send outlived its queue")
        .unwrap();
        drop(held);
        assert!(started.elapsed() >= Duration::from_millis(1500));
        assert!(
            matches!(&delivering, ClaudeMessageOutcome::Failed { reason, maybe_submitted: false }
                if reason.contains("still being delivered") && !reason.contains("human")),
            "{delivering:?}"
        );
    }
}
