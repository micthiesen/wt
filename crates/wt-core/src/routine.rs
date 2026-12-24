//! Routines: work done on a schedule, each run in a worktree of its own.
//!
//! A routine is an `[[automations]]` rule with `on = "schedule"`. This module
//! holds what is durable about one ([`RoutineRecord`]) and every rule about
//! when it runs and how a run ends, as functions of that record, the schedule
//! and a clock.
//!
//! A run is written down, with the worktree name it will use, before anything
//! is created. That record, not the automation ledger, is what makes a run
//! happen once: a start that was cut short is resumed under the same name, and
//! an occurrence that was taken or passed over is never due again.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::{
    WorkState,
    schedule::{Offset, Schedule, day_label},
};

const MINUTE_MS: i64 = 60_000;
/// Failed runs in a row after which a routine stops until it is resumed.
pub const MAX_FAILURES: u32 = 3;
/// Tries at creating the worktree and starting its agent, per run.
pub const MAX_ATTEMPTS: u32 = 3;
/// Runs of all the repository's routines whose agents work at the same time.
pub const MAX_AT_WORK: usize = 2;
/// Runs kept per routine: what a new run is told about, and `wt routines`.
pub const RUNS_KEPT: usize = 20;
/// How long a start may take before another try may begin. Longer than
/// `START_TIMEOUT` in `wt_ops::routines`, so two never overlap.
pub const START_LEASE_MS: i64 = 15 * MINUTE_MS;
/// A run later than this is skipped however sparse its schedule. Shorter than
/// the automation ledger keeps its keys.
const MAX_LATE_MS: i64 = 7 * 24 * 60 * MINUTE_MS;

/// How a run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RoutineOutcome {
    Merged,
    /// The agent found nothing to do and left no commit.
    Nothing,
    /// Its pull request was closed without merging.
    Rejected,
    /// Given up, or its worktree was removed before it landed.
    Dropped,
    TimedOut,
    /// The worktree or its agent could not be started.
    Failed,
    #[serde(other)]
    Unknown,
}

impl RoutineOutcome {
    pub const fn failed(self) -> bool {
        matches!(self, Self::TimedOut | Self::Failed)
    }

    /// Nothing of the run is left to look at, so wt removes its worktree.
    pub const fn leaves_nothing(self) -> bool {
        matches!(self, Self::Merged | Self::Nothing)
    }

    pub const fn text(self) -> &'static str {
        match self {
            Self::Merged => "merged",
            Self::Nothing => "nothing to do",
            Self::Rejected => "PR closed",
            Self::Dropped => "dropped",
            Self::TimedOut => "timed out",
            Self::Failed => "failed",
            Self::Unknown => "ended",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RoutineRun {
    /// The occurrence it is for, or when it was asked for.
    pub due_ms: i64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub by_hand: bool,
    pub slug: String,
    pub attempt: u32,
    /// Not started yet: when the next try may begin.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_ms: Option<i64>,
    /// How long its agent has been at work while an engine watched, so that a
    /// night the machine slept does not count towards the time limit.
    pub worked_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<RoutineOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_ms: Option<i64>,
    /// Why it ended so: the agent's status note, or wt's own reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// What the run left for later ones (`wt routines note`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl RoutineRun {
    pub fn open(&self) -> bool {
        self.outcome.is_none()
    }

    /// Whether its agent is still to be started, for the first time or, with
    /// `started_ms` set, again.
    pub fn starting(&self) -> bool {
        self.started_ms.is_none() || self.retry_at_ms.is_some()
    }
}

/// One routine's durable state, by its rule id.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RoutineRecord {
    /// The schedule `since_ms` belongs to.
    pub schedule: String,
    /// Occurrences up to here are settled: run, passed over, or from before
    /// the routine had this schedule.
    pub since_ms: i64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub paused: bool,
    /// When a person asked for a run that has not begun.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_now_ms: Option<i64>,
    /// Failed runs since the last that did not fail.
    pub failures: u32,
    /// Oldest first.
    pub runs: Vec<RoutineRun>,
}

/// A run to begin or to resume.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DueRun {
    pub routine: String,
    pub due_ms: i64,
    pub attempt: u32,
}

/// Where a routine stands at an instant.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Standing {
    pub next_ms: Option<i64>,
    pub due: Option<DueRun>,
    /// Why a run that is due does not begin.
    pub waiting: Option<String>,
}

/// What wt sees of an open run's worktree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sight {
    Row(RunRow),
    /// The worktree was removed, and what its removal recorded.
    Removed {
        landed: bool,
        state: Option<WorkState>,
        note: Option<String>,
    },
    /// No worktree and no record of a removal.
    Gone,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunRow {
    pub state: Option<WorkState>,
    pub note: Option<String>,
    pub landed: bool,
    pub nothing_to_land: bool,
    pub pr: Option<u64>,
    pub pr_closed: bool,
    /// Its agent holds the merge (`wt babysit`).
    pub merging: bool,
    /// Its pull request is in a merge queue, which nobody has to attend.
    pub queued: bool,
    /// Whether the branch holds work is still being read.
    pub work_unread: bool,
}

impl RunRow {
    /// Whether the run's agent still has work to do, which the time limit and
    /// the number of runs at once count. A run that waits for a person has
    /// stopped spending anything.
    pub fn at_work(&self) -> bool {
        match self.state {
            None | Some(WorkState::Todo | WorkState::Working | WorkState::Review) => true,
            Some(WorkState::Ready) => self.merging && !self.queued,
            _ => false,
        }
    }

    fn merges_itself(&self) -> bool {
        self.state == Some(WorkState::Ready) && self.queued
    }
}

impl RoutineRecord {
    /// Note the routine's schedule. A routine first seen, or given another
    /// schedule, starts from now: it owes nothing for the past.
    pub fn adopt(&mut self, schedule: &str, now_ms: i64) -> bool {
        if self.schedule == schedule {
            return false;
        }
        self.schedule = schedule.to_owned();
        self.since_ms = now_ms;
        true
    }

    /// The worktree of the newest run, when that run is over and its worktree
    /// `still_asks` for a person.
    pub fn asks(&self, still_asks: impl Fn(&str) -> bool) -> Option<&str> {
        let last = self.runs.last().filter(|run| !run.open())?;
        still_asks(&last.slug).then_some(last.slug.as_str())
    }

    pub fn open_run(&self) -> Option<&RoutineRun> {
        self.runs.iter().rev().find(|run| run.open())
    }

    /// Whether the open run takes one of the places for agents at work. `row`
    /// is its worktree as the board shows it; one not visible is taken to be
    /// at work. A run that has not started counts only while a try may be under
    /// way: nothing tries again for a routine paused or taken out of the
    /// configuration, and its place must not stay taken.
    pub fn occupies(&self, row: Option<&RunRow>, now_ms: i64) -> bool {
        self.open_run().is_some_and(|run| {
            if run.starting() {
                run.retry_at_ms.is_some_and(|at| at > now_ms)
            } else {
                row.is_none_or(RunRow::at_work)
            }
        })
    }

    fn open_run_mut(&mut self, slug: &str) -> Option<&mut RoutineRun> {
        self.runs
            .iter_mut()
            .find(|run| run.open() && run.slug == slug)
    }

    /// Stopped by its failures.
    pub fn stopped(&self) -> bool {
        self.failures >= MAX_FAILURES
    }

    /// The scheduled occurrence that may still run: the last one, unless it
    /// was settled or the next is already nearer. A machine that slept
    /// through several owes one run at most.
    fn owed(&self, schedule: &Schedule, now_ms: i64, offset: Offset<'_>) -> Option<i64> {
        let due = schedule.latest(now_ms, offset)?;
        let late = now_ms - due;
        let nearer = schedule
            .next_after(now_ms, offset)
            .is_none_or(|next| late <= next - now_ms);
        (due > self.since_ms && nearer && late <= MAX_LATE_MS).then_some(due)
    }

    /// `at_work` counts the open runs of every routine whose agents work,
    /// this one's included.
    pub fn standing(
        &self,
        id: &str,
        schedule: &Schedule,
        at_work: usize,
        now_ms: i64,
        offset: Offset<'_>,
    ) -> Standing {
        let halted = self.paused || self.stopped();
        let mut standing = Standing {
            next_ms: (!halted)
                .then(|| schedule.next_after(now_ms, offset))
                .flatten(),
            ..Standing::default()
        };
        let due = |due_ms, attempt| DueRun {
            routine: id.to_owned(),
            due_ms,
            attempt,
        };
        if let Some(run) = self.open_run().filter(|run| run.starting()) {
            if self.paused && !run.by_hand {
                standing.waiting = Some("paused while starting".to_owned());
            } else if run.retry_at_ms.is_none_or(|at| at <= now_ms) {
                standing.due = Some(due(run.due_ms, run.attempt + 1));
            } else {
                standing.waiting = Some(format!("starting {}", run.slug));
            }
            return standing;
        }
        let owed = match self.run_now_ms {
            Some(asked) => Some(asked),
            None if halted => None,
            None => self.owed(schedule, now_ms, offset),
        };
        let Some(due_ms) = owed else {
            return standing;
        };
        if let Some(open) = self.open_run() {
            standing.waiting = Some(format!("the last run, {}, is not finished", open.slug));
        } else if at_work >= MAX_AT_WORK {
            standing.waiting = Some(format!("{at_work} routine runs are already at work"));
        } else {
            standing.due = Some(due(due_ms, 1));
        }
        standing
    }

    /// Write down that `due` begins, before anything of it exists, and return
    /// its run. Refused when the record moved on since `due` was judged.
    pub fn begin(
        &mut self,
        due: &DueRun,
        now_ms: i64,
        name: impl FnOnce() -> String,
    ) -> Option<RoutineRun> {
        let lease = Some(now_ms + START_LEASE_MS);
        if let Some(index) = self.runs.iter().position(RoutineRun::open) {
            let run = &mut self.runs[index];
            if !run.starting() || run.due_ms != due.due_ms || run.attempt >= due.attempt {
                return None;
            }
            run.attempt = due.attempt;
            run.retry_at_ms = lease;
            return Some(run.clone());
        }
        let by_hand = self.run_now_ms == Some(due.due_ms);
        if by_hand {
            self.run_now_ms = None;
        } else if due.due_ms <= self.since_ms {
            return None;
        } else {
            self.since_ms = due.due_ms;
        }
        let run = RoutineRun {
            due_ms: due.due_ms,
            by_hand,
            slug: name(),
            attempt: due.attempt,
            retry_at_ms: lease,
            ..RoutineRun::default()
        };
        self.runs.push(run.clone());
        let extra = self.runs.len().saturating_sub(RUNS_KEPT);
        self.runs.drain(..extra);
        Some(run)
    }

    pub fn started(&mut self, slug: &str, now_ms: i64) -> bool {
        let Some(run) = self.open_run_mut(slug).filter(|run| run.starting()) else {
            return false;
        };
        run.started_ms.get_or_insert(now_ms);
        run.retry_at_ms = None;
        true
    }

    /// The agent of a started run is gone before the run ended, as after a
    /// reboot: have it started again, as one more try. Returns whether the
    /// tries are used up instead, or `None` when this is not such a run or a
    /// pause keeps it from starting.
    pub fn agent_lost(&mut self, slug: &str, now_ms: i64) -> Option<bool> {
        let paused = self.paused;
        let run = self
            .open_run_mut(slug)
            .filter(|run| !run.starting() && (run.by_hand || !paused))?;
        if run.attempt >= MAX_ATTEMPTS {
            return Some(true);
        }
        run.retry_at_ms = Some(now_ms);
        run.reason = Some("its agent stopped".to_owned());
        Some(false)
    }

    /// A try to start the run failed. After the last one the run is over.
    /// Returns whether it is.
    pub fn start_failed(&mut self, slug: &str, reason: &str, now_ms: i64) -> bool {
        let Some(run) = self.open_run_mut(slug).filter(|run| run.starting()) else {
            return false;
        };
        run.reason = Some(reason.to_owned());
        if run.attempt < MAX_ATTEMPTS {
            // 5 minutes, then 20: long enough for a machine that just woke to
            // reach the network.
            run.retry_at_ms = Some(now_ms + 5 * MINUTE_MS * 4i64.pow(run.attempt - 1));
            return false;
        }
        self.finish(
            slug,
            RoutineOutcome::Failed,
            Some(reason.to_owned()),
            now_ms,
        )
    }

    /// End the open run. Returns whether there was one.
    pub fn finish(
        &mut self,
        slug: &str,
        outcome: RoutineOutcome,
        reason: Option<String>,
        now_ms: i64,
    ) -> bool {
        let Some(run) = self.open_run_mut(slug) else {
            return false;
        };
        run.outcome = Some(outcome);
        run.ended_ms = Some(now_ms);
        run.retry_at_ms = None;
        run.reason = reason;
        self.failures = if outcome.failed() {
            self.failures + 1
        } else {
            0
        };
        true
    }

    /// Note what the engine saw of a started run. Returns whether anything
    /// changed.
    pub fn observe(&mut self, slug: &str, pr: Option<u64>, worked_ms: i64) -> bool {
        let Some(run) = self.open_run_mut(slug) else {
            return false;
        };
        let changed = worked_ms > 0 || (pr.is_some() && run.pr != pr);
        run.worked_ms += worked_ms;
        run.pr = pr.or(run.pr);
        changed
    }

    /// Ask for a run now.
    pub fn request(&mut self, now_ms: i64) -> Result<(), String> {
        if let Some(run) = self.open_run() {
            return Err(format!(
                "its last run, {}, is not finished: merge, drop or remove that worktree first",
                run.slug
            ));
        }
        if self.run_now_ms.is_none() {
            self.run_now_ms = Some(now_ms);
        }
        Ok(())
    }

    /// Clear the pause and the failures that stopped it. What came due
    /// meanwhile is passed over.
    pub fn resume(&mut self, now_ms: i64) -> bool {
        let halted = self.paused || self.stopped();
        self.paused = false;
        self.failures = 0;
        if halted {
            self.since_ms = self.since_ms.max(now_ms);
        }
        halted
    }
}

/// A routine in a word, for `wt routines` and the board.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RoutineState {
    /// Waiting for its next time.
    #[default]
    Scheduled,
    /// Due, and held back for a moment by the runs at work.
    Waiting,
    DueNow,
    Starting,
    Working,
    /// A run waits for a person: to merge it, or to look at one that failed.
    NeedsYou,
    /// Its last start failed; it goes on at its next time.
    Failing,
    Paused,
    /// Stopped by its failures until a person resumes it.
    Stopped,
    /// Its configuration has a mistake, so it does not run at all.
    NotLoaded,
}

impl RoutineState {
    pub const fn text(self) -> &'static str {
        match self {
            Self::Scheduled => "scheduled",
            Self::Waiting => "waiting",
            Self::DueNow => "due now",
            Self::Starting => "starting",
            Self::Working => "working",
            Self::NeedsYou => "needs you",
            Self::Failing => "failing",
            Self::Paused => "paused",
            Self::Stopped => "stopped",
            Self::NotLoaded => "not loaded",
        }
    }
}

/// A routine's state, and what there is to say about it. `row` is the board's
/// view of the open run, when it has one; `asks` is the worktree of a run
/// that ended and still asks for a person.
pub fn describe(
    record: &RoutineRecord,
    standing: &Standing,
    row: Option<&RunRow>,
    asks: Option<&str>,
) -> (RoutineState, String) {
    let mut detail = Vec::new();
    let mut state = match record.open_run() {
        Some(run) => {
            let started = !run.starting();
            let mut name = run.slug.clone();
            if let Some(pr) = run.pr {
                name.push_str(&format!(" (#{pr})"));
            }
            if !started && run.attempt > 1 {
                name.push_str(&format!(", try {}", run.attempt));
            }
            detail.push(name);
            if started && standing.waiting.is_some() {
                detail.push("the next run waits for it".to_owned());
            }
            match (started, row) {
                (false, _) => RoutineState::Starting,
                (true, Some(row)) if !row.at_work() && !row.merges_itself() => {
                    RoutineState::NeedsYou
                }
                (true, _) => RoutineState::Working,
            }
        }
        None => match (&standing.waiting, &standing.due) {
            (Some(why), _) => {
                detail.push(why.clone());
                RoutineState::Waiting
            }
            (None, Some(_)) => RoutineState::DueNow,
            (None, None) if record.failures > 0 => RoutineState::Failing,
            (None, None) => RoutineState::Scheduled,
        },
    };
    if let Some(slug) = asks {
        detail.push(slug.to_owned());
        state = RoutineState::NeedsYou;
    }
    if record.stopped() {
        state = RoutineState::Stopped;
    } else if record.paused {
        if matches!(state, RoutineState::Scheduled | RoutineState::Failing) {
            state = RoutineState::Paused;
        } else {
            detail.push("paused".to_owned());
        }
    }
    if record.failures > 0 {
        let runs = match record.failures {
            1 => "1 failed run".to_owned(),
            runs => format!("{runs} failed runs"),
        };
        detail.push(if record.stopped() {
            runs
        } else {
            format!("{runs}, stops at {MAX_FAILURES}")
        });
    }
    (state, detail.join(" · "))
}

/// How a started run ended, by what its worktree shows; `None` while it is
/// open. A pull request read some time ago is enough: merged and closed are
/// final, and anything else keeps the run open.
pub fn ending(run: &RoutineRun, sight: &Sight) -> Option<(RoutineOutcome, Option<String>)> {
    match sight {
        Sight::Row(row) => {
            let note = row.note.clone();
            if row.landed {
                Some((RoutineOutcome::Merged, note))
            } else if row.nothing_to_land {
                Some((RoutineOutcome::Nothing, note))
            } else if row.pr_closed {
                Some((RoutineOutcome::Rejected, note))
            } else if row.state == Some(WorkState::Dropped) && !row.work_unread {
                Some((RoutineOutcome::Dropped, note))
            } else {
                None
            }
        }
        Sight::Removed {
            landed,
            state,
            note,
        } => {
            let ended = if *landed {
                RoutineOutcome::Merged
            } else if run.pr.is_some() {
                RoutineOutcome::Rejected
            } else if matches!(state, Some(WorkState::Dropped | WorkState::Verified)) {
                RoutineOutcome::Nothing
            } else {
                RoutineOutcome::Dropped
            };
            Some((ended, note.clone()))
        }
        Sight::Gone => Some((
            RoutineOutcome::Dropped,
            Some("its worktree is gone".to_owned()),
        )),
    }
}

/// A free name for a run's worktree: `dead-code-dec23`, then
/// `dead-code-dec23-2`. The month is in letters because `dead-code-2026-12`
/// could read as an issue id.
pub fn run_name(id: &str, due_ms: i64, offset: Offset<'_>, taken: &BTreeSet<String>) -> String {
    let base: String = id
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let base = format!("{base}-{}", day_label(due_ms, offset));
    std::iter::once(base.clone())
        .chain((2..).map(|n| format!("{base}-{n}")))
        .find(|name| !taken.contains(name))
        .unwrap_or(base)
}

#[cfg(test)]
#[path = "routine/tests.rs"]
mod tests;
