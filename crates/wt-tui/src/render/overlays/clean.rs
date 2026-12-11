//! The cleanup review (`c`): one line per worktree, grouped by why it
//! is kept, drawn from the review the menu was built with.
use ratatui::{
    Frame,
    layout::Rect,
    style::Color,
    text::{Line, Span},
    widgets::Paragraph,
};
use unicode_width::UnicodeWidthStr;

use super::{Hint, Modal, NARROW_WIDTH, centered, hint, max_entry_offset, scrollbar};
use crate::{
    cleanup::{CleanupMark, CleanupReview, KeptGroup, ReviewEntry, ReviewRow},
    glyphs,
    render::text::{truncate_end, wrap},
    theme,
};

/// Widest the review's content grows. Like a log it is wide content, so on
/// a wide terminal it may pass the dialog cap rather than cut its reasons;
/// it is otherwise sized to what it shows.
const WIDEST: usize = 120;
/// The title column is sized to most titles, not the longest: a longer
/// title is cut so reasons stay near the titles they explain.
const TITLE_MIN: usize = 24;
const TITLE_MAX: usize = 48;
/// Cells before a row's title: the marker glyph and two spaces.
const LEAD: usize = 3;
/// Cells between the title column and the reason.
const GAP: usize = 2;
/// The fewest cells a reason keeps beside a long title.
const REASON_MIN: usize = 24;

/// Draws the review in a frame titled `title`, scrolled to the logical line
/// `*scroll`, which is clamped to what can be scrolled to.
pub(super) fn draw(
    frame: &mut Frame<'_>,
    area: Rect,
    title: &str,
    mut hints: Vec<Hint>,
    border: Color,
    review: &CleanupReview,
    scroll: &mut usize,
) {
    if review.expandable() {
        let label = if review.expanded { "less" } else { "details" };
        // Before the last hint, which closes: at short heights only the
        // first and last survive.
        hints.insert(hints.len().saturating_sub(1), hint("V", label));
    }
    let entries = review.entries();
    let desired = entries
        .iter()
        .map(|entry| natural_width(review, entry))
        .max()
        .unwrap_or(0)
        .clamp(56, WIDEST);
    let probe = Modal::new(title, hints.clone());
    let frame_width = frame_width(area, &probe, desired);
    let probe_width = frame_width.saturating_sub(4) as usize;
    let total: usize = rows(review, &entries, probe_width)
        .iter()
        .map(Vec::len)
        .sum();
    let max_body = probe.place(area, desired, usize::MAX / 4, false).height as usize;
    if total + 6 > max_body {
        hints.insert(0, hint("j/k", "scroll"));
    }
    let modal = Modal::new(title, hints).border(border);
    let placed = modal.place(area, desired, total.max(1), false);
    let outer = centered(area, frame_width, placed.height);
    let body = modal.draw(frame, area, outer);
    let (width, visible) = (body.width as usize, body.height as usize);
    if visible == 0 || width == 0 {
        return;
    }
    let rows = rows(review, &entries, width);
    *scroll = (*scroll).min(max_entry_offset(&rows, visible));
    let skipped: usize = rows[..*scroll].iter().map(Vec::len).sum();
    let total: usize = rows.iter().map(Vec::len).sum();
    let lines: Vec<_> = rows
        .into_iter()
        .skip(*scroll)
        .flatten()
        .take(visible)
        .collect();
    frame.render_widget(Paragraph::new(lines), body);
    scrollbar(frame, outer, modal.border, total, skipped, visible);
}

/// The frame's width: the dialog's, or past its cap up to the content on a
/// wide terminal.
fn frame_width(area: Rect, modal: &Modal, desired: usize) -> u16 {
    let placed = modal.place(area, desired, 1, false).width;
    if area.width < NARROW_WIDTH {
        return placed;
    }
    let wanted = u16::try_from(desired + 4).unwrap_or(u16::MAX);
    placed.max(wanted.min(area.width.saturating_sub(4)))
}

fn label(row: &ReviewRow) -> String {
    match &row.host {
        Some(host) => format!("{} · {host}", row.title),
        None => row.title.clone(),
    }
}

fn natural_width(review: &CleanupReview, entry: &ReviewEntry<'_>) -> usize {
    match entry {
        // The full summary gives way to the short one rather than widen
        // the menu.
        ReviewEntry::Summary => review.short_summary().width(),
        ReviewEntry::Host { label, error } => label.width() + error.width() + 18,
        ReviewEntry::Row(row) => {
            LEAD + 1
                + usize::from(with_ids(review)) * crate::badges::ID_CELLS
                + title_width(review)
                + GAP
                + row.phrases.join(", ").width()
        }
        _ => 0,
    }
}

/// Whether any row has an ID, so every row draws the ID column.
fn with_ids(review: &CleanupReview) -> bool {
    review
        .remove
        .iter()
        .chain(review.kept.iter().flat_map(|(_, rows)| rows))
        .any(|row| row.id.is_some())
}

/// The title column's width: three titles in four fit whole, within
/// [`TITLE_MIN`, `TITLE_MAX`], and never wider than the widest title.
fn title_width(review: &CleanupReview) -> usize {
    let mut widths: Vec<usize> = review
        .remove
        .iter()
        .chain(review.kept.iter().flat_map(|(_, rows)| rows))
        .map(|row| label(row).width())
        .collect();
    widths.sort_unstable();
    let Some(&widest) = widths.last() else {
        return 0;
    };
    let most = widths[(widths.len() * 3).div_ceil(4).saturating_sub(1)];
    most.clamp(TITLE_MIN, TITLE_MAX).min(widest)
}

/// Each entry's visual lines at `width`: one per entry, except a host
/// error and an expanded row's reasons, which wrap beneath it.
pub(super) fn rows(
    review: &CleanupReview,
    entries: &[ReviewEntry<'_>],
    width: usize,
) -> Vec<Vec<Line<'static>>> {
    // A Nerd Font glyph measures one cell but paints two; the spare cell
    // keeps a row off the right border.
    let room = width.saturating_sub(LEAD + 1).max(1);
    let widest_reason = entries
        .iter()
        .filter_map(|entry| match entry {
            ReviewEntry::Row(row) => Some(row.phrases.join(", ").width()),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    let titles = title_width(review);
    let ids = with_ids(review);
    // Reasons are what the review is for: past half the room a title
    // gives way before a reason does.
    let column = if titles + GAP + widest_reason <= room {
        titles
    } else {
        titles.min(
            room.saturating_sub(GAP + widest_reason)
                .max(room / 2)
                .min(room.saturating_sub(GAP + REASON_MIN)),
        )
    };
    let mut group = None;
    entries
        .iter()
        .map(|entry| match entry {
            ReviewEntry::Summary => {
                // The headings carry each group's count, so a summary that
                // does not fit drops them rather than wrap.
                let room = width.saturating_sub(1).max(1);
                let full = review.summary();
                let text = if full.width() <= room {
                    full
                } else {
                    truncate_end(&review.short_summary(), room)
                };
                vec![Line::styled(text, theme::bold(theme::FG_BRIGHT))]
            }
            ReviewEntry::Host { label, error } => {
                let text = format!("{label} unavailable: {error}");
                let lead = Span::styled(format!("{}  ", glyphs::CONFLICT), theme::fg(theme::WARN));
                if review.expanded {
                    wrap(&text, room)
                        .into_iter()
                        .enumerate()
                        .map(|(index, text)| {
                            Line::from(vec![
                                if index == 0 {
                                    lead.clone()
                                } else {
                                    Span::raw(" ".repeat(LEAD))
                                },
                                Span::styled(text, theme::fg(theme::WARN)),
                            ])
                        })
                        .collect()
                } else {
                    vec![Line::from(vec![
                        lead,
                        Span::styled(truncate_end(&text, room), theme::fg(theme::WARN)),
                    ])]
                }
            }
            ReviewEntry::Blank => vec![Line::raw("")],
            ReviewEntry::RemoveHeading => {
                group = None;
                vec![Line::styled(
                    format!("Remove · {}", review.remove.len()),
                    theme::bold(theme::OK),
                )]
            }
            ReviewEntry::KeptHeading(kept, count) => {
                group = Some(*kept);
                vec![Line::styled(
                    truncate_end(&kept.heading(*count), width.max(1)),
                    theme::bold(heading_color(*kept)),
                )]
            }
            ReviewEntry::Row(row) => row_lines(
                row,
                group.map(heading_color),
                ids,
                column,
                room,
                review.expanded,
            ),
            ReviewEntry::More(count) => vec![Line::styled(
                format!("{}+{count} more · V shows all", " ".repeat(LEAD)),
                theme::dim(),
            )],
            ReviewEntry::Footnote => {
                wrap(crate::cleanup::RECHECKED, width.saturating_sub(1).max(1))
                    .into_iter()
                    .map(|text| Line::styled(text, theme::dim()))
                    .collect()
            }
        })
        .collect()
}

fn heading_color(group: KeptGroup) -> Color {
    match group {
        KeptGroup::NeedsYou => crate::badges::LandedNeed::Human.color(),
        KeptGroup::Owed | KeptGroup::Changes | KeptGroup::OtherPr | KeptGroup::NeverLands => {
            theme::WARN
        }
        KeptGroup::Unproven | KeptGroup::InProgress => theme::FG_MID,
        KeptGroup::Unreadable => theme::INFO,
    }
}

/// `reason`: the colour of the kept group the row is listed under, which
/// its reason wears so a group reads as one colour.
fn row_lines(
    row: &ReviewRow,
    reason: Option<Color>,
    ids: bool,
    column: usize,
    room: usize,
    expanded: bool,
) -> Vec<Line<'static>> {
    // The ID column, as the list draws it, comes out of the title's room.
    let room = room.saturating_sub(if ids { crate::badges::ID_CELLS } else { 0 });
    let remove = row.mark == CleanupMark::Remove;
    let (glyph, title_style, reason_style) = if remove {
        (
            glyphs::TRASH,
            theme::bold(theme::FG_BRIGHT),
            theme::fg(theme::FG_DIM),
        )
    } else {
        (
            glyphs::SLASH,
            theme::fg(theme::FG_MID),
            theme::fg(reason.unwrap_or_else(|| crate::render::list::mark_color(row.mark))),
        )
    };
    let label = label(row);
    let title = truncate_end(&label, column.min(room).max(1));
    let pad = column.saturating_sub(title.width());
    let reason_room = room.saturating_sub(column + GAP);
    let mut spans = crate::badges::prefix(
        glyph,
        theme::fg(crate::render::list::mark_color(row.mark)),
        row.id,
        ids,
        if remove {
            theme::id(ratatui::style::Style::new())
        } else {
            theme::dim()
        },
    )
    .to_vec();
    spans.push(Span::styled(title, title_style));
    if reason_room > 0 && !row.phrases.is_empty() {
        spans.push(Span::raw(" ".repeat(pad + GAP)));
        spans.push(Span::styled(
            fit_phrases(&row.phrases, reason_room),
            reason_style,
        ));
    }
    let mut lines = vec![Line::from(spans)];
    if expanded {
        let indent = " ".repeat(LEAD + 2);
        for detail in &row.details {
            for (index, text) in wrap(detail, room.saturating_sub(2).max(1))
                .into_iter()
                .enumerate()
            {
                lines.push(Line::from(vec![
                    Span::raw(if index == 0 {
                        format!("{}· ", " ".repeat(LEAD))
                    } else {
                        indent.clone()
                    }),
                    Span::styled(text, theme::dim()),
                ]));
            }
        }
    }
    lines
}

/// The phrases that fit in `width`, joined by commas, counting the rest:
/// `staging check due, 2 files changed … +2`. When not even the first fits,
/// it is cut with an ellipsis and the count still shows.
pub(super) fn fit_phrases(phrases: &[String], width: usize) -> String {
    for shown in (1..=phrases.len()).rev() {
        let rest = phrases.len() - shown;
        let mut text = phrases[..shown].join(", ");
        if rest > 0 {
            text.push_str(&format!(" … +{rest}"));
        }
        if text.width() <= width {
            return text;
        }
    }
    let rest = phrases.len().saturating_sub(1);
    let count = if rest > 0 {
        format!(" +{rest}")
    } else {
        String::new()
    };
    let first = phrases.first().map_or("", String::as_str);
    let cut = truncate_end(first, width.saturating_sub(count.width()).max(1));
    if cut.width() + count.width() <= width {
        format!("{cut}{count}")
    } else {
        truncate_end(first, width)
    }
}

#[cfg(test)]
mod tests;
