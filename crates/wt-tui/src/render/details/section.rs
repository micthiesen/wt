//! The pane for a folded section: its counts, members, row notes and keys.

use super::*;

/// A section header's pane is a roll call: the counts of its rows, one line
/// per row (its marker, its title and the one status the section is about),
/// and the keys. `height` is the pane's content height; when it is short
/// the pane gives up, in order, the facts line, its blank lines and the
/// counts before it shows no row, and rows past what fits fold into a
/// `+N more` line. With `expanded` (`V`) each row that has something to
/// add says it beneath itself in full ([`row_notes`]) and the pane scrolls.
pub(super) fn section_lines(
    section: &BoardSection,
    model: &Model,
    width: usize,
    height: usize,
) -> Vec<Line<'static>> {
    if section.key == crate::LANDED_SECTION {
        return landed_lines(section, model, width, height);
    }
    let board = &model.board;
    let policy = &board.display;
    let expanded = model.details_expanded;
    let members: Vec<&BoardRow> = section
        .rows
        .iter()
        .filter_map(|&index| board.rows.get(index))
        .collect();
    let count_lines = summary_lines(height);
    let (states, facts) = section_summary(&members, policy, width, count_lines);
    let rows = members.len().max(1);
    let mut layout = section_layout(rows, states.len(), facts.len(), height);
    if expanded {
        // Every row and its notes are drawn and the pane scrolls; the head
        // stays what a pane this short keeps, so the notes start in view.
        layout.room = usize::MAX;
    }
    // A short pane that drops the facts still says what is blocked on you.
    let blocked = if layout.facts {
        Vec::new()
    } else {
        blocked_items(&members)
    };
    let shown = fold_rows(rows, layout.room).min(members.len());
    let mut lines = Vec::new();
    if layout.states {
        lines.extend(states);
    }
    if layout.facts {
        lines.extend(facts);
    }
    if layout.gaps && !lines.is_empty() {
        lines.push(Line::default());
    }
    if members.is_empty() {
        lines.push(Line::styled("no worktrees", theme::dim()));
    }
    let shown_rows = &members[..shown];
    let row_lines = member_lines(shown_rows, policy, width);
    let times = &board.history_times;
    for (row, line) in shown_rows.iter().zip(row_lines) {
        lines.push(line);
        if expanded {
            lines.extend(row_note_lines(&row_notes(row, times), width));
        }
    }
    let mut blocked = Some(blocked).filter(|items| !items.is_empty());
    if shown < members.len() {
        let mut more = vec![Span::styled(
            format!("+{} more", members.len() - shown),
            theme::dim(),
        )];
        for item in blocked.take().into_iter().flatten() {
            more.push(Span::styled(" · ", theme::dim()));
            more.extend(item);
        }
        lines.push(fit_line(more, width));
    }
    if layout.gaps {
        lines.push(Line::default());
    }
    let notes = members.iter().any(|row| !row_notes(row, times).is_empty());
    let keys = section_keys(section, &members, false, notes.then_some(expanded));
    // The counts of what is blocked go on the key line, which is always on
    // screen, when no other line on screen says them: every row fits but the
    // facts did not, or the notes scroll past the pane's height.
    let overflows = expanded && lines.len() + 1 + usize::from(height > 3) > height;
    let counts = if expanded {
        overflows.then(|| blocked_items(&members))
    } else {
        blocked
    }
    .unwrap_or_default();
    lines.push(key_line_with(&keys, counts, width));
    lines
}

/// The key line with `counts` after its first two keys (`tab` and `V`),
/// dropping whole items from the end to fit.
fn key_line_with(keys: &[&str], counts: Vec<Spans>, width: usize) -> Line<'static> {
    let lead = keys.len().min(2);
    let items: Vec<Spans> = keys[..lead]
        .iter()
        .map(|text| key_chip(text))
        .chain(counts)
        .chain(keys[lead..].iter().map(|text| key_chip(text)))
        .collect();
    let mut spans: Spans = Vec::new();
    for item in items {
        let separator = usize::from(!spans.is_empty()) * 3;
        if spans_width(&spans) + separator + spans_width(&item) > width {
            break;
        }
        if separator > 0 {
            spans.push(Span::styled(" · ", theme::dim()));
        }
        spans.extend(item);
    }
    if spans.is_empty() {
        return Line::styled(
            truncate_end(keys.first().copied().unwrap_or_default(), width),
            theme::dim(),
        );
    }
    Line::from(spans)
}

/// `N needs you` with the needs-human marker and `⊘ N gated` with the
/// gated slash, for the rows that wait on the person or on a merge gate.
fn blocked_items(members: &[&BoardRow]) -> Vec<Spans> {
    let asking = members
        .iter()
        .filter(|row| {
            row.work.as_ref().is_some_and(|work| {
                work.effective_state == Some(WorkState::NeedsHuman)
                    && work
                        .record
                        .as_ref()
                        .and_then(|record| record.note.as_deref())
                        .is_some_and(|note| !note.trim().is_empty())
            })
        })
        .count();
    let gated = members
        .iter()
        .filter(|row| {
            row.work
                .as_ref()
                .and_then(|work| work.record.as_ref())
                .and_then(|record| record.blocked_on.as_deref())
                .is_some_and(|gate| !gate.trim().is_empty())
        })
        .count();
    let mut items = Vec::new();
    for (count, glyph, color, words) in [
        (
            asking,
            badges::work_state_glyph(WorkState::NeedsHuman),
            badges::work_state_color(WorkState::NeedsHuman),
            badges::needs_you(asking),
        ),
        (gated, glyphs::SLASH, theme::WARN, "gated"),
    ] {
        if count > 0 {
            items.push(vec![
                Span::styled(glyph, theme::fg(color)),
                Span::styled(format!(" {count} {words}"), theme::fg(color)),
            ]);
        }
    }
    items
}

/// What a section pane of `height` keeps above and around its rows, and
/// the lines left for the rows.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct SectionLayout {
    pub(super) states: bool,
    facts: bool,
    /// The blank under the counts and the one above the keys.
    pub(super) gaps: bool,
    pub(super) room: usize,
}

/// The richest layout that still leaves room for its rows: everything while
/// [`SECTION_ROWS_KEPT`] rows fit, then without the facts, then without
/// the blank lines, then without the counts, each while one row (or the
/// `+N more` line) fits. `rows` is at least one, so a pane always says
/// what it holds.
pub(super) fn section_layout(
    rows: usize,
    states: usize,
    facts: usize,
    height: usize,
) -> SectionLayout {
    // The blank `render` puts on top, and the key line on the bottom row.
    let budget = height.saturating_sub(usize::from(height > 3) + 1);
    // `kept` rows, and a `+N more` line when some stay hidden.
    let rows_lines = |kept: usize| if rows > kept { kept + 1 } else { rows };
    let layouts = [
        (true, true, true, SECTION_ROWS_KEPT),
        (true, false, true, 1),
        (true, false, false, 1),
        (false, false, false, 0),
    ];
    let mut last = None;
    for (with_states, with_facts, gaps, kept) in layouts {
        let head = usize::from(with_states) * states + usize::from(with_facts) * facts;
        let fixed = head + if gaps { usize::from(head > 0) + 1 } else { 0 };
        let layout = SectionLayout {
            states: with_states,
            facts: with_facts,
            gaps,
            room: budget.saturating_sub(fixed),
        };
        if fixed + rows_lines(kept.min(rows)) <= budget {
            return layout;
        }
        last = Some(layout);
    }
    last.unwrap_or(SectionLayout {
        states: false,
        facts: false,
        gaps: false,
        room: 0,
    })
}

/// Rows a short section pane keeps before a `+N more` line, however
/// much the facts would take.
const SECTION_ROWS_KEPT: usize = 5;

/// How many of `rows` a section pane with `room` lines shows: all that
/// fit, or one fewer than fit beside a `+N more` line. With one line it is
/// the `+N more` line; with none, one row is still drawn and the pane
/// scrolls.
pub(super) fn fold_rows(rows: usize, room: usize) -> usize {
    if rows <= room {
        return rows;
    }
    match room {
        0 => 1.min(rows),
        room => room - 1,
    }
}

/// One thing a row adds beneath itself when the section pane is expanded:
/// a short label in its colour, then the text in full.
pub(crate) struct RowNote {
    label: String,
    color: ratatui::style::Color,
    text: String,
}

/// What `V` shows beneath a row in a section's pane: what holds it up or
/// what it still owes, in full, each in one place. The ask of a
/// needs-human row, the gate a row waits on, why its removal failed, the
/// checks failing on its open PR, and for a landed row each thing it still
/// owes with where. A row with none of these adds nothing; its own pane has
/// the rest (its work note, sessions, history).
pub(crate) fn row_notes(row: &BoardRow, times: &Times) -> Vec<RowNote> {
    let asked = row.work.as_ref().is_some_and(|work| {
        work.effective_state == Some(WorkState::NeedsHuman)
            && work
                .record
                .as_ref()
                .and_then(|record| record.note.as_deref())
                .is_some_and(|note| !note.trim().is_empty())
    });
    let mut notes = Vec::new();
    let mut note = |label: &str, color, text: &str| {
        let text = one_spaced(text);
        if !text.is_empty() {
            notes.push(RowNote {
                label: label.replace(' ', "\u{a0}"),
                color,
                text,
            });
        }
    };
    if let Some(removal) = &row.removal
        && let Some(error) = &removal.error
    {
        note("removal failed", theme::ERR, error);
    }
    if let Some(work) = &row.work
        && let Some(record) = &work.record
    {
        if work.effective_state == Some(WorkState::NeedsHuman)
            && let Some(ask) = record.note.as_deref()
        {
            // The label says what the ask's own label would.
            let ask = ask.trim();
            note("asks", theme::ERR, ask.strip_prefix("ASK:").unwrap_or(ask));
        }
        if let Some(gate) = record.blocked_on.as_deref() {
            note("gate", theme::WARN, gate);
        }
    }
    if let Some(pr) = row.pr.as_ref().filter(|pr| pr.is_open())
        && pr.checks == CheckState::Fail
        && !pr.failed_checks.is_empty()
    {
        note("failing", theme::ERR, &pr.failed_checks.join(", "));
    }
    // Why a live agent is not simply done: an open prompt the work note does
    // not already ask, an error it stopped on, or background work that will
    // start another turn by itself.
    for session in row.sessions.iter().filter(|session| session.live) {
        use wt_core::session_state::ListState;
        let state = session.session();
        let shows = match state.list_state() {
            ListState::AwaitingUser => !asked,
            ListState::Errored | ListState::Pending => true,
            _ => false,
        };
        if shows {
            let color = badges::session_color(&session.harness, &state);
            note("agent", color, &crate::session_state::words(&state, None));
        }
    }
    if row.owed_phase.is_some() {
        for item in &row.owes {
            let (_, color) = owed_mark(item);
            // The whole text: a headline is cut to one line by the host.
            let text = if item.what.trim().is_empty() {
                &item.headline
            } else {
                &item.what
            };
            note(&owed_label(item, times), color, text);
        }
    }
    notes
}

/// `notes` under a row's title, each wrapped at the pane's full width.
pub(super) fn row_note_lines(notes: &[RowNote], width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let inner = width.saturating_sub(MARKER_CELLS).max(1);
    for note in notes {
        let spans = vec![
            Span::styled(note.label.clone(), theme::fg(note.color)),
            Span::raw("  "),
            Span::styled(note.text.clone(), theme::fg(theme::FG_MID)),
        ];
        for line in wrap_spans(spans, inner) {
            let mut spans = vec![Span::raw(" ".repeat(MARKER_CELLS))];
            spans.extend(line.spans);
            lines.push(Line::from(spans));
        }
    }
    lines
}

/// Whether `V` would show more than the details pane shows now: a section
/// with a row that has notes. `render` records it for the key.
pub(super) fn expandable(model: &Model) -> bool {
    if model.selected_row().is_some() {
        return false;
    }
    model.selected_section().is_some_and(|section| {
        section
            .rows
            .iter()
            .filter_map(|&index| model.board.rows.get(index))
            .any(|row| !row_notes(row, &model.board.history_times).is_empty())
    })
}

/// Lines the counts at the top may wrap over before they give up their
/// words: none to spare in a short pane, more as it grows.
pub(super) fn summary_lines(height: usize) -> usize {
    match height {
        0..12 => 1,
        12..24 => 2,
        _ => 3,
    }
}

/// One row of a section's pane: the marker the list gives it, its title,
/// and `right` against the right edge. A row on its way out is crossed out
/// as in the list.
fn member_line(
    row: &BoardRow,
    label: &str,
    policy: &DisplayPolicy,
    right: Spans,
    width: usize,
) -> Line<'static> {
    let marker = badges::marker(row, policy);
    let right_cells = spans_width(&right);
    let gap = if right_cells > 0 { MEMBER_GAP } else { 0 };
    // The title takes everything the status columns, flush right as in the
    // list, leave.
    let ids = (row.id.is_some() || row.hosted_id.is_some()) && super::list::shows_ids(width);
    let room = width.saturating_sub(badges::prefix_cells(ids) + gap + right_cells);
    let label = truncate_end(label, room);
    let pad = room.saturating_sub(label.width()) + gap;
    let title = if super::list::being_removed(row) {
        theme::dim().add_modifier(Modifier::CROSSED_OUT)
    } else {
        theme::fg(theme::FG)
    };
    // As the list draws it: another repository's ID in the remote colour.
    let mut spans = match &row.hosted_id {
        Some(hosted) => badges::hosted_prefix(
            marker.glyph,
            theme::fg(marker.color),
            Some(hosted),
            ids,
            if super::list::being_removed(row) {
                theme::dim()
            } else {
                theme::fg(badges::REMOTE_HOST.color)
            },
        ),
        None => badges::prefix(
            marker.glyph,
            theme::fg(marker.color),
            row.id,
            ids,
            if super::list::being_removed(row) {
                theme::dim()
            } else {
                theme::id(ratatui::style::Style::new())
            },
        ),
    }
    .to_vec();
    spans.extend([Span::styled(label, title), Span::raw(" ".repeat(pad))]);
    spans.extend(right);
    fit_line(spans, width)
}

/// Cells of a row's marker and the gap after it, as in the list.
const MARKER_CELLS: usize = 3;

/// Cells between a row's title and what follows it.
const MEMBER_GAP: usize = 2;

/// Cells a row's title keeps in a narrow pane before the columns beside it
/// give way.
const TITLE_MIN_CELLS: usize = 8;

fn labels(rows: &[&BoardRow]) -> Vec<String> {
    rows.iter().map(|row| row.title.clone()).collect()
}

/// Any other row shows its risk once ready, then the badges the list gives
/// it, each kind in a column of its own so one glyph reads down one column.
fn member_lines(rows: &[&BoardRow], policy: &DisplayPolicy, width: usize) -> Vec<Line<'static>> {
    let risk_cells = rows
        .iter()
        .filter_map(|row| member_risk(row))
        .map(|risk| risk.as_str().len() + 3)
        .max()
        .unwrap_or(0);
    let labels = labels(rows);
    let clusters: Vec<_> = rows
        .iter()
        .map(|row| badges::cluster(row, policy))
        .collect();
    // Each kind shown on any row, in the cluster's fixed order, and the
    // cells its widest slot takes.
    let mut columns: Vec<(u8, usize)> = Vec::new();
    for slot in clusters.iter().flatten() {
        match columns.iter_mut().find(|(kind, _)| *kind == slot.kind) {
            Some(column) => column.1 = column.1.max(slot.width()),
            None => columns.push((slot.kind, slot.width())),
        }
    }
    columns.sort_unstable();
    // A narrow pane keeps a title to read: badge columns go from the right,
    // then the risk word, before the title would drop below its minimum.
    let mut risk_cells = risk_cells;
    let right_cells = |risk: usize, columns: &[(u8, usize)]| {
        let badges: usize = columns.iter().map(|(_, cells)| cells).sum();
        risk + badges + usize::from(risk > 0 && badges > 0)
    };
    let room = width.saturating_sub(MARKER_CELLS + MEMBER_GAP + TITLE_MIN_CELLS);
    while right_cells(risk_cells, &columns) > room && columns.pop().is_some() {}
    if right_cells(risk_cells, &columns) > room {
        risk_cells = 0;
    }
    rows.iter()
        .zip(clusters)
        .zip(&labels)
        .map(|((row, slots), label)| {
            let mut right = Vec::new();
            if risk_cells > 0 {
                let risk = member_risk(row);
                let text = risk.map_or(String::new(), |risk| {
                    format!("{}  {}", badges::risk_glyph(risk), risk.as_str())
                });
                right.push(Span::styled(
                    format!("{text:<risk_cells$}"),
                    risk.map_or(theme::dim(), |risk| theme::fg(badges::risk_color(risk))),
                ));
            }
            if risk_cells > 0 && !columns.is_empty() {
                right.push(Span::raw(" "));
            }
            for &(kind, cells) in &columns {
                right.push(match slots.iter().find(|slot| slot.kind == kind) {
                    Some(slot) => slot.span(cells),
                    None => Span::raw(" ".repeat(cells)),
                });
            }
            member_line(row, label, policy, right, width)
        })
        .collect()
}

/// Risk is the merge decision, so a member shows it only once ready.
fn member_risk(row: &BoardRow) -> Option<wt_core::WorkRisk> {
    let work = row.work.as_ref()?;
    (work.effective_state == Some(WorkState::Ready))
        .then(|| work.record.as_ref().and_then(|record| record.risk))
        .flatten()
}

/// Counts as `glyph N word` on one line, then wrapped between items over
/// at most `wrap_lines`, then as `glyph N` alone; only a pane with neither
/// the width nor the height for the words loses them. Ordinary and Landed
/// headers both count through here, so they agree at any size.
pub(super) fn count_lines(
    pieces: &[(
        &'static str,
        ratatui::style::Color,
        usize,
        String,
        ratatui::style::Color,
    )],
    width: usize,
    wrap_lines: usize,
) -> Vec<Line<'static>> {
    if pieces.is_empty() {
        return Vec::new();
    }
    let item = |(glyph, glyph_color, count, word, text_color): &(_, _, usize, String, _),
                words: bool| {
        // A plain space after the glyph, so Ghostty draws it full size
        // (see `badges::prefix`); the count and its word stay together.
        let text = if words {
            format!(" {count}\u{a0}{word}")
        } else {
            format!(" {count}")
        };
        vec![
            Span::styled(*glyph, theme::fg(*glyph_color)),
            Span::styled(text, theme::fg(*text_color)),
        ]
    };
    let one_line = |items: Vec<Spans>, separator: &'static str| {
        let cells = items.iter().map(|item| spans_width(item)).sum::<usize>()
            + separator.width() * (items.len() - 1);
        (cells <= width).then(|| {
            let mut spans = Vec::new();
            for (index, item) in items.into_iter().enumerate() {
                if index > 0 {
                    spans.push(Span::styled(separator, theme::dim()));
                }
                spans.extend(item);
            }
            Line::from(spans)
        })
    };
    let labelled: Vec<Spans> = pieces.iter().map(|piece| item(piece, true)).collect();
    if let Some(line) = one_line(labelled.clone(), " · ") {
        return vec![line];
    }
    let wrapped = wrap_flush(labelled, width);
    if wrapped.len() <= wrap_lines {
        return wrapped;
    }
    let compact: Vec<Spans> = pieces.iter().map(|piece| item(piece, false)).collect();
    if let Some(line) = one_line(compact.clone(), "  ") {
        return vec![line];
    }
    wrap_flush(compact, width)
}

/// [`wrap_items`] with every line flush left: each count leads with its own
/// glyph, so a continuation line has no text to hang under.
fn wrap_flush(items: Vec<Spans>, width: usize) -> Vec<Line<'static>> {
    let mut lines = wrap_items(items, width);
    for line in lines.iter_mut().skip(1) {
        if line
            .spans
            .first()
            .is_some_and(|span| span.content.trim().is_empty())
        {
            line.spans.remove(0);
        }
    }
    lines
}

/// The batch view: work states most urgent first, in the colours the
/// markers wear, then risk and the mechanical facts that decide whether
/// the batch can move, with the list's glyph where it has one.
/// Returned as (counts, facts).
fn section_summary(
    members: &[&BoardRow],
    policy: &DisplayPolicy,
    width: usize,
    wrap_lines: usize,
) -> (Vec<Line<'static>>, Vec<Line<'static>>) {
    let rollup = &crate::SectionRollup::of(members);
    // What the rows' clusters show, counted by the same rule that draws them.
    let showing = |shows: fn(&BoardRow, &DisplayPolicy) -> bool| {
        members.iter().filter(|row| shows(row, policy)).count()
    };
    let states: Vec<_> = ranked_states(&rollup.states)
        .map(|entry| match entry.state {
            Some(state) => (
                badges::work_state_glyph(state),
                badges::work_state_color(state),
                entry.count,
                state.as_str().to_owned(),
                theme::FG_DIM,
            ),
            None => (
                glyphs::DOT_OUTLINE,
                theme::FG_DIM,
                entry.count,
                "unset".to_owned(),
                theme::FG_DIM,
            ),
        })
        .collect();
    let lines = count_lines(&states, width, wrap_lines);
    let mut facts: Vec<Spans> = Vec::new();
    // What holds rows up leads the facts: `V` shows each one beneath its
    // row, and the markers (the needs-human dot, the gated slash) say which.
    facts.extend(blocked_items(members));
    for entry in &rollup.risks {
        let style = theme::fg(badges::risk_color(entry.risk));
        facts.push(vec![
            Span::styled(format!("{}  ", badges::risk_glyph(entry.risk)), style),
            Span::styled(format!("{} {}", entry.count, entry.risk.as_str()), style),
        ]);
    }
    let mut fact = |glyph: Option<&'static str>, count: usize, text: &str, color| {
        if count == 0 {
            return;
        }
        facts.push(match glyph {
            Some(glyph) => vec![
                Span::styled(glyph, theme::fg(color)),
                Span::styled(format!(" {count} {text}"), theme::fg(color)),
            ],
            None => vec![Span::styled(format!("{count} {text}"), theme::fg(color))],
        });
    };
    if rollup.open_prs > 0 {
        let drafts = if rollup.draft_prs > 0 {
            format!(" ({} draft)", rollup.draft_prs)
        } else {
            String::new()
        };
        fact(
            Some(glyphs::PR_OPEN),
            rollup.open_prs,
            &format!("open{drafts}"),
            theme::FG_DIM,
        );
    }
    fact(
        Some(glyphs::MERGE_QUEUE),
        rollup.queued_prs,
        "queued",
        theme::INFO,
    );
    fact(
        Some(glyphs::CHECK_FAIL),
        rollup.failing_checks,
        "failing",
        theme::ERR,
    );
    fact(
        Some(glyphs::PENCIL),
        rollup.dirty_worktrees.unwrap_or(0),
        "dirty",
        theme::WARN,
    );
    fact(
        Some(glyphs::RESTACK),
        showing(badges::shows_rebasing),
        "rebasing",
        theme::WARN,
    );
    fact(
        Some(glyphs::CONFLICT),
        showing(badges::shows_conflict),
        "conflicting",
        theme::ERR,
    );
    fact(None, rollup.unknown_git, "Git unknown", theme::FG_DIM);
    fact(None, rollup.upstream_ahead, "ahead upstream", theme::FG_DIM);
    fact(
        None,
        rollup.upstream_behind,
        "behind upstream",
        theme::FG_DIM,
    );
    fact(
        None,
        rollup.stale_statuses,
        if rollup.stale_statuses == 1 {
            "stale status"
        } else {
            "stale statuses"
        },
        theme::WARN,
    );
    fact(None, rollup.owed_due, "due", theme::WARN);
    fact(
        None,
        rollup.owed - rollup.owed_due,
        "owed, waiting",
        theme::FG_DIM,
    );
    fact(None, rollup.owed_overdue, "overdue", theme::ERR);
    fact(
        Some(glyphs::PAUSE),
        rollup.paused_automations,
        "paused",
        theme::WARN,
    );
    fact(
        None,
        rollup.needs_attention,
        if rollup.needs_attention == 1 {
            "needs attention"
        } else {
            "need attention"
        },
        theme::WARN,
    );
    let facts = if facts.is_empty() {
        Vec::new()
    } else {
        wrap_items(facts, width)
    };
    (lines, facts)
}

fn one_spaced(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The keys a section header takes. The Landed block is pinned and named
/// by wt, so rename and move do nothing there.
/// `notes` is whether `V` has something to show, and if so whether it is
/// showing it.
pub(super) fn section_keys(
    section: &BoardSection,
    members: &[&BoardRow],
    landed: bool,
    notes: Option<bool>,
) -> Vec<&'static str> {
    let fixed = section.owed_block();
    let mut keys = vec![if section.folded {
        "tab expand"
    } else {
        "tab fold"
    }];
    match notes {
        Some(false) => keys.push("V notes"),
        Some(true) => keys.push("V hide notes"),
        None => {}
    }
    if landed && super::list::landed_counts(members)[3] > 0 {
        keys.push("c clean up");
    }
    keys.push("y copy");
    if !fixed {
        keys.extend(["L rename", "D delete", "J/K move"]);
    }
    keys
}

/// `keys` joined, dropping whole keys from the end rather than cutting one.
pub(super) fn key_line(keys: &[&str], width: usize) -> Line<'static> {
    key_line_with(keys, Vec::new(), width)
}

/// `L rename` as the key chips every hint line draws: the key bold in the
/// accent colour, what it does dim.
fn key_chip(text: &str) -> Spans {
    let (key, label) = text.split_once(' ').unwrap_or((text, ""));
    vec![
        Span::styled(key.to_owned(), theme::bold(theme::ACCENT)),
        Span::styled(format!(" {label}"), theme::dim()),
    ]
}

/// Summary lines and every row's notes, for tests that read them without a
/// pane width.
#[cfg(test)]
pub(crate) fn section_rollup_lines(members: &[&BoardRow]) -> Vec<Line<'static>> {
    let (mut lines, facts) = section_summary(members, &DisplayPolicy::default(), 200, 1);
    lines.extend(facts);
    for row in members {
        lines.extend(row_note_lines(&row_notes(row, &Times::new()), 200));
    }
    lines
}

/// The rollup's states, most urgent first by the shared section
/// rank (ready, needs-human, needs-testing, review, working, unset, todo,
/// then the terminal states), so the pane and the folded list header agree.
pub(crate) fn ranked_states(
    states: &[crate::WorkStateCount],
) -> impl Iterator<Item = &crate::WorkStateCount> {
    let mut ranked = states.iter().collect::<Vec<_>>();
    ranked.sort_by_key(|entry| wt_core::work_state_rank(entry.state));
    ranked.into_iter()
}

#[cfg(test)]
#[path = "section_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "header_tests.rs"]
mod header_tests;
