//! Problem reports: what an agent says is wrong with its tools or
//! environment (`wt mark --problem`), kept so a fault nobody was watching for
//! is found by reading one file instead of by accident.

use std::{
    fs::OpenOptions,
    io::Write,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

/// A report is one line, long enough for the command, its output and what
/// was expected instead.
pub const PROBLEM_TEXT_MAX: usize = 2_000;
/// `wt doctor` lists reports; the file and the wt session have the whole text.
const DOCTOR_TEXT_MAX: usize = 200;
/// The same report again inside this window is recorded and not sent again:
/// several sessions hitting one fault, or one agent retrying, would each
/// start a turn in the wt session.
const REPEAT_WINDOW_MS: u64 = 3_600_000;
/// How far back `wt doctor` counts reports, and how many it prints.
const SHOWN_FOR_MS: u64 = 7 * 24 * 3_600_000;
const SHOWN_MAX: usize = 5;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    pub at_ms: u64,
    pub text: String,
    /// `WT_AGENT` of the reporter; a person has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// The worktree it was reported from, when there was one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    #[serde(default)]
    pub cwd: String,
    /// The wt version the reporter ran.
    #[serde(default)]
    pub version: String,
}

pub fn record_path(log_dir: &Path) -> PathBuf {
    log_dir.join("problems.jsonl")
}

/// The report as stored: terminal controls removed, every line break and run
/// of spaces one space, cut to [`PROBLEM_TEXT_MAX`] characters.
pub fn problem_text(input: &str) -> String {
    let lines = wt_core::sanitize_terminal_lines(input);
    let text = lines.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= PROBLEM_TEXT_MAX {
        return text;
    }
    let mut cut: String = text.chars().take(PROBLEM_TEXT_MAX - 1).collect();
    cut.push('…');
    cut
}

/// Add one report. A single short append, so reporters in several sessions
/// never rewrite each other's lines.
pub fn append(path: &Path, problem: &Problem) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut line = serde_json::to_string(problem)?;
    line.push('\n');
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(line.as_bytes())
}

/// Reports from the last week, oldest first. A missing file is no reports,
/// and a line this build cannot read is skipped.
pub fn recent(path: &Path, now_ms: u64) -> Vec<Problem> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<Problem>(line).ok())
        .filter(|problem| now_ms.saturating_sub(problem.at_ms) <= SHOWN_FOR_MS)
        .collect()
}

/// Whether this report goes to the wt session as well as the file: there is
/// a wt checkout to host one, the reporter is not that session, and the same
/// text was not reported in the last hour. `earlier` is the file as it was
/// before this report.
pub fn delivers(problem: &Problem, earlier: &[Problem], wt_source: Option<&Path>) -> bool {
    let Some(source) = wt_source.filter(|path| path.is_dir()) else {
        return false;
    };
    if problem.by.as_deref() == Some("wt") || Path::new(&problem.cwd).starts_with(source) {
        return false;
    }
    !earlier.iter().any(|seen| {
        seen.text == problem.text && problem.at_ms.saturating_sub(seen.at_ms) <= REPEAT_WINDOW_MS
    })
}

/// The report as the wt session reads it. `who` names the reporter.
pub fn session_message(problem: &Problem, who: &str, record: &Path) -> String {
    format!(
        "[wt problem] from {who} (wt {}, in {}): {}\nRecorded in {}. Fix it, or decline it when it does not earn its place; a fault in that project's own environment or credentials stays in the file for its owner. Reply to the reporter only when it is blocked, or has to undo a workaround or retest.",
        problem.version,
        problem.cwd,
        problem.text,
        record.display()
    )
}

/// What `wt doctor` says about the reports: nothing when there are none.
pub fn doctor_lines(path: &Path, now_ms: u64) -> Vec<String> {
    let recent = recent(path, now_ms);
    if recent.is_empty() {
        return Vec::new();
    }
    let mut lines = vec![format!(
        "info problems: {} reported in the last 7 days ({})",
        recent.len(),
        path.display()
    )];
    lines.extend(recent.iter().rev().take(SHOWN_MAX).map(|problem| {
        let age = now_ms.saturating_sub(problem.at_ms) as i64;
        let who = problem
            .slug
            .as_deref()
            .or(problem.by.as_deref())
            .unwrap_or("a person");
        let mut text: String = problem.text.chars().take(DOCTOR_TEXT_MAX).collect();
        if text.len() < problem.text.len() {
            text.push('…');
        }
        format!("  {} ago, {who}: {text}", super::automations::ago(age))
    }));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn problem(at_ms: u64, text: &str, slug: Option<&str>) -> Problem {
        Problem {
            at_ms,
            text: text.to_owned(),
            by: slug.map(str::to_owned),
            slug: slug.map(str::to_owned),
            cwd: "/w/one".into(),
            version: "0.0.0".into(),
        }
    }

    #[test]
    fn a_report_is_one_bounded_line_without_terminal_controls() {
        assert_eq!(
            problem_text("  pnpm install\n exited 1 \u{1b}[31mwith\u{1b}[0m   no output\n"),
            "pnpm install exited 1 with no output"
        );
        assert_eq!(problem_text(" \n "), "");
        let long = problem_text(&"x".repeat(PROBLEM_TEXT_MAX + 400));
        assert_eq!(long.chars().count(), PROBLEM_TEXT_MAX);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn a_report_reaches_the_wt_session_once_and_never_from_that_session() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("wt");
        std::fs::create_dir_all(&source).unwrap();
        let hour = 3_600_000;
        let report = problem(10 * hour, "wt wait green returned early", Some("one"));

        assert!(delivers(&report, &[], Some(&source)));
        // No wt checkout to host a session: the file is the only place.
        assert!(!delivers(&report, &[], None));
        assert!(!delivers(&report, &[], Some(&root.path().join("gone"))));
        // The wt session fixes what it finds; it does not message itself.
        let own = Problem {
            by: Some("wt".into()),
            ..report.clone()
        };
        assert!(!delivers(&own, &[], Some(&source)));
        let inside = Problem {
            cwd: source.join("crates").display().to_string(),
            ..report.clone()
        };
        assert!(!delivers(&inside, &[], Some(&source)));
        // A second session hitting the same fault is recorded, not sent.
        let same = problem(
            10 * hour - 60_000,
            "wt wait green returned early",
            Some("two"),
        );
        assert!(!delivers(
            &report,
            std::slice::from_ref(&same),
            Some(&source)
        ));
        let stale = problem(8 * hour, "wt wait green returned early", Some("two"));
        let other = problem(10 * hour - 60_000, "something else", Some("two"));
        assert!(delivers(&report, &[stale, other], Some(&source)));

        let message = session_message(&report, "B4 one", Path::new("/logs/problems.jsonl"));
        assert!(message.starts_with(
            "[wt problem] from B4 one (wt 0.0.0, in /w/one): wt wait green returned early\n"
        ));
        assert!(message.contains("Recorded in /logs/problems.jsonl."));
    }

    #[test]
    fn doctor_lists_the_weeks_reports_newest_first_and_says_nothing_without_any() {
        let root = tempfile::tempdir().unwrap();
        let path = record_path(&root.path().join("logs"));
        let day = 24 * 3_600_000;
        let now = 30 * day;
        assert!(doctor_lines(&path, now).is_empty());

        append(
            &path,
            &problem(now - 8 * day, "too old to show", Some("one")),
        )
        .unwrap();
        assert!(doctor_lines(&path, now).is_empty());

        for hour in (1..=6).rev() {
            let slug = (hour != 1).then_some("two");
            append(
                &path,
                &problem(now - hour * 3_600_000, &format!("failure {hour}"), slug),
            )
            .unwrap();
        }
        // A line from a build that wrote something else is not a report.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"not json\n")
            .unwrap();

        let lines = doctor_lines(&path, now);
        assert_eq!(
            lines[0],
            format!(
                "info problems: 6 reported in the last 7 days ({})",
                path.display()
            )
        );
        assert_eq!(
            &lines[1..],
            [
                "  1h ago, a person: failure 1",
                "  2h ago, two: failure 2",
                "  3h ago, two: failure 3",
                "  4h ago, two: failure 4",
                "  5h ago, two: failure 5",
            ]
        );
    }
}
