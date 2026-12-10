//! The blocks under a worktree's facts: rebase and conflicts, another
//! PR on the branch, and PR comments.

use super::*;

/// Conflicting files listed before collapsing into a `+N more` tail.
const MAX_CONFLICT_FILES: usize = 8;

/// Cells a block's glyph slot takes; its wrapped header and its file list
/// both start past it.
const HANG: usize = 3;

/// `glyph  text`, wrapped so continuation lines start under the text.
fn hanging_header(badge: badges::Badge, text: &str, width: usize) -> Vec<Line<'static>> {
    wrap(text, width.saturating_sub(HANG))
        .into_iter()
        .enumerate()
        .map(|(index, line)| {
            let line = if index == 0 {
                format!("{}  {line}", badge.glyph)
            } else {
                format!("{:HANG$}{line}", "")
            };
            Line::styled(line, theme::fg(badge.color))
        })
        .collect()
}

/// The rebase lifecycle as a block: restacking, mid-rebase, or a branch
/// that will not rebase cleanly onto its base (with the clashing files).
pub(super) fn rebase_block(
    row: &BoardRow,
    policy: &DisplayPolicy,
    width: usize,
) -> Vec<Line<'static>> {
    let session_state = badges::row_session_activity(row, policy).map(|(_, state)| state);
    let Some(badge) = badges::rebase_badge(row, session_state.as_ref()) else {
        return Vec::new();
    };
    let header = |text: String| hanging_header(badge, &text, width);
    let files = |files: &[String], lines: &mut Vec<Line<'static>>| {
        for file in files.iter().take(MAX_CONFLICT_FILES) {
            lines.push(Line::styled(
                format!(
                    "{:HANG$}{}",
                    "",
                    truncate_start(file, width.saturating_sub(HANG))
                ),
                theme::dim(),
            ));
        }
        if files.len() > MAX_CONFLICT_FILES {
            lines.push(Line::styled(
                format!("   +{} more", files.len() - MAX_CONFLICT_FILES),
                theme::dim(),
            ));
        }
    };
    if let Some(busy) = row.busy.as_ref().filter(|busy| busy.op == "restack") {
        let phase = if busy.label.is_empty() {
            "running"
        } else {
            busy.label.as_str()
        };
        return header(format!("Restacking ({phase})"));
    }
    if row.git.rebasing || !row.git.conflict_files.is_empty() {
        let mut lines =
            header("Mid-rebase: resolve and continue in this worktree (/restack)".into());
        files(&row.git.conflict_files, &mut lines);
        return lines;
    }
    let base = row_base(row).unwrap_or("its base");
    let base = base.strip_prefix("origin/").unwrap_or(base);
    let resolving = badge.glyph != glyphs::CONFLICT;
    let head = if resolving {
        format!("Resolving conflict with {base} in the session")
    } else {
        format!("Won't rebase cleanly onto {base}")
    };
    let conflicts = row.git.base_conflicts.as_deref().unwrap_or_default();
    let count = conflicts.len();
    let mut lines = header(format!(
        "{head} · {count} conflicting file{}",
        if count == 1 { "" } else { "s" }
    ));
    files(conflicts, &mut lines);
    lines
}

/// The worktree holds more than its own pull request: the other branches
/// its checkout has been on that carry, or may carry, one with no row.
pub(super) fn other_prs_block(row: &BoardRow, width: usize) -> Vec<Line<'static>> {
    let others: Vec<String> = row
        .other_prs
        .iter()
        .filter(|other| other.unsettled())
        .map(crate::OtherPrView::label)
        .collect();
    if others.is_empty() {
        return Vec::new();
    }
    wrap(
        &format!(
            "{} Holds more than one PR: also {}",
            glyphs::PAUSE,
            others.join(", ")
        ),
        width,
    )
    .into_iter()
    .map(|line| Line::styled(line, theme::fg(theme::WARN)))
    .collect()
}

/// The PR's human conversation, newest first, then a count of unresolved
/// review threads whose bodies are not inlined.
pub(super) fn comment_lines(pr: &PrPresentation, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for comment in &pr.comments {
        lines.push(Line::default());
        let mut meta = vec![Span::styled(
            format!("@{}", comment.author),
            Style::new().fg(theme::FG).add_modifier(Modifier::BOLD),
        )];
        if let Some(age) = &comment.age {
            meta.push(Span::styled(format!(" · {age} ago"), theme::dim()));
        }
        lines.push(fit_line(meta, width));
        lines.extend(
            wrap(comment.body.trim(), width)
                .into_iter()
                .map(|line| Line::styled(line, theme::fg(theme::FG))),
        );
    }
    if pr.unresolved_threads > 0 {
        lines.push(Line::default());
        lines.push(Line::styled(
            format!(
                "+{}{} unresolved {}",
                pr.unresolved_threads,
                if pr.unresolved_threads_more {
                    " or more"
                } else {
                    ""
                },
                if pr.unresolved_threads == 1 && !pr.unresolved_threads_more {
                    "thread"
                } else {
                    "threads"
                }
            ),
            theme::dim(),
        ));
    }
    lines
}

#[cfg(test)]
#[path = "blocks_tests.rs"]
mod tests;
