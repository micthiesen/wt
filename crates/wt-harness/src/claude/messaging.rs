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
    plugin::{InboxLiveness, InboxMessage, InboxResult},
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
/// How much of the transcript's end a confirmation reads. `since_ms` bounds
/// the match, so this only has to outlast what a busy session writes after the
/// prompt: 64 KiB lost one to a single large tool result within 124 ms.
const CONFIRM_TAIL_BYTES: u64 = 16 * 1024 * 1024;
/// How long wt's mod has to take a message before wt takes it back. The
/// mod looks every 250 ms; this covers a session busy enough to delay it.
const MOD_CLAIM_MAX: Duration = Duration::from_secs(3);
const MOD_POLL: Duration = Duration::from_millis(50);
/// How long after a session's process starts wt waits for its mod to check
/// in. Claude Code registers the process before it loads mods, so a send
/// right after a start (a new worktree's first prompt) would otherwise find
/// no mod and type the message into the terminal.
const MOD_CHECK_IN_MAX: Duration = Duration::from_secs(15);
const MOD_CHECK_IN_POLL: Duration = Duration::from_millis(100);
const MOD_CANNOT_STEER: &str =
    "this session's wt mod predates steering; sessions wt starts from now on can steer";

enum ModAttempt {
    Sent {
        delivered: Option<bool>,
        /// Why a message asked to steer was queued instead.
        unsteered: Option<String>,
    },
    /// Nothing reached the session by the mod; the next route may send it.
    Skipped(ClaudeModSkip),
    /// Provably not sent, and no route should try now (cancelled).
    Unsent(String),
    /// The mod may have submitted it: never send it again.
    Ambiguous(String),
}

/// How a send's wait for the mod to check in went, logged so
/// `MOD_CHECK_IN_MAX` can be tuned from what sessions actually take.
#[derive(Clone, Copy, Default)]
struct ModCheckIn {
    /// The session process's age when the wait began.
    session_age: Duration,
    waited: Duration,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClaudeMessageTransport {
    /// wt's Claude Code mod submitted it from the session's inbox.
    Mod,
    Inspector,
    Terminal,
}

/// Why a send did not go through wt's Claude Code mod. In every case
/// nothing reached the session by that route, so the next route took it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClaudeModSkipKind {
    /// `WT_INSPECT=off` forces the terminal route.
    Disabled,
    /// The session has no running mod: started before wt shipped it, by an
    /// older Claude Code, or with mods blocked by managed settings.
    NotLoaded,
    /// The launch left the mod out; the reason says why.
    LeftOut,
    /// Text that begins with `/` but is not a command: Claude Code's mod
    /// API refuses to submit it as a prompt.
    SlashText,
    /// The mod did not take the message in time, and wt took it back.
    Unclaimed,
    /// Claude Code refused it after a Stop (Esc) until someone types.
    Dropped,
    /// The mod declined it (no such command in that session).
    Refused,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClaudeModSkip {
    pub kind: ClaudeModSkipKind,
    pub reason: String,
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
        /// Why wt's mod did not deliver it, when another route did.
        mod_skip: Option<ClaudeModSkip>,
        /// Why a message sent to steer was queued behind the running turn
        /// instead; `None` when it steered or was not asked to.
        unsteered: Option<String>,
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
    claim_wait: Duration,
    confirm_wait: Duration,
    persons_words: bool,
}

impl ClaudeMessenger {
    pub fn new(sessions: ClaudeSessionManager, injector: ClaudeInjector) -> Self {
        Self {
            sessions,
            injector,
            human_wait: SEND_TURN_MAX,
            queue_wait: SEND_TURN_MAX,
            claim_wait: MOD_CLAIM_MAX,
            confirm_wait: CONFIRM_MAX,
            persons_words: false,
        }
    }

    /// What this sends is what a person wrote, so the prompt hook treats it
    /// as typed: a link in it is one they shared. They also see what became of
    /// it, so the mod does not submit it again after a Stop.
    pub fn with_persons_words(mut self) -> Self {
        self.persons_words = true;
        self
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

    /// Serialize, cold-start if needed, prefer wt's mod, then Inspector
    /// submission, and use guarded literal terminal paste only when neither
    /// may have reached Claude. `text` is sent as rendered; nothing is added
    /// to it here. `steer` asks for the running turn rather than the queue
    /// behind it; only wt's mod can do that, and every other route queues.
    pub async fn send(
        &self,
        target: &ClaudeSessionTarget,
        text: &str,
        steer: bool,
        cancel: &CancellationToken,
    ) -> Result<ClaudeMessageOutcome, ClaudeSessionManagerError> {
        let unsteered =
            || steer.then(|| "only wt's mod can deliver into a running Claude turn".to_owned());
        if text.trim().is_empty() {
            return Ok(ClaudeMessageOutcome::Failed {
                reason: "message is empty".into(),
                maybe_submitted: false,
            });
        }
        if !self.persons_words {
            // So the hook command knows this prompt is wt's, not a person's.
            super::hooks::mark_sent(
                &super::hooks::sent_dir(&self.sessions.paths().cache_dir),
                text,
            );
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
        let (session, cold_started) = match self.sessions.ensure(target, cancel).await {
            Ok(ensured) => ensured,
            Err(error) => return Ok(unsent(error)),
        };
        // A process resumed in the last two minutes may stop on Claude Code's
        // resume-from-summary dialog, and this message would only queue
        // behind it: answer it while this send waits, whoever started it.
        self.sessions
            .watch_resume_prompt(&tmux_name, session.started_at);
        // The person's time starts once there is a session to wait on: a
        // cold start is not time they were given.
        let turn_ends = tokio::time::Instant::now() + self.human_wait;

        let mut snapshot = Some(session.clone());
        let mut require_ready = session.status == RegistryStatus::Waiting;
        let forced_terminal =
            std::env::var("WT_INSPECT").is_ok_and(|v| v.eq_ignore_ascii_case("off"));
        if forced_terminal {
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
            return Ok(
                match self
                    .terminal_send(target, &tmux_name, text, cold_started, cancel)
                    .await?
                {
                    TerminalOutcome::Sent { delivered, resent } => ClaudeMessageOutcome::Sent {
                        transport: ClaudeMessageTransport::Terminal,
                        cold_started,
                        delivered,
                        resent,
                        fallback: Some(ClaudeInjectFailureKind::Failed),
                        fallback_reason: Some("WT_INSPECT=off disables prompt delivery".into()),
                        mod_skip: Some(ClaudeModSkip {
                            kind: ClaudeModSkipKind::Disabled,
                            reason: "WT_INSPECT=off forces the terminal route".into(),
                        }),
                        unsteered: unsteered(),
                    },
                    TerminalOutcome::Failed {
                        reason,
                        maybe_submitted,
                    } => ClaudeMessageOutcome::Failed {
                        reason,
                        maybe_submitted,
                    },
                },
            );
        }
        let mut mod_skip = None;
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
            let idle_at_submit = snapshot
                .as_ref()
                .is_some_and(|s| s.status == RegistryStatus::Idle);
            // The mod first. Once a dialog has been waited out it is not
            // tried again: a skip says why, and nothing it skipped was sent.
            if mod_skip.is_none() {
                let mut check_in = None;
                let attempt = self
                    .mod_send(
                        target,
                        &tmux_name,
                        text,
                        steer,
                        snapshot.as_ref(),
                        idle_at_submit,
                        &mut check_in,
                        cancel,
                    )
                    .await;
                let ModCheckIn {
                    session_age,
                    waited,
                } = check_in.unwrap_or_default();
                let (used_mod, skip_kind, skip_reason) = match &attempt {
                    ModAttempt::Sent { .. } => (true, None, ""),
                    ModAttempt::Skipped(skip) => (false, Some(skip.kind), skip.reason.as_str()),
                    ModAttempt::Unsent(_) | ModAttempt::Ambiguous(_) => (false, None, ""),
                };
                tracing::info!(
                    session = %tmux_name,
                    used_mod,
                    check_in_wait_ms = waited.as_millis() as u64,
                    session_age_ms = session_age.as_millis() as u64,
                    checked_in = check_in.is_some(),
                    skip = ?skip_kind,
                    reason = skip_reason,
                    "Claude send tried wt's mod"
                );
                match attempt {
                    ModAttempt::Sent {
                        delivered,
                        unsteered,
                    } => {
                        return Ok(ClaudeMessageOutcome::Sent {
                            transport: ClaudeMessageTransport::Mod,
                            cold_started,
                            delivered,
                            resent: false,
                            fallback: None,
                            fallback_reason: None,
                            mod_skip: None,
                            unsteered,
                        });
                    }
                    ModAttempt::Ambiguous(reason) => {
                        return Ok(ClaudeMessageOutcome::Failed {
                            reason: format!(
                                "{reason}; message was not confirmed in the transcript. Resend only if it is still missing because a duplicate is possible."
                            ),
                            maybe_submitted: true,
                        });
                    }
                    ModAttempt::Unsent(reason) => {
                        return Ok(ClaudeMessageOutcome::Failed {
                            reason,
                            maybe_submitted: false,
                        });
                    }
                    ModAttempt::Skipped(skip) => mod_skip = Some(skip),
                }
            }
            let since_ms = now_ms();
            let outcome = self
                .injector
                .deliver(
                    &tmux_name,
                    text,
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
            match outcome {
                ClaudeInjectOutcome::Submitted { .. } => {
                    let delivered = self
                        .confirm(target, text, since_ms, idle_at_submit, cancel)
                        .await;
                    return Ok(ClaudeMessageOutcome::Sent {
                        transport: ClaudeMessageTransport::Inspector,
                        cold_started,
                        delivered,
                        resent: false,
                        fallback: None,
                        fallback_reason: None,
                        mod_skip,
                        unsteered: unsteered(),
                    });
                }
                ClaudeInjectOutcome::Failed {
                    kind: ClaudeInjectFailureKind::SubmittedUnknown,
                    reason,
                } => {
                    if self.confirm(target, text, since_ms, true, cancel).await == Some(true) {
                        return Ok(ClaudeMessageOutcome::Sent {
                            transport: ClaudeMessageTransport::Inspector,
                            cold_started,
                            delivered: Some(true),
                            resent: false,
                            fallback: None,
                            fallback_reason: None,
                            mod_skip,
                            unsteered: unsteered(),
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
                        .terminal_send(target, &tmux_name, text, cold_started, cancel)
                        .await?;
                    return Ok(match delivered {
                        TerminalOutcome::Sent { delivered, resent } => ClaudeMessageOutcome::Sent {
                            transport: ClaudeMessageTransport::Terminal,
                            cold_started,
                            delivered,
                            resent,
                            fallback: Some(kind),
                            fallback_reason: Some(reason),
                            mod_skip,
                            unsteered: unsteered(),
                        },
                        TerminalOutcome::Failed {
                            reason: terminal_reason,
                            maybe_submitted,
                        } => ClaudeMessageOutcome::Failed {
                            reason: match &mod_skip {
                                Some(skip) => format!(
                                    "wt's mod did not take it ({}); Inspector unavailable ({reason}); terminal fallback failed: {terminal_reason}",
                                    skip.reason
                                ),
                                None => format!(
                                    "Inspector unavailable ({reason}); terminal fallback failed: {terminal_reason}"
                                ),
                            },
                            maybe_submitted,
                        },
                    });
                }
            }
        }
    }

    /// Hand the message to wt's Claude Code mod through the session's inbox
    /// (see `plugin`). A message the mod has not claimed within
    /// `MOD_CLAIM_MAX` is withdrawn, and only a successful withdrawal lets
    /// another route send it. Once claimed, it is the mod's: no other route
    /// sends it, and without a result it is confirmed against the
    /// transcript, as an unacknowledged Inspector submit is. `check_in` is
    /// set once the wait for the mod to check in has ended.
    #[allow(clippy::too_many_arguments)]
    async fn mod_send(
        &self,
        target: &ClaudeSessionTarget,
        name: &str,
        text: &str,
        steer: bool,
        session: Option<&super::ClaudeSessionInfo>,
        idle: bool,
        check_in: &mut Option<ModCheckIn>,
        cancel: &CancellationToken,
    ) -> ModAttempt {
        let skip = |kind, reason: String| ModAttempt::Skipped(ClaudeModSkip { kind, reason });
        let message = match text.strip_prefix('/') {
            Some(_) if is_command(text) => {
                let (command, args) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
                InboxMessage::Command {
                    name: command.trim_start_matches('/').to_owned(),
                    args: args.trim().to_owned(),
                }
            }
            Some(_) => {
                return skip(
                    ClaudeModSkipKind::SlashText,
                    "Claude Code's mod API does not submit text that begins with / unless it names a command".into(),
                );
            }
            None => InboxMessage::Prompt(text.to_owned()),
        };
        let Some(session) = session else {
            return skip(
                ClaudeModSkipKind::NotLoaded,
                "the session is not registered with Claude Code".into(),
            );
        };
        let dir = super::plugin::inbox_dir(&self.sessions.paths().cache_dir, name);
        if let Err(error) = super::plugin::prepare_inbox(&dir) {
            return skip(
                ClaudeModSkipKind::NotLoaded,
                format!("the session's inbox could not be prepared ({error})"),
            );
        }
        let waiting_since = (tokio::time::Instant::now(), now_ms());
        let Some(liveness) =
            await_mod_check_in(&dir, session.started_at, MOD_CHECK_IN_MAX, cancel).await
        else {
            return ModAttempt::Unsent("cancelled before wt's mod took the message".into());
        };
        *check_in = Some(ModCheckIn {
            session_age: Duration::from_millis(
                u64::try_from(waiting_since.1.saturating_sub(session.started_at)).unwrap_or(0),
            ),
            waited: waiting_since.0.elapsed(),
        });
        match liveness {
            InboxLiveness::Live => {}
            InboxLiveness::Disabled(reason) => return skip(ClaudeModSkipKind::LeftOut, reason),
            InboxLiveness::NotLoaded(reason) => return skip(ClaudeModSkipKind::NotLoaded, reason),
        }
        let (message, unsteered) = match message {
            _ if !steer => (message, None),
            InboxMessage::Prompt(text) if super::plugin::inbox_steers(&dir) => {
                (InboxMessage::Steer(text), None)
            }
            InboxMessage::Prompt(text) => (
                InboxMessage::Prompt(text),
                Some(MOD_CANNOT_STEER.to_owned()),
            ),
            command => (
                command,
                Some("a slash command runs as its own turn".to_owned()),
            ),
        };
        let steered = matches!(message, InboxMessage::Steer(_));
        let since_ms = now_ms();
        let post = if self.persons_words {
            super::plugin::post_unheld
        } else {
            super::plugin::post
        };
        let posted = match post(&dir, &message) {
            Ok(posted) => posted,
            Err(error) => {
                return skip(
                    ClaudeModSkipKind::NotLoaded,
                    format!("the message could not be written to the session's inbox ({error})"),
                );
            }
        };
        let claim_by = tokio::time::Instant::now() + self.claim_wait;
        while !posted.claimed() && tokio::time::Instant::now() < claim_by {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return match posted.withdraw() {
                        Ok(true) => ModAttempt::Unsent("cancelled before wt's mod took the message".into()),
                        _ => ModAttempt::Ambiguous("cancelled after wt's mod may have taken the message".into()),
                    };
                }
                _ = tokio::time::sleep(MOD_POLL) => {}
            }
        }
        if !posted.claimed() {
            match posted.withdraw() {
                Ok(true) => {
                    return skip(
                        ClaudeModSkipKind::Unclaimed,
                        format!(
                            "wt's mod did not take the message within {}s, so wt took it back",
                            self.claim_wait.as_secs()
                        ),
                    );
                }
                Ok(false) => {}
                Err(error) => {
                    return ModAttempt::Ambiguous(format!(
                        "wt could not take back a message wt's mod had not yet taken ({error}), so the mod may still submit it"
                    ));
                }
            }
        }
        let attempt = self
            .mod_outcome(target, &posted, text, since_ms, idle, steered, cancel)
            .await;
        posted.finish();
        match attempt {
            ModAttempt::Sent { delivered, .. } => ModAttempt::Sent {
                delivered,
                unsteered,
            },
            other => other,
        }
    }

    /// Wait for the mod's result on a claimed message, or for the
    /// transcript to show it arrived. A busy session records the prompt as
    /// queued at once, but the mod's submit resolves only when its turn
    /// starts, so the transcript usually answers first. A steered prompt's
    /// submit resolves when the running turn takes it in, once the tool
    /// calls under way end, which can be minutes: claimed and not yet
    /// answered is then the expected state, reported as submitted.
    #[allow(clippy::too_many_arguments)]
    async fn mod_outcome(
        &self,
        target: &ClaudeSessionTarget,
        posted: &super::plugin::Posted,
        text: &str,
        since_ms: i64,
        idle: bool,
        steered: bool,
        cancel: &CancellationToken,
    ) -> ModAttempt {
        let sent = |delivered| ModAttempt::Sent {
            delivered,
            unsteered: None,
        };
        let deadline = tokio::time::Instant::now() + self.confirm_wait;
        loop {
            match posted.result() {
                Some(InboxResult::Submitted) => {
                    return sent(self.confirm(target, text, since_ms, idle, cancel).await);
                }
                Some(InboxResult::Dropped(reason)) => {
                    return ModAttempt::Skipped(ClaudeModSkip {
                        kind: ClaudeModSkipKind::Dropped,
                        reason: format!("Claude Code did not take it from wt's mod: {reason}"),
                    });
                }
                Some(InboxResult::Refused(reason)) => {
                    return ModAttempt::Skipped(ClaudeModSkip {
                        kind: ClaudeModSkipKind::Refused,
                        reason: format!("wt's mod did not submit it: {reason}"),
                    });
                }
                Some(InboxResult::Error(reason)) => {
                    return if self.confirm(target, text, since_ms, true, cancel).await == Some(true)
                    {
                        sent(Some(true))
                    } else {
                        ModAttempt::Ambiguous(format!("wt's mod reported an error ({reason})"))
                    };
                }
                Some(InboxResult::Settings(_)) => {
                    return ModAttempt::Ambiguous(
                        "wt's mod answered a prompt as a settings read".into(),
                    );
                }
                None => {}
            }
            if self.recorded(target, text, since_ms).await {
                return sent(Some(true));
            }
            if tokio::time::Instant::now() >= deadline {
                if steered {
                    return sent(None);
                }
                return ModAttempt::Ambiguous(
                    "wt's mod took the message but reported no result".into(),
                );
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return ModAttempt::Ambiguous("cancelled after wt's mod took the message".into());
                }
                _ = tokio::time::sleep(CONFIRM_POLL) => {}
            }
        }
    }

    /// One transcript check, off the async workers.
    async fn recorded(&self, target: &ClaudeSessionTarget, text: &str, since_ms: i64) -> bool {
        let live_id = self
            .sessions
            .find(target)
            .ok()
            .flatten()
            .map(|session| session.session_id);
        let (paths, target, text) = (
            self.sessions.paths().clone(),
            target.clone(),
            text.to_owned(),
        );
        tokio::task::spawn_blocking(move || {
            transcript_has_prompt(&paths, &target, live_id.as_deref(), &text, since_ms)
        })
        .await
        .unwrap_or(false)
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

    /// Type the message into the pane, which can disturb a half-typed draft.
    /// Stashing the draft first (Ctrl+S) is not safe: a captured pane does not
    /// tell a draft from placeholder text, the one stash slot may hold the
    /// person's own, and on an empty box the key restores that stash into it.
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
        let deadline = tokio::time::Instant::now() + self.confirm_wait;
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
                return if idle && !is_command(text) {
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
        .filter(|token| token.starts_with('/') && is_command(text))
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

/// The prompt text a record proves Claude received: a user turn, a message
/// queued while the session was busy, or one a running turn took in.
/// Claude records the queue entry at once but writes the user turn only
/// when the turn takes it, which can be long after confirmation gives up;
/// a prompt that enters a running turn is recorded as a `queued_command`
/// attachment rather than a user turn.
fn received_prompt(entry: &Value) -> Option<String> {
    match entry.get("type").and_then(Value::as_str)? {
        "user" => user_body(entry),
        "attachment"
            if entry.pointer("/attachment/type").and_then(Value::as_str)
                == Some("queued_command") =>
        {
            body_text(entry.pointer("/attachment/prompt")?)
        }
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
/// pane arrives as a bracketed paste, and Claude Code records one longer
/// than 800 characters or 3 lines as
/// `<pasted_content id="a42f">`, the text, and a closing tag, after whatever
/// was already in the input box. The opening tag is not part of what was
/// sent, and with it in front a message longer than the compared prefix
/// never matched: every such send to an idle session was reported as not
/// observed. The record is compared as it stands too, so a message that
/// only mentions the tag still matches.
pub(super) fn pasted(body: &str) -> Option<&str> {
    let (_, tag) = body.split_once("<pasted_content")?;
    Some(tag.split_once('>')?.1)
}

fn user_body(entry: &Value) -> Option<String> {
    body_text(entry.pointer("/message/content")?)
}

/// A prompt's text: Claude Code writes it as a string or as content blocks.
fn body_text(body: &Value) -> Option<String> {
    match body {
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
/// Whether Claude may take `text` as a command rather than a prompt:
/// its mod API and transcript treat the two differently.
fn is_command(text: &str) -> bool {
    let token = text.split_whitespace().next().unwrap_or("");
    let Some(rest) = token.strip_prefix('/').or_else(|| token.strip_prefix('$')) else {
        return false;
    };
    !rest.is_empty()
        && rest
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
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

/// The inbox's liveness, waiting while the session's process is younger
/// than `window` and its mod has not checked in yet. `None` when cancelled;
/// nothing has been posted by then.
async fn await_mod_check_in(
    dir: &std::path::Path,
    started_at_ms: i64,
    window: Duration,
    cancel: &CancellationToken,
) -> Option<InboxLiveness> {
    let until_ms = started_at_ms.saturating_add(window.as_millis() as i64);
    loop {
        let now = now_ms();
        match super::plugin::inbox_liveness(dir, started_at_ms, now) {
            InboxLiveness::NotLoaded(_) if now < until_ms => {}
            liveness => return Some(liveness),
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return None,
            _ = tokio::time::sleep(MOD_CHECK_IN_POLL) => {}
        }
    }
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
            full_permissions: false,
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

    /// Claude Code records a prompt a running turn took in (a steered
    /// message, a peer's, a notification) as an attachment, not as a user
    /// turn.
    #[test]
    fn a_message_taken_into_a_running_turn_counts_as_received() {
        let home = tempfile::tempdir().unwrap();
        let paths = super::super::ClaudePaths::new(home.path(), home.path().join("cache"));
        let target = ClaudeSessionTarget {
            full_permissions: false,
            generation: 0,
            slug: "task".into(),
            cwd: home.path().join("repo"),
            managed_name: Some("task".into()),
        };
        let since = parse_timestamp_ms("2026-12-10T16:00:00.000Z").unwrap();
        transcript(
            home.path(),
            &target,
            &[
                serde_json::json!({"type": "attachment", "timestamp": "2026-12-10T16:00:03.000Z",
                "attachment": {"type": "queued_command", "commandMode": "prompt",
                    "prompt": "[manager] B4 already moved the schema; rebase before the migration"}}),
            ],
        );
        assert!(transcript_has_prompt(
            &paths,
            &target,
            None,
            "[manager] B4 already moved the schema; rebase before the migration",
            since
        ));
        assert!(!transcript_has_prompt(
            &paths,
            &target,
            None,
            "[manager] something else",
            since
        ));
    }

    #[test]
    fn a_slash_command_is_confirmed_by_its_tagged_user_turn() {
        let home = tempfile::tempdir().unwrap();
        let paths = super::super::ClaudePaths::new(home.path(), home.path().join("cache"));
        let target = ClaudeSessionTarget {
            full_permissions: false,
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
            full_permissions: false,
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
            full_permissions: false,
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
            full_permissions: false,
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
            full_permissions: false,
            generation: 0,
            slug: "repo".into(),
            cwd,
            managed_name: Some("review".into()),
        };
        let entry = register(&home, &target, "waiting");
        let cancel = CancellationToken::new();
        let send = messenger.send(&target, "hello", false, &cancel);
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
            full_permissions: false,
            generation: 0,
            slug: "repo".into(),
            cwd,
            managed_name: Some("review".into()),
        };
        let outcome = messenger.send(&target, "hello", false, &cancel).await;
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
            full_permissions: false,
            generation: 0,
            slug: "repo".into(),
            cwd,
            managed_name: Some("review".into()),
        };
        let cancel = CancellationToken::new();
        let outcome = messenger.send(&target, "hello", false, &cancel).await;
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
            full_permissions: false,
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
            messenger.send(&target, "hello", false, &cancel),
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
            messenger.send(&target, "hello", false, &cancel),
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
            messenger.send(&target, "hello", false, &cancel),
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

    /// A messenger for a registered, idle session in a private home whose
    /// inbox is `inbox`, with wt's mod shown as loaded.
    fn mod_fixture(
        tmp: &Path,
    ) -> (
        ClaudeMessenger,
        ClaudeSessionTarget,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        let home = tmp.join("home");
        let cwd = tmp.join("repo");
        std::fs::create_dir_all(&cwd).unwrap();
        let paths = super::super::ClaudePaths::new(&home, tmp.join("cache"));
        let sessions = ClaudeSessionManager::new(
            super::super::ClaudeHarness::new(paths.clone()),
            isolated_tmux(tmp),
        );
        let messenger = ClaudeMessenger::new(sessions, ClaudeInjector::new(&paths.cache_dir));
        let target = ClaudeSessionTarget {
            full_permissions: false,
            generation: 0,
            slug: "repo".into(),
            cwd,
            managed_name: Some("review".into()),
        };
        register(&home, &target, "idle");
        let inbox = super::super::plugin::inbox_dir(&paths.cache_dir, "repo~review");
        super::super::plugin::prepare_inbox(&inbox).unwrap();
        std::fs::write(inbox.join("ready"), r#"{"protocol":1}"#).unwrap();
        (messenger, target, home, inbox)
    }

    /// Plays wt's mod: claims each message, then answers with `result` and,
    /// when `record`, writes the prompt into the transcript as Claude Code
    /// would. Yields the text of each message it took.
    fn fake_mod(
        inbox: std::path::PathBuf,
        home: std::path::PathBuf,
        target: ClaudeSessionTarget,
        result: Option<&'static str>,
        record: bool,
    ) -> std::thread::JoinHandle<Vec<String>> {
        let taken = fake_mod_taking(inbox, home, target, result, record);
        std::thread::spawn(move || {
            taken
                .join()
                .unwrap()
                .iter()
                .map(|body| body["text"].as_str().unwrap_or_default().to_owned())
                .collect()
        })
    }

    /// [`fake_mod`], yielding each message whole.
    fn fake_mod_taking(
        inbox: std::path::PathBuf,
        home: std::path::PathBuf,
        target: ClaudeSessionTarget,
        result: Option<&'static str>,
        record: bool,
    ) -> std::thread::JoinHandle<Vec<Value>> {
        std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                let mut taken = Vec::new();
                for entry in std::fs::read_dir(inbox.join("new")).unwrap().flatten() {
                    let name = entry.file_name().into_string().unwrap();
                    let cur = inbox.join("cur").join(&name);
                    if std::fs::rename(entry.path(), &cur).is_err() {
                        continue;
                    }
                    let body: Value =
                        serde_json::from_str(&std::fs::read_to_string(&cur).unwrap()).unwrap();
                    let text = body["text"].as_str().unwrap_or_default().to_owned();
                    if record {
                        let cwd = target.cwd.canonicalize().unwrap();
                        let canonical = ClaudeSessionTarget {
                            cwd,
                            ..target.clone()
                        };
                        transcript(
                            &home,
                            &canonical,
                            &[serde_json::json!({"type": "user",
                                "timestamp": time::OffsetDateTime::now_utc()
                                    .format(&time::format_description::well_known::Rfc3339).unwrap(),
                                "message": {"role": "user", "content": text}})],
                        );
                    }
                    if let Some(result) = result {
                        let id = name.trim_end_matches(".json");
                        std::fs::write(inbox.join("cur").join(format!("{id}.result")), result)
                            .unwrap();
                    }
                    taken.push(body);
                }
                if !taken.is_empty() {
                    return taken;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Vec::new()
        })
    }

    #[tokio::test]
    async fn a_message_the_mod_submits_is_sent_by_the_mod() {
        let tmp = tempfile::tempdir().unwrap();
        let (messenger, target, home, inbox) = mod_fixture(tmp.path());
        let mod_side = fake_mod(
            inbox.clone(),
            home,
            target.clone(),
            Some(r#"{"submitted":true}"#),
            true,
        );
        let cancel = CancellationToken::new();
        let outcome = messenger
            .send(&target, "hello", false, &cancel)
            .await
            .unwrap();
        assert_eq!(mod_side.join().unwrap(), vec!["hello".to_owned()]);
        assert!(
            matches!(
                &outcome,
                ClaudeMessageOutcome::Sent {
                    transport: ClaudeMessageTransport::Mod,
                    delivered: Some(true),
                    mod_skip: None,
                    ..
                }
            ),
            "{outcome:?}"
        );
        // Nothing of the send is left behind for the mod to take again.
        assert_eq!(std::fs::read_dir(inbox.join("new")).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(inbox.join("cur")).unwrap().count(), 0);
    }

    /// A steer message is marked for the running turn, and only a mod that
    /// says it can steer is given one.
    #[tokio::test]
    async fn a_steer_message_goes_to_the_running_turn_through_a_mod_that_steers() {
        let tmp = tempfile::tempdir().unwrap();
        let (messenger, target, home, inbox) = mod_fixture(tmp.path());
        std::fs::write(inbox.join("ready"), r#"{"protocol":1,"steer":true}"#).unwrap();
        let mod_side = fake_mod_taking(
            inbox,
            home,
            target.clone(),
            Some(r#"{"submitted":true}"#),
            true,
        );
        let cancel = CancellationToken::new();
        let outcome = messenger
            .send(&target, "hello", true, &cancel)
            .await
            .unwrap();
        assert_eq!(
            mod_side.join().unwrap(),
            vec![serde_json::json!({"text": "hello", "steer": true})]
        );
        assert!(
            matches!(
                &outcome,
                ClaudeMessageOutcome::Sent {
                    transport: ClaudeMessageTransport::Mod,
                    delivered: Some(true),
                    unsteered: None,
                    ..
                }
            ),
            "{outcome:?}"
        );
    }

    /// A session whose mod predates steering gets the message queued, and
    /// the outcome says why; it is never refused for that.
    #[tokio::test]
    async fn a_mod_that_cannot_steer_queues_the_message_and_says_why() {
        let tmp = tempfile::tempdir().unwrap();
        let (messenger, target, home, inbox) = mod_fixture(tmp.path());
        let mod_side = fake_mod_taking(
            inbox,
            home,
            target.clone(),
            Some(r#"{"submitted":true}"#),
            true,
        );
        let cancel = CancellationToken::new();
        let outcome = messenger
            .send(&target, "hello", true, &cancel)
            .await
            .unwrap();
        assert_eq!(
            mod_side.join().unwrap(),
            vec![serde_json::json!({"text": "hello"})]
        );
        assert!(
            matches!(
                &outcome,
                ClaudeMessageOutcome::Sent {
                    transport: ClaudeMessageTransport::Mod,
                    delivered: Some(true),
                    unsteered: Some(reason),
                    ..
                } if reason.contains("predates steering")
            ),
            "{outcome:?}"
        );
    }

    /// A steered prompt waits for the tool calls under way before the turn
    /// takes it, so a claim with no answer yet is a submitted send, never a
    /// failure that invites a duplicate.
    #[tokio::test]
    async fn a_steer_message_still_waiting_for_its_turn_is_submitted() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut messenger, target, home, inbox) = mod_fixture(tmp.path());
        messenger.confirm_wait = Duration::from_millis(500);
        std::fs::write(inbox.join("ready"), r#"{"protocol":1,"steer":true}"#).unwrap();
        let mod_side = fake_mod(inbox, home, target.clone(), None, false);
        let cancel = CancellationToken::new();
        let outcome = messenger
            .send(&target, "hello", true, &cancel)
            .await
            .unwrap();
        assert_eq!(mod_side.join().unwrap(), vec!["hello".to_owned()]);
        assert!(
            matches!(
                &outcome,
                ClaudeMessageOutcome::Sent {
                    transport: ClaudeMessageTransport::Mod,
                    delivered: None,
                    unsteered: None,
                    ..
                }
            ),
            "{outcome:?}"
        );
    }

    /// A message the mod never takes is taken back, so whatever route sends
    /// it next is the only one that can.
    #[tokio::test]
    async fn an_unclaimed_message_is_withdrawn_before_another_route_sends_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut messenger, target, _home, inbox) = mod_fixture(tmp.path());
        messenger.claim_wait = Duration::from_millis(300);
        let cancel = CancellationToken::new();
        let outcome = messenger
            .send(&target, "hello", false, &cancel)
            .await
            .unwrap();
        assert_eq!(std::fs::read_dir(inbox.join("new")).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(inbox.join("cur")).unwrap().count(), 0);
        // No terminal exists here, so the fallback fails, and says the mod
        // did not take the message first.
        assert!(
            matches!(&outcome, ClaudeMessageOutcome::Failed { reason, .. }
                if reason.contains("took it back")),
            "{outcome:?}"
        );
    }

    /// Once the mod has taken a message, no other route sends it: with no
    /// result and nothing in the transcript the send is reported as possibly
    /// submitted.
    #[tokio::test]
    async fn a_claimed_message_with_no_result_is_never_sent_again() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut messenger, target, home, inbox) = mod_fixture(tmp.path());
        messenger.confirm_wait = Duration::from_millis(500);
        let mod_side = fake_mod(inbox, home, target.clone(), None, false);
        let cancel = CancellationToken::new();
        let outcome = messenger
            .send(&target, "hello", false, &cancel)
            .await
            .unwrap();
        assert_eq!(mod_side.join().unwrap(), vec!["hello".to_owned()]);
        assert!(
            matches!(&outcome, ClaudeMessageOutcome::Failed { reason, maybe_submitted: true }
                if reason.contains("no result")),
            "{outcome:?}"
        );
    }

    /// A drop (Esc stopped the session) means nothing was queued, so the
    /// next route may send it.
    #[tokio::test]
    async fn a_dropped_message_moves_on_to_the_next_route() {
        let tmp = tempfile::tempdir().unwrap();
        let (messenger, target, home, inbox) = mod_fixture(tmp.path());
        let mod_side = fake_mod(
            inbox,
            home,
            target.clone(),
            Some(r#"{"dropped":"the session was stopped and nobody has sent input since"}"#),
            false,
        );
        let cancel = CancellationToken::new();
        let outcome = messenger
            .send(&target, "hello", false, &cancel)
            .await
            .unwrap();
        assert_eq!(mod_side.join().unwrap(), vec!["hello".to_owned()]);
        assert!(
            matches!(&outcome, ClaudeMessageOutcome::Failed { reason, maybe_submitted: false }
                if reason.contains("was stopped")),
            "{outcome:?}"
        );
    }

    /// A session whose process started moments ago: its registry entry
    /// says so, and its mod has not written `ready` yet.
    fn just_started(home: &Path, inbox: &Path) {
        std::fs::remove_file(inbox.join("ready")).unwrap();
        let file = home
            .join(".claude/sessions")
            .join(format!("{}.json", std::process::id()));
        let mut entry: Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        entry["startedAt"] = now_ms().into();
        std::fs::write(&file, entry.to_string()).unwrap();
    }

    /// A new worktree's first prompt is sent while Claude Code is still
    /// loading mods: the send waits for the mod to check in and uses it.
    #[tokio::test]
    async fn a_send_to_a_starting_session_waits_for_its_mod() {
        let tmp = tempfile::tempdir().unwrap();
        let (messenger, target, home, inbox) = mod_fixture(tmp.path());
        just_started(&home, &inbox);
        let mod_side = std::thread::spawn({
            let (inbox, home, target) = (inbox.clone(), home.clone(), target.clone());
            move || {
                std::thread::sleep(Duration::from_millis(500));
                std::fs::write(inbox.join("ready"), r#"{"protocol":1}"#).unwrap();
                fake_mod(inbox, home, target, Some(r#"{"submitted":true}"#), true)
                    .join()
                    .unwrap()
            }
        });
        let cancel = CancellationToken::new();
        let outcome = messenger
            .send(&target, "hello", false, &cancel)
            .await
            .unwrap();
        assert_eq!(mod_side.join().unwrap(), vec!["hello".to_owned()]);
        assert!(
            matches!(
                &outcome,
                ClaudeMessageOutcome::Sent {
                    transport: ClaudeMessageTransport::Mod,
                    mod_skip: None,
                    ..
                }
            ),
            "{outcome:?}"
        );
    }

    #[tokio::test]
    async fn a_mod_that_has_checked_in_is_used_without_waiting() {
        let tmp = tempfile::tempdir().unwrap();
        let inbox = tmp.path().join("inbox");
        super::super::plugin::prepare_inbox(&inbox).unwrap();
        let started = now_ms() - 1000;
        std::fs::write(inbox.join("ready"), "{}").unwrap();
        let begun = std::time::Instant::now();
        let liveness = await_mod_check_in(
            &inbox,
            started,
            Duration::from_secs(15),
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(liveness, Some(InboxLiveness::Live));
        assert!(begun.elapsed() < MOD_CHECK_IN_POLL, "{:?}", begun.elapsed());
    }

    /// A starting session whose mod never checks in falls back once its
    /// window is over, having posted nothing.
    #[tokio::test]
    async fn a_mod_that_never_checks_in_is_given_up_on_at_the_window() {
        let tmp = tempfile::tempdir().unwrap();
        let inbox = tmp.path().join("inbox");
        super::super::plugin::prepare_inbox(&inbox).unwrap();
        let begun = std::time::Instant::now();
        let liveness = await_mod_check_in(
            &inbox,
            now_ms(),
            Duration::from_millis(600),
            &CancellationToken::new(),
        )
        .await;
        assert!(
            matches!(liveness, Some(InboxLiveness::NotLoaded(_))),
            "{liveness:?}"
        );
        assert!(
            begun.elapsed() >= Duration::from_millis(500),
            "{:?}",
            begun.elapsed()
        );
        assert_eq!(std::fs::read_dir(inbox.join("new")).unwrap().count(), 0);
    }

    /// A session that has been up for longer than the window, such as one
    /// started before wt shipped the mod, falls back at once.
    #[tokio::test]
    async fn a_long_running_session_without_a_mod_is_not_waited_on() {
        let tmp = tempfile::tempdir().unwrap();
        let inbox = tmp.path().join("inbox");
        super::super::plugin::prepare_inbox(&inbox).unwrap();
        let begun = std::time::Instant::now();
        let liveness = await_mod_check_in(
            &inbox,
            now_ms() - 60_000,
            Duration::from_secs(15),
            &CancellationToken::new(),
        )
        .await;
        assert!(
            matches!(liveness, Some(InboxLiveness::NotLoaded(_))),
            "{liveness:?}"
        );
        assert!(begun.elapsed() < MOD_CHECK_IN_POLL, "{:?}", begun.elapsed());
    }

    #[tokio::test]
    async fn cancelling_the_wait_for_a_mod_ends_it() {
        let tmp = tempfile::tempdir().unwrap();
        let inbox = tmp.path().join("inbox");
        super::super::plugin::prepare_inbox(&inbox).unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let liveness = await_mod_check_in(&inbox, now_ms(), Duration::from_secs(15), &cancel).await;
        assert_eq!(liveness, None);
    }
}
