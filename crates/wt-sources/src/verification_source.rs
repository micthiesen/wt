//! The verification provider's poll (`[verification]`). The engine asks
//! the provider about the pull requests its worktrees landed and writes
//! what it says into the state's mirror (`wt_core::provided`); every
//! reader of the owed list takes it from there, so nothing is published
//! here. A failed read changes nothing but the mirror's "failing since".

use std::{collections::BTreeSet, time::Duration};

use tokio::{sync::watch, time::Instant};
use wt_app_core::context::AppContext;
use wt_automations::{AutomationRow, ProvidedDue};
use wt_core::{feed::FeedEvent, provided::Provided};
use wt_runtime::TaskScope;
use wt_store::LandedPr;

/// A failure is reported once it has outlasted this many reads: a deploy of
/// the provider or a brief outage is not worth anyone's attention.
const FAILED_READS: u32 = 3;
/// A newly landed pull request is asked about this soon, and no read
/// follows another sooner.
const MIN_GAP: Duration = Duration::from_secs(15);

/// The engine's line to the poll: the pull requests its worktrees landed.
#[derive(Clone)]
pub struct Verification {
    landed: watch::Sender<Vec<LandedPr>>,
}

impl Verification {
    /// Tell the poll what the worktrees have landed, as this pass sees it.
    pub fn landed(&self, landed: Vec<LandedPr>) {
        self.landed.send_if_modified(|known| {
            if *known == landed {
                return false;
            }
            *known = landed;
            true
        });
    }
}

/// The merged pull request of each live worktree. A row carries one only
/// for the work it merged.
pub fn landed(rows: &[AutomationRow]) -> Vec<LandedPr> {
    rows.iter()
        .filter(|row| !row.removing)
        .filter_map(|row| {
            let pr = row.pr.as_ref().filter(|pr| pr.state == "MERGED")?;
            Some(LandedPr {
                slug: row.slug.clone(),
                created_at: row.created_at.clone(),
                pr: pr.number,
                merged_at_ms: pr.merged_at_ms,
            })
        })
        .collect()
}

/// What the engine's pass takes from the mirror: each worktree's due
/// checks, and the worktrees with a merge the provider has not listed.
pub fn facts(mirror: &Provided, now_ms: i64) -> (Vec<ProvidedDue>, BTreeSet<String>) {
    let mut due: Vec<ProvidedDue> = Vec::new();
    let mut unlisted = BTreeSet::new();
    for entry in &mirror.prs {
        let Some(slug) = &entry.slug else {
            continue;
        };
        if entry.unlisted(now_ms) {
            unlisted.insert(slug.clone());
            continue;
        }
        for check in &entry.checks {
            let Some(round) = check.round(entry.stage) else {
                continue;
            };
            let key = (entry.pr, check.id.clone(), round);
            match due
                .iter_mut()
                .find(|row| row.slug == *slug && row.created_at == entry.incarnation)
            {
                Some(row) => row.checks.push(key),
                None => due.push(ProvidedDue {
                    slug: slug.clone(),
                    created_at: entry.incarnation.clone(),
                    checks: vec![key],
                }),
            }
        }
    }
    (due, unlisted)
}

/// Start the poll. With no provider configured nothing runs, and a mirror
/// an earlier configuration left is forgotten so it holds no worktree.
pub fn start(scope: &TaskScope, context: &AppContext) -> Option<Verification> {
    let cancellation = scope.token();
    let mut context = context.clone();
    context.cancellation = cancellation.clone();
    let Some(config) = context.config.verification.clone() else {
        scope.spawn(async move {
            if let Err(error) = context
                .database
                .call(|store| Ok(store.provided_clear()?))
                .await
            {
                tracing::debug!(%error, "cannot forget the verification provider's checks");
            }
        });
        return None;
    };
    #[expect(
        clippy::disallowed_methods,
        reason = "a control signal from the engine's pass to this poll, not board data"
    )]
    let (landed, mut changed) = watch::channel(Vec::new());
    scope.spawn(async move {
        let every = Duration::from_secs(config.every_seconds);
        let mut failures = 0_u32;
        let mut failing_since = None::<i64>;
        let mut reported = None::<String>;
        let mut last_run = None::<Instant>;
        // The first read waits for the engine's first pass, which names
        // what has landed.
        let mut next = Instant::now() + every;
        // With automations off nothing reports landings: what the mirror
        // already tracks is still read on the timer.
        let mut reported_landings = true;
        loop {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => break,
                seen = changed.changed(), if reported_landings => {
                    if seen.is_err() {
                        reported_landings = false;
                        continue;
                    }
                    let soonest = last_run.map_or_else(Instant::now, |at| at + MIN_GAP);
                    next = next.min(soonest.max(Instant::now()));
                    continue;
                }
                _ = tokio::time::sleep_until(next) => {}
            }
            let prs = changed.borrow_and_update().clone();
            let attempt = cancellation.child_token();
            let result = wt_ops::provider::poll(&context, &config, prs, &attempt).await;
            if cancellation.is_cancelled() {
                break;
            }
            last_run = Some(Instant::now());
            next = Instant::now() + every;
            match result {
                Ok(()) => {
                    if reported.take().is_some() {
                        tracing::info!(provider = %config.name, "verification provider recovered");
                    }
                    failures = 0;
                    failing_since = None;
                }
                Err(error) => {
                    failures = failures.saturating_add(1);
                    let since = *failing_since
                        .get_or_insert_with(|| i64::try_from(wt_app_core::feeds::epoch_ms()).unwrap_or(i64::MAX));
                    tracing::debug!(provider = %config.name, %error, failures, "verification provider read failed");
                    if failures < FAILED_READS {
                        continue;
                    }
                    let text = format!(
                        "Checks from {} cannot be read, so the last known ones stand: {error}",
                        config.name
                    );
                    if reported.as_deref() != Some(text.as_str()) {
                        wt_app_core::feeds::record(
                            "verification provider",
                            None,
                            FeedEvent::notice("warn", text.clone()),
                        );
                        reported = Some(text);
                    }
                    let stored = error.clone();
                    if let Err(error) = context
                        .database
                        .call(move |store| Ok(store.provided_failed(&stored, since)?))
                        .await
                    {
                        tracing::debug!(%error, "cannot record the verification provider's failure");
                    }
                }
            }
        }
    });
    Some(Verification { landed })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use wt_automations::{AutomationPr, AutomationRow};
    use wt_core::provided::{Provided, parse_answer};

    use super::{facts, landed};

    const NOON: i64 = 1_795_521_600_000;

    fn row(slug: &str, pr: u64, state: &str) -> AutomationRow {
        AutomationRow {
            slug: slug.into(),
            created_at: Some("2026-12-01T00:00:00Z".into()),
            pr: Some(AutomationPr {
                number: pr,
                state: state.into(),
                merged_at_ms: Some(NOON),
                ..AutomationPr::default()
            }),
            ..AutomationRow::default()
        }
    }

    #[test]
    fn only_a_live_rows_merged_pull_request_is_reported_as_landed() {
        let mut removing = row("going", 9, "MERGED");
        removing.removing = true;
        let rows = [
            row("one", 7, "MERGED"),
            row("two", 8, "OPEN"),
            removing,
            AutomationRow::default(),
        ];
        let reported = landed(&rows);
        assert_eq!(reported.len(), 1);
        assert_eq!((reported[0].slug.as_str(), reported[0].pr), ("one", 7));
        assert_eq!(reported[0].merged_at_ms, Some(NOON));
    }

    #[test]
    fn the_pass_is_told_what_is_due_and_which_merges_are_unlisted() {
        let mut mirror = Provided::default();
        for (slug, pr) in [("one", 7), ("one", 8), ("two", 9), ("three", 10)] {
            mirror.track(slug, Some("2026-12-01T00:00:00Z"), pr, NOON);
        }
        let answer = parse_answer(
            r#"{"prs":[
            {"pr":7,"stage":"staging","checks":[{"id":"a","what":"x"},{"id":"auto","what":"x","by":"automatic"}]},
            {"pr":8,"stage":"staging","checks":[{"id":"b","what":"x","state":"broken","fix_pr":12,"fix_deployed":true},
                                                {"id":"c","what":"x","state":"broken","fix_pr":13}]},
            {"pr":9,"stage":"pending","checks":[{"id":"a","what":"x"}]}],
            "open":[{"pr":50,"stage":"staging","mine":true,"checks":[{"id":"a","what":"x"}]}]}"#,
        )
        .unwrap();
        let asked: BTreeSet<u64> = [7, 8, 9, 10].into();
        mirror.apply(&answer, &asked, NOON);
        let (due, unlisted) = facts(&mirror, NOON);
        // One entry per worktree, with every due check of every pull
        // request it merged. Automatic, undeployed and awaiting-fix checks
        // and a pull request with no worktree wake nobody.
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].slug, "one");
        assert_eq!(
            due[0].checks,
            [
                (7, "a".to_owned(), format!("due@{NOON}")),
                (8, "b".to_owned(), format!("recheck-12@{NOON}"))
            ]
        );
        assert_eq!(unlisted, BTreeSet::from(["three".to_owned()]));
    }
}
