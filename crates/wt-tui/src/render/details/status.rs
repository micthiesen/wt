//! The work status block: the status header line and the note beneath it.

use super::*;

/// The status banner and the owed block for tests that read them without a
/// pane width.
#[cfg(test)]
pub(crate) fn work_status_lines(row: &BoardRow) -> Vec<Line<'static>> {
    let mut lines = work_status_block(row, 200);
    lines.extend(owes_block(row, &Times::new(), 200));
    lines
}

/// Full-width status banner: the header, then the note behind its rail.
/// What the row owes is listed after the facts ([`owes_block`]); the
/// header only counts it.
pub(super) fn work_status_block(row: &BoardRow, width: usize) -> Vec<Line<'static>> {
    let header = status_header(row);
    let mut lines = header
        .as_ref()
        .map(|(items, _)| wrap_items(items.clone(), width))
        .unwrap_or_default();
    if let Some((_, color)) = header
        && let Some(note) = row
            .work
            .as_ref()
            .and_then(|work| work.record.as_ref())
            .and_then(|record| record.note.as_deref())
    {
        lines.extend(note_lines(note, color, width));
    }
    lines
}

/// The banner's first line, as the items its ` · ` separators join, and its
/// color. A landed row reads from where it stands with what it owes; until
/// then the asserted state and the gate say where the row is.
fn status_header(row: &BoardRow) -> Option<(Vec<Spans>, ratatui::style::Color)> {
    let work = row.work.as_ref();
    let record = work.and_then(|work| work.record.as_ref());
    let effective = work.and_then(|work| work.effective_state);
    let derived = work.is_some_and(|work| work.derived);
    let (glyph, text, color) = match row.owed_phase {
        Some(phase) => phase_header(phase, row.owed_block, &row.owes),
        None => {
            let (work, effective) = (work?, effective?);
            // A gate outlives a change of state: a row gated while it is
            // still being worked on reads as `wt status` and `wt fleet` say
            // it, blocked, with the state beside it.
            let gated = record
                .and_then(|record| record.blocked_on.as_deref())
                .is_some_and(|gate| !gate.is_empty());
            if work.blocked || (gated && !derived) {
                let state = record.map_or(effective, |record| record.state);
                (
                    glyphs::OWED_GATE,
                    format!("blocked · {}", state.as_str()),
                    theme::WARN,
                )
            } else if derived {
                (
                    banner_glyph(effective),
                    format!("{} · live", effective.as_str()),
                    badges::work_state_color(effective),
                )
            } else {
                (
                    banner_glyph(effective),
                    effective.as_str().to_owned(),
                    badges::work_state_color(effective),
                )
            }
        }
    };
    // A babysat row wears the carriage its list marker does, in the
    // status colour.
    let glyph = if row.owed_phase.is_none() && badges::babysitting(row) {
        glyphs::BABY
    } else {
        glyph
    };
    let phase = vec![
        Span::styled(format!("{glyph} "), theme::fg(color)),
        Span::styled(text, theme::bold(color)),
    ];
    // A landed row that asks for a person leads with the ask, in the red
    // its marker wears: what it owes follows, and a green `done` must not
    // be the first thing read on a row that waits on someone.
    let asks = badges::LandedNeed::of(row) == Some(badges::LandedNeed::Human);
    let (mut header, color) = if asks {
        let red = badges::LandedNeed::Human.color();
        let state = WorkState::NeedsHuman;
        let text = if derived {
            format!("{} · live", state.as_str())
        } else {
            state.as_str().to_owned()
        };
        let ask = vec![
            Span::styled(format!("{} ", banner_glyph(state)), theme::fg(red)),
            Span::styled(text, theme::bold(red)),
        ];
        (vec![ask, phase], red)
    } else {
        (vec![phase], color)
    };
    // Someone is still at work on a landed row.
    if row.owed_phase.is_some()
        && let Some(state @ (WorkState::Working | WorkState::Review)) = effective
    {
        header.push(vec![Span::styled(
            state.as_str(),
            theme::fg(badges::work_state_color(state)),
        )]);
    }
    // The review stamp trails the line, hollow once the head has moved.
    let stamp = badges::stamp(row).map(|(stamp, current)| {
        let glyph = if current {
            crate::glyphs::STAR
        } else {
            crate::glyphs::STAR_OUTLINE
        };
        vec![Span::styled(
            format!("{glyph}  {}", stamp.skill),
            theme::dim(),
        )]
    });
    // What a landed row owes is all it has left to say: the claim's risk
    // and age were about a merge that has happened.
    if row.owed_phase.is_some() {
        let verify = badges::verify_of(&row.verify, &row.owes);
        // The list below already names an open check: the header adds
        // only what it cannot, checks closed and a held release.
        if row.owed_phase == Some(wt_core::OwedPhase::Done) || verify.done > 0 || verify.blocking {
            let (text, color) = badges::verify_sentence(&verify, verify.open());
            header.push(vec![Span::styled(text, theme::fg(color))]);
        }
        header.extend(stamp);
        return Some((header, color));
    }
    // In the risk's colour, not the state's: a high-risk `ready` must not
    // read as all green.
    if let Some(risk) = record.and_then(|record| record.risk) {
        header.push(badges::risk_token(risk));
    }
    if let Some(age) = work
        .and_then(|work| work.age.as_ref())
        .filter(|_| !derived || record.is_some())
    {
        header.push(vec![Span::styled(format!("{age} ago"), theme::dim())]);
    }
    if work.is_some_and(|work| work.stale == Some(true)) && !derived {
        header.push(vec![Span::styled("commits since", theme::fg(theme::WARN))]);
    }
    // The list itself is below the facts: say that there is one.
    if !row.owes.is_empty() {
        header.push(vec![Span::styled(
            format!("owes {}", row.owes.len()),
            theme::dim(),
        )]);
    }
    header.extend(stamp);
    Some((header, color))
}

/// A landed row's header: that something is due and how much, what it
/// waits on and how much it owes, or that it is done.
fn phase_header(
    phase: wt_core::OwedPhase,
    block: Option<crate::OwedBlock>,
    owes: &[OwedView],
) -> (&'static str, String, ratatui::style::Color) {
    let overdue = owes.iter().any(|item| item.overdue);
    match phase {
        // The list right below says what is due; the header counts.
        wt_core::OwedPhase::Due => {
            let due = owes.iter().filter(|item| item.due()).count();
            let waiting = owes.len() - due;
            let text = match (due, waiting) {
                (0 | 1, 0) => "due".to_owned(),
                (0 | 1, _) => format!("due · {waiting} waiting"),
                (_, 0) => format!("{due} due"),
                _ => format!("{due} due · {waiting} waiting"),
            };
            (
                glyphs::OWED_DUE,
                text,
                if overdue { theme::ERR } else { theme::WARN },
            )
        }
        wt_core::OwedPhase::Waiting => {
            // What it waits on, as the list's blocks name it; the items
            // below say the rest.
            let what = block.map_or("waiting", waiting_words);
            (
                glyphs::OWED_CLOCK,
                format!("{what} · {} owed", owes.len()),
                if overdue { theme::ERR } else { theme::FG_MID },
            )
        }
        wt_core::OwedPhase::Done => (glyphs::OWED_DONE, "done".to_owned(), theme::OK),
    }
}

/// What a landed row with nothing due waits on, as its header and the
/// Landed block's pane both name it.
fn waiting_words(block: crate::OwedBlock) -> &'static str {
    match block {
        crate::OwedBlock::WaitingStaging => "waiting for staging",
        crate::OwedBlock::WaitingProduction => "waiting for production",
        crate::OwedBlock::Scheduled => "scheduled",
        crate::OwedBlock::WaitingOther => "waiting on other work",
        crate::OwedBlock::Due | crate::OwedBlock::Done => "waiting",
    }
}

/// The banner's circle: hollow for todo, solid otherwise.
fn banner_glyph(state: WorkState) -> &'static str {
    if state == WorkState::Todo {
        glyphs::OWED_WAITING
    } else {
        glyphs::OWED_DUE
    }
}

/// The note behind a state-colored rail. Structured `LABEL:` sections line
/// up under a hanging indent; `ASK` wears the rail's colour, `REVERT` reads
/// green when safe and red when not, `OPS: none` recedes, and `UNTESTED`
/// warns.
pub(super) fn note_lines(
    note: &str,
    color: ratatui::style::Color,
    width: usize,
) -> Vec<Line<'static>> {
    part_lines(
        split_note_sections(note),
        &Span::styled("│ ", theme::fg(color)),
        color,
        (theme::FG_MID, theme::FG_MID),
        width,
    )
}

#[cfg(test)]
#[path = "status_tests.rs"]
mod tests;
