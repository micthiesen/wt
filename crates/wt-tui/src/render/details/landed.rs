//! The pane for the Landed section: rows grouped by what they still need.

use super::*;

/// Cells the Landed pane's landing-age column takes: a gap and the age.
const LANDED_AGE_CELLS: usize = 5;

/// Narrowest pane that keeps the landing-age column.
const LANDED_AGE_MIN_WIDTH: usize = 56;

/// The Landed block's pane: the counts its header shows, then its rows as
/// the block draws them ([`super::list::landed_row_lines`]: prefix, title,
/// what each waits for, glyphs) under a heading for what they need, most
/// urgent first, each with how long ago it landed. What sets it apart from
/// the block is what a person deciding what to act on or clean up asks:
/// the done group says how many `c` would remove, and a done row `c` would
/// keep says why beneath it. A short pane gives up those reasons, then the
/// headings (the rows then run most urgent first in one list), then folds
/// rows into `+N more`, as other section panes do; `V` adds what each row
/// owes beneath it and the pane scrolls.
pub(super) fn landed_lines(
    section: &BoardSection,
    model: &Model,
    width: usize,
    height: usize,
) -> Vec<Line<'static>> {
    let board = &model.board;
    let times = &board.history_times;
    let expanded = model.details_expanded;
    let mut members: Vec<&BoardRow> = section
        .rows
        .iter()
        .filter_map(|&index| board.rows.get(index))
        .collect();
    let group_of = |row: &BoardRow| {
        landed_kind(row).map_or(LANDED_GROUPS.len(), |kind| {
            LANDED_GROUPS
                .iter()
                .position(|candidate| *candidate == kind)
                .unwrap_or(LANDED_GROUPS.len())
        })
    };
    // Grouped by what each needs; inside a group, by what it waits in and
    // then in the block's landing order.
    members.sort_by_key(|row| (group_of(row), landed_rank(row)));
    let states = landed_summary(&members, &board.display, width, summary_lines(height));
    let mut layout = section_layout(members.len().max(1), states.len(), 0, height);
    if expanded {
        layout.room = usize::MAX;
    }

    let ages = width >= LANDED_AGE_MIN_WIDTH;
    let row_width = if ages {
        width - LANDED_AGE_CELLS
    } else {
        width
    };
    let now = now_ms();
    let rows: Vec<Line<'static>> = super::list::landed_row_lines(model, &members, row_width)
        .into_iter()
        .zip(&members)
        .map(|(line, row)| {
            // The list never draws a pane this narrow; the pane may be.
            let mut line = fit_line(line.spans, row_width);
            if ages {
                let age = row
                    .git
                    .landed_at_ms
                    .map(|at| super::text::age(at, now))
                    .unwrap_or_default();
                let used = line.width();
                line.spans.push(Span::styled(
                    format!(
                        "{}{age:>w$}",
                        " ".repeat(row_width.saturating_sub(used)),
                        w = LANDED_AGE_CELLS
                    ),
                    theme::dim(),
                ));
            }
            line
        })
        .collect();
    // Why `c` keeps a done row, beneath it.
    let kept: Vec<Option<String>> = members
        .iter()
        .map(|row| {
            (landed_kind(row) == Some(3))
                .then(|| crate::cleanup::kept_phrase(board, row))
                .flatten()
        })
        .collect();
    let mut groups: Vec<(usize, Vec<usize>)> = Vec::new();
    for (index, row) in members.iter().enumerate() {
        let group = group_of(row);
        match groups.last_mut() {
            Some((last, indexes)) if *last == group => indexes.push(index),
            _ => groups.push((group, vec![index])),
        }
    }
    let notes = kept.iter().flatten().count();
    let headings = groups.len();
    let grouped = members.len() + headings <= layout.room;
    let with_reasons = grouped && members.len() + headings + notes <= layout.room;

    let mut lines = Vec::new();
    if layout.states {
        lines.extend(states);
    }
    if layout.gaps && !lines.is_empty() {
        lines.push(Line::default());
    }
    if members.is_empty() {
        lines.push(Line::styled("no worktrees", theme::dim()));
    }
    // Under the title, as the block's rows draw their prefix.
    let indent = badges::prefix_cells(
        super::list::shows_ids(row_width) && board.rows.iter().any(|row| row.id.is_some()),
    );
    let row_extras = |lines: &mut Vec<Line<'static>>, index: usize, reasons: bool| {
        if reasons && let Some(phrase) = &kept[index] {
            lines.extend(wrap_under(
                vec![Span::raw(" ".repeat(indent))],
                vec![Span::styled(format!("kept: {phrase}"), theme::dim())],
                width,
            ));
        }
        if expanded {
            lines.extend(row_note_lines(&row_notes(members[index], times), width));
        }
    };
    if grouped {
        for (position, (group, indexes)) in groups.iter().enumerate() {
            let mut heading = landed_heading(*group, indexes, &members, &kept);
            // The age column says what it is once, on the first heading.
            let label = "landed";
            let used = spans_width(&heading);
            if ages && position == 0 && used + 1 + label.len() <= width {
                heading.push(Span::raw(" ".repeat(width - used - label.len())));
                heading.push(Span::styled(label, theme::dim()));
            }
            lines.push(fit_line(heading, width));
            for &index in indexes {
                lines.push(rows[index].clone());
                row_extras(&mut lines, index, with_reasons);
            }
        }
    } else {
        let shown = fold_rows(members.len(), layout.room).min(members.len());
        for (index, row) in rows.iter().enumerate().take(shown) {
            lines.push(row.clone());
            row_extras(&mut lines, index, false);
        }
        if shown < members.len() {
            lines.push(Line::styled(
                format!("+{} more", members.len() - shown),
                theme::dim(),
            ));
        }
    }
    if layout.gaps {
        lines.push(Line::default());
    }
    let notes = members.iter().any(|row| !row_notes(row, times).is_empty());
    let keys = section_keys(section, &members, true, notes.then_some(expanded));
    lines.push(key_line(&keys, width));
    // A pane narrower than a prefix still draws inside itself.
    lines
        .into_iter()
        .map(|line| fit_line(line.spans, width))
        .collect()
}

/// A group's heading in the Landed pane: what its rows need, in the colour
/// the counts give it, and for the done group how many `c` would remove.
fn landed_heading(
    group: usize,
    indexes: &[usize],
    members: &[&BoardRow],
    kept: &[Option<String>],
) -> Spans {
    let Some(&kind) = LANDED_GROUPS.get(group) else {
        return vec![Span::styled("other", theme::dim())];
    };
    let overdue = indexes
        .iter()
        .any(|&index| members[index].owes.iter().any(|item| item.overdue));
    let (words, color) = match kind {
        0 => ("needs you", badges::LandedNeed::Human.color()),
        1 if overdue => ("due, overdue", theme::ERR),
        1 => ("due", theme::WARN),
        2 => ("waiting", theme::FG_MID),
        3 => ("done", theme::FG_MID),
        4 => ("removal failed", theme::ERR),
        _ => ("removing", theme::FG_MID),
    };
    let mut spans = vec![Span::styled(words, theme::fg(color))];
    if kind == 3 {
        let safe = indexes
            .iter()
            .filter(|&&index| kept[index].is_none())
            .count();
        let said = match safe {
            0 => " · none safe to remove yet".to_owned(),
            safe if safe == indexes.len() => format!(" · all {safe} safe to remove (c)"),
            safe => format!(" · {safe} of {} safe to remove (c)", indexes.len()),
        };
        spans.push(Span::styled(said, theme::dim()));
    }
    spans
}

/// Where a landed row sorts in its pane: one that asks for a person first,
/// then by the block it waits in, most urgent first, with a failed removal
/// beside what is due and a removal in flight last.
fn landed_rank(row: &BoardRow) -> usize {
    let blocks = crate::OwedBlock::ALL.len();
    match &row.removal {
        Some(removal) if removal.error.is_some() => 1,
        Some(_) => blocks + 2,
        None if super::list::being_removed(row) => blocks + 2,
        // A row that asks for a person leads, whatever it owes.
        None if badges::LandedNeed::of(row) == Some(badges::LandedNeed::Human) => 0,
        None => {
            1 + row.owed_block.map_or(blocks, |block| {
                crate::OwedBlock::ALL
                    .iter()
                    .position(|candidate| *candidate == block)
                    .unwrap_or(blocks)
            })
        }
    }
}

/// What a row in the Landed block comes to, as its pane counts and groups
/// it: 0 asks for a person, 1 has something due, 2 waits, 3 is done, 4 its
/// removal failed, 5 it is being removed. A row that asks for a person is
/// that alone, whatever it owes.
fn landed_kind(row: &BoardRow) -> Option<usize> {
    if let Some(removal) = &row.removal {
        return Some(if removal.error.is_some() { 4 } else { 5 });
    }
    if super::list::being_removed(row) {
        return Some(5);
    }
    let block = row.owed_block?;
    if badges::LandedNeed::of(row) == Some(badges::LandedNeed::Human) {
        return Some(0);
    }
    Some(match block {
        crate::OwedBlock::Due => 1,
        crate::OwedBlock::Done => 3,
        _ => 2,
    })
}

/// The word each [`landed_kind`] is counted by.
const LANDED_WORDS: [&str; 6] = [
    "needs you",
    "due",
    "waiting",
    "done",
    "removal failed",
    "removing",
];

/// The order the Landed pane groups kinds in: what needs a person, a failed
/// removal and what is due first; rows on their way out last.
const LANDED_GROUPS: [usize; 6] = [0, 4, 1, 2, 3, 5];

/// The Landed pane counts what its header counts, with the glyphs its rows
/// wear, plus the rows on their way out.
fn landed_summary(
    members: &[&BoardRow],
    policy: &DisplayPolicy,
    width: usize,
    wrap_lines: usize,
) -> Vec<Line<'static>> {
    // Each count wears the marker its rows wear in the list (the merge or
    // production glyph in the colour of what the rows need), taken from
    // its most urgent row: an overdue one, if any, for what is due.
    let kind = landed_kind;
    let mut counts = [0usize; 6];
    let mut marks: [Option<(badges::Badge, bool)>; 6] = [None; 6];
    for row in members {
        let Some(kind) = kind(row) else { continue };
        counts[kind] += 1;
        let overdue = row.owes.iter().any(|item| item.overdue);
        if marks[kind].is_none_or(|(_, was)| overdue && !was) {
            marks[kind] = Some((badges::marker(row, policy), overdue));
        }
    }
    let words = LANDED_WORDS;
    let pieces: Vec<_> = (0..6)
        .filter(|&kind| counts[kind] > 0)
        .filter_map(|kind| {
            let (mark, _) = marks[kind]?;
            // Only what asks for someone, is due or failed is loud in
            // words too.
            let text = if matches!(kind, 0 | 1 | 4) {
                mark.color
            } else {
                theme::FG_MID
            };
            Some((
                mark.glyph,
                mark.color,
                counts[kind],
                if kind == 0 {
                    badges::needs_you(counts[kind]).to_owned()
                } else {
                    words[kind].to_owned()
                },
                text,
            ))
        })
        .collect();
    count_lines(&pieces, width, wrap_lines)
}

#[cfg(test)]
#[path = "landed_tests.rs"]
mod tests;
