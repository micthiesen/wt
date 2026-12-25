//! The details pane for the selected row, review request, or folded section.
//!
//! Layout follows a churn-rate order: stable identity at the top (title,
//! work status), then one definition row per configured `[ui].rows` group
//! with right-aligned dim labels, then the dynamic blocks (rebase and
//! conflicts, paused automations, session summary, prose details, PR
//! comments). Every line is pre-wrapped to the pane width here so the
//! paragraph never re-wraps, which keeps cell accounting and scroll exact.
//!
//! Glyphs and colors come from `badges` so the same fact wears the same
//! icon here and in the list.

use ratatui::{
    Frame,
    layout::{Margin, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState},
};
use unicode_width::UnicodeWidthStr;
use wt_core::WorkState;

use super::text::{age, now_ms, truncate_end, truncate_start, wrap};
// Submodules name these render siblings as `super::list` and `super::text`.
use super::{decision, list, text};
use crate::{
    BoardRow, BoardSection, CheckState, DisplayPolicy, GuideView, LocalStamp, Model, OwedView,
    PrPresentation, PreparedDetailGroup, ReviewState, SessionView, WatchConditionView, WatchTruth,
    badges, glyphs,
    model::{Decision, DecisionKind},
    theme,
};

mod blocks;
mod cells;
mod facts;
mod landed;
mod note;
pub(crate) use note::split_note_sections;
mod owed;
mod section;
mod status;
#[cfg(test)]
mod test_support;

use self::blocks::*;
use self::cells::*;
use self::facts::*;
use self::landed::*;
use self::note::*;
use self::owed::*;
use self::section::*;
use self::status::*;

pub(crate) use self::cells::wrap_spans;
#[cfg(test)]
pub(crate) use self::section::section_rollup_lines;
#[cfg(test)]
pub(crate) use self::status::work_status_lines;

type Spans = Vec<Span<'static>>;
/// The controller's local labels for instants (`Board::history_times`).
type Times = std::collections::BTreeMap<u64, LocalStamp>;

pub(crate) fn render(frame: &mut Frame<'_>, model: &mut Model, area: Rect) {
    let title = pane_title(model);
    let pending = model
        .selected_row()
        .map(|row| super::status::row_pending(model, &row.key))
        .unwrap_or_default();
    let pending = super::status::pending_chip(&pending, ratatui::style::Style::new());
    let pending_width: usize = pending
        .iter()
        .map(|span| unicode_width::UnicodeWidthStr::width(span.content.as_ref()) + 1)
        .sum();
    // A row's border names it by its ID, then its slug: the marker is on
    // the selected row beside it.
    let lead = model
        .selected_row()
        .filter(|row| !row.slug.is_empty())
        .map(|row| match row.host {
            None => badges::id_lead(
                row.id.map(|id| id.to_string()),
                false,
                theme::id(ratatui::style::Style::new()),
            ),
            Some(_) => badges::id_lead(
                row.hosted_id
                    .as_ref()
                    .map(wt_core::HostedWorktreeId::on_host),
                true,
                theme::id(ratatui::style::Style::new()),
            ),
        })
        .unwrap_or_default();
    let lead_width: usize = lead
        .iter()
        .map(|span| unicode_width::UnicodeWidthStr::width(span.content.as_ref()))
        .sum();
    let title = truncate_end(
        &title,
        usize::from(area.width).saturating_sub(6 + pending_width + lead_width),
    );
    // A row's details reflect only its own host's sources.
    let block = match model.selected_row() {
        Some(row) => super::status::row_pane(
            lead,
            title,
            pending,
            row.host.as_deref(),
            super::status::DETAILS,
            model,
        ),
        None => super::status::pane_with(title, pending, super::status::DETAILS, model),
    };
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 3 || inner.height == 0 {
        return;
    }
    // One cell of padding each side; the right one doubles as the
    // scrollbar's gutter so a thumb never sits on text. A blank first line
    // keeps the title off the border however long the content is; it
    // scrolls away with the content, and a pane of three rows or fewer
    // spends them all on content.
    let mut content = inner.inner(Margin {
        vertical: 0,
        horizontal: 1,
    });
    let width = usize::from(content.width).max(1);
    let full_height = usize::from(content.height);
    // What the row waits on the person for takes the pane: a prompt in place
    // of the details, an ask under them, as they are what it is about.
    model.decisions.pane = (width, full_height);
    let decision = model
        .selected_place()
        .and_then(|place| model.decision_of(&place));
    let shown = decision
        .as_ref()
        .filter(|decision| decision::fits(model, decision, width, full_height));
    let is_prompt = |decision: &Decision| matches!(decision.kind, DecisionKind::Prompt { .. });
    let choices = shown.map(|shown| decision::choices(model, shown, width));
    let mut lines = match (&decision, shown) {
        (Some(prompt), Some(_)) if is_prompt(prompt) => decision::body(model, prompt, width),
        (Some(hidden), None) => {
            let mut lines = decision::pointer(hidden, width);
            lines.extend(build(model, width, full_height));
            lines
        }
        _ => build(model, width, full_height),
    };
    model.details_more = expandable(model);
    let pinned_rows = choices.as_ref().map_or(0, |choices| choices.len() + 1);
    // A prompt takes the blank row over its text only when it has it to spare.
    let spare = !shown.is_some_and(is_prompt) || lines.len() + pinned_rows < full_height;
    if content.height > 3 && spare {
        lines.insert(0, Line::default());
    }
    let pinned_area = Rect {
        y: content.y + content.height - pinned_rows as u16,
        height: pinned_rows as u16,
        ..content
    };
    content.height -= pinned_rows as u16;
    // A section's key hint is its last line, pinned to the pane's bottom
    // row: it never scrolls out of sight and does not float mid-pane under
    // a short list.
    let section_view = model.selected_row().is_none() && model.selected_section().is_some();
    if section_view && content.height > 2 {
        let overflows = lines.len() > usize::from(content.height);
        let hint = lines.pop().unwrap_or_default();
        if overflows && lines.last().is_some_and(|line| line.width() == 0) {
            lines.pop();
        }
        content.height -= 1;
        frame.render_widget(
            Paragraph::new(hint),
            Rect {
                y: content.y + content.height,
                height: 1,
                ..content
            },
        );
    }
    let prompt = shown.filter(|shown| is_prompt(shown)).map(|shown| {
        (
            shown.id.clone(),
            model.decisions.draft(&shown.id).done.len(),
        )
    });
    if prompt != model.decisions.pane_scrolled {
        model.details_scroll = 0;
        model.decisions.pane_scrolled = prompt;
    }
    let height = usize::from(content.height);
    let max_scroll = lines.len().saturating_sub(height);
    let scroll = usize::from(model.details_scroll).min(max_scroll);
    model.details_scroll = u16::try_from(scroll).unwrap_or(u16::MAX);
    let total = lines.len();
    if let (Some(shown), Some(choices)) = (shown, choices) {
        let below = if is_prompt(shown) {
            max_scroll - scroll
        } else {
            0
        };
        decision::pinned(
            frame,
            decision::rule(below, false, width),
            choices,
            pinned_area,
        );
        decision::drew(model, shown.id.clone());
    }
    model.hyperlinks.extend(link_areas(&lines, scroll, content));
    frame.render_widget(
        Paragraph::new(lines).scroll((model.details_scroll, 0)),
        content,
    );
    if let Some(url) = model
        .selected_row()
        .filter(|_| model.board.display.guides)
        .and_then(|row| row.guide.as_ref())
        .map(|guide| guide.url.clone())
        && let Some(link) = guide_link(frame.buffer_mut(), content)
    {
        model.hyperlinks.push(super::Hyperlink { area: link, url });
    }
    if total > height {
        let mut state = ScrollbarState::new(max_scroll).position(scroll);
        frame.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .track_symbol(Some("│"))
                .track_style(theme::fg(theme::BORDER))
                .thumb_symbol("┃")
                .thumb_style(theme::fg(theme::FG_DIM)),
            area.inner(Margin {
                vertical: 1,
                horizontal: 0,
            }),
            &mut state,
        );
    }
}

/// Where each web address in `lines` lands when they are drawn from line
/// `scroll` into `area`, one rectangle per row it covers. A link is the
/// run of link-styled spans [`linked_at`] made: a part that does not start
/// an address and is the first on its line continues the part that ended
/// the line before, so a wrapped address opens whole from any of its rows.
fn link_areas(lines: &[Line<'_>], scroll: usize, area: Rect) -> Vec<super::Hyperlink> {
    let style = link_style();
    // Each address with its parts: line, column and width.
    type Parts = Vec<(usize, usize, usize)>;
    let mut links: Vec<(String, Parts)> = Vec::new();
    let mut open = false;
    for (index, line) in lines.iter().enumerate() {
        let continues = std::mem::take(&mut open);
        if matches!(
            line.alignment,
            Some(ratatui::layout::Alignment::Center | ratatui::layout::Alignment::Right)
        ) {
            continue;
        }
        let last = line.spans.iter().rposition(|span| !span.content.is_empty());
        let mut first = true;
        let mut x = 0;
        for (at, span) in line.spans.iter().enumerate() {
            let width = span.content.width();
            if span.style == style && width > 0 {
                let part = (index, x, width);
                let text = span.content.as_ref();
                if text.starts_with("https://") || text.starts_with("http://") {
                    links.push((text.to_owned(), vec![part]));
                    open = last == Some(at);
                } else if first
                    && continues
                    && let Some((url, parts)) = links.last_mut()
                {
                    url.push_str(text);
                    parts.push(part);
                    open = last == Some(at);
                }
                first = false;
            }
            x += width;
        }
    }
    let rows = scroll..scroll + usize::from(area.height);
    let mut areas = Vec::new();
    for (url, parts) in links {
        for (line, x, width) in parts {
            if !rows.contains(&line) {
                continue;
            }
            let (Ok(x), Ok(y)) = (u16::try_from(x), u16::try_from(line - scroll)) else {
                continue;
            };
            if x >= area.width {
                continue;
            }
            let width = u16::try_from(width).unwrap_or(u16::MAX).min(area.width - x);
            areas.push(super::Hyperlink {
                area: Rect::new(area.x + x, area.y + y, width, 1),
                url: url.clone(),
            });
        }
    }
    areas
}

fn pane_title(model: &Model) -> String {
    if let Some(row) = model.selected_row() {
        // The prefix before it carries the ID (`render`).
        return if row.slug.is_empty() {
            "details".into()
        } else {
            row.slug.clone()
        };
    }
    if let Some(section) = model.selected_section() {
        return format!("{} · {}", section.title, section.rows.len());
    }
    "details".into()
}

/// An ask's note on its own, as the row's status block draws it.
pub(super) fn note_text(note: &str, width: usize) -> Vec<Line<'static>> {
    note_lines(note, badges::work_state_color(WorkState::NeedsHuman), width)
}

fn build(model: &Model, width: usize, height: usize) -> Vec<Line<'static>> {
    if let Some(row) = model.selected_row() {
        return row_lines(row, model, width);
    }
    if let Some(section) = model.selected_section() {
        return section_lines(section, model, width, height);
    }
    if model.item_count() == 0
        && !super::status::status(model, super::status::LIST).loading
        && !matches!(model.source_state, wt_runtime::SourceState::Empty)
    {
        return super::text::wrap(
            "Each worktree is a branch with its own checkout. Its pull request, checks, agent session and status show here.",
            width,
        )
        .into_iter()
        .map(|line| Line::styled(line, theme::dim()))
        .collect();
    }
    vec![Line::styled("No worktree selected.", theme::dim())]
}

#[cfg(test)]
#[path = "details/render_tests.rs"]
mod tests;
