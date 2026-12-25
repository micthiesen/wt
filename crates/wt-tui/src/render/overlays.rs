//! Modal overlays: help, copy, performance, pickers, confirmations, logs,
//! and reviewers.
//!
//! Every modal shares one frame: a rounded border in the accent color (warn
//! for confirmations that discard or stop something) on the raised surface,
//! a bright title set into the top rule, and key hints along the bottom
//! edge. Lists mark the cursor with `›` on the selection background, and a
//! scroll thumb rides the right border when content overflows.

use crossterm::event::KeyEvent;
use ratatui::{
    Frame,
    layout::{Margin, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{
        Block, BorderType, Borders, Clear, Padding, Paragraph, Scrollbar, ScrollbarOrientation,
        ScrollbarState,
    },
};
use unicode_width::UnicodeWidthStr;
use wt_core::WorkState;

use super::{
    centered,
    text::{fit, truncate_end, wrap},
};
use crate::{
    BoardRow, BusyView, CheckState, ConfirmAction, DisplayPolicy, GitPresentation, Interaction,
    LandingKind, Model, PickerAction, PrPresentation, ReviewBotView, ReviewState, SessionMode,
    WorkPresentation, badges,
    cleanup::{self, CleanupReview},
    glyphs,
    model::{ConfirmPrompt, PickerPrompt},
    theme,
};

mod clean;
mod notes;

/// Widest a modal frame grows (border included). Past this a dialog reads
/// as disconnected fragments rather than one centered surface.
const MAX_FRAME_WIDTH: u16 = 104;
/// Below this terminal width modals take the full width.
const NARROW_WIDTH: u16 = 80;
/// Content width an action palette asks for, which places a ~98-cell frame
/// on wide terminals.
const ACTION_PICKER_WIDTH: usize = 94;
/// Widest the help keymap's key column grows; longer keys are cut.
const HELP_KEY_MAX: usize = 22;

pub(crate) fn render(frame: &mut Frame<'_>, model: &mut Model, area: Rect) {
    if area.width < 10 || area.height < 4 {
        return;
    }
    if matches!(model.interaction, Interaction::Decision(_)) {
        super::decision::modal(frame, model, area);
        return;
    }
    if let Some(selected) = model.yank {
        yank(frame, model, area, selected);
    }
    if model.show_perf {
        perf(frame, model, area);
    }
    if model.help {
        help(frame, model, area);
    }
    let primary = model.primary_harness().to_owned();
    let log_close_key = model.log_close_key;
    let log_search = &model.log_search;
    let cleanup_review = model.cleanup_review.as_ref();
    match &mut model.interaction {
        Interaction::Log {
            title,
            lines,
            scroll,
        } => log(
            frame,
            area,
            title,
            lines,
            scroll,
            log_close_key,
            log_search,
            cleanup_review,
        ),
        Interaction::Confirm(confirm) => confirmation(frame, area, confirm, cleanup_review),
        Interaction::Automations { scroll } => automations(frame, area, &model.board, scroll),
        Interaction::Timeline(view) => super::timeline::modal(frame, area, &model.board, view),
        Interaction::Notes(view) => notes::draw(
            frame,
            area,
            &model.board,
            &view.key,
            notes::Cursor::On {
                selected: view.selected.as_deref(),
                armed: view.armed.as_deref(),
            },
        ),
        // The inbox stays in view above the textarea a note is written in.
        Interaction::Text(prompt) if model.title_prompt.is_none() => {
            if let crate::TextAction::Note { key } = &prompt.action {
                let taken = super::textarea::height(&prompt.editor, area).min(area.height);
                let above = Rect {
                    height: area.height - taken,
                    ..area
                };
                notes::draw(frame, above, &model.board, key, notes::Cursor::Writing);
            }
        }
        Interaction::WhatsNew(view) => super::whats_new::modal(
            frame,
            area,
            wt_core::releases::all(),
            &model.board.release,
            view,
        ),
        // Drawn in the footer's place; see `command_line::panel`.
        Interaction::Loading(loading) if crate::model::runs_command(&loading.action) => {}
        Interaction::Output(_) => {}
        Interaction::Loading(loading) => self::loading(frame, area, loading),
        Interaction::Picker(picker) if matches!(picker.action, PickerAction::Section { .. }) => {
            section_picker(frame, area, picker)
        }
        Interaction::Picker(picker) => {
            let summary = session_summary(&model.board, picker);
            self::picker(frame, area, picker, &primary, summary.as_deref())
        }
        // Drawn above.
        Interaction::Decision(_) => {}
        Interaction::Text(_) | Interaction::None => {}
    }
}

// ── Frame ───────────────────────────────────────────────────────────────

/// A key and what it does. Keys are spelled out (`enter`, `esc`), because a
/// terminal font may lack a symbol such as `⏎`.
pub(super) type Hint = (String, String);

pub(super) fn hint(key: impl Into<String>, label: impl Into<String>) -> Hint {
    (key.into(), label.into())
}

pub(super) struct Modal {
    title: String,
    pub(super) border: Color,
    hints: Vec<Hint>,
}

impl Modal {
    pub(super) fn new(title: impl Into<String>, hints: Vec<Hint>) -> Self {
        Self {
            title: title.into(),
            border: theme::ACCENT,
            hints,
        }
    }

    fn border(mut self, color: Color) -> Self {
        self.border = color;
        self
    }

    /// At short heights secondary hints can eat the frame; keep movement,
    /// the primary action, and dismissal.
    fn visible_hints(&self, area: Rect) -> Vec<&Hint> {
        let last = self.hints.len().saturating_sub(1);
        self.hints
            .iter()
            .enumerate()
            .filter(|(index, (key, label))| {
                area.height >= 14
                    || *index == 0
                    || *index == last
                    || key.contains("enter")
                    || label == "cancel"
            })
            .map(|(_, hint)| hint)
            .collect()
    }

    fn top_padding(area: Rect) -> u16 {
        u16::from(area.height >= 18)
    }

    /// The frame for `body_rows` of content that would like
    /// `content_width` cells. `fill` takes the full available height.
    pub(super) fn place(
        &self,
        area: Rect,
        content_width: usize,
        body_rows: usize,
        fill: bool,
    ) -> Rect {
        // Narrow terminals give the modal the width inside the pane borders,
        // so no sliver of list text shows beside it.
        let narrow = area.width < NARROW_WIDTH;
        let max_width = if narrow {
            area.width.saturating_sub(4)
        } else {
            area.width.saturating_sub(4).min(MAX_FRAME_WIDTH)
        };
        let min_width = 40.min(max_width);
        // Prefer a frame wide enough to keep the hints on one row.
        let hints = self.visible_hints(area);
        let hint_width = hints
            .iter()
            .map(|(key, label)| key.width() + 1 + label.width())
            .sum::<usize>()
            + 3 * hints.len().saturating_sub(1);
        let width = (content_width
            .max(hint_width)
            .saturating_add(4)
            .min(usize::from(u16::MAX)) as u16)
            .clamp(min_width, max_width);
        let width = if narrow { max_width } else { width };
        let hint_rows = hint_lines(&self.visible_hints(area), width.saturating_sub(4)).len();
        let chrome = 2 + Self::top_padding(area) as usize + hint_rows + usize::from(hint_rows > 0);
        // Keep the header, the pane borders, and the footer visible: the
        // modal sits inside the panes, with a spare row
        // above and below when the terminal has room.
        let max_height = if area.height >= 24 {
            area.height - 6
        } else {
            area.height.saturating_sub(4).max(3.min(area.height))
        };
        let height = if fill {
            max_height
        } else {
            ((body_rows + chrome).min(usize::from(max_height)) as u16).max(3.min(max_height))
        };
        centered(area, width, height)
    }

    /// Paint the frame and hints; returns the body rectangle.
    pub(super) fn draw(&self, frame: &mut Frame<'_>, area: Rect, outer: Rect) -> Rect {
        // A one-cell gutter of board background on each side, so text
        // behind the modal never sits flush against its border.
        // The gutter never covers the pane borders at the screen edges.
        let left = outer.x.saturating_sub(1).max(area.x + 1).min(outer.x);
        let right = (outer.x + outer.width + 1)
            .min(area.x + area.width.saturating_sub(1))
            .max(outer.x + outer.width);
        let gutter = Rect {
            x: left,
            width: right - left,
            ..outer
        };
        frame.render_widget(Clear, gutter);
        frame.render_widget(Block::new().style(Style::new().bg(theme::BG)), gutter);
        frame.render_widget(Clear, outer);
        let surface = Style::new().bg(theme::BG_ALT).fg(theme::FG);
        let title = truncate_end(&self.title, outer.width.saturating_sub(6) as usize);
        let block = Block::new()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(self.border).bg(theme::BG_ALT))
            .style(surface)
            .padding(Padding::new(1, 1, Self::top_padding(area), 0))
            .title(Line::from(vec![
                Span::styled(" ", surface),
                Span::styled(
                    title,
                    surface.fg(theme::FG_BRIGHT).add_modifier(Modifier::BOLD),
                ),
                Span::styled(" ", surface),
            ]));
        let inner = block.inner(outer);
        frame.render_widget(block, outer);
        let hints = hint_lines(&self.visible_hints(area), inner.width);
        let rows = hints.len() as u16;
        if inner.height <= rows {
            return inner;
        }
        let gap = u16::from(rows > 0 && inner.height > rows + 1);
        let hint_area = Rect {
            y: inner.y + inner.height - rows,
            height: rows,
            ..inner
        };
        frame.render_widget(Paragraph::new(hints), hint_area);
        Rect {
            height: inner.height - rows - gap,
            ..inner
        }
    }
}

/// Hint chips (`key label`) joined by ` · `, wrapping between chips so a
/// hint never splits mid-pair or overruns the border.
fn hint_lines(hints: &[&Hint], width: u16) -> Vec<Line<'static>> {
    let width = width as usize;
    let mut lines = Vec::new();
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut used = 0;
    for (key, label) in hints {
        let chip = key.width() + 1 + label.width();
        let separator = if spans.is_empty() { 0 } else { 3 };
        if !spans.is_empty() && used + separator + chip > width {
            lines.push(Line::from(std::mem::take(&mut spans)));
            used = 0;
        }
        if !spans.is_empty() {
            spans.push(Span::styled(" · ", theme::dim()));
            used += 3;
        }
        spans.push(Span::styled(key.clone(), theme::bold(theme::ACCENT)));
        spans.push(Span::styled(format!(" {label}"), theme::dim()));
        used += chip;
    }
    if !spans.is_empty() {
        lines.push(Line::from(spans));
    }
    lines
}

/// Help headings read in lowercase like the pane titles, but a key named
/// in parentheses keeps its case: `Performance (P)` is `performance (P)`.
fn help_heading(line: &str) -> String {
    match line.split_once(" (") {
        Some((name, key)) => format!("{} ({key}", name.to_lowercase()),
        None => line.to_lowercase(),
    }
}

/// A thumb on the frame's right border when `total` rows overflow the
/// `visible` rows of the content area (which excludes the hint rows).
pub(super) fn scrollbar(
    frame: &mut Frame<'_>,
    outer: Rect,
    border: Color,
    total: usize,
    offset: usize,
    visible: usize,
) {
    if total <= visible {
        return;
    }
    let mut state = ScrollbarState::new(total.saturating_sub(visible)).position(offset);
    frame.render_stateful_widget(
        Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(Some("│"))
            .track_style(Style::new().fg(border).bg(theme::BG_ALT))
            .thumb_symbol("┃")
            .thumb_style(Style::new().fg(theme::FG_BRIGHT).bg(theme::BG_ALT)),
        outer.inner(Margin {
            vertical: 1,
            horizontal: 0,
        }),
        &mut state,
    );
}

/// Fit spans into exactly `width` cells: the overflowing span is cut with
/// an ellipsis and the rest of the row is padded.
pub(super) fn fit_spans(spans: Vec<Span<'static>>, width: usize, pad: Style) -> Vec<Span<'static>> {
    let mut out = Vec::with_capacity(spans.len() + 1);
    let mut used = 0;
    for span in spans {
        let cells = span.content.width();
        if used + cells <= width {
            used += cells;
            out.push(span);
            continue;
        }
        let room = width - used;
        if room > 0 {
            out.push(Span::styled(truncate_end(&span.content, room), span.style));
            used = width;
        }
        break;
    }
    if used < width {
        out.push(Span::styled(" ".repeat(width - used), pad));
    }
    out
}

/// A list row: cursor marker, content, and the selection background.
fn list_row(spans: Vec<Span<'static>>, selected: bool, width: usize) -> Line<'static> {
    let mut all = vec![if selected {
        Span::styled("› ", theme::bold(theme::ACCENT))
    } else {
        Span::raw("  ")
    }];
    all.extend(spans);
    let mut spans = fit_spans(all, width, Style::new());
    if selected {
        for span in &mut spans {
            span.style = span.style.bg(theme::SELECTED_BG);
        }
    }
    Line::from(spans)
}

/// Keep the cursor in view, centered when the list scrolls.
fn list_offset(selected: usize, total: usize, visible: usize) -> usize {
    selected
        .saturating_sub(visible / 2)
        .min(total.saturating_sub(visible))
}

fn label_style(selected: bool) -> Style {
    if selected {
        theme::bold(theme::FG_BRIGHT)
    } else {
        theme::fg(theme::FG)
    }
}

/// The query line a search draws above what it narrows: `/` (in the accent
/// while typing), the query with a drawn `▌` caret while typing, and
/// `trailing` (a match count) dim. With no query and no typing it shows
/// `placeholder`, which says what `/` would do.
pub(super) fn search_line(
    search: &crate::model::ListSearch,
    width: usize,
    placeholder: &str,
    trailing: &str,
) -> Line<'static> {
    let mut spans = vec![Span::styled(
        "/",
        theme::bold(if search.typing {
            theme::ACCENT
        } else {
            theme::FG_DIM
        }),
    )];
    let room = width.saturating_sub(1 + trailing.width());
    let style = theme::fg(theme::FG_BRIGHT);
    if search.typing {
        // A drawn `▌` at the caret; it reserves one cell
        // so the caret never falls off the end.
        let (text, cursor) = search.editor.viewport(room.saturating_sub(1));
        let at = text
            .char_indices()
            .scan(0usize, |cells, (index, ch)| {
                let here = *cells;
                *cells += unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
                Some((index, here))
            })
            .find(|(_, cells)| *cells >= usize::from(cursor))
            .map_or(text.len(), |(index, _)| index);
        spans.push(Span::styled(text[..at].to_owned(), style));
        spans.push(Span::styled("▌", theme::fg(theme::ACCENT)));
        let tail = room.saturating_sub(text[..at].width() + 1);
        if text.is_empty() {
            spans.push(Span::styled(fit(placeholder, tail), theme::dim()));
        } else {
            spans.push(Span::styled(fit(&text[at..], tail), style));
        }
    } else if search.text().is_empty() {
        spans.push(Span::styled(fit(placeholder, room), theme::dim()));
    } else {
        let (text, _) = search.editor.viewport(room);
        spans.push(Span::styled(fit(&text, room), style));
    }
    spans.push(Span::styled(trailing.to_owned(), theme::dim()));
    Line::from(spans)
}

/// Rows the search input takes at the top of a layer: its line and a gap.
const SEARCH_ROWS: u16 = 2;

/// The search input every layer that `/` searches keeps at its top, typing
/// or not, so the list below never moves when `/` is pressed. `idle` reads
/// after a dim `/` while nothing is typed; `typing` fills an empty query
/// being typed. Returns the area below it.
pub(super) fn search_bar(
    frame: &mut Frame<'_>,
    body: Rect,
    search: &crate::model::ListSearch,
    idle: &str,
    typing: &str,
    trailing: &str,
) -> Rect {
    // On a screen too short for the input and a list, an idle input gives
    // its rows to the list.
    let idle_search = !search.typing && search.text().is_empty();
    if body.height == 0 || (idle_search && body.height < SEARCH_ROWS + 2) {
        return body;
    }
    let placeholder = if search.typing { typing } else { idle };
    frame.render_widget(
        Paragraph::new(search_line(
            search,
            body.width as usize,
            placeholder,
            trailing,
        )),
        Rect { height: 1, ..body },
    );
    let skip = SEARCH_ROWS.min(body.height);
    Rect {
        y: body.y + skip,
        height: body.height - skip,
        ..body
    }
}

/// What an idle search input says `/` does.
const SEARCH_IDLE: &str = " to search";
/// What an empty search input says while typing.
const SEARCH_TYPING: &str = "type to filter";

// ── Pickers ─────────────────────────────────────────────────────────────

enum PickRow {
    Group(String),
    Spacer,
    Option(usize),
    /// Read-only text below the entries, such as a session summary.
    Note(String, bool),
}

/// The highlighted session's summary, from the prepared board: the slot's
/// own on its attach row, or a highlighted other session's. `Some("")`
/// means a session with no summary yet.
fn session_summary(board: &crate::Board, picker: &PickerPrompt) -> Option<String> {
    let PickerAction::Actions {
        sessions: Some(ops),
        ..
    } = &picker.action
    else {
        return None;
    };
    let value = picker.options.get(picker.selected)?.value.as_deref()?;
    let choice = if value == crate::menus::sessions::OP_ATTACH {
        ops.own.as_ref()
    } else {
        crate::menus::sessions::other_session(ops, value)
    }?;
    if choice.mode != SessionMode::Resume {
        return None;
    }
    let id = choice.session_id.as_deref();
    let summary = board
        .rows
        .iter()
        .flat_map(|row| row.sessions.iter())
        .chain(board.slot_sessions.values().flatten())
        .find(|session| id.is_some_and(|id| session.id == id))
        .and_then(|session| session.summary.clone());
    Some(summary.unwrap_or_default())
}

fn picker(
    frame: &mut Frame<'_>,
    area: Rect,
    picker: &PickerPrompt,
    primary: &str,
    summary: Option<&str>,
) {
    let actions = matches!(picker.action, PickerAction::Actions { .. });
    let search = picker.filter.as_ref().map(|filter| &filter.search);
    let idle_search = crate::model::ListSearch::default();
    // While searching, letters and digits type the query, so the key column
    // that names them goes.
    let chords = search.is_none() && picker.options.iter().any(|option| option.chord.is_some());
    let digit_rows = crate::model::digit_rows(picker);
    let digits = search.is_none() && !digit_rows.is_empty() && picker.options.len() <= 9;
    let shown = crate::model::picker_matches(picker);
    let glyphs = matches!(
        picker.action,
        PickerAction::Status { .. } | PickerAction::Harness { .. }
    );

    // Action palettes group their entries as `group: name`; the group
    // becomes a header and the entry keeps only its name.
    let mut rows = Vec::with_capacity(picker.options.len());
    let split =
        |option: &'_ crate::PickerOption| match option.label.split_once(": ").filter(|_| actions) {
            Some((group, label)) if !group.is_empty() => (Some(group.to_owned()), label.to_owned()),
            _ => (None, option.label.clone()),
        };
    let labels: Vec<String> = picker
        .options
        .iter()
        .map(|option| split(option).1)
        .collect();
    let mut current: Option<String> = None;
    for (at, &index) in shown.iter().enumerate() {
        let (group, _) = split(&picker.options[index]);
        // One blank before every group change except at the top; entries
        // inside a group stay contiguous.
        if at == 0 || group != current {
            if at > 0 {
                rows.push(PickRow::Spacer);
            }
            if let Some(group) = &group {
                rows.push(PickRow::Group(group.clone()));
            }
            current = group;
        }
        rows.push(PickRow::Option(index));
    }
    // TS shows the highlighted session's last summary under the entries.
    if let Some(summary) = summary {
        rows.push(PickRow::Spacer);
        rows.push(PickRow::Note("── summary ──".into(), true));
        rows.push(PickRow::Spacer);
        let text = if summary.is_empty() {
            "(no summary yet)"
        } else {
            summary
        };
        rows.extend(
            wrap(text, 72)
                .into_iter()
                .take(6)
                .map(|line| PickRow::Note(line, false)),
        );
    }

    let title = picker.title.as_str();
    let mut extra = Vec::new();
    match &picker.action {
        PickerAction::Status { .. } => extra.push(hint("m", "note")),
        PickerAction::Actions {
            sessions: Some(ops),
            ..
        } if ops.next.is_some() => extra.push(hint("tab", "harness")),
        _ => {}
    }
    // The key that opened this picker re-presses to confirm (see the
    // model's opener table), so the hint names the surface's own key.
    let opener = match &picker.action {
        PickerAction::Actions { surface, sessions } => Some(match surface {
            crate::ActionSurface::Row { .. } if sessions.is_some() => ";",
            crate::ActionSurface::Row { .. } => "a",
            crate::ActionSurface::Manager { .. } => "M",
            crate::ActionSurface::Slot {
                target: crate::SessionTarget::Dotfiles,
            } => ">",
            crate::ActionSurface::Slot { .. } => "<",
        }),
        PickerAction::Harness { .. } => Some("F12"),
        PickerAction::Status { .. } => Some("u"),
        PickerAction::Base { .. } => Some("b"),
        _ => None,
    };
    let hints = if search.is_some_and(|search| search.typing) {
        vec![
            hint("type", "filter"),
            hint("↑↓", "move"),
            hint("enter", "pick"),
            hint("esc", "clear"),
        ]
    } else {
        let mut hints = vec![hint("j/k", "move")];
        let days = matches!(picker.action, PickerAction::SetAside { .. });
        match (chords, digits || days) {
            (true, true) => hints.push(hint("letter / 1-9", "quick pick")),
            (true, false) => hints.push(hint("letter", "quick pick")),
            (false, true) => hints.push(hint("1-9", "quick pick")),
            (false, false) => {}
        }
        hints.push(hint(
            opener.map_or("enter".to_owned(), |key| format!("{key} / enter")),
            "pick",
        ));
        hints.extend(extra);
        hints.push(hint("esc / q", "cancel"));
        hints
    };
    let modal = Modal::new(title, hints);

    let prefix = 2 + if chords || digits { 2 } else { 0 } + if glyphs { 3 } else { 0 };
    let widest = labels
        .iter()
        .zip(&picker.options)
        .map(|(label, option)| {
            label.width()
                + option
                    .detail
                    .as_deref()
                    .map_or(0, |detail| detail.width() + 3)
        })
        .max()
        .unwrap_or(0);
    // Action palettes take the wide frame (TS ~98 columns) so the
    // trailing detail column is legible rather than cut to a stub.
    let wanted = if actions {
        (prefix + widest + 2).max(ACTION_PICKER_WIDTH)
    } else {
        prefix + widest + 2
    };
    let outer = modal.place(
        area,
        wanted,
        rows.len().max(1) + usize::from(SEARCH_ROWS),
        false,
    );
    let framed = modal.draw(frame, area, outer);
    let width = framed.width as usize;
    if framed.height == 0 || width == 0 {
        return;
    }
    let body = search_bar(
        frame,
        framed,
        search.unwrap_or(&idle_search),
        SEARCH_IDLE,
        SEARCH_TYPING,
        "",
    );
    let visible = body.height as usize;
    if visible == 0 {
        return;
    }
    if shown.is_empty() {
        let empty = if picker.options.is_empty() {
            "nothing to pick"
        } else {
            "no matches"
        };
        frame.render_widget(Paragraph::new(Line::styled(empty, theme::dim())), body);
        return;
    }
    let cursor = rows
        .iter()
        .position(|row| matches!(row, PickRow::Option(index) if *index == picker.selected))
        .unwrap_or(0);
    // Keep the group header above the first entry visible at the top.
    let offset = list_offset(cursor, rows.len(), visible);
    let lines = rows
        .iter()
        .skip(offset)
        .take(visible)
        .map(|row| match row {
            PickRow::Group(group) => Line::from(vec![
                Span::raw("  "),
                Span::styled(
                    truncate_end(&group.to_lowercase(), width.saturating_sub(2)),
                    theme::dim().add_modifier(Modifier::BOLD),
                ),
            ]),
            PickRow::Spacer => Line::default(),
            PickRow::Note(text, header) => Line::from(vec![
                Span::raw(if *header { "" } else { " " }),
                Span::styled(
                    truncate_end(text, width.saturating_sub(1)),
                    if *header {
                        theme::dim().add_modifier(Modifier::BOLD)
                    } else {
                        theme::dim()
                    },
                ),
            ]),
            PickRow::Option(index) => {
                let option = &picker.options[*index];
                let selected = *index == picker.selected;
                let mut spans = Vec::new();
                // Palette letters stay in the accent on every row, as in TS:
                // they are the palette's primary way to pick.
                let key_color = if selected || actions {
                    theme::ACCENT
                } else {
                    theme::FG_DIM
                };
                if chords || digits {
                    let digit = digits
                        .then(|| digit_rows.iter().position(|&row| row == *index))
                        .flatten();
                    let key = match (option.chord, digit) {
                        (Some(chord), _) => format!("{chord} "),
                        (None, Some(digit)) => format!("{} ", digit + 1),
                        (None, None) => "  ".to_owned(),
                    };
                    spans.push(Span::styled(key, theme::fg(key_color)));
                }
                if glyphs {
                    let (glyph, color) = picker_glyph(&picker.action, option, primary);
                    spans.push(Span::styled(format!("{glyph}  "), theme::fg(color)));
                }
                // A parenthesised detail is the reason a row cannot be picked.
                let blocked = actions
                    && option
                        .detail
                        .as_deref()
                        .is_some_and(|detail| detail.starts_with('('));
                let mut label = option_label(&labels[*index], actions, selected);
                if blocked {
                    for span in &mut label {
                        span.style = if selected {
                            theme::fg(theme::FG_MID)
                        } else {
                            theme::dim()
                        };
                    }
                }
                if let Some(detail) = option.detail.as_deref() {
                    // Right-align the detail; the label gives way first. The
                    // detail keeps half the row, and whatever a short label
                    // leaves beyond that.
                    let used = 2 + spans.iter().map(|span| span.content.width()).sum::<usize>();
                    let label_full = label.iter().map(|span| span.content.width()).sum::<usize>();
                    let detail = truncate_end(
                        detail,
                        (width.saturating_sub(used + 4) / 2)
                            .max(width.saturating_sub(used + label_full + 3)),
                    );
                    let room = width.saturating_sub(used + detail.width() + 2);
                    label = fit_spans(label, room, Style::new());
                    let label_width = label.iter().map(|span| span.content.width()).sum::<usize>();
                    spans.extend(label);
                    spans.push(Span::raw(" ".repeat(room.saturating_sub(label_width) + 1)));
                    spans.push(Span::styled(
                        detail,
                        if blocked {
                            theme::dim().add_modifier(Modifier::ITALIC)
                        } else {
                            theme::dim()
                        },
                    ));
                } else {
                    spans.extend(label);
                }
                list_row(spans, selected, width)
            }
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines), body);
    scrollbar(
        frame,
        outer,
        modal.border,
        rows.len(),
        offset,
        body.height as usize,
    );
}

/// The `v` picker: what is typed on top, then one list in quiet groups (the
/// Inbox, the sections on the board, recent ones) and, for a name it does
/// not list, the row that makes it a new section.
fn section_picker(frame: &mut Frame<'_>, area: Rect, picker: &PickerPrompt) {
    use crate::model::{SectionChoice, section_choices, section_cursor};
    let choices = section_choices(picker);
    let cursor = section_cursor(picker, &choices);
    let search = picker
        .filter
        .as_ref()
        .map(|filter| filter.search.clone())
        .unwrap_or_default();
    let mut rows = Vec::with_capacity(choices.len() + 4);
    let mut group: Option<&str> = None;
    for (at, choice) in choices.iter().enumerate() {
        let here = match choice {
            SectionChoice::Listed(index) => picker.options[*index].group.as_deref(),
            SectionChoice::Create(_) => None,
        };
        if at > 0 && (here != group || matches!(choice, SectionChoice::Create(_))) {
            rows.push(PickRow::Spacer);
            if let Some(label) = here {
                rows.push(PickRow::Group(label.to_owned()));
            }
        } else if at == 0
            && let Some(label) = here
        {
            rows.push(PickRow::Group(label.to_owned()));
        }
        group = here;
        rows.push(PickRow::Option(at));
    }
    let hints = if search.typing {
        vec![
            hint("type", "filter or name"),
            hint("↑↓", "move"),
            hint("enter", "move here"),
            hint("esc", "clear"),
        ]
    } else {
        vec![
            hint("j/k", "move"),
            hint("enter", "move here"),
            hint("esc / q", "cancel"),
        ]
    };
    let modal = Modal::new(picker.title.clone(), hints);
    let label = |choice: &SectionChoice| match choice {
        SectionChoice::Listed(index) => picker.options[*index].label.clone(),
        SectionChoice::Create(name) => format!("+ new section \"{name}\""),
    };
    let widest = choices
        .iter()
        .map(|choice| {
            let detail = match choice {
                SectionChoice::Listed(index) => picker.options[*index]
                    .detail
                    .as_deref()
                    .map_or(0, |detail| detail.width() + 3),
                SectionChoice::Create(_) => 0,
            };
            label(choice).width() + detail
        })
        .max()
        .unwrap_or(0);
    let placeholder = if search.typing {
        "type to filter, or a new name"
    } else {
        " to search, or to name a new section"
    };
    let wanted = (widest + 4).max(placeholder.width() + 6).max(40);
    let outer = modal.place(area, wanted, rows.len() + usize::from(SEARCH_ROWS), false);
    let body = modal.draw(frame, area, outer);
    let width = body.width as usize;
    if body.height == 0 || width == 0 {
        return;
    }
    let list = search_bar(frame, body, &search, placeholder, placeholder, "");
    let visible = list.height as usize;
    if visible == 0 {
        return;
    }
    let drawn_cursor = rows
        .iter()
        .position(|row| matches!(row, PickRow::Option(at) if *at == cursor))
        .unwrap_or(0);
    let offset = list_offset(drawn_cursor, rows.len(), visible);
    let lines = rows
        .iter()
        .skip(offset)
        .take(visible)
        .map(|row| match row {
            PickRow::Group(group) => Line::from(vec![
                Span::raw("  "),
                Span::styled(
                    truncate_end(group, width.saturating_sub(2)),
                    theme::dim().add_modifier(Modifier::BOLD),
                ),
            ]),
            PickRow::Option(at) => {
                let selected = *at == cursor;
                let choice = &choices[*at];
                let (name, detail) = match choice {
                    SectionChoice::Listed(index) => {
                        let option = &picker.options[*index];
                        (
                            vec![Span::styled(option.label.clone(), label_style(selected))],
                            option.detail.clone(),
                        )
                    }
                    SectionChoice::Create(name) => (
                        vec![
                            Span::styled("+ ", theme::bold(theme::ACCENT)),
                            Span::styled("new section ", label_style(selected)),
                            Span::styled(format!("\"{name}\""), theme::bold(theme::FG_BRIGHT)),
                        ],
                        None,
                    ),
                };
                let Some(detail) = detail else {
                    return list_row(
                        fit_spans(name, width.saturating_sub(2), Style::new()),
                        selected,
                        width,
                    );
                };
                // The row's own section reads in the accent; counts and ages
                // stay quiet.
                let detail_style = if detail == "here" {
                    theme::fg(theme::ACCENT)
                } else {
                    theme::dim()
                };
                let detail = truncate_end(&detail, width.saturating_sub(6) / 2);
                let room = width.saturating_sub(2 + detail.width() + 2);
                let name = fit_spans(name, room, Style::new());
                let used: usize = name.iter().map(|span| span.content.width()).sum();
                let mut spans = name;
                spans.push(Span::raw(" ".repeat(room.saturating_sub(used) + 1)));
                spans.push(Span::styled(detail, detail_style));
                list_row(spans, selected, width)
            }
            PickRow::Spacer | PickRow::Note(..) => Line::default(),
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines), list);
    scrollbar(frame, outer, modal.border, rows.len(), offset, visible);
}

/// An action's availability reason trails its name in parentheses; the
/// entry is unavailable, so the whole row recedes. A session's `· live`
/// suffix reads as state, in the ok color.
fn option_label(label: &str, actions: bool, selected: bool) -> Vec<Span<'static>> {
    if actions
        && label.ends_with(')')
        && let Some(open) = label.rfind(" (")
    {
        return vec![
            Span::styled(
                label[..open].to_owned(),
                if selected {
                    theme::fg(theme::FG_MID)
                } else {
                    theme::dim()
                },
            ),
            Span::styled(
                label[open..].to_owned(),
                theme::dim().add_modifier(Modifier::ITALIC),
            ),
        ];
    }
    if let Some(name) = label.strip_suffix(" · live") {
        return vec![
            Span::styled(name.to_owned(), label_style(selected)),
            Span::styled(" · ", theme::dim()),
            Span::styled("live", theme::fg(theme::OK)),
        ];
    }
    vec![Span::styled(label.to_owned(), label_style(selected))]
}

/// The glyph column doubles as a legend: status pickers show the exact
/// dot the list draws; session pickers show the harness.
fn picker_glyph(
    action: &PickerAction,
    option: &crate::PickerOption,
    primary: &str,
) -> (&'static str, Color) {
    match action {
        PickerAction::Status { .. } => {
            match option.value.as_deref().and_then(crate::history::work_state) {
                // Ready with post-merge steps owes a check: warn, as TS.
                Some(state) if option.verify_after_merge.is_some() => {
                    (badges::work_state_glyph(state), theme::WARN)
                }
                Some(state) => (
                    badges::work_state_glyph(state),
                    badges::work_state_color(state),
                ),
                // Clearing has no state to draw, as in TS.
                None => (" ", theme::FG_DIM),
            }
        }
        PickerAction::Harness { .. } => {
            let harness = option.value.as_deref().unwrap_or(primary);
            (
                badges::harness_glyph(harness),
                badges::harness_color(harness),
            )
        }
        _ => (" ", theme::FG),
    }
}

fn yank(frame: &mut Frame<'_>, model: &Model, area: Rect, selected: usize) {
    let choices = model.yank_choices();
    let modal = Modal::new(
        "Yank · pick what to copy",
        vec![
            hint("j/k", "move"),
            hint("letter / 1-9", "quick pick"),
            hint("y / enter", "copy"),
            hint("esc / q", "cancel"),
        ],
    );
    let label_width = choices
        .iter()
        .map(|(_, label, _)| label.width())
        .max()
        .unwrap_or(0)
        + 2;
    let widest = choices
        .iter()
        .map(|(_, _, value)| value.lines().next().unwrap_or("").width() + 12)
        .max()
        .unwrap_or(0);
    let outer = modal.place(area, 4 + label_width + widest, choices.len().max(1), false);
    let body = modal.draw(frame, area, outer);
    let (width, visible) = (body.width as usize, body.height as usize);
    if visible == 0 || width == 0 {
        return;
    }
    if choices.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::styled("nothing to copy", theme::dim())),
            body,
        );
        return;
    }
    let offset = list_offset(selected, choices.len(), visible);
    let lines = choices
        .iter()
        .enumerate()
        .skip(offset)
        .take(visible)
        .map(|(index, (key, label, value))| {
            let is_selected = index == selected;
            let mut spans = vec![
                Span::styled(
                    format!("{key} "),
                    theme::fg(if is_selected {
                        theme::ACCENT
                    } else {
                        theme::FG_DIM
                    }),
                ),
                Span::styled(fit(label, label_width), theme::fg(theme::FG_MID)),
            ];
            let mut value_lines = value.lines();
            match value_lines.next().filter(|line| !line.trim().is_empty()) {
                Some(first) => {
                    let room = width.saturating_sub(4 + label_width);
                    // A path keeps its end, which names the checkout.
                    let shown = if *label == "path" {
                        super::text::truncate_start(first, room)
                    } else {
                        super::text::truncate_middle(first, room)
                    };
                    spans.push(Span::styled(shown, label_style(is_selected)));
                    let more = value_lines.count();
                    if more > 0 {
                        spans.push(Span::styled(format!("  +{more} lines"), theme::dim()));
                    }
                }
                None => spans.push(Span::styled(
                    "(none)",
                    theme::dim().add_modifier(Modifier::ITALIC),
                )),
            }
            list_row(spans, is_selected, width)
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines), body);
    scrollbar(
        frame,
        outer,
        modal.border,
        choices.len(),
        offset,
        body.height as usize,
    );
}

// ── Confirmation ────────────────────────────────────────────────────────

fn confirm_verb(action: &ConfirmAction) -> &'static str {
    match action {
        ConfirmAction::CopyDetails { .. } => "copy details",
        ConfirmAction::HardRefresh => "clear caches",
        ConfirmAction::StopTerminal { .. } => "stop",
        ConfirmAction::KillAction { .. } => "kill",
        ConfirmAction::RestoreRemoved { .. } => "restore",
        ConfirmAction::Github { ship: true, .. } => "ship",
        ConfirmAction::Github { ship: false, .. } => "mark ready",
        ConfirmAction::Remove { .. } => "remove",
        ConfirmAction::DeleteSection { .. } => "delete",
        ConfirmAction::DismissFailedRemoval { .. } => "dismiss",
        ConfirmAction::CleanupTargets { .. } => "clean",
        ConfirmAction::RestackIdle { .. } => "restack",
        #[allow(unreachable_patterns)]
        _ => "confirm",
    }
}

fn destructive(action: &ConfirmAction) -> bool {
    !matches!(
        action,
        ConfirmAction::Finished
            | ConfirmAction::CopyDetails { .. }
            | ConfirmAction::RestoreRemoved { .. }
            | ConfirmAction::Github { .. }
            | ConfirmAction::DismissFailedRemoval { .. }
    )
}

/// How a confirmation line reads: hazards are loud, kept rows recede, and
/// removals carry the trash glyph so a cleanup list scans as two columns.
fn confirm_line_kind(line: &str) -> (Option<(&'static str, Color)>, Style) {
    // Fleet cleanup prefixes each line with its host label.
    let body = line
        .split_once(": ")
        .map_or(line, |(_, rest)| rest)
        .trim_start();
    let starts = |prefix: &str| line.starts_with(prefix) || body.starts_with(prefix);
    let lower = line.to_lowercase();
    if starts("Will discard")
        || starts("Destroy")
        || starts("Checkout or hazards changed")
        || lower.contains("will be lost")
    {
        (Some((glyphs::CONFLICT, theme::ERR)), theme::fg(theme::ERR))
    } else if starts("Keep ") {
        (Some((glyphs::SLASH, theme::WARN)), theme::fg(theme::FG_MID))
    } else if starts("Remove ") {
        (Some((glyphs::TRASH, theme::FG_DIM)), theme::fg(theme::FG))
    } else if lower.contains("unavailable")
        || lower.contains("warning")
        || lower.contains("failed")
        || lower.contains("unexpected")
        || lower.contains("invalid")
    {
        (
            Some((glyphs::CONFLICT, theme::WARN)),
            theme::fg(theme::WARN),
        )
    } else {
        (None, theme::fg(theme::FG))
    }
}

/// Wrapped confirmation body: one entry of styled visual rows per logical
/// line. The first line names the subject, so it is bright.
fn confirm_rows(confirm: &ConfirmPrompt, width: usize) -> Vec<Vec<Line<'static>>> {
    confirm
        .lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            let (glyph, mut style) = confirm_line_kind(line);
            if index == 0 && glyph.is_none() && confirm.lines.len() > 1 {
                style = theme::bold(theme::FG_BRIGHT);
            }
            let indent = if glyph.is_some() { 3 } else { 0 };
            // Nerd Font glyphs measure one cell but paint two; a spare
            // cell keeps a hazard line off the right border.
            wrap(line, width.saturating_sub(indent + 1).max(1))
                .into_iter()
                .enumerate()
                .map(|(row, text)| {
                    let lead = match (row, glyph) {
                        (0, Some((glyph, color))) => {
                            Span::styled(format!("{glyph}  "), theme::fg(color))
                        }
                        _ => Span::raw(" ".repeat(indent)),
                    };
                    Line::from(vec![lead, Span::styled(text, style)])
                })
                .collect()
        })
        .collect()
}

fn confirmation(
    frame: &mut Frame<'_>,
    area: Rect,
    confirm: &mut ConfirmPrompt,
    cleanup_review: Option<&CleanupReview>,
) {
    let cancel = confirm
        .cancel_key
        .filter(|key| !matches!(key, 'n' | 'q'))
        .map_or("n / esc / q".to_owned(), |key| {
            format!("n / {key} / esc / q")
        });
    if let ConfirmAction::CleanupTargets { targets } = &confirm.action
        && let Some(review) = cleanup_review.filter(|review| review.belongs_to(Some(targets)))
    {
        let hints = vec![hint("y / enter", "clean"), hint(cancel, "cancel")];
        clean::draw(
            frame,
            area,
            &confirm.title,
            hints,
            theme::WARN,
            review,
            &mut confirm.selected,
        );
        return;
    }
    let mut hints = if matches!(confirm.action, ConfirmAction::CopyDetails { .. }) {
        vec![hint("c", "copy details"), hint("enter / esc", "dismiss")]
    } else if confirm.action == ConfirmAction::Finished {
        vec![hint("enter / esc", "close")]
    } else {
        vec![
            hint("y / enter", confirm_verb(&confirm.action)),
            hint(cancel, "cancel"),
        ]
    };
    let widest = confirm
        .lines
        .iter()
        // A glyph line takes a three-cell lead and keeps one spare cell
        // (see `confirm_rows`), so size for both or it wraps one word.
        .map(|line| {
            line.width()
                + 4
                + if confirm_line_kind(line).0.is_some() {
                    3
                } else {
                    0
                }
        })
        .max()
        .unwrap_or(0)
        .max(confirm.title.width() + 4)
        .clamp(44, 80);
    // Measure at the width the frame will actually get.
    let probe = Modal::new(confirm.title.clone(), hints.clone());
    let probe_width = probe.place(area, widest, 1, false).width.saturating_sub(4) as usize;
    let total: usize = confirm_rows(confirm, probe_width)
        .iter()
        .map(Vec::len)
        .sum();
    let max_body = probe.place(area, widest, usize::MAX / 4, false).height as usize;
    if total + 6 > max_body {
        hints.insert(0, hint("j/k", "scroll"));
    }
    let modal = Modal::new(confirm.title.clone(), hints).border(if destructive(&confirm.action) {
        theme::WARN
    } else {
        theme::ACCENT
    });
    let outer = modal.place(area, widest, total.max(1), false);
    let body = modal.draw(frame, area, outer);
    let (width, visible) = (body.width as usize, body.height as usize);
    if visible == 0 || width == 0 {
        return;
    }
    let rows = confirm_rows(confirm, width);
    // `selected` is the first visible logical line.
    confirm.selected = confirm.selected.min(max_entry_offset(&rows, visible));
    let skipped: usize = rows[..confirm.selected].iter().map(Vec::len).sum();
    let total: usize = rows.iter().map(Vec::len).sum();
    let lines = rows
        .into_iter()
        .skip(confirm.selected)
        .flatten()
        .take(visible)
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines), body);
    scrollbar(
        frame,
        outer,
        modal.border,
        total,
        skipped,
        body.height as usize,
    );
}

/// The last first-entry offset worth scrolling to for wrapped entries:
/// never past the point where the tail already fits in `visible` rows.
fn max_entry_offset(rows: &[Vec<Line<'static>>], visible: usize) -> usize {
    let mut max_offset = rows.len().saturating_sub(1);
    let mut tail = 0;
    for (index, entry) in rows.iter().enumerate().rev() {
        tail += entry.len();
        if tail > visible {
            break;
        }
        max_offset = index;
    }
    max_offset
}

// ── Logs and performance ────────────────────────────────────────────────

/// How long a load runs before its overlay says for how long. The
/// controller reports on a running request every few seconds, and each
/// report redraws the frame, so the figure moves without a timer.
const LOADING_SAID_AFTER: std::time::Duration = std::time::Duration::from_secs(3);

/// The keys that close an overlay, its own included.
fn close_keys(own: Option<char>) -> String {
    match own {
        Some(key) => format!("esc / q / {key}"),
        None => "esc / q".into(),
    }
}

/// What a loading overlay reads after `elapsed`.
pub(super) fn loading_text(elapsed: std::time::Duration) -> String {
    if elapsed < LOADING_SAID_AFTER {
        "loading…".into()
    } else {
        format!("loading… {}s", elapsed.as_secs())
    }
}

/// A log overlay whose content is still being fetched: the frame the log
/// will fill, so the key shows at once and Esc has something to close.
fn loading(frame: &mut Frame<'_>, area: Rect, loading: &crate::model::LoadingPrompt) {
    let modal = Modal::new(
        loading.title.as_str(),
        vec![hint(close_keys(loading.close_key), "cancel")],
    );
    let outer = if area.width < NARROW_WIDTH {
        modal.place(area, area.width as usize, 1, true)
    } else {
        let height = modal.place(area, 0, 1, true).height;
        centered(area, area.width - 4, height)
    };
    let body = modal.draw(frame, area, outer);
    if body.width == 0 || body.height == 0 {
        return;
    }
    frame.render_widget(
        Paragraph::new(Line::styled(
            loading_text(loading.started.elapsed()),
            theme::dim(),
        )),
        body,
    );
}

#[allow(clippy::too_many_arguments)]
fn log(
    frame: &mut Frame<'_>,
    area: Rect,
    title: &str,
    lines: &[String],
    scroll: &mut usize,
    close_key: Option<char>,
    search: &crate::model::ListSearch,
    cleanup_review: Option<&CleanupReview>,
) {
    if title == cleanup::LOG_TITLE
        && let Some(review) = cleanup_review.filter(|review| review.belongs_to(None))
    {
        let hints = vec![
            hint("g/G", "top / bottom"),
            hint(close_keys(close_key), "close"),
        ];
        clean::draw(frame, area, title, hints, theme::ACCENT, review, scroll);
        return;
    }
    let hints = if search.typing {
        vec![
            hint("type", "filter"),
            hint("↑↓", "scroll"),
            hint("enter", "apply"),
            hint("esc", "clear"),
        ]
    } else if !search.text().is_empty() {
        vec![
            hint("j/k", "scroll"),
            hint("esc", "clear"),
            hint(close_keys(close_key), "close"),
        ]
    } else {
        vec![
            hint("j/k", "scroll"),
            hint("g/G", "top / bottom"),
            hint(close_keys(close_key), "close"),
        ]
    };
    let lines: Vec<&String> = lines.iter().filter(|line| search.matches(line)).collect();
    let modal = Modal::new(title, hints);
    let outer = if area.width < NARROW_WIDTH {
        modal.place(area, area.width as usize, lines.len(), true)
    } else {
        // Logs are wide content: use the terminal, not the dialog cap.
        let height = modal.place(area, 0, lines.len(), true).height;
        centered(area, area.width - 4, height)
    };
    let framed = modal.draw(frame, area, outer);
    let width = framed.width as usize;
    if framed.height == 0 || width == 0 {
        return;
    }
    let count = if search.is_empty() {
        String::new()
    } else {
        format!(
            "  {} line{}",
            lines.len(),
            if lines.len() == 1 { "" } else { "s" }
        )
    };
    let body = search_bar(frame, framed, search, SEARCH_IDLE, SEARCH_TYPING, &count);
    let visible = body.height as usize;
    if visible == 0 {
        return;
    }
    *scroll = (*scroll).min(lines.len().saturating_sub(visible));
    let rendered = if lines.is_empty() {
        vec![Line::styled(
            if search.is_empty() {
                "no output"
            } else {
                "no matching lines"
            },
            theme::dim(),
        )]
    } else {
        lines
            .iter()
            .skip(*scroll)
            .take(visible)
            .map(|line| Line::styled(truncate_end(line, width), log_style(line)))
            .collect()
    };
    frame.render_widget(Paragraph::new(rendered), body);
    scrollbar(
        frame,
        outer,
        modal.border,
        lines.len(),
        *scroll,
        body.height as usize,
    );
}

/// Rows of the automations overlay. Every entry is one line (cut, never
/// wrapped), so the count is the scroll range at any width.
pub(crate) fn automation_line_count(board: &crate::Board) -> usize {
    automation_lines(board, 0).len()
}

/// Widest a rule or target column grows before its names are cut.
const AUTOMATION_NAME_CELLS: usize = 24;

/// One block's entries as aligned columns: rule, target, then the block's
/// own cells. Each column is as wide as its widest cell in the block, so
/// states and ages line up under each other; the last cell runs free.
fn automation_table(rows: Vec<(String, String, Vec<Span<'static>>)>) -> Vec<Line<'static>> {
    let name = |text: &str| truncate_end(text, AUTOMATION_NAME_CELLS);
    let rows: Vec<(String, String, Vec<Span<'static>>)> = rows
        .into_iter()
        .map(|(rule, target, cells)| (name(&rule), name(&target), cells))
        .collect();
    let rule_width = rows.iter().map(|row| row.0.width()).max().unwrap_or(0);
    let target_width = rows.iter().map(|row| row.1.width()).max().unwrap_or(0);
    let mut widths: Vec<usize> = Vec::new();
    for (_, _, cells) in &rows {
        for (index, cell) in cells.iter().enumerate() {
            let cells = cell.content.width();
            match widths.get_mut(index) {
                Some(width) => *width = (*width).max(cells),
                None => widths.push(cells),
            }
        }
    }
    rows.into_iter()
        .map(|(rule, target, cells)| {
            let last = cells
                .iter()
                .rposition(|cell| !cell.content.is_empty())
                .map_or(0, |index| index + 1);
            let target = if last == 0 {
                target
            } else {
                fit(&target, target_width)
            };
            let mut spans = vec![
                Span::styled(
                    format!("  {}", fit(&rule, rule_width)),
                    theme::fg(theme::ACCENT),
                ),
                Span::styled(format!(" → {target}"), theme::fg(theme::FG)),
            ];
            for (index, cell) in cells.into_iter().take(last).enumerate() {
                let text = if index + 1 == last {
                    cell.content.into_owned()
                } else {
                    fit(&cell.content, widths[index])
                };
                spans.push(Span::styled(format!("  {text}"), cell.style));
            }
            Line::from(spans)
        })
        .collect()
}

/// The routines, one line each: name, state, next time, how its last run
/// ended, and what else there is to say. The state comes early because a
/// narrow board cuts from the right. `runs` is whether the engine starts any.
fn routine_lines(routines: &[crate::RoutineView], runs: bool, now: u64) -> Vec<Line<'static>> {
    use wt_core::routine::RoutineState as State;
    let (loaded, broken): (Vec<_>, Vec<_>) = routines
        .iter()
        .partition(|routine| routine.state != State::NotLoaded);
    let cells = |routine: &crate::RoutineView| {
        let state = match routine.state {
            State::NeedsYou | State::Failing => theme::fg(theme::WARN),
            State::Stopped | State::NotLoaded => theme::fg(theme::ERR),
            State::Working | State::Starting | State::DueNow => theme::fg(theme::OK),
            State::Scheduled | State::Waiting | State::Paused => theme::dim(),
        };
        let next = routine.next_ms.map_or_else(String::new, |at| {
            format!("next in {}", wt_core::countdown(at - now as i64))
        });
        let last = match &routine.last {
            Some(last) => {
                let pr = last.pr.map(|pr| format!(" (#{pr})")).unwrap_or_default();
                let ended = u64::try_from(last.ended_ms).unwrap_or(0);
                Span::styled(
                    format!("{}{pr} {} ago", last.outcome, super::text::age(ended, now)),
                    theme::fg(if last.failed {
                        theme::ERR
                    } else {
                        theme::FG_MID
                    }),
                )
            }
            None if routine.state == State::NotLoaded => Span::raw(""),
            None => Span::styled("no runs yet", theme::dim()),
        };
        [
            Span::styled(
                truncate_end(&routine.id, AUTOMATION_NAME_CELLS),
                theme::fg(theme::ACCENT),
            ),
            Span::styled(routine.state.text(), state),
            Span::styled(
                next,
                if runs {
                    theme::fg(theme::FG)
                } else {
                    theme::dim()
                },
            ),
            last,
            Span::styled(routine.detail.clone(), theme::dim()),
        ]
    };
    let loaded: Vec<_> = loaded.into_iter().map(cells).collect();
    let broken: Vec<_> = broken.into_iter().map(cells).collect();
    let width = |index: usize, rows: &[[Span<'static>; 5]]| {
        rows.iter()
            .map(|row| row[index].content.width())
            .max()
            .unwrap_or(0)
    };
    let names = width(0, &loaded).max(width(0, &broken));
    let states = width(1, &loaded).max(width(1, &broken));
    // A mistake's text runs on from the state, across the times it has none of.
    let widths = [names, states, width(2, &loaded), width(3, &loaded)];
    loaded
        .into_iter()
        .map(|row| (row, true))
        .chain(broken.into_iter().map(|row| (row, false)))
        .map(|(row, timed)| {
            let mut spans = Vec::new();
            for (index, cell) in row.into_iter().enumerate() {
                let text = match widths.get(index) {
                    Some(0) => continue,
                    Some(_) if index >= 2 && !timed => continue,
                    Some(width) => fit(&cell.content, *width),
                    None => cell.content.into_owned(),
                };
                spans.push(Span::styled(format!("  {text}"), cell.style));
            }
            Line::from(spans)
        })
        .collect()
}

fn automation_lines(board: &crate::Board, now: u64) -> Vec<Line<'static>> {
    let view = &board.automations_view;
    let ago = |at: i64| {
        format!(
            "{} ago",
            super::text::age(u64::try_from(at).unwrap_or(0), now)
        )
    };
    let heading = |text: &str| Line::styled(text.to_owned(), theme::bold(theme::FG));
    let mut lines = Vec::new();
    let state = if board.automations_paused {
        let mut terms = board
            .automations_paused_until
            .as_ref()
            .map(|until| format!(" until {until}"))
            .unwrap_or_default();
        if !board.automations_pause.except.is_empty() {
            let names = board
                .automations_pause
                .except
                .iter()
                .map(|slug| wt_core::sanitize_terminal_text(slug))
                .collect::<Vec<_>>();
            terms.push_str(&format!(
                "{} except {}",
                if terms.is_empty() { "" } else { "," },
                names.join(", ")
            ));
        }
        Span::styled(format!("paused{terms} · A resumes"), theme::fg(theme::WARN))
    } else if !view.enabled {
        Span::styled("off · started with WT_AUTOMATIONS=off", theme::dim())
    } else {
        Span::styled("running · A pauses", theme::fg(theme::OK))
    };
    lines.push(Line::from(vec![
        Span::styled("Engine ", theme::dim()),
        state,
    ]));
    if !view.routines.is_empty() {
        lines.push(Line::default());
        let runs = view.enabled && !board.automations_paused;
        let mut title = vec![Span::styled(
            format!("Routines ({})", view.routines.len()),
            theme::bold(theme::FG),
        )];
        if !runs {
            let why = if view.enabled { "paused" } else { "off" };
            title.push(Span::styled(
                format!(" · none start while the engine is {why}"),
                theme::fg(theme::WARN),
            ));
        }
        lines.push(Line::from(title));
        lines.extend(routine_lines(&view.routines, runs, now));
    }
    lines.push(Line::default());
    lines.push(heading(&format!("Running ({})", view.running.len())));
    if view.running.is_empty() {
        lines.push(Line::styled("  nothing", theme::dim()));
    }
    // A block where no entry has an age has no age column at all.
    let timed = view.running.iter().any(|fire| fire.since_ms.is_some());
    lines.extend(automation_table(
        view.running
            .iter()
            .map(|fire| {
                let mut cells = Vec::new();
                if timed {
                    cells.push(Span::styled(
                        fire.since_ms.map(ago).unwrap_or_default(),
                        theme::fg(theme::FG_MID),
                    ));
                }
                cells.push(Span::styled(fire.detail.clone(), theme::dim()));
                (fire.rule.clone(), fire.target.clone(), cells)
            })
            .collect(),
    ));
    lines.push(Line::default());
    lines.push(heading(&format!("Queued ({})", view.queued.len())));
    if view.queued.is_empty() {
        lines.push(Line::styled("  nothing", theme::dim()));
    }
    lines.extend(automation_table(
        view.queued
            .iter()
            .map(|fire| {
                let remaining = fire.settle_at_ms.saturating_sub(now as i64);
                let when = if now > 0 && remaining > 0 {
                    format!("runs in {}", super::text::age(now, now + remaining as u64))
                } else {
                    format!("waiting for {}", fire.waiting_for)
                };
                (
                    fire.rule.clone(),
                    fire.target.clone(),
                    vec![
                        Span::styled(when, theme::fg(theme::WARN)),
                        Span::styled(fire.detail.clone(), theme::dim()),
                    ],
                )
            })
            .collect(),
    ));
    lines.push(Line::default());
    lines.push(heading(&format!("Recent ({})", view.recent.len())));
    if view.recent.is_empty() {
        lines.push(Line::styled("  nothing recorded", theme::dim()));
    }
    lines.extend(automation_table(
        view.recent
            .iter()
            .map(|record| {
                let color = match record.state.as_str() {
                    "delivered" => theme::OK,
                    "ambiguous" => theme::WARN,
                    "skipped" | "cancelled" => theme::FG_DIM,
                    _ => theme::FG_MID,
                };
                (
                    record.rule.clone(),
                    record.target.clone(),
                    vec![
                        Span::styled(record.state.clone(), theme::fg(color)),
                        Span::styled(ago(record.at_ms), theme::dim()),
                        Span::styled(record.reason.clone().unwrap_or_default(), theme::dim()),
                    ],
                )
            })
            .collect(),
    ));
    lines
}

fn automations(frame: &mut Frame<'_>, area: Rect, board: &crate::Board, scroll: &mut usize) {
    let lines = automation_lines(board, super::text::now_ms());
    let mut hints = vec![
        hint("j/k", "scroll"),
        hint("A", "pause / resume"),
        hint("c", "clear queued"),
    ];
    if !board.automations_view.routines.is_empty() {
        hints.push(hint("r", "run / pause routine"));
    }
    hints.push(hint("esc / q", "close"));
    let modal = Modal::new("Automations", hints);
    let width = lines.iter().map(Line::width).max().unwrap_or(0);
    let outer = modal.place(area, width, lines.len(), false);
    let body = modal.draw(frame, area, outer);
    let (width, visible) = (body.width as usize, body.height as usize);
    if visible == 0 || width == 0 {
        return;
    }
    *scroll = (*scroll).min(lines.len().saturating_sub(visible));
    let rendered = lines
        .into_iter()
        .skip(*scroll)
        .take(visible)
        .map(|line| Line::from(fit_spans(line.spans, width, Style::default())))
        .collect::<Vec<_>>();
    let total = automation_line_count(board);
    frame.render_widget(Paragraph::new(rendered), body);
    scrollbar(frame, outer, modal.border, total, *scroll, visible);
}

fn log_style(line: &str) -> Style {
    let lower = line.to_ascii_lowercase();
    if lower.contains("error") || lower.contains("fail") || lower.contains("panic") {
        theme::fg(theme::ERR)
    } else if lower.contains("warn") {
        theme::fg(theme::WARN)
    } else {
        theme::fg(theme::FG)
    }
}

/// Label column of a perf meter row.
const PERF_LABEL_W: usize = 16;
/// Cells in a perf meter bar.
const PERF_BAR_W: usize = 22;
/// Narrower than this, meter rows drop the bar and keep the numbers.
const PERF_BAR_MIN_WIDTH: usize = PERF_LABEL_W + PERF_BAR_W + 18;

fn perf(frame: &mut Frame<'_>, model: &mut Model, area: Rect) {
    let title = match &model.board.perf_view {
        Some(view) => format!(
            "Perf · {} downstream of wt · sampled {}",
            perf_count(view.downstream_count, "process"),
            view.sampled_at
        ),
        None => "Perf · wt and everything downstream".to_owned(),
    };
    // Same status wording as every pane; a modal title is plain text.
    let title = super::status::chip(
        &super::status::status(model, super::status::PERF),
        ratatui::style::Style::new(),
    )
    .iter()
    .fold(title, |title, span| title + &span.content);
    let modal = Modal::new(
        title,
        vec![
            hint("j/k", "scroll"),
            hint("r", "resample"),
            hint(
                "c",
                if model.perf_continuous {
                    "continuous: on"
                } else {
                    "continuous: off"
                },
            ),
            hint("i", "investigate"),
            hint(close_keys(Some('P')), "close"),
        ],
    );
    // Size the frame to the report, as the other modals are, measuring at
    // the width the frame will get.
    let width = modal
        .place(area, MAX_FRAME_WIDTH as usize, 0, true)
        .width
        .saturating_sub(4) as usize;
    if width == 0 {
        return;
    }
    let (header, lines) = match &model.board.perf_view {
        Some(view) => {
            let (header, mut lines) = perf_view_lines(view, model.last_frame_micros, width);
            // Remote hosts forward their plain report after a `Host:` line.
            if let Some(start) = model
                .board
                .perf
                .iter()
                .position(|line| line.starts_with("Host: "))
            {
                lines.push(Line::default());
                lines.extend(
                    model.board.perf[start..]
                        .iter()
                        .map(|line| perf_line(line, width)),
                );
            }
            (header, lines)
        }
        None if model.board.perf.is_empty() => {
            (vec![Line::styled("sampling…", theme::dim())], Vec::new())
        }
        None => (
            Vec::new(),
            model
                .board
                .perf
                .iter()
                .map(|line| perf_line(line, width))
                .collect(),
        ),
    };
    let rows = header.len() + usize::from(!header.is_empty()) + lines.len();
    let outer = modal.place(area, MAX_FRAME_WIDTH as usize, rows.max(1), false);
    let body = modal.draw(frame, area, outer);
    if body.height == 0 || body.width == 0 {
        return;
    }
    let header_rows = (header.len() as u16).min(body.height);
    frame.render_widget(
        Paragraph::new(header),
        Rect {
            height: header_rows,
            ..body
        },
    );
    let gap = u16::from(header_rows > 0 && body.height > header_rows + 1);
    let list = Rect {
        y: body.y + header_rows + gap,
        height: body.height - header_rows - gap,
        ..body
    };
    let visible = list.height as usize;
    model.perf_max_scroll = lines.len().saturating_sub(visible);
    model.perf_scroll = model.perf_scroll.min(model.perf_max_scroll);
    if visible == 0 {
        return;
    }
    let total = lines.len() + usize::from(header_rows + gap);
    let shown = lines
        .into_iter()
        .skip(model.perf_scroll)
        .take(visible)
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(shown), list);
    scrollbar(
        frame,
        outer,
        modal.border,
        total,
        model.perf_scroll,
        body.height as usize,
    );
}

/// The fixed header (verdict and alarms) and the scrolling body of a
/// prepared perf sample, laid out for `width` cells.
fn perf_view_lines(
    view: &crate::PerfView,
    last_frame_micros: u128,
    width: usize,
) -> (Vec<Line<'static>>, Vec<Line<'static>>) {
    let ceiling = f64::from(view.cores.max(1)) * 100.0;
    let tone = match view.verdict_tone {
        crate::PerfTone::Calm => theme::OK,
        crate::PerfTone::Ours => theme::WARN,
        crate::PerfTone::Elsewhere => theme::INFO,
    };
    // Alarms lead: on a short terminal the header is clipped from the
    // bottom, and a stale or leaking sample must stay visible.
    let mut header = Vec::new();
    if let Some(error) = &view.error {
        header.push(Line::styled(
            truncate_end(
                &format!("resample failed, showing the last good sample: {error}"),
                width,
            ),
            theme::fg(theme::ERR),
        ));
    }
    if !view.orphans.is_empty() {
        header.push(Line::styled(
            truncate_end(
                &format!(
                    "{} leaked: the terminal died but the process survived; see LEAKED below",
                    perf_count(view.orphans.len(), "headless wt instance")
                ),
                width,
            ),
            theme::fg(theme::ERR),
        ));
    }
    header.extend(
        wrap(&view.verdict, width)
            .into_iter()
            .map(|line| Line::styled(line, theme::fg(tone))),
    );

    let mut lines = vec![
        perf_meter(
            "cpu (all)",
            perf_cpu_fraction(view.system_cpu, ceiling),
            format!(
                "{} of {} · {} cores",
                perf_percent(view.system_cpu),
                perf_percent(ceiling),
                view.cores
            ),
            width,
        ),
        perf_meter(
            "cpu (wt)",
            perf_cpu_fraction(view.wt_cpu, ceiling),
            format!(
                "{} · {} rss",
                perf_percent(view.wt_cpu),
                perf_memory(view.wt_rss_kb)
            ),
            width,
        ),
    ];
    if let (Some(used), Some(total)) = (view.memory_used_bytes, view.memory_total_bytes) {
        lines.push(perf_meter(
            "memory",
            if total == 0 {
                0.0
            } else {
                used as f64 / total as f64
            },
            format!(
                "{} of {}",
                perf_memory(used / 1024),
                perf_memory(total / 1024)
            ),
            width,
        ));
    }
    if let Some([one, five, fifteen]) = view.load_average {
        lines.push(perf_text_row(
            "load avg",
            vec![
                Span::styled(
                    format!("{one:.2}   {five:.2}   {fifteen:.2}"),
                    theme::fg(theme::FG),
                ),
                Span::styled("   1m / 5m / 15m", theme::dim()),
            ],
            width,
        ));
    }
    if last_frame_micros > 0 {
        lines.push(perf_text_row(
            "tui draw",
            vec![Span::styled(
                format!("{:.1} ms last frame", last_frame_micros as f64 / 1000.0),
                theme::fg(theme::FG),
            )],
            width,
        ));
    }

    lines.push(Line::default());
    lines.push(section_bar("wt downstream by category", width));
    if view.categories.is_empty() {
        lines.push(Line::styled(
            "nothing running downstream of wt",
            theme::dim(),
        ));
    }
    for group in &view.categories {
        lines.push(perf_meter(
            &group.label,
            perf_cpu_fraction(group.cpu, ceiling),
            format!(
                "{:>5}  {:>6}  {}",
                perf_percent(group.cpu),
                perf_memory(group.rss_kb),
                perf_count(group.count, "proc")
            ),
            width,
        ));
    }
    if !view.sessions.is_empty() {
        lines.push(Line::default());
        lines.push(section_bar("by session", width));
        for group in &view.sessions {
            lines.push(perf_meter(
                &group.label,
                perf_cpu_fraction(group.cpu, ceiling),
                format!(
                    "{:>5}  {:>6}  {}",
                    perf_percent(group.cpu),
                    perf_memory(group.rss_kb),
                    group.summary
                ),
                width,
            ));
        }
    }

    lines.push(Line::default());
    lines.push(section_bar("heaviest processes downstream of wt", width));
    lines.extend(perf_note(
        "%cpu is averaged by ps; on macOS over up to one minute. It is not instantaneous.",
        width,
    ));
    lines.extend(perf_processes(&view.top_downstream, ceiling, width));

    if !view.orphans.is_empty() {
        lines.push(Line::default());
        lines.push(section_bar(
            &format!(
                "LEAKED: {}",
                perf_count(view.orphans.len(), "headless wt instance")
            ),
            width,
        ));
        lines.extend(perf_note(
            "Reparented to launchd when a terminal died and not owned by a com.wt.* job. They keep polling until killed; verify identity first.",
            width,
        ));
        for process in &view.orphans {
            lines.push(Line::from(fit_spans(
                vec![
                    Span::styled(
                        format!("{:>5}", perf_percent(process.cpu)),
                        theme::fg(theme::ERR),
                    ),
                    Span::styled(format!("{:>6}", perf_memory(process.rss_kb)), theme::dim()),
                    Span::styled(format!("  pid {}", process.pid), theme::fg(theme::FG)),
                    Span::styled(format!("  up {}", process.elapsed), theme::dim()),
                ],
                width,
                Style::new(),
            )));
        }
        let pids = view
            .orphans
            .iter()
            .map(|process| process.pid.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        lines.push(Line::styled(
            truncate_end(&format!("  kill {pids}"), width),
            theme::fg(theme::WARN),
        ));
    }

    lines.push(Line::default());
    lines.push(section_bar(
        "heaviest processes not downstream of wt",
        width,
    ));
    lines.extend(perf_note(
        "If the answer to \"why is my machine slow\" is here, it is not wt or its agents.",
        width,
    ));
    lines.extend(perf_processes(&view.top_other, ceiling, width));

    let mut caveats = Vec::new();
    if !view.tmux_probe_available {
        caveats.push("tmux session attribution unavailable.");
    }
    if !view.orphan_probe_available {
        caveats.push("Leaked-instance check unavailable on this platform.");
    }
    if !caveats.is_empty() {
        lines.push(Line::default());
        for caveat in caveats {
            lines.extend(perf_note(caveat, width));
        }
    }
    (header, lines)
}

/// `label  ███░░░  trailing`; narrow frames drop the bar, not the numbers.
fn perf_meter(label: &str, fraction: f64, trailing: String, width: usize) -> Line<'static> {
    if width < PERF_BAR_MIN_WIDTH {
        return perf_text_row(
            label,
            vec![Span::styled(trailing, theme::fg(theme::FG))],
            width,
        );
    }
    let fraction = if fraction.is_finite() {
        fraction.clamp(0.0, 1.0)
    } else {
        0.0
    };
    // A non-zero value always fills one cell: an empty bar reads as idle.
    let filled = if fraction > 0.0 {
        ((fraction * PERF_BAR_W as f64).round() as usize).clamp(1, PERF_BAR_W)
    } else {
        0
    };
    Line::from(fit_spans(
        vec![
            Span::styled(fit(label, PERF_LABEL_W - 1) + " ", theme::dim()),
            Span::styled("█".repeat(filled), theme::fg(perf_load_color(fraction))),
            Span::styled("░".repeat(PERF_BAR_W - filled), theme::fg(theme::BORDER)),
            Span::styled(format!("  {trailing}"), theme::fg(theme::FG)),
        ],
        width,
        Style::new(),
    ))
}

fn perf_text_row(label: &str, mut value: Vec<Span<'static>>, width: usize) -> Line<'static> {
    let label_width = PERF_LABEL_W.min(width / 3);
    let mut spans = vec![Span::styled(
        fit(label, label_width.saturating_sub(1)) + " ",
        theme::dim(),
    )];
    spans.append(&mut value);
    Line::from(fit_spans(spans, width, Style::new()))
}

fn perf_note(text: &str, width: usize) -> Vec<Line<'static>> {
    wrap(text, width)
        .into_iter()
        .map(|line| Line::styled(line, theme::dim()))
        .collect()
}

/// One row per process, `cpu mem [session] command`. Near-idle rows fold
/// into a count: this is the heaviest list, and 0% wrappers are noise.
fn perf_processes(
    processes: &[crate::PerfProcessView],
    ceiling: f64,
    width: usize,
) -> Vec<Line<'static>> {
    if processes.is_empty() {
        return vec![Line::styled("none", theme::dim())];
    }
    let busy = processes
        .iter()
        .filter(|process| process.cpu >= 0.5 || process.rss_kb >= 100 * 1024)
        .collect::<Vec<_>>();
    let shown = if busy.len() >= 3 {
        busy
    } else {
        processes.iter().take(3).collect()
    };
    let session_width = shown
        .iter()
        .filter_map(|process| process.session.as_deref())
        .map(UnicodeWidthStr::width)
        .max()
        .unwrap_or(0)
        .min(16)
        .min(width.saturating_sub(27));
    let mut lines = shown
        .iter()
        .map(|process| {
            let mut spans = vec![
                Span::styled(
                    format!("{:>5}", perf_percent(process.cpu)),
                    theme::fg(perf_load_color(process.cpu / ceiling)),
                ),
                Span::styled(
                    format!("{:>6}  ", perf_memory(process.rss_kb)),
                    theme::dim(),
                ),
            ];
            if session_width > 0 {
                spans.push(Span::styled(
                    fit(process.session.as_deref().unwrap_or(""), session_width) + "  ",
                    theme::fg(theme::ACCENT_ALT),
                ));
            }
            spans.push(Span::styled(process.command.clone(), theme::fg(theme::FG)));
            Line::from(fit_spans(spans, width, Style::new()))
        })
        .collect::<Vec<_>>();
    let hidden = processes.len() - shown.len();
    if hidden > 0 {
        lines.push(Line::styled(
            truncate_end(
                &format!("      + {hidden} more near idle (<0.5% cpu, <100M)"),
                width,
            ),
            theme::dim(),
        ));
    }
    lines
}

/// Share of capacity above which a bar reads as pressure, not use.
fn perf_load_color(fraction: f64) -> Color {
    if fraction >= 0.9 {
        theme::ERR
    } else if fraction >= 0.6 {
        theme::WARN
    } else {
        theme::OK
    }
}

/// A CPU meter's fill. A share that its label rounds to `0%` draws empty,
/// so the bar never claims load the number denies.
fn perf_cpu_fraction(cpu: f64, ceiling: f64) -> f64 {
    if perf_percent(cpu) == "0%" {
        0.0
    } else {
        cpu / ceiling
    }
}

fn perf_percent(value: f64) -> String {
    format!("{value:.0}%")
}

/// `48M` under a gigabyte, `2.3G` above, so small numbers never read `0.0G`.
fn perf_memory(kb: u64) -> String {
    let mib = kb as f64 / 1024.0;
    if mib >= 1000.0 {
        format!("{:.1}G", mib / 1024.0)
    } else {
        format!("{mib:.0}M")
    }
}

fn perf_count(count: usize, noun: &str) -> String {
    let suffix = match (count, noun.ends_with('s')) {
        (1, _) => "",
        (_, true) => "es",
        _ => "s",
    };
    format!("{count} {noun}{suffix}")
}

/// Plain report lines (remote hosts, or a failure before the first sample):
/// headings get the section bar and a busy process warms toward error.
fn perf_line(line: &str, width: usize) -> Line<'static> {
    let indented = line.starts_with(' ');
    if !indented && line.ends_with(':') {
        return section_bar(line.trim_end_matches(':'), width);
    }
    let style = if line.contains("failed") || line.starts_with("LEAKED") {
        theme::fg(theme::ERR)
    } else if line.starts_with("Host: ") {
        theme::bold(theme::ACCENT)
    } else if line.contains("unavailable") || line.starts_with("Note:") {
        theme::dim()
    } else if indented {
        match perf_leading_percent(line) {
            Some(cpu) if cpu >= 90.0 => theme::fg(theme::ERR),
            Some(cpu) if cpu >= 50.0 => theme::fg(theme::WARN),
            _ => theme::fg(theme::FG_MID),
        }
    } else {
        theme::fg(theme::FG_BRIGHT)
    };
    Line::styled(truncate_end(line, width), style)
}

/// The `12%` that opens an indented report process row.
fn perf_leading_percent(line: &str) -> Option<f64> {
    line.trim_start().split_once('%')?.0.parse().ok()
}

/// A full-width filled bar so a section title reads as a block.
fn section_bar(title: &str, width: usize) -> Line<'static> {
    let style = Style::new()
        .bg(theme::SELECTED_BG)
        .fg(theme::FG_BRIGHT)
        .add_modifier(Modifier::BOLD);
    Line::styled(fit(&format!(" {title}"), width), style)
}

// ── Help ────────────────────────────────────────────────────────────────

enum HelpItem {
    Key {
        key: String,
        label: String,
        /// Search words the entry does not draw.
        also: String,
        /// What Enter types on the board, one sequence per key of the key
        /// column; empty for an entry that cannot run.
        runs: Vec<Vec<KeyEvent>>,
    },
    Glyph {
        glyph: String,
        color: Color,
        label: &'static str,
        search: &'static str,
    },
    Note(String),
}

struct HelpBlock {
    title: String,
    /// Short single-line items laid out in two columns on wide frames.
    grid: bool,
    items: Vec<HelpItem>,
}

/// Split the shared keymap text into blocks. A key row separates its key
/// from its meaning with a run of two or more spaces; a bare line followed
/// by key rows is a block heading; any other bare line is a note.
fn keymap_blocks() -> Vec<HelpBlock> {
    let lines = crate::help::LINES;
    let runs = crate::model::line_commands();
    let split = |line: &str| {
        line.trim()
            .split_once("  ")
            .map(|(key, label)| (key.trim().to_owned(), label.trim().to_owned()))
            .filter(|(key, label)| !key.is_empty() && !label.is_empty())
    };
    let mut blocks: Vec<HelpBlock> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let (line, also) = crate::help::split_aliases(line);
        if line.trim().is_empty() {
            continue;
        }
        if let Some((key, label)) = split(line) {
            if blocks.is_empty() {
                blocks.push(HelpBlock {
                    title: "keys".into(),
                    grid: false,
                    items: Vec::new(),
                });
            }
            if let Some(block) = blocks.last_mut() {
                block.items.push(HelpItem::Key {
                    key,
                    label,
                    also: also.to_owned(),
                    runs: runs[index]
                        .iter()
                        .map(|command| command.keys.clone())
                        .collect(),
                });
            }
            continue;
        }
        let heading = lines
            .get(index + 1)
            .is_some_and(|next| split(next).is_some());
        if heading || blocks.is_empty() {
            blocks.push(HelpBlock {
                title: help_heading(line.trim()),
                grid: false,
                items: Vec::new(),
            });
            if !heading && let Some(block) = blocks.last_mut() {
                block.title = "notes".into();
                block.items.push(HelpItem::Note(line.trim().to_owned()));
            }
        } else if let Some(block) = blocks.last_mut() {
            block.items.push(HelpItem::Note(line.trim().to_owned()));
        }
    }
    blocks
}

fn glyph_item(badge: badges::Badge, label: &'static str, search: &'static str) -> HelpItem {
    HelpItem::Glyph {
        glyph: badge.glyph.to_owned(),
        color: badge.color,
        label,
        search,
    }
}

/// The visual reference. Every glyph and color comes from `badges` (fed
/// synthetic rows where a helper needs one), so a recolor or a new state
/// cannot drift from what the list draws; only the prose is written here.
fn legend_blocks(policy: &DisplayPolicy, primary: &str) -> Vec<HelpBlock> {
    use badges::Badge;
    let work = |state: WorkState, label, search| {
        glyph_item(
            Badge {
                glyph: badges::work_state_glyph(state),
                color: badges::work_state_color(state),
            },
            label,
            search,
        )
    };
    let presented = |presentation: WorkPresentation| {
        badges::work_status_badge(Some(&WorkPresentation {
            effective_state: Some(WorkState::Ready),
            ..presentation
        }))
    };
    let mut work_items = vec![
        work(WorkState::NeedsHuman, "needs-human · blocked on you", ""),
        work(
            WorkState::NeedsTesting,
            "needs-testing · verification pending",
            "",
        ),
        work(WorkState::Ready, "ready · tested, merge it", ""),
        work(WorkState::Review, "review · findings being addressed", ""),
        work(WorkState::Working, "working · implementation in flight", ""),
        work(
            WorkState::Todo,
            "todo · queued, not started (or no status)",
            "",
        ),
        work(
            WorkState::Verified,
            "verified · merged and confirmed where it deployed",
            "",
        ),
        work(WorkState::Dropped, "dropped · will never land", ""),
    ];
    work_items.push(glyph_item(
        presented(WorkPresentation {
            stale: Some(true),
            ..Default::default()
        }),
        "hollow in a state color · stale, commits landed after the assertion",
        "stale",
    ));
    work_items.push(glyph_item(
        presented(WorkPresentation {
            blocked: true,
            ..Default::default()
        }),
        "ready but gated on an external prerequisite",
        "blocked gate",
    ));
    // A landed row's colour says what it still needs; its shape is the
    // merge or production glyph below.
    for (need, label) in [
        (
            badges::LandedNeed::Human,
            "landed · asks for you (a session waits, or needs-human)",
        ),
        (
            badges::LandedNeed::Overdue,
            "landed · a check it owes is overdue",
        ),
        (
            badges::LandedNeed::Due,
            "landed · something it owes is due (wt owed, wt done)",
        ),
        (
            badges::LandedNeed::Waiting,
            "landed · what it owes is not due yet",
        ),
    ] {
        work_items.push(glyph_item(need.merged(), label, "owed owes verify landed"));
    }

    let row = |edit: &dyn Fn(&mut BoardRow)| {
        let mut row = BoardRow {
            git: GitPresentation {
                tracked_changes: Some(0),
                untracked_files: Some(0),
                ..Default::default()
            },
            ..Default::default()
        };
        edit(&mut row);
        row
    };
    let busy = |op: &str| {
        let op = op.to_owned();
        row(&move |row| {
            row.busy = Some(BusyView {
                op: op.clone(),
                ..Default::default()
            })
        })
    };
    let loud = |row: BoardRow| {
        badges::loud_status_badge(&row).unwrap_or(Badge {
            glyph: " ",
            color: theme::FG_DIM,
        })
    };
    let mut status_items = vec![
        glyph_item(
            loud(row(&|row| row.installing = true)),
            "initializing · creating the checkout or installing dependencies",
            "hourglass create install not ready",
        ),
        glyph_item(
            loud(busy("init")),
            "busy · another operation holds the worktree",
            "rocket",
        ),
        glyph_item(loud(busy("remove")), "busy · removing", "trash"),
        glyph_item(loud(busy("restack")), "busy · restacking", "rebase"),
        glyph_item(
            loud(row(&|row| row.path_missing = true)),
            "missing · the worktree path vanished",
            "",
        ),
        glyph_item(
            loud(row(&|row| row.branch_gone = true)),
            "gone · branch deleted upstream",
            "",
        ),
        glyph_item(
            loud(row(&|row| row.git.landed_on = Some(LandingKind::Base))),
            "merged into the base branch · owes nothing",
            "landed",
        ),
    ];
    if policy.production {
        status_items.push(glyph_item(
            Badge {
                glyph: glyphs::PRODUCTION,
                color: theme::FG_DIM,
            },
            "in production (colored as a landed row, or by work status)",
            "landed release",
        ));
    }
    status_items.push(glyph_item(
        Badge {
            glyph: glyphs::BABY,
            ..badges::marker(&row(&|_| {}), policy)
        },
        "its agent holds the merge (wt babysit) · in the status colour",
        "babysit babysat carriage",
    ));
    let (dirty, _) = badges::status_verb(&row(&|row| row.git.tracked_changes = Some(1)));
    status_items.push(glyph_item(dirty, "uncommitted changes", "dirty pencil"));

    let pr = |state: &str, draft: bool| {
        badges::pr_state_badge(&PrPresentation {
            state: Some(state.into()),
            draft,
            ..Default::default()
        })
    };
    let mut pr_items = vec![
        glyph_item(pr("OPEN", false), "PR open", ""),
        glyph_item(pr("OPEN", true), "PR draft", ""),
        glyph_item(pr("MERGED", false), "PR merged", ""),
        glyph_item(pr("CLOSED", false), "PR closed", ""),
        glyph_item(
            badges::pr_slot_badge(&PrPresentation {
                state: Some("OPEN".into()),
                auto_merge_armed: true,
                ..Default::default()
            }),
            "merge when ready armed, not queued yet",
            "auto-merge",
        ),
    ];
    for (state, label) in [
        ("MERGEABLE", "merge queue position N · mergeable"),
        ("QUEUED", "merge queue position N · waiting"),
        ("UNMERGEABLE", "merge queue position N · blocked"),
    ] {
        pr_items.push(HelpItem::Glyph {
            glyph: format!("{} N", glyphs::MERGE_QUEUE),
            color: badges::merge_queue_state(state).1,
            label,
            search: "merge queue",
        });
    }
    for (checks, label) in [
        (CheckState::Pass, "checks passing"),
        (CheckState::Fail, "checks failing"),
        (CheckState::Pending, "checks pending"),
    ] {
        if let Some(badge) = badges::check_badge(checks) {
            pr_items.push(glyph_item(badge, label, "ci"));
        }
    }
    if policy.reviewers {
        for (review, label) in [
            (ReviewState::Approved, "review approved"),
            (ReviewState::ChangesRequested, "changes requested"),
            (ReviewState::Pending, "review requested, waiting"),
            (ReviewState::Unrequested, "no reviewer requested"),
        ] {
            if let Some(badge) = badges::review_badge(review, policy) {
                pr_items.push(glyph_item(badge, label, "human review"));
            }
        }
    }
    for (state, stale, label) in [
        ("unresolved", false, "review bot · unresolved findings"),
        ("pending", false, "review bot · reviewing"),
        ("clean", false, "review bot · clean"),
        ("clean", true, "review bot · clean, but an older head"),
    ] {
        let pr = PrPresentation {
            state: Some("OPEN".into()),
            review_bot: Some(ReviewBotView {
                state: state.into(),
                stale,
                ..Default::default()
            }),
            ..Default::default()
        };
        if let Some(badge) = badges::review_bot_badge(&pr, policy) {
            pr_items.push(glyph_item(badge, label, "coderabbit"));
        }
    }

    let restack_running = badges::rebase_badge(&busy("restack"), None);
    let resolving = badges::rebase_badge(&row(&|row| row.git.rebasing = true), None);
    let conflict = badges::rebase_badge(
        &row(&|row| row.git.base_conflicts = Some(vec!["file".into()])),
        None,
    );
    let pair_conflict = badges::pair_conflict_badge(&row(&|row| {
        row.pair_conflicts = vec![crate::PairConflictView::default()];
    }));
    let mut row_items = Vec::new();
    for (badge, label, search) in [
        (restack_running, "restack running (whole chain)", "rebase"),
        (resolving, "mid-rebase or conflict being resolved", "rebase"),
        (
            conflict,
            "will not rebase cleanly onto its base",
            "conflict",
        ),
        (
            pair_conflict,
            "will conflict with another worktree once either merges",
            "conflict merge order",
        ),
    ] {
        if let Some(badge) = badge {
            row_items.push(glyph_item(badge, label, search));
        }
    }
    row_items.extend([
        glyph_item(
            Badge {
                glyph: "B4",
                color: theme::FG_DIM,
            },
            "its ID, beside its glyph: wt takes it wherever a slug goes",
            "id number",
        ),
        glyph_item(
            Badge {
                glyph: glyphs::BOLT,
                color: theme::WARN,
            },
            "dev server running",
            "environment",
        ),
        glyph_item(
            Badge {
                glyph: glyphs::COMMENT,
                color: theme::OK,
            },
            "action running",
            "palette",
        ),
        glyph_item(badges::REMOTE_HOST, "in another repository", "remote"),
    ]);
    let owing = |due: bool, overdue: bool, unreadable: bool| {
        let mut item = crate::OwedView::new(
            wt_core::OwedKind::Step,
            if due {
                wt_core::OwedState::Due
            } else {
                wt_core::OwedState::Waiting
            },
            "",
        );
        item.overdue = overdue;
        if unreadable {
            item.conditions = vec![crate::WatchConditionView {
                state: crate::WatchTruth::Unknown,
                ..Default::default()
            }];
        }
        badges::owes_badge(&[item]).map(|(badge, _)| badge)
    };
    for (badge, label) in [
        (
            owing(true, false, false),
            "owes something that is due; a count when several are (wt owed, wt done)",
        ),
        (owing(true, true, false), "an owed check is overdue"),
        (
            owing(false, false, false),
            "owes something that is not due yet: a check, a wake, a gate that clears itself",
        ),
        (
            owing(false, false, true),
            "owes something that waits on what wt cannot read right now",
        ),
    ] {
        if let Some(badge) = badge {
            row_items.push(glyph_item(badge, label, "owed owes watch wake verify"));
        }
    }
    // Facts only the history timeline draws; the rest of its glyphs are the
    // board's own, listed above.
    let history_items = [
        (
            wt_core::WorktreeEventKind::Created { base: None },
            "worktree created",
        ),
        (
            wt_core::WorktreeEventKind::Automation {
                rule: String::new(),
                outcome: wt_core::AutomationOutcomeKind::Delivered,
                reason: None,
            },
            "automation fired (green delivered, yellow unconfirmed, red failed, dim skipped)",
        ),
        (
            wt_core::WorktreeEventKind::Message {
                from: None,
                text: String::new(),
                delivered: Some(true),
            },
            "message to the agent (yellow unconfirmed, red not delivered)",
        ),
        (
            wt_core::WorktreeEventKind::Skill {
                name: String::new(),
                args: None,
                by: None,
            },
            "skill or slash command used in the session",
        ),
        (
            wt_core::WorktreeEventKind::Mark {
                text: String::new(),
                by: None,
            },
            "note added with wt mark",
        ),
    ]
    .into_iter()
    .filter_map(|(event, label)| {
        Some(glyph_item(
            badges::event_badge(&event, policy)?,
            label,
            "history timeline",
        ))
    })
    .collect();
    for (harness, label) in [
        ("claude", "Claude session live"),
        ("opencode", "OpenCode session live"),
    ] {
        row_items.push(glyph_item(
            Badge {
                glyph: badges::harness_glyph(harness),
                color: badges::harness_color(harness),
            },
            label,
            "harness ai",
        ));
    }

    // What the list draws: the harness glyph, in the state's colour.
    let session_items = crate::session_state::legend()
        .into_iter()
        .map(|(state, label)| HelpItem::Glyph {
            glyph: badges::harness_glyph(primary).to_owned(),
            color: badges::session_color(primary, &state),
            label,
            search: "ai session state colour",
        })
        .chain(
            [
                (
                    glyphs::ASK_QUESTION,
                    "waiting on you: a question (1-9 answers it)",
                ),
                (
                    glyphs::ASK_APPROVAL,
                    "waiting on you: a permission or a plan (1-9 answers it)",
                ),
            ]
            .map(|(glyph, label)| HelpItem::Glyph {
                glyph: glyph.to_owned(),
                color: theme::SESSION_NEEDS,
                label,
                search: "prompt approval question permission plan",
            }),
        )
        .collect();

    vec![
        HelpBlock {
            title: "work status (u, wt status)".into(),
            grid: false,
            items: work_items,
        },
        HelpBlock {
            title: "status glyphs".into(),
            grid: false,
            items: status_items,
        },
        HelpBlock {
            title: "PR and CI badges".into(),
            grid: false,
            items: pr_items,
        },
        HelpBlock {
            title: "row badges".into(),
            grid: false,
            items: row_items,
        },
        HelpBlock {
            title: "history (H)".into(),
            grid: false,
            items: history_items,
        },
        HelpBlock {
            title: "attention".into(),
            grid: false,
            items: crate::feed_lines::legend()
                .into_iter()
                .map(|(badge, label, search)| glyph_item(badge, label, search))
                .collect(),
        },
        HelpBlock {
            title: "AI session states".into(),
            grid: true,
            items: session_items,
        },
    ]
}

fn item_text(item: &HelpItem) -> String {
    match item {
        HelpItem::Key {
            key, label, also, ..
        } => format!("{key} {label} {also}"),
        HelpItem::Glyph { label, search, .. } => format!("{label} {search}"),
        HelpItem::Note(note) => note.clone(),
    }
    .to_lowercase()
}

/// A block whose title matches keeps every row; otherwise only matching
/// rows survive, and a block with none is dropped.
fn filter_blocks(blocks: Vec<HelpBlock>, query: &str) -> Vec<HelpBlock> {
    if query.is_empty() {
        return blocks;
    }
    blocks
        .into_iter()
        .filter_map(|mut block| {
            if !block.title.to_lowercase().contains(query) {
                block.items.retain(|item| item_text(item).contains(query));
            }
            (!block.items.is_empty()).then_some(block)
        })
        .collect()
}

/// Spans for `text` with every case-insensitive match of `query` marked.
fn highlighted(text: &str, query: &str, style: Style) -> Vec<Span<'static>> {
    // Match offsets index `text`, so every character must lowercase to the
    // same byte length (`İ` grows and `K` shrinks; equal totals can hide
    // both and slice inside a character).
    let same_offsets = text
        .chars()
        .all(|ch| ch.to_lowercase().map(char::len_utf8).sum::<usize>() == ch.len_utf8());
    if query.is_empty() || !same_offsets {
        return vec![Span::styled(text.to_owned(), style)];
    }
    let lower = text.to_lowercase();
    let mark = style
        .fg(theme::WARN)
        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    let mut spans = Vec::new();
    let mut start = 0;
    while let Some(found) = lower[start..].find(query) {
        let at = start + found;
        if at > start {
            spans.push(Span::styled(text[start..at].to_owned(), style));
        }
        let end = at + query.len();
        spans.push(Span::styled(text[at..end].to_owned(), mark));
        start = end;
    }
    if start < text.len() {
        spans.push(Span::styled(text[start..].to_owned(), style));
    }
    spans
}

/// The key column of an entry. On the cursor, an entry that runs each of
/// its keys separately marks the one Enter types.
fn help_key_spans(
    key: &str,
    query: &str,
    style: Style,
    alternative: Option<usize>,
) -> Vec<Span<'static>> {
    let Some(chosen) = alternative else {
        return highlighted(key, query, style);
    };
    let mut spans = Vec::new();
    for (at, piece) in key.split(" / ").enumerate() {
        if at > 0 {
            spans.push(Span::styled(" / ", theme::dim()));
        }
        let style = if at == chosen {
            style.add_modifier(Modifier::UNDERLINED)
        } else {
            theme::dim()
        };
        spans.extend(highlighted(piece, query, style));
    }
    spans
}

/// An entry's lines. `cursor` is `Some` when the cursor is on it, with
/// the key it rests on for an entry that runs several.
fn help_item_lines(
    item: &HelpItem,
    width: usize,
    key_width: usize,
    query: &str,
    cursor: Option<Option<usize>>,
) -> Vec<Line<'static>> {
    let lines: Vec<Line<'static>> = match item {
        HelpItem::Key {
            key, label, runs, ..
        } => {
            let key_width = key_width.min((width * 2 / 5).max(1));
            // An entry Enter cannot run keeps its key column quieter.
            let key_style = if runs.is_empty() {
                theme::fg(theme::FG_MID)
            } else {
                theme::bold(theme::ACCENT)
            };
            let wrapped = wrap(label, width.saturating_sub(key_width).max(1));
            wrapped
                .into_iter()
                .enumerate()
                .map(|(row, text)| {
                    let mut spans = if row == 0 {
                        let key = truncate_end(key, key_width.saturating_sub(1));
                        let pad = key_width.saturating_sub(key.width());
                        let mut spans = help_key_spans(&key, query, key_style, cursor.flatten());
                        spans.push(Span::raw(" ".repeat(pad)));
                        spans
                    } else {
                        vec![Span::raw(" ".repeat(key_width))]
                    };
                    spans.extend(highlighted(&text, query, label_style(cursor.is_some())));
                    Line::from(spans)
                })
                .collect()
        }
        HelpItem::Glyph {
            glyph,
            color,
            label,
            ..
        } => {
            // Five cells: a glyph slot (two) plus room, or `` N`` notation.
            let glyph_width = 5;
            wrap(label, width.saturating_sub(glyph_width).max(1))
                .into_iter()
                .enumerate()
                .map(|(row, text)| {
                    let mut spans = vec![if row == 0 {
                        Span::styled(fit(glyph, glyph_width), theme::fg(*color))
                    } else {
                        Span::raw(" ".repeat(glyph_width))
                    }];
                    spans.extend(highlighted(&text, query, label_style(cursor.is_some())));
                    Line::from(spans)
                })
                .collect()
        }
        HelpItem::Note(note) => wrap(note, width.max(1))
            .into_iter()
            .map(|text| Line::from(highlighted(&text, query, theme::dim())))
            .collect(),
    };
    if cursor.is_none() {
        return lines;
    }
    lines
        .into_iter()
        .map(|line| {
            let mut spans = fit_spans(line.spans, width, Style::new());
            for span in &mut spans {
                span.style = span.style.bg(theme::SELECTED_BG);
            }
            Line::from(spans)
        })
        .collect()
}

/// One key column for the whole keymap, sized to its widest key, so every
/// block's meanings start at the same column whatever the filter keeps.
fn key_column(blocks: &[HelpBlock]) -> usize {
    blocks
        .iter()
        .flat_map(|block| &block.items)
        .filter_map(|item| match item {
            HelpItem::Key { key, .. } => Some(key.width() + 2),
            _ => None,
        })
        .max()
        .unwrap_or(0)
        .min(HELP_KEY_MAX)
}

/// The drawn lines, and the lines each entry takes, in entry order.
fn help_lines(
    blocks: &[HelpBlock],
    width: usize,
    key_width: usize,
    query: &str,
    cursor: Option<&HelpStop>,
) -> (Vec<Line<'static>>, Vec<std::ops::Range<usize>>) {
    let mut lines = Vec::new();
    let mut spans_of = Vec::new();
    let mut first = 0;
    let on = |item: usize| {
        cursor
            .filter(|stop| stop.item == item)
            .map(|stop| stop.alternative)
    };
    for (index, block) in blocks.iter().enumerate() {
        if index > 0 {
            lines.push(Line::default());
        }
        lines.push(section_bar(&block.title, width));
        if block.grid && width >= 60 {
            let column = (width - 3) / 2;
            let per = block.items.len().div_ceil(2);
            let mut ranges = vec![0..0; block.items.len()];
            for row in 0..per {
                let start = lines.len();
                let cells = [row, row + per].map(|at| {
                    block
                        .items
                        .get(at)
                        .map(|item| help_item_lines(item, column, key_width, query, on(first + at)))
                        .unwrap_or_default()
                });
                for continuation in 0..cells.iter().map(Vec::len).max().unwrap_or(0) {
                    let mut spans = Vec::new();
                    for (side, cell) in cells.iter().enumerate() {
                        if side == 1 {
                            spans.push(Span::raw("   "));
                        }
                        let cell = cell.get(continuation).cloned().unwrap_or_default();
                        spans.extend(fit_spans(cell.spans, column, Style::new()));
                    }
                    lines.push(Line::from(spans));
                }
                for at in [row, row + per] {
                    if let Some(range) = ranges.get_mut(at) {
                        *range = start..lines.len();
                    }
                }
            }
            spans_of.extend(ranges);
        } else {
            for (at, item) in block.items.iter().enumerate() {
                let start = lines.len();
                lines.extend(help_item_lines(
                    item,
                    width,
                    key_width,
                    query,
                    on(first + at),
                ));
                spans_of.push(start..lines.len());
            }
        }
        first += block.items.len();
    }
    (lines, spans_of)
}

/// One place the help cursor rests: an entry, or one key of an entry whose
/// key column lists keys that run separately (`i / I`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HelpStop {
    /// The entry, counted over the blocks the query keeps.
    pub(crate) item: usize,
    /// Which of the entry's keys, when it runs more than one.
    pub(crate) alternative: Option<usize>,
    /// What Enter types on the board; `None` for an entry that cannot run.
    pub(crate) keys: Option<Vec<KeyEvent>>,
}

fn stops(blocks: &[HelpBlock]) -> Vec<HelpStop> {
    let mut stops = Vec::new();
    for (item, entry) in blocks.iter().flat_map(|block| &block.items).enumerate() {
        match entry {
            HelpItem::Key { runs, .. } if !runs.is_empty() => {
                stops.extend(runs.iter().enumerate().map(|(at, keys)| HelpStop {
                    item,
                    alternative: (runs.len() > 1).then_some(at),
                    keys: Some(keys.clone()),
                }));
            }
            _ => stops.push(HelpStop {
                item,
                alternative: None,
                keys: None,
            }),
        }
    }
    stops
}

/// The blocks help shows for its query, and the key column sized over all
/// of them.
fn help_blocks(model: &Model) -> (Vec<HelpBlock>, usize) {
    let mut blocks = keymap_blocks();
    blocks.extend(legend_blocks(&model.board.display, model.primary_harness()));
    let key_width = key_column(&blocks);
    (
        filter_blocks(blocks, &model.help_search.needle()),
        key_width,
    )
}

/// Where the help cursor can rest, in drawing order. Keys and the draw read
/// the same list, so Enter runs the entry the cursor is drawn on.
pub(crate) fn help_stops(model: &Model) -> Vec<HelpStop> {
    stops(&help_blocks(model).0)
}

fn help(frame: &mut Frame<'_>, model: &mut Model, area: Rect) {
    let query_text = model.help_search.text();
    let query = model.help_search.needle();
    let (blocks, key_width) = help_blocks(model);
    let stops = stops(&blocks);
    model.help_cursor = model.help_cursor.min(stops.len().saturating_sub(1));
    let matches: usize = blocks.iter().map(|block| block.items.len()).sum();
    let empty = !query.is_empty() && matches == 0;
    let runnable = stops
        .get(model.help_cursor)
        .is_some_and(|stop| stop.keys.is_some());
    let mut hints = Vec::new();
    if !empty {
        hints.push(hint(
            if model.help_search.typing {
                "↑↓"
            } else {
                "j/k"
            },
            "move",
        ));
    }
    if runnable {
        hints.push(hint("enter", "run"));
    }
    if model.help_search.typing {
        hints.push(hint("esc", "cancel"));
    } else if !query_text.is_empty() {
        hints.extend([hint("esc", "clear"), hint("q / ?", "close")]);
    } else {
        hints.push(hint(close_keys(Some('?')), "close"));
    }
    let title = if model.board.versions.is_empty() {
        "Help · keys and glyphs".to_owned()
    } else {
        format!("Help · {}", model.board.versions)
    };
    let modal = Modal::new(title, hints);
    let outer = modal.place(area, MAX_FRAME_WIDTH as usize, 0, true);
    let body = modal.draw(frame, area, outer);
    let width = body.width as usize;
    if body.height == 0 || width == 0 {
        return;
    }
    let count = if empty || query.is_empty() {
        String::new()
    } else {
        format!("  {matches} match{}", if matches == 1 { "" } else { "es" })
    };
    let list = search_bar(
        frame,
        body,
        &model.help_search,
        SEARCH_IDLE,
        SEARCH_TYPING,
        &count,
    );
    if list.height == 0 {
        return;
    }
    let visible = list.height as usize;
    if empty {
        let message = truncate_end(&format!("no matches for \"{}\"", query_text.trim()), width);
        let row = Rect {
            y: list.y + list.height / 2,
            height: 1,
            ..list
        };
        frame.render_widget(
            Paragraph::new(Line::styled(message, theme::dim()))
                .alignment(ratatui::layout::Alignment::Center),
            row,
        );
        model.help_max_scroll = 0;
        model.help_scroll = 0;
        model.help_follow = false;
        return;
    }
    // Leave the scrollbar its column on the border, not over content.
    let cursor = stops.get(model.help_cursor);
    let (lines, entries) = help_lines(&blocks, width, key_width, &query, cursor);
    model.help_max_scroll = lines.len().saturating_sub(visible);
    model.help_scroll = model.help_scroll.min(model.help_max_scroll);
    let on_screen = |range: &std::ops::Range<usize>, scroll: usize| {
        range.start >= scroll && range.end <= scroll + visible
    };
    if let Some(range) = cursor.and_then(|stop| entries.get(stop.item))
        && !on_screen(range, model.help_scroll)
    {
        if model.help_follow {
            model.help_scroll = if range.start < model.help_scroll {
                range.start
            } else {
                range.end.saturating_sub(visible).max(model.help_scroll)
            }
            .min(model.help_max_scroll);
        } else if let Some(at) = stops.iter().position(|stop| {
            entries
                .get(stop.item)
                .is_some_and(|range| on_screen(range, model.help_scroll))
        }) {
            // A scroll hid the cursor: it moves to what is on screen.
            let last = stops.iter().rposition(|stop| {
                entries
                    .get(stop.item)
                    .is_some_and(|range| on_screen(range, model.help_scroll))
            });
            model.help_cursor = if range.start < model.help_scroll {
                at
            } else {
                last.unwrap_or(at)
            };
        }
    }
    model.help_follow = false;
    let total = lines.len();
    let shown = lines
        .into_iter()
        .skip(model.help_scroll)
        .take(visible)
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(shown), list);
    scrollbar(
        frame,
        outer,
        modal.border,
        total,
        model.help_scroll,
        list.height as usize,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PickerOption, RemovalRevision, model::ConfirmPrompt};
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};

    fn draw(model: &mut Model, width: u16, height: u16) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| render(frame, model, frame.area()))
            .unwrap();
        terminal.backend().buffer().clone()
    }

    fn rows(buffer: &Buffer) -> Vec<String> {
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    fn find(buffer: &Buffer, needle: &str) -> Option<(u16, u16)> {
        rows(buffer).iter().enumerate().find_map(|(y, row)| {
            row.find(needle).map(|byte| {
                let x = row[..byte].width() as u16;
                (x, y as u16)
            })
        })
    }

    #[test]
    fn missing_build_dialog_shows_dismiss_and_copy_details() {
        let mut model = Model {
            interaction: Interaction::Confirm(ConfirmPrompt {
                action: ConfirmAction::CopyDetails {
                    details: "GitHub 404".into(),
                },
                title: "Cannot open remote session".into(),
                lines: vec![
                    "Your local wt build is custom. Its matching Linux build is not available."
                        .into(),
                    String::new(),
                    "Install a published wt release or provide a matching remote build.".into(),
                ],
                selected: 0,
                cancel_key: None,
            }),
            ..Default::default()
        };
        let buffer = draw(&mut model, 100, 25);
        for text in [
            "Cannot open remote session",
            "enter / esc dismiss",
            "c copy details",
            "matching Linux build",
        ] {
            assert!(find(&buffer, text).is_some(), "dialog omitted {text}");
        }
    }

    fn remove_confirm() -> ConfirmPrompt {
        ConfirmPrompt {
            action: ConfirmAction::Remove {
                key: "one".into(),
                force: true,
                revision: Some(RemovalRevision {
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
            title: "Force remove worktree?".into(),
            lines: vec![
                "one (feature/one)".into(),
                "Will discard or abandon: uncommitted changes".into(),
            ],
            selected: 0,
            cancel_key: Some('d'),
        }
    }

    #[test]
    fn highlighting_never_slices_inside_a_case_changing_character() {
        // `K` (Kelvin, three bytes) lowercases to one byte and each `İ`
        // grows by one, so the lowercase copy has the original's length
        // but a match at 0 ends inside the Kelvin sign.
        let text = "\u{212A}\u{130}\u{130} key";
        let spans = highlighted(text, "k", Style::new());
        let joined: String = spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(joined, text);
        let marked = highlighted("Open PR", "pr", Style::new());
        assert_eq!(marked.len(), 2);
        assert_eq!(marked[1].content, "PR");
    }

    #[test]
    fn wrapped_entries_never_scroll_past_a_fitting_tail() {
        let rows = vec![
            vec![Line::raw("a")],
            vec![Line::raw("b"), Line::raw("b")],
            vec![Line::raw("c")],
        ];
        assert_eq!(max_entry_offset(&rows, 10), 0);
        assert_eq!(max_entry_offset(&rows, 3), 1);
        assert_eq!(max_entry_offset(&rows, 1), 2);
        assert_eq!(max_entry_offset(&[], 3), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_loading_overlay_shows_its_title_and_how_to_leave() {
        let mut model = Model {
            interaction: Interaction::Loading(crate::model::LoadingPrompt {
                title: "Failed checks: feature/one".into(),
                close_key: Some('f'),
                action: crate::UiAction::GithubFailedChecks { key: "one".into() },
                request: Some(1),
                started: tokio::time::Instant::now(),
            }),
            ..Model::default()
        };
        for (width, height) in [(120, 40), (60, 12)] {
            let buffer = draw(&mut model, width, height);
            let text = rows(&buffer).join("\n");
            assert!(text.contains("Failed checks: feature/one"), "{text}");
            assert!(text.contains("loading…"), "{text}");
            // Its own key closes it too, and the hint says so.
            assert!(text.contains("esc / q / f cancel"), "{text}");
            assert!(!text.contains("loading… 0s"), "{text}");
        }
        // A load that is taking a while says for how long, so a slow host
        // does not look like a hung terminal.
        tokio::time::advance(std::time::Duration::from_secs(7)).await;
        let text = rows(&draw(&mut model, 120, 40)).join("\n");
        assert!(text.contains("loading… 7s"), "{text}");
        // The filled log names the same keys.
        model.log_close_key = Some('f');
        model.interaction = Interaction::Log {
            title: "Failed checks: feature/one #9".into(),
            lines: vec!["a".into()],
            scroll: 0,
        };
        let text = rows(&draw(&mut model, 120, 40)).join("\n");
        assert!(text.contains("esc / q / f close"), "{text}");
    }

    #[test]
    fn a_confirmation_whose_subject_ended_offers_only_to_close() {
        let mut model = Model {
            interaction: Interaction::Confirm(ConfirmPrompt {
                action: ConfirmAction::Finished,
                title: "Lint has finished".into(),
                lines: vec!["Nothing is left to stop.".into()],
                selected: 0,
                cancel_key: Some('a'),
            }),
            ..Model::default()
        };
        let text = rows(&draw(&mut model, 120, 40)).join("\n");
        assert!(text.contains("Lint has finished"), "{text}");
        assert!(text.contains("enter / esc close"), "{text}");
        assert!(!text.contains("kill") && !text.contains("cancel"), "{text}");
    }

    #[test]
    fn confirm_modal_warns_and_colors_hazards() {
        let mut model = Model {
            interaction: Interaction::Confirm(remove_confirm()),
            ..Model::default()
        };
        let buffer = draw(&mut model, 120, 40);
        let text = rows(&buffer).join("\n");
        assert!(text.contains("Force remove worktree?"), "{text}");
        assert!(text.contains("y / enter remove"), "{text}");
        assert!(text.contains("n / d / esc / q cancel"), "{text}");
        let (x, y) = find(&buffer, "╭").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::WARN, "destructive border warns");
        let (x, y) = find(&buffer, "Will discard").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::ERR, "hazard line is loud");
        assert_eq!(buffer[(x, y)].bg, theme::BG_ALT);
        let (x, y) = find(&buffer, "one (feature/one)").unwrap();
        assert_eq!(
            buffer[(x, y)].fg,
            theme::FG_BRIGHT,
            "subject line is bright"
        );
    }

    #[test]
    fn help_grid_wraps_both_columns_without_dropping_continuations() {
        let blocks = vec![HelpBlock {
            title: "Two columns".into(),
            grid: true,
            items: vec![
                HelpItem::Key {
                    key: "l".into(),
                    label: "left description continues onto another line".into(),
                    also: String::new(),
                    runs: Vec::new(),
                },
                HelpItem::Key {
                    key: "r".into(),
                    label: "right description continues onto another line".into(),
                    also: String::new(),
                    runs: Vec::new(),
                },
            ],
        }];
        let (lines, entries) = help_lines(&blocks, 64, 3, "", None);
        let text: Vec<_> = lines.iter().map(ToString::to_string).collect();
        assert_eq!(text.len(), 3, "{text:?}");
        assert_eq!(
            entries,
            [1..3, 1..3],
            "side by side, both take the pair's lines"
        );
        assert!(text[2].starts_with("   onto another line"), "{text:?}");
        assert!(text[2][36..].starts_with("onto another line"), "{text:?}");
        assert!(lines.iter().all(|line| line.width() <= 64));
    }

    #[test]
    fn sessions_palette_shows_the_highlighted_session_summary() {
        use crate::{SessionMode, SessionSelection, SessionTarget};
        let choice = |mode, id: Option<&str>| SessionSelection {
            key: Some("one".into()),
            target: SessionTarget::Harness,
            harness: wt_core::HarnessId::Claude,
            session_id: id.map(str::to_owned),
            live_slot: None,
            managed_name: None,
            mode,
            live: true,
            seen_live: None,
        };
        let board = crate::Board {
            rows: vec![crate::BoardRow {
                key: "one".into(),
                sessions: vec![crate::SessionView {
                    id: "s1".into(),
                    summary: Some("Finished the review".into()),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let other = choice(SessionMode::Resume, Some("s2"));
        let ops = crate::actions::SessionOps {
            full_permissions: false,
            key: Some("one".into()),
            target: SessionTarget::Harness,
            harness: wt_core::HarnessId::Claude,
            next: None,
            own: Some(choice(SessionMode::Resume, Some("s1"))),
            start: choice(SessionMode::New, None),
            others: vec![other.clone()],
        };
        let values = [
            crate::menus::sessions::OP_ATTACH.to_owned(),
            format!("session:{}", crate::session_value(&other)),
            crate::menus::sessions::OP_FRESH.to_owned(),
        ];
        let mut picker = PickerPrompt {
            action: PickerAction::Actions {
                surface: crate::ActionSurface::Row { key: "one".into() },
                sessions: Some(Box::new(ops)),
            },
            title: "sessions · one".into(),
            options: values
                .iter()
                .map(|value| PickerOption {
                    value: Some(value.clone()),
                    label: value.clone(),
                    chord: None,
                    note: None,
                    verify_after_merge: None,
                    verify_in: None,
                    detail: None,
                    group: None,
                })
                .collect(),
            selected: 0,
            filter: None,
        };
        assert_eq!(
            session_summary(&board, &picker).as_deref(),
            Some("Finished the review")
        );
        picker.selected = 1;
        assert_eq!(session_summary(&board, &picker).as_deref(), Some(""));
        picker.selected = 2;
        assert_eq!(session_summary(&board, &picker), None);
    }

    #[test]
    fn a_picker_numbers_rows_keeps_letters_and_offers_search() {
        let option = |label: &str, chord| PickerOption {
            value: Some(label.into()),
            label: label.into(),
            chord,
            note: None,
            verify_after_merge: None,
            verify_in: None,
            detail: None,
            group: None,
        };
        let mut model = Model {
            interaction: Interaction::Picker(PickerPrompt {
                action: PickerAction::Base {
                    key: "one".into(),
                    seen: None,
                },
                title: "base".into(),
                options: vec![
                    option("main", None),
                    option("release", None),
                    option("none", Some('n')),
                ],
                selected: 0,
                filter: None,
            }),
            ..Model::default()
        };
        let text = rows(&draw(&mut model, 100, 30)).join("\n");
        assert!(text.contains("1 main"), "{text}");
        assert!(text.contains("2 release"), "{text}");
        assert!(text.contains("n none"), "{text}");
        assert!(text.contains("letter / 1-9 quick pick"), "{text}");
        // The search input is there before `/`, so the hints leave it out.
        assert!(text.contains("/ to search"), "{text}");
        assert!(!text.contains("/ search"), "{text}");
        let line_of =
            |text: &str, needle: &str| text.lines().position(|line| line.contains(needle));
        let before = line_of(&text, "release");
        // Starting a search moves nothing below the input.
        if let Interaction::Picker(picker) = &mut model.interaction {
            picker.filter = Some(crate::model::PickerFilter::started());
        }
        let typing = rows(&draw(&mut model, 100, 30)).join("\n");
        assert!(typing.contains("/▌type to filter"), "{typing}");
        assert_eq!(line_of(&typing, "release"), before, "{typing}");
        // Searching: the query line, only the matches, no key column.
        if let Interaction::Picker(picker) = &mut model.interaction {
            let mut filter = crate::model::PickerFilter::started();
            filter.search.editor = crate::LineEditor::new("rel");
            picker.filter = Some(filter);
        }
        let text = rows(&draw(&mut model, 100, 30)).join("\n");
        assert!(text.contains("/rel▌"), "{text}");
        assert!(text.contains("release"), "{text}");
        assert!(!text.contains("main"), "{text}");
        assert!(!text.contains("2 release"), "{text}");
        assert!(text.contains("esc clear"), "{text}");
    }

    #[test]
    fn the_section_picker_shows_search_and_the_new_row_only_while_searching() {
        let option = |label: &str| PickerOption {
            value: Some(label.into()),
            label: label.into(),
            chord: None,
            note: None,
            verify_after_merge: None,
            verify_in: None,
            detail: None,
            group: None,
        };
        let mut model = Model {
            interaction: Interaction::Picker(PickerPrompt {
                action: PickerAction::Section {
                    key: "one".into(),
                    seen: None,
                },
                title: "section".into(),
                options: vec![option("Batch"), option("Release")],
                selected: 0,
                filter: None,
            }),
            ..Model::default()
        };
        let text = rows(&draw(&mut model, 100, 30)).join("\n");
        assert!(
            text.contains("/ to search, or to name a new section"),
            "{text}"
        );
        assert!(text.contains("j/k move"), "{text}");
        assert!(!text.contains("/ search or name"), "{text}");
        if let Interaction::Picker(picker) = &mut model.interaction {
            let mut filter = crate::model::PickerFilter::started();
            filter.search.editor = crate::LineEditor::new("Ship");
            picker.filter = Some(filter);
        }
        let text = rows(&draw(&mut model, 100, 30)).join("\n");
        assert!(text.contains("/Ship▌"), "{text}");
        assert!(text.contains("+ new section \"Ship\""), "{text}");
        assert!(!text.contains("Batch"), "{text}");
        assert!(text.contains("esc clear"), "{text}");
    }

    #[test]
    fn a_log_search_narrows_its_lines_and_counts_them() {
        let mut model = Model {
            interaction: Interaction::Log {
                title: "CI log".into(),
                lines: vec![
                    "compiling one".into(),
                    "error: two".into(),
                    "error: three".into(),
                ],
                scroll: 0,
            },
            log_search: crate::model::ListSearch {
                editor: crate::LineEditor::new("error"),
                typing: false,
            },
            ..Model::default()
        };
        let text = rows(&draw(&mut model, 100, 30)).join("\n");
        assert!(
            text.contains("/error ") && text.contains("2 lines"),
            "{text}"
        );
        assert!(text.contains("error: three"), "{text}");
        assert!(!text.contains("compiling one"), "{text}");
        assert!(text.contains("esc clear"), "{text}");
    }

    /// A short label leaves its room to the detail: the `S` picker's
    /// counts are shown whole.
    #[test]
    fn a_picker_detail_takes_what_a_short_label_leaves() {
        let detail = "12 to restack · 3 skipped · 7 landed";
        let mut model = Model {
            interaction: Interaction::Picker(PickerPrompt {
                action: PickerAction::RestackIdle,
                title: "Restack stacks no agent is working in".into(),
                options: vec![PickerOption {
                    value: Some("board".into()),
                    label: "on the board".into(),
                    chord: Some('a'),
                    note: None,
                    verify_after_merge: None,
                    verify_in: None,
                    detail: Some(detail.into()),
                    group: None,
                }],
                selected: 0,
                filter: None,
            }),
            ..Model::default()
        };
        for (width, height) in [(200, 50), (100, 30)] {
            let text = rows(&draw(&mut model, width, height)).join("\n");
            assert!(text.contains(detail), "{width}x{height}: {text}");
        }
    }

    #[test]
    fn picker_shows_chords_status_glyphs_and_selection() {
        let option = |state: &str, chord| PickerOption {
            value: Some(state.into()),
            label: state.into(),
            chord: Some(chord),
            note: None,
            verify_after_merge: None,
            verify_in: None,
            detail: None,
            group: None,
        };
        let mut model = Model {
            interaction: Interaction::Picker(PickerPrompt {
                action: PickerAction::Status {
                    key: "one".into(),
                    seen: None,
                },
                title: "Work status".into(),
                options: vec![
                    option("todo", 't'),
                    option("ready", 'y'),
                    PickerOption {
                        value: None,
                        label: "Clear status".into(),
                        chord: Some('x'),
                        note: None,
                        verify_after_merge: None,
                        verify_in: None,
                        detail: None,
                        group: None,
                    },
                ],
                selected: 1,
                filter: None,
            }),
            ..Model::default()
        };
        let buffer = draw(&mut model, 100, 30);
        let text = rows(&buffer).join("\n");
        assert!(text.contains("u / enter pick"), "{text}");
        assert!(text.contains("m note"), "{text}");
        assert!(text.contains("letter quick pick"), "{text}");
        let (x, y) = find(&buffer, "› y").unwrap();
        assert_eq!(buffer[(x, y)].bg, theme::SELECTED_BG);
        let dot = find(&buffer, &format!("{}  ready", glyphs::DOT)).unwrap();
        assert_eq!(buffer[dot].fg, theme::OK, "ready dot matches the list");
        assert!(text.contains(&format!("t {}  todo", glyphs::DOT_OUTLINE)));
    }

    #[test]
    fn action_picker_groups_entries_and_dims_unavailable_ones() {
        let option = |label: &str, chord| PickerOption {
            value: Some(label.into()),
            label: label.into(),
            chord,
            note: None,
            verify_after_merge: None,
            verify_in: None,
            detail: None,
            group: None,
        };
        let mut model = Model {
            interaction: Interaction::Picker(PickerPrompt {
                action: PickerAction::Actions {
                    surface: crate::ActionSurface::Row { key: "one".into() },
                    sessions: None,
                },
                title: "one actions".into(),
                options: vec![
                    option("Toggle merge when ready", Some('m')),
                    option("Agent: Update status", Some('u')),
                    option("Agent: Deploy (needs a PR)", Some('d')),
                    option("Custom prompt…", Some('c')),
                ],
                selected: 0,
                filter: None,
            }),
            ..Model::default()
        };
        let buffer = draw(&mut model, 100, 30);
        let text = rows(&buffer).join("\n");
        assert!(text.contains("  agent"), "{text}");
        assert!(text.contains("u Update status"), "{text}");
        let (x, y) = find(&buffer, "Deploy").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::FG_DIM);
        assert!(text.contains("a / enter pick"), "{text}");
    }

    #[test]
    fn help_headings_keep_the_case_of_a_named_key() {
        assert_eq!(help_heading("Performance (P)"), "performance (P)");
        assert_eq!(help_heading("Sync notation"), "sync notation");
    }

    #[test]
    fn help_groups_keys_and_ends_with_a_glyph_legend() {
        let mut model = Model {
            help: true,
            ..Model::default()
        };
        let buffer = draw(&mut model, 200, 50);
        let text = rows(&buffer).join("\n");
        assert!(text.contains("Help · keys and glyphs"));
        let (x, y) = find(&buffer, " navigation").unwrap();
        assert_eq!(buffer[(x + 1, y)].bg, theme::SELECTED_BG, "heading bar");
        assert!(model.help_max_scroll > 0);
        // Scroll to the end: the legend uses the list's own glyphs.
        model.help_scroll = usize::MAX;
        let buffer = draw(&mut model, 200, 60);
        let text = rows(&buffer).join("\n");
        assert!(text.contains("AI session states"), "{text}");
        assert!(text.contains(glyphs::PLUG), "the attention legend: {text}");
        assert!(text.contains(glyphs::PLUG), "{text}");
        let ids = legend_blocks(&DisplayPolicy::default(), "claude")
            .iter()
            .flat_map(|block| &block.items)
            .any(|item| item_text(item).contains("its id, beside its glyph"));
        assert!(ids, "the legend explains the ID column");
        assert_eq!(model.help_scroll, model.help_max_scroll);
    }

    #[test]
    fn the_session_legend_shows_the_harness_glyph_in_each_state_color() {
        let blocks = legend_blocks(&DisplayPolicy::default(), "opencode");
        let block = blocks
            .iter()
            .find(|block| block.title == "AI session states")
            .unwrap();
        let legend = crate::session_state::legend();
        // A session waiting on an answer shows what kind it wants instead.
        let (states, waiting) = block.items.split_at(legend.len());
        let waiting: Vec<_> = waiting
            .iter()
            .map(|item| match item {
                HelpItem::Glyph { glyph, .. } => glyph.as_str(),
                _ => panic!("session legend rows are glyph rows"),
            })
            .collect();
        assert_eq!(waiting, [glyphs::ASK_QUESTION, glyphs::ASK_APPROVAL]);
        let mut colors = Vec::new();
        for (item, (state, meaning)) in states.iter().zip(&legend) {
            let HelpItem::Glyph {
                glyph,
                color,
                label,
                ..
            } = item
            else {
                panic!("session legend rows are glyph rows");
            };
            assert_eq!(glyph, badges::harness_glyph("opencode"));
            assert_eq!(label, meaning);
            assert_eq!(*color, badges::session_color("opencode", state));
            colors.push(*color);
        }
        // One hue per state.
        let mut distinct = colors.clone();
        distinct.sort_by_key(|color| format!("{color:?}"));
        distinct.dedup();
        assert_eq!(distinct.len(), colors.len(), "{colors:?}");
    }

    #[test]
    fn help_search_filters_and_highlights() {
        let mut model = Model {
            help: true,
            help_search: crate::model::ListSearch {
                editor: crate::LineEditor::new("merge"),
                typing: false,
            },
            ..Model::default()
        };
        let buffer = draw(&mut model, 120, 40);
        let text = rows(&buffer).join("\n");
        assert!(text.contains("match"), "{text}");
        assert!(!text.contains("Open editor"), "{text}");
        let (x, y) = find(&buffer, "merge queue position").unwrap();
        assert!(buffer[(x, y)].modifier.contains(Modifier::UNDERLINED));
        model.help_search.editor = crate::LineEditor::new("zzzz-nothing");
        let text = rows(&draw(&mut model, 120, 40)).join("\n");
        assert!(text.contains("no matches for \"zzzz-nothing\""));
    }

    #[test]
    fn help_draws_its_cursor_and_keeps_it_on_screen() {
        use crossterm::event::KeyCode;
        let mut model = Model::default();
        model.input(KeyEvent::from(KeyCode::Char('?')), 30);
        let buffer = draw(&mut model, 120, 30);
        let hints = rows(&buffer).join("\n");
        // The first entry ('j / k, arrows') cannot run, so Enter is not offered.
        assert!(!hints.contains("enter run"), "{hints}");
        let (x, y) = find(&buffer, "Move cursor").unwrap();
        assert_eq!(buffer[(x, y)].bg, theme::SELECTED_BG, "the cursor row");
        // A key Enter cannot run is quieter than one it can.
        let (x, y) = find(&buffer, "j / k, arrows").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::FG_MID);
        let (x, y) = find(&buffer, "Space").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::ACCENT);
        // Down to Space, past two more rows that cannot run.
        for _ in 0..3 {
            model.input(KeyEvent::from(KeyCode::Char('j')), 30);
        }
        let text = rows(&draw(&mut model, 120, 30)).join("\n");
        assert!(text.contains("enter run"), "{text}");
        // G goes to the last entry, at the bottom of the glyph legend.
        model.input(KeyEvent::from(KeyCode::Char('G')), 30);
        draw(&mut model, 120, 30);
        assert_eq!(model.help_cursor, help_stops(&model).len() - 1);
        // The last entry ends the two-column legend's right column, which
        // can stop a row above its left one.
        assert!(model.help_scroll + 1 >= model.help_max_scroll);
        // A scroll that hides the cursor brings it along, to the last
        // entry on screen.
        model.help_scroll = 0;
        let text = rows(&draw(&mut model, 120, 30)).join("\n");
        assert!(
            (10..20).contains(&model.help_cursor),
            "{}",
            model.help_cursor
        );
        assert!(!text.contains("AI session states"), "{text}");
    }

    #[test]
    fn a_row_that_runs_each_of_its_keys_marks_the_one_enter_types() {
        use crossterm::event::KeyCode;
        let mut model = Model::default();
        model.input(KeyEvent::from(KeyCode::Char('?')), 30);
        let at = help_stops(&model)
            .iter()
            .position(|stop| {
                stop.keys.as_deref()
                    == Some(
                        &[KeyEvent::new(
                            KeyCode::Char('r'),
                            crossterm::event::KeyModifiers::CONTROL,
                        )][..],
                    )
            })
            .unwrap();
        model.help_cursor = at;
        model.help_follow = true;
        let buffer = draw(&mut model, 120, 30);
        let (x, y) = find(&buffer, "r / Ctrl+R").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::FG_DIM, "the other key");
        assert!(buffer[(x + 4, y)].modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn help_shows_its_search_input_before_slash() {
        let mut model = Model {
            help: true,
            ..Model::default()
        };
        let text = rows(&draw(&mut model, 120, 40)).join("\n");
        assert!(text.contains("/ to search"), "{text}");
        assert!(!text.contains("/ search"), "{text}");
    }

    #[test]
    fn modals_fit_inside_a_small_terminal() {
        let mut model = Model {
            interaction: Interaction::Confirm(ConfirmPrompt {
                lines: (0..30).map(|n| format!("Remove worktree-{n}")).collect(),
                ..remove_confirm()
            }),
            ..Model::default()
        };
        let buffer = draw(&mut model, 80, 24);
        let text = rows(&buffer);
        assert!(text.iter().any(|row| row.contains("╭")));
        assert!(text.iter().any(|row| row.contains("╰")));
        assert!(text.join("\n").contains("j/k scroll"));
        // Scrolling past the end clamps to the last full page.
        if let Interaction::Confirm(confirm) = &mut model.interaction {
            confirm.selected = 29;
        }
        let text = rows(&draw(&mut model, 80, 24)).join("\n");
        assert!(text.contains("worktree-29"));
        let Interaction::Confirm(confirm) = &model.interaction else {
            unreachable!()
        };
        assert!(confirm.selected < 29);

        model.interaction = Interaction::None;
        model.help = true;
        for (width, height) in [(80, 24), (40, 10), (12, 5)] {
            draw(&mut model, width, height);
        }
    }

    fn action_option(label: &str, chord: Option<char>, detail: Option<&str>) -> PickerOption {
        PickerOption {
            value: Some(label.into()),
            label: label.into(),
            chord,
            note: None,
            verify_after_merge: None,
            verify_in: None,
            detail: detail.map(str::to_owned),
            group: None,
        }
    }

    fn action_model(surface: crate::ActionSurface) -> Model {
        Model {
            interaction: Interaction::Picker(PickerPrompt {
                action: PickerAction::Actions {
                    surface,
                    sessions: None,
                },
                title: "actions".into(),
                options: vec![
                    action_option("Agent: Update status", Some('u'), Some("claude update")),
                    action_option("Agent: Continue", Some('g'), Some("claude continue")),
                    action_option(
                        "Shell: Deploy",
                        Some('d'),
                        Some("$ deploy-to-the-staging-environment-now"),
                    ),
                    action_option("Custom prompt…", Some('c'), Some("freeform")),
                ],
                selected: 0,
                filter: None,
            }),
            ..Model::default()
        }
    }

    #[test]
    fn action_palette_names_its_surface_opener() {
        for (surface, key) in [
            (crate::ActionSurface::Row { key: "one".into() }, "a"),
            (crate::ActionSurface::Manager { key: None }, "M"),
            (
                crate::ActionSurface::Slot {
                    target: crate::SessionTarget::WtSource,
                },
                "<",
            ),
        ] {
            let mut model = action_model(surface);
            let text = rows(&draw(&mut model, 200, 50)).join("\n");
            assert!(
                text.contains(&format!("{key} / enter pick")),
                "{key}: {text}"
            );
        }
    }

    #[test]
    fn action_palette_is_wide_with_one_blank_between_groups() {
        let mut model = action_model(crate::ActionSurface::Row { key: "one".into() });
        let buffer = draw(&mut model, 200, 50);
        let (left, top) = find(&buffer, "╭").unwrap();
        let (right, _) = find(&buffer, "╮").unwrap();
        assert!(right - left + 1 >= 96, "frame {} wide", right - left + 1);
        let text = rows(&buffer);
        assert!(
            text.iter()
                .any(|row| row.contains("deploy-to-the-staging-environment-now"))
        );
        let body = text
            .iter()
            .skip(usize::from(top) + 1)
            .map(|row| {
                row.chars()
                    .skip(usize::from(left) + 1)
                    .take(usize::from(right - left - 1))
                    .collect::<String>()
                    .trim()
                    .to_owned()
            })
            .take_while(|row| !row.contains("pick"))
            .filter(|row| !row.starts_with("/ to search"))
            .collect::<Vec<_>>();
        let first = body.iter().position(|row| !row.is_empty()).unwrap();
        let end = body.iter().rposition(|row| !row.is_empty()).unwrap();
        let body = &body[first..=end];
        assert_eq!(body[0], "agent", "{body:#?}");
        let shell = body.iter().position(|row| row == "shell").unwrap();
        assert!(body[shell - 1].is_empty(), "{body:#?}");
        assert!(!body[shell - 2].is_empty(), "{body:#?}");
        // The ungrouped custom entry follows one blank, and no group has a
        // blank inside it.
        assert!(body[body.len() - 2].is_empty(), "{body:#?}");
        assert_eq!(
            body.iter().filter(|row| row.is_empty()).count(),
            2,
            "{body:#?}"
        );
    }

    #[test]
    fn confirm_body_wraps_clear_of_the_right_border_and_offers_q() {
        let mut model = Model {
            interaction: Interaction::Confirm(ConfirmPrompt {
                lines: vec![
                    "one (feature/one)".into(),
                    // An unbroken run hard-splits at the full wrap width.
                    format!("Will discard or abandon: {}", "x".repeat(200)),
                ],
                ..remove_confirm()
            }),
            ..Model::default()
        };
        let buffer = draw(&mut model, 120, 40);
        let (_, top) = find(&buffer, "╭").unwrap();
        let (right, _) = find(&buffer, "╮").unwrap();
        let text = rows(&buffer).join("\n");
        assert!(text.contains("n / d / esc / q cancel"), "{text}");
        // The hazard glyph paints two cells in a Nerd Font terminal but
        // measures one, so the body keeps a spare cell before the padding.
        for y in top + 1..buffer.area.height {
            if buffer[(right, y)].symbol() == "╯" {
                break;
            }
            for gap in 1..=2 {
                assert_eq!(
                    buffer[(right - gap, y)].symbol(),
                    " ",
                    "row {y} touches the border"
                );
            }
        }
    }

    #[test]
    fn ready_plus_verify_wears_the_warn_glyph() {
        let mut model = Model {
            interaction: Interaction::Picker(PickerPrompt {
                action: PickerAction::Status {
                    key: "one".into(),
                    seen: None,
                },
                title: "Work status".into(),
                options: vec![PickerOption {
                    value: Some("ready".into()),
                    label: "ready + verify after merge".into(),
                    chord: Some('a'),
                    note: None,
                    verify_after_merge: Some("probe".into()),
                    verify_in: None,
                    detail: None,
                    group: None,
                }],
                selected: 0,
                filter: None,
            }),
            ..Model::default()
        };
        let buffer = draw(&mut model, 100, 30);
        let dot = find(&buffer, &format!("{}  ready + verify", glyphs::DOT)).unwrap();
        assert_eq!(buffer[dot].fg, theme::WARN);
    }

    #[test]
    fn yank_paths_keep_their_end_visible() {
        let mut model = Model {
            board: std::sync::Arc::new(crate::Board {
                rows: vec![BoardRow {
                    key: "one".into(),
                    slug: "the-slug-at-the-end".into(),
                    branch: "feature/one".into(),
                    path: format!("/{}/the-slug-at-the-end", "deep/".repeat(40)),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Model::default()
        };
        model.rebuild_items();
        model.selected = Some(0);
        model.yank = Some(0);
        let text = rows(&draw(&mut model, 100, 30)).join("\n");
        let path = text
            .lines()
            .find(|row| row.contains(" path "))
            .unwrap_or_else(|| panic!("{text}"));
        assert!(
            path.contains("…") && path.contains("/the-slug-at-the-end"),
            "{path}"
        );
    }

    #[test]
    fn help_search_finds_what_a_person_types_for_a_task() {
        for (query, found) in [
            ("cleanup", "Clean landed worktrees"),
            ("cleanup", "Remove worktree"),
            ("remove", "Remove worktree"),
            ("delete", "Remove worktree"),
            ("merge", "Toggle merge when ready"),
            ("restack", "Restack (rebase)"),
            ("rename", "Rename the worktree title"),
            ("logs", "Failed check logs"),
            ("undo", "Removed-worktree history"),
            ("slow", "Performance overlay"),
            ("exit", "Quit"),
        ] {
            let mut model = Model {
                help: true,
                help_search: crate::model::ListSearch {
                    editor: crate::LineEditor::new(query),
                    typing: false,
                },
                ..Model::default()
            };
            let text = rows(&draw(&mut model, 160, 50)).join("\n");
            assert!(
                text.contains(found),
                "/{query} should find {found:?}: {text}"
            );
            assert!(
                !text.contains(" // "),
                "search words are never drawn: {text}"
            );
        }
    }

    #[test]
    fn help_search_draws_a_caret_and_finds_rebase_aliases() {
        let mut model = Model {
            help: true,
            help_search: crate::model::ListSearch {
                editor: crate::LineEditor::new("rebase"),
                typing: true,
            },
            ..Model::default()
        };
        let text = rows(&draw(&mut model, 160, 50)).join("\n");
        assert!(text.contains("/rebase▌"), "{text}");
        assert!(text.contains("Restack (rebase)"), "{text}");
        assert!(text.contains("never rebases"), "{text}");

        let mut model = Model {
            help: true,
            help_search: crate::model::ListSearch {
                editor: crate::LineEditor::new("ahead"),
                typing: false,
            },
            ..Model::default()
        };
        let text = rows(&draw(&mut model, 160, 50)).join("\n");
        assert!(text.contains("sync notation"), "{text}");
        assert!(text.contains("[↑N ↓M]"), "{text}");
        for query in ["--base", "mouse drag"] {
            let mut model = Model {
                help: true,
                help_search: crate::model::ListSearch {
                    editor: crate::LineEditor::new(query),
                    typing: false,
                },
                ..Model::default()
            };
            let text = rows(&draw(&mut model, 160, 50)).join("\n");
            assert!(!text.contains("no matches"), "{query}: {text}");
        }
    }

    #[test]
    fn perf_overlay_leads_with_a_verdict_and_meters() {
        let process =
            |pid, cpu, rss_kb, command: &str, session: Option<&str>| crate::PerfProcessView {
                pid,
                cpu,
                rss_kb,
                elapsed: "01:00".into(),
                command: command.into(),
                session: session.map(Into::into),
            };
        let view = crate::PerfView {
            sampled_at: "02:03:22PM".into(),
            verdict: "wt is most of the load: its processes use 600% CPU, 75% of the 800% in use"
                .into(),
            verdict_tone: crate::PerfTone::Ours,
            cores: 8,
            system_cpu: 800.0,
            wt_cpu: 600.0,
            wt_rss_kb: 48 * 1024,
            downstream_count: 3,
            load_average: Some([7.5, 6.0, 4.25]),
            memory_used_bytes: Some(20 << 30),
            memory_total_bytes: Some(32 << 30),
            categories: vec![crate::PerfGroupView {
                label: "agents".into(),
                cpu: 590.0,
                rss_kb: 2_411_725,
                count: 2,
                summary: String::new(),
            }],
            sessions: Vec::new(),
            top_downstream: vec![
                process(11, 590.0, 2_411_725, "claude --resume", Some("feature")),
                process(12, 0.0, 10, "sleep 1", None),
                process(13, 0.0, 10, "sleep 2", None),
                process(14, 0.0, 10, "sleep 3", None),
            ],
            top_other: vec![process(20, 150.0, 1024, "WindowServer", None)],
            orphans: vec![process(40, 1.0, 1024, "wt", None)],
            orphan_probe_available: true,
            tmux_probe_available: true,
            error: None,
        };
        let mut board = crate::Board {
            perf_view: Some(Box::new(view)),
            perf: vec![
                "report".into(),
                "Host: box".into(),
                "Verdict: remote calm".into(),
            ],
            ..Default::default()
        };
        board.name = "repo".into();
        let mut model = Model {
            show_perf: true,
            board: board.into(),
            ..Model::default()
        };
        let buffer = draw(&mut model, 120, 80);
        let text = rows(&buffer).join("\n");
        assert!(
            text.contains("Perf · 3 processes downstream of wt · sampled 02:03:22PM"),
            "{text}"
        );
        let (x, y) = find(&buffer, "wt is most of the load").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::WARN);
        assert!(text.contains("1 headless wt instance leaked"), "{text}");
        assert!(text.contains("cpu (all)"), "{text}");
        assert!(text.contains("800% of 800% · 8 cores"), "{text}");
        assert!(text.contains("600% · 48M rss"), "{text}");
        assert!(text.contains("20.0G of 32.0G"), "{text}");
        assert!(text.contains("7.50   6.00   4.25"), "{text}");
        let (x, y) = find(&buffer, "agents").unwrap();
        assert_eq!(buffer[(x + 16, y)].symbol(), "█");
        assert!(text.contains("2.3G  2 procs"), "{text}");
        assert!(text.contains("feature  claude --resume"), "{text}");
        assert!(text.contains("+ 1 more near idle"), "{text}");
        assert!(text.contains("kill 40"), "{text}");
        assert!(text.contains("WindowServer"), "{text}");
        assert!(
            text.contains("Host: box") && text.contains("remote calm"),
            "{text}"
        );
        assert!(!text.contains('\u{2014}') && !text.contains("UTC"));

        // Narrow frames keep the numbers and drop the bars.
        let text = rows(&draw(&mut model, 50, 80)).join("\n");
        assert!(text.contains("800% of 800%"), "{text}");
        assert!(!text.contains("░"), "{text}");

        // Short frames scroll the body under a fixed verdict.
        let _ = draw(&mut model, 120, 20);
        assert!(model.perf_max_scroll > 0);
        model.perf_scroll = usize::MAX;
        let text = rows(&draw(&mut model, 120, 20)).join("\n");
        assert!(text.contains("wt is most of the load"), "{text}");
        assert!(text.contains("remote calm"), "{text}");
        assert_eq!(model.perf_scroll, model.perf_max_scroll);
    }

    #[test]
    fn perf_overlay_without_a_sample_says_so() {
        let mut model = Model {
            show_perf: true,
            ..Model::default()
        };
        let text = rows(&draw(&mut model, 100, 30)).join("\n");
        assert!(text.contains("sampling…"), "{text}");
        model.board = crate::Board {
            perf: vec!["Performance snapshot failed: ps timed out".into()],
            ..Default::default()
        }
        .into();
        let buffer = draw(&mut model, 100, 30);
        let (x, y) = find(&buffer, "Performance snapshot failed").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::ERR);
    }

    #[test]
    fn automations_overlay_lists_running_queued_and_recent_fires() {
        let now = super::super::text::now_ms() as i64;
        let mut model = Model {
            interaction: Interaction::Automations { scroll: 0 },
            ..Model::default()
        };
        model.board = crate::Board {
            automations_view: crate::AutomationsView {
                enabled: true,
                running: vec![crate::AutomationRunView {
                    rule: "auto-fix-ci".into(),
                    target: "one".into(),
                    detail: "checks failing".into(),
                    since_ms: Some(now - 120_000),
                }],
                queued: vec![crate::AutomationQueueView {
                    rule: "verify-when-due".into(),
                    target: "two".into(),
                    detail: "verify in production: check it".into(),
                    queued_at_ms: now,
                    settle_at_ms: now + 600_000,
                    waiting_for: "its turn in the queue".into(),
                }],
                recent: vec![crate::AutomationRecordView {
                    rule: "ping-ready".into(),
                    target: "three".into(),
                    state: "delivered".into(),
                    at_ms: now - 3_600_000,
                    reason: None,
                }],
                routines: vec![
                    crate::RoutineView {
                        id: "docs".into(),
                        next_ms: Some(now + 7_290_000),
                        last: Some(crate::RoutineLastView {
                            outcome: "merged".into(),
                            failed: false,
                            pr: Some(12),
                            ended_ms: now - 7_200_000,
                        }),
                        ..Default::default()
                    },
                    crate::RoutineView {
                        id: "flaky-tests".into(),
                        state: wt_core::routine::RoutineState::Stopped,
                        detail: "3 failed runs".into(),
                        ..Default::default()
                    },
                    crate::RoutineView {
                        id: "typo".into(),
                        state: wt_core::routine::RoutineState::NotLoaded,
                        detail: "prompt is required".into(),
                        ..Default::default()
                    },
                ],
            },
            ..Default::default()
        }
        .into();
        let buffer = draw(&mut model, 120, 30);
        let text = rows(&buffer).join("\n");
        assert!(
            text.contains("docs         scheduled   next in 2h1m  merged (#12) 2h ago"),
            "{text}"
        );
        assert!(
            text.contains("typo         not loaded  prompt is required"),
            "{text}"
        );
        let (x, y) = find(&buffer, "stopped").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::ERR);
        assert!(text.contains("Running (1)"), "{text}");
        assert!(text.contains("auto-fix-ci → one  2m ago"), "{text}");
        assert!(
            text.contains("verify-when-due → two  runs in 9m")
                || text.contains("verify-when-due → two  runs in 10m"),
            "{text}"
        );
        assert!(
            text.contains("ping-ready → three  delivered  1h ago"),
            "{text}"
        );
        let (x, y) = find(&buffer, "delivered").unwrap();
        assert_eq!(buffer[(x, y)].fg, theme::OK);
    }

    #[test]
    fn automation_entries_align_their_columns_within_a_block() {
        let record = |rule: &str, target: &str, state: &str, reason: Option<&str>| {
            crate::AutomationRecordView {
                rule: rule.into(),
                target: target.into(),
                state: state.into(),
                at_ms: 0,
                reason: reason.map(Into::into),
            }
        };
        let board = crate::Board {
            automations_view: crate::AutomationsView {
                enabled: true,
                recent: vec![
                    record("ping", "one", "delivered", None),
                    record(
                        "a-rule-name-well-past-the-column-cap",
                        "a-long-worktree-slug",
                        "skipped",
                        Some("paused"),
                    ),
                ],
                ..Default::default()
            },
            ..Default::default()
        };
        let lines: Vec<String> = automation_lines(&board, 3_600_000)
            .iter()
            .map(ToString::to_string)
            .collect();
        let short = lines.iter().find(|line| line.contains("ping")).unwrap();
        let long = lines.iter().find(|line| line.contains("skipped")).unwrap();
        let column = |line: &str, needle: &str| line[..line.find(needle).unwrap()].width();
        assert!(long.contains("a-rule-name-well-past-t… → "), "{long}");
        assert_eq!(column(short, "→"), column(long, "→"));
        assert_eq!(column(short, "delivered"), column(long, "skipped"));
        assert_eq!(column(short, "1h ago"), column(long, "1h ago"));
        assert!(short.ends_with("1h ago"), "no padding past the last cell");
        assert!(long.ends_with("1h ago  paused"), "{long}");
        assert_eq!(lines.len(), automation_line_count(&board));
    }

    #[test]
    fn automations_overlay_names_why_the_engine_is_off() {
        let board = crate::Board::default();
        let engine = automation_lines(&board, 0)[0].to_string();
        assert_eq!(engine, "Engine off · started with WT_AUTOMATIONS=off");
    }

    #[test]
    fn perf_units_and_counts_read_naturally() {
        assert_eq!(perf_memory(48 * 1024), "48M");
        assert_eq!(perf_memory(2_411_725), "2.3G");
        assert_eq!(perf_count(1, "process"), "1 process");
        assert_eq!(perf_count(2, "proc"), "2 procs");
        assert_eq!(perf_leading_percent("  12% 48 MiB pid 1"), Some(12.0));
    }
}
