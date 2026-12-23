//! What a worktree still owes: one list, derived here and nowhere else.
//!
//! An item is a gate (what blocks merging), a check (a post-merge
//! verification owed in a stage) or a step (anything else the worktree comes
//! back for). It is waiting or due. The board, the details pane, cleanup,
//! removal hazards and command output all read [`owed_items`]; nothing else
//! decides what a row owes.
//!
//! A merge gate is owed only until the row's own work lands: the merge it
//! held back has then happened, so the gate is not an item of a landed row
//! and never holds its phase or its cleanup. A wake set to follow the gate
//! (`--then`) is still owed, as the step it is.
//!
//! A wake that is delivered after its worktree's own work landed does not
//! vanish: it becomes a due step, kept as an [`OwedRecord`] until it is
//! closed with evidence.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::{
    Landing, VerifyStage, WorkState, WorkStatusRecord, check_standings,
    provided::{ProvidedBy, ProvidedStanding, RowProvided},
    watch::{self, Condition, LocalClock, RowState, Watch, WatchCondition},
};

/// Due steps one worktree may hold. Past it the oldest is dropped.
pub const OWED_PER_SLUG_MAX: usize = 20;

/// How every removal hazard about something owed starts.
pub const OWED_HAZARD: &str = "still owes";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OwedKind {
    /// The merge gate. Cleared by wt when its conditions hold, or by a
    /// person.
    Gate,
    /// A post-merge verification owed in a stage.
    Check,
    /// Anything else the worktree comes back for.
    Step,
}

impl OwedKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Gate => "gate",
            Self::Check => "check",
            Self::Step => "step",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OwedState {
    Waiting,
    Due,
}

impl OwedState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Due => "due",
        }
    }
}

/// Where a landed row stands with what it owes. Derived, never asserted.
/// Not a [`WorkState`]: an older build reads a state it does not know as no
/// status at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OwedPhase {
    /// Something is due.
    Due,
    /// Something is open and nothing is due.
    Waiting,
    /// Nothing is open: the row can be cleaned up.
    Done,
}

impl OwedPhase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Due => "due",
            Self::Waiting => "waiting",
            Self::Done => "done",
        }
    }
}

/// Whether a wake's worktree had landed its own work when the wake was
/// delivered. Decided when the fire is evaluated and handed to the store by
/// both the delivery path and the heal path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwnerLanding {
    Landed,
    /// The wake is coordination before landing (rebase when X merges, test
    /// at 5pm): delivering it closes it.
    NotLanded,
    /// A PR exists, the hosting data is stale and nothing local proves
    /// either way. Counts as landed: the step must be closed.
    Unknown,
}

impl OwnerLanding {
    /// Whether a wake delivered under this landing becomes a due step.
    pub const fn owes(self) -> bool {
        !matches!(self, Self::NotLanded)
    }
}

/// A step that came due: a wake delivered to a worktree whose work had
/// landed. Stored in the state's `"owed"` array until it is closed, and on
/// the removal record (`removed[].owed`) once its worktree is removed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwedRecord {
    /// The id of the wake watch it came from; what `wt done <id>` takes.
    pub id: String,
    pub slug: String,
    /// The owner's `createdAt` when the wake was set; see
    /// [`Watch::incarnation`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incarnation: Option<String>,
    /// Who set the wake.
    pub by: String,
    /// The wake's prompt.
    pub what: String,
    /// The conditions that held, in words.
    pub when_text: String,
    pub due_at_ms: i64,
    /// The setter's local UTC offset, for a wake set again from this step.
    #[serde(default)]
    pub utc_offset_minutes: i32,
    /// The wake was sent without proof it reached the session.
    #[serde(default, skip_serializing_if = "is_false")]
    pub unconfirmed: bool,
    /// It must happen before the next production release.
    #[serde(default, skip_serializing_if = "is_false")]
    pub before_release: bool,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl OwedRecord {
    /// The due step a delivered wake becomes. `None` when the watch owes no
    /// wake.
    pub fn from_wake(watch: &Watch, due_at_ms: i64, unconfirmed: bool) -> Option<Self> {
        Some(Self {
            id: watch.id.clone(),
            slug: watch.slug.clone(),
            incarnation: watch.incarnation.clone(),
            by: watch.by.clone(),
            what: watch.then.wake.clone()?,
            when_text: watch.summary_met(),
            due_at_ms,
            utc_offset_minutes: watch.utc_offset_minutes,
            unconfirmed,
            before_release: watch.before_release(),
            extra: Map::new(),
        })
    }

    /// Whether `created_at` names the worktree this step belongs to; see
    /// [`Watch::owned_by`].
    pub fn owned_by(&self, created_at: Option<&str>) -> bool {
        self.incarnation.as_deref() == created_at
    }
}

/// What an item waits for, as far as display needs it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "on")]
pub enum OwedWhen {
    /// A gate with no watch: a person clears it.
    Person,
    /// A watch's conditions, all of which must hold.
    Conditions { when: Vec<WatchCondition> },
    /// A check: the change reaching its stage, and not before a time when
    /// it was put off.
    Stage {
        stage: VerifyStage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        not_before_ms: Option<i64>,
    },
    /// A due step: the conditions that held, in the words kept of them.
    Held { what: String },
}

/// What makes an item a verification provider's check and not wt's own:
/// the provider keeps its result, so wt closes nothing and gives the
/// provider's commands instead.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvidedItem {
    /// The provider's short name.
    pub source: String,
    pub pr: u64,
    /// `None` for a pull request whose checks the provider has not listed
    /// yet.
    pub check_id: Option<String>,
    pub by: ProvidedBy,
    #[serde(flatten)]
    pub standing: ProvidedStanding,
    /// Set while the provider cannot be read: when this was last read.
    pub stale_since_ms: Option<i64>,
    /// The commands that record a pass, a failure and the fix.
    pub pass: Option<String>,
    pub fail: Option<String>,
    pub fix: Option<String>,
    /// What went wrong, for a check recorded broken.
    pub note: Option<String>,
    /// The provider's page for the pull request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl ProvidedItem {
    /// `relay #412 deploy-config`: the check as its provider names it.
    pub fn label(&self) -> String {
        match &self.check_id {
            Some(id) => format!("{} #{} {id}", self.source, self.pr),
            None => format!("{} #{}", self.source, self.pr),
        }
    }

    pub const fn broken(&self) -> bool {
        matches!(
            self.standing,
            ProvidedStanding::Broken
                | ProvidedStanding::AwaitingFix(_)
                | ProvidedStanding::Recheck(_)
        )
    }

    pub const fn fix_pr(&self) -> Option<u64> {
        match self.standing {
            ProvidedStanding::AwaitingFix(fix) | ProvidedStanding::Recheck(fix) => Some(fix),
            _ => None,
        }
    }

    /// The commands to give for where the check stands, each with what it
    /// is for: `pass` and `fail` while it can be run, `fix` once it is
    /// broken and needs one.
    pub fn commands(&self) -> Vec<(&'static str, &str)> {
        fn listed<'a>(
            label: &'static str,
            command: &'a Option<String>,
        ) -> Option<(&'static str, &'a str)> {
            command.as_deref().map(|command| (label, command))
        }
        match self.standing {
            ProvidedStanding::Due | ProvidedStanding::Recheck(_) => {
                [listed("pass", &self.pass), listed("fail", &self.fail)]
                    .into_iter()
                    .flatten()
                    .collect()
            }
            ProvidedStanding::Broken => listed("fix", &self.fix).into_iter().collect(),
            _ => Vec::new(),
        }
    }

    /// Where the check stands in a few words, for a narrow column. A check
    /// that is simply due says nothing: its mark does.
    pub fn brief(&self) -> Option<String> {
        match self.standing {
            ProvidedStanding::Closed | ProvidedStanding::AwaitingDeploy => None,
            ProvidedStanding::Unlisted => Some("not listed yet".to_owned()),
            ProvidedStanding::Automatic => Some("runs by itself".to_owned()),
            ProvidedStanding::Due if self.by == ProvidedBy::Person => {
                Some("needs a person".to_owned())
            }
            ProvidedStanding::Due => None,
            ProvidedStanding::Broken => Some("broken, needs a fix".to_owned()),
            ProvidedStanding::AwaitingFix(fix) => Some(format!("awaiting fix #{fix}")),
            ProvidedStanding::Recheck(fix) => Some(format!("fix #{fix} deployed")),
        }
    }

    fn words(&self, stage: VerifyStage, clock: LocalClock) -> String {
        let stage = stage.as_str();
        let words = match self.standing {
            ProvidedStanding::Closed => "closed".to_owned(),
            ProvidedStanding::Unlisted => format!("not listed by {} yet", self.source),
            ProvidedStanding::AwaitingDeploy => format!("awaiting {stage} deploy"),
            ProvidedStanding::Automatic => "runs by itself".to_owned(),
            ProvidedStanding::Due if self.by == ProvidedBy::Person => {
                format!("due in {stage}, needs a person")
            }
            ProvidedStanding::Due => format!("due in {stage}"),
            ProvidedStanding::Broken => format!("broken in {stage}, needs a fix"),
            ProvidedStanding::AwaitingFix(fix) => {
                format!("broken, awaiting the deploy of fix #{fix}")
            }
            ProvidedStanding::Recheck(fix) => {
                format!("fix #{fix} is deployed, check again in {stage}")
            }
        };
        match self.stale_since_ms {
            Some(at) => format!(
                "{words}; {} unreachable, last read {}",
                self.source,
                watch::describe_instant(at, clock)
            ),
            None => words,
        }
    }
}

/// One thing a worktree owes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwedItem {
    /// A step's id (its wake watch's), or a gate's watch id. `None` for a
    /// check, which is named by its stage, and for a gate nothing watches.
    pub id: Option<String>,
    pub kind: OwedKind,
    pub state: OwedState,
    /// A check's stage, or the stage of the row's own a step waits for.
    pub stage: Option<VerifyStage>,
    /// The gate text, the check's steps or the step's prompt, in full.
    pub what: String,
    pub when: OwedWhen,
    /// Who set a step. `None` for a check or a gate, which the status
    /// record's author set.
    pub by: Option<String>,
    pub before_release: bool,
    /// A check that has been due for days.
    pub overdue: bool,
    /// A check landed in Git on a probed stage that is not running the
    /// change yet.
    pub awaiting_deploy: bool,
    /// A due step whose wake was sent without proof it arrived.
    pub unconfirmed: bool,
    /// When a step came due, or when a due check was first seen due where
    /// that was recorded.
    pub due_at_ms: Option<i64>,
    /// When a waiting item comes due, where that is a known instant: a
    /// time, a check put off on a stage that has the change, or conditions
    /// that all hold and are waiting out a delay.
    #[serde(default)]
    pub next_at_ms: Option<i64>,
    /// Why what the item waits for cannot be told or can no longer
    /// happen, as its watch last recorded. Nothing will end the wait by
    /// itself while this stands.
    #[serde(default)]
    pub problem: Option<String>,
    /// Set for a verification provider's check.
    #[serde(default)]
    pub provided: Option<ProvidedItem>,
}

impl OwedItem {
    /// [`crate::watch::WatchCondition::for_reader`] of the item's
    /// conditions: for text only.
    pub fn for_reader(&self, id_of: &impl Fn(&str) -> Option<crate::WorktreeId>) -> Self {
        let when = match &self.when {
            OwedWhen::Conditions { when } => OwedWhen::Conditions {
                when: when.iter().map(|cond| cond.for_reader(id_of)).collect(),
            },
            other => other.clone(),
        };
        Self {
            when,
            ..self.clone()
        }
    }

    /// One line naming the item: the first line of a gate or a step, and
    /// `check: <first line of the steps>`.
    pub fn headline(&self) -> String {
        match self.kind {
            OwedKind::Check => format!("check: {}", watch::headline(&self.what)),
            OwedKind::Gate | OwedKind::Step => watch::headline(&self.what),
        }
    }

    /// When the item is due or cleared, in words for a reader now:
    /// `due since 11:36`, `at 17:00`, `when #3806 in production`,
    /// `due in staging`, `awaiting production deploy`, `in production, not
    /// before Nov 27 18:12`, `until a person clears it`.
    pub fn when_words(&self, clock: LocalClock) -> String {
        if let (Some(provided), Some(stage)) = (&self.provided, self.stage) {
            return provided.words(stage, clock);
        }
        match &self.when {
            OwedWhen::Person => "until a person clears it".into(),
            OwedWhen::Conditions { when } if self.kind == OwedKind::Gate => {
                format!("clears {}", watch::when_described(when, clock))
            }
            OwedWhen::Conditions { when } => watch::when_described(when, clock),
            OwedWhen::Stage {
                stage,
                not_before_ms,
            } => {
                let stage = stage.as_str();
                if self.state == OwedState::Due {
                    return if self.overdue {
                        format!("overdue in {stage}")
                    } else {
                        format!("due in {stage}")
                    };
                }
                let waits = if self.awaiting_deploy {
                    format!("awaiting {stage} deploy")
                } else {
                    format!("in {stage}")
                };
                match not_before_ms.filter(|at| *at > clock.now_ms) {
                    Some(at) => {
                        format!("{waits}, not before {}", watch::describe_instant(at, clock))
                    }
                    None => waits,
                }
            }
            OwedWhen::Held { .. } => match self.due_at_ms {
                Some(at) => format!("due since {}", watch::describe_instant(at, clock)),
                None => "due".into(),
            },
        }
    }

    /// The stage whose deploy the item still waits for: a check's stage
    /// until the change is running there, or a stage one of its conditions
    /// names that has not been reached.
    pub fn awaits_stage(&self) -> Option<VerifyStage> {
        if self.state == OwedState::Due {
            return None;
        }
        if let Some(provided) = &self.provided {
            // A fix waits for its deploy as the change itself did, and a
            // merge the provider has not listed has not been deployed.
            return match provided.standing {
                ProvidedStanding::AwaitingDeploy
                | ProvidedStanding::AwaitingFix(_)
                | ProvidedStanding::Unlisted => self.stage,
                _ => None,
            };
        }
        match &self.when {
            OwedWhen::Stage { stage, .. } => self.next_at_ms.is_none().then_some(*stage),
            OwedWhen::Conditions { when } => {
                // Staging comes first: a change reaches it first.
                when.iter()
                    .filter_map(WatchCondition::awaits_stage)
                    .min_by_key(|stage| *stage == VerifyStage::Production)
            }
            OwedWhen::Person | OwedWhen::Held { .. } => None,
        }
    }

    /// What `wt done` takes to close the item: a step's id or a check's
    /// stage. `None` for a gate, for a step that is still waiting and for a
    /// provider's check, whose result is recorded with the provider.
    pub fn done_target(&self) -> Option<String> {
        if self.provided.is_some() {
            return None;
        }
        match self.kind {
            OwedKind::Check => self.stage.map(|stage| stage.as_str().to_owned()),
            OwedKind::Step if self.state == OwedState::Due => self.id.clone(),
            OwedKind::Step | OwedKind::Gate => None,
        }
    }
}

/// The watches in `watches` that belong to the worktree `slug` created at
/// `created_at` and still follow it.
pub fn row_watches(watches: &[Watch], slug: &str, created_at: Option<&str>) -> Vec<Watch> {
    watches
        .iter()
        .filter(|watch| watch.slug == slug && watch.owned_by(created_at))
        .cloned()
        .collect()
}

/// The due steps in `due` that belong to the worktree `slug` created at
/// `created_at`.
pub fn row_due(due: &[OwedRecord], slug: &str, created_at: Option<&str>) -> Vec<OwedRecord> {
    due.iter()
        .filter(|step| step.slug == slug && step.owned_by(created_at))
        .cloned()
        .collect()
}

/// The stage of the row's own a watch waits for, the later one when it
/// names both.
fn own_stage(watch: &Watch) -> Option<VerifyStage> {
    watch
        .when
        .iter()
        .filter_map(|cond| match cond.cond {
            Condition::Own(RowState::Staging) => Some(VerifyStage::Staging),
            Condition::Own(RowState::Production) => Some(VerifyStage::Production),
            _ => None,
        })
        .max_by_key(|stage| *stage == VerifyStage::Production)
}

/// Everything one worktree owes. `watches` and `due` must be this
/// worktree's own (see [`row_watches`] and [`row_due`]).
///
/// Order: what is due first (checks by stage, then steps, oldest first),
/// then the gate, then what waits: for staging, for production, for
/// anything else, and last for a time, soonest first.
///
/// The gate is listed only while the row's own work has not landed.
pub fn owed_items(
    record: Option<&WorkStatusRecord>,
    landing: &Landing,
    watches: &[Watch],
    due: &[OwedRecord],
    provided: &RowProvided,
    now_ms: i64,
) -> Vec<OwedItem> {
    let item = |kind, state, what: &str, when| OwedItem {
        id: None,
        kind,
        state,
        stage: None,
        what: what.to_owned(),
        when,
        by: None,
        before_release: false,
        overdue: false,
        awaiting_deploy: false,
        unconfirmed: false,
        due_at_ms: None,
        next_at_ms: None,
        problem: None,
        provided: None,
    };
    let mut items = Vec::new();
    // Each waiting item with what it sorts by: what it waits for, then when.
    let mut waiting: Vec<((u8, i64), OwedItem)> = Vec::new();
    let stage_rank = |stage: Option<VerifyStage>| match stage {
        Some(VerifyStage::Staging) => 0,
        Some(VerifyStage::Production) => 1,
        None => 2,
    };
    for (check, standing) in check_standings(record, *landing, now_ms) {
        let mut owed = item(
            OwedKind::Check,
            if standing.due {
                OwedState::Due
            } else {
                OwedState::Waiting
            },
            check.text(),
            OwedWhen::Stage {
                stage: standing.stage,
                not_before_ms: check.not_before_ms,
            },
        );
        owed.stage = Some(standing.stage);
        owed.overdue = standing.overdue;
        owed.awaiting_deploy = standing.awaiting_deploy;
        if standing.due {
            owed.due_at_ms = check.due_at_ms();
            items.push(owed);
        } else if let Some(at) = check
            .not_before_ms
            .filter(|_| standing.deferred && landing.base && landing.reached(standing.stage))
        {
            // Its stage has the change: only the time holds it back.
            owed.next_at_ms = Some(at);
            waiting.push(((3, at), owed));
        } else {
            waiting.push(((stage_rank(owed.stage), 0), owed));
        }
    }
    // A provider's checks stand where the provider says, whatever the
    // row's own landing reads: it is the record.
    for entry in &provided.prs {
        let stage = entry.stage.runs_in();
        let of = |check_id: Option<&str>, standing| ProvidedItem {
            source: provided.source.clone(),
            pr: entry.pr,
            check_id: check_id.map(str::to_owned),
            by: ProvidedBy::Agent,
            standing,
            stale_since_ms: provided.stale_since_ms,
            pass: None,
            fail: None,
            fix: None,
            note: None,
            url: entry.url.clone(),
        };
        let when = OwedWhen::Stage {
            stage,
            not_before_ms: None,
        };
        if entry.unlisted(now_ms) {
            let mut owed = item(
                OwedKind::Check,
                OwedState::Waiting,
                &format!("#{}'s checks", entry.pr),
                when,
            );
            owed.stage = Some(stage);
            owed.provided = Some(of(None, ProvidedStanding::Unlisted));
            waiting.push(((stage_rank(Some(stage)), 0), owed));
            continue;
        }
        for check in &entry.checks {
            let standing = check.standing(entry.stage);
            if !standing.owed() {
                continue;
            }
            let state = if standing.due() {
                OwedState::Due
            } else {
                OwedState::Waiting
            };
            let mut owed = item(OwedKind::Check, state, check.text(), when.clone());
            owed.stage = Some(stage);
            owed.before_release = check.holds;
            owed.provided = Some(ProvidedItem {
                by: check.by,
                pass: check.pass.clone(),
                fail: check.fail.clone(),
                fix: check.fix.clone(),
                note: check
                    .evidence
                    .clone()
                    .filter(|_| check.state == crate::provided::ProvidedState::Broken),
                ..of(Some(&check.id), standing)
            });
            if standing.due() {
                owed.due_at_ms = check.due_since_ms;
                items.push(owed);
            } else {
                let rank = match owed.awaits_stage() {
                    Some(stage) => stage_rank(Some(stage)),
                    None => 2,
                };
                waiting.push(((rank, 0), owed));
            }
        }
    }
    let mut steps: Vec<&OwedRecord> = due.iter().collect();
    steps.sort_by_key(|step| step.due_at_ms);
    for step in steps {
        let mut owed = item(
            OwedKind::Step,
            OwedState::Due,
            &step.what,
            OwedWhen::Held {
                what: step.when_text.clone(),
            },
        );
        owed.id = Some(step.id.clone());
        owed.by = Some(step.by.clone());
        owed.before_release = step.before_release;
        owed.unconfirmed = step.unconfirmed;
        owed.due_at_ms = Some(step.due_at_ms);
        items.push(owed);
    }
    // A landed row's gate is moot: what it held back has happened. Its
    // watch, if one remains, still clears the stored text when its
    // conditions hold and goes with the worktree otherwise.
    let gate = record
        .filter(|record| !landing.base && !record.is_terminal())
        .and_then(|record| record.blocked_on.as_deref())
        .filter(|gate| !gate.is_empty());
    let clears_gate = |watch: &Watch| gate.is_some() && watch.then.unblock.as_deref() == gate;
    if let Some(gate) = gate {
        let watch = watches.iter().find(|watch| clears_gate(watch));
        let mut owed = item(
            OwedKind::Gate,
            OwedState::Waiting,
            gate,
            match watch {
                Some(watch) => OwedWhen::Conditions {
                    when: watch.when.clone(),
                },
                None => OwedWhen::Person,
            },
        );
        owed.id = watch.map(|watch| watch.id.clone());
        owed.next_at_ms = watch.and_then(|watch| known_at_ms(&watch.when));
        owed.problem = watch.and_then(|watch| watch.last_error.clone());
        items.push(owed);
    }
    for watch in watches {
        let Some(prompt) = watch.then.wake.as_deref().filter(|_| watch.wakes_owner()) else {
            continue;
        };
        // The wake that follows a gate is part of the gate's item. Once the
        // row has landed there is no gate item, and the wake is a step.
        if clears_gate(watch) {
            continue;
        }
        let mut owed = item(
            OwedKind::Step,
            OwedState::Waiting,
            prompt,
            OwedWhen::Conditions {
                when: watch.when.clone(),
            },
        );
        owed.id = Some(watch.id.clone());
        owed.stage = own_stage(watch);
        owed.by = Some(watch.by.clone());
        owed.before_release = watch.before_release();
        owed.next_at_ms = known_at_ms(&watch.when);
        owed.problem.clone_from(&watch.last_error);
        let times = watch.when.iter().map(|cond| match cond.cond {
            Condition::At { at_ms } => Some(at_ms),
            _ => None,
        });
        let rank = match times.collect::<Option<Vec<i64>>>() {
            Some(times) if owed.stage.is_none() => (3, times.into_iter().max().unwrap_or(0)),
            _ => (stage_rank(owed.stage), 0),
        };
        waiting.push((rank, owed));
    }
    waiting.sort_by_key(|(rank, _)| *rank);
    items.extend(waiting.into_iter().map(|(_, owed)| owed));
    items
}

/// When conditions that must all hold will, where every one of them names
/// a known instant.
fn known_at_ms(when: &[WatchCondition]) -> Option<i64> {
    when.iter()
        .map(WatchCondition::known_at_ms)
        .collect::<Option<Vec<i64>>>()?
        .into_iter()
        .max()
}

/// What an open item is waiting on, and the label a landed row wears in the
/// Landed block. The board's blocks and the headings of
/// `wt owed --all` both come from here. Ordered most urgent first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OwedBlock {
    Due,
    WaitingStaging,
    WaitingProduction,
    /// Comes due at a known time.
    Scheduled,
    /// Waits for something else: another change merging, a probe, a person.
    WaitingOther,
    Done,
}

impl OwedBlock {
    pub const ALL: [Self; 6] = [
        Self::Due,
        Self::WaitingStaging,
        Self::WaitingProduction,
        Self::Scheduled,
        Self::WaitingOther,
        Self::Done,
    ];

    pub const fn key(self) -> &'static str {
        match self {
            Self::Due => "\0owed:due",
            Self::WaitingStaging => "\0owed:staging",
            Self::WaitingProduction => "\0owed:production",
            Self::Scheduled => "\0owed:scheduled",
            Self::WaitingOther => "\0owed:other",
            Self::Done => "\0owed:done",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::Due => "Due",
            Self::WaitingStaging => "Waiting for staging",
            Self::WaitingProduction => "Waiting for production",
            Self::Scheduled => "Scheduled",
            Self::WaitingOther => "Waiting on other work",
            Self::Done => "Done",
        }
    }

    /// What one open item is waiting on. A deploy that has not happened
    /// comes before a known time: the time may be all that is left after
    /// it, or run from it.
    pub fn of_item(item: &OwedItem) -> Self {
        if item.state == OwedState::Due {
            return Self::Due;
        }
        match item.awaits_stage() {
            Some(VerifyStage::Staging) => Self::WaitingStaging,
            Some(VerifyStage::Production) => Self::WaitingProduction,
            None if item.next_at_ms.is_some() => Self::Scheduled,
            None => Self::WaitingOther,
        }
    }

    /// Where a landed row in `phase` belongs: under the most urgent thing
    /// any of its open items waits on.
    pub fn of_row(phase: OwedPhase, items: &[OwedItem]) -> Self {
        match phase {
            OwedPhase::Due => Self::Due,
            OwedPhase::Done => Self::Done,
            OwedPhase::Waiting => items
                .iter()
                .map(Self::of_item)
                .min()
                .unwrap_or(Self::WaitingOther),
        }
    }

    /// What a landed row in this block waits for next, in the few words the
    /// board's Landed block and `wt clean` give it: `due staging`,
    /// `staging`, `production`, a time (`22:32`, `Fri 18:12`),
    /// `other work`, `done`. `due_stage` is the stage of the row's first
    /// due item when that is a check, and `at` the time a scheduled row
    /// comes due, already in words.
    pub fn waits_for(self, due_stage: Option<VerifyStage>, at: Option<&str>) -> String {
        match self {
            Self::Due => match due_stage {
                Some(VerifyStage::Staging) => "due staging",
                Some(VerifyStage::Production) => "due production",
                None => "due",
            },
            Self::WaitingStaging => "staging",
            Self::WaitingProduction => "production",
            Self::Scheduled => at.filter(|at| !at.is_empty()).unwrap_or("scheduled"),
            Self::WaitingOther => "other work",
            Self::Done => "done",
        }
        .to_owned()
    }
}

/// Whether a row's work ended with nothing of its own to land: asserted
/// `verified` or `dropped` while it has no commits beyond its base, no
/// uncommitted changes and no open pull request, as a task that needed no
/// code does. `own_work` is `None` while that is unknown. Like a landed
/// row, its one remaining meaning is what it owes, so it has a phase
/// ([`owed_phase`]), and cleanup removes it once it owes nothing, as removal
/// finds nothing unpushed. It proves no landing: nothing that closes a check
/// or fires on a merge reads it.
pub fn ended_with_nothing_to_land(
    record: Option<&WorkStatusRecord>,
    own_work: Option<bool>,
) -> bool {
    own_work == Some(false)
        && record
            .is_some_and(|record| matches!(record.state, WorkState::Verified | WorkState::Dropped))
}

/// Where a row stands with what it owes. `None` while its own work has not
/// landed (or ended with nothing to land, [`ended_with_nothing_to_land`]):
/// until then its asserted status says where it stands.
pub fn owed_phase(items: &[OwedItem], landed: bool) -> Option<OwedPhase> {
    if !landed {
        return None;
    }
    Some(if items.iter().any(|item| item.state == OwedState::Due) {
        OwedPhase::Due
    } else if items.is_empty() {
        OwedPhase::Done
    } else {
        OwedPhase::Waiting
    })
}

/// Whether removing the worktree would lose something it owes: a check not
/// yet discharged (due or not), a wake still owed to its session, or a step
/// that came due and was not closed. This is the one cleanup predicate. A
/// merge gate alone is not owed after landing and holds nothing, so for a
/// landed row this is exactly "[`owed_items`] is not empty".
/// `watches` and `due` must be this worktree's own.
pub fn owes_anything(
    record: Option<&WorkStatusRecord>,
    watches: &[Watch],
    due: &[OwedRecord],
    provided: &RowProvided,
    now_ms: i64,
) -> bool {
    record.is_some_and(|record| !record.open_checks().is_empty())
        || watches.iter().any(Watch::wakes_owner)
        || !due.is_empty()
        || provided.owes(now_ms)
}

/// The removal hazard for what [`owes_anything`] counts: one line,
/// `still owes: <headline> (<when in words>); <headline> (...)`, in the
/// order of [`owed_items`], with the words every other surface uses. Empty
/// exactly when [`owes_anything`] is false. The only source of that text.
///
/// A hazard says what removal would lose, not how urgent it is: a check
/// reads `in staging` wherever its landing stands, so the text a removal
/// was confirmed against does not change when the branch lands.
pub fn owed_hazards(
    record: Option<&WorkStatusRecord>,
    watches: &[Watch],
    due: &[OwedRecord],
    provided: &RowProvided,
    clock: LocalClock,
) -> Vec<String> {
    let items = owed_items(record, &Landing::NONE, watches, due, provided, clock.now_ms)
        .iter()
        .filter_map(|item| {
            if item.kind == OwedKind::Gate {
                // Removal loses the wake that follows the gate, never the
                // gate itself: name the wake, as the list of a landed row
                // does.
                let watch = watches.iter().find(|watch| {
                    Some(watch.id.as_str()) == item.id.as_deref() && watch.wakes_owner()
                })?;
                return Some(format!(
                    "{} ({})",
                    watch::headline(watch.then.wake.as_deref()?),
                    watch::when_described(&watch.when, clock)
                ));
            }
            // Named by the provider's own name for it, which stays the
            // same wherever the check stands.
            if let Some(provided) = &item.provided {
                return Some(format!("{} ({})", item.headline(), provided.label()));
            }
            Some(format!("{} ({})", item.headline(), item.when_words(clock)))
        })
        .collect::<Vec<_>>();
    if items.is_empty() {
        Vec::new()
    } else {
        vec![format!("{OWED_HAZARD}: {}", items.join("; "))]
    }
}

#[cfg(test)]
mod tests;
