//! The notes inbox (`F`): the notes waiting for a row's agent, oldest
//! first, each with how long it has waited. While a note is being written
//! the same list stays in view above the textarea, without a cursor.
use ratatui::{
    Frame,
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::Paragraph,
};
use unicode_width::UnicodeWidthStr;

use super::{Modal, fit_spans, hint, scrollbar};
use crate::{
    Board, NoteView, badges, glyphs,
    render::text::{now_ms, truncate_end, wrap},
    theme,
};

/// What every inbox says under its row's name.
const HOW: &str = "Handed to the agent with its next prompt. Nothing is started or interrupted.";
const EMPTY: &str = "No notes waiting.";
/// Cells before a note's text: the cursor, its age and a gap.
const LEAD: usize = 8;
/// The content width the inbox asks for and the widest it grows.
const NARROWEST: usize = 52;
const WIDEST: usize = 88;

pub(super) enum Cursor<'a> {
    /// The inbox has the keys.
    On {
        selected: Option<&'a str>,
        armed: Option<&'a str>,
    },
    /// The textarea under it has the keys.
    Writing,
}

pub(super) fn draw(frame: &mut Frame<'_>, area: Rect, board: &Board, key: &str, cursor: Cursor) {
    if area.height < 5 {
        return;
    }
    let row = board.rows.iter().find(|row| row.key == key);
    let notes = row.map_or(&[][..], |row| row.notes.as_slice());
    let (at, armed) = match cursor {
        Cursor::On { selected, armed } => (
            Some(
                selected
                    .and_then(|id| notes.iter().position(|note| note.id == id))
                    .unwrap_or(0),
            ),
            armed.and_then(|id| notes.iter().position(|note| note.id == id)),
        ),
        Cursor::Writing => (None, None),
    };
    let hints = match (&cursor, armed) {
        (Cursor::Writing, _) => Vec::new(),
        (_, Some(_)) => vec![
            hint("d", "delete this note"),
            hint("any other key", "keep it"),
        ],
        _ if notes.is_empty() => vec![hint("a", "add a note"), hint("esc / q / F", "close")],
        _ => vec![
            hint("j/k", "move"),
            hint("a", "add"),
            hint("d d", "delete"),
            hint("esc / q / F", "close"),
        ],
    };
    let modal = Modal::new("Notes", hints);
    let modal = if armed.is_some() {
        modal.border(theme::WARN)
    } else {
        modal
    };
    let desired = notes
        .iter()
        .flat_map(|note| note.text.lines())
        .map(|line| LEAD + line.width())
        .max()
        .unwrap_or(0)
        .clamp(NARROWEST, WIDEST);
    let now = now_ms() as i64;
    let build = |width: usize| {
        let mut head = header(
            row.map(|row| (row.id, row.title.as_str(), row.slug.as_str())),
            key,
            width,
        );
        head.extend(
            wrap(HOW, width)
                .into_iter()
                .map(|line| Line::styled(line, theme::dim())),
        );
        head.push(Line::default());
        let entries: Vec<Vec<Line<'static>>> = notes
            .iter()
            .enumerate()
            .map(|(index, note)| entry(note, now, at == Some(index), armed == Some(index), width))
            .collect();
        (head, entries)
    };
    let rows = |head: &[Line<'_>], entries: &[Vec<Line<'_>>]| {
        head.len() + entries.iter().map(Vec::len).sum::<usize>().max(1)
    };
    // Laid out in the width the frame gets for the unwrapped text.
    let width = modal.place(area, desired, 1, false).width.saturating_sub(4) as usize;
    let (head, entries) = build(width.max(LEAD + 1));
    let outer = modal.place(area, desired, rows(&head, &entries), false);
    let body = modal.draw(frame, area, outer);
    let (width, visible) = (body.width as usize, body.height as usize);
    if visible == 0 || width == 0 {
        return;
    }
    let (head, entries) = build(width.max(LEAD + 1));
    // The row's name gives way before the notes do.
    let head: Vec<Line<'static>> = if visible > head.len() {
        head
    } else {
        Vec::new()
    };
    let room = visible - head.len();
    let total: usize = entries.iter().map(Vec::len).sum();
    // The cursor's note stays whole in view; while writing, the newest.
    let (first, end) = match at {
        Some(at) => {
            let first: usize = entries[..at.min(entries.len())].iter().map(Vec::len).sum();
            (first, first + entries.get(at).map_or(0, Vec::len))
        }
        None => (total, total),
    };
    let skipped = end
        .saturating_sub(room)
        .min(first)
        .min(total.saturating_sub(room));
    let mut lines = head;
    if entries.is_empty() {
        lines.push(Line::styled(EMPTY, theme::dim()));
    }
    lines.extend(entries.into_iter().flatten().skip(skipped).take(room));
    frame.render_widget(Paragraph::new(lines), body);
    scrollbar(frame, outer, modal.border, total, skipped, room);
}

/// The row the inbox belongs to: its ID and title, as the history header
/// names it.
fn header(
    row: Option<(Option<wt_core::WorktreeId>, &str, &str)>,
    key: &str,
    width: usize,
) -> Vec<Line<'static>> {
    let (id, title, slug) = row.unwrap_or((None, "", key));
    let mut spans = badges::id_lead(id.map(|id| id.to_string()), false, theme::id(Style::new()));
    let named = if title.is_empty() { slug } else { title };
    spans.push(Span::styled(
        named.to_owned(),
        theme::bold(theme::FG_BRIGHT),
    ));
    vec![Line::from(fit_spans(spans, width, Style::new()))]
}

fn entry(
    note: &NoteView,
    now: i64,
    selected: bool,
    armed: bool,
    width: usize,
) -> Vec<Line<'static>> {
    // A note the store has not answered for has no time yet.
    let age = if note.id.is_empty() {
        "new".to_owned()
    } else {
        wt_core::age(now - note.at_ms)
    };
    let text_style = if armed {
        theme::fg(theme::WARN)
    } else if selected {
        theme::fg(theme::FG_BRIGHT)
    } else {
        theme::fg(theme::FG)
    };
    let room = width.saturating_sub(LEAD).max(1);
    let mut lines = Vec::new();
    for text in note.text.lines().flat_map(|line| wrap(line, room)) {
        let lead = if !lines.is_empty() {
            vec![Span::raw(" ".repeat(LEAD))]
        } else {
            let marker = match (armed, selected) {
                (true, _) => Span::styled(format!("{} ", glyphs::TRASH), theme::fg(theme::WARN)),
                (false, true) => Span::styled("› ", theme::bold(theme::ACCENT)),
                (false, false) => Span::raw("  "),
            };
            vec![
                marker,
                Span::styled(format!("{:>4}  ", truncate_end(&age, 4)), theme::dim()),
            ]
        };
        let mut spans = lead;
        spans.push(Span::styled(text, text_style));
        let mut spans = fit_spans(spans, width, Style::new());
        if selected {
            for span in &mut spans {
                span.style = span.style.bg(theme::SELECTED_BG);
            }
        }
        lines.push(Line::from(spans));
    }
    lines
}
