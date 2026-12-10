//! What a row owes and the notifications it is waiting on: each item's
//! mark, label, timing and steps.

use super::*;

/// Most cells of a step's prompt, a check's first line or a notification
/// text shown on its line.
const OWED_HEADLINE_CELLS: usize = 80;

/// Fewest worth showing on the item's own line; with less left the line
/// wraps and the text takes the most.
const OWED_HEADLINE_MIN_CELLS: usize = 16;

/// Cells before an owed item's "when": its mark and the gap. Everything an
/// item says starts in this column.
const OWED_LEAD_CELLS: usize = 2;

/// Fewest cells an item's "when" keeps beside a right-aligned detail; with
/// less, the detail follows the "when" instead.
const OWED_WHEN_MIN_CELLS: usize = 14;

/// Notifications the pane lists for one row; `wt watch` lists the rest.
const WATCH_LINES_MAX: usize = 6;

/// The one list of what the row owes, then the watches that only tell the
/// person. Always in full: nothing folds, the pane scrolls.
#[cfg(test)]
pub(super) fn owes_block(row: &BoardRow, times: &Times, width: usize) -> Vec<Line<'static>> {
    owes_block_with(row, times, width, false)
}

/// [`owes_block`]; `all` (`V`) lists every notification with its whole
/// headline instead of the first few, each cut to its line.
pub(super) fn owes_block_with(
    row: &BoardRow,
    times: &Times,
    width: usize,
    all: bool,
) -> Vec<Line<'static>> {
    let mut said = Said::default();
    let mut lines = owes_lines(row, times, width, &mut said);
    let notify = notify_lines_said(row, times, width, all, &mut said).0;
    // A spaced list keeps the watches that only tell apart from it too.
    if !notify.is_empty() && lines.iter().any(|line| line.spans.is_empty()) {
        lines.push(Line::default());
    }
    lines.extend(notify);
    lines
}

/// A condition's words, with a time in the controller's clock when it
/// labelled the instant and the host's otherwise.
fn instant_text(cond: &WatchConditionView, times: &Times) -> String {
    cond.at_ms
        .and_then(|at_ms| stamp_text(at_ms, times))
        .unwrap_or_else(|| cond.text.clone())
}

/// An instant as the owed list's "when" names it (`10:32PM`, `Fri 06:12PM`),
/// so a time reads the same on every line of the pane.
fn stamp_text(at_ms: u64, times: &Times) -> Option<String> {
    times.get(&at_ms).map(|stamp| match stamp.day.as_str() {
        _ if !stamp.terse.is_empty() => stamp.terse.clone(),
        "today" => stamp.clock.clone(),
        day @ ("tomorrow" | "yesterday") => format!("{} {day}", stamp.clock),
        day => format!("{day} {}", stamp.clock),
    })
}

/// One condition: a mark for whether it holds, its words, how far off a
/// time is, and dimly why it cannot be read, unless the pane said that
/// already (`said`). A lone time needs no mark.
fn condition_spans(
    cond: &WatchConditionView,
    times: &Times,
    marked: bool,
    said: &mut Said,
) -> Spans {
    let mut spans = condition_words(cond, times, marked);
    if let Some(reason) = cond.reason.as_deref().filter(|reason| said.first(reason)) {
        spans.push(Span::styled(format!(" ({reason})"), theme::dim()));
    }
    spans
}

/// The reasons a pane has given. One cause (automations off, the facts
/// unread) leaves every condition unreadable, and a pane that repeated it
/// under each would bury the conditions.
#[derive(Default)]
pub(super) struct Said(std::collections::BTreeSet<String>);

impl Said {
    /// Whether `reason` is worth saying: not empty, and not yet said.
    fn first(&mut self, reason: &str) -> bool {
        !reason.is_empty() && self.0.insert(reason.to_owned())
    }
}

/// [`condition_spans`] without the reason, for a line that says it elsewhere.
fn condition_words(cond: &WatchConditionView, times: &Times, marked: bool) -> Spans {
    let (mark, color) = match cond.state {
        WatchTruth::Holds => (glyphs::OWED_DONE, theme::OK),
        WatchTruth::NotYet => (glyphs::OWED_WAITING, theme::FG_DIM),
        WatchTruth::Unknown => (glyphs::OWED_UNKNOWN, theme::WARN),
    };
    let mut spans = Vec::new();
    if marked {
        // A plain space, so the mark draws full size; the words wrap, as a
        // long condition kept whole would be cut instead.
        spans.push(Span::styled(format!("{mark} "), theme::fg(color)));
    }
    spans.push(Span::styled(
        instant_text(cond, times),
        theme::fg(theme::FG_MID),
    ));
    if let Some(due_in) = cond
        .due_in
        .as_deref()
        .filter(|_| cond.state == WatchTruth::NotYet)
    {
        spans.push(Span::styled(format!(" (in\u{a0}{due_in})"), theme::dim()));
    }
    spans
}

fn conditions_spans(
    conditions: &[WatchConditionView],
    times: &Times,
    marked: bool,
    said: &mut Said,
) -> Spans {
    let mut spans = Vec::new();
    for (index, cond) in conditions.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled(" and ", theme::dim()));
        }
        spans.extend(condition_spans(cond, times, marked, said));
    }
    spans
}

/// Whether the conditions are one instant and nothing else: that reads "at
/// 05:00PM" where anything else reads "when merged".
fn timed(conditions: &[WatchConditionView]) -> bool {
    matches!(conditions, [only] if only.at_ms.is_some())
}

/// That a met item is being delivered, or is held while automations are
/// paused.
fn delivery_tail(met: bool, held: bool) -> Option<Span<'static>> {
    if met && held {
        Some(Span::styled(
            " ·\u{a0}held:\u{a0}automations\u{a0}paused",
            theme::fg(theme::WARN),
        ))
    } else if met {
        Some(Span::styled(" ·\u{a0}delivering", theme::fg(theme::OK)))
    } else {
        None
    }
}

/// A headline cut to what is left of the line after `used` cells and the
/// `suffix`, so an item stays on one line wherever it can.
fn headline_span(
    headline: &str,
    used: usize,
    suffix: usize,
    width: usize,
    color: ratatui::style::Color,
) -> Span<'static> {
    let left = width.saturating_sub(used + suffix);
    // With no room worth using the line wraps anyway, and a wrapped line
    // may as well say the whole thing.
    let room = if left < OWED_HEADLINE_MIN_CELLS {
        OWED_HEADLINE_CELLS
    } else {
        left.min(OWED_HEADLINE_CELLS)
    };
    Span::styled(truncate_end(headline, room), theme::fg(color))
}

/// The mark an owed item wears: a filled dot once it is due (red when
/// overdue), the gate's slash, a question mark while a condition it waits
/// for cannot be read, and a hollow dot while it waits.
pub(super) fn owed_mark(item: &OwedView) -> (&'static str, ratatui::style::Color) {
    if item.overdue {
        (glyphs::OWED_DUE, theme::ERR)
    } else if item.due() {
        (glyphs::OWED_DUE, theme::WARN)
    } else if item.unreadable() {
        (glyphs::OWED_UNKNOWN, theme::WARN)
    } else if item.kind == wt_core::OwedKind::Gate {
        (glyphs::OWED_GATE, theme::WARN)
    } else {
        (glyphs::OWED_WAITING, theme::FG_DIM)
    }
}

/// The "when" column of an owed item, in as few words as place it:
/// `staging`, `production +7d`, `#3889 merged`, `Fri 06:12PM`, `since 07:34PM`,
/// `before merge`. That an item is due is its mark and color, not a word.
pub(super) fn owed_label(item: &OwedView, times: &Times) -> String {
    let terse = |at_ms: u64| {
        times
            .get(&at_ms)
            .map(|stamp| stamp.terse.clone())
            .filter(|terse| !terse.is_empty())
    };
    match item.kind {
        wt_core::OwedKind::Gate => "before merge".to_owned(),
        wt_core::OwedKind::Check => item
            .stage
            .map_or("check", wt_core::VerifyStage::as_str)
            .to_owned(),
        wt_core::OwedKind::Step if item.due() => item
            .due_at_ms
            .and_then(terse)
            .or_else(|| item.due_at.clone())
            .map_or_else(|| "due".to_owned(), |at| format!("since {at}")),
        wt_core::OwedKind::Step if item.conditions.is_empty() => item.when.clone(),
        wt_core::OwedKind::Step => item
            .conditions
            .iter()
            .map(|cond| {
                cond.at_ms
                    .and_then(terse)
                    .or_else(|| (!cond.label.is_empty()).then(|| cond.label.clone()))
                    .unwrap_or_else(|| cond.text.clone())
            })
            .collect::<Vec<_>>()
            .join(" & "),
    }
}

/// The one thing the right edge says about an item: that it is overdue,
/// that its deploy is awaited, what closes a due step, how long until a
/// known time, how many steps it has, or that it must precede a release.
fn owed_detail(item: &OwedView) -> Option<(String, ratatui::style::Color)> {
    let dim = |text: String| Some((text, theme::FG_DIM));
    if item.kind == wt_core::OwedKind::Gate {
        // Its own line says what clears it and when.
        return None;
    }
    if item.overdue {
        return Some(("overdue".to_owned(), theme::ERR));
    }
    if item.awaiting_deploy && !item.due() {
        return dim("awaiting deploy".to_owned());
    }
    if item.due() && item.kind == wt_core::OwedKind::Step {
        return item
            .id
            .as_deref()
            .and_then(|id| dim(format!("wt done {id}")));
    }
    let until = item.due_in.as_deref().or(item.not_before_in.as_deref()).or(
        match item.conditions.as_slice() {
            [only] => only.due_in.as_deref(),
            _ => None,
        },
    );
    if let Some(until) = until.filter(|_| !item.due()) {
        return dim(format!("in {until}"));
    }
    let steps = parse_verify_steps(&item.what).1.len();
    if steps > 0 {
        return dim(format!("{steps} step{}", if steps == 1 { "" } else { "s" }));
    }
    if item.before_release {
        return dim(BEFORE_RELEASE.to_owned());
    }
    None
}

const BEFORE_RELEASE: &str = "before release";

/// What else is worth a few dim words after an item's "when": who set it
/// when not the row itself, and how its delivery stands. `detail` is what
/// the right edge already says.
fn owed_tails(item: &OwedView, own: &str, detail: Option<&str>, said: &mut Said) -> Spans {
    let mut tails = Vec::new();
    if item.kind != wt_core::OwedKind::Step {
        return tails;
    }
    if item.before_release && detail != Some(BEFORE_RELEASE) {
        tails.push(Span::styled(" ·\u{a0}before\u{a0}release", theme::dim()));
    }
    if let Some(by) = item
        .by
        .as_deref()
        .filter(|by| !by.is_empty() && *by != own && *by != "human")
    {
        tails.push(Span::styled(format!(" ·\u{a0}by\u{a0}{by}"), theme::dim()));
    }
    if item.unconfirmed {
        tails.push(Span::styled(
            " ·\u{a0}delivery not confirmed",
            theme::fg(theme::WARN),
        ));
    }
    // Why a condition cannot be read. What a holding one still waits out
    // is the countdown at the right edge.
    for reason in item
        .conditions
        .iter()
        .filter(|cond| cond.state == WatchTruth::Unknown)
        .filter_map(|cond| cond.reason.as_deref())
    {
        if !said.first(reason) {
            continue;
        }
        tails.push(Span::styled(format!(" · {reason}"), theme::dim()));
    }
    tails.extend(delivery_tail(item.met, item.held));
    tails
}

/// What clears a gate, as its own line under the gate's text.
fn gate_clears(item: &OwedView, times: &Times, said: &mut Said) -> Spans {
    let mut spans = Vec::new();
    if item.conditions.is_empty() {
        spans.push(Span::styled("a person clears it", theme::dim()));
        return spans;
    }
    let lone = timed(&item.conditions);
    spans.push(Span::styled(
        if lone { "clears at " } else { "clears when " },
        theme::dim(),
    ));
    spans.extend(conditions_spans(&item.conditions, times, !lone, said));
    if item.wakes {
        spans.push(Span::styled(", then wakes the session", theme::dim()));
    }
    spans.extend(delivery_tail(item.met, item.held));
    spans
}

/// Too narrow to set `detail` apart beside `head` in `inner` cells, it
/// follows `head` instead.
fn keep_apart(
    detail: &mut Option<(String, ratatui::style::Color)>,
    head: &mut Spans,
    inner: usize,
) {
    if let Some((text, color)) =
        detail.take_if(|(text, _)| inner < text.width() + 2 + OWED_WHEN_MIN_CELLS)
    {
        head.push(Span::styled(" · ", theme::dim()));
        head.push(Span::styled(text, theme::fg(color)));
    }
}

/// Cells a right-aligned detail takes from its line, with its gap.
fn detail_cells(detail: Option<&(String, ratatui::style::Color)>) -> usize {
    detail.map_or(0, |(text, _)| text.width() + 2)
}

/// `detail` at the right edge of the first line, so every countdown and
/// pointer in the pane ends in one column.
fn at_right_edge(
    lines: &mut [Line<'static>],
    detail: Option<(String, ratatui::style::Color)>,
    width: usize,
) {
    if let Some((text, color)) = detail
        && let Some(first) = lines.first_mut()
    {
        let pad = width.saturating_sub(first.width() + text.width());
        first.spans.push(Span::raw(" ".repeat(pad)));
        first.spans.push(Span::styled(text, theme::fg(color)));
    }
}

/// Where an item stands in the block's order: what is due, then what waits
/// for staging, for production, for a known time (soonest first), for
/// anything else, and the merge gate last.
fn owed_rank(item: &OwedView) -> (u8, u64) {
    use crate::OwedBlock;
    if item.kind == wt_core::OwedKind::Gate {
        return (5, 0);
    }
    if item.due() {
        return (0, 0);
    }
    // A host on an older build sends no block: read it from the view.
    let block = item.block.unwrap_or(match (item.next_at_ms, item.stage) {
        (Some(_), _) => OwedBlock::Scheduled,
        (None, Some(wt_core::VerifyStage::Staging)) => OwedBlock::WaitingStaging,
        (None, Some(wt_core::VerifyStage::Production)) => OwedBlock::WaitingProduction,
        (None, None) => OwedBlock::WaitingOther,
    });
    match block {
        OwedBlock::Due => (0, 0),
        OwedBlock::WaitingStaging => (1, 0),
        OwedBlock::WaitingProduction => (2, 0),
        OwedBlock::Scheduled => (3, item.next_at_ms.unwrap_or(u64::MAX)),
        OwedBlock::WaitingOther | OwedBlock::Done => (4, 0),
    }
}

/// One owed item, everything in one column after its mark: its "when" with
/// its one detail at the right edge, all of its text, its numbered steps,
/// and for a gate what clears it.
fn owed_item_lines(
    item: &OwedView,
    own: &str,
    times: &Times,
    width: usize,
    said: &mut Said,
) -> Vec<Line<'static>> {
    let (glyph, mark_color) = owed_mark(item);
    let gate = item.kind == wt_core::OwedKind::Gate;
    let label_color = if item.due() || gate {
        mark_color
    } else {
        theme::FG_MID
    };
    let inner = width.saturating_sub(OWED_LEAD_CELLS).max(1);
    let indent = || Span::raw(" ".repeat(OWED_LEAD_CELLS));
    let mut detail = owed_detail(item);
    let mut head = vec![Span::styled(
        owed_label(item, times),
        theme::fg(label_color),
    )];
    head.extend(owed_tails(
        item,
        own,
        detail.as_ref().map(|(text, _)| text.as_str()),
        said,
    ));
    keep_apart(&mut detail, &mut head, inner);
    let mut lines = wrap_under(
        vec![Span::styled(format!("{glyph} "), theme::fg(mark_color))],
        head,
        width.saturating_sub(detail_cells(detail.as_ref())),
    );
    at_right_edge(&mut lines, detail, width);
    let (preamble, steps) = if gate {
        (item.what.clone(), Vec::new())
    } else {
        parse_verify_steps(&item.what)
    };
    // The first line says what the item is; the author's later lines (a
    // check's why, a prompt's list) recede a step behind it.
    let lead = if gate {
        (theme::WARN, theme::WARN)
    } else if item.due() {
        (theme::FG, theme::FG_MID)
    } else {
        (theme::FG_MID, theme::FG_DIM)
    };
    let sections = if gate {
        vec![(None, preamble)]
    } else {
        split_note_sections(&preamble)
    };
    lines.extend(part_lines(sections, &indent(), mark_color, lead, width));
    lines.extend(step_lines(&steps, item.due(), OWED_LEAD_CELLS, width));
    if gate {
        for line in wrap_at_hyphens(gate_clears(item, times, said), inner) {
            let mut spans = vec![indent()];
            spans.extend(line.spans);
            lines.push(Line::from(spans));
        }
    }
    lines
}

/// The one list of what the row owes, in [`owed_rank`] order, each item in
/// full. Nothing owed is nothing to list; a landed row's header says it is
/// done.
fn owes_lines(row: &BoardRow, times: &Times, width: usize, said: &mut Said) -> Vec<Line<'static>> {
    let mut items: Vec<&OwedView> = row.owes.iter().collect();
    items.sort_by_key(|item| owed_rank(item));
    let items: Vec<Vec<Line<'static>>> = items
        .into_iter()
        .map(|item| owed_item_lines(item, &row.slug, times, width, said))
        .collect();
    // Items that say more than their one line are kept apart by a blank
    // line, so one item's steps never run into the next item's mark. A
    // list of one-liners stays tight.
    let spaced = items.iter().any(|lines| lines.len() > 1);
    let mut lines = Vec::new();
    for (index, item) in items.into_iter().enumerate() {
        if spaced && index > 0 {
            lines.push(Line::default());
        }
        lines.extend(item);
    }
    lines
}

/// [`wrap_spans`] for a line that names things by slug: a long word that
/// does not fit where it falls breaks after a hyphen, instead of leaving
/// the line before it short or being cut.
fn wrap_at_hyphens(spans: Spans, width: usize) -> Vec<Line<'static>> {
    /// Shortest word worth breaking inside.
    const LONG: usize = 16;
    if spans_width(&spans) <= width {
        return vec![Line::from(spans)];
    }
    // Words as wrap_spans reads them: split at spaces, with adjacent spans
    // (a mark and its words) one word.
    let mut words: Vec<Spans> = Vec::new();
    for span in spans {
        for (index, word) in span.content.split(' ').enumerate() {
            if index > 0 || words.is_empty() {
                words.push(Vec::new());
            }
            if !word.is_empty()
                && let Some(fragments) = words.last_mut()
            {
                fragments.push(Span::styled(word.to_owned(), span.style));
            }
        }
    }
    let mut lines = Vec::new();
    let mut current: Spans = Vec::new();
    let mut used = 0;
    for word in words {
        let cells = spans_width(&word);
        let gap = usize::from(used > 0);
        let pieces: Spans = if used + gap + cells <= width || cells < LONG {
            word
        } else {
            word.iter()
                .flat_map(|fragment| {
                    fragment
                        .content
                        .split_inclusive('-')
                        .map(|piece| Span::styled(piece.to_owned(), fragment.style))
                        .collect::<Vec<_>>()
                })
                .collect()
        };
        let whole = pieces.len() == 1 || used + gap + cells <= width;
        for (part, piece) in pieces.into_iter().enumerate() {
            let gap = usize::from(part == 0 && used > 0);
            let needed = if whole && part == 0 {
                cells
            } else {
                piece.content.width()
            };
            if used + gap + needed > width && used > 0 {
                lines.push(Line::from(std::mem::take(&mut current)));
                used = 0;
            } else if gap == 1 {
                current.push(Span::raw(" "));
                used += 1;
            }
            let text = truncate_end(&piece.content, width.saturating_sub(used));
            used += text.width();
            current.push(Span::styled(text, piece.style));
        }
    }
    if !current.is_empty() {
        lines.push(Line::from(current));
    }
    lines
}

/// An item's numbered steps from `indent`, each wrapped under its own text.
fn step_lines(steps: &[String], due: bool, indent: usize, width: usize) -> Vec<Line<'static>> {
    let (head_color, body_color) = if due {
        (theme::WARN, theme::FG_MID)
    } else {
        (theme::FG_DIM, theme::FG_DIM)
    };
    let inner = width.saturating_sub(indent).max(1);
    let mut lines = Vec::new();
    let gutter = steps.len().max(1).to_string().len() + 2;
    for (index, step) in steps.iter().enumerate() {
        let urls = url_ranges(step);
        let mut from = 0;
        for (part, line) in wrap(step, inner.saturating_sub(gutter).max(1))
            .into_iter()
            .enumerate()
        {
            let at = step[from..].find(&line).map_or(step.len(), |at| from + at);
            from = (at + line.len()).min(step.len());
            let lead = if part == 0 {
                Span::styled(
                    format!("{:<gutter$}", format!("{}.", index + 1)),
                    theme::fg(head_color),
                )
            } else {
                Span::raw(" ".repeat(gutter))
            };
            let mut spans = vec![Span::raw(" ".repeat(indent)), lead];
            spans.extend(linked_at(&line, at, &urls, theme::fg(body_color)));
            lines.push(Line::from(spans));
        }
    }
    lines
}

/// One dim line per watch that only tells the person. The row does not owe
/// these, so they follow its list instead of sitting in it.
#[cfg(test)]
fn notify_lines(row: &BoardRow, times: &Times, width: usize) -> Vec<Line<'static>> {
    notify_lines_with(row, times, width, false)
}

/// The watches that only tell the person: the row does not owe them.
fn told_watches(row: &BoardRow) -> Vec<&WatchView> {
    let owed = |watch: &WatchView| {
        !watch.id.is_empty()
            && row
                .owes
                .iter()
                .any(|item| item.id.as_deref() == Some(watch.id.as_str()))
    };
    row.watches
        .iter()
        .filter(|watch| watch.does(WatchActionKind::Notify) && !owed(watch))
        .collect()
}

#[cfg(test)]
pub(super) fn notify_lines_with(
    row: &BoardRow,
    times: &Times,
    width: usize,
    all: bool,
) -> Vec<Line<'static>> {
    notify_lines_cut(row, times, width, all).0
}

/// The notification lines, and whether `V` would show more: a watch past
/// the first few, or a headline cut to its line.
pub(super) fn notify_lines_cut(
    row: &BoardRow,
    times: &Times,
    width: usize,
    all: bool,
) -> (Vec<Line<'static>>, bool) {
    notify_lines_said(row, times, width, all, &mut Said::default())
}

/// [`notify_lines_cut`] after the owed list, giving only the reasons it
/// did not.
fn notify_lines_said(
    row: &BoardRow,
    times: &Times,
    width: usize,
    all: bool,
    said: &mut Said,
) -> (Vec<Line<'static>>, bool) {
    let told = told_watches(row);
    let shown = if all { told.len() } else { WATCH_LINES_MAX };
    let mut cut = false;
    let mut lines = Vec::new();
    for watch in told.iter().take(shown) {
        let Some(badge) = badges::watch_badge(std::slice::from_ref(*watch)) else {
            continue;
        };
        // One cell after the bell, so its text starts under the header's.
        let bell = Span::styled(format!("{} ", badge.glyph), theme::fg(badge.color));
        let lone = timed(&watch.conditions);
        let mut spans = vec![Span::styled(
            if lone {
                "tells you at "
            } else {
                "tells you when "
            },
            theme::dim(),
        )];
        // A lone time's countdown ends at the right edge, in the column the
        // owed list's countdowns end in.
        let mut detail = match watch.conditions.as_slice() {
            [only] if lone && only.state == WatchTruth::NotYet => only
                .due_in
                .as_ref()
                .map(|due_in| (format!("in {due_in}"), theme::FG_DIM)),
            _ => None,
        };
        if detail.is_some() {
            spans.push(Span::styled(
                instant_text(&watch.conditions[0], times),
                theme::fg(theme::FG_MID),
            ));
        } else {
            spans.extend(conditions_spans(&watch.conditions, times, !lone, said));
        }
        let mut suffix = Vec::new();
        if !watch.by.is_empty() && watch.by != row.slug && watch.by != "human" {
            suffix.push(Span::styled(
                format!(" ·\u{a0}by\u{a0}{}", watch.by),
                theme::dim(),
            ));
        }
        suffix.extend(delivery_tail(watch.met, watch.held));
        keep_apart(
            &mut detail,
            &mut suffix,
            width.saturating_sub(bell.content.width()),
        );
        let right = detail_cells(detail.as_ref());
        if let Some(headline) = watch
            .headline
            .as_deref()
            .map(str::trim)
            .filter(|headline| !headline.is_empty())
        {
            let separator = " · ";
            let used = bell.content.width() + spans_width(&spans) + separator.width();
            spans.push(Span::styled(separator, theme::dim()));
            spans.push(if all {
                Span::styled(headline.to_owned(), theme::fg(theme::FG_DIM))
            } else {
                let span = headline_span(
                    headline,
                    used,
                    spans_width(&suffix) + right,
                    width,
                    theme::FG_DIM,
                );
                cut |= span.content != headline;
                span
            });
        }
        spans.extend(suffix);
        let mut watch_lines = wrap_under(vec![bell], spans, width.saturating_sub(right));
        at_right_edge(&mut watch_lines, detail, width);
        lines.extend(watch_lines);
    }
    if told.len() > shown {
        cut = true;
        lines.push(Line::styled(
            format!("  +{} more · V shows all", told.len() - shown),
            theme::dim(),
        ));
    } else if cut {
        lines.push(Line::styled("  V shows whole headlines", theme::dim()));
    }
    (lines, cut)
}

#[cfg(test)]
#[path = "owed_tests.rs"]
mod tests;
