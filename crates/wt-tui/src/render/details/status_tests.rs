use wt_core::{OwedPhase, OwedState, VerifyStage};

use super::*;
use crate::render::details::test_support::*;

#[test]
fn a_babysat_rows_status_line_wears_the_carriage_in_its_status_colour() {
    let babysat = BoardRow {
        babysat: true,
        ..row()
    };
    let styled = banner(&babysat, &Times::new(), 80);
    let header = plain(&styled)
        .into_iter()
        .find(|line| line.contains("ready"))
        .unwrap();
    assert!(
        header.starts_with(&format!("{} ready", glyphs::BABY)),
        "{header}"
    );
    assert_eq!(
        color_of(&styled, glyphs::BABY),
        Some(badges::work_state_color(WorkState::Ready))
    );
    assert!(
        !block(&row(), 80)
            .iter()
            .any(|line| line.contains(glyphs::BABY))
    );
}

/// A gate now survives a change of state. `wt status` and `wt fleet`
/// read such a row as `blocked/working`; the banner must not read as if
/// nothing held it.
#[test]
fn a_gated_row_that_is_still_being_worked_on_reads_blocked() {
    for state in [WorkState::Working, WorkState::Review] {
        let mut gated = row();
        let work = gated.work.as_mut().unwrap();
        work.effective_state = Some(state);
        // The core's gate rule covers ready and todo only.
        work.blocked = false;
        let record = work.record.as_mut().unwrap();
        record.state = state;
        record.blocked_on = Some("mobile release".into());
        let header = block(&gated, 200)[0].clone();
        assert!(
            header.starts_with(&format!("\u{f468} blocked · {}", state.as_str())),
            "{header}"
        );
        // The same row without a gate reads as its state alone.
        gated
            .work
            .as_mut()
            .unwrap()
            .record
            .as_mut()
            .unwrap()
            .blocked_on = None;
        let header = block(&gated, 200)[0].clone();
        assert!(!header.contains("blocked"), "{header}");
        assert!(header.contains(state.as_str()), "{header}");
    }
    // An agent asking a question is said first, gate or not.
    let mut asking = row();
    let work = asking.work.as_mut().unwrap();
    work.effective_state = Some(WorkState::NeedsHuman);
    work.derived = true;
    work.blocked = false;
    work.record.as_mut().unwrap().state = WorkState::Working;
    work.record.as_mut().unwrap().blocked_on = Some("mobile release".into());
    assert!(block(&asking, 200)[0].contains("needs-human · live"));
}

#[test]
fn the_header_counts_what_is_owed_and_a_landed_row_reads_from_its_phase() {
    // Unlanded: the claim, then a pointer to the list below the facts.
    let lines = block(&owing_row(), 120);
    assert_eq!(
        lines[..2],
        [
            format!(
                "\u{f468} blocked · ready · {}  low · 2h ago · owes 6",
                glyphs::RISK_LOW
            ),
            "│ Lead sentence.".to_owned()
        ]
    );
    assert_eq!(
        block(&row(), 200)[0],
        format!("\u{f111} ready · {}  low · 2h ago", glyphs::RISK_LOW)
    );
    let mut live = row();
    live.work.as_mut().unwrap().derived = true;
    assert!(block(&live, 200)[0].starts_with("\u{f111} ready · live"));
    // A row with no status at all still lists what it owes.
    let mut bare = row();
    bare.work = None;
    assert!(block(&bare, 200).is_empty());
    bare.owes = vec![step(OwedState::Waiting, "rebase onto main")];
    bare.owes[0].conditions = vec![waits("#12", "#12 merged", WatchTruth::NotYet)];
    assert_eq!(
        block(&bare, 200),
        ["\u{f10c} #12 merged", "  rebase onto main"]
    );
    // Landed: the phase and the counts. The claim's risk and age were
    // about a merge that has happened.
    let mut due = step(OwedState::Due, "confirm prod logs");
    due.id = Some("93co6q".into());
    let waiting = check(VerifyStage::Production, OwedState::Waiting, "a");
    let mut row = landed(OwedPhase::Due, vec![due, waiting]);
    let styled = banner(&row, &Times::new(), 120);
    assert_eq!(
        plain(&styled)[..2],
        ["\u{f111} due · 1 waiting", "│ Lead sentence."]
    );
    assert_eq!(styled[0].spans[1].style.fg, Some(theme::WARN));
    // An overdue check turns the header red.
    row.owes.insert(
        0,
        check(VerifyStage::Staging, OwedState::Due, "open /health"),
    );
    row.owes[0].overdue = true;
    let styled = banner(&row, &Times::new(), 120);
    assert_eq!(plain(&styled)[0], "\u{f111} 2 due · 1 waiting");
    assert_eq!(styled[0].spans[1].style.fg, Some(theme::ERR));
    let done = landed(OwedPhase::Done, Vec::new());
    let styled = banner(&done, &Times::new(), 200);
    assert_eq!(
        plain(&styled),
        [
            "\u{f42e} done · nothing to check",
            "│ Lead sentence.",
            "│ OPS     none",
            "│ REVERT  safe"
        ]
    );
    assert_eq!(styled[0].spans[1].style.fg, Some(theme::OK));
    // Waiting: what it waits on, as its row in the Landed block says.
    let timed = step(OwedState::Waiting, "rerun the renewal check");
    for (block, expected) in [
        (
            crate::OwedBlock::WaitingStaging,
            "\u{f43a} waiting for staging · 1 owed",
        ),
        (
            crate::OwedBlock::WaitingProduction,
            "\u{f43a} waiting for production · 1 owed",
        ),
        (crate::OwedBlock::Scheduled, "\u{f43a} scheduled · 1 owed"),
        (
            crate::OwedBlock::WaitingOther,
            "\u{f43a} waiting on other work · 1 owed",
        ),
    ] {
        let mut row = landed(OwedPhase::Waiting, vec![timed.clone()]);
        row.owed_block = Some(block);
        let styled = banner(&row, &Times::new(), 200);
        assert_eq!(plain(&styled)[0], expected);
        // Nothing is asked of anyone yet.
        assert_eq!(styled[0].spans[1].style.fg, Some(theme::FG_MID));
    }
    // Someone still at work on a landed row is not hidden by its phase,
    // and a host that does not file its rows still says it waits.
    let mut busy = landed(OwedPhase::Waiting, vec![timed]);
    busy.work.as_mut().unwrap().effective_state = Some(WorkState::Working);
    assert_eq!(block(&busy, 200)[0], "\u{f43a} waiting · 1 owed · working");
    // A row that asks for a person leads with the ask, in red, in
    // every phase: a green `done` is not the first thing read.
    let red = badges::LandedNeed::Human.color();
    let mut asks = landed(OwedPhase::Done, Vec::new());
    asks.work.as_mut().unwrap().effective_state = Some(WorkState::NeedsHuman);
    let styled = banner(&asks, &Times::new(), 200);
    assert_eq!(
        plain(&styled)[0],
        "\u{f111} needs-human · \u{f42e} done · nothing to check"
    );
    assert_eq!(styled[0].spans[1].style.fg, Some(red));
    assert_eq!(color_of(&styled, "done"), Some(theme::OK));
    // The rail beside the note is the ask's colour too.
    assert_eq!(color_of(&styled, "│"), Some(red));
    busy.work.as_mut().unwrap().effective_state = Some(WorkState::NeedsHuman);
    busy.work.as_mut().unwrap().derived = true;
    assert_eq!(
        block(&busy, 200)[0],
        "\u{f111} needs-human · live · \u{f43a} waiting · 1 owed"
    );
}

/// The status line breaks only between its items, so no line starts or
/// ends with a separator, and later lines start under the first one's
/// text.
#[test]
fn the_status_line_wraps_between_items_and_never_starts_with_a_separator() {
    let mut row = owing_row();
    row.work.as_mut().unwrap().stale = Some(true);
    row.work.as_mut().unwrap().record.as_mut().unwrap().extra.insert(
        "stamp".into(),
        serde_json::json!({"skill": "fable-review", "sha": "abc", "at": "2026-10-09T00:00:00Z"}),
    );
    let header = |width| {
        plain(&work_status_block(&row, width))
            .into_iter()
            .take_while(|line| !line.starts_with('│'))
            .collect::<Vec<_>>()
    };
    let whole = header(200);
    assert_eq!(whole.len(), 1);
    assert!(whole[0].contains(" · commits since · owes 6"), "{whole:?}");
    for width in 20..whole[0].width() {
        let lines = header(width);
        assert!(lines.len() > 1, "{width}: {lines:?}");
        for line in &lines {
            assert!(!line.trim_start().starts_with('·'), "{width}: {lines:?}");
            assert!(!line.trim_end().ends_with('·'), "{width}: {lines:?}");
            assert!(line.width() <= width, "{width}: {lines:?}");
        }
        assert!(
            lines[1..].iter().all(|line| line.starts_with("  ")),
            "{width}: {lines:?}"
        );
        let joined = lines
            .iter()
            .map(|line| line.trim())
            .collect::<Vec<_>>()
            .join(" · ");
        assert_eq!(joined, whole[0], "{width}");
    }
}
