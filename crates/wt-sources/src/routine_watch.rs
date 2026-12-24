//! What the engine does about routines on each pass: judge which are due,
//! notice how open runs end, count the time their agents work, and close one
//! that works past its limit.
//!
//! Beginning a run goes through the automation engine like any other fire.
//! Everything here follows from the durable records and what the board shows,
//! so a pass after a restart picks up where the last engine stopped.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use wt_app_core::context::AppContext;
use wt_board::{Board, BoardRow, RoutineLastView, RoutineView};
use wt_config::{AutomationDef, RoutineDef};
use wt_core::{
    routine::{
        DueRun, RoutineOutcome, RoutineRecord, RoutineRun, RunRow, Sight, Standing, describe,
        ending,
    },
    schedule::Offset,
};

const MINUTE_MS: i64 = 60_000;
/// A longer gap between two passes is a machine that slept or an engine that
/// was not running, and is not counted as work.
const GAP_MS: i64 = 90_000;
/// How often counted work is written down: at most this much is lost when the
/// engine stops.
const WRITE_EVERY_MS: i64 = 5 * MINUTE_MS;
/// How long the session of a run at work may be gone before its agent counts
/// as lost: wt itself ends a session to start it on a newer build.
const AGENT_LOST_MS: i64 = 2 * MINUTE_MS;
/// How long a started run may go unseen before its worktree counts as gone.
const UNSEEN_MS: i64 = 10 * MINUTE_MS;

/// A change one pass asks for.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Step {
    End {
        id: String,
        slug: String,
        outcome: RoutineOutcome,
        reason: Option<String>,
    },
    TimeOut {
        id: String,
        slug: String,
        max_hours: f64,
    },
    Restart {
        id: String,
        slug: String,
    },
    Observe {
        id: String,
        slug: String,
        pr: Option<u64>,
        worked_ms: i64,
    },
}

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Pass {
    /// Routines whose schedule is new to their record, with that schedule.
    pub adopt: Vec<(String, String)>,
    pub due: Vec<DueRun>,
    pub steps: Vec<Step>,
    pub views: Vec<RoutineView>,
    /// Worktrees of runs that left nothing to look at.
    pub finished: BTreeSet<String>,
    /// When the next run comes, for `[service] keep_awake`.
    pub next_ms: Option<i64>,
}

/// What a pass reads.
pub(crate) struct Look<'a> {
    pub rules: &'a [AutomationDef],
    /// `[branch] production` names a branch other than base.
    pub separate_production: bool,
    pub state: &'a serde_json::Value,
    pub board: Option<&'a Board>,
    /// The worktrees a confirmed listing holds; `None` without one.
    pub listed: Option<&'a BTreeSet<String>>,
    /// The names of the running sessions; `None` without a confirmed reading.
    pub sessions: Option<&'a BTreeSet<String>>,
    pub now_ms: i64,
    pub offset: Offset<'a>,
}

impl Look<'_> {
    fn routines(&self) -> impl Iterator<Item = (&str, &RoutineDef)> {
        self.rules
            .iter()
            .filter_map(|rule| Some((rule.id.as_str(), rule.routine.as_ref()?)))
    }
}

#[derive(Default)]
pub(crate) struct RoutineWatch {
    /// Per open run: the last pass, and work not yet written down.
    clocks: HashMap<String, (i64, i64)>,
    timed_out_at: HashMap<String, i64>,
    /// Per open run: since when its session is gone while it is at work.
    agent_gone: HashMap<String, i64>,
}

impl RoutineWatch {
    pub(crate) fn pass(&mut self, look: &Look<'_>) -> Pass {
        let mut pass = Pass::default();
        let records = wt_store::stored_routines(look.state);
        let mut rows = BTreeMap::new();
        for (id, record) in &records {
            pass.finished.extend(
                record
                    .runs
                    .iter()
                    .filter(|run| run.outcome.is_some_and(RoutineOutcome::leaves_nothing))
                    .map(|run| run.slug.clone()),
            );
            if let Some(run) = record.open_run().filter(|run| run.started_ms.is_some())
                && let Some(sight) = sight(look, run)
            {
                match ending(run, &sight) {
                    Some((outcome, reason)) => pass.steps.push(Step::End {
                        id: id.clone(),
                        slug: run.slug.clone(),
                        outcome,
                        reason,
                    }),
                    None => {
                        if let Sight::Row(row) = sight {
                            if !run.starting() {
                                let step = self
                                    .lost(look, id, record, run, &row)
                                    .or_else(|| self.follow(look, id, run, &row));
                                pass.steps.extend(step);
                            }
                            rows.insert(id.as_str(), row);
                        }
                    }
                }
            }
        }
        let open: BTreeSet<&str> = records
            .values()
            .filter_map(RoutineRecord::open_run)
            .map(|run| run.slug.as_str())
            .collect();
        self.clocks.retain(|slug, _| open.contains(slug.as_str()));
        self.timed_out_at
            .retain(|slug, _| open.contains(slug.as_str()));
        self.agent_gone
            .retain(|slug, _| open.contains(slug.as_str()));

        let mut at_work = records
            .iter()
            .filter(|(id, record)| record.occupies(rows.get(id.as_str()), look.now_ms))
            .count();
        for (id, routine) in look.routines() {
            let record = records.get(id).cloned().unwrap_or_default();
            let Some(schedule) = routine.times() else {
                continue;
            };
            if record.schedule != routine.schedule {
                pass.adopt.push((id.to_owned(), routine.schedule.clone()));
                continue;
            }
            let standing = record.standing(id, &schedule, at_work, look.now_ms, look.offset);
            // Two routines due at once take one free place each.
            if let Some(due) = &standing.due {
                at_work += 1;
                pass.due.push(due.clone());
            }
            pass.next_ms = pass.next_ms.into_iter().chain(standing.next_ms).min();
            let row = rows.get(id);
            let asks = record.asks(|slug| {
                look.listed.is_none_or(|listed| listed.contains(slug))
                    && wt_store::stored_work_status(look.state, slug)
                        .and_then(|work| work.to_core())
                        .is_some_and(|work| work.state == wt_core::WorkState::NeedsHuman)
            });
            pass.views.push(view(id, &record, &standing, row, asks));
        }
        pass
    }

    /// Notice that the session of a run at work is gone: the machine
    /// restarted, or its agent crashed. Nothing else would start it again.
    fn lost(
        &mut self,
        look: &Look<'_>,
        id: &str,
        record: &RoutineRecord,
        run: &RoutineRun,
        row: &RunRow,
    ) -> Option<Step> {
        let sessions = look.sessions?;
        let gone = row.at_work()
            && !sessions
                .iter()
                .any(|name| wt_ops::routines::is_session_of(name, &run.slug));
        // A wake starts the session it is for.
        let woken = || {
            wt_store::stored_watches(look.state)
                .iter()
                .any(|watch| watch.slug == run.slug && watch.then.wake.is_some())
        };
        if !gone
            || (record.paused && !run.by_hand)
            || !look.routines().any(|(rule, _)| rule == id)
            || woken()
        {
            self.agent_gone.remove(&run.slug);
            return None;
        }
        let since = *self
            .agent_gone
            .entry(run.slug.clone())
            .or_insert(look.now_ms);
        (look.now_ms - since >= AGENT_LOST_MS).then(|| {
            self.agent_gone.remove(&run.slug);
            Step::Restart {
                id: id.to_owned(),
                slug: run.slug.clone(),
            }
        })
    }

    /// Count the time a run's agent works, and what follows from it.
    fn follow(
        &mut self,
        look: &Look<'_>,
        id: &str,
        run: &RoutineRun,
        row: &RunRow,
    ) -> Option<Step> {
        let now = look.now_ms;
        let clock = self.clocks.entry(run.slug.clone()).or_insert((now, 0));
        let passed = now - clock.0;
        clock.0 = now;
        if row.at_work() && (0..=GAP_MS).contains(&passed) {
            clock.1 += passed;
        }
        let max = look
            .routines()
            .find(|(rule, _)| *rule == id)
            .map_or(RoutineDef::MAX_HOURS, |(_, routine)| routine.max_hours);
        if row.at_work() && run.worked_ms + clock.1 >= (max * 3_600_000.0) as i64 {
            // Tried again each minute: a person may be attached to it.
            let last = self.timed_out_at.get(&run.slug);
            if last.is_some_and(|at| now - at < MINUTE_MS) {
                return None;
            }
            self.timed_out_at.insert(run.slug.clone(), now);
            return Some(Step::TimeOut {
                id: id.to_owned(),
                slug: run.slug.clone(),
                max_hours: max,
            });
        }
        let news = row.pr.is_some() && row.pr != run.pr;
        (news || clock.1 >= WRITE_EVERY_MS).then(|| Step::Observe {
            id: id.to_owned(),
            slug: run.slug.clone(),
            pr: row.pr,
            worked_ms: std::mem::take(&mut clock.1),
        })
    }
}

/// What shows of a started run's worktree, or `None` while that is unknown.
fn sight(look: &Look<'_>, run: &RoutineRun) -> Option<Sight> {
    let row = look.board.and_then(|board| {
        board
            .rows
            .iter()
            .find(|row| row.host.is_none() && !row.pending_creation && row.slug == run.slug)
    });
    if let Some(row) = row {
        // On its way out: the removal's own record says how it ended.
        return row.removal.is_none().then(|| Sight::Row(run_row(row)));
    }
    if look.listed.is_none_or(|listed| listed.contains(&run.slug)) {
        return None;
    }
    let removed = look.state["removed"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["slug"].as_str() == Some(&run.slug))
        .filter_map(|entry| serde_json::from_value::<wt_store::RemovedWorktree>(entry.clone()).ok())
        .max_by_key(|entry| wt_core::parse_iso_millis(&entry.removed_at));
    if let Some(entry) = removed {
        let work = entry.work.as_ref().and_then(|work| work.to_core());
        return Some(Sight::Removed {
            landed: wt_store::removed_landing(&entry, look.separate_production).base,
            state: work.as_ref().map(|work| work.state),
            note: work.and_then(|work| work.note),
        });
    }
    (look.now_ms - run.started_ms? > UNSEEN_MS).then_some(Sight::Gone)
}

fn run_row(row: &BoardRow) -> RunRow {
    let record = row.work.as_ref().and_then(|work| work.record.as_ref());
    let pr = row.pr.as_ref();
    RunRow {
        state: record.map(|record| record.state),
        note: record.and_then(|record| record.note.clone()),
        landed: row.git.landed_on.is_some(),
        nothing_to_land: row.nothing_to_land,
        pr: pr.and_then(|pr| pr.number),
        pr_closed: pr.is_some_and(|pr| pr.state.as_deref() == Some("CLOSED")),
        merging: row.babysat,
        queued: pr.is_some_and(|pr| pr.merge_queue.is_some()),
        work_unread: row.git.base_ahead.is_none() || row.git.tracked_changes.is_none(),
    }
}

fn view(
    id: &str,
    record: &RoutineRecord,
    standing: &Standing,
    row: Option<&RunRow>,
    asks: Option<&str>,
) -> RoutineView {
    let (state, detail) = describe(record, standing, row, asks);
    let last = record.runs.iter().rev().find_map(|run| {
        let outcome = run.outcome?;
        Some(RoutineLastView {
            outcome: outcome.text().to_owned(),
            failed: outcome.failed(),
            pr: run.pr,
            ended_ms: run.ended_ms.unwrap_or(run.due_ms),
        })
    });
    RoutineView {
        id: id.to_owned(),
        next_ms: standing.next_ms,
        state,
        detail,
        seen: wt_board::RoutineSeen::of(record),
        last,
    }
}

/// A routine its configuration keeps from running, for the board to say so.
pub(crate) fn not_loaded(skipped: &wt_config::SkippedRoutine) -> RoutineView {
    RoutineView {
        id: wt_core::sanitize_terminal_text(&skipped.id),
        state: wt_core::routine::RoutineState::NotLoaded,
        detail: wt_core::sanitize_terminal_text(&skipped.problem),
        ..RoutineView::default()
    }
}

/// Give routines new to their record a starting point.
pub(crate) async fn adopt(
    context: &AppContext,
    adopt: Vec<(String, String)>,
    now_ms: i64,
) -> anyhow::Result<()> {
    context
        .database
        .call(move |store| {
            for (id, schedule) in &adopt {
                store.change_routine(id, |record| record.adopt(schedule, now_ms))?;
            }
            Ok(())
        })
        .await?;
    Ok(())
}

/// Carry out what a pass asked for.
pub(crate) async fn carry_out(context: AppContext, steps: Vec<Step>) {
    for step in steps {
        let done = match step.clone() {
            Step::End {
                id,
                slug,
                outcome,
                reason,
            } => wt_ops::routines::end(&context, &id, &slug, outcome, reason).await,
            Step::TimeOut {
                id,
                slug,
                max_hours,
            } => wt_ops::routines::time_out(&context, &id, &slug, max_hours)
                .await
                .map(|_| ()),
            Step::Restart { id, slug } => wt_ops::routines::agent_lost(&context, &id, &slug).await,
            Step::Observe {
                id,
                slug,
                pr,
                worked_ms,
            } => context
                .database
                .call(move |store| {
                    Ok(store.change_routine(&id, |record| record.observe(&slug, pr, worked_ms))?)
                })
                .await
                .map(|_| ()),
        };
        if let Err(error) = done {
            tracing::warn!(error = %format!("{error:#}"), ?step, "a routine step failed; the next pass tries again");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wt_board::{LandingKind, PrPresentation, WorkPresentation};
    use wt_core::{WorkState, WorkStatusRecord};

    const HOUR: i64 = 60 * MINUTE_MS;
    /// Wednesday 23 December 2026, 09:00 UTC.
    const NINE: i64 = 1_797_984_000_000 + 9 * HOUR;

    fn rules(ids: &[&str]) -> Vec<AutomationDef> {
        ids.iter()
            .map(|id| AutomationDef {
                id: (*id).into(),
                on: wt_config::AutomationTrigger::Schedule,
                routine: Some(RoutineDef {
                    schedule: "0 9 * * *".into(),
                    prompt: "tidy".into(),
                    model: None,
                    max_hours: 1.0,
                    auto_merge: false,
                    merge_paths: Vec::new(),
                    merge_max_lines: 500,
                }),
                ..AutomationDef::default()
            })
            .collect()
    }

    fn record(runs: Vec<RoutineRun>) -> RoutineRecord {
        RoutineRecord {
            schedule: "0 9 * * *".into(),
            since_ms: NINE - HOUR,
            runs,
            ..RoutineRecord::default()
        }
    }

    fn open(slug: &str) -> RoutineRun {
        RoutineRun {
            due_ms: NINE,
            slug: slug.into(),
            attempt: 1,
            started_ms: Some(NINE),
            ..RoutineRun::default()
        }
    }

    fn state(records: &[(&str, RoutineRecord)]) -> serde_json::Value {
        let routines: serde_json::Map<_, _> = records
            .iter()
            .map(|(id, record)| ((*id).to_owned(), json!(record)))
            .collect();
        json!({ "routines": routines, "removed": [] })
    }

    fn board(slug: &str, change: impl FnOnce(&mut BoardRow)) -> Board {
        let mut row = BoardRow {
            slug: slug.into(),
            work: Some(WorkPresentation {
                record: Some(WorkStatusRecord::new(WorkState::Working, "")),
                ..WorkPresentation::default()
            }),
            ..BoardRow::default()
        };
        change(&mut row);
        Board {
            rows: vec![row],
            ..Board::default()
        }
    }

    fn run(
        watch: &mut RoutineWatch,
        rules: &[AutomationDef],
        state: &serde_json::Value,
        board: Option<&Board>,
        now_ms: i64,
    ) -> Pass {
        let listed = board
            .map(|board| board.rows.iter().map(|row| row.slug.clone()).collect())
            .unwrap_or_default();
        watch.pass(&Look {
            rules,
            separate_production: false,
            state,
            board,
            listed: Some(&listed),
            sessions: None,
            now_ms,
            offset: &|_| 0,
        })
    }

    #[test]
    fn a_routine_is_adopted_before_it_can_be_due() {
        let rules = rules(&["a"]);
        let pass = run(&mut RoutineWatch::default(), &rules, &json!({}), None, NINE);
        assert_eq!(pass.adopt, [("a".into(), "0 9 * * *".into())]);
        assert!(pass.due.is_empty() && pass.views.is_empty());
    }

    #[test]
    fn routines_due_at_once_take_the_free_places() {
        let rules = rules(&["a", "b", "c"]);
        let state = state(&["a", "b", "c"].map(|id| (id, record(vec![]))));
        let pass = run(&mut RoutineWatch::default(), &rules, &state, None, NINE);
        let due: Vec<_> = pass.due.iter().map(|due| due.routine.as_str()).collect();
        assert_eq!(due, ["a", "b"]);
        assert!(pass.views[2].detail.contains("2 routine runs"));
    }

    #[test]
    fn a_run_that_waits_for_a_person_frees_its_place_but_not_its_routine() {
        let rules = rules(&["a", "b", "c"]);
        let mut held = record(vec![open("a-1")]);
        held.since_ms = NINE - HOUR;
        let state = state(&[("a", held), ("b", record(vec![])), ("c", record(vec![]))]);
        let ready = board("a-1", |row| {
            row.work = Some(WorkPresentation {
                record: Some(WorkStatusRecord::new(WorkState::Ready, "")),
                ..WorkPresentation::default()
            });
        });
        let pass = run(
            &mut RoutineWatch::default(),
            &rules,
            &state,
            Some(&ready),
            NINE,
        );
        let due: Vec<_> = pass.due.iter().map(|due| due.routine.as_str()).collect();
        assert_eq!(due, ["b", "c"]);
        assert_eq!(
            pass.views[0].state,
            wt_core::routine::RoutineState::NeedsYou
        );
    }

    #[test]
    fn work_is_counted_awake_and_ends_at_the_limit() {
        let rules = rules(&["a"]);
        let mut watch = RoutineWatch::default();
        let mut stored = record(vec![open("a-1")]);
        let shown = board("a-1", |_| {});
        let mut now = NINE;
        let mut minutes = 0;
        let step = loop {
            let pass = run(
                &mut watch,
                &rules,
                &state(&[("a", stored.clone())]),
                Some(&shown),
                now,
            );
            match pass.steps.as_slice() {
                [] => {}
                [
                    Step::Observe {
                        slug, worked_ms, ..
                    },
                ] => {
                    stored.observe(slug, None, *worked_ms);
                }
                [step] => break step.clone(),
                other => panic!("{other:?}"),
            }
            minutes += 1;
            // The machine sleeps for eight hours after twenty minutes.
            now += if minutes == 20 { 8 * HOUR } else { MINUTE_MS };
            assert!(minutes < 100, "the limit is reached");
        };
        assert_eq!(minutes, 61, "an hour awake, and the pass that slept");
        assert!(matches!(step, Step::TimeOut { max_hours: 1.0, .. }));
        // Not asked again at once.
        let again = run(
            &mut watch,
            &rules,
            &state(&[("a", stored)]),
            Some(&shown),
            now + 1,
        );
        assert!(again.steps.is_empty());
    }

    #[test]
    fn a_run_whose_session_stays_gone_is_started_again() {
        let rules = rules(&["a"]);
        let shown = board("a-1", |_| {});
        let listed = BTreeSet::from(["a-1".to_owned()]);
        // Passes a minute apart; whether the last one starts it again.
        let restarts = |state: &serde_json::Value,
                        minutes: i64,
                        sessions: &dyn Fn(i64) -> Option<&'static str>| {
            let mut watch = RoutineWatch::default();
            let mut steps = Vec::new();
            for minute in 0..=minutes {
                let running = sessions(minute).map(|name| BTreeSet::from([name.to_owned()]));
                steps = watch
                    .pass(&Look {
                        rules: &rules,
                        separate_production: false,
                        state,
                        board: Some(&shown),
                        listed: Some(&listed),
                        sessions: running.as_ref(),
                        now_ms: NINE + minute * MINUTE_MS,
                        offset: &|_| 0,
                    })
                    .steps;
            }
            steps
                .iter()
                .any(|step| matches!(step, Step::Restart { .. }))
        };
        let stored = state(&[("a", record(vec![open("a-1")]))]);
        assert!(!restarts(&stored, 1, &|_| Some("else")));
        assert!(restarts(&stored, 2, &|_| Some("else")));
        assert!(!restarts(&stored, 9, &|_| Some("a-1")));
        assert!(!restarts(&stored, 9, &|_| Some("a-1~2")));
        assert!(!restarts(&stored, 9, &|_| None), "nothing is known");
        // Gone twice, for a minute each, as when wt moves it to a newer build.
        assert!(!restarts(&stored, 4, &|minute| {
            Some(if minute == 2 { "a-1" } else { "else" })
        }));

        let mut paused = record(vec![open("a-1")]);
        paused.paused = true;
        assert!(!restarts(&state(&[("a", paused)]), 9, &|_| Some("else")));
        let mut by_hand = record(vec![RoutineRun {
            by_hand: true,
            ..open("a-1")
        }]);
        by_hand.paused = true;
        assert!(restarts(&state(&[("a", by_hand)]), 2, &|_| Some("else")));
        let mut woken = stored.clone();
        woken["watches"] = json!([{
            "id": "w1", "slug": "a-1", "by": "a-1", "createdAtMs": NINE,
            "when": [], "then": { "wake": "go on" }
        }]);
        assert_eq!(wt_store::stored_watches(&woken).len(), 1);
        assert!(!restarts(&woken, 9, &|_| Some("else")));
    }

    #[test]
    fn a_run_whose_agent_is_being_started_again_can_still_end() {
        let rules = rules(&["a"]);
        let again = RoutineRun {
            retry_at_ms: Some(NINE + 20 * MINUTE_MS),
            ..open("a-1")
        };
        let stored = state(&[("a", record(vec![again]))]);
        let merged = board("a-1", |row| row.git.landed_on = Some(LandingKind::Base));
        let pass = run(
            &mut RoutineWatch::default(),
            &rules,
            &stored,
            Some(&merged),
            NINE,
        );
        assert!(matches!(
            pass.steps[..],
            [Step::End {
                outcome: RoutineOutcome::Merged,
                ..
            }]
        ));
    }

    #[test]
    fn a_run_ends_with_its_worktree_and_never_on_a_missing_answer() {
        let rules = rules(&["a"]);
        let stored = state(&[("a", record(vec![open("a-1")]))]);
        let ended = |state: &serde_json::Value, board: Option<&Board>, now| {
            let pass = run(&mut RoutineWatch::default(), &rules, state, board, now);
            pass.steps.into_iter().find_map(|step| match step {
                Step::End { outcome, .. } => Some(outcome),
                _ => None,
            })
        };
        let landed = board("a-1", |row| row.git.landed_on = Some(LandingKind::Base));
        assert_eq!(
            ended(&stored, Some(&landed), NINE),
            Some(RoutineOutcome::Merged)
        );
        let closed = board("a-1", |row| {
            row.pr = Some(PrPresentation {
                number: Some(7),
                state: Some("CLOSED".into()),
                ..PrPresentation::default()
            });
        });
        assert_eq!(
            ended(&stored, Some(&closed), NINE),
            Some(RoutineOutcome::Rejected)
        );
        // Not listed: unknown at first, gone after a while.
        let other = board("else", |_| {});
        assert_eq!(ended(&stored, Some(&other), NINE + MINUTE_MS), None);
        assert_eq!(
            ended(&stored, Some(&other), NINE + HOUR),
            Some(RoutineOutcome::Dropped)
        );
        let mut removed = stored.clone();
        removed["removed"] = json!([{
            "slug": "a-1", "branch": "x/a-1", "removedAt": "2026-12-23T09:01:00Z",
            "work": { "state": "dropped", "at": "2026-12-23T09:01:00Z", "note": "Nothing to do" }
        }]);
        assert_eq!(
            ended(&removed, Some(&other), NINE + MINUTE_MS),
            Some(RoutineOutcome::Nothing)
        );
        // No listing at all decides nothing, however late.
        let unlisted = RoutineWatch::default().pass(&Look {
            rules: &rules,
            separate_production: false,
            state: &removed,
            board: None,
            listed: None,
            sessions: None,
            now_ms: NINE + 5 * HOUR,
            offset: &|_| 0,
        });
        assert!(unlisted.steps.is_empty());
    }
}
