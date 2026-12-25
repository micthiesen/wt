//! Ending the marks of rows set aside, once each is over: its day came, or
//! the row landed. The board shows a row back from the stored day alone; this
//! settles what is stored, so that the feed says it once, however long wt was
//! not running, and a landed row never comes up again.

use std::{collections::BTreeSet, time::Duration};

use wt_app_core::context::AppContext;
use wt_board::Board;
use wt_core::{Domain, feed::FeedEvent};
use wt_runtime::{LeafHandle, SourceHandle, SourceSnapshot, SourceState, TaskScope};

use crate::local_source::Metadata;

/// How often stored days are looked at when nothing else changes.
const LOOK_EVERY: Duration = Duration::from_secs(20);

/// `board` must carry what each row owes: that decides which rows are in the
/// Landed block.
pub fn settle(
    scope: &TaskScope,
    context: &AppContext,
    board: SourceHandle<Board>,
    metadata: LeafHandle<Metadata>,
) {
    let cancellation = scope.token();
    let context = context.clone();
    scope.spawn(async move {
        let mut boards = board.subscribe();
        boards.mark_changed();
        let mut clock = tokio::time::interval(LOOK_EVERY);
        clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut failing = false;
        loop {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => break,
                changed = boards.changed() => if changed.is_err() { break; },
                _ = clock.tick() => {}
            }
            let shown = boards.borrow_and_update().clone();
            let state = metadata.snapshot();
            let (Some(state), Some(today)) = (metadata.confirm(&state), crate::board_layout::today())
            else {
                continue;
            };
            let Some((rows, landed)) = over(&shown, &state, today) else {
                continue;
            };
            let ids: Vec<_> = shown
                .data()
                .into_iter()
                .flat_map(|board| &board.rows)
                .filter(|row| rows.contains(&row.key))
                .map(|row| (row.key.clone(), row.id))
                .collect();
            let settled = context
                .database
                .call(move |store| Ok(store.end_set_aside(&rows, &landed, today)?))
                .await;
            match settled {
                Ok(back) => {
                    failing = false;
                    for (slug, id) in ids {
                        if back.contains(&slug) {
                            wt_app_core::feeds::record(&slug, id, FeedEvent::Back);
                        }
                    }
                }
                Err(error) => {
                    if !std::mem::replace(&mut failing, true) {
                        tracing::warn!(error = %format!("{error:#}"), "could not end what rows were set aside for");
                    }
                }
            }
        }
    });
}

/// This repository's rows whose stored mark is over, and those of them that
/// landed. `None` when there is none, or while the board is not a live read
/// of the worktrees: a removed one's record outlives it, and must not be
/// announced.
fn over(
    board: &SourceSnapshot<Board>,
    state: &Metadata,
    today: wt_core::Day,
) -> Option<(Vec<String>, BTreeSet<String>)> {
    if !crate::sources::rows_confirmed(board) {
        return None;
    }
    let git_facts = board
        .domains()
        .get(&Domain::Presentation)
        .is_some_and(|meta| meta.is_live() && !matches!(meta.state(), SourceState::Failed(_)));
    let mut rows = Vec::new();
    let mut landed = BTreeSet::new();
    for row in &board.data()?.rows {
        if row.host.is_some() || row.removal.is_some() {
            continue;
        }
        let Some(aside) = wt_store::stored_set_aside(&state["slugs"][&row.key]) else {
            continue;
        };
        if git_facts && crate::board_layout::in_landed_block(row) {
            landed.insert(row.key.clone());
        } else if !aside.over(Some(today)) {
            continue;
        }
        rows.push(row.key.clone());
    }
    (!rows.is_empty()).then_some((rows, landed))
}

#[cfg(test)]
mod tests {
    use wt_board::BoardRow;
    use wt_core::{Day, OwedBlock};

    use super::*;

    fn day(text: &str) -> Day {
        text.parse().unwrap()
    }

    fn live(rows: Vec<BoardRow>) -> SourceSnapshot<Board> {
        SourceSnapshot::test_live(
            Some(Board {
                rows,
                ..Board::default()
            }),
            SourceState::Ready,
            Domain::Git,
        )
        .test_also_live(Domain::Metadata)
    }

    fn row(key: &str) -> BoardRow {
        BoardRow {
            key: key.into(),
            slug: key.into(),
            ..BoardRow::default()
        }
    }

    /// What is stored outlives its worktree and is read before Git is, so
    /// only rows this process has seen are settled, and a landing only from
    /// live Git facts.
    #[test]
    fn only_marks_of_worktrees_on_the_board_are_ended() {
        let mut landed = row("landed");
        landed.owed_block = Some(OwedBlock::Done);
        let mut remote = row("remote");
        remote.host = Some("box".into());
        let mut going = row("going");
        going.removal = Some(Default::default());
        let state = serde_json::json!({"slugs": {
            "due": {"later": true, "laterUntil": "2026-12-28"},
            "open": {"later": true},
            "landed": {"later": true, "laterUntil": "2027-02-01"},
            "remote": {"later": true, "laterUntil": "2026-12-28"},
            "going": {"later": true, "laterUntil": "2026-12-28"},
            "removed": {"later": true, "laterUntil": "2026-12-28"},
        }});
        let board = live(vec![row("due"), row("open"), landed, remote, going]);
        let monday = day("2026-12-28");
        assert_eq!(over(&board, &state, monday.plus_days(-1)), None);
        assert_eq!(
            over(&board, &state, monday),
            Some((vec!["due".to_owned()], BTreeSet::new()))
        );
        assert_eq!(
            over(
                &board.clone().test_also_live(Domain::Presentation),
                &state,
                monday.plus_days(-1)
            ),
            Some((
                vec!["landed".to_owned()],
                BTreeSet::from(["landed".to_owned()])
            ))
        );
        let restored = SourceSnapshot::test_live(
            board.data().map(|board| (**board).clone()),
            SourceState::Ready,
            Domain::Metadata,
        );
        assert_eq!(over(&restored, &state, monday), None);
    }
}
