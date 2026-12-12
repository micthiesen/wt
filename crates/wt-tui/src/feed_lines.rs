//! One feed line (the attention and activity panes) from a [`FeedEvent`].
//!
//! Three columns that cannot go ragged: a dim time, the line's kind glyph
//! then the worktree's two-character ID, as the list draws a row's prefix
//! (`◆ B4`, the ID blank when the line is about no worktree that has one),
//! then the message. The message reads the way the board
//! does: one bold headline in the kind's colour, then each fact as a compact token wearing the glyph and colour
//! the list and details give that fact (risk, gate, owed stage, branch,
//! host), in one order across kinds, and the free-text note last, plain.

use std::collections::HashMap;

use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;
use wt_core::{
    WorkRisk, WorkState, WorktreeId,
    feed::{
        ActionOutcome, AutomationReport, CredentialHealth, FeedEvent, McpDropped, McpHealth,
        MergeWhenReady, NoticeLevel, Prompt,
    },
};

use crate::{
    Board, BoardRow,
    badges::{self, Badge},
    glyphs,
    render::text::{truncate_end, truncate_middle},
    theme,
};

/// Between columns, and between tokens of a message.
const GAP: &str = "  ";
/// A failure's head (before its first ": ") is its headline when this short.
const HEAD_MAX: usize = 48;
/// The message must keep at least this much beside a headline, or its
/// text starts on the next row.
const MIN_TEXT: usize = 13;
/// Where a wrapped entry's further rows start: a plain indent from the
/// pane's edge, so they read as the entry going on and use the width,
/// rather than a narrow column under the message.
const CONTINUATION: usize = 4;
/// Fewest cells of a word a cut line keeps; a shorter stub goes whole.
const STUB_MIN: usize = 4;
/// The time and the prefix's two spans come before the message's spans.
const MESSAGE_START: usize = 3;
/// A branch longer than this is cut, not wrapped: its start and end name it.
const BRANCH_MAX: usize = 40;
/// Marks a line about the worktree selected in the list, in the padding
/// cell every line keeps, so the mark never moves text.
const RELATED: &str = "\u{258E}";

/// Who a feed line is about, as the pane names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Who<'a> {
    /// A worktree, by its ID, in the ID column.
    Id(WorktreeId),
    /// A worktree that has no ID (removed before IDs existed), or a system
    /// source (`wt`, `deploy probe`, an MCP rule): the ID column is
    /// blank and the message names it.
    Unnamed(&'a str),
}

/// How a feed line names who it is about. The one place that decides it,
/// so every pane names a worktree alike. `row` is the board row the line
/// is about, when it still exists; `id` is the ID its producer logged,
/// which names a worktree removed since; `label` is the source it recorded
/// (the worktree's ledger label, or a system source).
pub(crate) fn worktree_name<'a>(
    row: Option<&BoardRow>,
    id: Option<WorktreeId>,
    label: &'a str,
) -> Who<'a> {
    match row.and_then(|row| row.id).or(id) {
        Some(id) => Who::Id(id),
        None => Who::Unnamed(label),
    }
}

/// The board rows feed lines can be about, by the ways a line names one.
pub(crate) struct Rows<'a> {
    by_label: HashMap<String, &'a BoardRow>,
    by_issue: HashMap<String, &'a BoardRow>,
}

impl<'a> Rows<'a> {
    pub(crate) fn of(board: &'a Board) -> Self {
        Self {
            by_label: board
                .rows
                .iter()
                .flat_map(|row| {
                    [
                        (wt_core::worktree_ledger_label(&row.key), row),
                        (row.slug.clone(), row),
                    ]
                })
                .collect(),
            by_issue: board
                .rows
                .iter()
                .filter_map(|row| Some((row.issue_id.as_deref()?.to_ascii_uppercase(), row)))
                .collect(),
        }
    }

    /// The row a line is about: its source, the row working on its tracker
    /// issue, or the one worktree a host request was for.
    pub(crate) fn row_for(&self, source: &str, event: &FeedEvent) -> Option<&'a BoardRow> {
        if let Some(row) = self.by_label.get(source) {
            return Some(row);
        }
        match event {
            FeedEvent::Issue { id, .. } => self.by_issue.get(&id.to_ascii_uppercase()).copied(),
            FeedEvent::HostOperation {
                target: Some(target),
                ..
            } if !target.contains(", ") => self.by_label.get(target.as_str()).copied(),
            _ => None,
        }
    }
}

/// What a line says, before layout.
struct Shown {
    glyph: Badge,
    /// Bold, in the glyph's colour unless a piece says otherwise.
    headline: Vec<Span<'static>>,
    /// Compact tokens, each already styled.
    facts: Vec<Vec<Span<'static>>>,
    note: Option<String>,
    /// Gray for a note; a notice that is all text keeps its colour.
    note_style: Style,
}

fn glyph_span(glyph: &str, color: Color) -> Span<'static> {
    Span::styled(format!("{glyph}{GAP}"), theme::fg(color))
}

/// Whether a span is a glyph slot.
fn is_glyph(span: &Span<'_>) -> bool {
    span.content
        .chars()
        .next()
        .is_some_and(|ch| matches!(ch as u32, 0xE000..=0xF8FF | 0xF0000..=0xFFFFD))
}

/// A fact: its glyph, then its words in the same colour.
fn token(glyph: &str, color: Color, words: impl Into<String>) -> Vec<Span<'static>> {
    vec![
        glyph_span(glyph, color),
        Span::styled(words.into(), theme::fg(color)),
    ]
}

fn dim(words: impl Into<String>) -> Vec<Span<'static>> {
    vec![Span::styled(words.into(), theme::dim())]
}

/// The feed's own glyphs for the help legend, each drawn by `shown` from a
/// sample of its kind so the legend cannot drift from the feed. Glyphs the
/// list already explains (PR and check marks) are left out.
pub(crate) fn legend() -> Vec<(Badge, &'static str, &'static str)> {
    let action = |outcome| FeedEvent::Action {
        outcome,
        label: String::new(),
        worktree: String::new(),
        name: String::new(),
        detail: None,
    };
    let notice = |level| FeedEvent::Notice {
        level,
        text: String::new(),
    };
    let status = |state| FeedEvent::Status {
        state,
        risk: None,
        blocked_on: None,
        checks: Vec::new(),
        note: None,
    };
    let mut items: Vec<_> = [
        (status(WorkState::NeedsHuman), "needs you", "status human"),
        (
            status(WorkState::NeedsTesting),
            "needs testing",
            "status test",
        ),
        (status(WorkState::Ready), "ready to merge", "status ready"),
        (status(WorkState::Review), "in review", "status review"),
        (status(WorkState::Working), "working", "status"),
        (status(WorkState::Todo), "queued (todo)", "status"),
        (status(WorkState::Verified), "verified", "status"),
        (status(WorkState::Dropped), "dropped", "status"),
        (
            FeedEvent::ManagerWaiting,
            "the manager is waiting on you",
            "manager",
        ),
        (
            FeedEvent::Moved { section: None },
            "moved to a section elsewhere",
            "folder section",
        ),
        (
            FeedEvent::Comment {
                author: String::new(),
                body: String::new(),
            },
            "a PR comment, before its author",
            "comment speech",
        ),
        (
            FeedEvent::Removed,
            "removed (red: removal refused)",
            "trash",
        ),
        (action(ActionOutcome::Skipped), "action skipped", "action"),
        (
            action(ActionOutcome::Conflict),
            "restack stopped on a conflict; the branch follows the conflict mark",
            "rebase restack",
        ),
        (
            FeedEvent::Mcp {
                health: McpHealth::Unavailable,
                detail: None,
            },
            "MCP event delivery (green arriving, yellow unavailable, red refused)",
            "mcp plug",
        ),
        (
            FeedEvent::Credential {
                name: String::new(),
                health: CredentialHealth::Refused,
                detail: None,
            },
            "a credential refused (green: works again)",
            "credential key login",
        ),
        (
            FeedEvent::Automation {
                rule: String::new(),
                report: AutomationReport::StillWaiting { minutes: 0 },
                detail: String::new(),
            },
            "an automation that failed or waits long (red failed)",
            "automation rule",
        ),
        (
            FeedEvent::MergeWhenReady {
                pr: 0,
                outcome: MergeWhenReady::GaveUp,
                error: None,
            },
            "merge when ready that did not arm (red failed)",
            "merge queue auto-merge",
        ),
        (
            FeedEvent::LateWatches {
                watches: Vec::new(),
                unjudged: false,
            },
            "a watch that fired late",
            "watch wake bell",
        ),
        (
            FeedEvent::PromptUnconfirmed {
                slug: String::new(),
                prompt: Prompt::Wake {
                    watch: String::new(),
                },
            },
            "a wake-up or check prompt not confirmed",
            "watch wake prompt send",
        ),
        (
            FeedEvent::TerminalFailed,
            "a session's terminal command failed",
            "terminal session",
        ),
        (
            FeedEvent::DeployProbe {
                stage: String::new(),
                error: String::new(),
            },
            "a deploy probe failing",
            "deploy rocket",
        ),
        (notice(NoticeLevel::Info), "notice", "info"),
        (notice(NoticeLevel::Warning), "warning", "warn"),
    ]
    .into_iter()
    .map(|(event, label, search)| (shown(&event, "").glyph, label, search))
    .collect();
    for (risk, label) in [
        (WorkRisk::Low, "risk low"),
        (WorkRisk::Medium, "risk medium"),
        (WorkRisk::High, "risk high"),
    ] {
        items.push((
            Badge {
                glyph: badges::risk_glyph(risk),
                color: badges::risk_color(risk),
            },
            label,
            "risk ready",
        ));
    }
    for (source, label) in [
        ("manager", "news from the manager"),
        ("origin", "news from the git remote"),
        ("config", "news about configuration"),
    ] {
        items.push((
            Badge {
                glyph: source_glyph(source).unwrap_or(glyphs::NOTICE_INFO),
                color: theme::FG_MID,
            },
            label,
            "source",
        ));
    }
    items
}

/// The glyph a system source's own news wears in place of the info mark.
fn source_glyph(source: &str) -> Option<&'static str> {
    Some(match source {
        "manager" => glyphs::MANAGER,
        "origin" => glyphs::BRANCH,
        "config" => glyphs::GEAR,
        "deploy probe" => glyphs::ROCKET,
        _ => return None,
    })
}

/// How a system source is named inside its message: dim words after the
/// headline. wt itself goes unnamed.
fn source_token(source: &str) -> Option<Vec<Span<'static>>> {
    (!matches!(source, "wt" | "")).then(|| dim(source))
}

/// A line about a worktree, by its kind: one with no ID names it in the
/// message. Other kinds come from wt itself or a service.
fn about_a_worktree(event: &FeedEvent) -> bool {
    !matches!(
        event,
        FeedEvent::Issue { .. }
            | FeedEvent::ManagerWaiting
            | FeedEvent::Mcp { .. }
            | FeedEvent::McpDropped { .. }
            | FeedEvent::LateWatches { .. }
            | FeedEvent::ConfigWarning { .. }
            | FeedEvent::Updated { .. }
            | FeedEvent::OriginFetched { .. }
            | FeedEvent::DeployProbe { .. }
            | FeedEvent::Credential { .. }
            | FeedEvent::HostOperation { .. }
            | FeedEvent::Notice { .. }
    )
}

/// `[This machine: ]refusing lifecycle operation: <slug>: <why>` names the
/// host and the worktree the line already names; the reason is `<why>`.
fn removal_reason(reason: &str) -> &str {
    let reason = reason.strip_prefix("This machine: ").unwrap_or(reason);
    let Some(rest) = reason.strip_prefix("refusing lifecycle operation: ") else {
        return reason;
    };
    match rest.split_once(": ") {
        Some((slug, why)) if !slug.contains(' ') && !why.is_empty() => why,
        _ => rest,
    }
}

/// A long branch keeps its start and its end, joined by an ellipsis.
fn short_branch(branch: &str) -> String {
    if branch.width() <= BRANCH_MAX {
        return branch.to_owned();
    }
    let chars: Vec<char> = branch.chars().collect();
    let keep = BRANCH_MAX - 1;
    let head: String = chars[..keep - keep / 3].iter().collect();
    let tail: String = chars[chars.len() - keep / 3..].iter().collect();
    format!("{head}…{tail}")
}

/// A status line's glyph: what the new status asks of the reader.
fn status_glyph(state: WorkState) -> &'static str {
    match state {
        WorkState::NeedsHuman => glyphs::HAND,
        WorkState::NeedsTesting => glyphs::BEAKER,
        WorkState::Ready => glyphs::MERGE,
        WorkState::Review => glyphs::EYE,
        WorkState::Working => glyphs::WRENCH,
        WorkState::Todo => glyphs::QUEUED,
        WorkState::Verified => glyphs::VERIFIED,
        WorkState::Dropped => glyphs::SLASH,
    }
}

fn shown(event: &FeedEvent, source: &str) -> Shown {
    let bold = |words: &str, color| vec![Span::styled(words.to_owned(), theme::bold(color))];
    let mut facts = Vec::new();
    let mut note_style = theme::fg(theme::FG_MID);
    let (glyph, headline, note) = match event {
        FeedEvent::Status {
            state,
            risk,
            blocked_on,
            checks,
            note,
        } => {
            // What the status asks of the reader, in the state's colour; a
            // gate is its own token, so the headline keeps that colour.
            let glyph = Badge {
                glyph: status_glyph(*state),
                color: badges::asserted_status_badge(*state, false).color,
            };
            let words = match state {
                WorkState::Dropped => "dropped",
                other => wt_core::feed::status_words(*other),
            };
            if let Some(risk) = risk {
                facts.push(badges::risk_token(*risk));
            }
            if let Some(gate) = blocked_on {
                facts.push(token(glyphs::SLASH, theme::WARN, gate.clone()));
            }
            // Owed once the change lands: the list's waiting mark.
            for check in checks {
                facts.push(token(
                    glyphs::DOT_OUTLINE,
                    theme::FG_DIM,
                    check.stage.clone(),
                ));
            }
            (glyph, bold(words, glyph.color), note.clone())
        }
        FeedEvent::Moved { section } => {
            let glyph = Badge {
                glyph: glyphs::SECTION,
                color: theme::ACCENT_ALT,
            };
            let mut headline = vec![Span::styled("moved to ", theme::bold(theme::FG_MID))];
            headline.push(match section {
                Some(section) => Span::styled(section.clone(), theme::bold(theme::FG_BRIGHT)),
                None => Span::styled("the inbox", theme::bold(theme::FG_BRIGHT)),
            });
            (glyph, headline, None)
        }
        FeedEvent::Issue { id, from, to } => {
            let glyph = badges::issue_status_badge(to);
            facts.push(vec![
                Span::styled(format!("{from} → "), theme::dim()),
                Span::styled(to.clone(), theme::fg(glyph.color)),
            ]);
            (glyph, bold(id, glyph.color), None)
        }
        FeedEvent::Comment { author, body } => (
            Badge {
                glyph: glyphs::PR_COMMENT,
                color: theme::ACCENT,
            },
            bold(author, theme::ACCENT),
            Some(body.clone()),
        ),
        FeedEvent::Comments { count, authors } => {
            facts.push(dim(authors.join(", ")));
            (
                Badge {
                    glyph: glyphs::PR_COMMENT,
                    color: theme::ACCENT,
                },
                bold(&format!("{count} new comments"), theme::ACCENT),
                None,
            )
        }
        FeedEvent::Action {
            outcome,
            label,
            name,
            detail,
            ..
        } => {
            let (shape, color) = match outcome {
                ActionOutcome::Succeeded => (glyphs::CHECK_PASS, theme::OK),
                ActionOutcome::Skipped => (glyphs::SKIP, theme::FG_DIM),
                ActionOutcome::Conflict => (glyphs::RESTACK, theme::ERR),
                ActionOutcome::Failed => (glyphs::CHECK_FAIL, theme::ERR),
                ActionOutcome::Uncertain => (glyphs::CHECK_PENDING, theme::WARN),
            };
            let mut note = detail.clone();
            match outcome {
                ActionOutcome::Succeeded => {}
                // `<branch>: a conflict; <what happened>`: the branch with the
                // conflict mark the list gives a conflicted row.
                ActionOutcome::Conflict => {
                    match detail.as_deref().and_then(|d| d.split_once(": ")) {
                        Some((branch, rest)) => {
                            facts.push(token(glyphs::CONFLICT, theme::ERR, short_branch(branch)));
                            let rest = rest.strip_prefix("a conflict; ").unwrap_or(rest);
                            note = Some(format!("conflict, {rest}"));
                        }
                        None => facts.push(dim(label.clone())),
                    }
                }
                // A failure with nothing to say still says it failed.
                _ if label != "failed" || detail.is_none() => facts.push(dim(label.clone())),
                _ => {}
            }
            (
                Badge {
                    glyph: shape,
                    color,
                },
                bold(name, color),
                note,
            )
        }
        FeedEvent::Removed => (
            Badge {
                glyph: glyphs::TRASH,
                color: theme::FG_DIM,
            },
            bold("removed", theme::FG_MID),
            None,
        ),
        FeedEvent::RemovalRefused { reason } => (
            Badge {
                glyph: glyphs::TRASH,
                color: theme::ERR,
            },
            bold("removal refused", theme::ERR),
            Some(removal_reason(reason).to_owned()),
        ),
        FeedEvent::DevCrashed => {
            facts.push(dim("wt dev logs"));
            (
                Badge {
                    glyph: glyphs::BOLT,
                    color: theme::ERR,
                },
                bold("dev server crashed", theme::ERR),
                None,
            )
        }
        FeedEvent::ManagerWaiting => {
            facts.push(dim("m to attach"));
            (
                Badge {
                    glyph: glyphs::MANAGER,
                    color: theme::SESSION_NEEDS,
                },
                bold("manager is waiting on you", theme::SESSION_NEEDS),
                None,
            )
        }
        FeedEvent::Mcp { health, detail } => {
            let refused = detail
                .as_deref()
                .is_some_and(|detail| detail.contains("refused the credential"));
            let (color, words) = match health {
                McpHealth::Recovered => (theme::OK, "MCP events arriving again"),
                McpHealth::StreamRecovered => (theme::OK, "MCP stream working again"),
                McpHealth::Unavailable if refused => (theme::ERR, "MCP credential refused"),
                McpHealth::Unavailable => (theme::WARN, "MCP events unavailable"),
                McpHealth::Missed => (theme::WARN, "MCP events may be missed"),
                McpHealth::Polling => (theme::WARN, "MCP events polled, not streamed"),
            };
            facts.extend(source_token(source));
            // The headline says the credential was refused; the note keeps
            // where, and the status.
            let note = detail
                .as_deref()
                .map(|detail| detail.replacen(" refused the credential", "", 1));
            (
                Badge {
                    glyph: glyphs::PLUG,
                    color,
                },
                bold(words, color),
                note,
            )
        }
        FeedEvent::McpDropped { count, why } => {
            facts.extend(source_token(source));
            let (words, why) = match why {
                McpDropped::Undeliverable => (
                    "discarded",
                    "undelivered: too many waiting, or waiting over 7 days",
                ),
                McpDropped::Malformed => ("skipped", "no eventId or name"),
            };
            (
                Badge {
                    glyph: glyphs::PLUG,
                    color: theme::WARN,
                },
                bold(&format!("{count} MCP events {words}"), theme::WARN),
                Some(why.to_owned()),
            )
        }
        FeedEvent::Automation {
            rule,
            report,
            detail,
        } => {
            let (color, state) = match report {
                AutomationReport::Failed => (theme::ERR, "failed".to_owned()),
                AutomationReport::OutcomeUnknown => (theme::WARN, "outcome unknown".to_owned()),
                AutomationReport::StillWaiting { minutes } => {
                    (theme::WARN, format!("still waiting after {minutes} min"))
                }
            };
            facts.push(vec![Span::styled(state, theme::fg(color))]);
            if *report == AutomationReport::OutcomeUnknown {
                facts.push(dim("not run again"));
            }
            (
                Badge {
                    glyph: glyphs::AUTOMATION,
                    color,
                },
                bold(rule, color),
                Some(detail.clone()),
            )
        }
        FeedEvent::MergeWhenReady { pr, outcome, error } => {
            let (color, words, note) = match outcome {
                MergeWhenReady::Failed => (theme::ERR, "merge when ready failed", error.clone()),
                MergeWhenReady::GaveUp => (
                    theme::WARN,
                    "merge when ready gave up",
                    Some("required checks never appeared".to_owned()),
                ),
                MergeWhenReady::NotArmed => (
                    theme::WARN,
                    "merge when ready not armed",
                    Some("wt quit while it waited for required checks".to_owned()),
                ),
            };
            facts.push(token(glyphs::PR_OPEN, theme::FG_MID, format!("#{pr}")));
            (
                Badge {
                    glyph: glyphs::MERGE_QUEUE,
                    color,
                },
                bold(words, color),
                note,
            )
        }
        FeedEvent::PromptUnconfirmed { prompt, .. } => {
            let (words, note) = match prompt {
                Prompt::Wake { watch } => ("wake-up not confirmed", Some(watch.clone())),
                Prompt::Check { stage } => {
                    facts.push(token(glyphs::DOT_OUTLINE, theme::FG_DIM, stage.clone()));
                    ("check prompt not confirmed", None)
                }
            };
            facts.push(dim("not sent again, check the session"));
            (
                Badge {
                    glyph: glyphs::SEND,
                    color: theme::WARN,
                },
                bold(words, theme::WARN),
                note,
            )
        }
        FeedEvent::LateWatches { watches, unjudged } => {
            let count = watches.len();
            facts.push(dim(if *unjudged {
                "wt could not judge watches"
            } else {
                "nothing was evaluating watches"
            }));
            (
                Badge {
                    glyph: glyphs::WATCH,
                    color: theme::WARN,
                },
                bold(
                    &format!(
                        "{count} timed watch{} fired late",
                        if count == 1 { "" } else { "es" }
                    ),
                    theme::WARN,
                ),
                Some(watches.join("; ")),
            )
        }
        FeedEvent::TerminalFailed => {
            facts.push(dim("F12 starts it again"));
            (
                Badge {
                    glyph: glyphs::SKILL,
                    color: theme::WARN,
                },
                bold("terminal command failed", theme::WARN),
                Some("open the session to read its error; Enter there retries".to_owned()),
            )
        }
        FeedEvent::ConfigWarning { warning } => (
            Badge {
                glyph: glyphs::GEAR,
                color: theme::WARN,
            },
            bold("config", theme::WARN),
            Some(warning.clone()),
        ),
        FeedEvent::Updated {
            from,
            to,
            title,
            releases,
        } => {
            if *releases > 1 {
                facts.push(dim(format!("{releases} releases since v{from}")));
            }
            facts.push(dim("U what's new"));
            (
                Badge {
                    glyph: glyphs::ROCKET,
                    color: theme::OK,
                },
                bold(&format!("wt updated to v{to}"), theme::OK),
                title.clone(),
            )
        }
        FeedEvent::DeployProbe { stage, error } => (
            Badge {
                glyph: glyphs::ROCKET,
                color: theme::ERR,
            },
            bold(&format!("{stage} deploy probe failing"), theme::ERR),
            Some(error.clone()),
        ),
        FeedEvent::Credential {
            name,
            health,
            detail,
        } => {
            let (color, words) = match health {
                CredentialHealth::Refused => (theme::ERR, "credential refused"),
                CredentialHealth::Restored => (theme::OK, "credential works again"),
            };
            (
                Badge {
                    glyph: glyphs::KEY,
                    color,
                },
                bold(&format!("{name} {words}"), color),
                detail.clone(),
            )
        }
        FeedEvent::HostOperation {
            operation,
            host,
            target,
            message,
            uncertain,
        } => {
            let (shape, color) = if *uncertain {
                (glyphs::CHECK_PENDING, theme::WARN)
            } else {
                (glyphs::CHECK_FAIL, theme::ERR)
            };
            if *uncertain {
                facts.push(vec![Span::styled(
                    "outcome unknown",
                    theme::fg(theme::WARN),
                )]);
            }
            if host != "local host" {
                facts.push(token(
                    badges::REMOTE_HOST.glyph,
                    badges::REMOTE_HOST.color,
                    host.clone(),
                ));
            }
            // One worktree is the ID column; several are named here.
            if let Some(target) = target.as_ref().filter(|target| target.contains(", ")) {
                facts.push(dim(target.clone()));
            }
            (
                Badge {
                    glyph: shape,
                    color,
                },
                bold(operation, color),
                Some(removal_reason(message).to_owned()),
            )
        }
        FeedEvent::OriginFetched {
            elapsed_ms,
            trigger,
        } => {
            facts.push(dim(trigger.clone()));
            facts.push(dim(if *elapsed_ms < 1_000 {
                format!("{elapsed_ms}ms")
            } else {
                format!("{:.1}s", *elapsed_ms as f64 / 1_000.0)
            }));
            (
                Badge {
                    glyph: glyphs::BRANCH,
                    color: theme::FG_MID,
                },
                bold("fetched origin", theme::FG_MID),
                None,
            )
        }
        FeedEvent::Notice { level, text } => {
            let (shape, color) = match level {
                NoticeLevel::Failed => (glyphs::CHECK_FAIL, theme::ERR),
                NoticeLevel::Warning => (glyphs::NOTICE_WARN, theme::WARN),
                // Routine news from a source with a glyph of its own wears
                // that glyph; a warning or failure keeps its alarm.
                NoticeLevel::Info => (
                    source_glyph(source).unwrap_or(glyphs::NOTICE_INFO),
                    theme::FG_MID,
                ),
            };
            let glyph = Badge {
                glyph: shape,
                color,
            };
            facts.extend(source_token(source));
            match text.split_once(": ") {
                Some((head, rest)) if head.width() <= HEAD_MAX && !rest.trim().is_empty() => {
                    (glyph, bold(head, color), Some(rest.to_owned()))
                }
                // No headline to pull out: the whole notice is the text, in
                // its colour, so a failure that wraps wraps all of it.
                _ => {
                    note_style = theme::fg(color);
                    (glyph, Vec::new(), Some(text.clone()))
                }
            }
        }
    };
    Shown {
        glyph,
        headline,
        facts,
        note: note.filter(|note| !note.trim().is_empty()),
        note_style,
    }
}

/// Whether a line's whole text is worth its rows: what asks the person
/// something and what failed. Everything else is one row.
fn wraps(event: &FeedEvent) -> bool {
    match event {
        FeedEvent::Status { state, .. } => *state == WorkState::NeedsHuman,
        FeedEvent::Action { outcome, .. } => {
            matches!(outcome, ActionOutcome::Failed | ActionOutcome::Conflict)
        }
        FeedEvent::RemovalRefused { .. } | FeedEvent::LateWatches { .. } => true,
        FeedEvent::MergeWhenReady { outcome, .. } => *outcome == MergeWhenReady::Failed,
        FeedEvent::Credential { health, .. } => *health == CredentialHealth::Refused,
        FeedEvent::HostOperation { uncertain, .. } => !uncertain,
        FeedEvent::Notice { level, .. } => *level == NoticeLevel::Failed,
        _ => false,
    }
}

/// What makes two attention lines the same report, for folding: who said
/// it, and what. An MCP rule's health is one state, whatever each report
/// said, and so is each stage's deploy probe and each credential. Events that may have been
/// missed are not a state a recovery replaces: that line stays its own.
pub(crate) fn fold_key<'a>(
    event: &'a FeedEvent,
    source: &'a str,
    text: &'a str,
) -> (&'a str, &'a str) {
    match event {
        FeedEvent::Mcp {
            health: McpHealth::Missed,
            ..
        } => (source, text),
        FeedEvent::Mcp { .. } => (source, "mcp events"),
        FeedEvent::DeployProbe { stage, .. } => (stage, "deploy probe"),
        FeedEvent::Credential { name, .. } => (name, "credential"),
        _ => (source, text),
    }
}

/// What makes two lines of all activity the same report: the same words
/// from the same source, except that every origin fetch is one routine
/// fact. All activity keeps each state an MCP rule, a deploy probe or a
/// credential went through.
pub(crate) fn activity_fold_key<'a>(
    event: &FeedEvent,
    source: &'a str,
    text: &'a str,
) -> (&'a str, &'a str) {
    match event {
        FeedEvent::OriginFetched { .. } => (source, "origin fetched"),
        _ => (source, text),
    }
}

/// One entry of a feed, ready to lay out.
pub(crate) struct FeedEntry<'a> {
    pub time: String,
    pub label: &'a str,
    /// The ID the line's producer logged for its worktree.
    pub id: Option<WorktreeId>,
    pub row: Option<&'a BoardRow>,
    pub event: &'a FeedEvent,
    /// How many reports it stands for (see [`fold_repeats`]).
    pub repeats: usize,
    /// Handled: older than the attention watermark.
    pub seen: bool,
    /// About the worktree selected in the list.
    pub selected: bool,
}

/// Column widths shared by every line of one feed.
pub(crate) struct FeedLayout {
    width: usize,
    time: usize,
    /// Whether the ID column is drawn; without it the message follows the
    /// time after one gap.
    ids: bool,
}

impl FeedLayout {
    pub(crate) fn new(width: usize, sample_time: Option<&str>, ids: bool) -> Self {
        let width = width.max(1);
        let time = sample_time
            .map_or(7, UnicodeWidthStr::width)
            .min(width.saturating_sub(1));
        Self { width, time, ids }
    }

    /// The time column and the gap after it, always the column's width: a
    /// time narrower than the pane's sample (a stamp not yet labelled, a
    /// clock of another form) must not pull the rest of its row left.
    fn time_cell(&self, time: &str) -> String {
        let time = truncate_end(time, self.time);
        let pad = self.time.saturating_sub(time.width());
        format!("{time}{} ", " ".repeat(pad))
    }

    /// Where the message starts.
    fn prefix(&self) -> usize {
        self.time + 1 + badges::prefix_cells(self.ids)
    }

    /// The time, then the kind's glyph and the ID as one prefix.
    fn columns(&self, time: &str, glyph: Badge, id: Option<WorktreeId>) -> Vec<Span<'static>> {
        let mut spans = vec![Span::styled(self.time_cell(time), theme::dim())];
        spans.extend(badges::prefix(
            glyph.glyph,
            theme::fg(glyph.color),
            id,
            self.ids,
            theme::id(Style::new()),
        ));
        spans
    }

    /// The seen watermark as a row of the table: its time in the time
    /// column, then a quiet rule through the glyph and ID cells and across
    /// the rest, broken for `SEEN` where the message column starts.
    pub(crate) fn seen_rule(&self, time: &str) -> Line<'static> {
        // Capitals: their height centres on the rule, where lowercase
        // sits low beside it.
        let label = "SEEN ";
        let rule = self.width.saturating_sub(self.prefix() + label.len());
        let mut spans = vec![
            Span::styled(self.time_cell(time), theme::dim()),
            Span::styled(
                format!("{} ", "─".repeat(badges::prefix_cells(self.ids) - 1)),
                theme::fg(theme::BORDER),
            ),
            Span::styled(label, theme::dim()),
            Span::styled("─".repeat(rule), theme::fg(theme::BORDER)),
        ];
        spans = fit(spans, self.width);
        spans.insert(0, Span::raw(" "));
        Line::from(spans)
    }

    /// The entry's rows: one, or for a failure or an ask that does not fit,
    /// its text continued on indented rows below.
    pub(crate) fn lines(&self, entry: &FeedEntry<'_>, may_wrap: bool) -> Vec<Line<'static>> {
        let shown = shown(entry.event, entry.label);
        let who = worktree_name(entry.row, entry.id, entry.label);
        let id = match who {
            Who::Id(id) => Some(id),
            Who::Unnamed(_) => None,
        };
        let mut spans = self.columns(&entry.time, shown.glyph, id);
        let mut gap = !shown.headline.is_empty();
        spans.extend(shown.headline);
        let mut tokens: Vec<Vec<Span<'static>>> = Vec::new();
        if entry.repeats > 1 {
            tokens.push(dim(match entry.event {
                FeedEvent::Mcp {
                    health: McpHealth::Recovered | McpHealth::StreamRecovered,
                    ..
                }
                | FeedEvent::Credential {
                    health: CredentialHealth::Restored,
                    ..
                } => format!(
                    "after {}",
                    wt_core::cleanup_review::phrase::plural(entry.repeats - 1, "report")
                ),
                _ => format!("×{}", entry.repeats),
            }));
        }
        if let Who::Unnamed(label) = who
            && about_a_worktree(entry.event)
        {
            tokens.push(dim(label));
        }
        tokens.extend(shown.facts);
        // An entry that wraps shows every word: a fact that does not fit
        // its row starts the next one whole, rather than being cut.
        let wrapping = may_wrap && wraps(entry.event);
        let indent = CONTINUATION.min(self.width - 1);
        let rest = self.width.saturating_sub(indent).max(1);
        let mut lines = Vec::new();
        let width_of =
            |spans: &[Span<'_>]| spans.iter().map(|span| span.content.width()).sum::<usize>();
        for mut token in tokens {
            let sep = if gap { GAP.len() } else { 0 };
            if wrapping && width_of(&spans) + sep + width_of(&token) > self.width {
                lines.push(Line::from(std::mem::take(&mut spans)));
                spans.push(Span::raw(" ".repeat(indent)));
                gap = false;
                // Only a branch can be wider than a row; it keeps both ends.
                let over = width_of(&token).saturating_sub(rest);
                if over > 0
                    && let Some(longest) = token.iter_mut().max_by_key(|span| span.content.width())
                {
                    let keep = longest.content.width().saturating_sub(over);
                    longest.content = truncate_middle(&longest.content, keep).into();
                }
            }
            if gap {
                spans.push(Span::raw(GAP));
            }
            spans.extend(token);
            gap = true;
        }
        if let Some(note) = shown.note {
            let used = width_of(&spans);
            let style = shown.note_style;
            let sep = if gap { GAP.len() } else { 0 };
            let first = self.width.saturating_sub(used + sep);
            if wrapping && note.width() > first {
                // A head that leaves less than a word's room starts the note
                // on the next row rather than cutting it off.
                let head_room = first >= MIN_TEXT;
                let first = if head_room { first } else { rest };
                let mut parts = crate::output::wrap_hanging(&note, first, rest).into_iter();
                if head_room {
                    spans.push(Span::raw(" ".repeat(sep)));
                    spans.push(Span::styled(parts.next().unwrap_or_default(), style));
                }
                lines.push(Line::from(spans));
                lines.extend(parts.map(|part| {
                    Line::from(vec![
                        Span::raw(" ".repeat(indent)),
                        Span::styled(part, style),
                    ])
                }));
            } else {
                spans.push(Span::raw(" ".repeat(sep)));
                spans.push(Span::styled(note, style));
                lines.push(Line::from(spans));
            }
        } else {
            lines.push(Line::from(spans));
        }
        lines
            .into_iter()
            .enumerate()
            .map(|(row, line)| self.finish(line, entry, row == 0))
            .collect()
    }

    /// Cut to the pane, then mute a handled line whole, glyphs included,
    /// and lead with the pane's padding cell. A line about the worktree
    /// selected in the list wears an accent bar in that cell, on every row
    /// it wraps to; unseen, its time and ID brighten too. Nothing sits
    /// behind its text, so it reads at least as clearly as any other line,
    /// and nothing moves when the selection changes.
    fn finish(&self, line: Line<'static>, entry: &FeedEntry<'_>, first: bool) -> Line<'static> {
        let mut spans = fit(line.spans, self.width);
        // A handled line is muted whole, whatever its spans are; the
        // selected worktree's mark below is the one thing that stays lit.
        if entry.seen {
            for span in &mut spans {
                span.style = theme::dim();
            }
        }
        let lead = if entry.selected {
            if first
                && !entry.seen
                && let [time, _glyph, id, ..] = spans.as_mut_slice()
            {
                time.style = theme::fg(theme::FG_BRIGHT);
                id.style = theme::fg(theme::ACCENT).add_modifier(Modifier::BOLD);
            }
            Span::styled(RELATED, theme::fg(theme::ACCENT))
        } else {
            Span::raw(" ")
        };
        spans.insert(0, lead);
        Line::from(spans)
    }
}

/// Spans cut to `width` cells. A cut line ends in an ellipsis on its last
/// word, wherever the cut falls (in a gap between segments, too).
fn fit(spans: Vec<Span<'static>>, width: usize) -> Vec<Span<'static>> {
    let total: usize = spans.iter().map(|span| span.content.width()).sum();
    if total <= width {
        return spans;
    }
    let mut used = 0;
    let mut kept: Vec<Span<'static>> = Vec::with_capacity(spans.len());
    for span in spans {
        let cells = span.content.width();
        if used + cells < width {
            used += cells;
            kept.push(span);
            continue;
        }
        let room = width - used;
        let cut = truncate_end(&span.content, room);
        // A glyph with no words, or a word cut to a stub (`hi…` for
        // `high`), says nothing: the line ends on the token before it,
        // its glyph going with it. The message's own glyph and headline
        // are always kept.
        let stub = is_glyph(&span) || cut.trim_end_matches('…').trim().width() < STUB_MIN;
        if stub && kept.len() > MESSAGE_START + 1 {
            if kept.last().is_some_and(|last| is_glyph(last)) {
                kept.pop();
            }
        } else {
            kept.push(Span::styled(cut, span.style));
        }
        break;
    }
    // A cut in a gap leaves blank cells and no ellipsis: end on the text.
    while kept.last().is_some_and(|span| !span.content.ends_with('…')) {
        let Some(last) = kept.pop() else { break };
        let trimmed = last.content.trim_end();
        if trimmed.is_empty() {
            continue;
        }
        let room = width - kept.iter().map(|span| span.content.width()).sum::<usize>();
        let text = if trimmed.width() < room {
            format!("{trimmed}…")
        } else {
            let mut text = truncate_end(trimmed, room.saturating_sub(1));
            if !text.ends_with('…') {
                text.push('…');
            }
            text
        };
        kept.push(Span::styled(text, last.style));
        break;
    }
    kept
}

/// The entries a feed shows: a line identical to the one before it from the
/// same source folds into the later one, which counts them. Lines from
/// other sources in between do not keep a repeat apart: the pane says once
/// that a worktree asserted the same thing again.
pub(crate) fn fold_repeats<T>(
    lines: &[T],
    key: impl Fn(&T) -> (&str, &str),
) -> Vec<(usize, usize)> {
    fold_counted(lines, key, |_| 1)
}

/// [`fold_repeats`] over lines that may each stand for several reports
/// already (`reports`), as all activity's folded fetches do.
pub(crate) fn fold_counted<T>(
    lines: &[T],
    key: impl Fn(&T) -> (&str, &str),
    reports: impl Fn(&T) -> usize,
) -> Vec<(usize, usize)> {
    let mut entries: Vec<Option<(usize, usize)>> = Vec::with_capacity(lines.len());
    let mut latest: HashMap<&str, usize> = HashMap::new();
    for (index, line) in lines.iter().enumerate() {
        let (source, text) = key(line);
        let mut repeats = reports(line);
        if let Some(&at) = latest.get(source)
            && let Some((previous, count)) = entries[at]
            && key(&lines[previous]).1 == text
        {
            repeats += count;
            entries[at] = None;
        }
        latest.insert(source, entries.len());
        entries.push(Some((index, repeats)));
    }
    entries.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ratatui::text::Line;
    use unicode_width::UnicodeWidthStr;
    use wt_core::{
        WorktreeId,
        feed::{
            AutomationReport, CredentialHealth, FeedEvent, McpDropped, McpHealth, MergeWhenReady,
            Prompt,
        },
    };

    use crate::{AttentionLine, Board, BoardRow, Model, glyphs, theme};

    fn text(line: &Line<'_>) -> String {
        let text: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        text.strip_prefix(' ')
            .unwrap_or(&text)
            .trim_end()
            .to_owned()
    }

    fn id(text: &str) -> WorktreeId {
        WorktreeId::parse(text).unwrap()
    }

    fn ready() -> FeedEvent {
        FeedEvent::classify(
            "INFO",
            "ready to merge (risk: medium) [blocked on: deploy window] [check owed in staging: find_tasks filters by tag] - MCP tag errors name the rejected tag IDs and list the task's usable tags",
        )
    }

    /// Rows `B2`, `B3`, ... in order, each working on `COZ-<index>`.
    fn model(attention: Vec<AttentionLine>, rows: &[&str]) -> Model {
        Model {
            board: Arc::new(Board {
                rows: rows
                    .iter()
                    .enumerate()
                    .map(|(index, slug)| BoardRow {
                        key: (*slug).into(),
                        slug: (*slug).into(),
                        id: Some(id(&format!("B{}", index + 2))),
                        issue_id: Some(format!("COZ-{index}")),
                        ..Default::default()
                    })
                    .collect(),
                attention,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn a_status_line_carries_each_fact_as_the_board_draws_it() {
        let mut model = model(vec![AttentionLine::of(1_000, "one", ready())], &["one"]);
        let wide = model.output_view(5, 200).1;
        assert_eq!(wide.len(), 1);
        assert_eq!(
            text(&wide[0]),
            format!(
                "00:00Z {} B2 ready to merge  {}  medium  {}  deploy window  {}  staging  MCP tag errors name the rejected tag IDs and list the task's usable tags",
                glyphs::MERGE,
                glyphs::RISK_MEDIUM,
                glyphs::SLASH,
                glyphs::DOT_OUTLINE,
            )
        );
        let spans = &wide[0].spans;
        let style_of = |words: &str| {
            spans
                .iter()
                .find(|span| span.content.contains(words))
                .map(|span| span.style.fg)
                .unwrap()
        };
        // The ID as the list draws it, the ready dot and its headline in
        // one green, risk in its colour, the gate in yellow, the owed stage
        // dim, the note in body gray.
        assert_eq!(style_of("B2"), Some(theme::ID));
        assert_eq!(style_of(glyphs::MERGE), Some(theme::OK));
        assert_eq!(style_of("ready to merge"), Some(theme::OK));
        assert_eq!(style_of(glyphs::RISK_MEDIUM), Some(theme::WARN));
        assert_eq!(style_of("medium"), Some(theme::WARN));
        assert_eq!(style_of("deploy window"), Some(theme::WARN));
        assert_eq!(style_of("staging"), Some(theme::FG_DIM));
        assert_eq!(spans.last().unwrap().style.fg, Some(theme::FG_MID));
        for width in [24, 40, 60] {
            let narrow = model.output_view(5, width).1;
            assert_eq!(narrow.len(), 1, "one row at {width}");
            let shown = text(&narrow[0]);
            assert!(shown.width() <= width - 2, "{shown:?} at {width}");
            assert!(shown.ends_with('…'), "{shown:?} at {width}");
        }
        // A cut never leaves a lone glyph or a stub of a word: the line
        // ends on the last token that still says something.
        for width in 24..120 {
            let shown = text(&model.output_view(5, width).1[0]);
            let Some(body) = shown.strip_suffix('…') else {
                continue;
            };
            // The message, after the time and the glyph and ID.
            let body: String = body.chars().skip("00:00Z ".width() + 4).collect();
            let last = body.rsplit("  ").next().unwrap();
            assert!(
                !last.chars().any(|ch| ch as u32 >= 0xE000) && last.trim().width() >= 2,
                "{shown:?} at {width}"
            );
            assert!(
                last.width() >= super::STUB_MIN || ["×2", "×3"].contains(&last),
                "{shown:?} at {width}"
            );
        }
    }

    /// Every message starts in one column, whoever the line is about: a
    /// row's ID, a removed worktree's logged ID, none at all.
    #[test]
    fn the_message_column_never_moves() {
        let mut model = model(
            vec![
                AttentionLine::of(1_000, "one", ready()),
                AttentionLine::of(
                    2_000,
                    "mcp-feedback",
                    FeedEvent::Mcp {
                        health: McpHealth::Unavailable,
                        detail: Some(
                            "https://api.example/mcp refused the credential (HTTP 401)".into(),
                        ),
                    },
                ),
                AttentionLine {
                    id: Some(id("K7")),
                    ..AttentionLine::of(3_000, "a-removed-worktree", FeedEvent::Removed)
                },
                AttentionLine::of(4_000, "an-old-worktree-with-no-id", FeedEvent::Removed),
                AttentionLine::of(
                    5_000,
                    "issues",
                    FeedEvent::classify("INFO", "#COZ-0: In Review → Completed"),
                ),
                AttentionLine::of(6_000, "wt", FeedEvent::ManagerWaiting),
            ],
            &["one"],
        );
        for width in [48, 80, 150] {
            let lines = model.output_view(10, width).1;
            assert_eq!(lines.len(), 6, "{width}");
            let shown: Vec<String> = lines.iter().map(text).collect();
            // The kind's glyph, a blank, the ID, one space, the message.
            let time = "00:00Z ".width();
            let id = |line: &str| line.chars().skip(time + 2).take(2).collect::<String>();
            for line in &shown {
                let chars: Vec<char> = line.chars().collect();
                assert!(chars[time] as u32 >= 0xE000, "{line:?} at {width}");
                assert_eq!(chars[time + 1], ' ', "{line:?} at {width}");
                assert_eq!(chars[time + 4], ' ', "{line:?} at {width}");
                assert_ne!(chars[time + 5], ' ', "{line:?} at {width}");
            }
            assert_eq!(id(&shown[0]), "B2");
            // A system source leaves the ID blank and names itself.
            assert_eq!(id(&shown[1]), "  ");
            if width > 60 {
                assert!(shown[1].contains("mcp-feedback"), "{shown:#?}");
            }
            // A removed worktree keeps the ID it was logged with.
            assert_eq!(id(&shown[2]), "K7");
            assert!(!shown[2].contains("a-removed"));
            // One that never had an ID is named in the message, dim.
            assert_eq!(id(&shown[3]), "  ");
            if width > 60 {
                assert!(
                    shown[3].contains("removed  an-old-worktree-with-no-id"),
                    "{shown:#?}"
                );
            }
            // A tracker change is about the row working on its issue.
            assert_eq!(id(&shown[4]), "B2");
            assert_eq!(id(&shown[5]), "  ");
        }
        // Where the list drops its IDs the feed drops them too, and the
        // message follows the glyph after two blanks, as a row's title does.
        for width in [48, 80] {
            let lines = model.output_view_ids(10, width, false).1;
            for line in lines.iter().map(text) {
                assert!(!line.contains("B2") && !line.contains("K7"), "{line:?}");
                let chars: Vec<char> = line.chars().collect();
                let time = "00:00Z ".width();
                assert!(chars[time] as u32 >= 0xE000, "{line:?} at {width}");
                assert_eq!(&chars[time + 1..time + 3], &[' ', ' '], "{line:?}");
                assert_ne!(chars[time + 3], ' ', "{line:?} at {width}");
            }
        }
    }

    #[test]
    fn a_status_line_wears_what_the_status_asks_not_the_rows_dot() {
        use wt_core::WorkState;
        let states = [
            WorkState::Todo,
            WorkState::Working,
            WorkState::Review,
            WorkState::NeedsTesting,
            WorkState::NeedsHuman,
            WorkState::Ready,
            WorkState::Verified,
            WorkState::Dropped,
        ];
        let shapes: Vec<&str> = states
            .iter()
            .map(|state| {
                let event = FeedEvent::Status {
                    state: *state,
                    risk: None,
                    blocked_on: None,
                    checks: Vec::new(),
                    note: None,
                };
                let glyph = super::shown(&event, "").glyph;
                assert_eq!(
                    glyph.color,
                    crate::badges::asserted_status_badge(*state, false).color,
                    "{state:?}"
                );
                glyph.glyph
            })
            .collect();
        for (index, shape) in shapes.iter().enumerate() {
            assert!(
                ![glyphs::DOT, glyphs::DOT_OUTLINE].contains(shape),
                "{:?}",
                states[index]
            );
            assert!(!shapes[index + 1..].contains(shape), "{:?}", states[index]);
        }
    }

    #[test]
    fn each_kind_says_its_facts_with_the_boards_glyphs() {
        let conflict = FeedEvent::classify(
            "INFO",
            "Action stopped on a conflict: one / Restack stack: fx/chain-root: a conflict; handed to its agent",
        );
        let lines = [
            (
                FeedEvent::classify("INFO", "moved to MCP feedback"),
                vec![glyphs::SECTION, "moved to MCP feedback"],
            ),
            (
                conflict,
                vec![
                    glyphs::RESTACK,
                    "Restack stack",
                    glyphs::CONFLICT,
                    "fx/chain-root",
                    "conflict, handed to its agent",
                ],
            ),
            (FeedEvent::Removed, vec![glyphs::TRASH, "removed"]),
            (
                FeedEvent::DevCrashed,
                vec![glyphs::BOLT, "dev server crashed"],
            ),
            (
                FeedEvent::classify("INFO", "alice commented: looks good"),
                vec![glyphs::PR_COMMENT, "alice", "looks good"],
            ),
            (
                FeedEvent::classify("INFO", "→ verified - shipped"),
                vec![glyphs::VERIFIED, "verified", "shipped"],
            ),
            (
                FeedEvent::RemovalRefused {
                    reason: "refusing lifecycle operation: one: its agent is not idle".into(),
                },
                vec![glyphs::TRASH, "removal refused", "its agent is not idle"],
            ),
            (
                FeedEvent::Automation {
                    rule: "watch".into(),
                    report: AutomationReport::StillWaiting { minutes: 60 },
                    detail: "another automation".into(),
                },
                vec![
                    glyphs::AUTOMATION,
                    "watch",
                    "still waiting after 60 min",
                    "another automation",
                ],
            ),
            (
                FeedEvent::DeployProbe {
                    stage: "staging".into(),
                    error: "python3 exited with 1".into(),
                },
                vec![
                    glyphs::ROCKET,
                    "staging deploy probe failing",
                    "python3 exited with 1",
                ],
            ),
            (
                FeedEvent::Automation {
                    rule: "issue-in-review-on-merge".into(),
                    report: AutomationReport::Failed,
                    detail: "exit 1 after 3 runs".into(),
                },
                vec![
                    glyphs::AUTOMATION,
                    "issue-in-review-on-merge",
                    "failed",
                    "exit 1 after 3 runs",
                ],
            ),
            (
                FeedEvent::MergeWhenReady {
                    pr: 3806,
                    outcome: MergeWhenReady::GaveUp,
                    error: None,
                },
                vec![
                    glyphs::MERGE_QUEUE,
                    "merge when ready gave up",
                    glyphs::PR_OPEN,
                    "#3806",
                    "required checks never appeared",
                ],
            ),
            (
                FeedEvent::PromptUnconfirmed {
                    slug: "one".into(),
                    prompt: Prompt::Check {
                        stage: "staging".into(),
                    },
                },
                vec![
                    glyphs::SEND,
                    "check prompt not confirmed",
                    glyphs::DOT_OUTLINE,
                    "staging",
                    "not sent again, check the session",
                ],
            ),
            (
                FeedEvent::LateWatches {
                    watches: vec!["wake-up for B2 one, due 02:29PM, 3h late".into()],
                    unjudged: false,
                },
                vec![
                    glyphs::WATCH,
                    "1 timed watch fired late",
                    "nothing was evaluating watches",
                    "wake-up for B2 one, due 02:29PM, 3h late",
                ],
            ),
            (
                FeedEvent::TerminalFailed,
                vec![
                    glyphs::SKILL,
                    "terminal command failed",
                    "F12 starts it again",
                ],
            ),
            (
                FeedEvent::McpDropped {
                    count: 2,
                    why: McpDropped::Malformed,
                },
                vec![
                    glyphs::PLUG,
                    "2 MCP events skipped",
                    "one",
                    "no eventId or name",
                ],
            ),
            (
                FeedEvent::notice("WARN", "something odd"),
                vec![glyphs::NOTICE_WARN, "something odd"],
            ),
        ];
        for (event, parts) in lines {
            let mut model = model(
                vec![AttentionLine::of(1_000, "one", event.clone())],
                &["one"],
            );
            let shown = text(&model.output_view(5, 200).1[0]);
            let mut at = 0;
            for part in &parts {
                let found = shown[at..].find(part);
                assert!(
                    found.is_some(),
                    "{part:?} in order in {shown:?} for {event:?}"
                );
                at += found.unwrap() + part.len();
            }
            // The refusal does not name the worktree the ID column names.
            assert!(!shown.contains("operation: one"), "{shown:?}");
        }
    }

    #[test]
    fn a_question_and_a_failure_wrap_under_the_message_and_progress_does_not() {
        let ask = FeedEvent::classify(
            "INFO",
            "needs you - ASK: Move 4 senders to api.acme.example: Northwind job, the data monitor, the feedback relay and HelpBot",
        );
        let failed = FeedEvent::notice(
            "ERROR",
            "Terminal command failed: the pane closed before the command finished, and nothing reports why",
        );
        let mut model = model(
            vec![
                AttentionLine::of(1_000, "one", ask),
                AttentionLine::of(2_000, "one", failed),
                AttentionLine::of(3_000, "one", ready()),
            ],
            &["one"],
        );
        let shown: Vec<String> = model.output_view(20, 70).1.iter().map(text).collect();
        assert!(shown.len() >= 5, "{shown:#?}");
        // Continuations are a plain indent from the edge, using the width.
        assert!(
            shown[1].starts_with("    ") && !shown[1].starts_with("     "),
            "{shown:#?}"
        );
        assert!(shown[1].width() > 50, "{shown:#?}");
        // Words are never split across rows.
        for line in &shown {
            assert!(!line.trim_end().ends_with('-'), "{shown:#?}");
        }
        assert!(
            shown
                .iter()
                .any(|line| line.contains("Terminal command failed"))
        );
        assert!(shown.last().unwrap().contains("ready to merge"));
        assert!(shown.last().unwrap().ends_with('…'));
    }

    /// A branch too long for a row is cut in the middle, not wrapped.
    #[test]
    fn a_conflict_names_a_long_branch_cut_in_the_middle() {
        let conflict = FeedEvent::classify(
            "INFO",
            "Action stopped on a conflict: one / Restack stack: michael/move-webhook-receiver-and-channel-app-webhook-senders-then-delete-them: a conflict; handed to its agent",
        );
        let mut model = model(vec![AttentionLine::of(1_000, "one", conflict)], &["one"]);
        let shown: Vec<String> = model.output_view(20, 150).1.iter().map(text).collect();
        assert_eq!(shown.len(), 1, "{shown:#?}");
        assert!(
            shown[0].contains("michael/move-webhook-recei…n-delete-them"),
            "{shown:#?}"
        );
        assert!(
            shown[0].ends_with("conflict, handed to its agent"),
            "{shown:#?}"
        );
    }

    #[test]
    fn a_long_headline_starts_the_note_on_the_next_row_and_loses_none_of_it() {
        let failed = FeedEvent::notice(
            "ERROR",
            "A failure whose headline is long enough to fill the row: the pane closed before it finished",
        );
        let mut model = model(vec![AttentionLine::of(1_000, "one", failed)], &["one"]);
        let shown: Vec<String> = model.output_view(20, 52).1.iter().map(text).collect();
        assert!(shown.len() > 1, "{shown:#?}");
        let all = shown
            .iter()
            .map(|line| line.trim())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            all.ends_with("A failure whose headline is long enough to fill the row: the pane closed before it finished"),
            "{shown:#?}"
        );
    }

    #[test]
    fn a_worktree_saying_the_same_thing_again_is_one_row_with_a_count() {
        let mut model = model(
            vec![
                AttentionLine::of(1_000, "one", ready()),
                AttentionLine::of(2_000, "two", FeedEvent::Removed),
                AttentionLine::of(3_000, "one", ready()),
                AttentionLine::of(4_000, "one", ready()),
                AttentionLine::of(5_000, "two", FeedEvent::Removed),
            ],
            &["one", "two"],
        );
        let shown: Vec<String> = model.output_view(10, 150).1.iter().map(text).collect();
        assert_eq!(shown.len(), 2, "{shown:#?}");
        assert!(
            shown[0].starts_with(&format!("00:00Z {} B2 ", glyphs::MERGE))
                && shown[0].contains("ready to merge  ×3"),
            "{shown:#?}"
        );
        assert!(
            shown[1].starts_with(&format!("00:00Z {} B3 ", glyphs::TRASH))
                && shown[1].contains("removed  ×2"),
            "{shown:#?}"
        );
        // Something else from the same worktree in between keeps them apart.
        let mut model = self::model(
            vec![
                AttentionLine::of(1_000, "one", ready()),
                AttentionLine::of(2_000, "one", FeedEvent::DevCrashed),
                AttentionLine::of(3_000, "one", ready()),
            ],
            &["one"],
        );
        assert_eq!(model.output_view(10, 100).1.len(), 3);
    }

    /// An MCP rule's reports are one state: unavailable four times with
    /// four reasons is one row, and arriving again replaces it.
    #[test]
    fn mcp_event_health_folds_into_its_latest_state() {
        let unavailable = |at, why: &str| {
            AttentionLine::of(
                at,
                "mcp-feedback",
                FeedEvent::Mcp {
                    health: McpHealth::Unavailable,
                    detail: Some(why.into()),
                },
            )
        };
        let mut model = model(
            vec![
                unavailable(1_000, "timed out"),
                unavailable(2_000, "token_command python3 failed"),
                unavailable(
                    3_000,
                    "https://api.example/mcp refused the credential (HTTP 401)",
                ),
            ],
            &[],
        );
        let shown: Vec<String> = model.output_view(10, 150).1.iter().map(text).collect();
        assert_eq!(shown.len(), 1, "{shown:#?}");
        assert!(
            shown[0].contains(&format!(
                "{}    MCP credential refused  ×3  mcp-feedback  https://api.example/mcp (HTTP 401)",
                glyphs::PLUG
            )),
            "{shown:#?}"
        );
        let mut lines = Arc::make_mut(&mut model.board).attention.clone();
        lines.push(AttentionLine::of(
            4_000,
            "mcp-feedback",
            FeedEvent::Mcp {
                health: McpHealth::Recovered,
                detail: None,
            },
        ));
        Arc::make_mut(&mut model.board).attention = lines;
        let shown: Vec<String> = model.output_view(10, 150).1.iter().map(text).collect();
        assert_eq!(shown.len(), 1, "{shown:#?}");
        assert!(
            shown[0].contains("MCP events arriving again  after 3 reports  mcp-feedback"),
            "{shown:#?}"
        );
    }

    /// A credential's reports are one state: refused with a new reason is
    /// the same row, and working again replaces it.
    #[test]
    fn a_credential_folds_into_its_latest_state() {
        let line = |at, health, detail: Option<&str>| {
            AttentionLine::of(
                at,
                "issue tracker",
                FeedEvent::Credential {
                    name: "issue tracker".into(),
                    health,
                    detail: detail.map(Into::into),
                },
            )
        };
        let refused = CredentialHealth::Refused;
        let mut model = model(
            vec![
                line(1_000, refused, Some("refresh_token_not_found")),
                line(2_000, refused, Some("run `make fix` to sign in again")),
            ],
            &[],
        );
        let shown: Vec<String> = model.output_view(10, 150).1.iter().map(text).collect();
        assert_eq!(shown.len(), 1, "{shown:#?}");
        assert!(
            shown[0].contains(&format!(
                "{}    issue tracker credential refused  ×2  run `make fix` to sign in again",
                glyphs::KEY
            )),
            "{shown:#?}"
        );
        let mut lines = Arc::make_mut(&mut model.board).attention.clone();
        lines.push(line(3_000, CredentialHealth::Restored, None));
        Arc::make_mut(&mut model.board).attention = lines;
        let shown: Vec<String> = model.output_view(10, 150).1.iter().map(text).collect();
        assert_eq!(shown.len(), 1, "{shown:#?}");
        assert!(
            shown[0].contains("issue tracker credential works again  after 2 reports"),
            "{shown:#?}"
        );

        let mut once = super::tests::model(
            vec![
                line(1_000, refused, None),
                line(2_000, CredentialHealth::Restored, None),
            ],
            &[],
        );
        let shown: Vec<String> = once.output_view(10, 150).1.iter().map(text).collect();
        assert!(
            shown[0].contains("issue tracker credential works again  after 1 report")
                && !shown[0].contains("reports"),
            "{shown:#?}"
        );
    }

    /// Events that may have been lost stay on attention when delivery
    /// recovers after them: a recovery does not undo the loss.
    #[test]
    fn missed_mcp_events_stay_when_delivery_recovers() {
        let health = |at, health, detail: Option<&str>| {
            AttentionLine::of(
                at,
                "mcp-feedback",
                FeedEvent::Mcp {
                    health,
                    detail: detail.map(Into::into),
                },
            )
        };
        let mut model = model(
            vec![
                health(1_000, McpHealth::Unavailable, Some("timed out")),
                health(2_000, McpHealth::Missed, Some("cursor expired")),
                health(3_000, McpHealth::Recovered, None),
            ],
            &[],
        );
        let shown: Vec<String> = model.output_view(10, 150).1.iter().map(text).collect();
        assert!(
            shown
                .iter()
                .any(|line| line.contains("MCP events may be missed")),
            "{shown:#?}"
        );
    }

    /// A stage's probe failing with a new error is the same failure, said
    /// again; another stage's is its own.
    #[test]
    fn a_stages_deploy_probe_folds_into_its_latest_error() {
        let failing = |at, stage: &str, error: &str| {
            AttentionLine::of(
                at,
                "deploy probe",
                FeedEvent::DeployProbe {
                    stage: stage.into(),
                    error: error.into(),
                },
            )
        };
        let mut model = model(
            vec![
                failing(1_000, "staging", "python3 exited with 1"),
                failing(2_000, "production", "python3 exited with 1"),
                failing(3_000, "staging", "HTTP 503"),
            ],
            &[],
        );
        let shown: Vec<String> = model.output_view(10, 150).1.iter().map(text).collect();
        assert_eq!(shown.len(), 2, "{shown:#?}");
        assert!(
            shown[1].contains("staging deploy probe failing  ×2  HTTP 503"),
            "{shown:#?}"
        );
    }

    /// A line about the worktree selected in the list wears a bar in the
    /// padding cell, on every row it wraps to, and brightens its time and
    /// ID. Nothing fills behind it and no text moves.
    #[test]
    fn the_selected_worktrees_lines_wear_a_bar_and_nothing_moves() {
        let mut model = model(
            vec![
                AttentionLine::of(1_000, "one", ready()),
                AttentionLine::of(2_000, "two", FeedEvent::Removed),
                AttentionLine::of(
                    3_000,
                    "issues",
                    FeedEvent::Issue {
                        id: "COZ-2".into(),
                        from: "In Review".into(),
                        to: "Completed".into(),
                    },
                ),
                AttentionLine::from_text(
                    4_000,
                    "one",
                    "ERROR",
                    "action failed: the restack stopped on a conflict and handed it to the agent",
                ),
            ],
            &["one", "two", "six"],
        );
        let body = |lines: &[Line<'_>]| -> Vec<String> {
            lines
                .iter()
                .map(|line| {
                    line.spans
                        .iter()
                        .skip(1)
                        .map(|span| span.content.as_ref())
                        .collect()
                })
                .collect()
        };
        let marked = |line: &Line<'_>| {
            line.spans[0].content == super::RELATED && line.spans[0].style.fg == Some(theme::ACCENT)
        };
        model.selected = Some(1);
        let unrelated = model.output_view(10, 50).1;
        model.selected = Some(0);
        let lines = model.output_view(10, 50).1;
        assert_eq!(body(&lines), body(&unrelated), "the mark moves no text");
        assert!(
            lines
                .iter()
                .flat_map(|line| &line.spans)
                .all(|span| span.style.bg.is_none()),
            "{lines:#?}"
        );
        assert!(marked(&lines[0]));
        assert_eq!(lines[0].spans[1].style.fg, Some(theme::FG_BRIGHT));
        assert_eq!(lines[0].spans[3].style.fg, Some(theme::ACCENT));
        assert!(!marked(&lines[1]));
        assert_eq!(lines[1].spans[1].style, theme::dim());
        // A tracker line belongs to the row working on that issue.
        assert!(!marked(&lines[2]));
        assert!(lines.len() > 4, "the failure wraps: {lines:#?}");
        assert!(lines[3..].iter().all(marked), "{lines:#?}");
        model.selected = Some(2);
        let lines = model.output_view(10, 50).1;
        assert!(!marked(&lines[0]));
        assert!(marked(&lines[2]));
    }

    /// A handled line is muted whole: every span of it, glyphs, facts and
    /// emphasis included, takes the dim style. A seen line about the
    /// selected worktree keeps only its bar; an unseen one keeps the whole
    /// mark and its colours.
    #[test]
    fn a_seen_line_is_muted_whole_and_keeps_only_the_selected_bar() {
        let failed = |at_ms, why: &str| {
            AttentionLine::from_text(at_ms, "two", "ERROR", format!("action failed: {why}"))
        };
        let warned =
            AttentionLine::from_text(1_200, "config", "WARN", "config warning: unknown key");
        let mut model = model(
            vec![
                AttentionLine::of(1_000, "one", ready()),
                failed(1_100, "restack conflict"),
                warned,
                failed(3_000, "push rejected"),
            ],
            &["one", "two"],
        );
        Arc::make_mut(&mut model.board).attention_seen_ms = 2_000;
        model.selected = Some(1);
        let lines = model.output_view(10, 200).1;
        assert_eq!(lines.len(), 5, "{lines:#?}");
        assert!(text(&lines[3]).contains("SEEN"), "{lines:#?}");
        let muted = |line: &Line<'_>, from: usize| {
            for span in line.spans[from..]
                .iter()
                .filter(|span| !span.content.trim().is_empty())
            {
                assert_eq!(span.style, theme::dim(), "{span:?} in {line:?}");
            }
        };
        muted(&lines[0], 0);
        muted(&lines[2], 0);
        // The seen related line: the bar, and nothing else lit.
        assert_eq!(lines[1].spans[0].content, super::RELATED);
        assert_eq!(lines[1].spans[0].style.fg, Some(theme::ACCENT));
        muted(&lines[1], 1);
        // The unseen related line keeps the whole mark and its colours.
        let fresh = &lines[4];
        assert_eq!(fresh.spans[0].content, super::RELATED);
        assert_eq!(fresh.spans[1].style.fg, Some(theme::FG_BRIGHT));
        assert_eq!(fresh.spans[2].style.fg, Some(theme::ERR));
        assert_eq!(fresh.spans[3].style.fg, Some(theme::ACCENT));
    }

    #[test]
    fn a_wrapped_entry_shows_every_word_once_at_any_width() {
        let ask = "ASK: Move 4 senders to the new endpoint: the Cloud Run job, the data monitor, the feedback relay (5 QA channels) and the bot. Which first?";
        let failure = "A failure whose headline is long enough to fill the row: the pane closed before it finished and left the checkout half written";
        let branch =
            "michael/move-webhook-receiver-and-channel-app-webhook-senders-then-delete-them";
        let cases = [
            (
                FeedEvent::classify("INFO", &format!("needs you - {ask}")),
                format!("needs you {ask}"),
                None,
            ),
            (
                FeedEvent::notice("ERROR", failure),
                failure.to_owned(),
                None,
            ),
            (
                FeedEvent::classify(
                    "INFO",
                    &format!(
                        "Action stopped on a conflict: one / Restack stack: {branch}: a conflict; handed to its agent"
                    ),
                ),
                "conflict, handed to its agent".to_owned(),
                Some("michael/move-"),
            ),
        ];
        for (event, expected, kept) in cases {
            let expected: Vec<&str> = expected.split_whitespace().collect();
            let mut model = model(vec![AttentionLine::of(1_000, "one", event)], &["one"]);
            std::sync::Arc::make_mut(&mut model.board)
                .local_times
                .insert(1_000, "06:07PM".into());
            for width in 40..=160 {
                for ids in [true, false] {
                    let rows: Vec<String> = model
                        .output_view_ids(40, width, ids)
                        .1
                        .iter()
                        .map(text)
                        .collect();
                    let words: Vec<&str> =
                        rows.iter().flat_map(|row| row.split_whitespace()).collect();
                    // Only an over-long branch is cut, in its middle.
                    assert!(
                        words.iter().all(|word| !word.ends_with('…')),
                        "{width} {ids}: {rows:#?}"
                    );
                    if let Some(kept) = kept {
                        assert!(
                            words.iter().any(|word| word.starts_with(kept)),
                            "{width} {ids}: {rows:#?}"
                        );
                    }
                    let at = words
                        .windows(expected.len())
                        .position(|window| window == expected.as_slice());
                    assert_eq!(
                        at.map(|at| at + expected.len()),
                        Some(words.len()),
                        "{width} {ids}: {rows:#?}"
                    );
                }
            }
        }
    }
}
