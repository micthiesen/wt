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
use unicode_width::UnicodeWidthStr;
use wt_core::WorkState;

use crate::{
    LandingKind,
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
}

/// These operate on the application or an explicit special slot, never on
/// the live row hidden behind the history view.
pub(crate) fn is_global_key(key: KeyEvent) -> bool {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    if control {
        return matches!(key.code, KeyCode::Char('c' | 'r' | 'R' | 'n'))
            || (shift && matches!(key.code, KeyCode::Char('a' | 'A')));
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
        let rows = &self.board.removed_history.rows;
        self.history.selected = self
            .history
            .selected_key
            .as_ref()
            .and_then(|key| rows.iter().position(|row| &row.key == key))
            .unwrap_or(self.history.selected)
            .min(rows.len().saturating_sub(1));
        self.history.selected_key = rows.get(self.history.selected).map(|row| row.key.clone());
    }

    pub(crate) fn history_input(&mut self, key: KeyEvent, height: usize) -> InputResult {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if matches!(key.code, KeyCode::Esc | KeyCode::Char('h')) {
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
        self.reconcile_history();
        let count = self.board.removed_history.rows.len();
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
            self.history.selected_key = self
                .board
                .removed_history
                .rows
                .get(self.history.selected)
                .map(|row| row.key.clone());
            self.history.scroll = 0;
            return InputResult::Draw;
        }
        let Some(row) = self.board.removed_history.rows.get(self.history.selected) else {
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
    let rows = &model.board.removed_history.rows;
    let height = list.height.saturating_sub(2) as usize;
    let width = list.width.saturating_sub(2) as usize;
    if model.history.selected < model.history.offset {
        model.history.offset = model.history.selected;
    }
    while model.history.selected >= model.history.offset
        && visible_row_count(rows, model.history.offset, height, width)
            <= model.history.selected.saturating_sub(model.history.offset)
    {
        model.history.offset = model.history.offset.saturating_add(1);
    }
    let (mut lines, shown) = history_lines(
        rows,
        model.history.offset,
        model.history.selected,
        height,
        width,
    );
    let (total, offset) = (rows.len(), model.history.offset);
    if rows.is_empty() {
        lines = vec![
            Line::default(),
            Line::styled(" No removed worktrees yet.", theme::dim()),
        ];
    }
    frame.render_widget(
        Paragraph::new(lines).block(crate::render::status::pane(
            format!("removed · {}", rows.len()),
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
        .map(|row| {
            let width = inner.width as usize;
            let history = crate::render::timeline::record_block(&model.board, &row.key, width);
            // A blank row opens the record, as one opens the details pane.
            let mut lines = vec![Line::default()];
            lines.extend(record_lines(row, history, width));
            lines
        })
        .unwrap_or_else(|| {
            vec![
                Line::default(),
                Line::from(vec![
                    Span::styled("h", theme::bold(theme::ACCENT)),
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

/// What a removal record says about how the branch ended.
#[derive(Default)]
struct Outcome<'a> {
    work: Option<WorkState>,
    git: Option<&'a str>,
    pr: Option<&'a str>,
}

fn outcome(row: &crate::RemovedHistoryRow) -> Outcome<'_> {
    Outcome {
        work: row.work_state.as_deref().and_then(work_state),
        git: row.git_state.as_deref().map(str::trim),
        pr: row.pr_state.as_deref().map(str::trim),
    }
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

/// Where a removed row stands with what its record still owes: due,
/// waiting, or nothing.
fn owed_standing(owes: &[crate::OwedView]) -> (&'static str, &'static str, Color) {
    if owes.iter().any(|item| item.due()) {
        let overdue = owes.iter().any(|item| item.overdue);
        (
            glyphs::OWED_DUE,
            "due",
            if overdue { theme::ERR } else { theme::WARN },
        )
    } else if owes.is_empty() {
        (glyphs::OWED_DONE, "owes nothing", theme::OK)
    } else {
        (glyphs::OWED_CLOCK, "waiting", theme::FG_MID)
    }
}

/// The row marker, mirroring the live list: proven landings take the
/// release shape in the work-status hue; otherwise the outcome the record
/// captured (merged, closed, dropped, gone, still open), else a dim trash.
pub(crate) fn status_badge(row: &crate::RemovedHistoryRow) -> Badge {
    let outcome = outcome(row);
    // Finished work (verified, dropped) is gray in the list, but a landed
    // removal still reads as landed: keep the ok hue for those.
    let hue = match outcome.work.map(badges::work_state_color) {
        Some(color) if color != theme::FG_DIM => color,
        _ => theme::OK,
    };
    let badge = |glyph, color| Badge { glyph, color };
    match row.landed_on {
        Some(LandingKind::Production) => return badge(glyphs::PRODUCTION, hue),
        Some(LandingKind::Base) => return badge(glyphs::MERGE, hue),
        None => {}
    }
    let is = |value: Option<&str>, expected: &str| {
        value.is_some_and(|value| value.eq_ignore_ascii_case(expected))
    };
    if is(outcome.pr, "merged") || is(outcome.git, "merged") {
        badge(glyphs::MERGE, theme::OK)
    } else if is(outcome.pr, "closed") {
        badge(glyphs::PR_CLOSED, theme::ERR)
    } else if outcome.work == Some(WorkState::Dropped) {
        badge(glyphs::SLASH, theme::FG_DIM)
    } else if is(outcome.git, "gone") {
        badge(glyphs::SLASH, theme::WARN)
    } else if is(outcome.pr, "open") {
        badge(glyphs::PR_OPEN, theme::ACCENT_ALT)
    } else {
        badge(glyphs::TRASH, theme::FG_DIM)
    }
}

fn pr_badge(row: &crate::RemovedHistoryRow) -> Option<Badge> {
    let state = outcome(row).pr.map(str::to_ascii_uppercase);
    let badge = |glyph, color| Some(Badge { glyph, color });
    match state.as_deref() {
        Some("MERGED") => badge(glyphs::PR_MERGED, theme::INFO),
        Some("CLOSED") => badge(glyphs::PR_CLOSED, theme::ERR),
        Some("OPEN") => badge(glyphs::PR_OPEN, theme::ACCENT_ALT),
        _ if row.pr_url.is_some() => badge(glyphs::PR_OPEN, theme::FG_DIM),
        _ => None,
    }
}

fn visible_row_count(
    rows: &[crate::RemovedHistoryRow],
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
    row: &crate::RemovedHistoryRow,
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
    let mut right: Vec<(String, Color)> = Vec::new();
    if row.automations_paused {
        right.push((format!("{} ", glyphs::PAUSE), theme::WARN));
    }
    if let Some(issue) = row.issue_status.as_deref().map(badges::issue_status_badge) {
        right.push((format!("{} ", issue.glyph), issue.color));
    }
    if let Some(pr) = pr_badge(row) {
        right.push((format!("{} ", pr.glyph), pr.color));
    }
    let age = row.age.clone().unwrap_or_default();
    let right_width = right.iter().map(|(text, _)| text.width()).sum::<usize>()
        + if right.is_empty() { 0 } else { 1 }
        + 4;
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
    let budget = width.saturating_sub(2 + 3 + id_cells + host_cells + right_width);
    let label = truncate_end(&row.title, budget);
    let filler = budget.saturating_sub(label.width());
    let marker = status_badge(row);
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
    if !right.is_empty() {
        spans.push(Span::styled(" ", style(theme::FG)));
    }
    for (text, color) in right {
        spans.push(Span::styled(text, style(color)));
    }
    spans.push(Span::styled(format!("{age:>4}"), style(theme::FG_DIM)));
    spans.push(Span::styled(" ", style(theme::FG)));
    Line::from(spans)
}

fn history_lines(
    rows: &[crate::RemovedHistoryRow],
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
            .any(|row| row.id.is_some() || row.hosted_id.is_some());
    let host_column = !ids && rows.iter().any(|row| row.host.is_some());
    let mut previous_day = offset
        .checked_sub(1)
        .and_then(|previous| rows.get(previous))
        .and_then(|row| row.day_label.as_deref());
    for (index, row) in rows.iter().enumerate().skip(offset) {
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
        lines.push(history_row(row, index == selected, ids, host_column, width));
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

/// The removal record: title, branch, when and where, then the captured
/// `Label: value` facts as an aligned key column with the work state in
/// its own color, free-form notes in mid gray, the row's recorded
/// `history` when it has one, and the keys that apply.
/// Every line is wrapped here, values inside their own column, so a long
/// value never continues under the keys and reads as a new row.
fn record_lines(
    row: &crate::RemovedHistoryRow,
    history: Vec<Line<'static>>,
    width: usize,
) -> Vec<Line<'static>> {
    const KEY: usize = 10;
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
    let when = row.day_label.as_deref().unwrap_or(&row.removed_at);
    let mut removed = vec![Span::styled(when.to_owned(), theme::fg(theme::FG))];
    if let Some(age) = &row.age {
        removed.push(Span::styled(format!(" · {age} ago"), theme::dim()));
    }
    spans_field(&mut lines, "removed", removed);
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
    if row.slug != row.title {
        for (index, text) in wrap_name(&row.slug, value_width).into_iter().enumerate() {
            lines.push(Line::from(vec![
                keyed("slug", index),
                Span::styled(text, theme::fg(theme::FG)),
            ]));
        }
    }
    if row.automations_paused {
        field(
            &mut lines,
            "automate",
            &format!("{} paused", glyphs::PAUSE),
            theme::WARN,
        );
    }
    // A landed row stands where what it still owes puts it; the state it
    // asserted before merging is in the history below.
    if row.landed_on.is_some() || !row.owes.is_empty() {
        let (glyph, text, color) = owed_standing(&row.owes);
        field(&mut lines, "work", &format!("{glyph}  {text}"), color);
    } else if let Some(state) = &row.work_state {
        let parsed = work_state(state);
        field(
            &mut lines,
            "work",
            &format!(
                "{}  {state}",
                parsed.map_or(glyphs::DOT_OUTLINE, badges::work_state_glyph)
            ),
            parsed.map_or(theme::FG, badges::work_state_color),
        );
    }
    if let Some(what) = &row.blocked_on {
        field(&mut lines, "blocked", what, theme::WARN);
    }
    for (index, item) in row.owes.iter().enumerate() {
        // The worktree is gone, so closing names it: a due step by its id
        // and a check, due or not, by its stage.
        let target = match item.kind {
            wt_core::OwedKind::Step if item.due() => item.id.clone(),
            wt_core::OwedKind::Check => item.stage.map(|stage| stage.as_str().to_owned()),
            _ => None,
        };
        // A pointer, kept whole: beside the item where it fits, on its own
        // line where only that fits, and left out otherwise.
        let close = target.map(|target| format!("wt done {target} --slug {}", row.slug));
        let what = format!("{} ({})", item.headline, item.when);
        let name = if index == 0 { "owes" } else { "" };
        let color = if item.due() { theme::WARN } else { theme::FG };
        match close {
            Some(close) if what.width() + 3 + close.width() <= value_width => {
                field(&mut lines, name, &format!("{what} · {close}"), color);
            }
            Some(close) if close.width() <= value_width => {
                field(&mut lines, name, &what, color);
                lines.push(Line::from(vec![
                    keyed("", 0),
                    Span::styled(close, theme::dim()),
                ]));
            }
            _ => field(&mut lines, name, &what, color),
        }
    }
    // The words the details pane and the timeline use for a landing.
    if let Some(landed) = row.landed_on {
        field(
            &mut lines,
            "landed",
            match landed {
                crate::LandingKind::Production => "in production",
                crate::LandingKind::Base => "merged",
            },
            theme::OK,
        );
    }
    if let Some(issue) = &row.issue_status {
        field(&mut lines, "issue", issue, theme::FG);
    }
    let pr_state = row.pr_state.as_deref().map(str::to_lowercase);
    // Git saying "merged" beside a landing or a merged PR says it twice.
    let said = row.landed_on.is_some() || pr_state.as_deref() == Some("merged");
    if let Some(git) = &row.git_state
        && !(said && git.eq_ignore_ascii_case("merged"))
    {
        field(&mut lines, "git", git, theme::FG);
    }
    let number = row
        .pr_url
        .as_deref()
        .and_then(|url| url.trim_end_matches('/').rsplit('/').next())
        .filter(|tail| !tail.is_empty() && tail.bytes().all(|byte| byte.is_ascii_digit()));
    let pr = match (number, &pr_state) {
        (Some(number), Some(state)) => Some(format!("#{number} {state}")),
        (Some(number), None) => Some(format!("#{number}")),
        (None, state) => state.clone(),
    };
    if let Some(pr) = pr {
        field(&mut lines, "pr", &pr, theme::FG);
    }
    // The last status note and anything else the host prepared read as
    // prose, apart from the facts above.
    for (index, detail) in row.details.iter().enumerate() {
        if index == 0 {
            lines.push(Line::default());
        }
        field(
            &mut lines,
            if index == 0 { "note" } else { "" },
            detail,
            theme::FG_MID,
        );
    }
    if !history.is_empty() {
        lines.push(Line::default());
        lines.extend(history);
    }
    lines.push(Line::default());
    let mut keys = vec![("enter", "restore")];
    if row.pr_url.is_some() {
        keys.push(("p", "PR"));
    }
    if row.issue_url.is_some() {
        keys.push(("i", "issue"));
    }
    keys.extend([("y", "copy branch"), ("h", "back")]);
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
    use std::sync::Arc;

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
        let (lines, _) = history_lines(&rows, 0, 0, 20, 60);
        let (with, without) = (text(&lines[2]), text(&lines[3]));
        let glyph = status_badge(&rows[0]).glyph;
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
        let record = record_lines(&rows[0], Vec::new(), 60);
        assert_eq!(text(&record[0]), "B4 kept-its-id title");
        let record = record_lines(&rows[1], Vec::new(), 60);
        assert_eq!(text(&record[0]), "before-ids title");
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
        let (lines, _) = history_lines(&rows, 0, 0, 20, 30);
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
    fn removed_rows_use_list_glyphs_day_rules_and_right_aligned_age() {
        let row = |slug: &str, day: &str, details: Vec<&str>| RemovedHistoryRow {
            key: slug.into(),
            slug: slug.into(),
            title: format!("{slug} title"),
            branch: format!("feature/{slug}"),
            day_label: Some(day.into()),
            age: Some("2d".into()),
            details: details.into_iter().map(Into::into).collect(),
            ..Default::default()
        };
        let mut landed = row("landed", "today", vec![]);
        landed.landed_on = Some(LandingKind::Base);
        landed.work_state = Some("ready".into());
        let mut closed = row("closed", "today", vec![]);
        closed.pr_state = Some("CLOSED".into());
        let rows = vec![landed, closed, row("plain", "yesterday", vec![])];
        let (lines, count) = history_lines(&rows, 0, 1, 20, 40);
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
        assert_eq!(lines[1].spans[1].content, glyphs::MERGE);
        assert_eq!(lines[1].spans[1].style.fg, Some(theme::OK));
        assert_eq!(lines[2].spans[1].style.fg, Some(theme::ERR));
        assert_eq!(lines[2].spans[0].style.bg, Some(theme::SELECTED_BG));
        assert!(text(&lines[1]).ends_with("  2d "));
        assert_eq!(text(&lines[1]).width(), 40);
        assert!(lines[3].spans.is_empty(), "blank row between days");
        assert!(text(&lines[4]).contains("yesterday"));
        assert_eq!(lines[5].spans[1].content, glyphs::TRASH);

        let record = record_lines(&rows[0], Vec::new(), 60);
        // Landed with nothing left on its record: that is where it stands,
        // not the state it asserted before merging.
        assert!(!record.iter().any(|line| text(line).contains("ready")));
        let work = record
            .iter()
            .find(|line| text(line).contains("owes nothing"))
            .unwrap();
        assert_eq!(work.spans[1].style.fg, Some(theme::OK));
    }

    #[test]
    fn long_record_values_wrap_inside_the_value_column() {
        let row = RemovedHistoryRow {
            title: "A removed worktree with a title long enough to wrap".into(),
            branch: "feature/long".into(),
            host: Some("builder".into()),
            hosted_id: wt_core::HostedWorktreeId::parse("C7@builder"),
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
        let lines = record_lines(&row, Vec::new(), 30);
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
                .any(|line| line.starts_with("owes") && line.contains("check: open")),
            "{texts:?}"
        );
        for key in ["blocked", "owes"] {
            let next = after(key);
            assert!(
                next.starts_with(&" ".repeat(10)) && !next.trim().is_empty(),
                "{key} continues under the keys: {next:?}"
            );
        }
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
        let text = |line: &Line<'_>| -> String {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect()
        };
        let texts: Vec<String> = record_lines(&row, Vec::new(), 40)
            .iter()
            .map(text)
            .collect();
        let has = |line: &str| texts.iter().any(|text| text.trim_end() == line);
        assert!(has("landed    merged"), "{texts:?}");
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
}
