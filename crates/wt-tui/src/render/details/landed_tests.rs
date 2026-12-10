use std::sync::Arc;

use wt_core::{OwedPhase, OwedState, VerifyStage};

use super::*;
use crate::Board;
use crate::render::details::test_support::*;

/// The Landed block's pane says what its header counts, then draws its
/// rows as the block does (prefix, title, what each waits for, glyphs),
/// grouped by what they need, with how long ago each landed and whether
/// `c` would remove a done row. No asserted states, risks, attention
/// count or merge gates.
#[test]
fn the_landed_blocks_pane_lists_what_its_header_counts() {
    use crate::OwedBlock;
    let filed = |key: &str, block: OwedBlock, owes: Vec<OwedView>| {
        let phase = match block {
            OwedBlock::Due => OwedPhase::Due,
            OwedBlock::Done => OwedPhase::Done,
            _ => OwedPhase::Waiting,
        };
        let mut row = landed(phase, owes);
        row.key = key.into();
        row.slug = key.into();
        row.title = format!("Title of {key}");
        row.owed_block = Some(block);
        // A clean landed checkout with nothing open: only what the
        // block is about shows beside it.
        row.pr = None;
        row.sessions.clear();
        row.git = crate::GitPresentation {
            head_sha: Some("abc123".into()),
            tracked_changes: Some(0),
            untracked_files: Some(0),
            landed_on: Some(crate::LandingKind::Base),
            landed_at_ms: Some(super::super::text::now_ms() - 3 * 86_400_000),
            base_conflicts: Some(Vec::new()),
            ..Default::default()
        };
        // A gate asserted before the merge is not what the block waits on.
        row.work
            .as_mut()
            .unwrap()
            .record
            .as_mut()
            .unwrap()
            .blocked_on = Some("needs the importer".into());
        row
    };
    let mut headed = check(VerifyStage::Staging, OwedState::Due, "x");
    headed.headline = "Import preview renders".into();
    let mut step_due = step(OwedState::Due, "x");
    step_due.headline = "delete the flag".into();
    step_due.due_at_ms = Some(1_000);
    let mut timed = step(OwedState::Waiting, "x");
    timed.next_at_ms = Some(2_000);
    timed.conditions = vec![WatchConditionView {
        at_ms: Some(2_000),
        ..waits("at", "at 09:00 tomorrow", WatchTruth::NotYet)
    }];
    let mut other = step(OwedState::Waiting, "x");
    other.conditions = vec![WatchConditionView {
        label: "u-work merged".into(),
        ..waits("u-work", "u-work merged", WatchTruth::NotYet)
    }];
    let mut dirty = filed("dirty", OwedBlock::Done, Vec::new());
    dirty.git.tracked_changes = Some(2);
    dirty.number = wt_core::WorktreeId::parse("C7");
    let rows = vec![
        filed("done", OwedBlock::Done, Vec::new()),
        dirty,
        filed(
            "due",
            OwedBlock::Due,
            vec![
                headed,
                step_due,
                check(VerifyStage::Production, OwedState::Waiting, "x"),
            ],
        ),
        filed(
            "prod",
            OwedBlock::WaitingProduction,
            vec![check(VerifyStage::Production, OwedState::Waiting, "x")],
        ),
        filed("sched", OwedBlock::Scheduled, vec![timed]),
        filed("gate", OwedBlock::WaitingOther, vec![other]),
        filed(
            "stg",
            OwedBlock::WaitingStaging,
            vec![check(VerifyStage::Staging, OwedState::Waiting, "x")],
        ),
    ];
    let mut board = Board {
        sections: vec![BoardSection {
            key: crate::LANDED_SECTION.into(),
            title: crate::LANDED_TITLE.into(),
            folded: true,
            rows: (0..rows.len()).collect(),
        }],
        rows,
        ..Default::default()
    };
    for (at_ms, terse) in [(1_000, "19:34"), (2_000, "Fri 09:00")] {
        board.history_times.insert(
            at_ms,
            LocalStamp {
                terse: terse.into(),
                ..Default::default()
            },
        );
    }
    let model = Model {
        board: Arc::new(crate::cleanup::sessions_read(board)),
        ..Model::default()
    };
    let lines = plain(&section_lines(
        &model.board.sections[0],
        &model,
        60,
        usize::MAX,
    ));
    let lines: Vec<&str> = lines.iter().map(|line| line.trim_end()).collect();
    let (merge, dot, pencil) = (glyphs::MERGE, glyphs::DOT, glyphs::PENCIL);
    // One line a row, as its row in the block draws it, under what it
    // needs, most urgent first; nothing it owes is spelled out. The
    // done group says what `c` removes, and why it keeps the rest.
    assert_eq!(
        lines,
        [
            format!("{merge} 1 due · {merge} 4 waiting · {merge} 2 done"),
            String::new(),
            "due                                                   landed".to_owned(),
            format!("{merge}   Title of due                      due staging  {dot} 2    3d"),
            "waiting".to_owned(),
            format!("{merge}   Title of stg                          staging         3d"),
            format!("{merge}   Title of prod                      production         3d"),
            format!("{merge}   Title of sched                      Fri 09:00         3d"),
            format!("{merge}   Title of gate                      other work         3d"),
            "done · 1 of 2 safe to remove (c)".to_owned(),
            format!("{merge}   Title of done                            done         3d"),
            format!("{merge}C7 Title of dirty                           done    {pencil}    3d"),
            "    kept: 2 files changed".to_owned(),
            String::new(),
            "TAB expand · V notes · c cleans up · y yank".to_owned(),
        ]
    );
    // The rows are the block's own: the list draws the same line.
    let section: Vec<&BoardRow> = model.board.rows.iter().collect();
    let listed = super::super::list::landed_row_lines(&model, &section, 55);
    let drawn = plain(&listed);
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with(drawn[0].trim_end()))
    );
    // A short pane gives up the reasons, then the headings, then rows.
    let short = |height| {
        plain(&section_lines(&model.board.sections[0], &model, 60, height))
            .into_iter()
            .map(|line| line.trim_end().to_owned())
            .collect::<Vec<_>>()
    };
    let grouped = short(15);
    assert!(grouped.iter().any(|line| line == "waiting"), "{grouped:#?}");
    assert!(
        !grouped.iter().any(|line| line.contains("kept:")),
        "{grouped:#?}"
    );
    let flat = short(9);
    assert!(!flat.iter().any(|line| line == "waiting"), "{flat:#?}");
    assert!(flat.iter().any(|line| line.starts_with('+')), "{flat:#?}");
    for width in [12, 20, 30] {
        let narrow = section_lines(&model.board.sections[0], &model, width, usize::MAX);
        assert!(narrow.iter().all(|line| line.width() <= width), "{width}");
    }
}
