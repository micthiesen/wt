//! What the attention and activity feeds say, as data rather than strings.
//!
//! A producer builds a [`FeedEvent`]; the log line's text is derived from it
//! ([`FeedEvent::text`]) and the event itself rides along as JSON, so the
//! board reads back the structure it was given. Lines older than the
//! structure, and producers that only log a level and a sentence, are
//! recovered with [`FeedEvent::classify`].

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
    /// The worktree's dev server crashed.
    DevCrashed,
    /// The manager session started waiting on the person.
    ManagerWaiting,
    /// Anything else, told by how bad it is.
    Notice { level: NoticeLevel, text: String },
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
            Self::Removed | Self::DevCrashed | Self::ManagerWaiting => {}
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
            Self::DevCrashed => DEV_CRASHED.to_owned(),
            Self::ManagerWaiting => MANAGER_WAITING.to_owned(),
            Self::Notice { text, .. } => text.clone(),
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
            Self::Issue { .. } => false,
            Self::Action { outcome, .. } => {
                !matches!(outcome, ActionOutcome::Succeeded | ActionOutcome::Skipped)
            }
            Self::Moved { .. }
            | Self::Comment { .. }
            | Self::Comments { .. }
            | Self::Removed
            | Self::DevCrashed
            | Self::ManagerWaiting
            | Self::Notice { .. } => true,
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
        match text {
            REMOVED => return Self::Removed,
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
            ("INFO", "needs you - ASK: Move 4 senders to api.getcozee.ai"),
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
            ("ERROR", "Action failed: one / Cozee: record merged PR"),
            ("INFO", "dev server crashed, see `wt dev logs`"),
            ("INFO", "manager session is waiting on input (m to attach)"),
            ("INFO", "alice commented: looks good"),
            ("INFO", "4 new PR comments (a, b, c)"),
            ("WARN", "MCP events unavailable: events/poll timed out"),
            (
                "ERROR",
                "Removal refused, nothing was changed: its agent is not idle",
            ),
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
        // "Cozee: record merged PR" is an action name with a colon in it.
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
        assert!(matches!(
            &events[20],
            FeedEvent::Notice {
                level: NoticeLevel::Failed,
                ..
            }
        ));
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
}
