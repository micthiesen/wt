//! What the attention feed and the app log say, as data rather than strings.
//!
//! A producer builds a [`FeedEvent`]; the log line's text is derived from it
//! ([`FeedEvent::text`]) and the event itself rides along as JSON, so the
//! board reads back the structure it was given. Lines older than the
//! structure, and producers that only log a level and a sentence, are
//! recovered with [`FeedEvent::classify`]: the kinds wt logged as sentences
//! before they carried structure, and a notice for anything else.

use serde::{Deserialize, Serialize};

use crate::{WorkRisk, WorkState};

/// How long a status note may be on a feed line; the details pane has the
/// whole note.
pub const NOTE_CHARS: usize = 160;
/// How long a merge gate may be on a feed line.
pub const GATE_CHARS: usize = 80;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum FeedEvent {
    /// A worktree's agent (or the manager) asserted a work status.
    Status {
        state: WorkState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        risk: Option<WorkRisk>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blocked_on: Option<String>,
        /// Each stage a post-merge check is owed in, with what it proves.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        checks: Vec<OwedCheckLine>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// Moved to a section (`None`: the inbox) by something other than this
    /// board.
    Moved {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        section: Option<String>,
    },
    /// A tracker issue changed status.
    Issue {
        id: String,
        from: String,
        to: String,
    },
    /// A pull request comment from someone else.
    Comment { author: String, body: String },
    /// Several new comments at once, summarized.
    Comments { count: usize, authors: Vec<String> },
    /// An action run ended. `label` is how it ended, in the run's words.
    Action {
        outcome: ActionOutcome,
        label: String,
        worktree: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// The worktree was removed.
    Removed,
    /// The day the person set the worktree aside until has come.
    Back,
    /// The worktree's dev server crashed.
    DevCrashed,
    /// The manager session started waiting on the person.
    ManagerWaiting,
    /// A worktree removal was refused and nothing changed.
    RemovalRefused { reason: String },
    /// MCP event delivery for one rule (the line's source): one state that
    /// changes, so the feed folds its reports into the latest.
    Mcp {
        health: McpHealth,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// An automation rule's fire went wrong or is held long:
    /// `auto <rule>: <report>: <detail>`.
    Automation {
        rule: String,
        report: AutomationReport,
        detail: String,
    },
    /// MCP events a rule will never deliver.
    McpDropped { count: usize, why: McpDropped },
    /// A merge-when-ready request that waited for required checks ended
    /// without arming the PR.
    MergeWhenReady {
        pr: u64,
        outcome: MergeWhenReady,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// A prompt wt sent to a session may not have arrived, and is not sent
    /// again.
    PromptUnconfirmed { slug: String, prompt: Prompt },
    /// Timed watches that came due while nothing judged them, each said as
    /// `<does> for <worktree>, due <time>, <late> late`, fired late.
    LateWatches {
        watches: Vec<String>,
        /// wt was running but could not judge watches, rather than not
        /// running at all.
        unjudged: bool,
    },
    /// A session's terminal command exited; the session waits for a key.
    TerminalFailed,
    /// The configuration has a problem wt worked around.
    ConfigWarning { warning: String },
    /// wt runs a newer release than it last announced for this repository.
    /// `releases` counts those after `from` up to `to` in this build's
    /// notes; `title` is `to`'s, when the notes have it.
    Updated {
        from: String,
        to: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        releases: usize,
    },
    /// wt fetched origin, which it does every few minutes; `trigger` is
    /// what asked for it. The feed folds each fetch into the latest.
    OriginFetched { elapsed_ms: u64, trigger: String },
    /// A stage's deploy probe keeps failing.
    DeployProbe { stage: String, error: String },
    /// A credential wt reads with (the issue tracker's, an MCP server's)
    /// was refused, or works again: one state per credential, so the feed
    /// folds its reports into the latest. `detail` says what refused it
    /// and, when the command said, how to fix it.
    Credential {
        name: String,
        health: CredentialHealth,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// A request a host ran for the board failed, or its outcome is
    /// unknown. `target` names the worktrees it was for.
    HostOperation {
        operation: String,
        host: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        message: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        uncertain: bool,
    },
    /// Anything else, told by how bad it is.
    Notice { level: NoticeLevel, text: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum McpHealth {
    Unavailable,
    /// Events arrive again after a failure.
    Recovered,
    /// The server could not replay from the cursor: events may be lost.
    Missed,
    /// Events arrive by polling where the rule asked for a stream.
    Polling,
    /// The event stream works again after failing.
    StreamRecovered,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum McpDropped {
    /// Waiting too long, or too many waiting, to be delivered.
    Undeliverable,
    /// Without an `eventId` or a name, so nothing could act on them.
    Malformed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AutomationReport {
    /// Its action failed and will not run again by itself.
    Failed,
    /// It may have run; wt will not run it again.
    OutcomeUnknown,
    /// Queued this long without running.
    StillWaiting { minutes: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MergeWhenReady {
    Failed,
    /// Required checks never appeared.
    GaveUp,
    /// wt quit while it waited for required checks.
    NotArmed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Prompt {
    /// A watch's wake-up, by the headline of what it says.
    Wake { watch: String },
    /// The prompt for a check due in `stage`.
    Check { stage: String },
    /// The prompt for the checks a verification provider lists as due.
    Provided { source: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CredentialHealth {
    Refused,
    Restored,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwedCheckLine {
    pub stage: String,
    pub headline: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ActionOutcome {
    Succeeded,
    Skipped,
    /// Stopped on a restack conflict and handed to the agent.
    Conflict,
    Failed,
    /// Killed, or its start is uncertain.
    Uncertain,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NoticeLevel {
    #[default]
    Info,
    Warning,
    Failed,
}

impl Default for FeedEvent {
    fn default() -> Self {
        Self::Notice {
            level: NoticeLevel::Info,
            text: String::new(),
        }
    }
}

const DEV_CRASHED: &str = "dev server crashed, see `wt dev logs`";
const MANAGER_WAITING: &str = "manager session is waiting on input (m to attach)";
const REMOVED: &str = "Worktree removed";
const BACK: &str = "back on the board after being set aside";
const REMOVAL_REFUSED: &str = "Removal refused, nothing was changed: ";
const ORIGIN_FETCHED: &str = "fetched git origin (";
const MCP_UNAVAILABLE: &str = "MCP events unavailable: ";
const MCP_RECOVERED: &str = "MCP events are arriving again";
const MCP_MISSED: &str = "MCP events may have been missed: ";
const MCP_POLLING: &str = "MCP event delivery: ";
const MCP_STREAM_RECOVERED: &str = "the MCP event stream is working again";
const TERMINAL_FAILED: &str = "Terminal command failed. F12 starts an agent session again; open any session to read its error, Enter there retries, and its key returns to wt.";
const NOT_SENT_AGAIN: &str =
    "was sent but its delivery is not confirmed, and wt will not send it again. Check the session";
const CREDENTIAL_REFUSED: &str = " credential refused";
const CREDENTIAL_RESTORED: &str = " credential works again";
/// How an action run that stopped on a restack conflict reads. Its worker
/// has already handed the conflict to the failing worktree's session.
pub const CONFLICT_LABEL: &str = "stopped on a conflict";

/// The words a status takes on a feed line.
pub fn status_words(state: WorkState) -> &'static str {
    match state {
        WorkState::NeedsHuman => "needs you",
        WorkState::Ready => "ready to merge",
        WorkState::NeedsTesting => "needs testing",
        WorkState::Dropped => "dropped, will not land",
        other => other.as_str(),
    }
}

impl FeedEvent {
    /// A notice whose level is the log level it was recorded at.
    pub fn notice(level: &str, text: impl Into<String>) -> Self {
        Self::Notice {
            level: NoticeLevel::of_log_level(level),
            text: text.into(),
        }
    }

    /// The event with every text it carries made safe for a terminal.
    pub fn sanitized(mut self) -> Self {
        let clean = |text: &mut String| *text = crate::sanitize_terminal_text(text);
        match &mut self {
            Self::Status {
                blocked_on,
                checks,
                note,
                ..
            } => {
                blocked_on.iter_mut().chain(note.iter_mut()).for_each(clean);
                for check in checks {
                    clean(&mut check.stage);
                    clean(&mut check.headline);
                }
            }
            Self::Moved { section } => section.iter_mut().for_each(clean),
            Self::Issue { id, from, to } => [id, from, to].into_iter().for_each(clean),
            Self::Comment { author, body } => [author, body].into_iter().for_each(clean),
            Self::Comments { authors, .. } => authors.iter_mut().for_each(clean),
            Self::Action {
                label,
                worktree,
                name,
                detail,
                ..
            } => {
                [label, worktree, name].into_iter().for_each(clean);
                detail.iter_mut().for_each(clean);
            }
            Self::Notice { text, .. } => clean(text),
            Self::RemovalRefused { reason } => clean(reason),
            Self::Mcp { detail, .. } => detail.iter_mut().for_each(clean),
            Self::Automation { rule, detail, .. } => [rule, detail].into_iter().for_each(clean),
            Self::MergeWhenReady { error, .. } => error.iter_mut().for_each(clean),
            Self::PromptUnconfirmed { slug, prompt } => {
                clean(slug);
                match prompt {
                    Prompt::Wake { watch } => clean(watch),
                    Prompt::Check { stage } => clean(stage),
                    Prompt::Provided { source } => clean(source),
                }
            }
            Self::LateWatches { watches, .. } => watches.iter_mut().for_each(clean),
            Self::ConfigWarning { warning } => clean(warning),
            Self::Updated {
                from, to, title, ..
            } => {
                [from, to].into_iter().for_each(clean);
                title.iter_mut().for_each(clean);
            }
            Self::OriginFetched { trigger, .. } => clean(trigger),
            Self::DeployProbe { stage, error } => [stage, error].into_iter().for_each(clean),
            Self::Credential { name, detail, .. } => {
                clean(name);
                detail.iter_mut().for_each(clean);
            }
            Self::HostOperation {
                operation,
                host,
                target,
                message,
                ..
            } => {
                [operation, host, message].into_iter().for_each(clean);
                target.iter_mut().for_each(clean);
            }
            Self::Removed
            | Self::Back
            | Self::DevCrashed
            | Self::ManagerWaiting
            | Self::McpDropped { .. }
            | Self::TerminalFailed => {}
        }
        self
    }

    /// The line as the log and plain-text readers show it. Lines written
    /// before events carried structure read the same.
    pub fn text(&self) -> String {
        match self {
            Self::Status {
                state,
                risk,
                blocked_on,
                checks,
                note,
            } => {
                let mut text = match state {
                    WorkState::NeedsHuman
                    | WorkState::Ready
                    | WorkState::NeedsTesting
                    | WorkState::Dropped => status_words(*state).to_owned(),
                    other => format!("→ {}", other.as_str()),
                };
                if let Some(risk) = risk {
                    text.push_str(&format!(" (risk: {})", risk.as_str()));
                }
                if let Some(gate) = blocked_on {
                    text.push_str(&format!(" [blocked on: {gate}]"));
                }
                for check in checks {
                    text.push_str(&format!(
                        " [check owed in {}: {}]",
                        check.stage, check.headline
                    ));
                }
                if let Some(note) = note {
                    text.push_str(&format!(" - {note}"));
                }
                text
            }
            Self::Moved { section } => {
                format!("moved to {}", section.as_deref().unwrap_or("the inbox"))
            }
            Self::Issue { id, from, to } => format!("#{id}: {from} → {to}"),
            Self::Comment { author, body } => format!("{author} commented: {body}"),
            Self::Comments { count, authors } => {
                format!("{count} new PR comments ({})", authors.join(", "))
            }
            Self::Action {
                label,
                worktree,
                name,
                detail,
                ..
            } => match detail {
                Some(detail) => format!("Action {label}: {worktree} / {name}: {detail}"),
                None => format!("Action {label}: {worktree} / {name}"),
            },
            Self::Removed => REMOVED.to_owned(),
            Self::Back => BACK.to_owned(),
            Self::DevCrashed => DEV_CRASHED.to_owned(),
            Self::ManagerWaiting => MANAGER_WAITING.to_owned(),
            Self::Notice { text, .. } => text.clone(),
            Self::RemovalRefused { reason } => format!("{REMOVAL_REFUSED}{reason}"),
            Self::Mcp { health, detail } => {
                let detail = detail.as_deref().unwrap_or_default();
                match health {
                    McpHealth::Unavailable => format!("{MCP_UNAVAILABLE}{detail}"),
                    McpHealth::Recovered => MCP_RECOVERED.to_owned(),
                    McpHealth::Missed => format!("{MCP_MISSED}{detail}"),
                    McpHealth::Polling => format!("{MCP_POLLING}{detail}"),
                    McpHealth::StreamRecovered => MCP_STREAM_RECOVERED.to_owned(),
                }
            }
            Self::McpDropped { count, why } => match why {
                McpDropped::Undeliverable => format!(
                    "discarded {count} undelivered MCP event(s): too many waiting, or waiting over 7 days"
                ),
                McpDropped::Malformed => {
                    format!("skipped {count} MCP event(s) without an eventId or name")
                }
            },
            Self::Automation {
                rule,
                report,
                detail,
            } => match report {
                AutomationReport::Failed => format!("auto {rule}: failed, {detail}"),
                AutomationReport::OutcomeUnknown => {
                    format!("auto {rule}: outcome unknown, not run again: {detail}")
                }
                AutomationReport::StillWaiting { minutes } => {
                    format!("auto {rule}: still waiting after {minutes} min: {detail}")
                }
            },
            Self::MergeWhenReady { pr, outcome, error } => match outcome {
                MergeWhenReady::Failed => format!(
                    "#{pr}: merge when ready failed: {}",
                    error.as_deref().unwrap_or_default()
                ),
                MergeWhenReady::GaveUp => {
                    format!("#{pr}: merge when ready gave up waiting for required checks")
                }
                MergeWhenReady::NotArmed => format!(
                    "#{pr}: merge when ready was still waiting for required checks when wt quit and was not armed"
                ),
            },
            Self::PromptUnconfirmed { slug, prompt } => match prompt {
                Prompt::Wake { watch } => format!("Wake-up for {slug} {NOT_SENT_AGAIN}: {watch}"),
                Prompt::Check { stage } => {
                    format!("The prompt for {slug}'s check in {stage} {NOT_SENT_AGAIN}.")
                }
                Prompt::Provided { source } => {
                    format!("The prompt for {slug}'s checks from {source} {NOT_SENT_AGAIN}.")
                }
            },
            Self::LateWatches { watches, unjudged } => {
                let count = watches.len();
                let why = if *unjudged {
                    "while wt could not judge watches (its engine ran without the facts watches need, for some or all of that time)"
                } else {
                    "while nothing was evaluating watches (no wt service or board was running, or the machine was asleep)"
                };
                format!(
                    "{count} timed watch{} came due {why} and fire{} late now: {}.",
                    if count == 1 { "" } else { "es" },
                    if count == 1 { "s" } else { "" },
                    watches.join("; ")
                )
            }
            Self::TerminalFailed => TERMINAL_FAILED.to_owned(),
            Self::ConfigWarning { warning } => warning.clone(),
            Self::Updated {
                from,
                to,
                title,
                releases,
            } => {
                let since = if *releases > 1 {
                    format!(" ({releases} releases since v{from})")
                } else {
                    String::new()
                };
                let title = title
                    .as_deref()
                    .map(|title| format!(": {title}"))
                    .unwrap_or_default();
                format!("wt updated to v{to}{since}{title} · U what's new")
            }
            Self::OriginFetched {
                elapsed_ms,
                trigger,
            } => format!("{ORIGIN_FETCHED}{elapsed_ms}ms, {trigger})"),
            Self::DeployProbe { stage, error } => {
                format!("Deploy probe for {stage} is failing: {error}")
            }
            Self::Credential {
                name,
                health,
                detail,
            } => match (health, detail) {
                (CredentialHealth::Refused, Some(detail)) => {
                    format!("{name}{CREDENTIAL_REFUSED}: {detail}")
                }
                (CredentialHealth::Refused, None) => format!("{name}{CREDENTIAL_REFUSED}"),
                (CredentialHealth::Restored, _) => format!("{name}{CREDENTIAL_RESTORED}"),
            },
            Self::HostOperation {
                operation,
                host,
                target,
                message,
                ..
            } => match target {
                Some(target) => format!("{operation} on {host} for {target}: {message}"),
                None => format!("{operation} on {host}: {message}"),
            },
        }
    }

    /// Whether the line belongs on the attention feed: what a person
    /// should look at or act on, and the outcomes they would want to have
    /// seen. Progress (working, review, todo, and needs-testing, which the
    /// agent owns), routine action successes and tracker statuses, which
    /// mirror wt's own automations and the row's issue badge, stay on all
    /// activity.
    pub fn wants_attention(&self) -> bool {
        match self {
            Self::Status { state, .. } => matches!(
                state,
                WorkState::NeedsHuman | WorkState::Ready | WorkState::Verified | WorkState::Dropped
            ),
            Self::Issue { .. } | Self::OriginFetched { .. } => false,
            Self::Action { outcome, .. } => {
                !matches!(outcome, ActionOutcome::Succeeded | ActionOutcome::Skipped)
            }
            Self::Moved { .. }
            | Self::Comment { .. }
            | Self::Comments { .. }
            | Self::Removed
            | Self::Back
            | Self::DevCrashed
            | Self::ManagerWaiting
            | Self::RemovalRefused { .. }
            | Self::Mcp { .. }
            | Self::Automation { .. }
            | Self::McpDropped { .. }
            | Self::MergeWhenReady { .. }
            | Self::PromptUnconfirmed { .. }
            | Self::LateWatches { .. }
            | Self::TerminalFailed
            | Self::ConfigWarning { .. }
            | Self::Updated { .. }
            | Self::DeployProbe { .. }
            | Self::Credential { .. }
            | Self::HostOperation { .. }
            | Self::Notice { .. } => true,
        }
    }

    /// How bad it is: the level a producer logs it at.
    pub fn level(&self) -> NoticeLevel {
        match self {
            Self::Notice { level, .. } => *level,
            Self::RemovalRefused { .. } => NoticeLevel::Failed,
            Self::HostOperation { uncertain, .. } => {
                if *uncertain {
                    NoticeLevel::Warning
                } else {
                    NoticeLevel::Failed
                }
            }
            Self::Mcp {
                health: McpHealth::Recovered | McpHealth::StreamRecovered,
                ..
            } => NoticeLevel::Info,
            Self::Credential {
                health: CredentialHealth::Refused,
                ..
            } => NoticeLevel::Failed,
            Self::Credential {
                health: CredentialHealth::Restored,
                ..
            } => NoticeLevel::Info,
            Self::Mcp { .. }
            | Self::McpDropped { .. }
            | Self::Automation { .. }
            | Self::MergeWhenReady { .. }
            | Self::PromptUnconfirmed { .. }
            | Self::LateWatches { .. }
            | Self::TerminalFailed
            | Self::ConfigWarning { .. }
            | Self::DeployProbe { .. } => NoticeLevel::Warning,
            Self::Status { .. }
            | Self::Moved { .. }
            | Self::Issue { .. }
            | Self::Comment { .. }
            | Self::Comments { .. }
            | Self::Action { .. }
            | Self::Removed
            | Self::Back
            | Self::DevCrashed
            | Self::ManagerWaiting
            | Self::Updated { .. }
            | Self::OriginFetched { .. } => NoticeLevel::Info,
        }
    }

    /// The feed channel a producer logs this event on.
    pub fn channel(&self) -> &'static str {
        if self.wants_attention() {
            "attention"
        } else {
            "activity"
        }
    }

    /// The event a plain feed line describes, from the words wt has used
    /// for each kind. A line it does not recognize is a notice at its log
    /// level.
    pub fn classify(level: &str, text: &str) -> Self {
        if let Some(status) = parse_status(text) {
            return status;
        }
        if let Some(section) = text.strip_prefix("moved to ") {
            return Self::Moved {
                section: (section != "the inbox").then(|| section.to_owned()),
            };
        }
        if let Some(issue) = parse_issue(text) {
            return issue;
        }
        if let Some(action) = parse_action(text) {
            return action;
        }
        if let Some(fetched) = parse_origin_fetched(text) {
            return fetched;
        }
        match text {
            REMOVED => return Self::Removed,
            BACK => return Self::Back,
            DEV_CRASHED => return Self::DevCrashed,
            MANAGER_WAITING => return Self::ManagerWaiting,
            _ => {}
        }
        if let Some((author, body)) = text.split_once(" commented: ")
            && !author.is_empty()
            && !author.contains(' ')
        {
            return Self::Comment {
                author: author.to_owned(),
                body: body.to_owned(),
            };
        }
        if let Some((count, rest)) = text.split_once(" new PR comments (")
            && let Ok(count) = count.parse()
            && let Some(authors) = rest.strip_suffix(')')
        {
            return Self::Comments {
                count,
                authors: authors.split(", ").map(str::to_owned).collect(),
            };
        }
        Self::notice(level, text)
    }
}

impl NoticeLevel {
    pub fn of_log_level(level: &str) -> Self {
        match level.to_ascii_uppercase().as_str() {
            "ERROR" | "ERR" | "FATAL" => Self::Failed,
            "WARN" | "WARNING" => Self::Warning,
            _ => Self::Info,
        }
    }
}

fn word<T: serde::de::DeserializeOwned>(word: &str) -> Option<T> {
    serde_json::from_value(serde_json::Value::String(word.to_owned())).ok()
}

/// `<words>[ (risk: r)][ [blocked on: g]][ [check owed in s: h]...][ - note]`
fn parse_status(text: &str) -> Option<FeedEvent> {
    let (state, mut rest) = [
        WorkState::NeedsHuman,
        WorkState::Ready,
        WorkState::NeedsTesting,
        WorkState::Dropped,
    ]
    .into_iter()
    .find_map(|state| Some((state, text.strip_prefix(status_words(state))?)))
    .or_else(|| {
        let rest = text.strip_prefix("→ ")?;
        let name = rest.split([' ', '[']).next()?;
        Some((word(name)?, &rest[name.len()..]))
    })?;
    let mut risk = None;
    if let Some(after) = rest.strip_prefix(" (risk: ")
        && let Some((name, after)) = after.split_once(')')
    {
        risk = word(name);
        rest = after;
    }
    let mut blocked_on = None;
    let mut checks = Vec::new();
    while let Some(after) = rest.strip_prefix(" [") {
        let end = after
            .find("] ")
            .or_else(|| after.strip_suffix(']').map(str::len))?;
        let inside = &after[..end];
        rest = &after[end + 1..];
        if let Some(gate) = inside.strip_prefix("blocked on: ") {
            blocked_on = Some(gate.to_owned());
        } else {
            let (stage, headline) = inside.strip_prefix("check owed in ")?.split_once(": ")?;
            checks.push(OwedCheckLine {
                stage: stage.to_owned(),
                headline: headline.to_owned(),
            });
        }
    }
    let note = match rest {
        "" => None,
        rest => Some(rest.strip_prefix(" - ")?.to_owned()),
    };
    Some(FeedEvent::Status {
        state,
        risk,
        blocked_on,
        checks,
        note,
    })
}

/// `fetched git origin (<elapsed>ms, <trigger>)`
fn parse_origin_fetched(text: &str) -> Option<FeedEvent> {
    let (elapsed, trigger) = text
        .strip_prefix(ORIGIN_FETCHED)?
        .strip_suffix(')')?
        .split_once("ms, ")?;
    Some(FeedEvent::OriginFetched {
        elapsed_ms: elapsed.parse().ok()?,
        trigger: trigger.to_owned(),
    })
}

fn parse_issue(text: &str) -> Option<FeedEvent> {
    let (id, rest) = text.strip_prefix('#')?.split_once(": ")?;
    let (from, to) = rest.split_once(" → ")?;
    (!id.contains(' ')).then(|| FeedEvent::Issue {
        id: id.to_owned(),
        from: from.to_owned(),
        to: to.to_owned(),
    })
}

/// `Action <label>: <worktree> / <name>[: <detail>]`
fn parse_action(text: &str) -> Option<FeedEvent> {
    let (label, rest) = text.strip_prefix("Action ")?.split_once(": ")?;
    let (worktree, rest) = rest.split_once(" / ")?;
    let (name, detail) = match rest.split_once(": ") {
        Some((name, detail)) => (name, Some(detail.to_owned())),
        None => (rest, None),
    };
    let outcome = match label {
        "succeeded" => ActionOutcome::Succeeded,
        "skipped" => ActionOutcome::Skipped,
        CONFLICT_LABEL => ActionOutcome::Conflict,
        // How a restack worker reports its other stops ("stopped on
        // uncommitted changes", "kept", "refused").
        "killed" | "uncertain" | "start uncertain" | "running" | "kept" | "refused" => {
            ActionOutcome::Uncertain
        }
        label if label.starts_with("stopped") => ActionOutcome::Uncertain,
        // "failed", and a run's own label, which only failures carry.
        _ => ActionOutcome::Failed,
    };
    Some(FeedEvent::Action {
        outcome,
        label: label.to_owned(),
        worktree: worktree.to_owned(),
        name: name.to_owned(),
        detail,
    })
}

/// Cut to `limit` characters, marking the cut.
pub fn cut(value: &str, limit: usize) -> String {
    let mut chars = value.chars();
    let prefix = chars.by_ref().take(limit).collect::<String>();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every kind of line the feed carried over a week of real use, as it
    /// was logged, reads back as the event that wrote it.
    #[test]
    fn real_lines_classify_and_their_text_round_trips() {
        let cases = [
            (
                "INFO",
                "ready to merge (risk: medium) [check owed in staging: find_tasks tag_ids filter on real data] - MCP tag errors name rejected tag IDs",
            ),
            ("INFO", "→ review"),
            ("INFO", "→ working"),
            (
                "INFO",
                "→ todo [blocked on: Switch window W1-W10 at 16:00 PT] - P4 done by Michael",
            ),
            (
                "INFO",
                "→ verified - Staging at merge 3a705e6 (Cloudflare release success)",
            ),
            (
                "INFO",
                "needs you - ASK: Move 4 senders to api.acme.example",
            ),
            (
                "INFO",
                "needs testing - verified locally by E2E; change guide pending",
            ),
            ("INFO", "dropped, will not land - No PR: spike answered"),
            ("INFO", "#COZ-4926: In Review → Completed"),
            ("INFO", "moved to MCP feedback"),
            ("INFO", "moved to the inbox"),
            ("INFO", "Worktree removed"),
            (
                "INFO",
                "Action succeeded: coz-5080-doc / Install dependencies",
            ),
            (
                "INFO",
                "Action stopped on a conflict: coz-4453 / Restack stack: michael/coz-4453-3: a conflict; handed to its agent",
            ),
            ("ERROR", "Action failed: one / Acme: record merged PR"),
            ("INFO", "dev server crashed, see `wt dev logs`"),
            ("INFO", "manager session is waiting on input (m to attach)"),
            ("INFO", "alice commented: looks good"),
            ("INFO", "4 new PR comments (a, b, c)"),
            ("WARN", "skipped 2 MCP event(s) without an eventId or name"),
        ];
        let events: Vec<FeedEvent> = cases
            .iter()
            .map(|(level, text)| FeedEvent::classify(level, text))
            .collect();
        for ((_, text), event) in cases.iter().zip(&events) {
            assert_eq!(event.text(), *text, "{event:?}");
        }
        assert!(matches!(
            &events[0],
            FeedEvent::Status { state: WorkState::Ready, risk: Some(WorkRisk::Medium), checks, note: Some(_), .. }
                if checks[0].stage == "staging"
        ));
        assert!(matches!(
            &events[1],
            FeedEvent::Status {
                state: WorkState::Review,
                ..
            }
        ));
        assert!(matches!(
            &events[3],
            FeedEvent::Status {
                state: WorkState::Todo,
                blocked_on: Some(_),
                note: Some(_),
                ..
            }
        ));
        assert!(matches!(
            &events[5],
            FeedEvent::Status {
                state: WorkState::NeedsHuman,
                ..
            }
        ));
        assert!(matches!(&events[8], FeedEvent::Issue { to, .. } if to == "Completed"));
        assert!(matches!(&events[9], FeedEvent::Moved { section: Some(_) }));
        assert!(matches!(&events[10], FeedEvent::Moved { section: None }));
        assert!(matches!(&events[11], FeedEvent::Removed));
        assert!(matches!(
            &events[12],
            FeedEvent::Action {
                outcome: ActionOutcome::Succeeded,
                ..
            }
        ));
        assert!(matches!(
            &events[13],
            FeedEvent::Action { outcome: ActionOutcome::Conflict, name, detail: Some(_), .. }
                if name == "Restack stack"
        ));
        // "Acme: record merged PR" is an action name with a colon in it.
        assert!(matches!(
            &events[14],
            FeedEvent::Action {
                outcome: ActionOutcome::Failed,
                ..
            }
        ));
        assert!(matches!(&events[15], FeedEvent::DevCrashed));
        assert!(matches!(&events[16], FeedEvent::ManagerWaiting));
        assert!(matches!(&events[17], FeedEvent::Comment { .. }));
        assert!(matches!(&events[18], FeedEvent::Comments { count: 4, .. }));
        assert!(matches!(
            &events[19],
            FeedEvent::Notice {
                level: NoticeLevel::Warning,
                ..
            }
        ));
    }

    /// A skipped action is routine; a restack that stopped short of a
    /// conflict (kept, refused, on uncommitted changes) did not fail.
    #[test]
    fn action_labels_read_as_their_outcome() {
        let outcome = |label: &str| match FeedEvent::classify(
            "INFO",
            &format!("Action {label}: one / Restack stack"),
        ) {
            FeedEvent::Action { outcome, .. } => outcome,
            other => panic!("{label}: {other:?}"),
        };
        assert_eq!(outcome("skipped"), ActionOutcome::Skipped);
        for label in [
            "killed",
            "uncertain",
            "start uncertain",
            "running",
            "kept",
            "refused",
            "stopped on uncommitted changes",
        ] {
            assert_eq!(outcome(label), ActionOutcome::Uncertain, "{label}");
        }
        assert_eq!(outcome("failed"), ActionOutcome::Failed);
        assert_eq!(outcome("Install dependencies"), ActionOutcome::Failed);
    }

    #[test]
    fn sanitized_strips_terminal_controls_and_keeps_the_words() {
        let event = FeedEvent::Comment {
            author: "alice".into(),
            body: "looks \u{1b}[2Jgood".into(),
        }
        .sanitized();
        let FeedEvent::Comment { author, body } = event else {
            panic!("{event:?}");
        };
        assert_eq!(author, "alice");
        assert!(!body.contains('\u{1b}') && body.contains("looks") && body.contains("good"));
    }

    #[test]
    fn cut_marks_only_text_it_shortened() {
        assert_eq!(cut("abcdef", 3), "abc…");
        assert_eq!(cut("abc", 3), "abc");
        assert_eq!(cut("äöü", 2), "äö…");
    }

    /// Origin fetches logged as sentences, which are most of a week's
    /// activity, read back as fetches so the feed can fold them.
    #[test]
    fn a_logged_origin_fetch_reads_back_as_one() {
        for (text, trigger) in [
            (
                "fetched git origin (1147ms, events daemon)",
                "events daemon",
            ),
            ("fetched git origin (87ms, backstop)", "backstop"),
            (
                "fetched git origin (912ms, action or hard refresh)",
                "action or hard refresh",
            ),
        ] {
            let event = FeedEvent::classify("INFO", text);
            assert!(
                matches!(&event, FeedEvent::OriginFetched { trigger: t, .. } if t == trigger),
                "{event:?}"
            );
            assert_eq!(event.text(), text);
            assert_eq!(event.channel(), "activity");
        }
        assert!(matches!(
            FeedEvent::classify("INFO", "fetched git origin (soon, backstop)"),
            FeedEvent::Notice { .. }
        ));
    }

    /// The reports wt once logged only as sentences say the same words now
    /// that they carry structure, so the log reads and greps as it did; the
    /// sentences already logged still read, as notices.
    #[test]
    fn reports_say_what_their_sentences_said() {
        let cases = [
            (
                FeedEvent::Mcp {
                    health: McpHealth::Unavailable,
                    detail: Some("events/poll timed out".into()),
                },
                "WARN",
                "MCP events unavailable: events/poll timed out",
            ),
            (
                FeedEvent::Mcp {
                    health: McpHealth::Recovered,
                    detail: None,
                },
                "INFO",
                "MCP events are arriving again",
            ),
            (
                FeedEvent::Mcp {
                    health: McpHealth::StreamRecovered,
                    detail: None,
                },
                "INFO",
                "the MCP event stream is working again",
            ),
            (
                FeedEvent::Mcp {
                    health: McpHealth::Polling,
                    detail: Some("delivery = \"stream\", but acme does not offer chat.message over events/stream; polling instead".into()),
                },
                "WARN",
                "MCP event delivery: delivery = \"stream\", but acme does not offer chat.message over events/stream; polling instead",
            ),
            (
                FeedEvent::McpDropped {
                    count: 2,
                    why: McpDropped::Malformed,
                },
                "WARN",
                "skipped 2 MCP event(s) without an eventId or name",
            ),
            (
                FeedEvent::RemovalRefused {
                    reason: "its agent is not idle".into(),
                },
                "ERROR",
                "Removal refused, nothing was changed: its agent is not idle",
            ),
            (
                FeedEvent::Automation {
                    rule: "watch".into(),
                    report: AutomationReport::StillWaiting { minutes: 60 },
                    detail: "another automation on the same worktree".into(),
                },
                "WARN",
                "auto watch: still waiting after 60 min: another automation on the same worktree",
            ),
            (
                FeedEvent::Automation {
                    rule: "issue-in-review-on-merge".into(),
                    report: AutomationReport::Failed,
                    detail: "exit 1 after 3 runs".into(),
                },
                "WARN",
                "auto issue-in-review-on-merge: failed, exit 1 after 3 runs",
            ),
            (
                FeedEvent::DeployProbe {
                    stage: "staging".into(),
                    error: "python3 exited with 1: check your internet connection".into(),
                },
                "WARN",
                "Deploy probe for staging is failing: python3 exited with 1: check your internet connection",
            ),
            (
                FeedEvent::HostOperation {
                    operation: "clean worktrees".into(),
                    host: "local host".into(),
                    target: Some("coz-4735-task".into()),
                    message: "This machine: its agent is not idle".into(),
                    uncertain: false,
                },
                "ERROR",
                "clean worktrees on local host for coz-4735-task: This machine: its agent is not idle",
            ),
            (
                FeedEvent::HostOperation {
                    operation: "open session".into(),
                    host: "local host".into(),
                    target: None,
                    message: "tmux client exited with exit status: 1".into(),
                    uncertain: true,
                },
                "WARN",
                "open session on local host: tmux client exited with exit status: 1",
            ),
            (
                FeedEvent::MergeWhenReady {
                    pr: 3806,
                    outcome: MergeWhenReady::GaveUp,
                    error: None,
                },
                "WARN",
                "#3806: merge when ready gave up waiting for required checks",
            ),
            (
                FeedEvent::PromptUnconfirmed {
                    slug: "B4 move-webhooks".into(),
                    prompt: Prompt::Check {
                        stage: "staging".into(),
                    },
                },
                "WARN",
                "The prompt for B4 move-webhooks's check in staging was sent but its delivery is not confirmed, and wt will not send it again. Check the session.",
            ),
            (
                FeedEvent::TerminalFailed,
                "WARN",
                "Terminal command failed. F12 starts an agent session again; open any session to read its error, Enter there retries, and its key returns to wt.",
            ),
        ];
        for (event, level, line) in cases {
            assert_eq!(event.text(), line);
            assert_eq!(event.level(), NoticeLevel::of_log_level(level), "{line}");
            let old = FeedEvent::classify(level, line);
            assert!(matches!(old, FeedEvent::Notice { .. }), "{old:?}");
            assert_eq!(old.text(), line);
            let json = serde_json::to_string(&event).unwrap();
            assert_eq!(serde_json::from_str::<FeedEvent>(&json).unwrap(), event);
        }
    }

    #[test]
    fn attention_keeps_what_needs_a_person_and_outcomes() {
        let status = |state| FeedEvent::Status {
            state,
            risk: None,
            blocked_on: None,
            checks: vec![],
            note: None,
        };
        for kept in [
            WorkState::NeedsHuman,
            WorkState::Ready,
            WorkState::Verified,
            WorkState::Dropped,
        ] {
            assert_eq!(status(kept).channel(), "attention", "{kept:?}");
        }
        for demoted in [
            WorkState::Working,
            WorkState::Review,
            WorkState::Todo,
            WorkState::NeedsTesting,
        ] {
            assert_eq!(status(demoted).channel(), "activity", "{demoted:?}");
        }
        let action = |outcome| FeedEvent::Action {
            outcome,
            label: String::new(),
            worktree: "one".into(),
            name: "Install dependencies".into(),
            detail: None,
        };
        assert!(!action(ActionOutcome::Succeeded).wants_attention());
        assert!(action(ActionOutcome::Failed).wants_attention());
        assert!(action(ActionOutcome::Conflict).wants_attention());
        assert!(!FeedEvent::classify("INFO", "#A-1: To-do → In Progress").wants_attention());
        assert!(FeedEvent::Removed.wants_attention());
        assert!(FeedEvent::notice("WARN", "probe failing").wants_attention());
    }

    #[test]
    fn an_event_round_trips_as_json() {
        let event = FeedEvent::classify(
            "INFO",
            "ready to merge (risk: low) [check owed in production: watch the logs] - ship",
        );
        let json = serde_json::to_string(&event).unwrap();
        assert_eq!(serde_json::from_str::<FeedEvent>(&json).unwrap(), event);
    }

    #[test]
    fn an_update_names_the_newest_release_and_how_many_came_with_it() {
        let updated = |releases, title: Option<&str>| FeedEvent::Updated {
            from: "0.2.35".into(),
            to: "0.2.38".into(),
            title: title.map(str::to_owned),
            releases,
        };
        assert_eq!(
            updated(1, Some("Pause automations until a time")).text(),
            "wt updated to v0.2.38: Pause automations until a time · U what's new"
        );
        assert_eq!(
            updated(3, Some("A title")).text(),
            "wt updated to v0.2.38 (3 releases since v0.2.35): A title · U what's new"
        );
        assert_eq!(
            updated(0, None).text(),
            "wt updated to v0.2.38 · U what's new"
        );
        let event = updated(3, Some("A title"));
        assert_eq!(event.channel(), "attention");
        assert_eq!(event.level(), NoticeLevel::Info);
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains(r#""kind":"updated""#), "{json}");
        assert_eq!(serde_json::from_str::<FeedEvent>(&json).unwrap(), event);
    }
}
