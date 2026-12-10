//! The pane for a review request.

use super::*;

pub(super) fn review_lines(review: &ReviewRequestRow, width: usize) -> Vec<Line<'static>> {
    let mut lines = title_lines(&review.title, None, width);
    lines.push(Line::default());
    let label_width = "branch".len() + 2;
    let value_width = width.saturating_sub(label_width).max(1);
    let row = |label: &str, value: Spans| {
        let mut spans = vec![label_span(label, label_width)];
        spans.extend(value);
        fit_line(spans, width)
    };
    let (glyph, color, state) = if review.draft {
        (glyphs::PR_DRAFT, theme::FG_DIM, "draft")
    } else {
        (glyphs::PR_OPEN, theme::ACCENT_ALT, "ready")
    };
    lines.push(row("state", glyph_text(glyph, state, color)));
    if !review.branch.is_empty() {
        lines.push(row(
            "branch",
            vec![Span::styled(
                truncate_end(&review.branch, value_width),
                theme::fg(theme::FG),
            )],
        ));
    }
    if !review.author.is_empty() {
        lines.push(row(
            "author",
            vec![Span::styled(
                format!("@{}", review.author),
                theme::fg(theme::FG),
            )],
        ));
    }
    if let Some(checks) = badges::check_badge(review.checks) {
        let text = match review.checks {
            CheckState::Pass => "passing",
            CheckState::Fail => "failing",
            _ => "pending",
        };
        lines.push(row("checks", glyph_text(checks.glyph, text, checks.color)));
    }
    for (index, detail) in review.details.iter().enumerate() {
        for (part, line) in wrap(detail, value_width).into_iter().enumerate() {
            let label = if index == 0 && part == 0 { "info" } else { "" };
            lines.push(row(
                label,
                vec![Span::styled(line, theme::fg(theme::FG_MID))],
            ));
        }
    }
    lines.push(Line::default());
    lines.push(Line::styled(truncate_end(&review.url, width), theme::dim()));
    lines.push(Line::styled(
        truncate_end("w checkout · p open PR · d dismiss", width),
        theme::dim(),
    ));
    lines
}
