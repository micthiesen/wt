//! What a session is sent, kept as data until the harness edge renders it
//! to the text the agent reads.

use wt_core::WorktreeId;

/// The worktree a message is about, named to the agent as `B4 slug` (the
/// slug alone without an ID).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Subject {
    pub id: Option<WorktreeId>,
    pub slug: String,
}

/// A message as written, and the worktree it is about when that is not the
/// receiving session's own.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Message {
    pub subject: Option<Subject>,
    pub body: String,
}

impl Message {
    pub fn about(subject: Subject, body: impl Into<String>) -> Self {
        Self {
            subject: Some(subject),
            body: body.into(),
        }
    }

    /// The text the agent reads: `[re: B4 slug] body` for a message about
    /// a worktree, `[sender] body` for one with a sender, the body alone
    /// otherwise. A body that opens with a command stays as written, or the
    /// harness would not run it; so does one that opens with `[`, which
    /// already says whom or what it is from.
    pub fn render(&self, sender: Option<&str>) -> String {
        if let Some(subject) = &self.subject {
            let name = wt_core::worktree_display_name(subject.id, &subject.slug);
            return format!("[re: {name}] {}", self.body);
        }
        let Some(sender) = sender.map(str::trim).filter(|sender| !sender.is_empty()) else {
            return self.body.clone();
        };
        if self.body.trim_start().starts_with('[') || is_harness_command(&self.body) {
            return self.body.clone();
        }
        format!("[{sender}] {}", self.body)
    }
}

impl From<&str> for Message {
    fn from(body: &str) -> Self {
        body.to_owned().into()
    }
}

impl From<&String> for Message {
    fn from(body: &String) -> Self {
        body.clone().into()
    }
}

impl From<String> for Message {
    fn from(body: String) -> Self {
        Self {
            subject: None,
            body,
        }
    }
}

/// Whether `text` opens with a command or skill invocation some harness
/// runs: `/name` (Claude, Codex, OpenCode, Pi), `$name` (Codex), `@name`
/// (OpenCode) or `/skill:name` (Pi). One rule for every harness, so a sender
/// cannot break an invocation by stamping it, whichever harness receives it.
pub(crate) fn is_harness_command(text: &str) -> bool {
    let first = text.split_whitespace().next().unwrap_or_default();
    if let Some(skill) = first.strip_prefix("/skill:") {
        return !skill.is_empty() && skill.chars().all(is_name_char);
    }
    let Some(command) = first
        .strip_prefix('/')
        .or_else(|| first.strip_prefix('$'))
        .or_else(|| first.strip_prefix('@'))
    else {
        return false;
    };
    command.starts_with(|c: char| c.is_ascii_lowercase()) && command.chars().all(is_name_char)
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-'
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sent(body: &str, sender: Option<&str>) -> String {
        Message::from(body).render(sender)
    }

    fn about(id: Option<&str>, slug: &str, body: &str) -> String {
        let subject = Subject {
            id: id.map(|id| wt_core::parse_worktree_id(id).unwrap()),
            slug: slug.into(),
        };
        Message::about(subject, body).render(None)
    }

    #[test]
    fn a_sender_is_stamped_ahead_of_plain_text_only() {
        assert_eq!(sent("hello", None), "hello");
        assert_eq!(sent("hello", Some("  ")), "hello");
        assert_eq!(sent("hello", Some("agent")), "[agent] hello");
        assert_eq!(sent("hello", Some(" B4 eng-12 ")), "[B4 eng-12] hello");
        assert_eq!(
            sent("[re: branch] hello", Some("agent")),
            "[re: branch] hello"
        );
        assert_eq!(sent("  [wt] hello", Some("agent")), "  [wt] hello");
        assert_eq!(
            sent("/Users/mike/file", Some("agent")),
            "[agent] /Users/mike/file"
        );
        assert_eq!(sent("/$path", Some("agent")), "[agent] /$path");
        assert_eq!(sent("/skill: now", Some("agent")), "[agent] /skill: now");
        assert_eq!(sent("/Compact", Some("agent")), "[agent] /Compact");
        assert_eq!(sent("Ask @someone", Some("agent")), "[agent] Ask @someone");
    }

    /// Before one rule, a Claude session stamped `[manager] @start` and
    /// `[manager] /skill:start` while every other harness left them alone.
    #[test]
    fn every_harness_invocation_is_delivered_as_written() {
        for command in [
            "  /compact",
            "/start now",
            "$start now",
            "@start now",
            "@acme-test",
            "/skill:start now",
            "/skill:wt_fixture",
        ] {
            assert_eq!(sent(command, Some("manager")), command);
        }
    }

    #[test]
    fn a_message_about_a_worktree_names_it_ahead_of_the_body() {
        assert_eq!(
            about(Some("B4"), "task-1", "@start do the task"),
            "[re: B4 task-1] @start do the task"
        );
        assert_eq!(about(None, "task-1", "ready?"), "[re: task-1] ready?");
        let subject = Subject {
            id: None,
            slug: "task-1".into(),
        };
        assert_eq!(
            Message::about(subject, "ready?").render(Some("wt")),
            "[re: task-1] ready?"
        );
    }
}
