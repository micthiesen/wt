//! The worktree list (left pane). Rows are grouped under labeled rules with a
//! blank line between groups. Each row reads left to right: stack rail, the
//! status marker, the worktree's ID, the title (with, for a split stack,
//! where its parent went), then the right-aligned badge cluster.

use ratatui::{
    Frame,
    layout::{Margin, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState},
};
use unicode_width::UnicodeWidthStr;

use super::text::truncate_end;
use crate::{
    BoardRow, BoardSection, Model, ReviewRequestRow, badges,
    cleanup::{CleanupMark, CleanupPreview},
    glyphs,
    model::{ListAnchor, VisualItem},
    theme,
};

/// The color of a kept row's title and of its reason in the menu.
pub(crate) fn mark_color(mark: CleanupMark) -> Color {
    match mark {
        CleanupMark::Remove => theme::OK,
        CleanupMark::Held => theme::WARN,
        CleanupMark::Unknown => theme::INFO,
        CleanupMark::Unlanded => theme::FG_DIM,
    }
}

/// Room kept for a split-stack reference, and the label width it must
/// leave behind: identity beats relationship when there is no room for both.
const SECTION_REF_CELLS: usize = 20;
const SECTION_REF_MIN: usize = 10;
const MIN_LABEL_CELLS: usize = 24;
/// Fewest title cells a row in the Landed block keeps beside what it waits
/// for. That label outranks the title, which is cut to fit; only a pane
/// too narrow for both drops it.
const LANDED_TITLE_MIN_CELLS: usize = 8;
/// Between a title and what its row waits for: two cells, so a title that
/// runs up to the label never reads as one phrase with it.
const LABEL_GAP: &str = "  ";
const REF_ARROW: &str = " → ";
/// The deepest rail drawn; a pathological chain cannot eat the title.
const MAX_GUTTER: usize = 3;
/// The ID's cells beyond the marker slot (see [`badges::prefix`]).
/// Narrowest pane that draws the ID column; below it the title keeps
/// the room, and the details pane still names the ID.
pub(super) const NUMBER_MIN_WIDTH: usize = 36;

/// Whether a list pane `width` cells wide inside its border draws the ID
/// column. The history list and the feed ask too, so IDs leave every pane
/// at the same terminal width.
pub(crate) fn shows_ids(width: usize) -> bool {
    width >= NUMBER_MIN_WIDTH
}

/// Whether a pane too narrow for IDs keeps their cells for remote rows.
fn host_column(width: usize, rows: &[BoardRow]) -> bool {
    !shows_ids(width) && rows.iter().any(|row| row.host.is_some())
}

/// What a folded header says about its hidden rows: their own markers,
/// counted, plus the two alarms that live in a row's badge cluster.
#[derive(Default)]
struct FoldSummary {
    markers: Vec<(badges::Badge, usize)>,
    conflicted: usize,
    failing_checks: usize,
}

impl FoldSummary {
    fn of(rows: &[&BoardRow], policy: &crate::DisplayPolicy) -> Self {
        Self {
            markers: badges::marker_tally(rows, policy),
            conflicted: rows
                .iter()
                .filter(|row| badges::shows_conflict(row, policy))
                .count(),
            failing_checks: rows
                .iter()
                .filter(|row| row.pr.as_ref().map(|pr| pr.checks) == Some(crate::CheckState::Fail))
                .count(),
        }
    }
}

/// One drawn line and the cursor stop it represents, if any.
struct ListLine {
    line: Line<'static>,
    item: Option<usize>,
}

pub(crate) fn render(frame: &mut Frame<'_>, model: &mut Model, area: Rect) {
    let block = super::status::pane("worktrees".into(), super::status::LIST, model);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 4 || inner.height == 0 {
        return;
    }
    let lines = build(model, inner.width as usize, inner.height as usize);
    let height = inner.height as usize;
    model.list_height = height;
    model.list_max_offset = lines.len().saturating_sub(height);
    let selected_line = model
        .selected
        .and_then(|selected| lines.iter().position(|line| line.item == Some(selected)));
    // A wheel-scrolled viewport stays put until the cursor moves.
    let follow = if model.list_free_scroll {
        None
    } else {
        selected_line
    };
    let line_of = |item: Option<usize>| {
        item.and_then(|item| lines.iter().position(|line| line.item == Some(item)))
    };
    let mut offset = model.offset;
    // A board that changed on its own is drawn around what the user was
    // looking at: the cursor's line, or the top row of a scrolled viewport.
    if std::mem::take(&mut model.list_reanchor)
        && let Some(anchor) = model.list_anchor.take()
    {
        let line = match &anchor.item {
            None => follow,
            Some(id) => line_of(
                (0..model.item_count())
                    .find(|&position| model.item_id(position).as_ref() == Some(id)),
            ),
        };
        if let Some(line) = line {
            offset = line.saturating_sub(anchor.screen_row);
        }
    }
    offset = scroll_offset(offset, follow, lines.len(), height);
    // An opened section shows as many of its rows as fit below the
    // cursor's usual context, so the next frame has nothing to scroll back.
    if std::mem::take(&mut model.list_reveal)
        && let Some(first) = follow
    {
        let rows = lines[first..]
            .iter()
            .take_while(|line| line.item.is_some())
            .count();
        let top = first.saturating_sub(scroll_margin(height));
        offset = offset.max((first + rows).saturating_sub(height)).min(top);
    }
    model.offset = offset;
    model.list_anchor = match follow {
        Some(line) => (offset..offset + height)
            .contains(&line)
            .then(|| ListAnchor {
                item: None,
                screen_row: line - offset,
            }),
        None => lines
            .iter()
            .enumerate()
            .skip(offset)
            .take(height)
            .find_map(|(line, entry)| {
                Some(ListAnchor {
                    item: Some(model.item_id(entry.item?)?),
                    screen_row: line - offset,
                })
            }),
    };
    let total = lines.len();
    let visible: Vec<_> = lines
        .into_iter()
        .skip(model.offset)
        .take(height)
        .map(|line| line.line)
        .collect();
    frame.render_widget(Paragraph::new(visible), inner);
    if total > height {
        let mut state = ScrollbarState::new(total.saturating_sub(height)).position(model.offset);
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

fn scroll_margin(height: usize) -> usize {
    3.min(height.saturating_sub(1) / 2)
}

/// Keep the selected line in view with three lines of context (vim's
/// scrolloff), and never scroll past the end.
fn scroll_offset(offset: usize, selected: Option<usize>, total: usize, height: usize) -> usize {
    let mut offset = offset;
    if let Some(selected) = selected {
        let margin = scroll_margin(height);
        if selected < offset.saturating_add(margin) {
            offset = selected.saturating_sub(margin);
        } else if selected + margin >= offset.saturating_add(height) {
            offset = (selected + margin + 1).saturating_sub(height);
        }
    }
    offset.min(total.saturating_sub(height))
}

fn build(model: &Model, width: usize, height: usize) -> Vec<ListLine> {
    let board = &model.board;
    let mut lines = Vec::new();
    if model.item_count() == 0 {
        lines.push(blank());
        let message = if super::status::status(model, super::status::LIST).loading
            || matches!(model.source_state, wt_runtime::SourceState::Empty)
        {
            vec![Span::styled(" Loading worktrees…", theme::dim())]
        } else {
            vec![
                Span::styled(" No worktrees. Press ", theme::dim()),
                Span::styled("n", theme::bold(theme::ACCENT)),
                Span::styled(" to create one.", theme::dim()),
            ]
        };
        lines.push(ListLine {
            line: Line::from(message),
            item: None,
        });
        return lines;
    }
    let positions: std::collections::HashMap<VisualItem, usize> = (0..model.item_count())
        .filter_map(|position| model.item(position).map(|item| (item, position)))
        .collect();
    let gutter = board
        .rows
        .iter()
        .map(|row| row.stack_prefix.chars().count())
        .max()
        .unwrap_or(0)
        .min(MAX_GUTTER);
    let context = RowContext {
        model,
        width,
        gutter,
        ids: shows_ids(width) && board.rows.iter().any(|row| row.id.is_some()),
        host_column: host_column(width, &board.rows),
        cleanup: model.cleanup_preview(),
        margin: 1,
        tail: badges::TailColumns::of(&board.rows, &board.display),
    };
    if board.sections.is_empty() {
        lines.push(blank());
        for index in 0..board.rows.len() {
            let item = positions.get(&VisualItem::Row(index)).copied();
            lines.push(context.row(&board.rows[index], item));
        }
        return lines;
    }
    for (index, section) in board.sections.iter().enumerate() {
        context.section(&mut lines, index, section, &positions, true);
    }
    let active_lines = lines.len();
    let mut bottom = Vec::new();
    if !board.review_requests.is_empty() {
        if model.reviews_folded {
            let item = positions.get(&VisualItem::ReviewHeader).copied();
            bottom.push(folded_header(
                "Review requests",
                board.review_requests.len(),
                &FoldSummary::default(),
                item == model.selected && item.is_some(),
                width,
                item,
            ));
        } else {
            bottom.push(divider("Review requests", width));
            for (index, review) in board.review_requests.iter().enumerate() {
                let item = positions.get(&VisualItem::ReviewRequest(index)).copied();
                bottom.push(review_row(
                    review,
                    item.is_some() && item == model.selected,
                    width,
                    item,
                ));
            }
        }
    }
    if !bottom.is_empty() {
        // The requested reviews sit at the bottom of a short list, and
        // simply follow a long one after a one-line gap.
        let spare = height.saturating_sub(active_lines + bottom.len());
        let gap = if active_lines == 0 { 1 } else { spare.max(1) };
        lines.extend((0..gap).map(|_| blank()));
        lines.extend(bottom);
    }
    lines
}

struct RowContext<'a> {
    model: &'a Model,
    width: usize,
    gutter: usize,
    /// Whether rows draw the ID column; a row with no ID leaves it
    /// blank so the titles stay aligned.
    ids: bool,
    /// Without IDs, whether the ID's cells still stand blank for a remote
    /// row's host glyph, which needs a blank on each side to draw full
    /// size; every title then starts in one column.
    host_column: bool,
    cleanup: Option<CleanupPreview<'a>>,
    /// Cells of padding on each side of a row: one in the list, none where
    /// another pane draws the rows inside its own padding.
    margin: usize,
    tail: badges::TailColumns,
}

impl RowContext<'_> {
    fn section(
        &self,
        lines: &mut Vec<ListLine>,
        index: usize,
        section: &BoardSection,
        positions: &std::collections::HashMap<VisualItem, usize>,
        leading_blank: bool,
    ) {
        let rows: Vec<_> = section
            .rows
            .iter()
            .filter_map(|&row| self.model.board.rows.get(row).map(|data| (row, data)))
            .collect();
        if rows.is_empty() && !section.drawn() {
            return;
        }
        if leading_blank {
            lines.push(blank());
        }
        if rows.is_empty() {
            let item = positions.get(&VisualItem::Section(index)).copied();
            // Rows filed here that are drawn in the Landed block: the
            // section is not empty, only shown elsewhere.
            let landed = if section.key.starts_with('\0') {
                0
            } else {
                self.model.board.section_members(&section.key).len()
            };
            let title = if landed == 0 {
                section.title.clone()
            } else {
                format!("{} · {landed} landed, shown below", section.title)
            };
            lines.push(empty_section(
                &title,
                item.is_some() && item == self.model.selected,
                self.width,
                item,
            ));
            return;
        }
        let landed = section.key == crate::LANDED_SECTION;
        let members: Vec<&BoardRow> = rows.iter().map(|(_, row)| *row).collect();
        if section.folded {
            let item = positions.get(&VisualItem::Section(index)).copied();
            let selected = item.is_some() && item == self.model.selected;
            let mut header = if landed {
                folded_landed_header(&section.title, &members, selected, self.width, item)
            } else {
                folded_header(
                    &section.title,
                    rows.len(),
                    &FoldSummary::of(&members, &self.model.board.display),
                    selected,
                    self.width,
                    item,
                )
            };
            // A candidate hidden by a fold must still show.
            if rows
                .iter()
                .any(|(_, row)| self.cleanup_mark(row) == Some(CleanupMark::Remove))
            {
                for span in &mut header.line.spans {
                    span.style = span.style.bg(theme::CLEAN_BG);
                }
            }
            lines.push(header);
            return;
        }
        lines.push(ListLine {
            line: if landed {
                counted_rule(&landed_labels(&section.title, &members), self.width)
            } else {
                rule(&section.title, self.width, false)
            },
            item: None,
        });
        // What the Landed block's rows wait for reads as one column: each
        // row's glyphs take the room the widest group of them needs.
        let landed = landed.then(|| {
            members
                .iter()
                .map(|row| self.cluster_cells(row))
                .max()
                .unwrap_or(0)
        });
        for (row, data) in rows {
            let item = positions.get(&VisualItem::Row(row)).copied();
            lines.push(self.row_in(data, item, landed));
        }
    }

    fn cleanup_mark(&self, row: &BoardRow) -> Option<CleanupMark> {
        self.cleanup.as_ref()?.mark(&self.model.board, row)
    }

    fn row(&self, row: &BoardRow, item: Option<usize>) -> ListLine {
        self.row_in(row, item, None)
    }

    /// The cells a row's right-hand glyphs take, a pending mark included,
    /// with its PR and checks in the list's columns.
    fn cluster_cells(&self, row: &BoardRow) -> usize {
        let pending =
            super::status::pending_glyph(&super::status::row_pending(self.model, &row.key));
        badges::cluster_width(
            &self
                .tail
                .align(&badges::cluster(row, &self.model.board.display)),
        ) + if pending.is_some() { 3 } else { 0 }
    }

    /// `landed`: the row is drawn in the Landed block, where it says on the
    /// right what it waits for next, beside glyphs given this many cells.
    fn row_in(&self, row: &BoardRow, item: Option<usize>, landed: Option<usize>) -> ListLine {
        let selected = item.is_some() && item == self.model.selected;
        let policy = &self.model.board.display;
        let mark = self.cleanup_mark(row);
        let background = if mark == Some(CleanupMark::Remove) {
            Some(theme::CLEAN_BG)
        } else {
            selected.then_some(theme::SELECTED_BG)
        };
        let style = |color: Color| {
            let style = Style::new().fg(color);
            background.map_or(style, |bg| style.bg(bg))
        };
        let pending =
            super::status::pending_glyph(&super::status::row_pending(self.model, &row.key));
        let pending_width = if pending.is_some() { 3 } else { 0 };
        let remote = row.host.is_some();
        let id_cells = if self.ids || self.host_column {
            badges::ID_CELLS
        } else {
            0
        };
        // The padding on each side, the rail gutter, the three-cell marker
        // slot and the ID column (a remote row's host glyph without IDs).
        let fixed = 2 * self.margin + self.gutter + badges::MARKER_CELLS + id_cells + pending_width;
        let waits = landed
            .is_some()
            .then(|| waits_for(row, &self.model.board))
            .flatten();
        let waits_cells = waits
            .as_ref()
            .map_or(0, |(text, _)| text.width() + LABEL_GAP.len());
        // The PR and checks columns line up only from room the row has
        // spare: lining up never cuts a title.
        let compact = badges::cluster(row, policy);
        let aligned = self.tail.align(&compact);
        let title_cells = row.title.width()
            + row
                .split_parent_section
                .as_ref()
                .map_or(0, |section| REF_ARROW.width() + section.width());
        let cluster = if landed.is_some()
            || fixed + waits_cells + title_cells + badges::cluster_width(&aligned) <= self.width
        {
            aligned
        } else {
            compact
        };
        let cluster_width = badges::cluster_width(&cluster) + pending_width;
        let column_pad = landed.map_or(0, |cells| cells.saturating_sub(cluster_width));
        let budget = self
            .width
            .saturating_sub(fixed - pending_width + cluster_width + column_pad);
        let waits = waits
            .filter(|(text, _)| budget >= text.width() + LABEL_GAP.len() + LANDED_TITLE_MIN_CELLS);
        let budget = budget.saturating_sub(
            waits
                .as_ref()
                .map_or(0, |(text, _)| text.width() + LABEL_GAP.len()),
        );
        let reference_room =
            SECTION_REF_CELLS.min(budget.saturating_sub(MIN_LABEL_CELLS + REF_ARROW.width() + 1));
        let reference = row
            .split_parent_section
            .as_deref()
            .filter(|_| reference_room >= SECTION_REF_MIN)
            .map(|section| format!("{REF_ARROW}{}", truncate_end(section, reference_room)))
            .unwrap_or_default();
        let label_room = budget.saturating_sub(reference.width());
        let label = truncate_end(&row.title, label_room);
        let filler = budget.saturating_sub(label.width() + reference.width());

        let pad = " ".repeat(self.margin);
        let mut spans = vec![Span::styled(pad.clone(), style(theme::FG))];
        if self.gutter > 0 {
            spans.push(Span::styled(
                rail(&row.stack_prefix, self.gutter),
                style(theme::lane_color(row.stack_lane)),
            ));
        }
        let marker = badges::marker(row, policy);
        if remote {
            // A remote row has no ID: its host glyph takes the ID's cells
            // (kept for it without IDs too, see `host_column`), so its
            // title starts where every other title does.
            spans.push(Span::styled(
                format!("{} ", marker.glyph),
                style(marker.color),
            ));
            spans.push(Span::styled(
                format!("{}  ", badges::REMOTE_HOST.glyph),
                style(if being_removed(row) {
                    theme::FG_DIM
                } else {
                    badges::REMOTE_HOST.color
                }),
            ));
        } else {
            spans.extend(badges::prefix(
                marker.glyph,
                style(marker.color),
                row.id,
                self.ids,
                style(theme::FG_DIM),
            ));
            if self.host_column {
                spans.push(Span::styled(" ".repeat(badges::ID_CELLS), style(theme::FG)));
            }
        }
        let mut title_style = style(if selected {
            theme::FG_BRIGHT
        } else {
            theme::FG
        });
        if being_removed(row) {
            title_style = title_style
                .fg(theme::FG_DIM)
                .add_modifier(Modifier::CROSSED_OUT);
        } else if mark == Some(CleanupMark::Remove) {
            title_style = title_style
                .fg(theme::FG_BRIGHT)
                .add_modifier(Modifier::BOLD);
        } else if selected {
            title_style = title_style.add_modifier(Modifier::BOLD);
        }
        let title_span = spans.len();
        spans.push(Span::styled(label, title_style));
        if !reference.is_empty() {
            spans.push(Span::styled(reference, style(theme::FG_DIM)));
        }
        spans.push(Span::styled(" ".repeat(filler), style(theme::FG)));
        if let Some((text, color)) = waits {
            spans.push(Span::styled(format!("{LABEL_GAP}{text}"), style(color)));
        }
        if column_pad > 0 {
            spans.push(Span::styled(" ".repeat(column_pad), style(theme::FG)));
        }
        if let Some((glyph, color)) = pending {
            spans.push(Span::styled(format!(" {glyph} "), style(color)));
        }
        spans.extend(badges::cluster_spans(&cluster, background));
        spans.push(Span::styled(pad, style(theme::FG)));
        // Kept rows recede so candidates carry the color; the title alone
        // says why a row stays.
        if let Some(mark) = mark.filter(|mark| *mark != CleanupMark::Remove) {
            for (index, span) in spans.iter_mut().enumerate() {
                let color = if index == title_span {
                    mark_color(mark)
                } else {
                    theme::FG_DIM
                };
                span.style = span.style.fg(color);
            }
        }
        ListLine {
            line: Line::from(spans),
            item,
        }
    }
}

/// The Landed block's rows exactly as the list draws them (prefix, title,
/// what each waits for, glyphs), for the block's details pane: the list's
/// own row code, without its padding, rails or cursor, at `width`.
pub(crate) fn landed_row_lines(
    model: &Model,
    rows: &[&BoardRow],
    width: usize,
) -> Vec<Line<'static>> {
    let context = RowContext {
        model,
        width,
        gutter: 0,
        ids: shows_ids(width) && model.board.rows.iter().any(|row| row.id.is_some()),
        host_column: host_column(width, &model.board.rows),
        cleanup: model.cleanup_preview(),
        margin: 0,
        tail: badges::TailColumns::of(&model.board.rows, &model.board.display),
    };
    let cells = rows
        .iter()
        .map(|row| context.cluster_cells(row))
        .max()
        .unwrap_or(0);
    rows.iter()
        .map(|row| context.row_in(row, None, Some(cells)).line)
        .collect()
}

/// What a row in the Landed block waits for next, from the block
/// `wt owed --all` lists it under: `due staging`, `production`, a time in
/// the controller's clock (`10:32PM`, `Fri 06:12PM`), `other work`, `done`.
pub(crate) fn waits_for(row: &BoardRow, board: &crate::Board) -> Option<(String, Color)> {
    use crate::OwedBlock;
    // A row on its way out waits for nothing; it says that instead.
    if row
        .removal
        .as_ref()
        .is_some_and(|removal| removal.error.is_some())
    {
        return Some(("removal failed".to_owned(), theme::ERR));
    }
    // Before the worker has recorded the removal the label is the optimistic
    // one ("checking removal").
    if let Some(busy) = row.busy.as_ref().filter(|busy| busy.op == "remove") {
        return Some((busy.label.clone(), theme::FG_DIM));
    }
    if row.removal.is_some() {
        return Some(("removing".to_owned(), theme::FG_DIM));
    }
    let block = row.owed_block?;
    // A person is asked: that is what the row waits for, whatever it owes.
    if let Some(need @ badges::LandedNeed::Human) = badges::LandedNeed::of(row) {
        return Some((
            wt_core::WorkState::NeedsHuman.as_str().to_owned(),
            need.color(),
        ));
    }
    // The list is ordered most urgent first: due checks by stage, then due
    // steps.
    let due_stage = row.owes.iter().find(|item| item.due()).and_then(|item| {
        (item.kind == wt_core::OwedKind::Check)
            .then_some(item.stage)
            .flatten()
    });
    let at = row
        .owes
        .iter()
        .filter_map(|item| item.next_at_ms)
        .min()
        .and_then(|at_ms| board.history_times.get(&at_ms))
        .map(|stamp| stamp.terse.as_str());
    let color = match block {
        OwedBlock::Due if row.owes.iter().any(|item| item.overdue) => theme::ERR,
        OwedBlock::Due => theme::WARN,
        _ => theme::FG_DIM,
    };
    Some((block.waits_for(due_stage, at), color))
}

/// The row is being removed, or its removal failed: it stays where it is
/// drawn and its title is crossed out.
pub(crate) fn being_removed(row: &BoardRow) -> bool {
    row.removal.is_some() || row.busy.as_ref().is_some_and(|busy| busy.op == "remove")
}

/// How many rows of the Landed block ask for a person, have something due,
/// wait, and are done. A row that asks for a person is counted there alone,
/// whatever it owes. The header and the block's details pane both count
/// from here.
pub(crate) fn landed_counts(rows: &[&BoardRow]) -> [usize; 4] {
    use crate::OwedBlock;
    let mut counts = [0; 4];
    for row in rows {
        if being_removed(row) {
            continue;
        }
        let Some(block) = row.owed_block else {
            continue;
        };
        let kind = if badges::LandedNeed::of(row) == Some(badges::LandedNeed::Human) {
            0
        } else {
            match block {
                OwedBlock::Due => 1,
                OwedBlock::Done => 3,
                _ => 2,
            }
        };
        counts[kind] += 1;
    }
    counts
}

/// One form of the Landed header: its pieces and their colours.
type LandedLabel = Vec<(String, Color)>;

fn label_width(label: &LandedLabel) -> usize {
    label.iter().map(|(text, _)| text.width()).sum()
}

/// `label` cut to `room` cells, each piece keeping its colour.
fn cut_label(label: &LandedLabel, room: usize) -> LandedLabel {
    let text: String = label.iter().map(|(text, _)| text.as_str()).collect();
    let mut left = truncate_end(&text, room);
    let mut cut = LandedLabel::new();
    for (piece, color) in label {
        if left.is_empty() {
            break;
        }
        let taken = if left.starts_with(piece.as_str()) {
            piece.clone()
        } else {
            std::mem::take(&mut left)
        };
        left = left.strip_prefix(taken.as_str()).unwrap_or("").to_owned();
        cut.push((taken, *color));
    }
    cut
}

/// The counts as coloured pieces. Only `N needs you` and `N due` are
/// loud, in the colour their rows' own labels take; the rest stay as quiet
/// as theirs.
fn landed_count_label(rows: &[&BoardRow], short: bool) -> LandedLabel {
    landed_count_pieces(rows, short, 4)
}

/// [`landed_count_label`] with only its first `kinds` counts (needs you,
/// due, waiting, done), so a narrow header drops the quietest whole.
fn landed_count_pieces(rows: &[&BoardRow], short: bool, kinds: usize) -> LandedLabel {
    let due = if rows
        .iter()
        .any(|row| row.owes.iter().any(|item| item.overdue))
    {
        theme::ERR
    } else {
        theme::WARN
    };
    let waiting = if short { "wait" } else { "waiting" };
    let mut label = LandedLabel::new();
    for (count, (word, color)) in landed_counts(rows)
        .into_iter()
        .zip([
            ("", badges::LandedNeed::Human.color()),
            ("due", due),
            (waiting, theme::FG_DIM),
            ("done", theme::FG_DIM),
        ])
        .take(kinds)
    {
        if count == 0 {
            continue;
        }
        if !label.is_empty() {
            label.push((" · ".to_owned(), theme::FG_DIM));
        }
        let word = match (word, short) {
            ("", true) => "human",
            ("", false) => badges::needs_you(count),
            (word, _) => word,
        };
        label.push((format!("{count} {word}"), color));
    }
    label
}

/// The open Landed header from the fullest form to the shortest:
/// `Landed · 1 needs you · 3 due · 24 waiting · 2 done`, the same with
/// `human` and `wait`, then without `done`, then without the waiting
/// count. It drops a whole count before it gives up its rule or its name,
/// and those before it cuts a word.
fn landed_labels(title: &str, rows: &[&BoardRow]) -> Vec<LandedLabel> {
    let named = |counts: LandedLabel| {
        let mut label = vec![(title.to_owned(), theme::FG_DIM)];
        if !counts.is_empty() {
            label.push((" · ".to_owned(), theme::FG_DIM));
            label.extend(counts);
        }
        label
    };
    let mut labels = vec![named(landed_count_pieces(rows, false, 4))];
    for kinds in [4, 3, 2] {
        // A form that dropped every count says nothing: the last form with
        // counts stays the shortest, given up rule first, never counts.
        let counts = landed_count_pieces(rows, true, kinds);
        if counts.is_empty() && !landed_count_pieces(rows, true, 4).is_empty() {
            break;
        }
        let label = named(counts);
        if !labels.contains(&label) {
            labels.push(label);
        }
    }
    labels
}

/// The rail in the shared gutter: its trailing (deepest) columns when it
/// is wider, and when narrower a branch carried on to the marker, so every
/// connector meets its row.
fn rail(prefix: &str, gutter: usize) -> String {
    let chars: Vec<char> = prefix.chars().collect();
    let mut rail: String = chars[chars.len().saturating_sub(gutter)..].iter().collect();
    let fill = if matches!(chars.last(), Some('┌' | '├' | '└')) {
        "─"
    } else {
        " "
    };
    rail.push_str(&fill.repeat(gutter.saturating_sub(rail.chars().count())));
    rail
}

fn blank() -> ListLine {
    ListLine {
        line: Line::default(),
        item: None,
    }
}

/// `── Label ──────`: a quiet rule with a dim label, or under the cursor
/// the selection fill with a bright bold label.
fn rule(label: &str, width: usize, selected: bool) -> Line<'static> {
    // One cell of margin on each side, as a row has: the rule ends in the
    // column a row's label or right-hand glyph does.
    let inner = width.saturating_sub(2);
    // A cut label keeps the space before the dashes that follow it.
    let label = format!(" {} ", truncate_end(label, inner.saturating_sub(6)));
    let trail = inner.saturating_sub(2 + label.width());
    let fill = |style: Style| {
        if selected {
            style.bg(theme::SELECTED_BG)
        } else {
            style
        }
    };
    let dashes = fill(theme::fg(theme::BORDER_DIM));
    let label_style = if selected {
        theme::bold(theme::FG_BRIGHT)
    } else {
        theme::dim()
    };
    Line::from(vec![
        Span::styled(" ", fill(Style::new())),
        Span::styled("──", dashes),
        Span::styled(label, fill(label_style)),
        Span::styled("─".repeat(trail), dashes),
        Span::styled(" ", fill(Style::new())),
    ])
}

/// A rule whose label must not be cut: `labels` from the fullest form to
/// the shortest. Each is tried with the whole rule, then with one leading
/// dash, then with none, before the next shorter one. Only a pane narrower
/// than the shortest form cuts it.
fn counted_rule(labels: &[LandedLabel], width: usize) -> Line<'static> {
    let body = width.saturating_sub(2);
    let dashes = theme::fg(theme::BORDER_DIM);
    let line = |lead: usize, pad: (&str, &str), label: &LandedLabel, trail: usize| {
        let mut spans = vec![
            Span::raw(" "),
            Span::styled("─".repeat(lead), dashes),
            Span::raw(pad.0.to_owned()),
        ];
        spans.extend(
            label
                .iter()
                .map(|(text, color)| Span::styled(text.clone(), theme::fg(*color))),
        );
        spans.push(Span::raw(pad.1.to_owned()));
        spans.push(Span::styled("─".repeat(trail), dashes));
        Line::from(spans)
    };
    for label in labels {
        let cells = label_width(label);
        if cells + 4 <= body {
            return line(2, (" ", " "), label, body - cells - 4);
        }
    }
    let shortest = labels.last().cloned().unwrap_or_default();
    let cells = label_width(&shortest);
    if cells + 2 <= body {
        return line(1, (" ", ""), &shortest, 0);
    }
    if cells <= body {
        return line(0, ("", ""), &shortest, 0);
    }
    line(0, ("", ""), &cut_label(&shortest, body), 0)
}

fn divider(label: &str, width: usize) -> ListLine {
    ListLine {
        line: rule(label, width, false),
        item: None,
    }
}

/// A named section with no rows: its rule alone, which is also its one
/// cursor stop, so it can be renamed, deleted, moved, or filled.
fn empty_section(label: &str, selected: bool, width: usize, item: Option<usize>) -> ListLine {
    ListLine {
        line: rule(label, width, selected),
        item,
    }
}

/// A folded group collapsed to one stop: a `[×NN]` count chip, the label,
/// and on the right the hidden rows' markers, counted, so folding a section
/// never hides that something inside needs attention.
fn folded_header(
    label: &str,
    count: usize,
    fold: &FoldSummary,
    selected: bool,
    width: usize,
    item: Option<usize>,
) -> ListLine {
    let background = selected.then_some(theme::SELECTED_BG);
    let style = |color: Color| {
        let style = Style::new().fg(color);
        background.map_or(style, |bg| style.bg(bg))
    };
    let modifier = if selected {
        Modifier::BOLD
    } else {
        Modifier::empty()
    };
    let chip = format!("[×{count:02}] ");
    let mut states: Vec<Span<'static>> = fold
        .markers
        .iter()
        .map(|(badge, count)| Span::styled(format!("{} {count} ", badge.glyph), style(badge.color)))
        .collect();
    let mut alarms: Vec<Span<'static>> = Vec::new();
    if fold.conflicted > 0 {
        alarms.push(Span::styled(
            format!("{} {} ", glyphs::CONFLICT, fold.conflicted),
            style(theme::ERR),
        ));
    }
    if fold.failing_checks > 0 {
        alarms.push(Span::styled(
            format!("{} {} ", glyphs::CHECK_FAIL, fold.failing_checks),
            style(theme::ERR),
        ));
    }
    // The name wins over the counts: the least urgent state counts go first
    // when the name would otherwise be cut; alarms always stay.
    let cells =
        |spans: &[Span<'static>]| spans.iter().map(|span| span.content.width()).sum::<usize>();
    while !states.is_empty()
        && width.saturating_sub(2 + chip.width() + cells(&states) + cells(&alarms)) < label.width()
    {
        states.pop();
    }
    let mut right = states;
    right.extend(alarms);
    // The last count ends in the column a row's label does, not a cell
    // short of it.
    if let Some(last) = right.last_mut() {
        last.content = last.content.trim_end().to_owned().into();
    }
    let right_width: usize = right.iter().map(|span| span.content.width()).sum();
    let room = width.saturating_sub(2 + chip.width() + right_width);
    let label = truncate_end(label, room);
    let filler = room.saturating_sub(label.width());
    let mut spans = vec![
        Span::styled(" ", style(theme::FG)),
        Span::styled(chip, style(theme::ACCENT).add_modifier(modifier)),
        Span::styled(
            label,
            style(if selected {
                theme::FG_BRIGHT
            } else {
                theme::FG_DIM
            })
            .add_modifier(modifier),
        ),
        Span::styled(" ".repeat(filler), style(theme::FG)),
    ];
    spans.extend(right);
    spans.push(Span::styled(" ", style(theme::FG)));
    ListLine {
        line: Line::from(spans),
        item,
    }
}

/// The folded Landed block: the count chip, its name, and on the right
/// the same counts its open header carries. Its rows' markers say only what
/// the counts already do, so it shows no marker tally. The name goes before
/// a count is cut.
fn folded_landed_header(
    title: &str,
    rows: &[&BoardRow],
    selected: bool,
    width: usize,
    item: Option<usize>,
) -> ListLine {
    let background = selected.then_some(theme::SELECTED_BG);
    let style = |color: Color| {
        let style = Style::new().fg(color);
        background.map_or(style, |bg| style.bg(bg))
    };
    let modifier = if selected {
        Modifier::BOLD
    } else {
        Modifier::empty()
    };
    let chip = format!("[×{:02}] ", rows.len());
    let room = width.saturating_sub(2 + chip.width());
    let name_cells = title.width();
    let (named, counts) = [false, true]
        .into_iter()
        .map(|short| landed_count_label(rows, short))
        .find(|counts| counts.is_empty() || name_cells + 2 + label_width(counts) <= room)
        .map_or_else(
            || (false, landed_count_label(rows, true)),
            |counts| (true, counts),
        );
    let mut spans = vec![
        Span::styled(" ", style(theme::FG)),
        Span::styled(chip, style(theme::ACCENT).add_modifier(modifier)),
    ];
    let count_spans = |spans: &mut Vec<Span<'static>>| {
        spans.extend(
            counts
                .iter()
                .map(|(text, color)| Span::styled(text.clone(), style(*color))),
        );
    };
    if named {
        let name = truncate_end(title, room);
        let filler = room.saturating_sub(name.width() + label_width(&counts));
        spans.push(Span::styled(
            name,
            style(if selected {
                theme::FG_BRIGHT
            } else {
                theme::FG_DIM
            })
            .add_modifier(modifier),
        ));
        spans.push(Span::styled(" ".repeat(filler), style(theme::FG)));
        count_spans(&mut spans);
    } else {
        let cells = label_width(&counts);
        if cells <= room {
            count_spans(&mut spans);
            spans.push(Span::styled(" ".repeat(room - cells), style(theme::FG)));
        } else {
            spans.extend(
                cut_label(&counts, room)
                    .into_iter()
                    .map(|(text, color)| Span::styled(text, style(color))),
            );
        }
    }
    spans.push(Span::styled(" ", style(theme::FG)));
    ListLine {
        line: Line::from(spans),
        item,
    }
}

/// A PR someone asked the user to review: its PR glyph and title, with the
/// CI glyph on the right when checks are reporting.
fn review_row(
    review: &ReviewRequestRow,
    selected: bool,
    width: usize,
    item: Option<usize>,
) -> ListLine {
    let background = selected.then_some(theme::SELECTED_BG);
    let style = |color: Color| {
        let style = Style::new().fg(color);
        background.map_or(style, |bg| style.bg(bg))
    };
    let (glyph, color) = if review.draft {
        (glyphs::PR_DRAFT, theme::FG_DIM)
    } else {
        (glyphs::PR_OPEN, theme::ACCENT_ALT)
    };
    let check = badges::check_badge(review.checks);
    let right = if check.is_some() { 4 } else { 0 };
    let room = width.saturating_sub(2 + 3 + right);
    let mut title = review.title.clone();
    if let Some(first) = title.get(..1) {
        title = first.to_uppercase() + &title[1..];
    }
    let label = truncate_end(&title, room);
    let filler = room.saturating_sub(label.width());
    let mut title_style = style(if selected {
        theme::FG_BRIGHT
    } else {
        theme::FG
    });
    if selected {
        title_style = title_style.add_modifier(Modifier::BOLD);
    }
    let mut spans = vec![
        Span::styled(" ", style(theme::FG)),
        Span::styled(format!("{glyph}  "), style(color)),
        Span::styled(label, title_style),
        Span::styled(" ".repeat(filler), style(theme::FG)),
    ];
    if let Some(check) = check {
        spans.push(Span::styled("  ", style(theme::FG)));
        spans.push(Span::styled(
            format!("{} ", check.glyph),
            style(check.color),
        ));
    }
    spans.push(Span::styled(" ", style(theme::FG)));
    ListLine {
        line: Line::from(spans),
        item,
    }
}

#[cfg(test)]
mod scroll_tests;

#[cfg(test)]
mod dense_dump;

#[cfg(test)]
mod tests {
    use super::*;

    /// A folded header counts the red conflict glyph exactly where its rows
    /// wear it: a branch that will not rebase cleanly. A rebase in progress
    /// wears the restack glyph and is not counted as one.
    #[test]
    fn a_folded_header_counts_the_conflicts_its_rows_show() {
        let policy = crate::DisplayPolicy::default();
        let mut wont_rebase = BoardRow::default();
        wont_rebase.git.base_conflicts = Some(vec!["notes.md".into()]);
        let mut mid_rebase = BoardRow::default();
        mid_rebase.git.conflict_files = vec!["notes.md".into()];
        let rows = [&wont_rebase, &mid_rebase, &wont_rebase];
        assert_eq!(FoldSummary::of(&rows, &policy).conflicted, 2);
        for row in rows {
            assert_eq!(
                badges::shows_conflict(row, &policy),
                badges::cluster_spans(&badges::cluster(row, &policy), None)
                    .iter()
                    .any(|span| span.content.contains(glyphs::CONFLICT))
            );
        }
    }

    #[test]
    fn an_empty_named_section_is_one_selectable_rule() {
        let model = Model::default();
        let context = RowContext {
            model: &model,
            width: 60,
            gutter: 0,
            ids: false,
            host_column: false,
            cleanup: None,
            margin: 1,
            tail: Default::default(),
        };
        let text = |line: &ListLine| {
            line.line
                .spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        };
        let positions = std::collections::HashMap::from([(VisualItem::Section(0), 0)]);
        let named = BoardSection {
            key: "Later".into(),
            title: "Later".into(),
            ..Default::default()
        };
        let mut lines = Vec::new();
        context.section(&mut lines, 0, &named, &positions, false);
        assert_eq!(lines.len(), 1);
        assert!(text(&lines[0]).contains("── Later ─"));
        assert_eq!(lines[0].item, Some(0));
        assert!(
            lines[0]
                .line
                .spans
                .iter()
                .all(|span| span.style.bg.is_none())
        );
        let selected = empty_section("Later", true, 60, Some(0));
        assert_eq!(text(&selected), text(&lines[0]));
        for span in &selected.line.spans {
            assert_eq!(span.style.bg, Some(theme::SELECTED_BG), "{span:?}");
            let label = span.content.contains("Later");
            assert_eq!(
                span.style.fg == Some(theme::FG_BRIGHT)
                    && span.style.add_modifier.contains(Modifier::BOLD),
                label,
                "{span:?}"
            );
        }
        // Rows filed in it that are drawn in a derived
        // block: the header says they are there.
        let mut filed = Model::default();
        std::sync::Arc::make_mut(&mut filed.board).rows = vec![
            BoardRow {
                key: "one".into(),
                filed_in: Some("Later".into()),
                ..Default::default()
            },
            BoardRow {
                key: "two".into(),
                filed_in: Some("Elsewhere".into()),
                ..Default::default()
            },
        ];
        let context = RowContext {
            model: &filed,
            width: 60,
            gutter: 0,
            ids: false,
            host_column: false,
            cleanup: None,
            margin: 1,
            tail: Default::default(),
        };
        let mut lines = Vec::new();
        context.section(&mut lines, 0, &named, &positions, false);
        assert!(
            text(&lines[0]).contains("── Later · 1 landed, shown below ─"),
            "{}",
            text(&lines[0])
        );
        let context = RowContext {
            model: &model,
            width: 60,
            gutter: 0,
            ids: false,
            host_column: false,
            cleanup: None,
            margin: 1,
            tail: Default::default(),
        };
        // A derived group without rows (the Inbox) is not drawn.
        let inbox = BoardSection {
            key: "\0inbox".into(),
            title: "Inbox".into(),
            ..Default::default()
        };
        let mut lines = Vec::new();
        context.section(&mut lines, 0, &inbox, &positions, false);
        assert!(lines.is_empty());
    }

    #[test]
    fn pending_removal_title_is_dim_and_struck_through_even_when_selected() {
        let model = Model::default();
        let context = RowContext {
            model: &model,
            width: 60,
            gutter: 0,
            ids: false,
            host_column: false,
            cleanup: None,
            margin: 1,
            tail: Default::default(),
        };
        let mut row = BoardRow {
            title: "Pending deletion".into(),
            busy: Some(crate::BusyView {
                op: "remove".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        for selection in [None, Some(0)] {
            let rendered = context.row(&row, selection);
            let title = rendered
                .line
                .spans
                .iter()
                .find(|span| span.content == "Pending deletion")
                .unwrap();
            assert_eq!(title.style.fg, Some(theme::FG_DIM));
            assert!(title.style.add_modifier.contains(Modifier::CROSSED_OUT));
        }
        row.busy = None;
        let rendered = context.row(&row, None);
        assert!(
            rendered
                .line
                .spans
                .iter()
                .all(|span| !span.style.add_modifier.contains(Modifier::CROSSED_OUT))
        );
    }

    #[test]
    fn initializing_rows_wear_the_hourglass_marker_until_ready() {
        let model = Model::default();
        let context = RowContext {
            model: &model,
            width: 60,
            gutter: 0,
            ids: false,
            host_column: false,
            cleanup: None,
            margin: 1,
            tail: Default::default(),
        };
        let marker = |row: &BoardRow| context.row(row, None).line.spans[1].clone();
        let creating = BoardRow {
            title: "New task".into(),
            pending_creation: true,
            busy: Some(crate::BusyView {
                op: "create".into(),
                label: "creating".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut installing = BoardRow {
            title: "New task".into(),
            installing: true,
            ..Default::default()
        };
        for row in [&creating, &installing] {
            let span = marker(row);
            assert_eq!(span.content, crate::glyphs::HOURGLASS);
            assert_eq!(span.style.fg, Some(theme::WARN));
        }
        // Ready for a session: the ordinary work marker returns.
        installing.installing = false;
        let span = marker(&installing);
        assert_eq!(span.content, crate::glyphs::DOT_OUTLINE);
        assert_eq!(span.style.fg, Some(theme::FG_DIM));
    }

    #[test]
    fn scrolloff_keeps_context_and_clamps_to_the_end() {
        assert_eq!(scroll_offset(0, Some(2), 40, 10), 0);
        assert_eq!(scroll_offset(0, Some(8), 40, 10), 2);
        assert_eq!(scroll_offset(20, Some(21), 40, 10), 18);
        assert_eq!(scroll_offset(35, None, 40, 10), 30);
    }

    #[test]
    fn the_open_cleanup_menu_fills_candidates_and_colors_kept_rows_by_reason() {
        let landed = |key: &str| BoardRow {
            key: key.into(),
            slug: key.into(),
            title: key.into(),
            path: format!("/worktrees/{key}"),
            git: crate::GitPresentation {
                head_sha: Some("head".into()),
                landed_on: Some(crate::LandingKind::Base),
                tracked_changes: Some(0),
                untracked_files: Some(0),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut dirty = landed("dirty");
        dirty.git.untracked_files = Some(1);
        let mut unlanded = landed("unlanded");
        unlanded.git.landed_on = None;
        // Dropped work that never landed is kept for a reason worth showing;
        // work that is simply unfinished is none of the menu's business.
        let mut dropped = landed("dropped");
        dropped.git.landed_on = None;
        dropped.work = Some(crate::WorkPresentation {
            effective_state: Some(wt_core::WorkState::Dropped),
            ..Default::default()
        });
        let board = crate::cleanup::sessions_read(crate::Board {
            rows: vec![landed("done"), dirty, unlanded, dropped],
            ..Default::default()
        });
        let model = Model {
            board: board.clone().into(),
            ..Default::default()
        };
        let preview = CleanupPreview::new(["done"]);
        let context = RowContext {
            model: &model,
            width: 60,
            gutter: 0,
            ids: false,
            host_column: false,
            cleanup: Some(preview),
            margin: 1,
            tail: Default::default(),
        };
        let title = |row: usize| {
            let line = context.row(&board.rows[row], None).line;
            let name = board.rows[row].title.as_str();
            let span = line.spans.iter().find(|span| span.content.contains(name));
            (line.clone(), span.unwrap().style)
        };
        let (done, style) = title(0);
        assert!(
            done.spans
                .iter()
                .all(|span| span.style.bg == Some(theme::CLEAN_BG))
        );
        assert_eq!(style.fg, Some(theme::FG_BRIGHT));
        let (held, style) = title(1);
        assert_eq!(style.fg, Some(theme::WARN));
        assert!(held.spans.iter().all(|span| span.style.bg.is_none()));
        // It will never land, so removing it is the person's move.
        assert_eq!(title(3).1.fg, Some(theme::WARN));
        // Left out of the menu, so drawn as it is with no menu open.
        let plain = RowContext {
            model: &model,
            width: 60,
            gutter: 0,
            ids: false,
            host_column: false,
            cleanup: None,
            margin: 1,
            tail: Default::default(),
        };
        assert_eq!(
            context.row(&board.rows[2], None).line,
            plain.row(&board.rows[2], None).line
        );
    }

    /// A row being removed, or whose removal failed, stays where it was drawn
    /// in its section, crossed out, and keeps its cursor stop.
    #[test]
    fn removing_and_failed_rows_stay_in_place_crossed_out() {
        let rows = vec![
            BoardRow {
                key: "active".into(),
                title: "Active task".into(),
                ..Default::default()
            },
            BoardRow {
                key: "running".into(),
                title: "Running task".into(),
                removal: Some(crate::RemovalView::default()),
                ..Default::default()
            },
            BoardRow {
                key: "failed".into(),
                title: "Failed task".into(),
                removal: Some(crate::RemovalView {
                    error: Some("denied".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            BoardRow {
                key: "after".into(),
                title: "After task".into(),
                ..Default::default()
            },
        ];
        let sections = vec![BoardSection {
            key: "Batch".into(),
            title: "Batch".into(),
            rows: vec![0, 1, 2, 3],
            ..Default::default()
        }];
        let mut model = Model::default();
        model.apply(wt_runtime::SourceSnapshot::test_live(
            Some(crate::Board {
                rows,
                sections,
                ..Default::default()
            }),
            wt_runtime::SourceState::Ready,
            wt_core::Domain::Metadata,
        ));
        let lines = build(&model, 80, 20);
        let text: Vec<_> = lines.iter().map(|line| line.line.to_string()).collect();
        let position = |needle: &str| text.iter().position(|line| line.contains(needle)).unwrap();
        assert!(position("Active task") < position("Running task"));
        assert!(position("Running task") < position("Failed task"));
        assert!(position("Failed task") < position("After task"));
        assert!(!text.iter().any(|line| line.contains("Removing")));
        assert!(text[position("Failed task")].contains(crate::glyphs::CONFLICT));
        assert!(text[position("Running task")].contains(crate::glyphs::TRASH));
        let struck = |needle: &str| {
            lines[position(needle)].line.spans.iter().any(|span| {
                span.content.contains(needle)
                    && span.style.add_modifier.contains(Modifier::CROSSED_OUT)
            })
        };
        assert!(struck("Running task"));
        assert!(struck("Failed task"));
        assert!(!struck("Active task"));
        assert!(!struck("After task"));
        let cursor_items: Vec<_> = lines.iter().filter_map(|line| line.item).collect();
        assert_eq!(cursor_items, [0, 1, 2, 3]);
    }

    #[test]
    fn pending_status_never_replaces_the_title_with_text() {
        use wt_runtime::{PendingPhase, PendingView, Target};
        for phase in [
            PendingPhase::InFlight,
            PendingPhase::Accepted,
            PendingPhase::Unconfirmed,
        ] {
            let row = BoardRow {
                key: "auth-proxy-endpoints".into(),
                title: "auth-proxy-endpoints".into(),
                badge: "legacy status must not render".into(),
                busy: Some(crate::BusyView {
                    label: "busy text must not render".into(),
                    op: "restack".into(),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let model = Model {
                board: std::sync::Arc::new(crate::Board {
                    pending_views: vec![
                        PendingView {
                            target: Target::row(None, &row.key),
                            label: "arming merge (unconfirmed) very long status message".repeat(10),
                            phase,
                        };
                        10
                    ],
                    ..Default::default()
                }),
                ..Default::default()
            };
            for width in [32, 40, 52] {
                let context = RowContext {
                    model: &model,
                    width,
                    gutter: 0,
                    ids: false,
                    host_column: false,
                    cleanup: None,
                    margin: 1,
                    tail: Default::default(),
                };
                let rendered = context.row(&row, Some(0));
                let text: String = rendered
                    .line
                    .spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect();
                assert!(text.contains(&row.title), "{text}");
                assert_eq!(text.width(), width);
                assert!(
                    !text.contains("arming")
                        && !text.contains("unconfirmed")
                        && !text.contains("text"),
                    "{text}"
                );
            }
        }
    }

    /// A landed row as the owed overlay files it.
    fn landed_row(key: &str, block: crate::OwedBlock, owes: Vec<crate::OwedView>) -> BoardRow {
        BoardRow {
            key: key.into(),
            slug: key.into(),
            title: format!("Title of {key}"),
            git: crate::GitPresentation {
                landed_on: Some(crate::LandingKind::Base),
                ..Default::default()
            },
            owed_phase: Some(match block {
                crate::OwedBlock::Due => wt_core::OwedPhase::Due,
                crate::OwedBlock::Done => wt_core::OwedPhase::Done,
                _ => wt_core::OwedPhase::Waiting,
            }),
            owed_block: Some(block),
            owes,
            ..Default::default()
        }
    }

    fn landed_board() -> crate::Board {
        use crate::{OwedBlock, OwedView};
        use wt_core::{OwedKind, OwedState, VerifyStage};
        let item = |kind, state, stage: Option<VerifyStage>| {
            let mut item = OwedView::new(kind, state, "x");
            item.stage = stage;
            item
        };
        let check = |state, stage| item(OwedKind::Check, state, Some(stage));
        let mut timed = item(OwedKind::Step, OwedState::Waiting, None);
        timed.next_at_ms = Some(2_000);
        let mut later = timed.clone();
        later.next_at_ms = Some(9_000);
        let mut overdue = check(OwedState::Due, VerifyStage::Production);
        overdue.overdue = true;
        let rows = vec![
            landed_row(
                "a",
                OwedBlock::Due,
                vec![
                    check(OwedState::Due, VerifyStage::Staging),
                    check(OwedState::Waiting, VerifyStage::Production),
                ],
            ),
            landed_row("b", OwedBlock::Due, vec![overdue]),
            landed_row(
                "c",
                OwedBlock::Due,
                vec![item(OwedKind::Step, OwedState::Due, None)],
            ),
            landed_row(
                "d",
                OwedBlock::WaitingStaging,
                vec![check(OwedState::Waiting, VerifyStage::Staging)],
            ),
            landed_row(
                "e",
                OwedBlock::WaitingProduction,
                vec![check(OwedState::Waiting, VerifyStage::Production)],
            ),
            landed_row("f", OwedBlock::Scheduled, vec![later, timed]),
            landed_row(
                "g",
                OwedBlock::WaitingOther,
                vec![item(OwedKind::Step, OwedState::Waiting, None)],
            ),
            landed_row("h", OwedBlock::Done, Vec::new()),
        ];
        let mut board = crate::cleanup::sessions_read(crate::Board {
            sections: vec![BoardSection {
                key: crate::LANDED_SECTION.into(),
                title: crate::LANDED_TITLE.into(),
                rows: (0..rows.len()).collect(),
                folded: false,
            }],
            rows,
            ..Default::default()
        });
        board.history_times.insert(
            2_000,
            crate::LocalStamp {
                terse: "Fri 18:12".into(),
                ..Default::default()
            },
        );
        board
    }

    fn drawn(board: &crate::Board, width: usize) -> Vec<ListLine> {
        let mut model = Model::default();
        model.apply(wt_runtime::SourceSnapshot::test_live(
            Some(board.clone()),
            wt_runtime::SourceState::Ready,
            wt_core::Domain::Git,
        ));
        build(&model, width, 40)
            .into_iter()
            .filter(|line| !line.line.spans.is_empty())
            .collect()
    }

    fn plain(line: &ListLine) -> String {
        line.line.to_string().trim_end().to_owned()
    }

    /// The ID touches the marker and one space separates it from the title,
    /// at one width on every row, blank for a row with no ID; a pane
    /// too narrow for it drops the whole column rather than cut titles for
    /// it.
    #[test]
    fn rows_draw_their_ids_in_one_column_a_narrow_pane_drops() {
        let id = wt_core::WorktreeId::parse;
        let row = |key: &str, id: Option<wt_core::WorktreeId>| BoardRow {
            key: key.into(),
            slug: key.into(),
            title: format!("Title {key}"),
            id,
            ..BoardRow::default()
        };
        let board = crate::Board {
            rows: vec![
                row("one", id("B4")),
                row("two", id("NH")),
                row("three", None),
            ],
            ..Default::default()
        };
        let title_at = |text: &str| {
            unicode_width::UnicodeWidthStr::width(&text[..text.find("Title").unwrap()])
        };
        for width in [NUMBER_MIN_WIDTH, 60] {
            let texts: Vec<String> = drawn(&board, width).iter().map(plain).collect();
            // The glyph, a plain space so it draws full size, the ID, one
            // space, the title.
            for (text, id) in [(&texts[0], "B4"), (&texts[1], "NH")] {
                assert!(text.contains(&format!(" {id} Title")), "{width}: {text}");
            }
            assert!(
                texts[2].contains("    Title three") && !texts[2].contains('\u{a0}'),
                "{width}: {}",
                texts[2]
            );
            assert!(
                texts
                    .iter()
                    .all(|text| title_at(text) == title_at(&texts[0]))
            );
        }
        let wide = title_at(&plain(&drawn(&board, 60)[0]));
        for width in [20, NUMBER_MIN_WIDTH - 1] {
            let lines = drawn(&board, width);
            for line in &lines {
                let text = plain(line);
                assert!(
                    !text.contains("B4") && !text.contains("NH"),
                    "{width}: {text}"
                );
                assert_eq!(title_at(&text), wide - badges::ID_CELLS, "{width}: {text}");
                assert!(line.line.width() <= width, "{width}: {text}");
            }
        }
    }

    /// What a landed row waits for outranks its title: a long title is cut
    /// to make room, down to a pane with no room for both.
    #[test]
    fn a_landed_rows_label_stays_and_a_long_title_is_cut_for_it() {
        let mut board = landed_board();
        for row in &mut board.rows {
            row.title = format!(
                "{} with a title far too long for a narrow list pane",
                row.key
            );
        }
        let labels = [
            "due staging",
            "due production",
            "due",
            "staging",
            "production",
            "Fri 18:12",
            "other work",
            "done",
        ];
        for width in [30, 35, 50] {
            let lines = drawn(&board, width);
            for (line, label) in lines[1..].iter().zip(labels) {
                let text = plain(line);
                // The cut title ends on its last word, then the label.
                let (_, after) = text.split_once('…').unwrap_or_default();
                assert_eq!(after.trim(), label, "{width}: {text}");
                assert!(line.line.width() <= width, "{width}: {text}");
            }
        }
        // Eight title cells and the label, or the title alone.
        let room = |width| plain(&drawn(&board, width)[1]);
        let fits = (10..40)
            .find(|width| room(*width).contains("due staging"))
            .unwrap();
        let kept = room(fits);
        let title = kept
            .trim_start()
            .split('…')
            .next()
            .unwrap()
            .trim_start_matches(|c: char| !c.is_alphanumeric());
        // Eight cells, less a space the cut gave back before its ellipsis.
        assert!(
            (LANDED_TITLE_MIN_CELLS - 1..=LANDED_TITLE_MIN_CELLS).contains(&(title.width() + 1)),
            "{kept}"
        );
        assert!(!room(fits - 1).contains("due"), "{}", room(fits - 1));
    }

    /// What the Landed block's rows wait for reads down one column, whether
    /// or not a row also wears a glyph on the right.
    #[test]
    fn landed_labels_end_in_one_column_beside_any_glyphs() {
        let mut board = landed_board();
        board.rows[1].git.tracked_changes = Some(2);
        let labels = ["due staging", "due production", "due", "staging"];
        for width in [40, 50] {
            let lines = drawn(&board, width);
            let ends: Vec<usize> = lines[1..]
                .iter()
                .zip(labels)
                .map(|(line, label)| {
                    let text = line.line.to_string();
                    let at = text.find(label).unwrap_or_else(|| panic!("{text}"));
                    text[..at].width() + label.width()
                })
                .collect();
            assert!(ends.iter().all(|end| *end == ends[0]), "{width}: {ends:?}");
            // The row with the glyph still wears it, right of the column.
            assert!(lines[2].line.to_string().contains(glyphs::PENCIL));
        }
    }

    /// A block with only waiting and done rows keeps a count however
    /// narrow: dropping `done` and then the waiting count would leave none.
    #[test]
    fn a_waiting_only_landed_header_keeps_its_counts_when_narrow() {
        let mut board = landed_board();
        board
            .rows
            .retain(|row| row.owed_block != Some(crate::OwedBlock::Due));
        let rows: Vec<_> = board.rows.iter().collect();
        let [human, due, waiting, done] = landed_counts(&rows);
        assert!(human == 0 && due == 0 && waiting > 0 && done > 0);
        for width in 20..=40 {
            let text = plain(&drawn(&board, width)[0]);
            assert!(text.contains(&format!("{waiting} wait")), "{width}: {text}");
        }
    }

    /// The open Landed header says `wait`, then drops its quietest counts
    /// whole, before it gives up its rule or name; folded it says `wait`
    /// and then drops its name. No count is cut. Folded, the counts sit
    /// at the right edge and there is no marker tally.
    #[test]
    fn the_landed_header_never_cuts_a_count() {
        let board = landed_board();
        let mut folded = board.clone();
        folded.sections[0].folded = true;
        let header = |board: &crate::Board, width| plain(&drawn(board, width)[0]);
        assert_eq!(
            header(&board, 43).trim_end(),
            " ── Landed · 3 due · 4 waiting · 1 done ──"
        );
        // Open, it keeps its rule and name and drops whole counts: the
        // words shorten, then `done` goes, then the waiting count.
        assert_eq!(
            header(&board, 39).trim_end(),
            " ── Landed · 3 due · 4 wait · 1 done ─"
        );
        assert_eq!(
            header(&board, 30).trim_end(),
            " ── Landed · 3 due · 4 wait ─"
        );
        assert_eq!(header(&board, 24).trim_end(), " ── Landed · 3 due ────");
        for width in 22..=120 {
            let text = header(&board, width);
            assert!(text.starts_with(" ── Landed · 3 due"), "{width}: {text}");
            assert!(!text.contains('…'), "{width}: {text}");
            assert!(text.width() <= width, "{width}: {text}");
        }
        assert_eq!(
            header(&folded, 50).trim_end(),
            " [×08] Landed          3 due · 4 waiting · 1 done"
        );
        assert_eq!(
            header(&folded, 43).trim_end(),
            " [×08] Landed   3 due · 4 waiting · 1 done"
        );
        assert_eq!(
            header(&folded, 42).trim_end(),
            " [×08] Landed  3 due · 4 waiting · 1 done"
        );
        assert_eq!(
            header(&folded, 41).trim_end(),
            " [×08] Landed    3 due · 4 wait · 1 done"
        );
        assert_eq!(
            header(&folded, 39).trim_end(),
            " [×08] Landed  3 due · 4 wait · 1 done"
        );
        for width in [38, 35] {
            assert_eq!(
                header(&folded, width).trim_end(),
                " [×08] 3 due · 4 wait · 1 done"
            );
        }
        for width in 32..=120 {
            {
                let text = header(&folded, width);
                assert!(!text.contains('…'), "{width}: {text}");
                assert!(text.contains("3 due · 4 wait"), "{width}: {text}");
                assert!(text.contains("1 done"), "{width}: {text}");
                assert!(text.width() <= width, "{width}: {text}");
            }
        }
    }

    /// A row being removed stays in the Landed block: its label says so in
    /// place of what it waited for, its title is struck through, and the
    /// header stops counting it.
    #[test]
    fn a_landed_row_being_removed_says_so_where_its_label_was() {
        let mut board = landed_board();
        // Requested here, before the worker has recorded anything.
        board.rows[0].busy = Some(crate::BusyView {
            op: "remove".into(),
            label: "checking removal".into(),
            ..Default::default()
        });
        board.rows[1].removal = Some(crate::RemovalView::default());
        board.rows[1].busy = Some(crate::BusyView {
            op: "remove".into(),
            label: "removing".into(),
            ..Default::default()
        });
        board.rows[2].removal = Some(crate::RemovalView {
            error: Some("denied".into()),
            ..Default::default()
        });
        let lines = drawn(&board, 90);
        assert!(
            plain(&lines[0]).starts_with(" ── Landed · 4 waiting · 1 done ─"),
            "{}",
            plain(&lines[0])
        );
        for (line, label, color, struck) in [
            (&lines[1], "checking removal", theme::FG_DIM, true),
            (&lines[2], "removing", theme::FG_DIM, true),
            (&lines[3], "removal failed", theme::ERR, true),
        ] {
            let spans = &line.line.spans;
            let at = spans
                .iter()
                .position(|span| span.content.trim() == label)
                .unwrap_or_else(|| panic!("{label}: {}", plain(line)));
            assert_eq!(spans[at].style.fg, Some(color), "{label}");
            assert_eq!(
                spans
                    .iter()
                    .any(|span| span.style.add_modifier.contains(Modifier::CROSSED_OUT)),
                struck,
                "{label}"
            );
        }
    }

    #[test]
    fn the_landed_block_counts_its_rows_and_each_says_what_it_waits_for() {
        let board = landed_board();
        for width in [50, 70, 120] {
            let lines = drawn(&board, width);
            let text: Vec<String> = lines.iter().map(plain).collect();
            assert!(
                text[0].starts_with(" ── Landed · 3 due · 4 waiting · 1 done ─"),
                "{text:#?}"
            );
            let labels = [
                "due staging",
                "due production",
                "due",
                "staging",
                "production",
                "Fri 18:12",
                "other work",
                "done",
            ];
            for (line, label) in lines[1..].iter().zip(labels) {
                let spans = &line.line.spans;
                let at = spans
                    .iter()
                    .position(|span| span.content.trim() == label)
                    .unwrap_or_else(|| panic!("{label}: {}", plain(line)));
                // Right-aligned: only the glyph cluster and the margin follow.
                assert!(spans[at - 1].content.trim().is_empty(), "{}", plain(line));
                let color = match label {
                    "due production" => theme::ERR,
                    "due staging" | "due" => theme::WARN,
                    _ => theme::FG_DIM,
                };
                assert_eq!(spans[at].style.fg, Some(color), "{label}");
                assert!(line.line.width() <= width, "{}", plain(line));
            }
            // Every label ends in the same column.
            let ends: std::collections::BTreeSet<usize> = lines[1..]
                .iter()
                .zip(labels)
                .map(|(line, label)| {
                    let text = line.line.to_string();
                    text.find(label)
                        .map(|at| text[..at].width() + label.width())
                        .unwrap()
                })
                .collect();
            assert_eq!(ends.len(), 1, "{text:#?}");
        }
        // A label gives way to a title that needs the room.
        let narrow = drawn(&board, 24);
        assert!(
            !plain(&narrow[1]).contains("due staging"),
            "{}",
            plain(&narrow[1])
        );
        // Zero counts are left out.
        let mut some = board.clone();
        some.rows.truncate(3);
        some.sections[0].rows = vec![0, 1, 2];
        assert!(plain(&drawn(&some, 70)[0]).starts_with(" ── Landed · 3 due ─"));
        // Folded, the header carries the same counts.
        let mut folded = board.clone();
        folded.sections[0].folded = true;
        let lines = drawn(&folded, 70);
        assert_eq!(lines.len(), 1);
        assert!(
            plain(&lines[0])
                .trim_end()
                .ends_with("  3 due · 4 waiting · 1 done")
                && plain(&lines[0]).starts_with(" [×08] Landed  "),
            "{}",
            plain(&lines[0])
        );
        // Outside the block a row says nothing of the kind.
        let mut filed = board;
        filed.sections[0].key = "Batch".into();
        filed.sections[0].title = "Batch".into();
        let lines = drawn(&filed, 70);
        assert!(plain(&lines[0]).starts_with(" ── Batch ─"));
        assert!(lines[1..].iter().all(|line| !plain(line).contains("due")));
    }

    /// A landed row that asks for a person says so where it would say what
    /// it waits for, and the header counts it apart, open or folded.
    #[test]
    fn a_landed_row_that_asks_for_a_person_says_so_and_is_counted_first() {
        let asks = || {
            Some(crate::WorkPresentation {
                effective_state: Some(wt_core::WorkState::NeedsHuman),
                ..Default::default()
            })
        };
        let mut board = landed_board();
        // One that waits for production and the one that owes nothing.
        board.rows[4].work = asks();
        board.rows[7].work = asks();
        let red = badges::LandedNeed::Human.color();
        let lines = drawn(&board, 70);
        assert!(
            plain(&lines[0]).starts_with(" ── Landed · 2 need you · 3 due · 3 waiting ─"),
            "{}",
            plain(&lines[0])
        );
        let count = lines[0]
            .line
            .spans
            .iter()
            .find(|span| span.content == "2 need you")
            .unwrap();
        assert_eq!(count.style.fg, Some(red));
        for row in [5, 8] {
            let spans = &lines[row].line.spans;
            let label = spans
                .iter()
                .find(|span| span.content.trim() == "needs-human")
                .unwrap_or_else(|| panic!("{}", plain(&lines[row])));
            assert_eq!(label.style.fg, Some(red));
            // The marker says it too, in the shape of where the row landed.
            let marker = spans
                .iter()
                .find(|span| span.content.starts_with(glyphs::MERGE))
                .unwrap();
            assert_eq!(marker.style.fg, Some(red));
        }
        // A row that only waits keeps its own label and the waiting hue.
        assert!(plain(&lines[4]).contains("staging"));
        // Narrow, the word shortens with the others; folded, it stays first.
        assert!(
            plain(&drawn(&board, 39)[0]).ends_with("Landed · 2 human · 3 due · 3 wait"),
            "{}",
            plain(&drawn(&board, 39)[0])
        );
        board.sections[0].folded = true;
        assert!(
            plain(&drawn(&board, 70)[0])
                .trim_end()
                .ends_with("  2 need you · 3 due · 3 waiting"),
            "{}",
            plain(&drawn(&board, 70)[0])
        );
        // On its way out a row is no longer counted as asking.
        board.rows[4].removal = Some(crate::RemovalView::default());
        assert_eq!(
            landed_counts(&board.rows.iter().collect::<Vec<_>>()),
            [1, 3, 3, 0]
        );
    }

    #[test]
    fn deep_rails_keep_their_trailing_columns() {
        assert_eq!(rail("││└", 2), "│└");
        // A shallower branch is carried on to the marker.
        assert_eq!(rail("┌", 3), "┌──");
        assert_eq!(rail("│└", 3), "│└─");
        assert_eq!(rail("│", 2), "│ ");
        assert_eq!(rail("", 2), "  ");
    }

    /// PR and checks glyphs stand in one column each on rows with room to
    /// spare; a row whose title needs the room keeps its glyphs together,
    /// so lining up never cuts a title.
    #[test]
    fn pr_and_checks_line_up_only_from_spare_room() {
        let row = |key: &str, title: &str, pr: Option<(&str, crate::CheckState)>| BoardRow {
            key: key.into(),
            slug: key.into(),
            title: title.into(),
            id: wt_core::WorktreeId::parse("B4"),
            git: crate::GitPresentation {
                tracked_changes: Some(1),
                untracked_files: Some(0),
                ..Default::default()
            },
            pr: pr.map(|(state, checks)| crate::PrPresentation {
                number: Some(7),
                state: Some(state.into()),
                checks,
                ..Default::default()
            }),
            ..BoardRow::default()
        };
        let long = "A title long enough to need every cell of the pane";
        let board = crate::Board {
            rows: vec![
                row("open", "Open", Some(("OPEN", crate::CheckState::Pass))),
                row(
                    "merged",
                    "Merged",
                    Some(("MERGED", crate::CheckState::None)),
                ),
                row("bare", "Bare", None),
                row("long", long, None),
            ],
            ..Default::default()
        };
        let width = 50;
        let texts: Vec<String> = drawn(&board, width).iter().map(plain).collect();
        let column = |text: &str, glyph: &str| text.find(glyph).map(|at| text[..at].width());
        let pr = column(&texts[0], glyphs::PR_OPEN).unwrap();
        assert_eq!(
            column(&texts[1], glyphs::PR_MERGED),
            Some(pr),
            "{}",
            texts[1]
        );
        // The dirty pencil sits left of the PR column, not in it.
        assert!(
            column(&texts[2], glyphs::PENCIL).unwrap() < pr,
            "{}",
            texts[2]
        );
        assert!(column(&texts[0], glyphs::PENCIL).unwrap() < pr);
        // The long title keeps the cells lining up would have taken.
        let pencil = column(&texts[3], glyphs::PENCIL).unwrap();
        assert_eq!(pencil, width - 1 - 2, "{}", texts[3]);
        assert!(texts[3].contains("every cell"), "{}", texts[3]);
    }

    /// A remote row has no ID: its host glyph takes the ID's cells, so its
    /// title starts in the column every other title does.
    #[test]
    fn a_remote_rows_host_glyph_takes_the_id_cells() {
        let board = crate::Board {
            rows: vec![
                BoardRow {
                    key: "local".into(),
                    title: "Title local".into(),
                    id: wt_core::WorktreeId::parse("B4"),
                    ..BoardRow::default()
                },
                BoardRow {
                    key: "box/remote".into(),
                    title: "Title remote".into(),
                    host: Some("box".into()),
                    ..BoardRow::default()
                },
            ],
            ..Default::default()
        };
        let texts: Vec<String> = drawn(&board, 60).iter().map(plain).collect();
        let title = |text: &str| text[..text.find("Title").unwrap()].width();
        assert_eq!(title(&texts[0]), title(&texts[1]));
        let marker = badges::marker(&board.rows[1], &board.display).glyph;
        assert!(
            texts[1].contains(&format!("{marker} {}  Title", badges::REMOTE_HOST.glyph)),
            "{}",
            texts[1]
        );
        // Too narrow for IDs, the host glyph still takes their cells and
        // local rows keep them blank, so both glyphs draw full size and
        // every title starts in one column.
        let texts: Vec<String> = drawn(&board, 30).iter().map(plain).collect();
        assert_eq!(title(&texts[0]), title(&texts[1]), "{texts:#?}");
        assert!(!texts[0].contains("B4"), "{}", texts[0]);
        assert!(
            texts[1].contains(&format!("{marker} {}  Title", badges::REMOTE_HOST.glyph)),
            "{}",
            texts[1]
        );
    }

    #[test]
    fn section_rules_end_in_the_column_a_rows_label_does() {
        let line = divider("Active", 40);
        let text: String = line
            .line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(text.width(), 40);
        // One cell of margin on each side, as a row keeps.
        assert!(text.ends_with("─ "), "{text:?}");
        let cut = plain(&divider("Landed · 4 landed, shown below", 24));
        assert!(cut.contains("… ─"), "{cut:?}");
    }

    fn state_row(state: wt_core::WorkState) -> BoardRow {
        BoardRow {
            work: Some(crate::WorkPresentation {
                effective_state: Some(state),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn fold_of(rows: &[BoardRow], policy: &crate::DisplayPolicy) -> FoldSummary {
        FoldSummary::of(&rows.iter().collect::<Vec<_>>(), policy)
    }

    #[test]
    fn a_narrow_folded_header_drops_counts_before_its_name() {
        let mut rows = [
            wt_core::WorkState::Ready,
            wt_core::WorkState::NeedsHuman,
            wt_core::WorkState::Working,
            wt_core::WorkState::Review,
        ]
        .map(state_row);
        rows[0].pr = Some(crate::PrPresentation {
            checks: crate::CheckState::Fail,
            ..Default::default()
        });
        let fold = fold_of(&rows, &Default::default());
        let line = folded_header("Statuses", 8, &fold, false, 30, None);
        let text: String = line
            .line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(text.contains("Statuses"), "{text:?}");
        assert!(
            text.contains(&format!("{} 1", glyphs::CHECK_FAIL)),
            "{text:?}"
        );
    }

    #[test]
    fn folded_header_reads_most_urgent_first() {
        let rows = [
            wt_core::WorkState::Working,
            wt_core::WorkState::NeedsTesting,
            wt_core::WorkState::NeedsHuman,
            wt_core::WorkState::Ready,
        ]
        .map(state_row);
        let fold = fold_of(&rows, &Default::default());
        let line = folded_header("Batch", 4, &fold, false, 60, None);
        let colors = line
            .line
            .spans
            .iter()
            .filter(|span| span.content.trim_end().ends_with(" 1"))
            .map(|span| span.style.fg)
            .collect::<Vec<_>>();
        let expected = [
            wt_core::WorkState::Ready,
            wt_core::WorkState::NeedsHuman,
            wt_core::WorkState::NeedsTesting,
            wt_core::WorkState::Working,
        ]
        .map(|state| Some(badges::work_state_color(state)));
        assert_eq!(colors, expected);
    }

    /// The folded header may only show what its rows show: every counted
    /// glyph is some member's marker, and every member with a coloured
    /// marker is counted once.
    #[test]
    fn a_folded_header_counts_exactly_the_markers_its_rows_wear() {
        let mut rows = Vec::new();
        for state in wt_core::WORK_STATES {
            for variant in 0..7 {
                let mut row = state_row(state);
                let work = row.work.as_mut().unwrap();
                match variant {
                    1 => work.blocked = true,
                    2 => work.stale = Some(true),
                    3 => {
                        let mut check = crate::OwedView::new(
                            wt_core::OwedKind::Check,
                            wt_core::OwedState::Due,
                            "check",
                        );
                        check.overdue = true;
                        row.owes = vec![check];
                        row.owed_phase = Some(wt_core::OwedPhase::Due);
                    }
                    4 => row.git.landed_on = Some(crate::LandingKind::Base),
                    5 => row.git.landed_on = Some(crate::LandingKind::Production),
                    6 => row.removal = Some(crate::RemovalView::default()),
                    _ => {}
                }
                rows.push(row);
            }
        }
        rows.push(BoardRow::default());
        for production in [false, true] {
            let policy = crate::DisplayPolicy {
                production,
                ..Default::default()
            };
            let fold = fold_of(&rows, &policy);
            let drawn: Vec<_> = rows
                .iter()
                .map(|row| badges::marker(row, &policy))
                .filter(|badge| badge.color != theme::FG_DIM)
                .collect();
            assert_eq!(
                fold.markers.iter().map(|entry| entry.1).sum::<usize>(),
                drawn.len()
            );
            for (badge, count) in &fold.markers {
                assert_eq!(
                    drawn.iter().filter(|marker| *marker == badge).count(),
                    *count,
                    "{badge:?}"
                );
            }
            let line = folded_header("All", rows.len(), &fold, false, 400, None);
            for (badge, count) in &fold.markers {
                assert!(line.line.spans.iter().any(|span| {
                    span.content.trim_end() == format!("{} {count}", badge.glyph)
                        && span.style.fg == Some(badge.color)
                }));
            }
        }
    }
}
