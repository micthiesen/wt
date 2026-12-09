//! One feed line (the attention and activity panes) from a [`FeedEvent`]:
//! a time, the glyph the board draws for the same fact, who it is about,
//! then a headline in the glyph's colour, dim metadata and the note.
//! Glyphs and colours come from `badges`, so a status in the pane looks as
//! it does in the list.

use std::collections::HashMap;

use ratatui::{
    style::Style,
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;
use wt_core::feed::{ActionOutcome, FeedEvent, NoticeLevel};

use crate::{
    Board, BoardRow,
    badges::{self, Badge},
    glyphs,
    render::text::truncate_end,
    theme,
};

/// The widest a source's words set the who column; a longer one is drawn
/// whole and pushes its own line's text along.
const WHO_MAX: usize = 16;
/// A worktree number's cells, as the list draws them.
const NUMBER_CELLS: usize = 3;
/// A failure's head (before its first ": ") is its headline when this short.
const HEAD_MAX: usize = 48;

/// Who a feed line is about, as the pane names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Who<'a> {
    /// A worktree, by its number.
    Number(u16),
    /// A system source (`wt`, `issues`, `deploy probe`), or a worktree
    /// that never had a number, by its words, never cut.
    Words(&'a str),
}

impl Who<'_> {
    fn cells(&self) -> usize {
        match self {
            Self::Number(_) => NUMBER_CELLS,
            Self::Words(words) => words.width(),
        }
    }
}

/// How a feed line names who it is about. The one place that decides it,
/// so every pane names a worktree alike. `row` is the board row the line
/// is about, when it still exists; `number` is the number its producer
/// logged, which names a worktree removed since; `label` is the source it
/// recorded (the worktree's ledger label, or a system source).
pub(crate) fn worktree_name<'a>(
    row: Option<&BoardRow>,
    number: Option<u16>,
    label: &'a str,
) -> Who<'a> {
    match row.and_then(|row| row.number).or(number) {
        Some(number) => Who::Number(number),
        None => Who::Words(label),
    }
}

/// Board rows by the label feed lines name them with.
pub(crate) fn rows_by_label(board: &Board) -> HashMap<String, &BoardRow> {
    board
        .rows
        .iter()
        .map(|row| (wt_core::worktree_ledger_label(&row.key), row))
        .collect()
}

/// Whether a line is about `row`: it names the row, or the tracker issue
/// the row works on.
pub(crate) fn is_about(row: &BoardRow, label: &str, event: &FeedEvent) -> bool {
    label == wt_core::worktree_ledger_label(&row.key)
        || matches!(event, FeedEvent::Issue { id, .. }
            if row.issue_id.as_deref().is_some_and(|issue| issue.eq_ignore_ascii_case(id)))
}

/// What a line says, before layout.
struct Shown {
    badge: Badge,
    headline: String,
    /// Dim metadata, each item already styled.
    meta: Vec<Vec<Span<'static>>>,
    body: Option<String>,
    /// Gray for a note; a notice that is all body keeps its colour.
    body_style: Style,
}

fn dim(text: impl Into<String>) -> Vec<Span<'static>> {
    vec![Span::styled(text.into(), theme::dim())]
}

fn shown(event: &FeedEvent) -> Shown {
    let badge = |glyph, color| Badge { glyph, color };
    let mut meta = Vec::new();
    let (badge, headline, body) = match event {
        FeedEvent::Status {
            state,
            risk,
            blocked_on,
            checks,
            note,
        } => {
            if let Some(risk) = risk {
                meta.push(vec![
                    Span::styled("risk ", theme::dim()),
                    Span::styled(risk.as_str(), theme::fg(badges::risk_color(*risk))),
                ]);
            }
            if let Some(gate) = blocked_on {
                meta.push(vec![Span::styled(
                    format!("{} {gate}", glyphs::OWED_GATE),
                    theme::fg(theme::WARN),
                )]);
            }
            // Owed once the change lands: the details pane's waiting mark.
            for check in checks {
                meta.push(dim(format!("{} {}", glyphs::OWED_WAITING, check.stage)));
            }
            let words = match state {
                wt_core::WorkState::Dropped => "dropped",
                other => wt_core::feed::status_words(*other),
            };
            (
                badges::asserted_status_badge(*state, blocked_on.is_some()),
                words.to_owned(),
                note.clone(),
            )
        }
        FeedEvent::Moved { section } => (
            badge(glyphs::SECTION, theme::FG_MID),
            format!("moved to {}", section.as_deref().unwrap_or("the inbox")),
            None,
        ),
        FeedEvent::Issue { id, from, to } => (
            badges::issue_status_badge(to),
            format!("#{id}"),
            Some(format!("{from} → {to}")),
        ),
        FeedEvent::Comment { author, body } => (
            badge(glyphs::PR_COMMENT, theme::ACCENT),
            author.clone(),
            Some(body.clone()),
        ),
        FeedEvent::Comments { count, authors } => {
            meta.push(dim(authors.join(", ")));
            (
                badge(glyphs::PR_COMMENT, theme::ACCENT),
                format!("{count} new comments"),
                None,
            )
        }
        FeedEvent::Action {
            outcome,
            label,
            name,
            detail,
            ..
        } => {
            let shape = match outcome {
                ActionOutcome::Succeeded => badge(glyphs::CHECK_PASS, theme::OK),
                ActionOutcome::Skipped => badge(glyphs::CHECK_PASS, theme::FG_DIM),
                ActionOutcome::Conflict => badge(glyphs::CONFLICT, theme::ERR),
                ActionOutcome::Failed => badge(glyphs::CHECK_FAIL, theme::ERR),
                ActionOutcome::Uncertain => badge(glyphs::CHECK_PENDING, theme::WARN),
            };
            if *outcome != ActionOutcome::Succeeded {
                meta.push(dim(label.clone()));
            }
            (shape, name.clone(), detail.clone())
        }
        FeedEvent::Removed => (badge(glyphs::TRASH, theme::FG_DIM), "removed".into(), None),
        FeedEvent::DevCrashed => {
            meta.push(dim("wt dev logs"));
            (
                badge(glyphs::BOLT, theme::ERR),
                "dev server crashed".into(),
                None,
            )
        }
        FeedEvent::ManagerWaiting => {
            meta.push(dim("m to attach"));
            (
                badge(glyphs::DOT, theme::SESSION_NEEDS),
                "manager is waiting on you".into(),
                None,
            )
        }
        FeedEvent::Notice { level, text } => {
            let shape = match level {
                NoticeLevel::Failed => badge(glyphs::CHECK_FAIL, theme::ERR),
                NoticeLevel::Warning => badge(glyphs::NOTICE_WARN, theme::WARN),
                NoticeLevel::Info => badge(glyphs::NOTICE_INFO, theme::FG_MID),
            };
            match text.split_once(": ") {
                Some((head, rest)) if head.width() <= HEAD_MAX && !rest.trim().is_empty() => {
                    (shape, head.to_owned(), Some(rest.to_owned()))
                }
                // No headline to pull out: the whole notice is the text, in
                // its colour, so a failure that wraps wraps all of it.
                _ => {
                    return Shown {
                        badge: shape,
                        headline: String::new(),
                        meta,
                        body: Some(text.clone()),
                        body_style: theme::fg(shape.color),
                    };
                }
            }
        }
    };
    Shown {
        badge,
        headline,
        meta,
        body: body.filter(|body| !body.trim().is_empty()),
        body_style: theme::fg(theme::FG_MID),
    }
}

/// Whether a line's whole text is worth its rows: what asks the person
/// something and what failed. Everything else is one row.
fn wraps(event: &FeedEvent) -> bool {
    match event {
        FeedEvent::Status { state, .. } => *state == wt_core::WorkState::NeedsHuman,
        FeedEvent::Action { outcome, .. } => {
            matches!(outcome, ActionOutcome::Failed | ActionOutcome::Conflict)
        }
        FeedEvent::Notice { level, .. } => *level == NoticeLevel::Failed,
        _ => false,
    }
}

/// One entry of a feed, ready to lay out.
pub(crate) struct FeedEntry<'a> {
    pub time: String,
    pub label: &'a str,
    /// The number the line's producer logged for its worktree.
    pub number: Option<u16>,
    pub row: Option<&'a BoardRow>,
    pub event: &'a FeedEvent,
    /// How many identical lines in a row from the same source it stands for.
    pub repeats: usize,
    /// Handled: older than the attention watermark.
    pub seen: bool,
    /// About the worktree selected in the list.
    pub selected: bool,
}

/// Column widths shared by every line of one feed, so times, glyphs and
/// names line up.
pub(crate) struct FeedLayout {
    width: usize,
    time: usize,
    who: usize,
}

/// The glyph slot: the glyph and two spaces (see `glyphs`).
const GLYPH_CELLS: usize = 3;
/// The headline, metadata and note must keep at least this much.
const MIN_TEXT: usize = 13;

impl FeedLayout {
    pub(crate) fn new<'a>(
        width: usize,
        names: impl Iterator<Item = (Option<&'a BoardRow>, Option<u16>, &'a str)>,
        sample_time: Option<&str>,
    ) -> Self {
        let width = width.max(1);
        let time = sample_time
            .map_or(8, UnicodeWidthStr::width)
            .min(width.saturating_sub(1));
        let widest = names
            .map(|(row, number, label)| worktree_name(row, number, label).cells())
            .max()
            .unwrap_or(0)
            .min(WHO_MAX);
        // A who column too narrow to read is dropped rather than shown as
        // an ellipsis.
        let room = width.saturating_sub(time + 1 + GLYPH_CELLS + MIN_TEXT);
        let who = if room < widest.min(NUMBER_CELLS) || widest == 0 {
            0
        } else {
            widest.min(room)
        };
        Self { width, time, who }
    }

    /// Where the headline starts, and wrapped text continues.
    fn prefix(&self) -> usize {
        self.time + 1 + GLYPH_CELLS + if self.who > 0 { self.who + 2 } else { 0 }
    }

    /// The entry's rows: one, or for a failure or an ask that does not fit,
    /// its text continued under the headline.
    pub(crate) fn lines(&self, entry: &FeedEntry<'_>, may_wrap: bool) -> Vec<Line<'static>> {
        let shown = shown(entry.event);
        let color = shown.badge.color;
        let mut spans = vec![
            Span::styled(
                format!("{} ", truncate_end(&entry.time, self.time)),
                theme::dim(),
            ),
            Span::styled(format!("{}  ", shown.badge.glyph), theme::fg(color)),
        ];
        if self.who > 0 {
            let who = worktree_name(entry.row, entry.number, entry.label);
            let pad = " ".repeat(self.who.saturating_sub(who.cells()));
            // A number reads as the list's number column: the same digits,
            // right-aligned, in the same colour.
            let (name, style) = match who {
                Who::Number(number) => {
                    (format!("{number:>NUMBER_CELLS$}"), theme::fg(theme::FG_DIM))
                }
                Who::Words(words) if entry.row.is_some() => {
                    (words.to_owned(), theme::fg(theme::ACCENT_ALT))
                }
                Who::Words(words) => (words.to_owned(), theme::dim()),
            };
            spans.push(Span::styled(format!("{pad}{name}  "), style));
        }
        let mut gap = !shown.headline.is_empty();
        if gap {
            spans.push(Span::styled(shown.headline, theme::bold(color)));
        }
        let mut meta = shown.meta;
        if entry.repeats > 1 {
            meta.insert(0, dim(format!("×{}", entry.repeats)));
        }
        for item in meta {
            if gap {
                spans.push(Span::raw("  "));
            }
            spans.extend(item);
            gap = true;
        }
        let mut lines = Vec::new();
        if let Some(body) = shown.body {
            let used: usize = spans.iter().map(|span| span.content.width()).sum();
            let style = shown.body_style;
            let sep = if gap { 2 } else { 0 };
            let first = self.width.saturating_sub(used + sep);
            if may_wrap && wraps(entry.event) && body.width() > first {
                let rest = self.width.saturating_sub(self.prefix()).max(1);
                // A head that leaves less than a word's room starts the body
                // on the next row rather than cutting it off.
                let head_room = first >= MIN_TEXT;
                let first = if head_room { first } else { rest };
                let mut parts = crate::output::wrap_hanging(&body, first, rest).into_iter();
                if head_room {
                    spans.push(Span::raw(" ".repeat(sep)));
                    spans.push(Span::styled(parts.next().unwrap_or_default(), style));
                }
                lines.push(Line::from(spans));
                lines.extend(parts.map(|part| {
                    Line::from(vec![
                        Span::raw(" ".repeat(self.prefix().min(self.width - 1))),
                        Span::styled(part, style),
                    ])
                }));
            } else {
                spans.push(Span::raw(" ".repeat(sep)));
                spans.push(Span::styled(body, style));
                lines.push(Line::from(spans));
            }
        } else {
            lines.push(Line::from(spans));
        }
        lines
            .into_iter()
            .map(|line| self.finish(line, entry))
            .collect()
    }

    /// Cut to the pane, then dim a handled line (its glyph keeps its
    /// colour) and fill the selected worktree's lines edge to edge.
    fn finish(&self, line: Line<'static>, entry: &FeedEntry<'_>) -> Line<'static> {
        let mut spans = fit(line.spans, self.width);
        if entry.seen {
            for (index, span) in spans.iter_mut().enumerate() {
                if index != 1 {
                    span.style = theme::dim();
                }
            }
        }
        if entry.selected {
            let used: usize = spans.iter().map(|span| span.content.width()).sum();
            if used < self.width {
                spans.push(Span::raw(" ".repeat(self.width - used)));
            }
            for span in &mut spans {
                span.style = span.style.bg(theme::SELECTED_BG);
            }
        }
        Line::from(spans)
    }
}

/// Spans cut to `width` cells. A cut line ends in an ellipsis on its last
/// word, wherever the cut falls (in a gap between segments, too).
fn fit(spans: Vec<Span<'static>>, width: usize) -> Vec<Span<'static>> {
    let total: usize = spans.iter().map(|span| span.content.width()).sum();
    if total <= width {
        return spans;
    }
    let mut used = 0;
    let mut kept: Vec<Span<'static>> = Vec::with_capacity(spans.len());
    for span in spans {
        let cells = span.content.width();
        if used + cells < width {
            used += cells;
            kept.push(span);
            continue;
        }
        let room = width - used;
        kept.push(Span::styled(truncate_end(&span.content, room), span.style));
        break;
    }
    // A cut in a gap leaves blank cells and no ellipsis: end on the text.
    while kept.last().is_some_and(|span| !span.content.ends_with('…')) {
        let Some(last) = kept.pop() else { break };
        let trimmed = last.content.trim_end();
        if trimmed.is_empty() {
            continue;
        }
        let room = width - kept.iter().map(|span| span.content.width()).sum::<usize>();
        let text = if trimmed.width() < room {
            format!("{trimmed}…")
        } else {
            let mut text = truncate_end(trimmed, room.saturating_sub(1));
            if !text.ends_with('…') {
                text.push('…');
            }
            text
        };
        kept.push(Span::styled(text, last.style));
        break;
    }
    kept
}

/// The entries a feed shows: a line identical to the one before it from the
/// same source folds into the later one, which counts them. Lines from
/// other sources in between do not keep a repeat apart: the pane says once
/// that a worktree asserted the same thing again.
pub(crate) fn fold_repeats<T>(
    lines: &[T],
    key: impl Fn(&T) -> (&str, &str),
) -> Vec<(usize, usize)> {
    let mut entries: Vec<Option<(usize, usize)>> = Vec::with_capacity(lines.len());
    let mut latest: HashMap<&str, usize> = HashMap::new();
    for (index, line) in lines.iter().enumerate() {
        let (source, text) = key(line);
        let mut repeats = 1;
        if let Some(&at) = latest.get(source)
            && let Some((previous, count)) = entries[at]
            && key(&lines[previous]).1 == text
        {
            repeats = count + 1;
            entries[at] = None;
        }
        latest.insert(source, entries.len());
        entries.push(Some((index, repeats)));
    }
    entries.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ratatui::text::Line;
    use unicode_width::UnicodeWidthStr;
    use wt_core::feed::FeedEvent;

    use crate::{AttentionLine, Board, BoardRow, Model, glyphs, theme};

    fn text(line: &Line<'_>) -> String {
        let text: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        text.strip_prefix(' ')
            .unwrap_or(&text)
            .trim_end()
            .to_owned()
    }

    fn ready() -> FeedEvent {
        FeedEvent::classify(
            "INFO",
            "ready to merge (risk: medium) [check owed in staging: find_tasks filters by tag] - MCP tag errors name the rejected tag IDs and list the task's usable tags",
        )
    }

    fn model(attention: Vec<AttentionLine>, rows: &[&str]) -> Model {
        Model {
            board: Arc::new(Board {
                rows: rows
                    .iter()
                    .enumerate()
                    .map(|(index, slug)| BoardRow {
                        key: (*slug).into(),
                        slug: (*slug).into(),
                        number: Some(201 + index as u16),
                        issue_id: Some(format!("COZ-{index}")),
                        ..Default::default()
                    })
                    .collect(),
                attention,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn a_status_line_reads_as_the_list_draws_it_at_every_width() {
        let mut model = model(
            vec![AttentionLine::of(
                1_000,
                "coz-5081-name-rejected-tag",
                ready(),
            )],
            &["coz-5081-name-rejected-tag"],
        );
        let wide = model.output_view(5, 160).1;
        assert_eq!(wide.len(), 1);
        assert_eq!(
            text(&wide[0]),
            format!(
                "00:00:01Z {}  201  ready to merge  risk medium  {} staging  MCP tag errors name the rejected tag IDs and list the task's usable tags",
                glyphs::DOT,
                glyphs::OWED_WAITING
            )
        );
        let spans = &wide[0].spans;
        // The ready dot, its headline in the same green, the risk word in the
        // risk's colour, the note in body gray.
        assert_eq!(spans[2].style.fg, Some(theme::OK));
        // The number in the list's number colour.
        assert_eq!(spans[3].style.fg, Some(theme::FG_DIM));
        assert_eq!(spans[4].style.fg, Some(theme::OK));
        assert_eq!(spans[7].style.fg, Some(theme::WARN));
        assert_eq!(spans.last().unwrap().style.fg, Some(theme::FG_MID));
        for width in [24, 40, 60] {
            let narrow = model.output_view(5, width).1;
            assert_eq!(narrow.len(), 1, "one row at {width}");
            let shown = text(&narrow[0]);
            assert!(shown.width() <= width - 2, "{shown:?} at {width}");
            assert!(shown.ends_with('…'), "{shown:?} at {width}");
        }
    }

    #[test]
    fn a_question_and_a_failure_wrap_under_their_headline_and_progress_does_not() {
        let ask = FeedEvent::classify(
            "INFO",
            "needs you - ASK: Move 4 senders to api.getcozee.ai: Pronexis job, the data monitor, the feedback relay and RenBot",
        );
        let failed = FeedEvent::notice(
            "ERROR",
            "Removal refused, nothing was changed: refusing lifecycle operation: its agent is not idle",
        );
        let mut model = model(
            vec![
                AttentionLine::of(1_000, "one", ask),
                AttentionLine::of(2_000, "one", failed),
                AttentionLine::of(3_000, "one", ready()),
            ],
            &["one"],
        );
        let lines = model.output_view(20, 70).1;
        let shown: Vec<String> = lines.iter().map(text).collect();
        assert!(shown.len() >= 5, "{shown:#?}");
        // Continuations start under the headline, past time, glyph and number.
        let prefix = "00:00:01Z ".width() + 3 + "201".width() + 2;
        assert!(shown[1].starts_with(&" ".repeat(prefix)), "{shown:#?}");
        assert!(shown.iter().any(|line| line.contains("Removal refused")));
        assert!(shown.last().unwrap().contains("ready to merge"));
        assert!(shown.last().unwrap().ends_with('…'));
    }

    #[test]
    fn a_worktree_saying_the_same_thing_again_is_one_row_with_a_count() {
        let mut model = model(
            vec![
                AttentionLine::of(1_000, "one", ready()),
                AttentionLine::of(2_000, "two", FeedEvent::Removed),
                AttentionLine::of(3_000, "one", ready()),
                AttentionLine::of(4_000, "one", ready()),
                AttentionLine::of(5_000, "two", FeedEvent::Removed),
            ],
            &["one", "two"],
        );
        let shown: Vec<String> = model.output_view(10, 100).1.iter().map(text).collect();
        assert_eq!(shown.len(), 2, "{shown:#?}");
        assert!(
            shown[0].starts_with("00:00:04Z") && shown[0].contains("ready to merge  ×3"),
            "{shown:#?}"
        );
        assert!(
            shown[1].starts_with("00:00:05Z") && shown[1].contains("removed  ×2"),
            "{shown:#?}"
        );
        // Something else from the same worktree in between keeps them apart.
        let mut model = self::model(
            vec![
                AttentionLine::of(1_000, "one", ready()),
                AttentionLine::of(2_000, "one", FeedEvent::DevCrashed),
                AttentionLine::of(3_000, "one", ready()),
            ],
            &["one"],
        );
        assert_eq!(model.output_view(10, 100).1.len(), 3);
    }

    #[test]
    fn the_selected_worktrees_lines_are_filled_and_the_rest_are_not() {
        let mut model = model(
            vec![
                AttentionLine::of(1_000, "one", ready()),
                AttentionLine::of(2_000, "two", FeedEvent::Removed),
                AttentionLine::of(
                    3_000,
                    "issues",
                    FeedEvent::Issue {
                        id: "COZ-2".into(),
                        from: "In Review".into(),
                        to: "Completed".into(),
                    },
                ),
            ],
            &["one", "two", "six"],
        );
        model.selected = Some(0);
        let lines = model.output_view(10, 80).1;
        let filled = |line: &Line<'_>| {
            line.spans
                .iter()
                .skip(1)
                .all(|span| span.style.bg == Some(theme::SELECTED_BG))
        };
        assert!(filled(&lines[0]));
        let cells: usize = lines[0].spans.iter().map(|span| span.content.width()).sum();
        assert_eq!(cells, 79, "filled edge to edge: {:?}", lines[0]);
        assert!(lines[1].spans.iter().all(|span| span.style.bg.is_none()));
        // A tracker line belongs to the row working on that issue.
        assert!(!filled(&lines[2]));
        model.selected = Some(2);
        let lines = model.output_view(10, 80).1;
        assert!(!filled(&lines[0]));
        assert!(filled(&lines[2]));
    }

    #[test]
    fn a_worktree_is_named_by_its_number_even_once_removed_and_a_source_by_its_words() {
        use super::{Who, worktree_name};
        let row = BoardRow {
            key: "a-very-long-worktree-slug".into(),
            slug: "a-very-long-worktree-slug".into(),
            number: Some(7),
            ..Default::default()
        };
        assert_eq!(
            worktree_name(Some(&row), None, "a-very-long-worktree-slug"),
            Who::Number(7)
        );
        assert_eq!(worktree_name(None, Some(42), "gone"), Who::Number(42));
        assert_eq!(
            worktree_name(None, None, "deploy probe"),
            Who::Words("deploy probe")
        );
        let mut model = model(
            vec![
                AttentionLine {
                    number: Some(42),
                    ..AttentionLine::of(
                        1_000,
                        "a-removed-worktree-with-a-long-slug",
                        FeedEvent::Removed,
                    )
                },
                AttentionLine::of(
                    2_000,
                    "deploy probe",
                    FeedEvent::notice("WARN", "probe failing"),
                ),
                AttentionLine::of(3_000, "one", ready()),
            ],
            &["one"],
        );
        let shown: Vec<String> = model.output_view(10, 100).1.iter().map(text).collect();
        // Numbers right-align with the words column; no slug is shown or cut.
        assert!(shown[0].contains("            42  removed"), "{shown:#?}");
        assert!(
            shown[1].contains("deploy probe  probe failing"),
            "{shown:#?}"
        );
        assert!(
            shown[2].contains("           201  ready to merge"),
            "{shown:#?}"
        );
        assert!(
            shown.iter().all(|line| !line.contains("a-removed")),
            "{shown:#?}"
        );
    }

    #[test]
    fn a_long_headline_starts_the_body_on_the_next_row_and_loses_none_of_it() {
        let failed = FeedEvent::notice(
            "ERROR",
            "Removal refused, nothing was changed: refusing lifecycle operation: its agent is not idle",
        );
        let mut model = model(
            vec![AttentionLine::of(1_000, "landed-dirty", failed)],
            &["landed-dirty"],
        );
        let shown: Vec<String> = model.output_view(20, 52).1.iter().map(text).collect();
        assert!(shown[0].contains("Removal refused"), "{shown:#?}");
        let body = shown[1..]
            .iter()
            .map(|line| line.trim())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            body, "refusing lifecycle operation: its agent is not idle",
            "{shown:#?}"
        );
    }
}
