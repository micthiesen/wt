//! Removed-history interaction reads prepared snapshots only.
use crate::{Model, UiAction, model::InputResult};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::{Margin, Rect},
    style::{Color, Modifier},
    text::{Line, Span},
    widgets::{Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState},
};
use std::sync::Arc;
use unicode_width::UnicodeWidthStr;
use wt_core::{OwedKind, WorkState, WorktreeEventKind};

use crate::{
    Board, DisplayPolicy, LandingKind, RemovedHistoryRow,
    badges::{self, Badge},
    glyphs,
    render::{
        details::wrap_spans,
        text::{truncate_end, wrap},
    },
    theme,
};

#[derive(Default)]
pub(crate) struct HistoryView {
    pub active: bool,
    pub selected_key: Option<String>,
    pub selected: usize,
    pub offset: usize,
    pub scroll: u16,
    /// `l`: the list shows only rows with a loose end.
    pub loose_only: bool,
}

/// These operate on the application or an explicit special slot, never on
/// the live row hidden behind the history view.
pub(crate) fn is_global_key(key: KeyEvent) -> bool {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    if control {
        return matches!(key.code, KeyCode::Char('c' | 'r' | 'R'));
    }
    matches!(
        key.code,
        KeyCode::Char(
            '?' | 'P' | 'q' | 'r' | 'n' | 'c' | 'A' | 'm' | 'M' | 'O' | ',' | '.' | '<' | '>'
        ) | KeyCode::BackTab
    ) && !(shift && key.code == KeyCode::Char('n'))
}

impl Model {
    pub(crate) fn reconcile_history(&mut self) {
        let board = Arc::clone(&self.board);
        let rows = shown_rows(&board, self.history.loose_only);
        self.history.selected = self
            .history
            .selected_key
            .as_ref()
            .and_then(|key| rows.iter().position(|(row, _)| &row.key == key))
            .unwrap_or(self.history.selected)
            .min(rows.len().saturating_sub(1));
        self.history.selected_key = rows
            .get(self.history.selected)
            .map(|(row, _)| row.key.clone());
    }

    pub(crate) fn history_input(&mut self, key: KeyEvent, height: usize) -> InputResult {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if matches!(key.code, KeyCode::Esc | KeyCode::Char('T')) {
            self.history.active = false;
            return InputResult::Action(UiAction::SetHistoryActive { active: false });
        }
        if key.code == KeyCode::Char('q') || (control && key.code == KeyCode::Char('c')) {
            return InputResult::Quit;
        }
        if key.code == KeyCode::Char('?') {
            self.help = true;
            return InputResult::Draw;
        }
        if key.code == KeyCode::Char('r') {
            return InputResult::Refresh;
        }
        if let Some(result) = self.feed_input(key) {
            return result;
        }
        if key.code == KeyCode::Char('l') && !control {
            self.history.loose_only = !self.history.loose_only;
            self.history.offset = 0;
            self.history.scroll = 0;
            self.reconcile_history();
            return InputResult::Draw;
        }
        self.reconcile_history();
        let board = Arc::clone(&self.board);
        let rows = shown_rows(&board, self.history.loose_only);
        let count = rows.len();
        let next = match key.code {
            KeyCode::Char('j') if control => {
                self.history.scroll = self.history.scroll.saturating_add(3);
                return InputResult::Draw;
            }
            KeyCode::Char('k') if control => {
                self.history.scroll = self.history.scroll.saturating_sub(3);
                return InputResult::Draw;
            }
            KeyCode::Down | KeyCode::Char('j') => Some(self.history.selected.saturating_add(1)),
            KeyCode::Up | KeyCode::Char('k') => Some(self.history.selected.saturating_sub(1)),
            KeyCode::Home | KeyCode::Char('g') => Some(0),
            KeyCode::End | KeyCode::Char('G') => Some(count.saturating_sub(1)),
            KeyCode::PageDown => Some(self.history.selected.saturating_add(height / 2)),
            KeyCode::PageUp => Some(self.history.selected.saturating_sub(height / 2)),
            _ => None,
        };
        if let Some(next) = next {
            self.history.selected = next.min(count.saturating_sub(1));
            self.history.selected_key = rows
                .get(self.history.selected)
                .map(|(row, _)| row.key.clone());
            self.history.scroll = 0;
            return InputResult::Draw;
        }
        let Some((row, _)) = rows.get(self.history.selected) else {
            return InputResult::Unchanged;
        };
        if key.code == KeyCode::Char('H') {
            self.interaction = crate::model::Interaction::Timeline(crate::model::TimelinePrompt {
                key: row.key.clone(),
                ..Default::default()
            });
            return InputResult::Draw;
        }
        let action = match key.code {
            KeyCode::Enter => UiAction::PrepareRestoreRemoved {
                key: row.key.clone(),
            },
            KeyCode::Char('a' | 'A') if control => UiAction::ToggleRemovedAutomations {
                key: row.key.clone(),
                seen: Some(crate::Seen(row.automations_paused)),
            },
            KeyCode::Char('p') => match &row.pr_url {
                Some(url) => UiAction::OpenLink { url: url.clone() },
                None => return self.notify("no PR recorded"),
            },
            KeyCode::Char('i') => match &row.issue_url {
                Some(url) => UiAction::OpenLink { url: url.clone() },
                None => return self.notify("no issue URL recorded"),
            },
            KeyCode::Char('Z') => match &row.verification_url {
                Some(url) => UiAction::OpenLink { url: url.clone() },
                None => {
                    return self.notify(
                        "no verification page (a merged pull request, and [verification] page_url)",
                    );
                }
            },
            KeyCode::Char('y') => UiAction::Copy {
                value: row.branch.clone(),
                label: "branch".into(),
            },
            _ => return InputResult::Unchanged,
        };
        InputResult::Action(action)
    }
}

pub(crate) fn render(frame: &mut Frame<'_>, model: &mut Model, list: Rect, details: Rect) {
    model.reconcile_history();
    let board = Arc::clone(&model.board);
    let all = shown_rows(&board, false);
    let loose = all
        .iter()
        .filter(|(row, reading)| reading.loose(row))
        .count();
    let rows = if model.history.loose_only {
        all.into_iter()
            .filter(|(row, reading)| reading.loose(row))
            .collect()
    } else {
        all
    };
    let height = list.height.saturating_sub(2) as usize;
    let width = list.width.saturating_sub(2) as usize;
    if model.history.selected < model.history.offset {
        model.history.offset = model.history.selected;
    }
    while model.history.selected >= model.history.offset
        && visible_row_count(&rows, model.history.offset, height, width)
            <= model.history.selected.saturating_sub(model.history.offset)
    {
        model.history.offset = model.history.offset.saturating_add(1);
    }
    // Give back rows hidden above while the selection still fits: a pane
    // that was short for a moment (a resize, a capture attaching) must not
    // keep the list scrolled once it has room again.
    while let Some(earlier) = model.history.offset.checked_sub(1)
        && visible_row_count(&rows, earlier, height, width) > model.history.selected - earlier
    {
        model.history.offset = earlier;
    }
    let (mut lines, shown) = history_lines(
        &rows,
        model.history.offset,
        model.history.selected,
        height,
        width,
    );
    let (total, offset) = (rows.len(), model.history.offset);
    if rows.is_empty() {
        lines = vec![
            Line::default(),
            Line::styled(
                if model.history.loose_only {
                    " No loose ends. l shows every removed worktree."
                } else {
                    " No removed worktrees yet."
                },
                theme::dim(),
            ),
        ];
    }
    frame.render_widget(
        Paragraph::new(lines).block(crate::render::status::pane(
            list_title(
                board.removed_history.rows.len(),
                board
                    .removed_history
                    .rows
                    .iter()
                    .filter(|row| badges::verify_of(&row.verify, &row.owes).blocking)
                    .count(),
                loose,
                model.history.loose_only,
            ),
            crate::render::status::HISTORY,
            model,
        )),
        list,
    );
    if shown < total {
        scrollbar(frame, list, total - shown, offset);
    }
    let block = crate::render::status::pane(
        "removal record".into(),
        crate::render::status::HISTORY,
        model,
    );
    let inner = block.inner(details).inner(Margin {
        horizontal: 1,
        vertical: 0,
    });
    frame.render_widget(block, details);
    let lines = rows
        .get(model.history.selected)
        .map(|(row, reading)| {
            let width = inner.width as usize;
            let history = crate::render::timeline::record_block(&board, &row.key, width);
            let facts = RecordFacts {
                trunk: policy(&board, row).trunk.clone(),
                removed_by: removed_by(&board, &row.key),
            };
            // A blank row opens the record, as one opens the details pane.
            let mut lines = vec![Line::default()];
            lines.extend(record_lines(row, reading, &facts, history, width));
            lines
        })
        .unwrap_or_else(|| {
            vec![
                Line::default(),
                Line::from(vec![
                    Span::styled("T", theme::bold(theme::ACCENT)),
                    Span::styled(" or ", theme::dim()),
                    Span::styled("esc", theme::bold(theme::ACCENT)),
                    Span::styled(" returns to the worktrees", theme::dim()),
                ]),
            ]
        });
    let max_scroll = lines.len().saturating_sub(usize::from(inner.height));
    model.history.scroll = model
        .history
        .scroll
        .min(u16::try_from(max_scroll).unwrap_or(u16::MAX));
    frame.render_widget(
        Paragraph::new(lines).scroll((model.history.scroll, 0)),
        inner,
    );
    if max_scroll > 0 {
        scrollbar(
            frame,
            details,
            max_scroll,
            usize::from(model.history.scroll),
        );
    }
}

/// `removed · 12 · 1 blocking · 3 loose`, or with `l` on, `removed · 3
/// loose of 12`. `blocking` counts the rows with an open check that holds
/// the next release, ahead of the loose count so a narrow pane cuts it last.
fn list_title(all: usize, blocking: usize, loose: usize, loose_only: bool) -> String {
    let blocking = match blocking {
        0 => String::new(),
        count => format!(" · {count} blocking"),
    };
    match (loose_only, loose) {
        (true, _) => format!("removed{blocking} · {loose} loose of {all} · l shows all"),
        (false, 0) => format!("removed · {all}{blocking}"),
        (false, _) => format!("removed · {all}{blocking} · {loose} loose"),
    }
}

/// The track and thumb the list and details panes draw on a pane's right
/// border when its content overflows.
fn scrollbar(frame: &mut Frame<'_>, pane: Rect, max_scroll: usize, position: usize) {
    let mut state = ScrollbarState::new(max_scroll).position(position);
    frame.render_stateful_widget(
        Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(Some("│"))
            .track_style(theme::fg(theme::BORDER))
            .thumb_symbol("┃")
            .thumb_style(theme::fg(theme::FG_DIM)),
        pane.inner(Margin {
            vertical: 1,
            horizontal: 0,
        }),
        &mut state,
    );
}

/// How a removed worktree ended. Each outcome has one marker, so the
/// list reads at a glance and only the rows that need a look stand out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Its work reached where it ships: production, or the base where the
    /// repository has no separate production branch.
    Shipped,
    /// Merged on the base, not yet on the separate production branch.
    NotDeployed,
    /// Ended on purpose without landing: its PR closed or its work dropped.
    Abandoned,
    /// Nothing to land, and nothing on the record says there was.
    NoCode,
    /// Removed without landing while the record says there was work: the
    /// one outcome that may have lost something.
    Unlanded,
}

/// The outcome a removal record shows, from what it saved and the landing
/// history proved since:
/// - a landing (`landed_on`, or Git's saved `merged`) is `Shipped` once in
///   production or where `production` is false (no separate production
///   branch), else `NotDeployed`;
/// - otherwise a closed PR or a `dropped` status is `Abandoned`;
/// - an open PR, a PR whose state was not recorded, a merged PR whose branch
///   still did not land (commits after the merge), Git's `gone`, or a status
///   past `todo` and short of `verified` is `Unlanded`;
/// - anything else (no PR and `verified`, `todo` or no status) is `NoCode`.
pub(crate) fn outcome(row: &RemovedHistoryRow, production: bool) -> Outcome {
    let is = |value: Option<&String>, expected: &str| {
        value.is_some_and(|value| value.trim().eq_ignore_ascii_case(expected))
    };
    let landed = row
        .landed_on
        .or_else(|| is(row.git_state.as_ref(), "merged").then_some(LandingKind::Base));
    match landed {
        Some(LandingKind::Production) => return Outcome::Shipped,
        Some(LandingKind::Base) if production => return Outcome::NotDeployed,
        Some(LandingKind::Base) => return Outcome::Shipped,
        None => {}
    }
    let work = row.work_state.as_deref().and_then(work_state);
    if is(row.pr_state.as_ref(), "closed") || work == Some(WorkState::Dropped) {
        return Outcome::Abandoned;
    }
    let pr_unsettled = row.pr_state.is_some() || row.pr_url.is_some();
    let active = matches!(
        work,
        Some(
            WorkState::Working
                | WorkState::Review
                | WorkState::NeedsTesting
                | WorkState::NeedsHuman
                | WorkState::Ready
        )
    );
    if pr_unsettled || active || is(row.git_state.as_ref(), "gone") {
        Outcome::Unlanded
    } else {
        Outcome::NoCode
    }
}

impl Outcome {
    /// The row marker: a quiet check for the usual ending, colour only
    /// where the row asks for a look.
    pub(crate) fn badge(self) -> Badge {
        let (glyph, color) = match self {
            Self::Shipped => (glyphs::OWED_DONE, theme::OK),
            Self::NotDeployed => (glyphs::MERGE, theme::INFO),
            Self::Abandoned => (glyphs::TASK_CANCELLED, theme::FG_DIM),
            Self::NoCode => (glyphs::DOT_OUTLINE, theme::FG_DIM),
            Self::Unlanded => (glyphs::NOTICE_WARN, theme::WARN),
        };
        Badge { glyph, color }
    }
}

/// What the list and the record read off a removed row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Reading<'a> {
    pub outcome: Outcome,
    /// The tracker's status, read live, while it says the task is still
    /// open: after a landing or a removal, an open task is unfinished
    /// business. A done or cancelled task agrees and is not shown.
    pub open_task: Option<&'a str>,
}

impl Reading<'_> {
    /// Something on the record still needs a person: work that may not
    /// have landed, something owed, or a task left open.
    pub(crate) fn loose(&self, row: &RemovedHistoryRow) -> bool {
        self.outcome == Outcome::Unlanded
            || !row.owes.is_empty()
            || badges::verify_of(&row.verify, &row.owes).open()
            || self.open_task.is_some()
    }
}

/// The display policy of the host a row was removed on.
fn policy<'a>(board: &'a Board, row: &RemovedHistoryRow) -> &'a DisplayPolicy {
    row.host
        .as_ref()
        .and_then(|host| board.host_display.get(host))
        .unwrap_or(&board.display)
}

pub(crate) fn reading<'a>(board: &Board, row: &'a RemovedHistoryRow) -> Reading<'a> {
    let open_task = row
        .issue_status
        .as_deref()
        .map(str::trim)
        .filter(|status| !status.is_empty())
        .filter(|status| {
            let glyph = badges::issue_status_badge(status).glyph;
            glyph != glyphs::TASK_COMPLETE && glyph != glyphs::TASK_CANCELLED
        });
    Reading {
        outcome: outcome(row, policy(board, row).production),
        open_task,
    }
}

/// The rows the list shows, in order: every one, or with `l` only those
/// with a loose end.
pub(crate) fn shown_rows(
    board: &Board,
    loose_only: bool,
) -> Vec<(&RemovedHistoryRow, Reading<'_>)> {
    board
        .removed_history
        .rows
        .iter()
        .map(|row| (row, reading(board, row)))
        .filter(|(row, reading)| !loose_only || reading.loose(row))
        .collect()
}

/// Who removed it, from the row's `removed` event (`the board's cleanup`).
fn removed_by(board: &Board, key: &str) -> Option<String> {
    board
        .row_history
        .get(key)?
        .iter()
        .rev()
        .find_map(|event| match &event.event {
            WorktreeEventKind::Removed { by, .. } => Some(by.as_ref()),
            _ => None,
        })
        .flatten()
        .map(wt_core::RemovedBy::describe)
}

pub(crate) fn work_state(value: &str) -> Option<WorkState> {
    [
        WorkState::Todo,
        WorkState::Working,
        WorkState::Review,
        WorkState::NeedsTesting,
        WorkState::NeedsHuman,
        WorkState::Ready,
        WorkState::Verified,
        WorkState::Dropped,
    ]
    .into_iter()
    .find(|state| state.as_str().eq_ignore_ascii_case(value.trim()))
}

fn pr_is(row: &RemovedHistoryRow, state: &str) -> bool {
    row.pr_state
        .as_deref()
        .is_some_and(|value| value.trim().eq_ignore_ascii_case(state))
}

/// The number at the end of a PR URL.
fn pr_number(row: &RemovedHistoryRow) -> Option<&str> {
    row.pr_url
        .as_deref()
        .and_then(|url| url.trim_end_matches('/').rsplit('/').next())
        .filter(|tail| !tail.is_empty() && tail.bytes().all(|byte| byte.is_ascii_digit()))
}

/// `owes Real-user check of t…` for a step, with `+N` for more.
fn owed_chip(item: &crate::OwedView, count: usize) -> String {
    let what = format!("owes {}", truncate_end(&item.headline, 24));
    if count > 1 {
        format!("{what} +{}", count - 1)
    } else {
        what
    }
}

/// The words right of a title, most pressing first: a check that is due,
/// broken or holds a release, a step that is due, work that may not have
/// landed, a task the tracker still has open, where its checks stand when
/// that is quiet, something owed later, then how it ended where its marker
/// alone leaves that unsaid. At most two; the list drops the last first
/// when narrow. Checks are said once, by [`badges::verify_word`]: an owed
/// check has no chip of its own.
fn chips(row: &RemovedHistoryRow, reading: &Reading<'_>) -> Vec<(String, Color)> {
    let mut chips = Vec::new();
    let landed = matches!(reading.outcome, Outcome::Shipped | Outcome::NotDeployed);
    let verify = badges::verify_word(&badges::verify_of(&row.verify, &row.owes), landed);
    let loud = |chip: &(String, Color)| matches!(chip.1, theme::WARN | theme::ERR);
    if let Some(chip) = verify.clone().filter(loud) {
        chips.push(chip);
    }
    let steps: Vec<_> = row
        .owes
        .iter()
        .filter(|item| item.kind != OwedKind::Check)
        .collect();
    let due = steps.iter().find(|item| item.due());
    if let Some(item) = due {
        let overdue = steps.iter().any(|item| item.overdue);
        chips.push((
            owed_chip(item, steps.len()),
            if overdue { theme::ERR } else { theme::WARN },
        ));
    }
    if reading.outcome == Outcome::Unlanded {
        let words = if pr_is(row, "open") {
            "PR open"
        } else {
            "not landed"
        };
        chips.push((words.to_owned(), theme::WARN));
    }
    if let Some(status) = reading.open_task {
        chips.push((format!("task {status}"), theme::WARN));
    }
    if let Some(chip) = verify.filter(|chip| !loud(chip)) {
        chips.push(chip);
    }
    if due.is_none()
        && let Some(item) = steps.first()
    {
        chips.push((owed_chip(item, steps.len()), theme::FG_MID));
    }
    match reading.outcome {
        Outcome::NotDeployed => chips.push(("not deployed".into(), theme::INFO)),
        Outcome::Abandoned if pr_is(row, "closed") => {
            chips.push(("PR closed".into(), theme::FG_DIM));
        }
        Outcome::Abandoned => chips.push(("dropped".into(), theme::FG_DIM)),
        Outcome::NoCode if row.pr_url.is_none() => chips.push(("no PR".into(), theme::FG_DIM)),
        _ => {}
    }
    chips.truncate(2);
    chips
}

/// Cells the time column takes: a clock time (`04:12PM`), or an age.
const TIME_CELLS: usize = 7;
/// A title keeps this much before the words beside it give way.
const MIN_TITLE_CELLS: usize = 16;
const CHIP_GAP: &str = "  ";

fn visible_row_count(
    rows: &[(&RemovedHistoryRow, Reading<'_>)],
    offset: usize,
    height: usize,
    width: usize,
) -> usize {
    history_lines(rows, offset, usize::MAX, height, width).1
}

/// `── today ──────`: the list's quiet section rule, inside the rows'
/// one cell of padding.
fn day_rule(label: &str, width: usize) -> Line<'static> {
    let mut line = crate::render::timeline::day_rule(label, width.saturating_sub(2));
    line.spans.insert(0, Span::raw(" "));
    line
}

fn history_row(
    row: &RemovedHistoryRow,
    reading: &Reading<'_>,
    selected: bool,
    ids: bool,
    host_column: bool,
    width: usize,
) -> Line<'static> {
    let background = selected.then_some(theme::SELECTED_BG);
    let style = |color: Color| {
        let style = theme::fg(color);
        background.map_or(style, |bg| style.bg(bg))
    };
    // The day rule above says the date, so a row under one says the time.
    let time = row
        .day_label
        .as_ref()
        .and(row.removed_time.clone())
        .or_else(|| row.age.clone())
        .unwrap_or_default();
    let remote = row.host.is_some();
    // One cell of padding each side and the three-cell marker slot.
    // The ID the worktree held, in the list's ID column; without IDs a
    // remote row's host glyph takes those cells, as in the list.
    let id_cells = if ids || host_column {
        badges::ID_CELLS
    } else {
        0
    };
    let host_cells = if remote && ids { 3 } else { 0 };
    let mut fixed = 2 + 3 + id_cells + host_cells + CHIP_GAP.width() + TIME_CELLS;
    let mut chips = chips(row, reading);
    // A loose end is why the row is worth reading, so on a narrow pane it
    // outlasts the time column.
    let pressing = chips
        .first()
        .is_some_and(|(_, color)| matches!(*color, theme::WARN | theme::ERR));
    let mut show_time = true;
    let chips_cells = |chips: &[(String, Color)]| {
        chips
            .iter()
            .map(|(text, _)| text.width() + CHIP_GAP.width())
            .sum::<usize>()
    };
    let wanted = row.title.width().min(MIN_TITLE_CELLS);
    while !chips.is_empty() && width.saturating_sub(fixed + chips_cells(&chips)) < wanted {
        if chips.len() == 1 && pressing && show_time {
            show_time = false;
            fixed -= CHIP_GAP.width() + TIME_CELLS;
        } else {
            chips.pop();
        }
    }
    if chips.is_empty() && !show_time {
        show_time = true;
        fixed += CHIP_GAP.width() + TIME_CELLS;
    }
    let budget = width.saturating_sub(fixed + chips_cells(&chips));
    let label = truncate_end(&row.title, budget);
    let filler = budget.saturating_sub(label.width());
    let marker = reading.outcome.badge();
    let mut spans = vec![Span::styled(" ", style(theme::FG))];
    let host = Span::styled(
        format!("{}  ", badges::REMOTE_HOST.glyph),
        style(badges::REMOTE_HOST.color),
    );
    if remote && !ids {
        spans.push(Span::styled(
            format!("{} ", marker.glyph),
            style(marker.color),
        ));
        spans.push(host);
    } else if remote {
        spans.extend(badges::hosted_prefix(
            marker.glyph,
            style(marker.color),
            row.hosted_id.as_ref(),
            ids,
            theme::id(style(theme::ID)),
        ));
        spans.push(host);
    } else {
        spans.extend(badges::prefix(
            marker.glyph,
            style(marker.color),
            row.id,
            ids,
            theme::id(style(theme::ID)),
        ));
        if host_column {
            spans.push(Span::styled(" ".repeat(badges::ID_CELLS), style(theme::FG)));
        }
    }
    let mut title = style(if selected {
        theme::FG_BRIGHT
    } else {
        theme::FG
    });
    if selected {
        title = title.add_modifier(Modifier::BOLD);
    }
    spans.push(Span::styled(label, title));
    spans.push(Span::styled(" ".repeat(filler), style(theme::FG)));
    for (text, color) in chips {
        spans.push(Span::styled(CHIP_GAP, style(theme::FG)));
        spans.push(Span::styled(text, style(color)));
    }
    if show_time {
        spans.push(Span::styled(CHIP_GAP, style(theme::FG)));
        spans.push(Span::styled(
            format!("{time:>TIME_CELLS$}"),
            style(theme::FG_DIM),
        ));
    }
    spans.push(Span::styled(" ", style(theme::FG)));
    Line::from(spans)
}

fn history_lines(
    rows: &[(&RemovedHistoryRow, Reading<'_>)],
    offset: usize,
    selected: usize,
    height: usize,
    width: usize,
) -> (Vec<Line<'static>>, usize) {
    let mut lines = Vec::new();
    let mut row_count = 0;
    let ids = crate::render::shows_ids(width)
        && rows
            .iter()
            .any(|(row, _)| row.id.is_some() || row.hosted_id.is_some());
    let host_column = !ids && rows.iter().any(|(row, _)| row.host.is_some());
    let mut previous_day = offset
        .checked_sub(1)
        .and_then(|previous| rows.get(previous))
        .and_then(|(row, _)| row.day_label.as_deref());
    for (index, (row, reading)) in rows.iter().enumerate().skip(offset) {
        if lines.len() >= height {
            break;
        }
        let day = row.day_label.as_deref();
        if let Some(day) = day
            && Some(day) != previous_day
        {
            // A blank row separates day groups, and opens the list, as
            // sections do in the list.
            let spaced = !lines.is_empty() || index == 0;
            if lines.len() + 1 + usize::from(spaced) >= height {
                break;
            }
            if spaced {
                lines.push(Line::default());
            }
            lines.push(day_rule(day, width));
        }
        lines.push(history_row(
            row,
            reading,
            index == selected,
            ids,
            host_column,
            width,
        ));
        row_count += 1;
        previous_day = day;
    }
    (lines, row_count)
}

/// A branch or slug in rows of `width`, broken after a `-` or `/` where
/// one falls inside the row, so a row ends on a whole word of the name.
fn wrap_name(name: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = Vec::new();
    let mut rest = name;
    while rest.width() > width {
        let mut cut = 0;
        let mut used = 0;
        let mut word_end = None;
        for (at, ch) in rest.char_indices() {
            let cells = ch.to_string().width();
            if used + cells > width {
                break;
            }
            used += cells;
            cut = at + ch.len_utf8();
            if matches!(ch, '-' | '/') {
                word_end = Some(cut);
            }
        }
        let cut = word_end
            .unwrap_or(cut)
            .max(rest.chars().next().map_or(1, char::len_utf8));
        rows.push(rest[..cut].to_owned());
        rest = &rest[cut..];
    }
    rows.push(rest.to_owned());
    rows
}

/// What the record pane takes from the board beside the row.
#[derive(Default)]
struct RecordFacts {
    /// The base branch it merged into, from its host's configuration.
    trunk: String,
    /// Who removed it, when its `removed` event says.
    removed_by: Option<String>,
}

/// How it ended and when it went, as one or two plain sentences:
/// `Merged into main, not deployed yet. Removed today at 04:12PM by wt rm.`
fn summary(row: &RemovedHistoryRow, reading: &Reading<'_>, facts: &RecordFacts) -> String {
    let trunk = if facts.trunk.is_empty() {
        "the base"
    } else {
        facts.trunk.as_str()
    };
    let pr = pr_number(row).map_or_else(|| "The PR".to_owned(), |number| format!("PR #{number}"));
    let work = row.work_state.as_deref().and_then(work_state);
    let ended = match reading.outcome {
        Outcome::Shipped if row.landed_on == Some(LandingKind::Production) => {
            "Shipped to production.".to_owned()
        }
        Outcome::Shipped => format!("Merged into {trunk}."),
        Outcome::NotDeployed => format!("Merged into {trunk}, not deployed yet."),
        Outcome::Abandoned if pr_is(row, "closed") => format!("{pr} closed without merging."),
        Outcome::Abandoned => "Dropped without landing.".to_owned(),
        Outcome::NoCode if work == Some(WorkState::Verified) => {
            "Finished with no code to land.".to_owned()
        }
        Outcome::NoCode => "No PR and nothing landed.".to_owned(),
        Outcome::Unlanded if pr_is(row, "open") => format!("{pr} was still open; nothing landed."),
        Outcome::Unlanded if pr_is(row, "merged") => {
            format!("{pr} merged, but later commits on the branch never landed.")
        }
        Outcome::Unlanded => "Its work did not land.".to_owned(),
    };
    let mut removed = "Removed".to_owned();
    match (&row.day_label, &row.removed_time, &row.age) {
        (Some(day), Some(time), _) => removed.push_str(&format!(" {day} at {time}")),
        (Some(day), None, _) => removed.push_str(&format!(" {day}")),
        (None, _, Some(age)) => removed.push_str(&format!(" {age} ago")),
        (None, _, None) => {}
    }
    if let Some(by) = &facts.removed_by {
        removed.push_str(&format!(" by {by}"));
    }
    format!("{ended} {removed}.")
}

/// The removal record: title and branch, a sentence saying how it ended
/// and when it went, its loose ends (or `none`), then reference facts as
/// an aligned key column, free-form notes in mid gray, the row's recorded
/// `history` when it has one, and the keys that apply.
/// Every line is wrapped here, values inside their own column, so a long
/// value never continues under the keys and reads as a new row.
fn record_lines(
    row: &RemovedHistoryRow,
    reading: &Reading<'_>,
    facts: &RecordFacts,
    history: Vec<Line<'static>>,
    width: usize,
) -> Vec<Line<'static>> {
    const KEY: usize = 10;
    const INDENT: usize = 2;
    let value_width = width.saturating_sub(KEY).max(1);
    let keyed = |name: &str, index: usize| {
        Span::styled(
            format!("{:<KEY$}", if index == 0 { name } else { "" }),
            theme::dim(),
        )
    };
    let field = |lines: &mut Vec<Line<'static>>, name: &str, value: &str, color: Color| {
        for (index, text) in wrap(value, value_width).into_iter().enumerate() {
            lines.push(Line::from(vec![
                keyed(name, index),
                Span::styled(text, theme::fg(color)),
            ]));
        }
    };
    let spans_field = |lines: &mut Vec<Line<'static>>, name: &str, value: Vec<Span<'static>>| {
        for (index, mut line) in wrap_spans(value, value_width).into_iter().enumerate() {
            line.spans.insert(0, keyed(name, index));
            lines.push(line);
        }
    };
    let item_width = width.saturating_sub(INDENT).max(1);
    let item = |lines: &mut Vec<Line<'static>>, text: &str, color: Color| {
        for text in wrap(text, item_width) {
            lines.push(Line::from(vec![
                Span::raw(" ".repeat(INDENT)),
                Span::styled(text, theme::fg(color)),
            ]));
        }
    };
    let mut lines = Vec::new();
    // Named by the ID it held: its marker is on the selected row beside it.
    let lead = match row.host {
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
    };
    let lead_cells: usize = lead.iter().map(|span| span.content.width()).sum();
    let mut lead = Some(lead);
    for text in wrap(&row.title, width.saturating_sub(lead_cells)) {
        let mut spans = lead
            .take()
            .unwrap_or_else(|| vec![Span::raw(" ".repeat(lead_cells))]);
        spans.push(Span::styled(text, theme::bold(theme::FG_BRIGHT)));
        lines.push(Line::from(spans));
    }
    for text in wrap_name(&row.branch, width.saturating_sub(lead_cells)) {
        lines.push(Line::from(vec![
            Span::raw(" ".repeat(lead_cells)),
            Span::styled(text, theme::fg(theme::ACCENT_ALT)),
        ]));
    }
    lines.push(Line::default());
    for text in wrap(&summary(row, reading, facts), width) {
        lines.push(Line::styled(text, theme::fg(theme::FG)));
    }
    lines.push(Line::default());

    // A provider's open check is not in the owed list of a row that is
    // gone, so it is named here.
    let verify = badges::verify_of(&row.verify, &row.owes);
    let provided_open = verify.open() && !row.owes.iter().any(|item| item.kind == OwedKind::Check);
    let loose_ends = reading.outcome == Outcome::Unlanded
        || !row.owes.is_empty()
        || provided_open
        || reading.open_task.is_some()
        || row.automations_paused;
    if loose_ends {
        lines.push(Line::styled("Loose ends", theme::bold(theme::FG_MID)));
    } else {
        lines.push(Line::from(vec![
            Span::styled("Loose ends", theme::bold(theme::FG_MID)),
            Span::styled("  none", theme::dim()),
        ]));
    }
    if reading.outcome == Outcome::Unlanded {
        item(
            &mut lines,
            "its work may not have landed · enter restores the worktree",
            theme::WARN,
        );
    }
    if provided_open {
        let (mut text, color) = badges::verify_sentence(&verify, false);
        if row.verification_url.is_some() {
            text.push_str(" · Z opens its page");
        }
        item(&mut lines, &text, color);
    } else if verify.blocking {
        item(&mut lines, "its check blocks the next release", theme::ERR);
    }
    for owed in &row.owes {
        // The worktree is gone, so closing names it: a due step by its id
        // and a check, due or not, by its stage.
        let target = match owed.kind {
            OwedKind::Step if owed.due() => owed.id.clone(),
            OwedKind::Check => owed.stage.map(|stage| stage.as_str().to_owned()),
            _ => None,
        };
        // A pointer, kept whole: beside the item where it fits, on its own
        // line where only that fits, and left out otherwise.
        let close = target.map(|target| format!("wt done {target} --slug {}", row.slug));
        let what = format!("owes {} ({})", owed.headline, owed.when);
        let color = match () {
            () if owed.overdue => theme::ERR,
            () if owed.due() => theme::WARN,
            () => theme::FG,
        };
        match close {
            Some(close) if what.width() + 3 + close.width() <= item_width => {
                item(&mut lines, &format!("{what} · {close}"), color);
            }
            Some(close) if close.width() <= item_width => {
                item(&mut lines, &what, color);
                lines.push(Line::from(vec![
                    Span::raw(" ".repeat(INDENT)),
                    Span::styled(close, theme::dim()),
                ]));
            }
            _ => item(&mut lines, &what, color),
        }
    }
    if let Some(status) = reading.open_task {
        let mut text = format!("task still {status} in the tracker");
        if row.issue_url.is_some() {
            text.push_str(" · i opens it");
        }
        item(&mut lines, &text, theme::WARN);
    }
    if row.automations_paused {
        item(
            &mut lines,
            &format!("{} automations paused · ctrl+a resumes them", glyphs::PAUSE),
            theme::WARN,
        );
    }
    lines.push(Line::default());

    // Where its checks stand, for every row that landed or had one.
    let landed = matches!(reading.outcome, Outcome::Shipped | Outcome::NotDeployed);
    // Open ones are a loose end above, or in the owed list there.
    if !verify.open() && (landed || verify.standing != wt_core::VerifyStanding::None) {
        let (text, color) = badges::verify_sentence(&verify, false);
        field(&mut lines, "checks", &text, color);
    }
    let pr_state = row.pr_state.as_deref().map(str::to_lowercase);
    let pr = match (pr_number(row), &pr_state) {
        (Some(number), Some(state)) => Some(format!("#{number} {state}")),
        (Some(number), None) => Some(format!("#{number}")),
        (None, state) => state.clone(),
    };
    if let Some(pr) = pr {
        field(&mut lines, "pr", &pr, theme::FG);
    }
    let task = [row.issue_id.as_deref(), row.issue_status.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    if !task.is_empty() {
        field(&mut lines, "task", &task, theme::FG);
    }
    if row.slug != row.title {
        for (index, text) in wrap_name(&row.slug, value_width).into_iter().enumerate() {
            lines.push(Line::from(vec![
                keyed("slug", index),
                Span::styled(text, theme::fg(theme::FG)),
            ]));
        }
    }
    if let Some(host) = &row.host {
        spans_field(
            &mut lines,
            "host",
            vec![
                Span::styled(
                    format!("{} ", badges::REMOTE_HOST.glyph),
                    theme::fg(badges::REMOTE_HOST.color),
                ),
                Span::styled(host.clone(), theme::fg(theme::FG)),
            ],
        );
    }
    // The status it asserted, where the sentence does not already say it:
    // a landed row's was about the merge, which the sentence covers.
    let work = row
        .work_state
        .as_deref()
        .map(|state| (state, work_state(state)));
    let said = match reading.outcome {
        Outcome::Shipped | Outcome::NotDeployed => true,
        Outcome::Abandoned => work.is_some_and(|(_, state)| state == Some(WorkState::Dropped)),
        Outcome::NoCode => work.is_some_and(|(_, state)| state == Some(WorkState::Verified)),
        Outcome::Unlanded => false,
    };
    if let Some((text, parsed)) = work
        && !said
    {
        field(
            &mut lines,
            "work",
            &format!(
                "{}  {text}",
                parsed.map_or(glyphs::DOT_OUTLINE, badges::work_state_glyph)
            ),
            parsed.map_or(theme::FG, badges::work_state_color),
        );
    }
    if let Some(what) = &row.blocked_on {
        field(&mut lines, "blocked", what, theme::WARN);
    }
    // The last status note and anything else the host prepared read as
    // prose, apart from the facts above.
    for (index, detail) in row.details.iter().enumerate() {
        if index == 0 && lines.last().is_some_and(|line| !line.spans.is_empty()) {
            lines.push(Line::default());
        }
        field(
            &mut lines,
            if index == 0 { "note" } else { "" },
            detail,
            theme::FG_MID,
        );
    }
    // One blank line between sections, also when the facts are empty.
    let gap = |lines: &mut Vec<Line<'static>>| {
        if lines.last().is_some_and(|line| line.width() > 0) {
            lines.push(Line::default());
        }
    };
    if !history.is_empty() {
        gap(&mut lines);
        lines.extend(history);
    }
    gap(&mut lines);
    let mut keys = vec![("enter", "restore")];
    if row.pr_url.is_some() {
        keys.push(("p", "PR"));
    }
    if row.issue_url.is_some() {
        keys.push(("i", "issue"));
    }
    keys.extend([("y", "copy branch"), ("T", "back")]);
    let mut spans = Vec::new();
    for (index, (key, action)) in keys.into_iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled(" · ", theme::dim()));
        }
        spans.push(Span::styled(key, theme::bold(theme::ACCENT)));
        spans.push(Span::styled(format!(" {action}"), theme::dim()));
    }
    lines.extend(wrap_spans(spans, width));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Board, RemovedHistoryRow};

    #[test]
    fn shift_z_opens_a_removed_rows_verification_page() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut model = crate::Model {
            board: std::sync::Arc::new(Board {
                removed_history: crate::RemovedHistorySnapshot {
                    rows: vec![RemovedHistoryRow {
                        key: "one".into(),
                        slug: "one".into(),
                        verification_url: Some("https://relay.example/page/7".into()),
                        ..RemovedHistoryRow::default()
                    }],
                },
                ..Board::default()
            }),
            ..crate::Model::default()
        };
        model.input(KeyEvent::from(KeyCode::Char('T')), 20);
        assert_eq!(
            model.input(KeyEvent::new(KeyCode::Char('Z'), KeyModifiers::SHIFT), 20),
            crate::model::InputResult::Action(crate::UiAction::OpenLink {
                url: "https://relay.example/page/7".into()
            })
        );
    }
    use std::sync::Arc;

    fn read(rows: &[RemovedHistoryRow]) -> Vec<(&RemovedHistoryRow, Reading<'_>)> {
        rows.iter()
            .map(|row| (row, reading(&Board::default(), row)))
            .collect()
    }

    fn record(row: &RemovedHistoryRow, facts: &RecordFacts, width: usize) -> Vec<String> {
        let reading = reading(&Board::default(), row);
        record_lines(row, &reading, facts, Vec::new(), width)
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn a_removed_row_is_named_by_the_prefix_it_had_and_one_from_before_ids_lines_up() {
        let row = |slug: &str, id: Option<&str>| RemovedHistoryRow {
            key: slug.into(),
            slug: slug.into(),
            title: format!("{slug} title"),
            id: id.and_then(wt_core::WorktreeId::parse),
            day_label: Some("today".into()),
            age: Some("2d".into()),
            ..Default::default()
        };
        let rows = vec![row("kept-its-id", Some("B4")), row("before-ids", None)];
        let text = |line: &Line<'_>| -> String {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect()
        };
        let (lines, _) = history_lines(&read(&rows), 0, 0, 20, 60);
        let (with, without) = (text(&lines[2]), text(&lines[3]));
        let glyph = outcome(&rows[0], false).badge().glyph;
        assert!(
            with.starts_with(&format!(" {glyph} B4 kept-its-id title")),
            "{with}"
        );
        assert!(
            without.starts_with(&format!(" {glyph}    before-ids title")),
            "{without}"
        );
        assert_eq!(
            with.find(" title")
                .map(|at| with[..at].width() - "kept-its-id".len()),
            without
                .find(" title")
                .map(|at| without[..at].width() - "before-ids".len())
        );
        // The record pane beside the list names it by its bare ID.
        assert_eq!(
            record(&rows[0], &RecordFacts::default(), 60)[0],
            "B4 kept-its-id title"
        );
        assert_eq!(
            record(&rows[1], &RecordFacts::default(), 60)[0],
            "before-ids title"
        );
    }

    /// Too narrow for IDs, a remote record's host glyph takes the ID's
    /// cells and local records keep them blank, so titles line up.
    #[test]
    fn a_narrow_history_lines_up_remote_and_local_titles() {
        let row = |slug: &str, host: Option<&str>| RemovedHistoryRow {
            key: slug.into(),
            slug: slug.into(),
            title: format!("{slug} title"),
            host: host.map(Into::into),
            day_label: Some("today".into()),
            ..Default::default()
        };
        let rows = vec![row("local", None), row("remote", Some("box"))];
        let (lines, _) = history_lines(&read(&rows), 0, 0, 20, 30);
        let at = |needle: &str| {
            lines
                .iter()
                .map(|line| -> String { line.spans.iter().map(|s| s.content.as_ref()).collect() })
                .find_map(|text| text.find(needle).map(|at| text[..at].width()))
                .unwrap()
        };
        assert_eq!(at("local title"), at("remote title"));
    }

    #[test]
    fn removed_rows_wear_one_outcome_marker_words_only_when_needed_and_the_removal_time() {
        let row = |slug: &str, day: &str| RemovedHistoryRow {
            key: slug.into(),
            slug: slug.into(),
            title: format!("{slug} title"),
            branch: format!("feature/{slug}"),
            day_label: Some(day.into()),
            removed_time: Some("04:12PM".into()),
            age: Some("2d".into()),
            ..Default::default()
        };
        let mut landed = row("landed", "today");
        landed.landed_on = Some(LandingKind::Base);
        landed.work_state = Some("ready".into());
        landed.issue_status = Some("Done".into());
        let mut closed = row("closed", "today");
        closed.pr_state = Some("CLOSED".into());
        closed.pr_url = Some("https://github.com/o/r/pull/7".into());
        let mut plain = row("plain", "yesterday");
        plain.removed_time = None;
        let rows = vec![landed, closed, plain];
        let (lines, count) = history_lines(&read(&rows), 0, 1, 20, 50);
        assert_eq!(count, 3);
        let text = |line: &Line<'_>| -> String {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect()
        };
        // A blank row opens the list, as it opens the board's.
        assert!(lines[0].spans.is_empty(), "blank row above the first day");
        let lines = &lines[1..];
        assert!(text(&lines[0]).contains("── today ─"));
        // Shipped, and a tracker that agrees: a quiet check, no words.
        assert_eq!(lines[1].spans[1].content, glyphs::OWED_DONE);
        assert_eq!(lines[1].spans[1].style.fg, Some(theme::OK));
        assert!(
            text(&lines[1]).ends_with("landed title") || text(&lines[1]).contains("landed title ")
        );
        assert!(
            text(&lines[1]).ends_with(" 04:12PM "),
            "{:?}",
            text(&lines[1])
        );
        assert!(!text(&lines[1]).contains("task"));
        assert_eq!(text(&lines[1]).width(), 50);
        assert_eq!(lines[2].spans[1].content, glyphs::TASK_CANCELLED);
        assert!(
            text(&lines[2]).contains("PR closed  04:12PM "),
            "{:?}",
            text(&lines[2])
        );
        assert_eq!(lines[2].spans[0].style.bg, Some(theme::SELECTED_BG));
        assert!(lines[3].spans.is_empty(), "blank row between days");
        assert!(text(&lines[4]).contains("yesterday"));
        assert_eq!(lines[5].spans[1].content, glyphs::DOT_OUTLINE);
        // No clock recorded: the age, as before.
        assert!(
            text(&lines[5]).ends_with("no PR       2d "),
            "{:?}",
            text(&lines[5])
        );
    }

    fn owed_check(state: wt_core::OwedState) -> crate::OwedView {
        let mut check = crate::OwedView::new(
            wt_core::OwedKind::Check,
            state,
            "open the dashboard, load the report, compare totals",
        );
        check.stage = Some(wt_core::VerifyStage::Production);
        check.when = "due in production".into();
        check
    }

    /// The mapping of every outcome, and the production flag deciding
    /// whether a base landing shipped.
    #[test]
    fn a_removal_record_reads_as_one_outcome() {
        let base = RemovedHistoryRow::default();
        let with = |edit: &dyn Fn(&mut RemovedHistoryRow)| {
            let mut row = base.clone();
            edit(&mut row);
            row
        };
        let production = with(&|row| row.landed_on = Some(LandingKind::Production));
        let merged = with(&|row| row.landed_on = Some(LandingKind::Base));
        let git_merged = with(&|row| row.git_state = Some("merged".into()));
        let closed = with(&|row| row.pr_state = Some("CLOSED".into()));
        let dropped = with(&|row| row.work_state = Some("dropped".into()));
        let open = with(&|row| row.pr_state = Some("OPEN".into()));
        let unknown_pr = with(&|row| row.pr_url = Some("https://x/pull/1".into()));
        let merged_pr_unlanded = with(&|row| row.pr_state = Some("MERGED".into()));
        let working = with(&|row| row.work_state = Some("working".into()));
        let verified = with(&|row| row.work_state = Some("verified".into()));
        let todo = with(&|row| row.work_state = Some("todo".into()));
        for (row, separate, expected) in [
            (&production, true, Outcome::Shipped),
            (&merged, false, Outcome::Shipped),
            (&merged, true, Outcome::NotDeployed),
            (&git_merged, true, Outcome::NotDeployed),
            (&closed, false, Outcome::Abandoned),
            (&dropped, false, Outcome::Abandoned),
            (&open, false, Outcome::Unlanded),
            (&unknown_pr, false, Outcome::Unlanded),
            (&merged_pr_unlanded, false, Outcome::Unlanded),
            (&working, false, Outcome::Unlanded),
            (&verified, false, Outcome::NoCode),
            (&todo, false, Outcome::NoCode),
            (&base, false, Outcome::NoCode),
        ] {
            assert_eq!(outcome(row, separate), expected, "{row:?}");
        }
        // Each outcome has its own marker.
        let markers: std::collections::BTreeSet<_> = [
            Outcome::Shipped,
            Outcome::NotDeployed,
            Outcome::Abandoned,
            Outcome::NoCode,
            Outcome::Unlanded,
        ]
        .map(|outcome| outcome.badge().glyph)
        .into_iter()
        .collect();
        assert_eq!(markers.len(), 5);
    }

    #[test]
    fn loose_rows_say_why_in_at_most_two_words_and_narrow_rows_keep_the_title() {
        let mut row = RemovedHistoryRow {
            key: "a".into(),
            title: "Transfer the desktop QA channel owner".into(),
            day_label: Some("today".into()),
            removed_time: Some("02:15PM".into()),
            landed_on: Some(LandingKind::Base),
            issue_status: Some("In Review".into()),
            owes: vec![owed_check(wt_core::OwedState::Due)],
            ..Default::default()
        };
        let board = Board {
            display: crate::DisplayPolicy {
                production: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let read = reading(&board, &row);
        assert_eq!(read.outcome, Outcome::NotDeployed);
        assert_eq!(read.open_task, Some("In Review"));
        assert!(read.loose(&row));
        let words: Vec<String> = chips(&row, &read)
            .into_iter()
            .map(|(text, _)| text)
            .collect();
        assert_eq!(words, ["check due", "task In Review"]);
        let text = |width: usize| -> String {
            history_row(&row, &read, false, false, false, width)
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect()
        };
        assert!(text(90).contains("check due  task In Review  02:15PM"));
        // Narrow: the last word goes first, then the next, and the title
        // keeps its minimum.
        let narrow = text(50);
        assert!(
            narrow.contains("check due") && !narrow.contains("task"),
            "{narrow}"
        );
        // Narrower still, the time gives way before the loose end does.
        let tight = text(36);
        assert!(
            tight.contains("check due") && !tight.contains("02:15PM"),
            "{tight}"
        );
        let narrower = text(30);
        assert!(!narrower.contains("check"), "{narrower}");
        assert!(narrower.contains("02:15PM"), "{narrower}");
        assert!(narrower.contains("Transfer the d"), "{narrower}");
        // Nothing loose: a shipped row with a done task says only that it
        // had no check.
        row.owes.clear();
        row.issue_status = Some("Done".into());
        row.landed_on = Some(LandingKind::Production);
        let read = reading(&board, &row);
        assert!(!read.loose(&row));
        assert_eq!(chips(&row, &read), [("no check".to_owned(), theme::FG_DIM)]);
        // Its checks, said once: all closed, part closed with one due, and
        // one that holds the next release.
        let mut says = |done, total, standing, blocking| {
            row.verify = wt_core::VerifySummary {
                standing,
                done,
                total,
                blocking,
                overdue: false,
            };
            let read = reading(&board, &row);
            (chips(&row, &read), read.loose(&row))
        };
        use wt_core::VerifyStanding as S;
        assert_eq!(
            says(2, 2, S::Verified, false),
            (vec![("verified".to_owned(), theme::OK)], false)
        );
        assert_eq!(
            says(1, 3, S::Due, false),
            (vec![("check due 1/3".to_owned(), theme::WARN)], true)
        );
        assert_eq!(
            says(1, 3, S::Due, true),
            (vec![("blocks release 1/3".to_owned(), theme::ERR)], true)
        );
    }

    #[test]
    fn the_record_says_how_it_ended_and_lists_its_loose_ends() {
        let mut row = RemovedHistoryRow {
            title: "Fast local dev".into(),
            slug: "fast-local-dev".into(),
            branch: "fx/fast-local-dev".into(),
            day_label: Some("today".into()),
            removed_time: Some("03:58PM".into()),
            landed_on: Some(LandingKind::Base),
            work_state: Some("ready".into()),
            pr_state: Some("MERGED".into()),
            pr_url: Some("https://github.com/o/r/pull/4521".into()),
            issue_id: Some("ENG-12".into()),
            issue_status: Some("In Review".into()),
            issue_url: Some("https://tracker/ENG-12".into()),
            ..Default::default()
        };
        let facts = RecordFacts {
            trunk: "main".into(),
            removed_by: Some("the board's cleanup".into()),
        };
        let texts = record(&row, &facts, 80);
        let has = |line: &str| texts.iter().any(|text| text.trim_end() == line);
        assert!(
            has("Merged into main. Removed today at 03:58PM by the board's cleanup."),
            "{texts:?}"
        );
        assert!(has("Loose ends"), "{texts:?}");
        assert!(
            has("  task still In Review in the tracker · i opens it"),
            "{texts:?}"
        );
        assert!(has("pr        #4521 merged"), "{texts:?}");
        assert!(has("task      ENG-12 In Review"), "{texts:?}");
        // The landed row's asserted status was about the merge: the
        // sentence says where it ended.
        assert!(
            !texts.iter().any(|text| text.starts_with("work")),
            "{texts:?}"
        );

        row.issue_status = Some("Done".into());
        let texts = record(&row, &RecordFacts::default(), 80);
        assert!(
            texts.iter().any(|text| text == "Loose ends  none"),
            "{texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|text| text.starts_with("Merged into the base. Removed today at 03:58PM.")),
            "{texts:?}"
        );

        // Removed without landing: the warning, and the status it held.
        row.landed_on = None;
        row.pr_state = Some("OPEN".into());
        let texts = record(&row, &RecordFacts::default(), 80);
        assert!(
            texts
                .iter()
                .any(|text| text.starts_with("PR #4521 was still open; nothing landed.")),
            "{texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|text| text.contains("may not have landed")),
            "{texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|text| text.starts_with("work") && text.contains("ready"))
        );
    }

    #[test]
    fn l_shows_only_loose_rows_and_keeps_the_selection_by_key() {
        let row = |key: &str, loose: bool| RemovedHistoryRow {
            key: key.into(),
            slug: key.into(),
            title: key.into(),
            landed_on: (!loose).then_some(LandingKind::Base),
            pr_state: loose.then(|| "OPEN".into()),
            ..Default::default()
        };
        let mut model = Model {
            board: Arc::new(Board {
                removed_history: crate::RemovedHistorySnapshot {
                    rows: vec![row("one", false), row("two", true), row("three", false)],
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        model.history.active = true;
        model.history_input(KeyEvent::from(KeyCode::Char('j')), 20);
        assert_eq!(model.history.selected_key.as_deref(), Some("two"));
        assert_eq!(
            model.history_input(KeyEvent::from(KeyCode::Char('l')), 20),
            InputResult::Draw
        );
        assert!(model.history.loose_only);
        assert_eq!(model.history.selected, 0);
        assert_eq!(model.history.selected_key.as_deref(), Some("two"));
        assert_eq!(
            model.history_input(KeyEvent::from(KeyCode::Enter), 20),
            InputResult::Action(UiAction::PrepareRestoreRemoved { key: "two".into() })
        );
        model.history_input(KeyEvent::from(KeyCode::Char('l')), 20);
        assert_eq!(model.history.selected, 1);
        assert_eq!(model.history.selected_key.as_deref(), Some("two"));
        assert_eq!(list_title(3, 0, 1, false), "removed · 3 · 1 loose");
        assert_eq!(list_title(3, 0, 0, false), "removed · 3");
        assert_eq!(
            list_title(3, 2, 1, false),
            "removed · 3 · 2 blocking · 1 loose"
        );
        assert_eq!(
            list_title(3, 0, 1, true),
            "removed · 1 loose of 3 · l shows all"
        );
    }

    #[test]
    fn long_record_values_wrap_inside_the_value_column() {
        let row = RemovedHistoryRow {
            title: "A removed worktree with a title long enough to wrap".into(),
            branch: "feature/long".into(),
            host: Some("builder".into()),
            hosted_id: wt_core::HostedWorktreeId::parse("C7@builder"),
            work_state: Some("working".into()),
            blocked_on: Some("the staging deploy of the payments service".into()),
            owes: vec![{
                let mut check = crate::OwedView::new(
                    wt_core::OwedKind::Check,
                    wt_core::OwedState::Due,
                    "open the dashboard, load the report, compare totals",
                );
                check.when = "due in staging".into();
                check
            }],
            details: vec!["a note that runs well past the width of the pane".into()],
            ..Default::default()
        };
        let reading = reading(&Board::default(), &row);
        let lines = record_lines(&row, &reading, &RecordFacts::default(), Vec::new(), 30);
        let text = |line: &Line<'_>| -> String {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect()
        };
        let texts: Vec<String> = lines.iter().map(text).collect();
        for line in &texts {
            assert!(line.width() <= 30, "{line:?} overflows the pane");
        }
        let after = |key: &str| {
            let at = texts.iter().position(|line| line.starts_with(key)).unwrap();
            &texts[at + 1]
        };
        assert!(
            texts
                .iter()
                .any(|line| line.starts_with("  owes") && line.contains("check: open")),
            "{texts:?}"
        );
        let next = after("blocked");
        assert!(
            next.starts_with(&" ".repeat(10)) && !next.trim().is_empty(),
            "blocked continues under the keys: {next:?}"
        );
        assert!(texts[1].starts_with("   ") && !texts[1].contains("feature/long"));
        assert!(texts.iter().any(|line| line.ends_with("pane")));
        let host = lines
            .iter()
            .find(|line| text(line).starts_with("host"))
            .unwrap();
        assert_eq!(host.spans[1].style.fg, Some(theme::REMOTE));
    }

    #[test]
    fn history_keys_never_mutate_hidden_live_selection_and_keep_remote_identity() {
        let key = "@remote/builder/same".to_owned();
        let mut model = Model {
            board: Arc::new(Board {
                removed_history: crate::RemovedHistorySnapshot {
                    rows: vec![RemovedHistoryRow {
                        key: key.clone(),
                        slug: "same".into(),
                        branch: "feature/same".into(),
                        ..Default::default()
                    }],
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        model.history.active = true;
        assert_eq!(
            model.history_input(KeyEvent::from(KeyCode::Char('d')), 20),
            InputResult::Unchanged
        );
        assert_eq!(
            model.history_input(KeyEvent::from(KeyCode::Enter), 20),
            InputResult::Action(UiAction::PrepareRestoreRemoved { key: key.clone() })
        );
        assert_eq!(
            model.history_input(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL), 20),
            InputResult::Action(UiAction::ToggleRemovedAutomations {
                key,
                seen: Some(crate::Seen(false)),
            })
        );
        // H opens the removed row's timeline over the history view, and
        // closing it leaves the view open.
        assert_eq!(
            model.input(KeyEvent::from(KeyCode::Char('H')), 20),
            InputResult::Draw
        );
        assert!(matches!(
            &model.interaction,
            crate::model::Interaction::Timeline(view) if view.key == "@remote/builder/same"
        ));
        assert_eq!(
            model.input(KeyEvent::from(KeyCode::Esc), 20),
            InputResult::Draw
        );
        assert!(matches!(model.interaction, crate::model::Interaction::None));
        assert!(model.history.active);
        assert_eq!(
            model.history_input(KeyEvent::from(KeyCode::Esc), 20),
            InputResult::Action(UiAction::SetHistoryActive { active: false })
        );
        assert!(!model.history.active);
    }

    #[test]
    fn a_record_names_its_pr_once_labels_its_note_and_breaks_names_between_words() {
        let row = RemovedHistoryRow {
            title: "Landed work".into(),
            id: wt_core::WorktreeId::parse("B4"),
            slug: "keep-the-transcript-when-transcription-is-turned-off".into(),
            branch: "michael/keep-the-transcript-when-transcription-is-turned-off".into(),
            landed_on: Some(LandingKind::Base),
            git_state: Some("merged".into()),
            pr_state: Some("MERGED".into()),
            pr_url: Some("https://github.com/o/r/pull/4362".into()),
            details: vec!["verified on staging".into()],
            ..Default::default()
        };
        let texts = record(&row, &RecordFacts::default(), 40);
        let has = |line: &str| texts.iter().any(|text| text.trim_end() == line);
        assert!(
            texts
                .iter()
                .any(|text| text.starts_with("Merged into the base.")),
            "{texts:?}"
        );
        assert!(has("pr        #4362 merged"), "{texts:?}");
        assert!(
            !texts.iter().any(|text| text.starts_with("git")),
            "{texts:?}"
        );
        assert!(has("note      verified on staging"), "{texts:?}");
        // A name too long for its row breaks after a hyphen, every
        // character kept.
        for (key, name) in [("slug", &row.slug), ("   ", &row.branch)] {
            let at = texts
                .iter()
                .position(|text| text.starts_with(key) && text.contains("keep"))
                .unwrap();
            let first = texts[at].trim_start_matches(key).trim_start();
            assert!(first.ends_with('-'), "{first:?}");
            let joined: String = texts[at..at + 2]
                .iter()
                .map(|text| text.trim_start_matches(key).trim())
                .collect();
            assert_eq!(&joined, name);
        }
    }

    #[test]
    fn the_record_pane_scrolls_no_further_than_its_last_line() {
        let mut model = Model {
            board: Arc::new(Board {
                removed_history: crate::RemovedHistorySnapshot {
                    rows: vec![RemovedHistoryRow {
                        key: "one".into(),
                        slug: "one".into(),
                        title: "One".into(),
                        details: vec!["word ".repeat(200)],
                        ..Default::default()
                    }],
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        model.history.active = true;
        model.history.scroll = u16::MAX;
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 20)).unwrap();
        terminal
            .draw(|frame| {
                render(
                    frame,
                    &mut model,
                    Rect::new(0, 0, 40, 20),
                    Rect::new(40, 0, 60, 20),
                )
            })
            .unwrap();
        let scroll = model.history.scroll;
        assert!(scroll > 0 && scroll < 100, "{scroll}");
        let buffer = terminal.backend().buffer();
        assert!(
            (1..19).any(|y| buffer[(99, y)].symbol() == "┃"),
            "a thumb on the record pane's border"
        );
    }

    #[test]
    fn a_list_scrolled_while_short_shows_its_top_again_once_it_has_room() {
        let rows = (0..6)
            .map(|index| RemovedHistoryRow {
                key: format!("row-{index}"),
                slug: format!("row-{index}"),
                title: format!("Row {index}"),
                day_label: Some("today".into()),
                ..Default::default()
            })
            .collect();
        let mut model = Model {
            board: Arc::new(Board {
                removed_history: crate::RemovedHistorySnapshot { rows },
                ..Default::default()
            }),
            ..Default::default()
        };
        model.history.active = true;
        model.history.selected = 4;
        let draw = |model: &mut Model, height: u16| {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, height)).unwrap();
            terminal
                .draw(|frame| {
                    render(
                        frame,
                        model,
                        Rect::new(0, 0, 40, height),
                        Rect::new(40, 0, 60, height),
                    )
                })
                .unwrap();
        };
        draw(&mut model, 6);
        assert!(
            model.history.offset > 0,
            "a short pane scrolls to the selection"
        );
        draw(&mut model, 20);
        assert_eq!(model.history.offset, 0);
        assert_eq!(model.history.selected, 4);
    }
}
