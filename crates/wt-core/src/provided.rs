//! Checks a verification provider owes for merged pull requests.
//!
//! A provider is an external service, configured as a command
//! (`[verification]`), that decides which checks a merged pull request
//! owes and is the record of their results. wt mirrors what it says into the
//! repository state ([`Provided`]) so every reader of the owed list derives
//! the same items from it, and never records a result there itself.
//!
//! Everything here is pure: reading the command's answer, folding it into
//! the mirror, and saying where each check stands.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{VerifyStage, sanitize_terminal_lines, sanitize_terminal_text};

/// The state key the mirror is stored under.
pub const PROVIDED: &str = "provided";

/// How long a merged pull request the provider does not know yet is held
/// against cleanup: a provider lists a merge within minutes, and one it
/// still has not listed by then it never will.
pub const UNLISTED_HOLD_MS: i64 = 60 * 60 * 1000;

const MAX_PRS: usize = 500;
const MAX_CHECKS: usize = 50;
const MAX_TEXT: usize = 4000;
const MAX_LINE: usize = 400;

/// Who runs a check.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProvidedBy {
    #[default]
    Agent,
    /// Only a person can do it; the agent prepares it and records their
    /// words.
    Person,
    /// The provider runs it by itself.
    Automatic,
}

impl ProvidedBy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Person => "person",
            Self::Automatic => "automatic",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProvidedState {
    #[default]
    Open,
    Done,
    Broken,
    Waived,
}

impl ProvidedState {
    pub const fn closed(self) -> bool {
        matches!(self, Self::Done | Self::Waived)
    }
}

/// Where the provider says a pull request runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProvidedStage {
    /// Merged, and its stage does not run it yet.
    #[default]
    Pending,
    Staging,
    Production,
}

impl ProvidedStage {
    /// The stage a check of a pull request here is run in.
    pub const fn runs_in(self) -> VerifyStage {
        match self {
            Self::Pending | Self::Staging => VerifyStage::Staging,
            Self::Production => VerifyStage::Production,
        }
    }
}

/// One check as the provider gave it, with what wt keeps beside it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProvidedCheck {
    pub id: String,
    pub what: String,
    pub by: ProvidedBy,
    /// An open one holds the next production release.
    pub holds: bool,
    pub state: ProvidedState,
    /// The provider took it from the pull request's description.
    pub from_description: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix_pr: Option<u64>,
    pub fix_deployed: bool,
    /// What the result says: the evidence of a pass, or what went wrong.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recorded_by: Option<String>,
    /// The commands that record a pass, a failure and the fix, as typed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pass: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
    /// wt's own: the worktree's longer steps for this check, taken over
    /// from the check it set with `--verify-in-staging`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub steps: Option<String>,
    /// wt's own: when it first saw the check due.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub due_since_ms: Option<i64>,
}

/// Where one check stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "standing", content = "fix")]
pub enum ProvidedStanding {
    /// Done or waived: nothing is owed.
    Closed,
    /// Open, and its stage does not run the pull request yet.
    AwaitingDeploy,
    /// The provider runs it; nobody is asked.
    Automatic,
    /// Open where it can be run.
    Due,
    /// Recorded broken with no fix linked: it needs a fix.
    Broken,
    /// Broken, and the linked fix is not deployed yet.
    AwaitingFix(u64),
    /// Broken, and the linked fix is deployed: check again.
    Recheck(u64),
    /// The provider has not listed this pull request's checks yet.
    Unlisted,
}

impl ProvidedStanding {
    pub const fn owed(self) -> bool {
        !matches!(self, Self::Closed)
    }

    pub const fn due(self) -> bool {
        matches!(self, Self::Due | Self::Broken | Self::Recheck(_))
    }

    fn round(self) -> Option<String> {
        match self {
            Self::Due => Some("due".into()),
            Self::Broken => Some("broken".into()),
            Self::Recheck(fix) => Some(format!("recheck-{fix}")),
            _ => None,
        }
    }
}

impl ProvidedCheck {
    pub fn standing(&self, stage: ProvidedStage) -> ProvidedStanding {
        match (self.state, self.fix_pr) {
            (ProvidedState::Done | ProvidedState::Waived, _) => ProvidedStanding::Closed,
            (ProvidedState::Broken, None) => ProvidedStanding::Broken,
            (ProvidedState::Broken, Some(fix)) if self.fix_deployed => {
                ProvidedStanding::Recheck(fix)
            }
            (ProvidedState::Broken, Some(fix)) => ProvidedStanding::AwaitingFix(fix),
            (ProvidedState::Open, _) if self.by == ProvidedBy::Automatic => {
                ProvidedStanding::Automatic
            }
            (ProvidedState::Open, _) if stage == ProvidedStage::Pending => {
                ProvidedStanding::AwaitingDeploy
            }
            (ProvidedState::Open, _) => ProvidedStanding::Due,
        }
    }

    /// What names this round of the check in a prompt's key, `None` while
    /// nobody is asked: how it is due and since when. A check that comes
    /// due again (after a fix, a failed recheck, a result taken back) is a
    /// new round and is prompted for again.
    pub fn round(&self, stage: ProvidedStage) -> Option<String> {
        let round = self.standing(stage).round()?;
        Some(format!("{round}@{}", self.due_since_ms.unwrap_or_default()))
    }

    /// The check's text: the worktree's own steps where it gave any.
    pub fn text(&self) -> &str {
        self.steps.as_deref().unwrap_or(&self.what)
    }
}

/// One merged pull request in the mirror.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProvidedPr {
    pub pr: u64,
    /// The worktree whose work this pull request landed, and its
    /// `createdAt`. `None` for a pull request of the user's that no
    /// worktree of this repository made.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub incarnation: Option<String>,
    /// When it merged, or when wt first asked about it where that is not
    /// known.
    pub since_ms: i64,
    /// Whether the provider knows it. `None` until it has answered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tracked: Option<bool>,
    pub stage: ProvidedStage,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The provider's own page for this pull request, for a person to open.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub checks: Vec<ProvidedCheck>,
}

impl ProvidedPr {
    /// Whether the provider still has to list it: never answered, or
    /// answered "not known" within the hold.
    pub fn unlisted(&self, now_ms: i64) -> bool {
        match self.tracked {
            None => true,
            Some(false) => now_ms.saturating_sub(self.since_ms) < UNLISTED_HOLD_MS,
            Some(true) => false,
        }
    }

    pub fn open(&self) -> impl Iterator<Item = &ProvidedCheck> {
        self.checks.iter().filter(|check| !check.state.closed())
    }

    /// Whether wt still asks the provider about it by number: anything not
    /// closed, or not listed yet. A settled one is heard of again only
    /// through the provider's list of open checks.
    pub fn asked(&self, now_ms: i64) -> bool {
        self.unlisted(now_ms) || self.open().next().is_some()
    }

    pub fn owes(&self, now_ms: i64) -> bool {
        self.asked(now_ms)
    }
}

/// The mirror of what the provider says, as the state stores it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Provided {
    /// The provider's short name, as items and prompts give it.
    pub source: String,
    /// The last read that answered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok_at_ms: Option<i64>,
    /// When the read whose answer the mirror holds began. The engine and
    /// a command read on their own: an answer asked for before this one is
    /// older and is not written over it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_started_ms: Option<i64>,
    /// Since when reads have been failing, once that outlasted a few
    /// tries. While set, what the mirror holds is the last known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_since_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The provider's answers list every pull request with something open.
    pub lists_open: bool,
    pub prs: Vec<ProvidedPr>,
}

/// A change to a worktree's provided check worth a history event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProvidedChange {
    pub slug: String,
    pub incarnation: Option<String>,
    pub pr: u64,
    pub stage: VerifyStage,
    pub check: ProvidedCheck,
    pub was: Option<ProvidedStanding>,
    pub now: ProvidedStanding,
}

impl Provided {
    pub fn read(state: &Value) -> Self {
        let Some(value) = state.get(PROVIDED) else {
            return Self::default();
        };
        serde_json::from_value(value.clone()).unwrap_or_else(|_| Self::read_held(value))
    }

    /// A mirror this build cannot read whole (another build wrote a value
    /// it does not know): every pull request it can still name is kept as
    /// not listed yet, which holds its worktree until the provider is read
    /// again. Never "nothing owed".
    fn read_held(value: &Value) -> Self {
        let text = |value: &Value, key: &str| value.get(key)?.as_str().map(str::to_owned);
        let prs = value
            .get("prs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                serde_json::from_value(entry.clone()).ok().or_else(|| {
                    Some(ProvidedPr {
                        pr: entry.get("pr")?.as_u64()?,
                        slug: text(entry, "slug"),
                        incarnation: text(entry, "incarnation"),
                        since_ms: entry.get("sinceMs").and_then(Value::as_i64).unwrap_or(0),
                        ..ProvidedPr::default()
                    })
                })
            })
            .filter(|entry: &ProvidedPr| entry.slug.is_some())
            .collect();
        Self {
            source: text(value, "source").unwrap_or_default(),
            prs,
            ..Self::default()
        }
    }

    /// Whether `pr` is already this worktree's.
    pub fn tracks(&self, slug: &str, incarnation: Option<&str>, pr: u64) -> bool {
        self.get(pr).is_some_and(|entry| {
            entry.slug.as_deref() == Some(slug) && entry.incarnation.as_deref() == incarnation
        })
    }

    pub fn get(&self, pr: u64) -> Option<&ProvidedPr> {
        self.prs.iter().find(|entry| entry.pr == pr)
    }

    /// Since when the mirror has been the last known and not a fresh
    /// read: the last read that answered, while reads fail.
    pub fn stale_since_ms(&self) -> Option<i64> {
        self.failed_since_ms
            .map(|failed| self.ok_at_ms.unwrap_or(failed))
    }

    /// Make `pr` the worktree's: a pull request it landed. Returns
    /// whether the mirror changed.
    pub fn track(&mut self, slug: &str, incarnation: Option<&str>, pr: u64, since_ms: i64) -> bool {
        if let Some(entry) = self.prs.iter_mut().find(|entry| entry.pr == pr) {
            if entry.slug.as_deref() == Some(slug) && entry.incarnation.as_deref() == incarnation {
                return false;
            }
            entry.slug = Some(slug.to_owned());
            entry.incarnation = incarnation.map(str::to_owned);
            return true;
        }
        if self.prs.len() >= MAX_PRS {
            return false;
        }
        self.prs.push(ProvidedPr {
            pr,
            slug: Some(slug.to_owned()),
            incarnation: incarnation.map(str::to_owned),
            since_ms,
            ..ProvidedPr::default()
        });
        self.prs.sort_by_key(|entry| entry.pr);
        true
    }

    /// The pull requests to ask the provider about by number. One with no
    /// worktree is asked about only where the provider gives no list of
    /// open checks: it says in no other way that the last one closed.
    pub fn asked(&self, now_ms: i64) -> Vec<u64> {
        self.prs
            .iter()
            .filter(|entry| entry.asked(now_ms) && (entry.slug.is_some() || !self.lists_open))
            .map(|entry| entry.pr)
            .collect()
    }

    /// Drop what no longer says anything: a pull request with nothing open
    /// whose worktree is gone (`live` answers for a slug and its
    /// `createdAt`). One with something open stays, as a pull request with
    /// no worktree. Returns whether the mirror changed.
    pub fn prune(&mut self, live: impl Fn(&str, Option<&str>) -> bool) -> bool {
        let before = self.prs.clone();
        for entry in &mut self.prs {
            if let Some(slug) = entry.slug.as_deref()
                && !live(slug, entry.incarnation.as_deref())
            {
                entry.slug = None;
                entry.incarnation = None;
            }
        }
        self.prs.retain(|entry| {
            entry.slug.is_some() || (entry.tracked == Some(true) && entry.open().next().is_some())
        });
        self.prs != before
    }

    /// Fold one answer in. `asked` is what the command was asked about by
    /// number: its answer for one of those is whole, and anything else it
    /// lists is only what is open there.
    pub fn apply(
        &mut self,
        answer: &ProviderAnswer,
        asked: &BTreeSet<u64>,
        now_ms: i64,
    ) -> Vec<ProvidedChange> {
        let mut changes = Vec::new();
        self.ok_at_ms = Some(now_ms);
        self.failed_since_ms = None;
        self.error = None;
        if !answer.partial {
            self.lists_open = answer.lists_open;
        }
        let mut listed = BTreeSet::new();
        for said in &answer.prs {
            let whole = asked.contains(&said.pr);
            listed.insert(said.pr);
            let position = self.prs.iter().position(|entry| entry.pr == said.pr);
            let Some(position) = position else {
                // A pull request no worktree here made: kept only while it
                // is the user's and has something open.
                if said.mine
                    && said.tracked
                    && said.checks.iter().any(|check| !check.state.closed())
                    && self.prs.len() < MAX_PRS
                {
                    self.prs.push(ProvidedPr {
                        pr: said.pr,
                        since_ms: now_ms,
                        tracked: Some(true),
                        stage: said.stage,
                        title: said.title.clone(),
                        url: said.url.clone(),
                        checks: said.checks.clone(),
                        ..ProvidedPr::default()
                    });
                }
                continue;
            };
            let entry = &mut self.prs[position];
            let before: BTreeMap<String, ProvidedStanding> = entry
                .checks
                .iter()
                .map(|check| (check.id.clone(), check.standing(entry.stage)))
                .collect();
            if !said.tracked {
                if whole {
                    entry.tracked = Some(false);
                }
                continue;
            }
            entry.tracked = Some(true);
            entry.stage = said.stage;
            if said.title.is_some() {
                entry.title.clone_from(&said.title);
            }
            entry.url.clone_from(&said.url);
            let kept = std::mem::take(&mut entry.checks);
            let own = |id: &str| kept.iter().find(|check| check.id == id);
            let mut checks: Vec<ProvidedCheck> = said
                .checks
                .iter()
                .map(|check| ProvidedCheck {
                    steps: own(&check.id).and_then(|kept| kept.steps.clone()),
                    due_since_ms: own(&check.id).and_then(|kept| kept.due_since_ms),
                    ..check.clone()
                })
                .collect();
            if !whole {
                // Only what is open was listed: the rest stands as it was.
                for check in &kept {
                    if !checks.iter().any(|listed| listed.id == check.id) {
                        checks.push(check.clone());
                    }
                }
            }
            for check in &mut checks {
                let now = check.standing(entry.stage);
                let was = before.get(&check.id).copied();
                if now.due() {
                    // Due in a new way is due since now: a new round.
                    if was != Some(now) {
                        check.due_since_ms = None;
                    }
                    check.due_since_ms.get_or_insert(now_ms);
                } else if !matches!(now, ProvidedStanding::Closed) {
                    check.due_since_ms = None;
                }
                if was != Some(now)
                    && let Some(slug) = entry.slug.clone()
                {
                    changes.push(ProvidedChange {
                        slug,
                        incarnation: entry.incarnation.clone(),
                        pr: entry.pr,
                        stage: entry.stage.runs_in(),
                        check: check.clone(),
                        was,
                        now,
                    });
                }
            }
            entry.checks = checks;
        }
        // A pull request with no worktree that the provider's list of
        // open checks has dropped, or that it answered for with nothing
        // open, says nothing any more.
        self.prs.retain(|entry| {
            entry.slug.is_some()
                || (entry.open().next().is_some()
                    && (!answer.lists_open || listed.contains(&entry.pr)))
        });
        changes
    }

    /// Take the worktree's own steps for the check the provider read from
    /// the pull request's description. Returns the check's id when the
    /// provider has one.
    pub fn adopt(&mut self, pr: u64, steps: &str) -> Option<String> {
        let entry = self
            .prs
            .iter_mut()
            .find(|entry| entry.pr == pr && entry.tracked == Some(true))?;
        let check = entry
            .checks
            .iter_mut()
            .find(|check| check.from_description)?;
        check.steps = Some(steps.to_owned()).filter(|steps| *steps != check.what);
        Some(check.id.clone())
    }
}

/// One worktree's part of the mirror.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RowProvided {
    pub source: String,
    pub prs: Vec<ProvidedPr>,
    pub stale_since_ms: Option<i64>,
}

impl RowProvided {
    pub fn owes(&self, now_ms: i64) -> bool {
        self.prs.iter().any(|entry| entry.owes(now_ms))
    }

    /// The provider's page to open for this worktree: that of a pull
    /// request that still owes something, else of its latest one.
    pub fn page(&self, now_ms: i64) -> Option<&str> {
        let pages = || self.prs.iter().filter(|entry| entry.url.is_some());
        pages()
            .find(|entry| entry.owes(now_ms))
            .or_else(|| pages().max_by_key(|entry| entry.pr))
            .and_then(|entry| entry.url.as_deref())
    }
}

/// What the mirror holds for the worktree `slug` created at `created_at`.
pub fn row_provided(mirror: &Provided, slug: &str, created_at: Option<&str>) -> RowProvided {
    RowProvided {
        source: mirror.source.clone(),
        prs: mirror
            .prs
            .iter()
            .filter(|entry| {
                entry.slug.as_deref() == Some(slug) && entry.incarnation.as_deref() == created_at
            })
            .cloned()
            .collect(),
        stale_since_ms: mirror.stale_since_ms(),
    }
}

/// The user's pull requests with something open that no live worktree
/// holds.
pub fn unowned(mirror: &Provided) -> Vec<&ProvidedPr> {
    mirror
        .prs
        .iter()
        .filter(|entry| entry.slug.is_none() && entry.open().next().is_some())
        .collect()
}

/// What a provider's command printed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProviderAnswer {
    pub prs: Vec<AnswerPr>,
    /// The answer lists every pull request with something open, not only
    /// the ones asked about.
    pub lists_open: bool,
    /// Cut down to some pull requests ([`Self::only`]): it says nothing
    /// of any other, nor of what the provider lists.
    pub partial: bool,
}

impl ProviderAnswer {
    /// The answer for `prs` alone.
    #[must_use]
    pub fn only(self, prs: &BTreeSet<u64>) -> Self {
        Self {
            prs: self
                .prs
                .into_iter()
                .filter(|pr| prs.contains(&pr.pr))
                .collect(),
            lists_open: false,
            partial: true,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AnswerPr {
    pub pr: u64,
    pub tracked: bool,
    pub stage: ProvidedStage,
    pub title: Option<String>,
    pub url: Option<String>,
    /// The user's own pull request.
    pub mine: bool,
    pub checks: Vec<ProvidedCheck>,
}

#[derive(Deserialize)]
struct RawAnswer {
    prs: Vec<RawPr>,
    #[serde(default)]
    open: Option<Vec<RawPr>>,
}

#[derive(Deserialize)]
struct RawPr {
    pr: u64,
    #[serde(default = "yes")]
    tracked: bool,
    #[serde(default)]
    stage: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    mine: bool,
    #[serde(default)]
    checks: Vec<RawCheck>,
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
struct RawCheck {
    id: String,
    what: String,
    #[serde(default)]
    by: Option<String>,
    #[serde(default)]
    holds: bool,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    from_description: bool,
    #[serde(default)]
    fix_pr: Option<u64>,
    #[serde(default)]
    fix_deployed: bool,
    #[serde(default)]
    evidence: Option<String>,
    #[serde(default)]
    recorded_by: Option<String>,
    #[serde(default)]
    pass: Option<String>,
    #[serde(default)]
    fail: Option<String>,
    #[serde(default)]
    fix: Option<String>,
}

fn bounded(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(max - 1).collect();
    cut.push('…');
    cut
}

fn line(text: Option<String>) -> Option<String> {
    text.map(|text| bounded(&sanitize_terminal_text(&text), MAX_LINE))
        .filter(|text| !text.is_empty())
}

const MAX_URL: usize = 2000;

fn read_pr(raw: RawPr) -> Result<AnswerPr, String> {
    let at = format!("#{}", raw.pr);
    if raw.pr == 0 {
        return Err("a pull request is numbered 0".into());
    }
    let stage = match raw.stage.as_deref() {
        None | Some("pending") => ProvidedStage::Pending,
        Some("staging") => ProvidedStage::Staging,
        Some("production") => ProvidedStage::Production,
        Some(other) => {
            return Err(format!(
                "{at}: stage \"{}\" is not one of pending, staging, production",
                bounded(&sanitize_terminal_text(other), 40)
            ));
        }
    };
    if raw.checks.len() > MAX_CHECKS {
        return Err(format!("{at}: more than {MAX_CHECKS} checks"));
    }
    let mut ids = BTreeSet::new();
    let mut checks = Vec::new();
    for check in raw.checks {
        let id = bounded(&sanitize_terminal_text(&check.id), 80);
        if id.is_empty() || id.contains(char::is_whitespace) {
            return Err(format!("{at}: a check's id is empty or has a space"));
        }
        if !ids.insert(id.clone()) {
            return Err(format!("{at}: two checks are called {id}"));
        }
        let by = match check.by.as_deref() {
            None | Some("agent") => ProvidedBy::Agent,
            Some("person") => ProvidedBy::Person,
            Some("automatic") => ProvidedBy::Automatic,
            Some(other) => {
                return Err(format!(
                    "{at} {id}: by \"{}\" is not one of agent, person, automatic",
                    bounded(&sanitize_terminal_text(other), 40)
                ));
            }
        };
        let state = match check.state.as_deref() {
            None | Some("open") => ProvidedState::Open,
            Some("done") => ProvidedState::Done,
            Some("broken") => ProvidedState::Broken,
            Some("waived") => ProvidedState::Waived,
            Some(other) => {
                return Err(format!(
                    "{at} {id}: state \"{}\" is not one of open, done, broken, waived",
                    bounded(&sanitize_terminal_text(other), 40)
                ));
            }
        };
        let what = bounded(&sanitize_terminal_lines(&check.what), MAX_TEXT);
        checks.push(ProvidedCheck {
            what: if what.is_empty() { id.clone() } else { what },
            id,
            by,
            holds: check.holds,
            state,
            from_description: check.from_description,
            fix_pr: check.fix_pr.filter(|fix| *fix > 0),
            fix_deployed: check.fix_deployed,
            evidence: check
                .evidence
                .map(|text| bounded(&sanitize_terminal_lines(&text), MAX_TEXT))
                .filter(|text| !text.is_empty()),
            recorded_by: line(check.recorded_by),
            pass: line(check.pass),
            fail: line(check.fail),
            fix: line(check.fix),
            steps: None,
            due_since_ms: None,
        });
    }
    Ok(AnswerPr {
        pr: raw.pr,
        tracked: raw.tracked,
        stage,
        title: line(raw.title),
        // Opened in a browser as given: anything but a plain web address
        // is left out, and the pull request then has no page.
        url: raw.url.filter(|url| {
            (url.starts_with("https://") || url.starts_with("http://"))
                && url.len() <= MAX_URL
                && !url.chars().any(|c| c.is_control() || c.is_whitespace())
        }),
        mine: raw.mine,
        checks,
    })
}

/// Read what a provider's command printed: one JSON object,
/// `{"prs": [...], "open": [...]}`. `prs` answers for the
/// pull requests asked about, each whole; `open`, when the command gives
/// it, is every pull request with a check open or broken, with those checks.
/// Anything malformed fails the whole read: half an answer is never taken
/// for "nothing owed".
pub fn parse_answer(stdout: &str) -> Result<ProviderAnswer, String> {
    let raw: RawAnswer = serde_json::from_str(stdout.trim())
        .map_err(|error| format!("its output is not the expected JSON: {error}"))?;
    let lists_open = raw.open.is_some();
    let open = raw.open.unwrap_or_default();
    if raw.prs.len() + open.len() > MAX_PRS {
        return Err(format!("it listed more than {MAX_PRS} pull requests"));
    }
    let mut prs = Vec::new();
    let mut seen = BTreeSet::new();
    for pr in raw.prs.into_iter().chain(open) {
        // An answer by number is whole and comes first: the same pull
        // request in the open list adds nothing.
        if seen.insert(pr.pr) {
            prs.push(read_pr(pr)?);
        }
    }
    Ok(ProviderAnswer {
        prs,
        lists_open,
        partial: false,
    })
}

#[cfg(test)]
mod tests;
