use super::*;

const HOUR: i64 = 60 * MINUTE_MS;
const DAY: i64 = 24 * HOUR;
/// Wednesday 23 December 2026, 00:00 UTC.
const WED: i64 = 1_797_984_000_000;

fn utc(_: i64) -> i32 {
    0
}

/// A repository with one routine, a clock and a restartable engine: every
/// step goes through the serialized record, as it does through SQLite.
struct World {
    now: i64,
    schedule: Schedule,
    text: String,
    stored: String,
    at_work: usize,
}

impl World {
    fn new(schedule: &str, now: i64) -> Self {
        let mut world = Self {
            now,
            schedule: Schedule::parse(schedule).unwrap(),
            text: schedule.into(),
            stored: "{}".into(),
            at_work: 0,
        };
        let text = world.text.clone();
        world.change(|record, now| record.adopt(&text, now));
        world
    }

    fn record(&self) -> RoutineRecord {
        serde_json::from_str(&self.stored).unwrap()
    }

    fn change<R>(&mut self, change: impl FnOnce(&mut RoutineRecord, i64) -> R) -> R {
        let mut record = self.record();
        let result = change(&mut record, self.now);
        self.stored = serde_json::to_string(&record).unwrap();
        result
    }

    fn standing(&self) -> Standing {
        self.record()
            .standing("tidy", &self.schedule, self.at_work, self.now, &utc)
    }

    /// Begin what is due, if anything is.
    fn begin(&mut self) -> Option<RoutineRun> {
        let due = self.standing().due?;
        let taken = self
            .record()
            .runs
            .iter()
            .map(|run| run.slug.clone())
            .collect();
        self.change(|record, now| {
            record.begin(&due, now, || run_name("tidy", due.due_ms, &utc, &taken))
        })
    }

    fn run(&mut self) -> String {
        let slug = self.begin().expect("a run is due").slug;
        assert!(self.change(|record, now| record.started(&slug, now)));
        slug
    }

    fn end(&mut self, slug: &str, outcome: RoutineOutcome) {
        assert!(self.change(|record, now| record.finish(slug, outcome, None, now)));
    }
}

#[test]
fn a_new_routine_and_a_changed_schedule_owe_nothing_for_the_past() {
    let mut world = World::new("0 9 * * *", WED + 9 * HOUR + 1);
    assert_eq!(world.standing().due, None);
    assert_eq!(world.standing().next_ms, Some(WED + DAY + 9 * HOUR));
    world.now = WED + DAY + 9 * HOUR;
    assert_eq!(world.run(), "tidy-dec24");
    world.end("tidy-dec24", RoutineOutcome::Nothing);
    // 08:00 passed today, but not while it was the schedule.
    assert!(world.change(|record, now| record.adopt("0 8 * * *", now)));
    world.schedule = Schedule::parse("0 8 * * *").unwrap();
    assert_eq!(world.standing().due, None);
}

#[test]
fn an_occurrence_runs_once_however_often_the_engine_restarts() {
    let mut world = World::new("0 9 * * *", WED);
    world.now = WED + 9 * HOUR - 1;
    assert_eq!(world.standing().due, None);
    world.now += 1;
    let slug = world.run();
    for minute in 0..120 {
        world.now = WED + 9 * HOUR + minute * MINUTE_MS;
        assert_eq!(world.begin(), None);
    }
    world.end(&slug, RoutineOutcome::Merged);
    assert_eq!(world.standing().due, None, "a finished occurrence is over");
}

#[test]
fn a_start_that_was_cut_short_resumes_under_its_own_name() {
    let mut world = World::new("0 9 * * *", WED);
    world.now = WED + 9 * HOUR;
    let first = world.begin().unwrap();
    // The engine died here. A second one waits out the lease.
    world.now += START_LEASE_MS - 1;
    assert_eq!(world.standing().due, None);
    world.now += 1;
    let due = world.standing().due.unwrap();
    let again = world.begin().unwrap();
    assert_eq!((&again.slug, again.attempt), (&first.slug, 2));
    assert_eq!(world.record().runs.len(), 1);
    // The same judgement acted on twice begins it once.
    assert_eq!(
        world.change(|record, now| record.begin(&due, now, || "other".into())),
        None
    );
}

#[test]
fn a_long_sleep_owes_one_run_and_only_while_it_is_the_nearer_one() {
    let mut world = World::new("0 9 * * *", WED);
    // Asleep for four occurrences; awake at 14:00.
    world.now = WED + 4 * DAY + 14 * HOUR;
    let slug = world.run();
    assert_eq!(slug, "tidy-dec27");
    world.end(&slug, RoutineOutcome::Nothing);
    assert_eq!(world.standing().due, None, "no catch-up burst");
    // Awake at 21:01, twelve hours late: tomorrow's is nearer.
    world.now = WED + 6 * DAY + 21 * HOUR + MINUTE_MS;
    assert_eq!(world.standing().due, None);
    assert_eq!(world.standing().next_ms, Some(WED + 7 * DAY + 9 * HOUR));
    // A yearly schedule does not run weeks late.
    let mut yearly = World::new("0 9 25 dec *", WED);
    yearly.now = WED + 10 * DAY;
    assert_eq!(yearly.standing().due, None);
}

#[test]
fn an_open_run_holds_the_next_and_what_it_outlasts_is_skipped() {
    let mut world = World::new("0 9 * * *", WED);
    world.now = WED + 9 * HOUR;
    let slug = world.run();
    world.now += DAY;
    let standing = world.standing();
    assert_eq!(standing.due, None);
    assert!(standing.waiting.unwrap().contains(&slug));
    // Merged at noon: the run that waited begins, once.
    world.now += 3 * HOUR;
    world.end(&slug, RoutineOutcome::Merged);
    let second = world.run();
    assert_eq!(second, "tidy-dec24");
    // Left open for a week: one run is owed, not seven.
    world.now += 7 * DAY;
    world.end(&second, RoutineOutcome::Rejected);
    let third = world.run();
    world.end(&third, RoutineOutcome::Nothing);
    assert_eq!(world.standing().due, None);
}

#[test]
fn only_so_many_runs_work_at_once() {
    let mut world = World::new("0 9 * * *", WED);
    world.now = WED + 9 * HOUR;
    world.at_work = MAX_AT_WORK;
    assert_eq!(world.standing().due, None);
    assert!(world.standing().waiting.is_some());
    world.at_work -= 1;
    world.run();
}

#[test]
fn a_start_is_tried_three_times_and_three_failed_runs_stop_the_routine() {
    let mut world = World::new("0 9 * * *", WED);
    for day in 0..i64::from(MAX_FAILURES) {
        world.now = WED + day * DAY + 9 * HOUR;
        for attempt in 1..=MAX_ATTEMPTS {
            let run = world.begin().unwrap();
            assert_eq!(run.attempt, attempt);
            let over = world.change(|record, now| record.start_failed(&run.slug, "offline", now));
            assert_eq!(over, attempt == MAX_ATTEMPTS);
            if !over {
                assert_eq!(world.standing().due, None, "it waits before the next try");
                world.now += 20 * MINUTE_MS;
            }
        }
    }
    assert!(world.record().stopped());
    world.now = WED + 10 * DAY + 9 * HOUR;
    let standing = world.standing();
    assert_eq!((standing.due, standing.next_ms), (None, None));
    // Resuming starts from now; it does not run what came due meanwhile.
    assert!(world.change(|record, now| record.resume(now)));
    assert_eq!(world.standing().due, None);
    world.now += DAY;
    let slug = world.run();
    world.end(&slug, RoutineOutcome::TimedOut);
    assert_eq!(world.record().failures, 1);
    world.now += DAY;
    let slug = world.run();
    world.end(&slug, RoutineOutcome::Rejected);
    assert_eq!(
        world.record().failures,
        0,
        "a run that did its work resets it"
    );
}

#[test]
fn a_run_by_hand_passes_a_pause_and_leaves_the_schedule_alone() {
    let mut world = World::new("0 9 * * *", WED);
    world.now = WED + HOUR;
    world.change(|record, _| record.paused = true);
    world.change(|record, now| record.request(now)).unwrap();
    let slug = world.run();
    assert_eq!(slug, "tidy-dec23");
    assert!(world.record().runs[0].by_hand);
    assert!(world.change(|record, now| record.request(now)).is_err());
    world.end(&slug, RoutineOutcome::Nothing);
    world.change(|record, now| record.resume(now));
    world.now = WED + 9 * HOUR;
    assert_eq!(world.run(), "tidy-dec23-2");
}

#[test]
fn a_run_ends_by_what_its_worktree_shows() {
    use RoutineOutcome as O;
    let run = |pr| RoutineRun {
        pr,
        ..RoutineRun::default()
    };
    let row = |change: fn(&mut RunRow)| {
        let mut row = RunRow {
            state: Some(WorkState::Ready),
            ..RunRow::default()
        };
        change(&mut row);
        Sight::Row(row)
    };
    let removed = |landed, state| Sight::Removed {
        landed,
        state,
        note: None,
    };
    for (pr, sight, expected) in [
        (None, row(|_| {}), None),
        (None, row(|row| row.landed = true), Some(O::Merged)),
        (
            None,
            row(|row| row.nothing_to_land = true),
            Some(O::Nothing),
        ),
        (Some(1), row(|row| row.pr_closed = true), Some(O::Rejected)),
        (
            None,
            row(|row| row.state = Some(WorkState::Dropped)),
            Some(O::Dropped),
        ),
        // It may turn out to have left nothing.
        (
            None,
            row(|row| {
                row.state = Some(WorkState::Dropped);
                row.work_unread = true;
            }),
            None,
        ),
        (Some(1), removed(true, None), Some(O::Merged)),
        (Some(1), removed(false, None), Some(O::Rejected)),
        (
            None,
            removed(false, Some(WorkState::Dropped)),
            Some(O::Nothing),
        ),
        (
            None,
            removed(false, Some(WorkState::Working)),
            Some(O::Dropped),
        ),
        (None, Sight::Gone, Some(O::Dropped)),
    ] {
        assert_eq!(
            ending(&run(pr), &sight).map(|end| end.0),
            expected,
            "{sight:?}"
        );
    }
}

#[test]
fn only_an_agent_with_work_left_counts_as_at_work() {
    let at_work = |state, merging| {
        RunRow {
            state,
            merging,
            ..RunRow::default()
        }
        .at_work()
    };
    assert!(at_work(None, false));
    assert!(at_work(Some(WorkState::Working), false));
    assert!(at_work(Some(WorkState::Ready), true));
    assert!(!at_work(Some(WorkState::Ready), false));
    assert!(!at_work(Some(WorkState::NeedsHuman), false));
    let queued = RunRow {
        state: Some(WorkState::Ready),
        merging: true,
        queued: true,
        ..RunRow::default()
    };
    assert!(!queued.at_work(), "GitHub is at work, not the agent");
}

#[test]
fn a_run_whose_agent_is_lost_starts_again_until_its_tries_are_used_up() {
    let mut world = World::new("0 9 * * *", WED);
    world.now = WED + 9 * HOUR;
    let slug = world.run();
    for attempt in 2..=MAX_ATTEMPTS {
        assert_eq!(
            world.change(|record, now| record.agent_lost(&slug, now)),
            Some(false)
        );
        let run = world.begin().expect("it is due at once");
        assert_eq!((run.slug.as_str(), run.attempt), (slug.as_str(), attempt));
        assert!(world.change(|record, now| record.started(&slug, now)));
    }
    assert_eq!(
        world.change(|record, now| record.agent_lost(&slug, now)),
        Some(true)
    );
    assert!(world.record().open_run().is_some(), "the caller ends it");

    let mut paused = World::new("0 9 * * *", WED);
    paused.now = WED + 9 * HOUR;
    let slug = paused.run();
    paused.change(|record, _| record.paused = true);
    assert_eq!(
        paused.change(|record, now| record.agent_lost(&slug, now)),
        None
    );
}

#[test]
fn names_are_branch_safe_and_never_reused() {
    let taken = BTreeSet::from(["dead-code-dec23".to_owned()]);
    assert_eq!(
        run_name("Dead code!", WED, &utc, &taken),
        "dead-code-dec23-2"
    );
}

#[test]
fn old_runs_are_let_go_and_unknown_outcomes_still_read() {
    let mut world = World::new("0 9 * * *", WED);
    for day in 0..30 {
        world.now = WED + day * DAY + 9 * HOUR;
        let slug = world.run();
        world.end(&slug, RoutineOutcome::Nothing);
    }
    assert_eq!(world.record().runs.len(), RUNS_KEPT);
    let run: RoutineRun = serde_json::from_str(r#"{"outcome":"postponed","slug":"x"}"#).unwrap();
    assert_eq!(run.outcome, Some(RoutineOutcome::Unknown));
}

#[test]
fn a_routine_says_what_it_is_doing() {
    let mut world = World::new("0 9 * * *", WED);
    let said = |world: &World, row: Option<&RunRow>| {
        describe(&world.record(), &world.standing(), row, None)
    };
    assert_eq!(said(&world, None), (RoutineState::Scheduled, String::new()));
    world.now = WED + 9 * HOUR;
    let slug = world.begin().unwrap().slug;
    assert_eq!(
        said(&world, None),
        (RoutineState::Starting, "tidy-dec23".into())
    );
    world.change(|record, now| record.started(&slug, now));
    world.change(|record, _| record.observe(&slug, Some(7), 0));
    let mut row = RunRow::default();
    assert_eq!(
        said(&world, Some(&row)),
        (RoutineState::Working, "tidy-dec23 (#7)".into())
    );
    row.state = Some(WorkState::Ready);
    world.now += DAY;
    assert_eq!(
        said(&world, Some(&row)),
        (
            RoutineState::NeedsYou,
            "tidy-dec23 (#7) · the next run waits for it".into()
        )
    );
    world.end(&slug, RoutineOutcome::TimedOut);
    let left = describe(&world.record(), &Standing::default(), None, Some(&slug));
    assert_eq!(
        left,
        (
            RoutineState::NeedsYou,
            "tidy-dec23 · 1 failed run, stops at 3".into()
        )
    );
    world.change(|record, _| record.failures = MAX_FAILURES);
    assert_eq!(
        said(&world, None),
        (RoutineState::Stopped, "3 failed runs".into())
    );
}

#[test]
fn a_start_nobody_tries_again_gives_its_place_back() {
    let mut record = RoutineRecord {
        run_now_ms: Some(WED),
        paused: true,
        ..RoutineRecord::default()
    };
    let due = DueRun {
        routine: "tidy".into(),
        due_ms: WED,
        attempt: 1,
    };
    record.begin(&due, WED, || "tidy-1".into()).unwrap();
    assert!(record.occupies(None, WED));
    assert!(!record.occupies(None, WED + START_LEASE_MS));
    // Asked for by hand, it is tried again although the routine is paused.
    let schedule = Schedule::parse("0 9 * * *").unwrap();
    let standing = record.standing("tidy", &schedule, 0, WED + START_LEASE_MS, &|_| 0);
    assert_eq!(standing.due.map(|due| due.attempt), Some(2));
    record.started("tidy-1", WED);
    assert!(record.occupies(None, WED + DAY));
    let waits = RunRow {
        state: Some(WorkState::Ready),
        ..RunRow::default()
    };
    assert!(!record.occupies(Some(&waits), WED + DAY));
}
