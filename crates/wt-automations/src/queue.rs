use std::collections::{BTreeMap, BTreeSet};

use wt_config::AutomationDef;

use crate::{
    evaluate, fire_identity,
    types::{AutomationEvalContext, AutomationFire, AutomationIntent, AutomationRow},
};

pub struct CancellableFiresInput<'a> {
    pub paused: bool,
    pub state_ready: bool,
    pub rules: &'a [AutomationDef],
    pub rows: &'a [AutomationRow],
    pub context: &'a AutomationEvalContext,
    pub pending: &'a [AutomationFire],
    pub executing: &'a BTreeSet<String>,
    pub handled: &'a BTreeSet<String>,
}

pub struct QueueIntentsInput<'a> {
    pub existing: &'a [AutomationIntent],
    pub current: &'a [AutomationFire],
    pub rows: &'a [AutomationRow],
    pub context: &'a AutomationEvalContext,
    pub now_ms: i64,
    pub paused: bool,
    pub state_ready: bool,
    pub handled: &'a BTreeSet<String>,
    pub executing: &'a BTreeSet<String>,
    /// Identities of deferred fires. A per-worktree pause holds these
    /// instead of dropping them, as the global pause does.
    pub deferred: &'a BTreeSet<String>,
}

impl QueueIntentsInput<'_> {
    /// The `handled` set for these fire keys: each key the ledger has, plus
    /// the PR-less sighting of a landing key when that sighting is recent.
    /// The alias is never among a PR-numbered fire's own keys, and without it
    /// a landing handled through trunk alone runs again once its PR is seen
    /// merged, moments later. It is honoured only while recent because the
    /// landed key lasts as long as the worktree: an old PR-less sighting
    /// says nothing about a pull request opened and merged afterwards.
    pub fn handled_keys<'k>(
        keys: impl IntoIterator<Item = &'k String>,
        is_handled: impl Fn(&str) -> bool,
        recently_recorded: impl Fn(&str) -> bool,
    ) -> BTreeSet<String> {
        keys.into_iter()
            .flat_map(|key| {
                let alias = local_sighting(key).filter(|alias| recently_recorded(alias));
                [Some(key.clone()), alias]
            })
            .flatten()
            .filter(|key| is_handled(key))
            .collect()
    }
}

/// How long a PR-less sighting may stand in for the same landing's PR. The
/// merged PR shows up at the next GitHub read, minutes at most.
pub const LOCAL_SIGHTING_WINDOW_MS: i64 = 60 * 60 * 1000;

/// The key the same landing has when no PR is known for it.
fn local_sighting(key: &str) -> Option<String> {
    let (stem, tail) = key.rsplit_once(':')?;
    (stem.contains(":merged:") && tail != "local").then(|| format!("{stem}:local"))
}

/// Reconstruct exact cancellable fires while paused. The queue itself is
/// ephemeral, but cancellation writes these keys to the durable ledger before
/// the caller removes its pending intents.
pub fn cancellable_fires(input: CancellableFiresInput<'_>) -> Vec<AutomationFire> {
    let CancellableFiresInput {
        paused,
        state_ready,
        rules,
        rows,
        context,
        pending,
        executing,
        handled,
    } = input;
    if !state_ready {
        return Vec::new();
    }
    let candidates: Vec<_> = if paused {
        pending
            .iter()
            .cloned()
            .chain(evaluate(rules, rows, context))
            .collect()
    } else {
        pending.to_vec()
    };
    let mut merged: BTreeMap<String, AutomationFire> = BTreeMap::new();
    for mut fire in candidates {
        // An event stays pending in state across a pause; cancelling its key
        // would drop it for good, since the server cursor has moved on.
        if fire.mcp_event.is_some() {
            continue;
        }
        // A watch is met once and its record waits in state the same way;
        // a cancelled key would leave it met with nothing left to deliver it.
        if fire.watch.is_some() {
            continue;
        }
        // wt's own wake for a due check is derived from the status the same
        // way, and once its key were cancelled nothing would bring the check
        // to its session.
        if crate::is_due_wake(&fire) {
            continue;
        }
        // What somebody said to the agent waits for it across a pause: once
        // its key were cancelled the agent would never read it.
        if fire.comments.is_some() {
            continue;
        }
        // A due run waits in its routine's record.
        if fire.routine.is_some() {
            continue;
        }
        let id = fire_identity(&fire);
        if executing.contains(&id) {
            continue;
        }
        fire.fire_keys = open_keys(&fire.fire_keys, handled);
        if fire.fire_keys.is_empty() {
            continue;
        }
        if let Some(prior) = merged.get_mut(&id) {
            let keys: BTreeSet<_> = prior
                .fire_keys
                .iter()
                .chain(&fire.fire_keys)
                .cloned()
                .collect();
            prior.fire_keys = keys.into_iter().collect();
        } else {
            merged.insert(id, fire);
        }
    }
    merged.into_values().collect()
}

/// A fire's keys not yet handled. One landing can be seen through its PR or
/// through trunk alone, and the `merged` key differs between the two. A handled
/// landing key ends the fire when either sighting was the PR-less one. Two
/// numbered PRs are two landings, even from one branch.
fn open_keys(keys: &[String], handled: &BTreeSet<String>) -> Vec<String> {
    let landed = keys
        .iter()
        .any(|key| key.contains(":landed:") && handled.contains(key));
    let same_landing = keys.iter().any(|key| {
        key.rsplit_once(':').is_some_and(|(stem, tail)| {
            stem.contains(":merged:")
                && (tail == "local" || handled.contains(&format!("{stem}:local")))
        })
    });
    if landed && same_landing {
        return Vec::new();
    }
    keys.iter()
        .filter(|key| !handled.contains(*key))
        .cloned()
        .collect()
}

/// Upsert current fires while preserving settle age for unchanged key sets,
/// drop ordinary intents whose level condition cleared, and retain frozen
/// post-merge external intent if its row disappeared during the settle window.
pub fn queue_intents(input: QueueIntentsInput<'_>) -> Vec<AutomationIntent> {
    let QueueIntentsInput {
        existing,
        current,
        rows,
        context,
        now_ms,
        paused,
        state_ready,
        handled,
        executing,
        deferred,
    } = input;
    if paused || !state_ready {
        return Vec::new();
    }
    let by_id: BTreeMap<_, _> = current
        .iter()
        .map(|fire| (fire_identity(fire), fire))
        .collect();
    let row_by_slug: BTreeMap<_, _> = rows.iter().map(|row| (row.slug.as_str(), row)).collect();
    let mut output = BTreeMap::new();
    for fire in current {
        let id = fire_identity(fire);
        if executing.contains(&id) {
            continue;
        }
        let keys = open_keys(&fire.fire_keys, handled);
        if keys.is_empty() {
            continue;
        }
        let mut fire = fire.clone();
        fire.fire_keys = keys;
        let old = existing
            .iter()
            .find(|intent| fire_identity(&intent.fire) == id);
        let old_keys = old.map(|intent| &intent.fire.fire_keys);
        let same = old_keys.is_some_and(|old| old == &fire.fire_keys);
        let settle_ms = (fire.rule.settle_seconds.max(0.0) * 1000.0).min(i64::MAX as f64) as i64;
        let queued_at_ms = if same {
            old.unwrap().queued_at_ms
        } else {
            now_ms
        };
        let mut settle_at_ms = queued_at_ms.saturating_add(settle_ms);
        if same {
            // A deferred run is requeued with a later re-check time; the
            // unchanged condition must not pull it forward.
            settle_at_ms = settle_at_ms.max(old.unwrap().settle_at_ms);
        }
        output.insert(
            id,
            AutomationIntent {
                fire,
                queued_at_ms,
                settle_at_ms,
                unconfirmed: false,
            },
        );
    }

    for intent in existing {
        let fire = &intent.fire;
        let id = fire_identity(fire);
        if output.contains_key(&id) || executing.contains(&id) || by_id.contains_key(&id) {
            continue;
        }
        if !is_frozen_external_fire(fire) {
            // A pass that cannot see the condition is no evidence that it
            // cleared. Dropped and queued again at the next read, the fire
            // would start its settle delay over each time and never show
            // how long it has waited.
            let row = row_by_slug.get(fire.slug.as_str()).copied();
            if row.is_some_and(|row| unseen(fire, row, context))
                && open_keys(&fire.fire_keys, handled) == fire.fire_keys
            {
                output.insert(
                    id,
                    AutomationIntent {
                        unconfirmed: true,
                        ..intent.clone()
                    },
                );
            }
            continue;
        }
        if context.pauses.holds(&fire.slug) {
            // A deferred fire's row may be gone, so nothing would produce
            // it again once the worktree is resumed.
            if deferred.contains(&id) {
                output.insert(id, intent.clone());
            }
            continue;
        }
        match row_by_slug.get(fire.slug.as_str()) {
            None => {
                output.insert(id, intent.clone());
            }
            Some(row) if !row.removing && !row.busy && !context.pauses.holds(&fire.slug) => {
                let _ = row;
            }
            Some(_) if context.pauses.holds(&fire.slug) => {}
            _ => {
                output.insert(id, intent.clone());
            }
        }
    }
    output.into_values().collect()
}

/// Whether this pass could not have produced `fire` for `row` whatever
/// its condition: the row is locked, or GitHub's evidence for the fire is
/// missing. A row on its way out or paused is an answer.
fn unseen(fire: &AutomationFire, row: &AutomationRow, context: &AutomationEvalContext) -> bool {
    if row.removing
        || context.pauses.holds(&fire.slug)
        || fire
            .stack_id
            .as_ref()
            .is_some_and(|stack| context.pauses.stack_ids.contains(stack))
    {
        return false;
    }
    row.busy || crate::evaluate::lacks_github_evidence(fire.rule.on, row, context)
}

/// What the rows show of the work stacked on the branch a deferred
/// `builtin:delete-branch` fire waits to delete: each open pull request
/// that targets it and each worktree stacked on it. The fire is checked
/// again when this changes. `None` for a fire that waits on nothing the
/// rows show. Pull requests are only in the rows while GitHub evidence is
/// fresh, so compare views from such passes only.
pub fn deferral_view(fire: &AutomationFire, rows: &[AutomationRow]) -> Option<String> {
    let branch = fire.delete_branch.as_deref()?;
    let mut seen = rows
        .iter()
        .filter_map(|row| {
            let pr = row
                .pr
                .as_ref()
                .filter(|pr| pr.state == "OPEN" && pr.base == branch)
                .map(|pr| pr.number);
            let stacked = row
                .stack
                .as_ref()
                .and_then(|stack| stack.parent.as_ref())
                .is_some_and(|parent| parent.branch == branch);
            (pr.is_some() || stacked).then(|| {
                let pr = pr.map(|number| format!(" #{number}")).unwrap_or_default();
                let stacked = if stacked { " stacked" } else { "" };
                format!("{}{pr}{stacked}", row.slug)
            })
        })
        .collect::<Vec<_>>();
    seen.sort();
    Some(seen.join(", "))
}

/// A fire that touches no checkout and carries what it needs: it outlives
/// its worktree.
pub fn is_frozen_external_fire(fire: &AutomationFire) -> bool {
    fire.quiesce_slugs.is_empty()
        && (fire.close_issue.is_some()
            || fire.delete_branch.is_some()
            || fire.verified_note.is_some()
            || fire.frozen_vars.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AutomationEvalContext, AutomationRow};
    use wt_config::{AutomationBusyPolicy, AutomationDef, AutomationTrigger};

    fn fire(key: &str, slug: &str) -> AutomationFire {
        AutomationFire {
            rule: AutomationDef {
                id: "r".into(),
                on: AutomationTrigger::WtCreated,
                run: "act".into(),
                busy: AutomationBusyPolicy::Queue,
                settle_seconds: 10.0,
                ..AutomationDef::default()
            },
            slug: slug.into(),
            quiesce_slugs: vec![slug.into()],
            fire_keys: vec![key.into()],
            stack_id: None,
            close_issue: None,
            verified_note: None,
            comments: None,
            routine: None,
            delete_branch: None,
            delete_branch_pr: None,
            branch_range: None,
            frozen_vars: None,
            frozen_pr: None,
            mcp_event: None,
            mcp_more: Vec::new(),
            watch: None,
            detail: "test".into(),
            check: None,
        }
    }

    #[test]
    fn unchanged_intent_keeps_settle_clock_and_changed_key_restarts_it() {
        let old = AutomationIntent {
            fire: fire("old", "s"),
            queued_at_ms: 100,
            settle_at_ms: 10_100,
            unconfirmed: false,
        };
        let unchanged = queue_intents(QueueIntentsInput {
            existing: std::slice::from_ref(&old),
            current: std::slice::from_ref(&old.fire),
            rows: &[],
            context: &AutomationEvalContext::default(),
            now_ms: 5_000,
            paused: false,
            state_ready: true,
            handled: &BTreeSet::new(),
            executing: &BTreeSet::new(),
            deferred: &BTreeSet::new(),
        });
        assert_eq!(unchanged[0].queued_at_ms, 100);
        let changed = queue_intents(QueueIntentsInput {
            existing: &[old],
            current: &[fire("new", "s")],
            rows: &[],
            context: &AutomationEvalContext::default(),
            now_ms: 5_000,
            paused: false,
            state_ready: true,
            handled: &BTreeSet::new(),
            executing: &BTreeSet::new(),
            deferred: &BTreeSet::new(),
        });
        assert_eq!(changed[0].queued_at_ms, 5_000);
        assert_eq!(changed[0].settle_at_ms, 15_000);
    }

    /// A fire held past its settle delay (behind a working session, say)
    /// outlived its GitHub evidence, left the queue and came back at the
    /// next read with a new queue time: 129 such drops in six days, each
    /// restarting the settle delay. It now waits in the queue, unconfirmed,
    /// keeping its age, until a pass with evidence keeps or drops it.
    #[test]
    fn a_fire_whose_evidence_lapses_waits_unconfirmed_with_its_age() {
        let mut ci = fire("ci:s:abc", "s");
        ci.rule.on = wt_config::AutomationTrigger::PrChecksFailed;
        let old = AutomationIntent {
            fire: ci.clone(),
            queued_at_ms: 100,
            settle_at_ms: 10_100,
            unconfirmed: false,
        };
        let row = AutomationRow {
            slug: "s".into(),
            pr: Some(crate::types::AutomationPr::default()),
            ..AutomationRow::default()
        };
        let fresh = AutomationEvalContext {
            github_fresh: true,
            ..AutomationEvalContext::default()
        };
        let pass = |existing: &[AutomationIntent],
                    current: &[AutomationFire],
                    row: &AutomationRow,
                    context: &AutomationEvalContext| {
            queue_intents(QueueIntentsInput {
                existing,
                current,
                rows: std::slice::from_ref(row),
                context,
                now_ms: 200_000,
                paused: false,
                state_ready: true,
                handled: &BTreeSet::new(),
                executing: &BTreeSet::new(),
                deferred: &BTreeSet::new(),
            })
        };

        let stale = pass(
            std::slice::from_ref(&old),
            &[],
            &row,
            &AutomationEvalContext::default(),
        );
        assert_eq!(stale.len(), 1, "{stale:?}");
        assert!(stale[0].unconfirmed);
        assert_eq!(
            (stale[0].queued_at_ms, stale[0].settle_at_ms),
            (100, 10_100)
        );
        let mut locked = row.clone();
        locked.busy = true;
        let held = pass(std::slice::from_ref(&old), &[], &locked, &fresh);
        assert!(held[0].unconfirmed);

        // Evidence again: the same occurrence resumes, settled long ago.
        let back = pass(&stale, std::slice::from_ref(&ci), &row, &fresh);
        assert!(!back[0].unconfirmed);
        assert_eq!((back[0].queued_at_ms, back[0].settle_at_ms), (100, 10_100));
        // Evidence that the condition cleared drops it.
        assert!(pass(&stale, &[], &row, &fresh).is_empty());
        // So does a worktree on its way out, and a fire that needs no
        // GitHub evidence.
        let mut removing = row.clone();
        removing.removing = true;
        let default = AutomationEvalContext::default();
        assert!(pass(std::slice::from_ref(&old), &[], &removing, &default).is_empty());
        let created = AutomationIntent {
            fire: fire("created:s", "s"),
            ..old.clone()
        };
        assert!(pass(&[created], &[], &row, &default).is_empty());
    }

    #[test]
    fn a_branch_delete_waits_on_what_the_rows_show_stacked_on_it() {
        let mut delete = fire("merged:s", "s");
        delete.delete_branch = Some("parent".into());
        let child = |base: &str, state: &str| AutomationRow {
            slug: "child".into(),
            pr: Some(crate::types::AutomationPr {
                number: 7,
                state: state.into(),
                base: base.into(),
                ..Default::default()
            }),
            ..AutomationRow::default()
        };
        let waiting = deferral_view(&delete, &[child("parent", "OPEN")]).unwrap();
        assert_eq!(waiting, "child #7");
        assert_eq!(
            deferral_view(&delete, &[child("main", "OPEN")]).unwrap(),
            ""
        );
        assert_eq!(
            deferral_view(&delete, &[child("parent", "CLOSED")]).unwrap(),
            ""
        );
        let mut stacked = child("main", "OPEN");
        stacked.stack = Some(crate::types::AutomationStack {
            id: "parent".into(),
            parent: Some(crate::types::StackParent {
                branch: "parent".into(),
                slug: None,
            }),
        });
        assert_eq!(deferral_view(&delete, &[stacked]).unwrap(), "child stacked");
        assert_eq!(
            deferral_view(&fire("a", "s"), &[child("parent", "OPEN")]),
            None
        );
    }

    #[test]
    fn a_handled_landing_stops_the_same_landing_seen_without_its_pr() {
        let set = |keys: &[&str]| {
            keys.iter()
                .map(|&key| key.to_owned())
                .collect::<BTreeSet<_>>()
        };
        let fire = |keys: &[&str]| keys.iter().map(|&key| key.to_owned()).collect::<Vec<_>>();
        let landed = "r:landed:s:b:t";
        // Seen through its PR, then through trunk alone.
        let handled = set(&["r:merged:s:7", landed]);
        assert!(open_keys(&fire(&["r:merged:s:local", landed]), &handled).is_empty());
        // Seen through trunk alone, then through its PR.
        let handled = set(&["r:merged:s:local", landed]);
        assert!(open_keys(&fire(&["r:merged:s:7", landed]), &handled).is_empty());
        // A second PR merged from the same branch is a new landing.
        let handled = set(&["r:merged:s:7", landed]);
        assert_eq!(
            open_keys(&fire(&["r:merged:s:8", landed]), &handled),
            ["r:merged:s:8"]
        );
        // Other keys stay independent.
        assert_eq!(open_keys(&fire(&["a", "b"]), &set(&["a"])), ["b"]);

        // The set the engine builds from a ledger holding the PR-less
        // sighting carries it, though the PR-numbered fire never names it.
        let ledger = set(&["r:merged:s:local", landed]);
        let keys = fire(&["r:merged:s:7", landed]);
        let handled = QueueIntentsInput::handled_keys(&keys, |key| ledger.contains(key), |_| true);
        assert_eq!(handled, ledger);
        assert!(open_keys(&keys, &handled).is_empty());
        // An old PR-less sighting is not this pull request's landing: the
        // landed key outlives it, so the PR merged later still runs.
        let handled = QueueIntentsInput::handled_keys(&keys, |key| ledger.contains(key), |_| false);
        assert_eq!(open_keys(&keys, &handled), ["r:merged:s:7"]);
    }

    #[test]
    fn cancellable_pass_merges_unseen_keys_and_filters_executing_or_handled() {
        let pending = [fire("a", "s")];
        let rules = [pending[0].rule.clone()];
        let rows = [AutomationRow::default()];
        let mut handled = BTreeSet::new();
        handled.insert("a".into());
        let result = cancellable_fires(CancellableFiresInput {
            paused: true,
            state_ready: true,
            rules: &rules,
            rows: &rows,
            context: &AutomationEvalContext::default(),
            pending: &pending,
            executing: &BTreeSet::new(),
            handled: &handled,
        });
        assert!(result.is_empty());
        assert!(
            cancellable_fires(CancellableFiresInput {
                paused: false,
                state_ready: false,
                rules: &rules,
                rows: &rows,
                context: &AutomationEvalContext::default(),
                pending: &pending,
                executing: &BTreeSet::new(),
                handled: &BTreeSet::new(),
            })
            .is_empty()
        );
    }

    #[test]
    fn a_watch_or_routine_fire_is_never_cancellable() {
        let mut watch = fire("wt.watch:aaaaaa:wake", "s");
        watch.watch = Some(crate::types::WatchFire {
            id: "aaaaaa".into(),
            action: wt_core::watch::WatchAction::Wake,
            by: "s".into(),
            held: "merged".into(),
            text: String::new(),
            cleared_gate: None,
            landing: wt_core::OwnerLanding::NotLanded,
            due_at_ms: None,
        });
        let mut routine = fire("docs:schedule:1:1:0", "_fleet");
        routine.routine = Some(wt_core::routine::DueRun {
            routine: "docs".into(),
            due_ms: 1,
            attempt: 1,
        });
        let pending = [watch, routine, fire("a", "s")];
        let cancellable = cancellable_fires(CancellableFiresInput {
            paused: false,
            state_ready: true,
            rules: &[],
            rows: &[],
            context: &AutomationEvalContext::default(),
            pending: &pending,
            executing: &BTreeSet::new(),
            handled: &BTreeSet::new(),
        });
        assert_eq!(cancellable.len(), 1);
        assert_eq!(cancellable[0].fire_keys, ["a"]);
    }
}
