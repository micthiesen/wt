//! How a stored watch reads to a person: each condition's truth as the
//! engine last recorded it. `wt watch` and the board both show this, so a
//! condition never says one thing in a shell and another on a row.

use wt_core::watch::{Condition, Watch, WatchCondition, probe_failing_prefix};

/// A condition's truth as the engine last recorded it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Shown {
    Holds,
    NotYet(Option<String>),
    Unknown(String),
    /// No engine has judged the watch since it was set, so nothing is
    /// recorded to read: not "not yet", which is an answer.
    NotEvaluated,
}

impl Shown {
    pub fn word(&self) -> &'static str {
        match self {
            Self::Holds => "holds",
            Self::NotYet(_) => "not yet",
            Self::Unknown(_) => "unknown",
            Self::NotEvaluated => "not evaluated yet",
        }
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Holds => None,
            Self::NotYet(reason) => reason.as_deref(),
            Self::Unknown(reason) => Some(reason),
            Self::NotEvaluated => Some("the wt engine evaluates watches"),
        }
    }
}

/// Read a condition's stored record. The record keeps since when a
/// condition has held and the watch's last problem, not every "unknown", so
/// a condition nothing has reported on reads "not yet" once an engine has
/// judged the watch, and "unknown" while none runs. `idle` says why none
/// does.
pub fn shown(watch: &Watch, cond: &WatchCondition, now_ms: i64, idle: Option<&str>) -> Shown {
    if cond.latched || watch.is_met() {
        return Shown::Holds;
    }
    if let Condition::At { at_ms } = cond.cond {
        return if now_ms >= at_ms {
            Shown::Holds
        } else {
            Shown::NotYet(None)
        };
    }
    if let Some(since) = cond.first_held_at_ms {
        return match cond.delay {
            Some(delay) if now_ms < since.saturating_add(delay.as_ms()) => {
                Shown::NotYet(Some(format!("holding, {delay} not yet over")))
            }
            _ => Shown::Holds,
        };
    }
    if let Some(idle) = idle {
        return Shown::Unknown(idle.to_owned());
    }
    // Each condition takes only a problem that names it; any other stays
    // on the watch's own `problem:` line rather than beside the wrong one.
    let about_this = |error: &&String| {
        if let Some(stage) = cond.awaits_stage()
            && error.starts_with(&probe_failing_prefix(stage))
        {
            return true;
        }
        match &cond.cond {
            Condition::Check { id, .. } => {
                error.starts_with(&format!("check {id} "))
                    || error.starts_with(&format!("check {id}: "))
                    || error.starts_with(&format!("no [[checks]] entry has id \"{id}\""))
            }
            Condition::Pr { number, .. } => error.starts_with(&format!("#{number} ")),
            _ => false,
        }
    };
    match watch.last_error.as_ref().filter(about_this) {
        // Beside its condition the problem need not name the check again.
        Some(error) => Shown::Unknown(match &cond.cond {
            Condition::Check { id, .. } => error
                .strip_prefix(&format!("check {id} "))
                .or_else(|| error.strip_prefix(&format!("check {id}: ")))
                .unwrap_or(error)
                .to_owned(),
            _ => error.clone(),
        }),
        None if watch.evaluated_at_ms().is_some() => Shown::NotYet(None),
        None => Shown::NotEvaluated,
    }
}

pub use wt_core::watch::headline;

#[cfg(test)]
mod tests {
    use super::*;

    /// A failing probe is the problem of the condition waiting for that
    /// stage's deploy, not of a check that happens to share the watch.
    #[test]
    fn a_problem_shows_beside_the_condition_it_names() {
        use wt_core::{
            VerifyStage,
            watch::{LocalClock, WatchActions, parse, probe_failing_problem},
        };
        const NOON: i64 = 1_800_000_000_000;
        let clock = LocalClock {
            now_ms: NOON,
            utc_offset_minutes: 0,
        };
        let mut watch = Watch {
            id: "aaaaaa".into(),
            slug: "one".into(),
            incarnation: None,
            by: "one".into(),
            created_at_ms: NOON,
            utc_offset_minutes: 0,
            when: ["check:smoke", "production"]
                .iter()
                .map(|arg| parse(arg, clock).unwrap())
                .collect(),
            then: WatchActions::default(),
            met_at_ms: None,
            last_error: Some(probe_failing_problem(VerifyStage::Production, "exit 1")),
            owner_gone: false,
            extra: Default::default(),
        };
        watch.extra.insert("evaluatedAtMs".into(), NOON.into());
        let at = |index: usize, watch: &Watch| shown(watch, &watch.when[index], NOON, None);
        assert_eq!(at(0, &watch), Shown::NotYet(None));
        assert_eq!(
            at(1, &watch),
            Shown::Unknown(probe_failing_problem(VerifyStage::Production, "exit 1"))
        );
        // A staging probe is no production condition's problem either.
        watch.last_error = Some(probe_failing_problem(VerifyStage::Staging, "exit 1"));
        assert_eq!(at(1, &watch), Shown::NotYet(None));
        assert_eq!(at(0, &watch), Shown::NotYet(None));
        // The check's own failure goes beside it, without its name.
        watch.last_error = Some("check smoke exited 3: vault sealed".into());
        assert_eq!(
            at(0, &watch),
            Shown::Unknown("exited 3: vault sealed".into())
        );
        assert_eq!(at(1, &watch), Shown::NotYet(None));
        watch.last_error = Some("check other exited 3: sealed".into());
        assert_eq!(at(0, &watch), Shown::NotYet(None));
    }

    #[test]
    fn the_headline_is_the_first_line_that_says_something() {
        assert_eq!(
            headline("\n  \n  Run the smoke test.\nThen report."),
            "Run the smoke test."
        );
        assert_eq!(headline(""), "");
        let long = "x".repeat(100);
        assert_eq!(headline(&long).chars().count(), 80);
    }
}
