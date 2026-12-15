//! The mirror of a verification provider's checks in the repository state
//! (`wt_core::provided`). The engine's poll and a command's own read both
//! write it here, so every reader of the owed list sees one answer.

use std::collections::BTreeSet;

use wt_core::{
    OwedChange, VerifyStage, WorktreeEventKind,
    provided::{
        PROVIDED, Provided, ProvidedChange, ProvidedStanding, ProvidedState, ProviderAnswer,
    },
};

use crate::{
    Store, StoreError, WtState,
    mutations::{log_incarnation, stored_work_status, write_work_status},
};

const READ_NOTED_EVERY_MS: i64 = 15 * 60 * 1000;

/// The mirror in a state snapshot. Empty where no provider was ever read.
pub fn stored_provided(state: &WtState) -> Provided {
    Provided::read(state)
}

/// A pull request a live worktree landed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LandedPr {
    pub slug: String,
    pub created_at: Option<String>,
    pub pr: u64,
    pub merged_at_ms: Option<i64>,
}

/// A worktree's own staging check the provider tracks too, taken over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdoptedCheck {
    pub slug: String,
    pub pr: u64,
    pub check_id: String,
}

fn created_at<'a>(state: &'a WtState, slug: &str) -> Option<&'a str> {
    state.get("slugs")?.get(slug)?.get("createdAt")?.as_str()
}

fn write(state: &mut WtState, mirror: &Provided) -> Result<(), StoreError> {
    state[PROVIDED] = serde_json::to_value(mirror)?;
    Ok(())
}

impl Store {
    /// Before a read: make each landed pull request its worktree's, forget
    /// what no longer says anything, and take over the worktrees' own
    /// checks the provider tracks. Returns the pull requests to ask about
    /// by number and what was taken over.
    pub fn provided_plan(
        &mut self,
        source: &str,
        landed: &[LandedPr],
        now_ms: i64,
    ) -> Result<(Vec<u64>, Vec<AdoptedCheck>), StoreError> {
        self.mutate_wt_state_logged(|state, log| {
            let before = Provided::read(state);
            let mut mirror = before.clone();
            track(state, &mut mirror, source, landed, now_ms);
            mirror.prune(|slug, incarnation| {
                created_at(state, slug).is_some() && created_at(state, slug) == incarnation
            });
            let adopted = adopt(state, log, &mut mirror, landed)?;
            let changed = mirror != before;
            if changed {
                write(state, &mirror)?;
            }
            Ok((
                (mirror.asked(now_ms), adopted.clone()),
                changed || !adopted.is_empty(),
            ))
        })
    }

    /// Make each landed pull request its worktree's, and nothing else: the
    /// write that holds a worktree from the moment its merge is seen, before
    /// the provider has been asked. Returns the mirror.
    pub fn provided_track(
        &mut self,
        source: &str,
        landed: &[LandedPr],
        now_ms: i64,
    ) -> Result<Provided, StoreError> {
        self.mutate_wt_state(|state| {
            let before = Provided::read(state);
            let mut mirror = before.clone();
            track(state, &mut mirror, source, landed, now_ms);
            let changed = mirror != before;
            if changed {
                write(state, &mirror)?;
            }
            Ok((mirror, changed))
        })
    }

    /// Fold a provider's answer in and record what it changed for each
    /// worktree. `asked` is what the command was asked about by number, and
    /// `started_ms` when: an answer asked for before the one the mirror
    /// holds is older than it and changes nothing.
    pub fn provided_answer(
        &mut self,
        answer: &ProviderAnswer,
        asked: &BTreeSet<u64>,
        landed: &[LandedPr],
        started_ms: i64,
        now_ms: i64,
    ) -> Result<Vec<ProvidedChange>, StoreError> {
        self.mutate_wt_state_logged(|state, log| {
            let before = Provided::read(state);
            if before.read_started_ms.is_some_and(|at| at > started_ms) {
                return Ok((Vec::new(), false));
            }
            let mut mirror = before.clone();
            let changes = mirror.apply(answer, asked, now_ms);
            mirror.read_started_ms = Some(started_ms);
            // In the write that first lists a pull request, so the
            // worktree's own check is never due beside the provider's.
            let adopted = adopt(state, log, &mut mirror, landed)?;
            // A read that changes nothing is not written: the state's file
            // watcher wakes every reader of it.
            // Its time is refreshed now and then, for "last read" while the
            // provider is down.
            let same = Provided {
                ok_at_ms: before.ok_at_ms,
                read_started_ms: before.read_started_ms,
                ..mirror.clone()
            } == before
                && before
                    .ok_at_ms
                    .is_some_and(|at| now_ms.saturating_sub(at) < READ_NOTED_EVERY_MS);
            if same && adopted.is_empty() {
                return Ok((changes, false));
            }
            write(state, &mirror)?;
            for change in &changes {
                if created_at(state, &change.slug) != change.incarnation.as_deref() {
                    continue;
                }
                let Some(event) = change_event(&mirror.source, change) else {
                    continue;
                };
                log.best_effort(|log| {
                    log_incarnation(log, state, &change.slug)?;
                    let mut event = event;
                    crate::bound_worktree_event(&mut event);
                    log.append(&change.slug, &event)
                });
            }
            Ok((changes, true))
        })
    }

    /// Forget the mirror: no provider is configured any more, and what one
    /// said must not go on holding worktrees.
    pub fn provided_clear(&mut self) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let had = state
                .as_object_mut()
                .is_some_and(|state| state.remove(PROVIDED).is_some());
            Ok((had, had))
        })
    }

    /// Record that reads have been failing since `since_ms`. What the
    /// mirror holds stays: a failure is never "nothing owed". Returns
    /// whether the mirror changed.
    pub fn provided_failed(&mut self, error: &str, since_ms: i64) -> Result<bool, StoreError> {
        self.mutate_wt_state(|state| {
            let mut mirror = Provided::read(state);
            if mirror.failed_since_ms.is_some() && mirror.error.as_deref() == Some(error) {
                return Ok((false, false));
            }
            mirror.failed_since_ms.get_or_insert(since_ms);
            mirror.error = Some(error.to_owned());
            write(state, &mirror)?;
            Ok((true, true))
        })
    }
}

fn track(state: &WtState, mirror: &mut Provided, source: &str, landed: &[LandedPr], now_ms: i64) {
    source.clone_into(&mut mirror.source);
    for pr in landed {
        if created_at(state, &pr.slug) != pr.created_at.as_deref() {
            continue;
        }
        mirror.track(
            &pr.slug,
            pr.created_at.as_deref(),
            pr.pr,
            pr.merged_at_ms.unwrap_or(now_ms).min(now_ms),
        );
    }
}

/// Take over each worktree's own staging check that the provider read from
/// the same pull request's description: the provider's check keeps the
/// worktree's steps as its text, and the worktree's own is dropped, so one
/// item is owed and its result is recorded in one place. A check left from
/// an earlier pull request (`forPr`) goes to that pull request's; any
/// other belongs to the pull request the worktree has merged now.
fn adopt(
    state: &mut WtState,
    log: &crate::events::EventLog<'_>,
    mirror: &mut Provided,
    landed: &[LandedPr],
) -> Result<Vec<AdoptedCheck>, StoreError> {
    let mut adopted = Vec::new();
    let owners: BTreeSet<(String, Option<String>)> = mirror
        .prs
        .iter()
        .filter_map(|entry| Some((entry.slug.clone()?, entry.incarnation.clone())))
        .collect();
    for (slug, incarnation) in owners {
        if created_at(state, &slug) != incarnation.as_deref() {
            continue;
        }
        let Some(previous) = stored_work_status(state, &slug) else {
            continue;
        };
        let Some(check) = previous.open_check(VerifyStage::Staging) else {
            continue;
        };
        if check.for_commit.is_some() {
            continue;
        }
        let Some(pr) = check.for_pr.or_else(|| {
            landed
                .iter()
                .find(|pr| pr.slug == slug && pr.created_at == incarnation)
                .map(|pr| pr.pr)
        }) else {
            continue;
        };
        let owned = mirror.get(pr).is_some_and(|entry| {
            entry.slug.as_deref() == Some(slug.as_str()) && entry.incarnation == incarnation
        });
        if !owned {
            continue;
        }
        let Some(check_id) = mirror.adopt(pr, check.text()) else {
            continue;
        };
        let mut next = previous.clone();
        next.drop_check(VerifyStage::Staging);
        write_work_status(state, &slug, Some(&previous), Some(&next))?;
        let mut event = WorktreeEventKind::Owed {
            id: None,
            change: OwedChange::Dropped,
            what: wt_core::watch::headline(&check.steps),
            evidence: Some(format!(
                "{} tracks it as #{pr} {check_id}; its result is recorded there",
                mirror.source
            )),
            by: None,
            stage: Some(VerifyStage::Staging.as_str().to_owned()),
            when: None,
            unconfirmed: false,
        };
        crate::bound_worktree_event(&mut event);
        log.best_effort(|log| {
            log_incarnation(log, state, &slug)?;
            log.append(&slug, &event)
        });
        adopted.push(AdoptedCheck { slug, pr, check_id });
    }
    Ok(adopted)
}

/// The history event for one change, where it is worth one: the check came
/// due, was closed, or went back to waiting for a fix. The event names no
/// stage: a stage on an owed event means the worktree's own check there.
fn change_event(source: &str, change: &ProvidedChange) -> Option<WorktreeEventKind> {
    let check = &change.check;
    let what = format!(
        "{source} #{} {}: {}",
        change.pr,
        check.id,
        wt_core::watch::headline(check.text())
    );
    let recorded = |verb: &str| {
        let by = check
            .recorded_by
            .as_deref()
            .map(|by| format!(" by {by}"))
            .unwrap_or_default();
        match check.evidence.as_deref() {
            Some(evidence) => format!("{verb} in {source}{by}: {evidence}"),
            None => format!("{verb} in {source}{by}"),
        }
    };
    let (change_kind, what, evidence, when) = match change.now {
        // First seen already closed: nothing happened while wt watched.
        ProvidedStanding::Closed if change.was.is_none() => return None,
        ProvidedStanding::Closed if check.state == ProvidedState::Waived => {
            (OwedChange::Dropped, what, Some(recorded("waived")), None)
        }
        ProvidedStanding::Closed => (OwedChange::Done, what, Some(recorded("recorded")), None),
        ProvidedStanding::Due => (OwedChange::Due, what, None, None),
        ProvidedStanding::Broken => (
            OwedChange::Due,
            format!("broken, needs a fix: {what}"),
            None,
            None,
        ),
        ProvidedStanding::Recheck(fix) => (
            OwedChange::Due,
            format!("fix #{fix} is deployed, check again: {what}"),
            None,
            None,
        ),
        ProvidedStanding::AwaitingFix(fix) => (
            OwedChange::Again,
            what,
            None,
            Some(format!("when fix #{fix} is deployed")),
        ),
        ProvidedStanding::AwaitingDeploy
        | ProvidedStanding::Automatic
        | ProvidedStanding::Unlisted => return None,
    };
    Some(WorktreeEventKind::Owed {
        id: None,
        change: change_kind,
        what,
        evidence,
        by: None,
        stage: None,
        when,
        unconfirmed: false,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use tempfile::{TempDir, tempdir};
    use wt_core::{
        Landing, OwedChange, OwedState, VerifyStage, WorkState, WorktreeEventKind,
        provided::{parse_answer, row_provided},
    };

    use super::{LandedPr, stored_provided};
    use crate::{RepositoryIdentity, Store};

    /// 2026-11-24 12:00:00 UTC.
    const NOON: i64 = 1_795_521_600_000;
    const CREATED: &str = "2026-11-01T00:00:00Z";
    const STEPS: &str = "1. open /login\n2. sign in";

    fn store() -> (TempDir, Store) {
        let temp = tempdir().unwrap();
        let mut store = Store::open(
            temp.path().join("wt.sqlite"),
            RepositoryIdentity::new("repo", "/repo"),
        )
        .unwrap();
        store.record_slug_created("one", CREATED).unwrap();
        (temp, store)
    }

    fn landed(pr: u64) -> LandedPr {
        LandedPr {
            slug: "one".into(),
            created_at: Some(CREATED.into()),
            pr,
            merged_at_ms: Some(NOON - 60_000),
        }
    }

    fn read(store: &mut Store, landed: &[LandedPr], json: &str, now_ms: i64) {
        let (asked, _) = store.provided_plan("relay", landed, now_ms).unwrap();
        let asked: BTreeSet<u64> = asked.into_iter().collect();
        store
            .provided_answer(&parse_answer(json).unwrap(), &asked, landed, now_ms, now_ms)
            .unwrap();
    }

    fn owed(store: &mut Store, now_ms: i64) -> Vec<wt_core::OwedItem> {
        let state = store.read_wt_state().unwrap();
        let record = status(&state);
        wt_core::owed_items(
            record.as_ref(),
            &Landing::new(true, false, true),
            &[],
            &[],
            &row_provided(&stored_provided(&state), "one", Some(CREATED)),
            now_ms,
        )
    }

    fn status(state: &crate::WtState) -> Option<wt_core::WorkStatusRecord> {
        wt_core::parse_work_status(&state["slugs"]["one"]["work"])
    }

    /// Ready, with a check owed in staging.
    fn owe_a_check(store: &mut Store) {
        let mut status = wt_core::WorkStatusRecord::new(WorkState::Ready, "2026-11-02T00:00:00Z");
        status.set_check(VerifyStage::Staging, STEPS);
        let stored = serde_json::from_value(serde_json::to_value(&status).unwrap()).unwrap();
        store.set_slug_work_status("one", Some(&stored)).unwrap();
    }

    fn owed_events(store: &Store) -> Vec<(OwedChange, String, Option<String>)> {
        store
            .read_worktree_events("one", 50)
            .unwrap()
            .into_iter()
            .filter_map(|event| match event.event {
                WorktreeEventKind::Owed {
                    change,
                    what,
                    evidence,
                    ..
                } => Some((change, what, evidence)),
                _ => None,
            })
            .collect()
    }

    const DESCRIBED: &str = r#"{"prs":[{"pr":7,"stage":"staging","checks":[
        {"id":"described","what":"open /login","from_description":true,"pass":"relay pass 7 described"}]}]}"#;

    #[test]
    fn the_worktrees_own_check_and_the_providers_are_one_item() {
        let (_temp, mut store) = store();
        owe_a_check(&mut store);

        // Landed and not listed yet: the worktree's own check and the
        // provider's placeholder, which keeps wt's own from being prompted.
        let (asked, adopted) = store.provided_plan("relay", &[landed(7)], NOON).unwrap();
        assert_eq!(asked, [7]);
        assert!(adopted.is_empty());
        assert_eq!(owed(&mut store, NOON).len(), 2);

        // Listed with the described check: in that same write the
        // worktree's own is dropped and its steps are the provider's text.
        read(&mut store, &[landed(7)], DESCRIBED, NOON);
        let items = owed(&mut store, NOON);
        assert_eq!(items.len(), 1, "{items:#?}");
        assert_eq!(items[0].what, STEPS);
        assert_eq!(items[0].state, OwedState::Due);
        assert_eq!(
            items[0].provided.as_ref().unwrap().label(),
            "relay #7 described"
        );
        let state = store.read_wt_state().unwrap();
        let record = status(&state).unwrap();
        assert!(record.open_checks().is_empty());
        assert!(
            state["slugs"]["one"]["work"]["checks"]["staging"]["proved"].is_null(),
            "wt proved nothing: the provider keeps the result"
        );
        let events = owed_events(&store);
        assert!(
            events.iter().any(|(change, what, evidence)| {
                *change == OwedChange::Dropped
                    && what == "1. open /login"
                    && evidence.as_deref()
                        == Some("relay tracks it as #7 described; its result is recorded there")
            }),
            "{events:#?}"
        );

        // Reading again changes nothing and adopts nothing twice.
        read(&mut store, &[landed(7)], DESCRIBED, NOON + 1);
        assert_eq!(owed(&mut store, NOON + 1).len(), 1);
    }

    #[test]
    fn a_check_the_provider_does_not_track_stays_the_worktrees_own() {
        let (_temp, mut store) = store();
        owe_a_check(&mut store);
        read(
            &mut store,
            &[landed(7)],
            r#"{"prs":[{"pr":7,"stage":"staging","checks":[{"id":"paths","what":"A rule's check"}]}]}"#,
            NOON,
        );
        let items = owed(&mut store, NOON);
        assert_eq!(items.len(), 2);
        assert_eq!(
            items.iter().filter(|item| item.provided.is_none()).count(),
            1
        );
        assert_eq!(items[0].done_target().as_deref(), Some("staging"));
    }

    #[test]
    fn a_result_recorded_with_the_provider_is_history_and_a_failure_changes_nothing() {
        let (_temp, mut store) = store();
        read(&mut store, &[landed(7)], DESCRIBED, NOON);
        // The provider goes away: what it said stands.
        assert!(store.provided_failed("timed out", NOON + 60_000).unwrap());
        assert!(!store.provided_failed("timed out", NOON + 120_000).unwrap());
        let mirror = stored_provided(&store.read_wt_state().unwrap());
        // Stale since the last read that answered.
        assert_eq!(mirror.stale_since_ms(), Some(NOON));
        assert_eq!(owed(&mut store, NOON + 120_000).len(), 1);

        // It answers again, with the check recorded there.
        read(
            &mut store,
            &[landed(7)],
            &DESCRIBED.replace(
                r#""from_description":true,"#,
                r#""from_description":true,"state":"done","evidence":"signed in fine","recorded_by":"ada","#,
            ),
            NOON + 180_000,
        );
        assert!(owed(&mut store, NOON + 180_000).is_empty());
        let mirror = stored_provided(&store.read_wt_state().unwrap());
        assert_eq!(mirror.stale_since_ms(), None);
        let events = owed_events(&store);
        assert!(
            events.iter().any(|(change, what, evidence)| {
                *change == OwedChange::Done
                    && what == "relay #7 described: open /login"
                    && evidence.as_deref() == Some("recorded in relay by ada: signed in fine")
            }),
            "{events:#?}"
        );
    }

    #[test]
    fn a_worktree_made_again_does_not_inherit_the_old_ones_checks() {
        let (_temp, mut store) = store();
        read(&mut store, &[landed(7)], DESCRIBED, NOON);
        // Another life of the same slug lands nothing of its own.
        let stale = LandedPr {
            created_at: Some("2026-10-01T00:00:00Z".into()),
            ..landed(8)
        };
        let (asked, _) = store.provided_plan("relay", &[stale], NOON).unwrap();
        assert_eq!(
            asked,
            [7],
            "a pull request of another creation is not tracked"
        );
    }

    #[test]
    fn turning_the_provider_off_forgets_what_it_held() {
        let (_temp, mut store) = store();
        read(&mut store, &[landed(7)], DESCRIBED, NOON);
        assert!(store.provided_clear().unwrap());
        assert!(!store.provided_clear().unwrap());
        assert!(owed(&mut store, NOON).is_empty());
    }

    const OPEN: &str = r#"{"prs":[{"pr":7,"stage":"staging","checks":[{"id":"a","what":"x"}]}]}"#;
    const DONE: &str =
        r#"{"prs":[{"pr":7,"stage":"staging","checks":[{"id":"a","what":"x","state":"done"}]}]}"#;

    #[test]
    fn a_merge_holds_its_worktree_before_the_provider_is_asked() {
        let (_temp, mut store) = store();
        let mirror = store.provided_track("relay", &[landed(7)], NOON).unwrap();
        assert!(mirror.tracks("one", Some(CREATED), 7));
        let state = store.read_wt_state().unwrap();
        assert!(wt_core::owes_anything(
            None,
            &[],
            &[],
            &row_provided(&stored_provided(&state), "one", Some(CREATED)),
            NOON,
        ));
        // Another worktree's name for the same creation time is not this one.
        let other = LandedPr {
            created_at: Some("2026-10-01T00:00:00Z".into()),
            ..landed(8)
        };
        let mirror = store.provided_track("relay", &[other], NOON).unwrap();
        assert!(mirror.get(8).is_none());
    }

    #[test]
    fn an_answer_asked_for_earlier_is_not_written_over_a_later_one() {
        let (_temp, mut store) = store();
        let asked: BTreeSet<u64> = [7].into();
        store.provided_plan("relay", &[landed(7)], NOON).unwrap();
        // The engine asks at noon and is slow. Meanwhile the agent records
        // a pass and wt owed reads the provider.
        store
            .provided_answer(
                &parse_answer(DONE).unwrap(),
                &asked,
                &[],
                NOON + 5_000,
                NOON + 6_000,
            )
            .unwrap();
        let changes = store
            .provided_answer(
                &parse_answer(OPEN).unwrap(),
                &asked,
                &[landed(7)],
                NOON,
                NOON + 20_000,
            )
            .unwrap();
        assert!(changes.is_empty());
        assert!(owed(&mut store, NOON + 20_000).is_empty());
        // The next read, asked after it, is taken.
        store
            .provided_answer(
                &parse_answer(OPEN).unwrap(),
                &asked,
                &[landed(7)],
                NOON + 60_000,
                NOON + 61_000,
            )
            .unwrap();
        assert_eq!(owed(&mut store, NOON + 61_000).len(), 1);
    }
}
