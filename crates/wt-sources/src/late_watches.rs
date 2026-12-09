//! Timed watches that came due while nothing judged them: no engine ran
//! (no wt service, no board), the machine slept, or an engine ran without
//! the facts watches need. Each one already says it is late when it is
//! delivered; this finds them once per gap so the person hears about the
//! gap itself.

use wt_core::watch::{LocalClock, Watch, WatchAction};

/// A gap between two evaluations longer than this means nothing was
/// evaluating. A live engine records itself at least once a minute (the
/// queue report's heartbeat) and judges watches every second; a restart,
/// in place or after an update, takes seconds. Five minutes is well clear
/// of both, and anything shorter is covered by the late text on the wake.
pub const MISSED_GAP_MS: i64 = 5 * 60_000;

/// [`MISSED_GAP_MS`], or `WT_MISSED_WAKE_GAP_MS` so the native check can
/// make a gap in seconds.
pub fn missed_gap_ms() -> i64 {
    std::env::var("WT_MISSED_WAKE_GAP_MS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(MISSED_GAP_MS)
}

/// What an earlier engine's queue report says about it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Prior {
    /// When it last judged watches.
    pub judged_ms: Option<i64>,
    /// When it last recorded itself, judging or not.
    pub alive_ms: Option<i64>,
}

impl Prior {
    /// From the report's text. A report from a build before `judged_at_ms`
    /// wrote it only while judging, so its `updated_at_ms` is both.
    pub fn from_report(raw: &str) -> Self {
        let Ok(report) = serde_json::from_str::<serde_json::Value>(raw) else {
            return Self::default();
        };
        let alive_ms = report
            .get("updated_at_ms")
            .and_then(serde_json::Value::as_i64);
        let judged_ms = match report.get("judged_at_ms") {
            Some(judged) => judged.as_i64(),
            None => alive_ms,
        };
        Self {
            judged_ms,
            alive_ms,
        }
    }
}

/// A gap in judging watches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gap {
    /// When watches were last judged before it.
    pub since_ms: i64,
    /// An engine ran during it but could not judge watches, rather than
    /// nothing running at all.
    pub unjudged: bool,
}

/// When watches were last judged, and when an engine last ran, from durable
/// evidence at start (the previous engine's queue report) and from this
/// engine's own passes after.
#[derive(Debug)]
pub struct EvaluationGap {
    judged_ms: Option<i64>,
    /// The previous engine's last sign of life.
    prior_alive_ms: Option<i64>,
    /// This engine's first pass, and its last pass before the current one.
    started_ms: Option<i64>,
    alive_ms: Option<i64>,
    current_ms: Option<i64>,
    threshold_ms: i64,
}

impl EvaluationGap {
    /// A first run (no prior judgement) reports nothing.
    pub fn new(prior: Prior, threshold_ms: i64) -> Self {
        Self {
            judged_ms: prior.judged_ms,
            prior_alive_ms: prior.alive_ms,
            started_ms: None,
            alive_ms: None,
            current_ms: None,
            threshold_ms,
        }
    }

    /// Every pass of the engine, before it judges anything: the engine is
    /// running whether or not this pass can judge watches.
    pub fn begin(&mut self, now_ms: i64) {
        self.started_ms.get_or_insert(now_ms);
        self.alive_ms = self.alive_ms.max(self.current_ms);
        self.current_ms = Some(now_ms);
    }

    /// A pass that judges watches at `now_ms`. Returns the gap before it if
    /// it was longer than the threshold, once per gap.
    pub fn judged(&mut self, now_ms: i64) -> Option<Gap> {
        let gap =
            self.judged_ms
                .filter(|last| now_ms.saturating_sub(*last) > self.threshold_ms)
                .map(|since_ms| Gap {
                    since_ms,
                    // Passes run every second while the engine is up; one well
                    // inside the gap means it ran there. Evidence from a sleep
                    // is the pass just before it. This engine counts only from
                    // its own start: the passes before its facts first arrive
                    // are startup, not an engine that could not judge.
                    unjudged: self.prior_alive_ms.is_some_and(|alive| {
                        alive.saturating_sub(since_ms) > self.threshold_ms / 2
                    }) || self.alive_ms.is_some_and(|alive| {
                        let from = self
                            .started_ms
                            .map_or(since_ms, |started| started.max(since_ms));
                        alive.saturating_sub(from) > self.threshold_ms / 2
                    }),
                });
        self.judged_ms = Some(self.judged_ms.map_or(now_ms, |last| last.max(now_ms)));
        gap
    }
}

/// What a missed watch does when it fires.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Does {
    Wake,
    Notify,
    /// A `--blocked-on --until` gate with no `--then`: it only unblocks.
    ClearGate,
}

impl Does {
    fn of(watch: &Watch) -> Self {
        if watch.then.get(WatchAction::Wake).is_some() {
            Self::Wake
        } else if watch.then.get(WatchAction::Notify).is_some() {
            Self::Notify
        } else {
            Self::ClearGate
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Wake => "wake-up",
            Self::Notify => "notification",
            Self::ClearGate => "gate clear",
        }
    }
}

/// One timed watch that came due during a gap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Missed {
    pub slug: String,
    pub does: Does,
    pub due_at_ms: i64,
}

/// Timed watches whose time fell after `since_ms` and more than `grace_ms`
/// before `now_ms`, and that were not met before the gap: the ones a
/// running engine would have delivered on time. One met since the gap began
/// counts, because a pass that cannot judge yet (an engine still reading
/// its facts at start) stamps a time that has passed all the same, and the
/// first judging pass would otherwise find nothing left to report. What is
/// listed still owes its actions: a delivered watch is gone from the list.
/// `fires_now` says whether a watch delivers on this pass: one a pause
/// holds, or whose worktree is gone, does not fire late now.
pub fn missed(
    watches: &[Watch],
    since_ms: i64,
    now_ms: i64,
    grace_ms: i64,
    fires_now: impl Fn(&Watch) -> bool,
) -> Vec<Missed> {
    let mut missed = watches
        .iter()
        .filter(|watch| watch.met_at_ms.is_none_or(|met| met > since_ms))
        .filter_map(|watch| {
            let due = crate::watch_facts::due_at_ms(watch)?;
            (due > since_ms && now_ms.saturating_sub(due) > grace_ms && fires_now(watch)).then(
                || Missed {
                    slug: watch.slug.clone(),
                    does: Does::of(watch),
                    due_at_ms: due,
                },
            )
        })
        .collect::<Vec<_>>();
    missed.sort_by(|a, b| a.due_at_ms.cmp(&b.due_at_ms).then(a.slug.cmp(&b.slug)));
    missed
}

/// The one attention line, and the [notify] body, for a gap.
pub fn notice(missed: &[Missed], gap: Gap, clock: LocalClock) -> String {
    let count = missed.len();
    let items = missed
        .iter()
        .map(|missed| {
            format!(
                "{} for {}, due {}, {} late",
                missed.does.label(),
                wt_core::sanitize_terminal_text(&missed.slug),
                wt_core::watch::describe_instant_with_utc(missed.due_at_ms, clock),
                wt_core::watch::countdown(clock.now_ms.saturating_sub(missed.due_at_ms)),
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    let why = if gap.unjudged {
        "while wt could not judge watches (its engine ran without the facts watches need, for some or all of that time)"
    } else {
        "while nothing was evaluating watches (no wt service or board was running, or the machine was asleep)"
    };
    format!(
        "{count} timed watch{} came due {why} and fire{} late now: {items}.",
        if count == 1 { "" } else { "es" },
        if count == 1 { "s" } else { "" },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use wt_core::watch::{WatchActions, parse};

    const NOON: i64 = 1_795_521_600_000;
    const MINUTE: i64 = 60_000;

    fn timed(id: &str, slug: &str, at: &str, wake: bool) -> Watch {
        timed_then(
            id,
            slug,
            at,
            if wake {
                WatchActions {
                    wake: Some("go".into()),
                    ..WatchActions::default()
                }
            } else {
                WatchActions {
                    notify: Some(String::new()),
                    ..WatchActions::default()
                }
            },
        )
    }

    fn timed_then(id: &str, slug: &str, at: &str, then: WatchActions) -> Watch {
        let clock = LocalClock {
            now_ms: NOON,
            utc_offset_minutes: 0,
        };
        Watch {
            id: id.into(),
            slug: slug.into(),
            incarnation: None,
            by: slug.into(),
            created_at_ms: NOON,
            utc_offset_minutes: 0,
            when: vec![parse(at, clock).unwrap()],
            then,
            met_at_ms: None,
            last_error: None,
            owner_gone: false,
            extra: Default::default(),
        }
    }

    #[test]
    fn a_first_run_with_no_evidence_reports_nothing() {
        let mut gap = EvaluationGap::new(Prior::default(), MISSED_GAP_MS);
        assert_eq!(gap.judged(NOON), None);
        assert_eq!(gap.judged(NOON + 1000), None);
    }

    fn stopped_at(ms: i64) -> Prior {
        Prior {
            judged_ms: Some(ms),
            alive_ms: Some(ms),
        }
    }

    fn all(_: &Watch) -> bool {
        true
    }

    /// The service was stopped at noon and started at 15:00: one gap, with
    /// two watches due in it, gives one notice naming both. The next start,
    /// shortly after, is no gap.
    #[test]
    fn a_gap_with_two_due_watches_is_one_notice_listing_both_once() {
        let watches = [
            timed("aaaaaa", "fix-login", "13:00", true),
            timed("bbbbbb", "payments", "12:30", false),
            // Not due yet.
            timed("cccccc", "later", "16:00", true),
        ];
        let restart = NOON + 3 * 60 * MINUTE;
        let mut gap = EvaluationGap::new(stopped_at(NOON), MISSED_GAP_MS);
        gap.begin(restart);
        let found_gap = gap.judged(restart).unwrap();
        assert_eq!(
            found_gap,
            Gap {
                since_ms: NOON,
                unjudged: false
            }
        );
        let since = found_gap.since_ms;
        let found = missed(&watches, since, restart, 2 * MINUTE, all);
        assert_eq!(
            found.iter().map(|m| m.slug.as_str()).collect::<Vec<_>>(),
            ["payments", "fix-login"]
        );
        let clock = LocalClock {
            now_ms: restart,
            utc_offset_minutes: 60,
        };
        assert_eq!(
            notice(&found, found_gap, clock),
            "2 timed watches came due while nothing was evaluating watches (no wt service or board was running, or the machine was asleep) and fire late now: notification for payments, due 01:30 PM (12:30 PM UTC), 2h 30m late; wake-up for fix-login, due 02:00 PM (01:00 PM UTC), 2h late."
        );
        // The same engine's next pass is no gap.
        gap.begin(restart + 1000);
        assert_eq!(gap.judged(restart + 1000), None);
        // A later start reads the report this engine kept fresh: no gap.
        let mut next = EvaluationGap::new(stopped_at(restart + 50_000), MISSED_GAP_MS);
        next.begin(restart + 70_000);
        assert_eq!(next.judged(restart + 70_000), None);
        // A watch met before the gap was judged in time, and a watch due
        // within the grace of now is not late.
        let mut met = timed("dddddd", "done", "11:30", true);
        met.met_at_ms = Some(NOON - 30 * MINUTE);
        let fresh = timed("eeeeee", "fresh", "14:59", true);
        assert_eq!(missed(&[met, fresh], since, restart, 2 * MINUTE, all), []);
        // The starting engine stamped this one a moment ago, on a pass
        // before it could judge: it fires late now like the others.
        let mut stamped = timed("ffffff", "stamped", "13:15", true);
        stamped.met_at_ms = Some(restart - 1000);
        assert_eq!(
            missed(&[stamped], since, restart, 2 * MINUTE, all)
                .iter()
                .map(|m| m.slug.as_str())
                .collect::<Vec<_>>(),
            ["stamped"]
        );
    }

    /// The machine slept with the engine running: its own passes stop and
    /// resume with a jump in wall time, which is a gap like a stop.
    #[test]
    fn a_sleep_inside_a_running_engine_is_a_gap() {
        let mut gap = EvaluationGap::new(Prior::default(), MISSED_GAP_MS);
        for at in [NOON, NOON + 1000] {
            gap.begin(at);
            assert_eq!(gap.judged(at), None);
        }
        let woke = NOON + 1000 + 8 * 60 * MINUTE;
        gap.begin(woke);
        let slept = gap.judged(woke).unwrap();
        assert_eq!(
            slept,
            Gap {
                since_ms: NOON + 1000,
                unjudged: false
            }
        );
        gap.begin(woke + 1000);
        assert_eq!(gap.judged(woke + 1000), None);
        let one = [timed("aaaaaa", "nightly", "17:00", true)];
        let found = missed(&one, NOON + 1000, woke, 2 * MINUTE, all);
        assert!(
            notice(
                &found,
                slept,
                LocalClock {
                    now_ms: woke,
                    utc_offset_minutes: 0
                }
            )
            .starts_with("1 timed watch came due while nothing was evaluating watches")
        );
        assert!(
            notice(
                &found,
                slept,
                LocalClock {
                    now_ms: woke,
                    utc_offset_minutes: 0
                }
            )
            .ends_with("and fires late now: wake-up for nightly, due 05:00 PM, 3h late.")
        );
        // A clock set back is no gap and does not move the mark back.
        gap.begin(woke - 60 * MINUTE);
        assert_eq!(gap.judged(woke - 60 * MINUTE), None);
        gap.begin(woke + 2000);
        assert_eq!(gap.judged(woke + 2000), None);
    }

    /// An engine that runs but cannot judge watches (its facts keep failing)
    /// leaves a gap measured from its last judgement, not from its last
    /// sign of life, and the notice does not claim nothing was running.
    #[test]
    fn an_engine_running_without_facts_is_a_gap_it_names() {
        let mut gap = EvaluationGap::new(Prior::default(), MISSED_GAP_MS);
        gap.begin(NOON);
        assert_eq!(gap.judged(NOON), None);
        let mut at = NOON;
        while at < NOON + 60 * MINUTE {
            at += 1000;
            gap.begin(at);
        }
        let back = gap.judged(at).unwrap();
        assert_eq!(
            back,
            Gap {
                since_ms: NOON,
                unjudged: true
            }
        );
        let one = [timed("aaaaaa", "nightly", "12:30", true)];
        let found = missed(&one, back.since_ms, at, 2 * MINUTE, all);
        let text = notice(
            &found,
            back,
            LocalClock {
                now_ms: at,
                utc_offset_minutes: 0,
            },
        );
        assert!(
            text.starts_with("1 timed watch came due while wt could not judge watches (its engine ran without the facts watches need"),
            "{text}"
        );
        assert!(
            !text.contains("no wt service or board was running"),
            "{text}"
        );
    }

    /// A start after a stop waits a few passes for its first facts. Those
    /// passes are startup inside the gap, not an engine that could not
    /// judge; a start that stays without facts for long is one.
    #[test]
    fn a_new_engine_waiting_for_its_first_facts_is_not_one_that_could_not_judge() {
        let restart = NOON + 3 * 60 * MINUTE;
        let mut gap = EvaluationGap::new(stopped_at(NOON), MISSED_GAP_MS);
        for at in (0..10).map(|second| restart + second * 1000) {
            gap.begin(at);
        }
        gap.begin(restart + 10_000);
        assert_eq!(
            gap.judged(restart + 10_000),
            Some(Gap {
                since_ms: NOON,
                unjudged: false
            })
        );
        let mut slow = EvaluationGap::new(stopped_at(NOON), MISSED_GAP_MS);
        let mut at = restart;
        while at < restart + MISSED_GAP_MS {
            slow.begin(at);
            at += 1000;
        }
        slow.begin(at);
        assert_eq!(
            slow.judged(at),
            Some(Gap {
                since_ms: NOON,
                unjudged: true
            })
        );
    }

    /// The previous engine kept writing its report while its facts failed:
    /// the next one measures the gap from when it last judged watches.
    #[test]
    fn a_report_from_an_engine_without_facts_still_shows_the_gap() {
        let stale = format!(
            r#"{{"pid":1,"updated_at_ms":{},"judged_at_ms":{NOON},"paused":false,"error":"automation facts unavailable","queued":[]}}"#,
            NOON + 60 * MINUTE
        );
        let prior = Prior::from_report(&stale);
        assert_eq!(prior.judged_ms, Some(NOON));
        let mut gap = EvaluationGap::new(prior, MISSED_GAP_MS);
        let restart = NOON + 61 * MINUTE;
        gap.begin(restart);
        assert_eq!(
            gap.judged(restart),
            Some(Gap {
                since_ms: NOON,
                unjudged: true
            })
        );
        // A report from before judged_at_ms: it was written while judging.
        let old = format!(r#"{{"pid":1,"updated_at_ms":{NOON},"queued":[]}}"#);
        assert_eq!(Prior::from_report(&old), stopped_at(NOON));
        // A report that never judged (an engine that never had facts).
        let never = format!(r#"{{"pid":1,"updated_at_ms":{NOON},"judged_at_ms":null}}"#);
        assert_eq!(Prior::from_report(&never).judged_ms, None);
        assert_eq!(Prior::from_report("not json"), Prior::default());
    }

    /// Each listed watch says what it does, and only watches that deliver on
    /// this pass are listed as firing late now.
    #[test]
    fn the_notice_names_what_each_watch_does_and_only_what_fires_now() {
        let gate = timed_then(
            "cccccc",
            "blocked",
            "12:20",
            WatchActions {
                unblock: Some("waiting on infra".into()),
                ..WatchActions::default()
            },
        );
        let watches = [
            timed("aaaaaa", "fix-login", "13:00", true),
            timed("bbbbbb", "payments", "12:30", false),
            gate,
            timed("dddddd", "paused", "12:40", true),
            timed("eeeeee", "removed", "12:50", false),
        ];
        let restart = NOON + 3 * 60 * MINUTE;
        let gap = Gap {
            since_ms: NOON,
            unjudged: false,
        };
        let held = |watch: &Watch| !["paused", "removed"].contains(&watch.slug.as_str());
        let found = missed(&watches, NOON, restart, 2 * MINUTE, held);
        let text = notice(
            &found,
            gap,
            LocalClock {
                now_ms: restart,
                utc_offset_minutes: 0,
            },
        );
        assert!(
            text.ends_with("and fire late now: gate clear for blocked, due 12:20 PM, 2h 40m late; notification for payments, due 12:30 PM, 2h 30m late; wake-up for fix-login, due 01:00 PM, 2h late."),
            "{text}"
        );
        assert_eq!(missed(&watches, NOON, restart, 2 * MINUTE, |_| false), []);
    }
}
