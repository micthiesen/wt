//! Timed watches that came due while nothing evaluated them: no engine ran
//! (no wt service, no board) or the machine slept. Each one already says it
//! is late when it is delivered; this finds them once per gap so the person
//! hears about the gap itself.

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

/// When watches were last judged, from durable evidence at start (the
/// previous engine's queue report) and from this engine's own passes after.
#[derive(Debug)]
pub struct EvaluationGap {
    last_ms: Option<i64>,
    threshold_ms: i64,
}

impl EvaluationGap {
    /// `prior_ms`: when an earlier engine last recorded itself; `None` on a
    /// first run, which then reports nothing.
    pub fn new(prior_ms: Option<i64>, threshold_ms: i64) -> Self {
        Self {
            last_ms: prior_ms,
            threshold_ms,
        }
    }

    /// A pass that judges watches at `now_ms`. Returns when the gap before
    /// it began if it was longer than the threshold, once per gap.
    pub fn pass(&mut self, now_ms: i64) -> Option<i64> {
        let gap = self
            .last_ms
            .filter(|last| now_ms.saturating_sub(*last) > self.threshold_ms);
        self.last_ms = Some(self.last_ms.map_or(now_ms, |last| last.max(now_ms)));
        gap
    }
}

/// One timed watch that came due during a gap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Missed {
    pub slug: String,
    pub wakes: bool,
    pub due_at_ms: i64,
}

/// Timed watches not yet met whose time fell after `since_ms` and more than
/// `grace_ms` before `now_ms`: the ones a running engine would have
/// delivered on time. A watch met before the gap is excluded by being met.
pub fn missed(watches: &[Watch], since_ms: i64, now_ms: i64, grace_ms: i64) -> Vec<Missed> {
    let mut missed = watches
        .iter()
        .filter(|watch| !watch.is_met())
        .filter_map(|watch| {
            let due = crate::watch_facts::due_at_ms(watch)?;
            (due > since_ms && now_ms.saturating_sub(due) > grace_ms).then(|| Missed {
                slug: watch.slug.clone(),
                wakes: watch.then.get(WatchAction::Wake).is_some(),
                due_at_ms: due,
            })
        })
        .collect::<Vec<_>>();
    missed.sort_by(|a, b| a.due_at_ms.cmp(&b.due_at_ms).then(a.slug.cmp(&b.slug)));
    missed
}

/// The one attention line, and the [notify] body, for a gap.
pub fn notice(missed: &[Missed], clock: LocalClock) -> String {
    let count = missed.len();
    let items = missed
        .iter()
        .map(|missed| {
            format!(
                "{} for {}, due {}, {} late",
                if missed.wakes {
                    "wake-up"
                } else {
                    "notification"
                },
                wt_core::sanitize_terminal_text(&missed.slug),
                wt_core::watch::describe_instant_with_utc(missed.due_at_ms, clock),
                wt_core::watch::countdown(clock.now_ms.saturating_sub(missed.due_at_ms)),
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    format!(
        "{count} timed watch{} came due while nothing was evaluating watches (no wt service or board was running, or the machine was asleep) and fire{} late now: {items}.",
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
            then: if wake {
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
            met_at_ms: None,
            last_error: None,
            owner_gone: false,
            extra: Default::default(),
        }
    }

    #[test]
    fn a_first_run_with_no_evidence_reports_nothing() {
        let mut gap = EvaluationGap::new(None, MISSED_GAP_MS);
        assert_eq!(gap.pass(NOON), None);
        assert_eq!(gap.pass(NOON + 1000), None);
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
        let mut gap = EvaluationGap::new(Some(NOON), MISSED_GAP_MS);
        let since = gap.pass(restart).unwrap();
        assert_eq!(since, NOON);
        let found = missed(&watches, since, restart, 2 * MINUTE);
        assert_eq!(
            found.iter().map(|m| m.slug.as_str()).collect::<Vec<_>>(),
            ["payments", "fix-login"]
        );
        let clock = LocalClock {
            now_ms: restart,
            utc_offset_minutes: 60,
        };
        assert_eq!(
            notice(&found, clock),
            "2 timed watches came due while nothing was evaluating watches (no wt service or board was running, or the machine was asleep) and fire late now: notification for payments, due 13:30 (12:30 UTC), 2h 30m late; wake-up for fix-login, due 14:00 (13:00 UTC), 2h late."
        );
        // The same engine's next pass is no gap.
        assert_eq!(gap.pass(restart + 1000), None);
        // A later start reads the report this engine kept fresh: no gap.
        let mut next = EvaluationGap::new(Some(restart + 50_000), MISSED_GAP_MS);
        assert_eq!(next.pass(restart + 70_000), None);
        // A watch delivered before the gap is met, and a watch due within
        // the grace of now is not late.
        let mut met = timed("dddddd", "done", "12:30", true);
        met.met_at_ms = Some(NOON + 30 * MINUTE);
        let fresh = timed("eeeeee", "fresh", "14:59", true);
        assert_eq!(missed(&[met, fresh], since, restart, 2 * MINUTE), []);
    }

    /// The machine slept with the engine running: its own passes stop and
    /// resume with a jump in wall time, which is a gap like a stop.
    #[test]
    fn a_sleep_inside_a_running_engine_is_a_gap() {
        let mut gap = EvaluationGap::new(None, MISSED_GAP_MS);
        assert_eq!(gap.pass(NOON), None);
        assert_eq!(gap.pass(NOON + 1000), None);
        let woke = NOON + 1000 + 8 * 60 * MINUTE;
        assert_eq!(gap.pass(woke), Some(NOON + 1000));
        assert_eq!(gap.pass(woke + 1000), None);
        let one = [timed("aaaaaa", "nightly", "17:00", true)];
        let found = missed(&one, NOON + 1000, woke, 2 * MINUTE);
        assert!(
            notice(
                &found,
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
                LocalClock {
                    now_ms: woke,
                    utc_offset_minutes: 0
                }
            )
            .ends_with("and fires late now: wake-up for nightly, due 17:00, 3h late.")
        );
        // A clock set back is no gap and does not move the mark back.
        assert_eq!(gap.pass(woke - 60 * MINUTE), None);
        assert_eq!(gap.pass(woke + 2000), None);
    }
}
