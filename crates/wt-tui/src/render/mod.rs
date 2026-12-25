//! Frame composition: title bar, list, details, activity, footer, overlays.
//! Rendering reads only the prepared snapshot and model state.

mod board_search;
mod command_line;
mod decision;
pub(crate) use decision::{fits as decision_fits, session_glyph};
pub(crate) mod details;
#[cfg(any(test, feature = "testing"))]
pub(crate) mod frame_cost;
pub(crate) mod list;
mod overlays;
pub(crate) use overlays::{automation_line_count, help_stops};
pub(crate) mod status;
pub(crate) mod text;
mod textarea;
pub(crate) mod timeline;
mod whats_new;

use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Paragraph},
};
use unicode_width::UnicodeWidthStr;
use wt_runtime::SourceState;

use crate::{Interaction, Model, badges, glyphs, theme};
pub(crate) use list::shows_ids;
use text::truncate_end;

/// The details pane never grows past this many rows; the activity pane takes
/// the rest of the right column.
const DETAILS_MAX: u16 = 20;
const ACTIVITY_MIN: u16 = 7;
/// The full-width activity pane stops at 12 lines of content (plus its
/// border); a taller terminal grows the list and details above it instead.
const FULL_WIDTH_ACTIVITY_MAX: u16 = 14;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Panes {
    pub header: Rect,
    pub list: Rect,
    pub details: Rect,
    pub activity: Rect,
    pub footer: Rect,
}

/// List width tracks the terminal but stays within 32..=60 cells, so the
/// details pane gets the space on wide terminals. Below 60 columns the panes
/// stack vertically instead of squeezing both.
pub(crate) fn panes(area: Rect, full_width_activity: bool) -> Panes {
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(area);
    if area.width < 60 {
        let [list, right] =
            Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(body);
        let [details, activity] =
            Layout::vertical([Constraint::Percentage(65), Constraint::Percentage(35)]).areas(right);
        return Panes {
            header,
            list,
            details,
            activity,
            footer,
        };
    }
    let list_width = ((u32::from(area.width) * 44 / 100) as u16).clamp(32, 60);
    let activity_height = body.height.saturating_sub(DETAILS_MAX).max(ACTIVITY_MIN);
    if full_width_activity {
        let activity_height = activity_height.min(FULL_WIDTH_ACTIVITY_MAX);
        let [top, activity] = Layout::vertical([
            Constraint::Length(body.height.saturating_sub(activity_height)),
            Constraint::Min(0),
        ])
        .areas(body);
        let [list, details] =
            Layout::horizontal([Constraint::Length(list_width), Constraint::Min(0)]).areas(top);
        return Panes {
            header,
            list,
            details,
            activity,
            footer,
        };
    }
    let [list, right] =
        Layout::horizontal([Constraint::Length(list_width), Constraint::Min(0)]).areas(body);
    let [details, activity] = Layout::vertical([
        Constraint::Length(right.height.saturating_sub(activity_height)),
        Constraint::Min(0),
    ])
    .areas(right);
    Panes {
        header,
        list,
        details,
        activity,
        footer,
    }
}

/// One row of on-screen text that the terminal should show as a link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Hyperlink {
    pub area: Rect,
    pub url: String,
}

pub(crate) fn render(frame: &mut Frame<'_>, model: &mut Model) {
    model.hyperlinks.clear();
    model.drop_settled_asks();
    model.decisions.begin_frame();
    draw(frame, model);
    let covered = model.layer_open() && !matches!(model.interaction, Interaction::Decision(_));
    model
        .decisions
        .end_frame(covered, tokio::time::Instant::now());
}

fn draw(frame: &mut Frame<'_>, model: &mut Model) {
    let area = frame.area();
    frame.render_widget(
        Block::new().style(Style::new().bg(theme::BG).fg(theme::FG)),
        area,
    );
    if area.width < 20 || area.height < 5 {
        frame.render_widget(
            Paragraph::new("Resize terminal to view wt").style(theme::dim()),
            area,
        );
        return;
    }
    // A restored input must not cover the failure that explains why it returned.
    let error = prompt_error(model);
    let error_height = error.map_or(0, |message| {
        text::wrap(
            &format!("{} {message}", glyphs::CHECK_FAIL),
            area.width.saturating_sub(2) as usize,
        )
        .len()
        .min(3)
        .min(area.height.saturating_sub(5) as usize) as u16
    });
    let input_height = match textarea::open(model) {
        Some((_, editor)) => textarea::height(editor, area),
        None => command_line::panel_height(model, area).unwrap_or(1),
    };
    let panes = panes(area, model.board.full_width_activity);
    // A text area, command output or prompt error grows from the bottom
    // edge over the panes' last rows; the panes keep their size, so nothing
    // above it moves when it opens, grows or closes.
    let bottom_height = (input_height + error_height).min(area.height.saturating_sub(1));
    let bottom = Rect::new(
        area.x,
        area.bottom() - bottom_height,
        area.width,
        bottom_height,
    );
    header(frame, model, panes.header);
    if model.history.active {
        crate::history::render(frame, model, panes.list, panes.details);
    } else {
        list::render(frame, model, panes.list);
        details::render(frame, model, panes.details);
    }
    let available = panes.activity.height.saturating_sub(2) as usize;
    let available_width = panes.activity.width.saturating_sub(2) as usize;
    let ids = list::shows_ids(
        status::pane(String::new(), status::LIST, model)
            .inner(panes.list)
            .width as usize,
    );
    let (title, activity_lines) = model.output_view_ids(available, available_width, ids);
    frame.render_widget(
        Paragraph::new(activity_lines).block(status::pane(title, status::OUTPUT, model)),
        panes.activity,
    );
    if bottom.height > 1 {
        frame.render_widget(ratatui::widgets::Clear, bottom);
        model
            .hyperlinks
            .retain(|link| !link.area.intersects(bottom));
    }
    if command_line::panel_height(model, area).is_some() {
        command_line::panel(frame, model, bottom);
    } else {
        footer(frame, model, bottom);
    }
    overlays::render(frame, model, area);
    // Clicks and keys belong to an open layer, and it may cover a link.
    if model.layer_open() {
        model.hyperlinks.clear();
    }
}

/// One row: counts and refresh motion on the left; automation state, usage, and
/// the primary harness on the right.
fn header(frame: &mut Frame<'_>, model: &Model, area: Rect) {
    let board = &model.board;
    let base = Style::new().bg(theme::BG_ALT);
    frame.render_widget(Block::new().style(base), area);
    // A removal is in progress until its record holds an error: one that
    // failed, or whose process died, is said as failed, not still removing.
    let (removing, failed) = board
        .rows
        .iter()
        .filter_map(|row| row.removal.as_ref())
        .fold((0, 0), |(removing, failed), removal| {
            if removal.error.is_some() {
                (removing, failed + 1)
            } else {
                (removing + 1, failed)
            }
        });
    let active = board.rows.len() - removing - failed;
    let mut title = format!(
        "wt · {active} worktree{}",
        if active == 1 { "" } else { "s" }
    );
    if removing > 0 {
        title.push_str(&format!(" · {removing} removing"));
    }
    if failed > 0 {
        title.push_str(&format!(
            " · {failed} removal{} failed",
            if failed == 1 { "" } else { "s" }
        ));
    }
    let mut left = vec![
        Span::raw(" "),
        Span::styled(
            title,
            base.fg(theme::FG_BRIGHT).add_modifier(Modifier::BOLD),
        ),
    ];
    left.push(Span::styled(
        format!("  {}", model.refresh_wave.text()),
        base.fg(theme::FG_DIM),
    ));
    // No text follows the wave's reserved cells: idle space cannot split a
    // sentence, and source freshness belongs to the pane displaying that data.

    let mut right: Vec<Span<'static>> = Vec::new();
    if board.automations_paused {
        // An inverse chip, not plain warn text: while paused the automated
        // half of the escalation ladder is inert, which must not blend into
        // the telemetry beside it.
        right.push(Span::styled(
            format!(" auto {}{} ", glyphs::PAUSE, pause_terms(board)),
            Style::new()
                .fg(theme::BG)
                .bg(theme::WARN)
                .add_modifier(Modifier::BOLD),
        ));
        right.push(Span::styled("  ", base));
    } else if board.automations_pending > 0 {
        right.push(Span::styled(
            format!("auto {} queued  ", board.automations_pending),
            base.fg(theme::FG_DIM),
        ));
    }
    // A listed repository whose service does not answer: its rows, if it
    // has any, are last known state, and the reason is in their details
    // and in the answer to any key that needs it.
    for host in board
        .host_errors
        .iter()
        .filter(|(_, error)| error.as_str() != wt_board::repos::STARTING)
        .map(|(host, _)| host)
    {
        right.push(Span::styled(
            format!("{} unavailable  ", wt_core::sanitize_terminal_text(host)),
            base.fg(theme::WARN),
        ));
    }
    if let Some(notice) = &board.update_notice {
        // Low priority by design: dim, no color, refreshed every few hours.
        right.push(Span::styled(
            format!("↑ {}  ", wt_core::sanitize_terminal_text(notice)),
            base.fg(theme::FG_DIM),
        ));
    }
    if let Some(budget) = github_budget_text(board, text::now_ms()) {
        right.push(Span::styled(budget, base.fg(theme::WARN)));
        right.push(Span::styled(" · ", base.fg(theme::FG_DIM)));
    }
    let usage = usage_spans(model, base, text::now_ms());
    if !usage.is_empty() {
        right.extend(usage);
        right.push(Span::styled(" · ", base.fg(theme::FG_DIM)));
    }
    let harness = model.primary_harness();
    right.push(Span::styled(
        format!("{} ", badges::harness_glyph(harness)),
        base.fg(badges::harness_color(harness)),
    ));
    right.push(Span::styled(" ", base));
    draw_split(frame, area, left, right);
}

pub(crate) fn refreshing_count(model: &Model) -> usize {
    status::refreshing_count(model)
}

/// Never repaint over a modal or a drag selection.
pub(crate) fn wave_visible(model: &Model) -> bool {
    matches!(model.interaction, Interaction::None)
        && !model.help
        && !model.show_perf
        && model.title_prompt.is_none()
        && model.mouse_selection.is_none()
}

/// Repaint only the header over the retained screen, without rebuilding rows,
/// details or outputs. Tiny screens keep the resize message intact.
pub(crate) fn refresh_header(frame: &mut Frame<'_>, model: &Model) {
    let area = frame.area();
    if area.width >= 20 && area.height >= 5 {
        header(frame, model, Rect::new(area.x, area.y, area.width, 1));
    }
}

/// GitHub's GraphQL budget is shown once less than this percentage is left:
/// below it wt holds its background refreshes until the budget resets.
const LOW_GITHUB_BUDGET: u8 = 25;

/// What bounds the global pause: ` until Mon 09:00AM, except 2`.
pub(crate) fn pause_terms(board: &crate::Board) -> String {
    let mut terms = String::new();
    if let Some(until) = &board.automations_paused_until {
        terms.push_str(&format!(" until {until}"));
    }
    let except = board.automations_pause.except.len();
    if except > 0 {
        terms.push_str(&format!(
            "{} except {except}",
            if terms.is_empty() { "" } else { "," }
        ));
    }
    terms
}

/// `gh 12% left (23m)`: what is left of GitHub's GraphQL budget and how long
/// until it resets. Nothing while the budget is healthy, unknown, or from a
/// window that has since reset.
fn github_budget_text(board: &crate::Board, now: u64) -> Option<String> {
    let item = board
        .usage
        .iter()
        .find(|item| item.harness == crate::UsageItem::GITHUB)?;
    let left = 100u8.saturating_sub(item.percent?);
    let reset = item.resets_at_ms.filter(|reset| *reset > now)?;
    (left < LOW_GITHUB_BUDGET).then(|| format!("gh {left}% left ({})", text::remaining(now, reset)))
}

/// A Claude reading older than this means the outside fetch that writes it
/// has stopped (its own statusline treats 30 minutes as stale too).
const STALE_USAGE_MS: u64 = 30 * 60 * 1000;

/// The primary harness's rate-limit windows, each colored by how close it is
/// to the limit, with the time until it resets. A stale reading is dim and says how old
/// it is; a window it saw reset is unknown, not 0%. The format and colors
/// match Claude Code's status line: `5h 52% (5m) · 7f 20% · 7d 20% (1d13h)`.
fn usage_spans(model: &Model, base: Style, now: u64) -> Vec<Span<'static>> {
    let primary = model.primary_harness();
    let mut stale_since = None;
    // (text, color, countdown) per window, before countdowns are deduplicated.
    let mut clusters: Vec<(String, Color, Option<String>)> = Vec::new();
    for item in model
        .board
        .usage
        .iter()
        .filter(|item| item.harness.eq_ignore_ascii_case(primary))
    {
        if let Some(cost) = &item.cost {
            clusters.push((format!("{} {cost}", item.period), theme::FG, None));
            continue;
        }
        let Some(mut percent) = item.percent else {
            continue;
        };
        let expired = item.resets_at_ms.is_some_and(|reset| reset <= now);
        let observed = item
            .observed_at_ms
            .filter(|at| now.saturating_sub(*at) > STALE_USAGE_MS);
        if let Some(at) = observed {
            stale_since = Some(stale_since.map_or(at, |since: u64| since.min(at)));
            if expired {
                clusters.push((format!("{} ?", item.period), theme::FG_DIM, None));
                continue;
            }
        }
        if expired {
            percent = 0;
        }
        let used = percent.min(100);
        let color = match used {
            _ if observed.is_some() => theme::FG_DIM,
            80.. => theme::USAGE_HIGH,
            60..80 => theme::USAGE_MID,
            _ => theme::USAGE_LOW,
        };
        clusters.push((
            format!("{} {used}%", item.period),
            color,
            item.resets_at_ms
                .filter(|_| !expired)
                .map(|reset| text::remaining(now, reset)),
        ));
    }
    // Weekly windows share a reset instant, so only the last of a run keeps
    // the countdown. Compared formatted: each window's timestamp carries its
    // own microseconds, so equal resets are never byte-identical.
    for index in 0..clusters.len() {
        let repeated = clusters[index].2.as_ref().is_some_and(|countdown| {
            clusters[index + 1..]
                .iter()
                .any(|later| later.2.as_ref() == Some(countdown))
        });
        if repeated {
            clusters[index].2 = None;
        }
    }
    let mut spans = Vec::new();
    for (text, color, countdown) in clusters {
        if !spans.is_empty() {
            spans.push(Span::styled(" · ", base.fg(theme::FG_DIM)));
        }
        spans.push(Span::styled(text, base.fg(color)));
        if let Some(countdown) = countdown {
            spans.push(Span::styled(
                format!(" ({countdown})"),
                base.fg(theme::FG_DIM),
            ));
        }
    }
    if let Some(since) = stale_since {
        spans.push(Span::styled(
            format!(" · as of {} ago", text::age(since, now)),
            base.fg(theme::FG_DIM),
        ));
    }
    spans
}

/// Keep a failed reply visible while its retry input is open.
fn prompt_error(model: &Model) -> Option<&str> {
    if !matches!(model.interaction, Interaction::Text(_)) || model.title_prompt.is_some() {
        return None;
    }
    model.toast.as_ref().and_then(|(message, tone)| {
        (*tone == crate::model::ToastTone::Failed && !message.trim().is_empty())
            .then_some(message.as_str())
    })
}

/// The legend, toast or input, plus a failure above a restored prompt.
fn footer(frame: &mut Frame<'_>, model: &Model, area: Rect) {
    let base = Style::new().bg(theme::BG_ALT);
    frame.render_widget(Block::new().style(base), area);
    let textarea = textarea::open(model);
    let input_height = textarea.map_or(1, |(_, editor)| {
        textarea::height(editor, frame.area()).min(area.height)
    });
    let area = if let Some(error) = prompt_error(model).filter(|_| area.height > input_height) {
        let [error_area, input_area] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(input_height)]).areas(area);
        frame.render_widget(
            Paragraph::new(
                text::wrap(
                    &format!("{} {error}", glyphs::CHECK_FAIL),
                    area.width.saturating_sub(2) as usize,
                )
                .join("\n"),
            )
            .style(base.fg(theme::ERR)),
            Rect::new(
                error_area.x + 1,
                error_area.y,
                error_area.width.saturating_sub(2),
                error_area.height,
            ),
        );
        input_area
    } else {
        area
    };
    if let Some((label, editor)) = textarea {
        textarea::render(frame, label, editor, area);
        return;
    }
    if let Some(open) = &model.board_search {
        board_search::footer(frame, area, open, base);
        return;
    }
    if let Some(open) = &model.command_line {
        command_line::footer(frame, area, open, base);
        return;
    }
    let prompt = match (&model.interaction, &model.title_prompt) {
        (_, Some(title)) => Some(("title:".to_owned(), &title.editor)),
        (Interaction::Text(prompt), None) => {
            // Every label ends in a colon so it never runs into the input.
            let label = prompt.prompt.trim();
            let label = if label.ends_with(':') {
                label.to_owned()
            } else {
                format!("{label}:")
            };
            Some((label, &prompt.editor))
        }
        _ => None,
    };
    if let Some((label, editor)) = prompt {
        // The same key chips every modal draws along its bottom edge.
        let hint: Vec<Span<'static>> = if area.width >= 80 {
            vec![
                Span::styled("enter", base.fg(theme::ACCENT).add_modifier(Modifier::BOLD)),
                Span::styled(" submit · ", base.fg(theme::FG_DIM)),
                Span::styled("esc", base.fg(theme::ACCENT).add_modifier(Modifier::BOLD)),
                Span::styled(" cancel ", base.fg(theme::FG_DIM)),
            ]
        } else {
            Vec::new()
        };
        let hint_width: usize = hint.iter().map(|span| span.content.width()).sum();
        let label = truncate_end(&label, (area.width as usize * 45 / 100).max(4));
        let label_width = (label.width() + 2) as u16;
        let room = area
            .width
            .saturating_sub(label_width + hint_width as u16 + 1) as usize;
        let (text, cursor) = editor.viewport(room);
        let mut spans = vec![
            Span::raw(" "),
            Span::styled(label, base.fg(theme::ACCENT).add_modifier(Modifier::BOLD)),
            Span::raw(" "),
            // Pad by cells, not chars: a wide character would otherwise push
            // the hint off the row.
            Span::styled(text::fit(&text, room), base.fg(theme::FG_BRIGHT)),
        ];
        spans.extend(hint);
        frame.render_widget(Paragraph::new(Line::from(spans)).style(base), area);
        if room > 0 {
            frame.set_cursor_position((area.x + label_width + cursor, area.y));
        }
        return;
    }
    // A reply that only opens a modal carries an empty message; it must
    // not blank the legend while the modal is up.
    let toast = model
        .toast
        .as_ref()
        .filter(|(message, _)| !message.trim().is_empty());
    let progress = status::board_progress(model);
    let left = if let Some((message, tone)) = toast {
        // Leave the slot buttons their cells; a long toast truncates.
        let room = (area.width as usize).saturating_sub(slot_buttons_width(model, area.width) + 4);
        if *tone == crate::model::ToastTone::Failed {
            vec![
                Span::raw(" "),
                Span::styled(format!("{} ", glyphs::CHECK_FAIL), base.fg(theme::ERR)),
                Span::styled(
                    truncate_end(message, room.saturating_sub(2)),
                    base.fg(theme::ERR),
                ),
            ]
        } else {
            vec![
                Span::raw(" "),
                Span::styled(
                    truncate_end(message, room),
                    base.fg(if *tone == crate::model::ToastTone::Notice {
                        theme::WARN
                    } else {
                        theme::FG
                    }),
                ),
            ]
        }
    } else if let SourceState::Failed(error) = &model.source_state {
        vec![
            Span::raw(" "),
            Span::styled(error.to_string(), base.fg(theme::ERR)),
        ]
    } else if !progress.is_empty() {
        let mut spans = vec![Span::raw(" ")];
        spans.extend(status::pending_chip(&progress, base));
        spans
    } else {
        let mut spans = vec![
            Span::raw(" "),
            Span::styled("?", base.fg(theme::ACCENT).add_modifier(Modifier::BOLD)),
            Span::styled(" help", base.fg(theme::FG_DIM)),
        ];
        // `t` titles the selected worktree, which history does not have;
        // an empty board has nothing to title, only something to create.
        let (key, label) = if model.item_count() == 0 {
            ("n", " new")
        } else {
            ("t", " title")
        };
        if area.width >= 80 && !model.history.active {
            spans.extend([
                Span::styled(" · ", base.fg(theme::FG_DIM)),
                Span::styled(key, base.fg(theme::ACCENT).add_modifier(Modifier::BOLD)),
                Span::styled(label, base.fg(theme::FG_DIM)),
            ]);
        }
        spans
    };
    draw_split(frame, area, left, slot_buttons(model, base, area.width));
}

const SLOTS: [(&str, char); 3] = [("manager", 'm'), ("wt", ','), ("dotfiles", '.')];

fn slot_buttons_width(model: &Model, width: u16) -> usize {
    spans_width(&slot_buttons(model, Style::new(), width))
}

fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|span| span.content.width()).sum()
}

/// The footer hint the slot buttons sit beside: ` ? help · t title`.
const FOOTER_HINT: &str = " ? help · t title";

/// Cells a toast keeps beside the slot buttons, enough for a short result
/// such as `Returned from B4 Fix the login redirect`.
const TOAST_CELLS: usize = 40;

/// Each slot is its bracketed key and its name (`[m] manager`) whenever
/// the footer has room for that beside its hint and a toast; narrower, the
/// bracketed key alone. Punctuation keys between dot separators read as
/// one run of symbols, so the brackets mark the key instead.
fn slot_buttons(model: &Model, base: Style, width: u16) -> Vec<Span<'static>> {
    let named = spans_width(&slot_spans(model, base, true)) + FOOTER_HINT.width() + TOAST_CELLS
        <= usize::from(width);
    slot_spans(model, base, named)
}

fn slot_spans(model: &Model, base: Style, named: bool) -> Vec<Span<'static>> {
    let board = &model.board;
    let primary = model.primary_harness();
    let mut spans = Vec::new();
    if let Some(percent) = board
        .slot_sessions
        .get("manager")
        .and_then(|sessions| sessions.iter().find(|session| session.live))
        .and_then(|session| session.context_percent)
    {
        let color = match percent {
            85.. => theme::ERR,
            70..85 => theme::WARN,
            _ => theme::FG_DIM,
        };
        spans.push(Span::styled(format!("{percent}% "), base.fg(color)));
    }
    let shown = SLOTS.into_iter().filter(|(slot, _)| {
        *slot != "dotfiles" || !board.actions.slots_blocked.contains_key(*slot)
    });
    for (index, (slot, key)) in shown.enumerate() {
        let sessions = board.slot_sessions.get(slot);
        let physical = board.live_slots.get(slot);
        let state = badges::session_activity(
            physical.map(Vec::as_slice).unwrap_or_default(),
            sessions.map(Vec::as_slice).unwrap_or_default(),
            primary,
        );
        let key_style = base.fg(state.map_or(theme::FG_DIM, |(harness, state)| {
            badges::session_color(harness, &state)
        }));
        if index > 0 {
            spans.push(Span::styled(if named { "  " } else { " " }, base));
        }
        spans.push(Span::styled("[", base.fg(theme::FG_DIM)));
        spans.push(Span::styled(
            key.to_string(),
            key_style.add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled("]", base.fg(theme::FG_DIM)));
        if named {
            spans.push(Span::styled(format!(" {slot}"), base.fg(theme::FG_DIM)));
        }
    }
    spans.push(Span::styled(" ", base));
    spans
}

/// Draw `left` truncated so `right` always keeps its cells.
fn draw_split(
    frame: &mut Frame<'_>,
    area: Rect,
    left: Vec<Span<'static>>,
    right: Vec<Span<'static>>,
) {
    let right_width: u16 = right
        .iter()
        .map(|span| span.content.width() as u16)
        .sum::<u16>()
        .min(area.width);
    let [left_area, right_area] =
        Layout::horizontal([Constraint::Min(0), Constraint::Length(right_width)]).areas(area);
    frame.render_widget(Paragraph::new(Line::from(left)), left_area);
    frame.render_widget(Paragraph::new(Line::from(right)), right_area);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MousePane {
    List,
    Details,
    Output,
    Other,
}

pub(crate) fn mouse_pane(area: Rect, full_width_activity: bool, x: u16, y: u16) -> MousePane {
    let panes = panes(area, full_width_activity);
    let contains = |rect: Rect| {
        x >= rect.x
            && x < rect.x.saturating_add(rect.width)
            && y >= rect.y
            && y < rect.y.saturating_add(rect.height)
    };
    if contains(panes.list) {
        MousePane::List
    } else if contains(panes.details) {
        MousePane::Details
    } else if contains(panes.activity) {
        MousePane::Output
    } else {
        MousePane::Other
    }
}

pub(crate) fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ConfirmPrompt;
    use crate::{
        Board, BoardRow, ConfirmAction, Interaction, PickerAction, PickerOption, UsageItem,
    };
    use ratatui::{Terminal, backend::TestBackend};
    use std::sync::Arc;

    #[test]
    fn the_board_search_footer_says_when_nothing_matches() {
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        let mut model = Model::default();
        let key = |ch| crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Char(ch));
        model.input(key('/'), 40);
        for letter in "zz".chars() {
            model.input(key(letter), 40);
        }
        terminal.draw(|frame| render(frame, &mut model)).unwrap();
        let buffer = terminal.backend().buffer();
        let footer: String = (0..buffer.area.width)
            .map(|x| buffer[(x, buffer.area.height - 1)].symbol())
            .collect();
        assert!(footer.contains("find: zz"), "{footer}");
        assert!(footer.contains("no match"), "{footer}");
        assert!(footer.contains("enter go · esc cancel"), "{footer}");
    }

    #[test]
    fn a_stale_usage_reading_says_so_instead_of_guessing_zero() {
        const HOUR: u64 = 3_600_000;
        let now = 100 * HOUR;
        let render = |observed_at_ms| {
            let mut model = Model::default();
            let board = Arc::make_mut(&mut model.board);
            for (period, percent, resets_at_ms) in
                [("5h", 40, now - HOUR), ("7d", 13, now + 2 * HOUR)]
            {
                board.usage.push(UsageItem {
                    harness: "Claude".into(),
                    period: period.into(),
                    percent: Some(percent),
                    resets_at_ms: Some(resets_at_ms),
                    observed_at_ms,
                    cost: None,
                });
            }
            usage_spans(&model, Style::new(), now)
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        };
        assert_eq!(render(Some(now - 60_000)), "5h 0% · 7d 13% (2h)");
        assert_eq!(render(None), "5h 0% · 7d 13% (2h)");
        assert_eq!(
            render(Some(now - 3 * HOUR)),
            "5h ? · 7d 13% (2h) · as of 3h ago"
        );
    }

    #[test]
    fn usage_matches_the_claude_status_line_and_shares_one_weekly_countdown() {
        const MINUTE: u64 = 60_000;
        let now = 1_000_000 * MINUTE;
        let week_reset = now + (37 * 60 + 20) * MINUTE;
        let mut model = Model::default();
        let board = Arc::make_mut(&mut model.board);
        for (period, percent, resets_at_ms) in [
            ("5h", 52, now + 5 * MINUTE + 30_000),
            ("7f", 85, week_reset + 400),
            ("7d", 61, week_reset),
        ] {
            board.usage.push(UsageItem {
                harness: "Claude".into(),
                period: period.into(),
                percent: Some(percent),
                resets_at_ms: Some(resets_at_ms),
                observed_at_ms: None,
                cost: None,
            });
        }
        let spans = usage_spans(&model, Style::new(), now);
        let text: String = spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(text, "5h 52% (5m) · 7f 85% · 7d 61% (1d13h)");
        let color = |label: &str| {
            spans
                .iter()
                .find(|span| span.content.starts_with(label))
                .and_then(|span| span.style.fg)
        };
        assert_eq!(color("5h"), Some(theme::USAGE_LOW));
        assert_eq!(color("7f"), Some(theme::USAGE_HIGH));
        assert_eq!(color("7d"), Some(theme::USAGE_MID));

        // Only the 7d window: no leading separator.
        Arc::make_mut(&mut model.board).usage.drain(..2);
        let text: String = usage_spans(&model, Style::new(), now)
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(text, "7d 61% (1d13h)");
    }

    #[test]
    fn the_github_budget_is_shown_only_while_it_is_low_and_current() {
        const MINUTE: u64 = 60_000;
        let now = 1_000 * MINUTE;
        let text = |percent, resets_at_ms| {
            let mut board = Board::default();
            board.usage.push(UsageItem {
                harness: UsageItem::GITHUB.into(),
                period: "gh".into(),
                percent,
                resets_at_ms,
                ..UsageItem::default()
            });
            github_budget_text(&board, now)
        };
        let reset = Some(now + 23 * MINUTE);
        assert_eq!(text(Some(88), reset).as_deref(), Some("gh 12% left (23m)"));
        assert_eq!(text(Some(100), reset).as_deref(), Some("gh 0% left (23m)"));
        // A quarter or more left, a window already reset, or no reading.
        assert_eq!(text(Some(75), reset), None);
        assert_eq!(text(Some(88), Some(now)), None);
        assert_eq!(text(Some(88), None), None);
        assert_eq!(text(None, reset), None);
        assert_eq!(github_budget_text(&Board::default(), now), None);
        // It is not one of the primary harness's windows.
        let mut model = Model::default();
        Arc::make_mut(&mut model.board).usage.push(UsageItem {
            harness: UsageItem::GITHUB.into(),
            period: "gh".into(),
            percent: Some(88),
            resets_at_ms: reset,
            ..UsageItem::default()
        });
        assert!(usage_spans(&model, Style::new(), now).is_empty());
    }

    #[test]
    fn countdowns_keep_the_two_coarsest_nonzero_units() {
        let at = |seconds: u64| text::remaining(0, seconds * 1000);
        assert_eq!(at(86_400 + 13 * 3600 + 59), "1d13h");
        assert_eq!(at(2 * 86_400 + 5 * 60), "2d");
        assert_eq!(at(2 * 3600 + 5 * 60), "2h5m");
        assert_eq!(at(2 * 3600 + 30), "2h");
        assert_eq!(at(5 * 60 + 59), "5m");
        assert_eq!(at(20), "<1m");
    }

    #[test]
    fn full_width_activity_stops_at_twelve_lines_and_the_column_layout_keeps_growing() {
        let area = |height| Rect::new(0, 0, 160, height);
        for height in [30, 60, 120] {
            let full = panes(area(height), true);
            assert!(full.activity.height <= 14, "{height}: {full:?}");
            // Everything above it takes the rest.
            assert_eq!(full.list.height, height - 2 - full.activity.height);
        }
        assert_eq!(panes(area(120), true).activity.height, 14);
        // Short terminals keep the shared minimum.
        assert_eq!(panes(area(20), true).activity.height, ACTIVITY_MIN);
        // The column layout is unchanged: the activity pane takes what
        // details leave.
        let column = panes(area(120), false);
        assert_eq!(column.activity.height, 120 - 2 - DETAILS_MAX);
    }

    /// A removal whose record holds an error (it failed, or its process
    /// died) is counted as failed, not as still removing.
    #[test]
    fn the_header_counts_only_removals_in_progress_as_removing() {
        use wt_core::Domain;
        use wt_runtime::SourceSnapshot;
        let removal = |error: Option<&str>| crate::BoardRow {
            removal: Some(crate::RemovalView {
                error: error.map(Into::into),
                ..Default::default()
            }),
            ..Default::default()
        };
        let board = Board {
            rows: vec![
                crate::BoardRow::default(),
                removal(None),
                removal(Some("worker process disappeared")),
            ],
            ..Default::default()
        };
        let mut model = Model::default();
        model.apply(SourceSnapshot::test_restored(board, Domain::Git, 1));
        let mut terminal = Terminal::new(TestBackend::new(120, 1)).unwrap();
        terminal
            .draw(|frame| header(frame, &model, Rect::new(0, 0, 120, 1)))
            .unwrap();
        let line = (0..120)
            .map(|x| terminal.backend().buffer()[(x, 0)].symbol())
            .collect::<String>();
        assert!(
            line.starts_with(" wt · 1 worktree · 1 removing · 1 removal failed"),
            "{line}"
        );
    }

    #[test]
    fn topbar_keeps_only_stable_summary_and_footer_owns_action_progress() {
        use wt_core::Domain;
        use wt_runtime::{PendingPhase, PendingView, SourceSnapshot, Target};
        for width in [40, 80, 140] {
            let mut model = Model::default();
            model.apply(SourceSnapshot::test_restored(
                Board::default(),
                Domain::Git,
                1,
            ));
            Arc::make_mut(&mut model.board)
                .pending_views
                .push(PendingView {
                    target: Target::board(None),
                    label: "folding".into(),
                    phase: PendingPhase::Accepted,
                });
            let mut terminal = Terminal::new(TestBackend::new(width, 10)).unwrap();
            let mut draw = |model: &Model| {
                terminal
                    .draw(|frame| {
                        header(frame, model, Rect::new(0, 0, width, 1));
                        footer(frame, model, Rect::new(0, 9, width, 1));
                    })
                    .unwrap();
                [0, 9].map(|y| {
                    (0..width)
                        .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                        .collect::<String>()
                })
            };
            let [idle, footer_text] = draw(&model);
            assert!(idle.starts_with(" wt · 0 worktrees"));
            assert!(!idle.contains("cached") && !idle.contains("folding"));
            assert!(footer_text.contains("folding"));
            model.refresh_wave.tick(1);
            let [refreshing, _] = draw(&model);
            assert_eq!(
                idle.chars().take(17).collect::<String>(),
                refreshing.chars().take(17).collect::<String>()
            );
            assert_eq!(
                idle.chars().rev().take(8).collect::<String>(),
                refreshing.chars().rev().take(8).collect::<String>()
            );
            Arc::make_mut(&mut model.board).pending_views[0].phase = PendingPhase::Unconfirmed;
            let [header_text, footer_text] = draw(&model);
            assert!(!header_text.contains("folding") && !footer_text.contains("folding"));
            model.toast = Some(("Action failed".into(), crate::model::ToastTone::Failed));
            Arc::make_mut(&mut model.board).pending_views[0].phase = PendingPhase::Accepted;
            assert!(draw(&model)[1].contains("Action failed"));
        }
    }

    #[test]
    fn a_panel_growing_from_the_bottom_covers_rows_and_moves_none() {
        let draw = |model: &mut Model| {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
            terminal.draw(|frame| render(frame, model)).unwrap();
            terminal.backend().buffer().clone()
        };
        let mut model = crate::render::frame_cost::busy_model(30);
        let plain = draw(&mut model);
        model.interaction = Interaction::Output(crate::model::OutputPanel::new(
            "wt ls · exit 0".into(),
            (0..6).map(|line| format!("line {line}")).collect(),
        ));
        let covered = draw(&mut model);
        let height = command_line::panel_height(&model, plain.area).unwrap();
        assert!(height > 1);
        let top = 40 - height;
        for y in 0..top {
            for x in 0..120 {
                assert_eq!(covered[(x, y)], plain[(x, y)], "cell {x},{y} moved");
            }
        }
        let row = |y: u16| {
            (0..120)
                .map(|x| covered[(x, y)].symbol())
                .collect::<String>()
        };
        assert!(row(top).contains("wt ls · exit 0"), "{}", row(top));
    }

    #[test]
    fn footer_physical_slots_show_activity_without_inventing_a_transcript() {
        let mut model = Model::default();
        for (state, color) in [
            ("working", theme::OPENCODE_ALT),
            ("asking", theme::SESSION_NEEDS),
            ("unknown", theme::SESSION_UNKNOWN),
        ] {
            model.board = Arc::new(Board {
                live_slots: [(
                    "manager".into(),
                    vec![crate::LiveSlotView {
                        harness: "OpenCode".into(),
                        state: state.into(),
                    }],
                )]
                .into(),
                ..Default::default()
            });
            assert!(model.board.slot_sessions.is_empty());
            let spans = slot_buttons(&model, Style::default(), 100);
            assert_eq!(
                spans
                    .iter()
                    .find(|span| span.content == "m")
                    .unwrap()
                    .style
                    .fg,
                Some(color)
            );
        }
        model.board = Arc::new(Board::default());
        assert_eq!(
            slot_buttons(&model, Style::default(), 100)
                .iter()
                .find(|span| span.content == "m")
                .unwrap()
                .style
                .fg,
            Some(theme::FG_DIM)
        );
    }

    #[test]
    fn footer_slots_take_the_live_session_color_and_manager_context() {
        let model = Model {
            board: std::sync::Arc::new(Board {
                slot_sessions: [(
                    "manager".into(),
                    vec![crate::SessionView {
                        live: true,
                        harness: "Claude".into(),
                        state: "asking".into(),
                        context_percent: Some(87),
                        ..Default::default()
                    }],
                )]
                .into_iter()
                .collect(),
                ..Default::default()
            }),
            ..Default::default()
        };
        // Too narrow for names beside the hint and a toast.
        let spans = slot_buttons(&model, Style::new(), 70);
        let text: String = spans.iter().map(|span| span.content.to_string()).collect();
        assert_eq!(text, "87% [m] [,] [.] ");
        assert_eq!(spans[0].style.fg, Some(theme::ERR));
        assert_eq!(spans[2].style.fg, Some(theme::SESSION_NEEDS));
        // With room for them beside the hint and a toast, each key is
        // named.
        let spans = slot_buttons(&model, Style::new(), 100);
        let text: String = spans.iter().map(|span| span.content.to_string()).collect();
        assert_eq!(text, "87% [m] manager  [,] wt  [.] dotfiles ");
        assert_eq!(spans[2].style.fg, Some(theme::SESSION_NEEDS));
        assert!(spans[2].style.add_modifier.contains(Modifier::BOLD));
        // A slot with nothing running is shown all the same, dim.
        assert_eq!(spans[7].content, ",");
        assert_eq!(spans[7].style.fg, Some(theme::FG_DIM));
        // Dotfiles is listed only while its checkout exists.
        let mut model = model;
        std::sync::Arc::make_mut(&mut model.board)
            .actions
            .slots_blocked
            .insert("dotfiles".into(), "dotfiles checkout missing".into());
        let text: String = slot_buttons(&model, Style::new(), 100)
            .iter()
            .map(|span| span.content.to_string())
            .collect();
        assert_eq!(text, "87% [m] manager  [,] wt ");
    }

    #[test]
    fn picker_keeps_late_selection_visible_after_terminal_shrinks() {
        let mut model = Model {
            interaction: Interaction::Picker(crate::model::PickerPrompt {
                action: PickerAction::Base {
                    key: "one".into(),
                    seen: None,
                },
                title: "Fork base".into(),
                options: (0..30)
                    .map(|index| PickerOption {
                        value: Some(index.to_string()),
                        label: format!("branch-{index:02} {}", "wide label ".repeat(10)),
                        chord: None,
                        note: None,
                        verify_after_merge: None,
                        verify_in: None,
                        detail: None,
                        group: None,
                    })
                    .collect(),
                selected: 27,
                filter: None,
            }),
            ..Default::default()
        };
        for (width, height) in [(100, 30), (30, 7), (20, 5)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| render(frame, &mut model)).unwrap();
            let text = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>();
            assert!(
                text.contains("› branch-27"),
                "selected option missing at {width}x{height}: {text}"
            );
        }
    }

    #[test]
    fn guide_row_links_its_text_and_says_whether_it_is_current() {
        let row = |current| BoardRow {
            key: "one".into(),
            title: "task".into(),
            detail_groups: vec![crate::PreparedDetailGroup {
                id: "guide".into(),
                label: "Guide".into(),
                ..Default::default()
            }],
            guide: Some(crate::GuideView {
                url: "https://guides.example/g/1".into(),
                current,
            }),
            ..BoardRow::default()
        };
        // The linked on-screen text, and the whole screen.
        let draw = |row: BoardRow, guides: bool| {
            let mut model = Model {
                board: Arc::new(Board {
                    name: "repository".into(),
                    rows: vec![row],
                    display: crate::DisplayPolicy {
                        guides,
                        ..Default::default()
                    },
                    ..Board::default()
                }),
                selected: Some(0),
                ..Model::default()
            };
            let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
            terminal.draw(|frame| render(frame, &mut model)).unwrap();
            let buffer = terminal.backend().buffer();
            let linked = model
                .hyperlinks
                .iter()
                .map(|link| {
                    assert_eq!(link.url, "https://guides.example/g/1");
                    (link.area.left()..link.area.right())
                        .map(|x| buffer[(x, link.area.y)].symbol().to_owned())
                        .collect::<String>()
                })
                .collect::<Vec<_>>();
            let text = buffer
                .content()
                .iter()
                .map(|cell| cell.symbol().to_owned())
                .collect::<String>();
            (linked, text)
        };
        let (linked, text) = draw(row(Some(true)), true);
        assert_eq!(linked, ["change guide"]);
        assert!(text.contains("change guide · current"));
        assert!(!text.contains("z open"));
        let (_, text) = draw(row(Some(false)), true);
        assert!(text.contains("outdated: commits since"));
        // Off by default the host prepares no guide row; nothing is linked
        // even if one were shown.
        let (linked, _) = draw(row(Some(true)), false);
        assert!(linked.is_empty());
    }

    #[test]
    fn guide_rides_the_pr_line_as_a_link() {
        let mut model = Model {
            board: Arc::new(Board {
                name: "repository".into(),
                rows: vec![BoardRow {
                    key: "one".into(),
                    title: "task".into(),
                    detail_groups: vec![crate::PreparedDetailGroup {
                        id: "pr".into(),
                        label: "PR".into(),
                        ..Default::default()
                    }],
                    guide: Some(crate::GuideView {
                        url: "https://guides.example/g/1".into(),
                        current: Some(true),
                    }),
                    ..BoardRow::default()
                }],
                display: crate::DisplayPolicy {
                    guides: true,
                    ..Default::default()
                },
                ..Board::default()
            }),
            selected: Some(0),
            ..Model::default()
        };
        let book = crate::glyphs::BOOK;
        let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
        terminal.draw(|frame| render(frame, &mut model)).unwrap();
        let buffer = terminal.backend().buffer();
        let texts = model
            .hyperlinks
            .iter()
            .map(|link| {
                assert_eq!(link.url, "https://guides.example/g/1");
                (link.area.left()..link.area.right())
                    .map(|x| buffer[(x, link.area.y)].symbol().to_owned())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert_eq!(texts, [format!("{book}  guide")]);
        let screen = buffer
            .content()
            .iter()
            .map(|cell| cell.symbol().to_owned())
            .collect::<String>();
        assert!(!screen.contains("change guide"), "no separate guide row");
    }

    #[test]
    fn unicode_and_long_details_render_at_narrow_and_tiny_sizes() {
        let mut model = Model {
            board: Arc::new(Board {
                name: "repository".into(),
                rows: vec![BoardRow {
                    key: "one".into(),
                    title: "界面 e\u{301} task".into(),
                    details: vec!["long detail ".repeat(100)],
                    ..BoardRow::default()
                }],
                ..Board::default()
            }),
            selected: Some(0),
            ..Model::default()
        };
        for (width, height) in [(180, 50), (79, 24), (30, 7), (5, 2), (0, 0)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| render(frame, &mut model)).unwrap();
            if width >= 20 && height >= 5 {
                let text: String = terminal
                    .backend()
                    .buffer()
                    .content()
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect();
                assert!(text.contains("1 worktree"));
                if height >= 24 {
                    // Wide glyphs have a continuation cell in the buffer.
                    assert!(text.contains('界'));
                    assert!(text.contains('面'));
                }
            }
        }
    }

    #[test]
    fn narrow_worktree_titles_keep_state_and_stale_marker_visible() {
        let mut model = Model {
            board: Arc::new(Board {
                rows: vec![BoardRow {
                    key: "one".into(),
                    title: "A deliberately narrow title".into(),
                    work: Some(crate::WorkPresentation {
                        effective_state: Some(wt_core::WorkState::Ready),
                        stale: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            selected: Some(0),
            ..Model::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(90, 16)).unwrap();
        terminal.draw(|frame| render(frame, &mut model)).unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains(&format!(
            "{}  A deliberately narrow title",
            glyphs::DOT_OUTLINE
        )));
        let details = details::work_status_lines(&model.board.rows[0])
            .into_iter()
            .flat_map(|line| line.spans)
            .map(|span| span.content.to_string())
            .collect::<String>();
        assert!(details.contains("ready"));
        assert!(details.contains("commits since"));
    }

    #[test]
    fn folded_section_summary_exposes_states_risk_and_blocker_notes() {
        let row = crate::BoardRow {
            slug: "api".into(),
            work: Some(crate::WorkPresentation {
                effective_state: Some(wt_core::WorkState::NeedsHuman),
                record: Some(wt_core::WorkStatusRecord {
                    risk: Some(wt_core::WorkRisk::High),
                    blocked_on: Some("waiting for review".into()),
                    ..wt_core::WorkStatusRecord::new(
                        wt_core::WorkState::NeedsHuman,
                        "2026-10-09T00:00:00Z",
                    )
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let details = details::section_rollup_lines(&[&row])
            .into_iter()
            .map(|line| {
                line.spans
                    .into_iter()
                    .map(|span| span.content.to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert!(
            details.iter().any(|line| line
                .replace('\u{a0}', " ")
                .contains("gate  waiting for review")),
            "{details:?}"
        );
    }

    #[test]
    fn confirmation_and_picker_modals_fit_narrow_terminals() {
        let mut model = Model {
            interaction: Interaction::Confirm(ConfirmPrompt {
                action: ConfirmAction::Remove {
                    key: "one".into(),
                    force: true,
                    revision: Some(crate::RemovalRevision {
                        key: "one".into(),
                        path: "/worktrees/one".into(),
                        branch: "feature/one".into(),
                        head: "abc123".into(),
                        digest: "deadbeef".into(),
                        hazards: vec!["uncommitted changes".into()],
                        published_base: None,
                    }),
                    seen: None,
                },
                title: "remove 界面 worktree".into(),
                lines: vec![
                    "dirty changes will be lost".into(),
                    "still owes: check: open /health (in staging)".into(),
                ],
                selected: 0,
                cancel_key: Some('d'),
            }),
            ..Model::default()
        };
        for (width, height) in [(79, 24), (30, 7), (20, 5), (5, 2)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| render(frame, &mut model)).unwrap();
        }
        model.interaction = Interaction::Picker(crate::model::PickerPrompt {
            action: PickerAction::Base {
                key: "one".into(),
                seen: None,
            },
            title: "Record fork base".into(),
            options: vec![PickerOption {
                value: Some("feature/界面".into()),
                label: "feature/界面 (current)".into(),
                chord: Some('1'),
                note: None,
                verify_after_merge: None,
                verify_in: None,
                detail: None,
                group: None,
            }],
            selected: 0,
            filter: None,
        });
        let mut terminal = Terminal::new(TestBackend::new(30, 7)).unwrap();
        terminal.draw(|frame| render(frame, &mut model)).unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("feature/"));
        assert!(text.contains('界'));
    }

    #[test]
    fn an_empty_toast_keeps_the_help_legend_under_a_modal() {
        let mut model = Model {
            toast: Some((String::new(), crate::model::ToastTone::Info)),
            interaction: Interaction::Picker(crate::model::PickerPrompt {
                action: PickerAction::Status {
                    key: "one".into(),
                    seen: None,
                },
                title: "status".into(),
                options: Vec::new(),
                selected: 0,
                filter: None,
            }),
            ..Model::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| render(frame, &mut model)).unwrap();
        let buffer = terminal.backend().buffer();
        let footer = (0..100)
            .map(|x| buffer[(x, 29)].symbol())
            .collect::<String>();
        // An empty board offers creation where a populated one offers a title.
        assert!(footer.contains("? help · n new"), "{footer}");
    }

    /// A custom prompt opens a textarea in the footer's place, its keys on
    /// its last row; a refused leave says what the next key does there.
    #[test]
    fn a_textarea_takes_the_footer_and_asks_there_before_a_discard() {
        let mut model = Model::default();
        model.reply(crate::UiReply {
            modal: Some(crate::UiModal::Text {
                action: crate::TextAction::ActionExtras {
                    surface: crate::ActionSurface::Row { key: "one".into() },
                    id: crate::CUSTOM_ACTION_ID.into(),
                    arg: None,
                    seen: None,
                },
                prompt: "Prompt".into(),
                initial: "first line\nsecond line".into(),
                allow_empty: false,
            }),
            ..Default::default()
        });
        let rows = |model: &mut Model| {
            let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
            terminal.draw(|frame| render(frame, model)).unwrap();
            let buffer = terminal.backend().buffer().clone();
            (0..30)
                .map(|y| {
                    (0..100)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
        };
        let shown = rows(&mut model);
        // Three text rows at least, inside a border titled with the prompt.
        assert!(shown[24].contains("Prompt"), "{shown:#?}");
        assert!(shown[25].contains("first line"));
        assert!(shown[26].contains("second line"));
        assert!(shown[28].contains("shift+enter"), "{shown:#?}");
        model.input(
            crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Esc),
            20,
        );
        assert!(rows(&mut model)[28].contains("discard draft? esc again discards"));
    }

    #[test]
    fn failed_create_shows_error_and_editable_name_together() {
        let mut model = Model::default();
        model.reply(crate::UiReply {
            failed: true,
            message: "MaxBook worker is not connected; no command was sent".into(),
            modal: Some(crate::UiModal::Text {
                action: crate::TextAction::Create { placement: None },
                prompt: "New worktree name: ".into(),
                initial: "remote-task".into(),
                allow_empty: false,
            }),
            ..Default::default()
        });
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| render(frame, &mut model)).unwrap();
        let buffer = terminal.backend().buffer();
        let line = |y| {
            (0..100)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        };
        assert!(line(28).contains("MaxBook worker is not connected; no command was sent"));
        assert!(line(29).contains("remote-task"));
        assert_eq!(buffer[(1, 28)].fg, theme::ERR);
    }
}
