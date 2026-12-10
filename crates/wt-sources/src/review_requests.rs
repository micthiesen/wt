//! Host-local source and operations for GitHub review requests.

use std::{collections::HashSet, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use wt_board::{Board, ReviewRequestRow};
use wt_core::Domain;
use wt_github::{GithubClient, GithubOptions, PrChecks, ReviewRequestPr};
use wt_lifecycle::{CreateOptions, CreateResult};
use wt_runtime::{
    DerivedPublisher, DiskCache, LeafHandle, Persistence, RefreshPolicy, SourceHandle,
    SourceSnapshot, SourceSpec, SourceState, TaskScope, derived_channel, start_source,
};
use wt_store::ReviewRequestDismissal;

use wt_app_core::context::AppContext;

const REVIEW_SECTION: &str = "Reviews";
const DEFAULT_BACKSTOP: Duration = Duration::from_secs(60);
const MIN_REFRESH_INTERVAL: Duration = Duration::from_secs(10);
/// When the list is read again after the events listener reports a delivery
/// that may have changed it, measured from the report and then from the
/// first read. The list is a GitHub search, whose index trails the delivery
/// by seconds and now and then by longer; a single early read that missed
/// the change would leave it to the backstop.
const AFTER_DELIVERY: [Duration; 2] = [Duration::from_secs(3), Duration::from_secs(27)];

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ReviewRequestSnapshot {
    pub requests: Vec<ReviewRequestPr>,
    pub dismissals: Vec<ReviewRequestDismissal>,
    pub issue_url_template: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewCheckout {
    pub url: String,
    pub updated_at: String,
    pub branch: String,
}

#[derive(Clone)]
pub struct ReviewRequests {
    context: AppContext,
    client: GithubClient,
    requests: LeafHandle<Vec<ReviewRequestPr>>,
    dismissals: LeafHandle<Vec<ReviewRequestDismissal>>,
}

impl ReviewRequests {
    pub fn start(
        scope: &TaskScope,
        context: &AppContext,
    ) -> (Self, SourceHandle<ReviewRequestSnapshot>) {
        let client = GithubClient::new(
            context.processes.clone(),
            context.config.paths.main_clone.clone(),
            GithubOptions::from_config(&context.config, false),
        );
        let enabled = std::env::var("WT_GITHUB").as_deref() != Ok("off");
        let requests = start_source(
            scope,
            SourceSpec {
                name: "review-requests",
                domain: Domain::Reviews,
                persistence: Persistence::Disk(DiskCache::new(&context.caches)),
                policy: RefreshPolicy {
                    debounce: Duration::from_millis(100),
                    minimum_interval: MIN_REFRESH_INTERVAL,
                },
            },
            {
                let client = client.clone();
                move |cancellation| {
                    let client = client.clone();
                    async move {
                        if !enabled {
                            return Ok::<_, wt_github::GithubError>(Vec::new());
                        }
                        let started = std::time::Instant::now();
                        let requests = client.fetch_review_requests(&cancellation).await;
                        // The only record of when the list was read: it is
                        // not a branch read, so no `GitHub fetch` line has it.
                        if let Ok(requests) = &requests {
                            tracing::info!(
                                target: "wt::reviews",
                                requests = requests.len(),
                                elapsed_ms = started.elapsed().as_millis() as u64,
                                "review requests read"
                            );
                        }
                        requests
                    }
                }
            },
        );
        let dismissals = start_source(scope, dismissals_spec(), {
            let database = context.database.clone();
            move |_cancellation| {
                let database = database.clone();
                async move {
                    database
                        .call(|store| Ok(store.read_review_request_dismissals()?))
                        .await
                }
            }
        });
        let snapshot = combine_snapshot(
            scope,
            requests.view(),
            dismissals.view(),
            context
                .config
                .issue_tracker
                .as_ref()
                .and_then(|tracker| tracker.url_template.clone()),
        );
        requests.refresh();
        dismissals.refresh();

        let service = Self {
            context: context.clone(),
            client,
            requests,
            dismissals,
        };
        if enabled {
            let interval =
                context
                    .config
                    .github
                    .events
                    .as_ref()
                    .map_or(DEFAULT_BACKSTOP, |events| {
                        Duration::from_millis(
                            events
                                .backstop_poll_ms
                                .max(MIN_REFRESH_INTERVAL.as_millis() as f64)
                                .min(86_400_000.0) as u64,
                        )
                    });
            if context.config.github.events.is_some() {
                // The listener has no reader of these pull requests (they are
                // other people's), so it only marks the list as changed.
                let (signal, signalled) = mpsc::channel(1);
                crate::freshness::watch_signal_files(
                    scope,
                    vec![
                        context
                            .config
                            .paths
                            .cache_root
                            .join("events")
                            .join(wt_events::REVIEWS_SIGNAL),
                    ],
                    move || {
                        let _ = signal.try_send(());
                    },
                );
                let refresh = snapshot.clone();
                scope.spawn(read_after_deliveries(scope.token(), signalled, move || {
                    refresh.refresh();
                }));
            }
            let refresh = snapshot.clone();
            let cancellation = scope.token();
            scope.spawn(async move {
                let mut ticker = tokio::time::interval(interval);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                ticker.tick().await;
                loop {
                    tokio::select! {
                        _ = cancellation.cancelled() => break,
                        _ = ticker.tick() => { refresh.refresh(); }
                    }
                }
            });
        }
        (service, snapshot)
    }

    /// Re-read review requests after a write that changes them.
    pub fn refresh(&self) {
        self.requests.refresh();
        self.dismissals.refresh();
    }

    pub async fn dismiss(&self, url: &str, updated_at: &str) -> Result<()> {
        if url.trim().is_empty() || updated_at.trim().is_empty() {
            bail!("review request identity is incomplete; refresh and retry");
        }
        let dismissed_at = OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .context("format review request dismissal time")?;
        let dismissal = ReviewRequestDismissal {
            url: url.to_owned(),
            updated_at: updated_at.to_owned(),
            dismissed_at,
            extra: Default::default(),
        };
        self.context
            .database
            .call(move |store| {
                store.add_review_request_dismissal(&dismissal)?;
                Ok(())
            })
            .await
            .context("save review request dismissal")?;
        self.dismissals.refresh();
        Ok(())
    }

    /// Recheck the open request identity immediately before creating the
    /// checkout, then ask lifecycle to verify the fetched PR head under its
    /// per-slug lock. A changed request or branch collision fails closed.
    pub async fn checkout(&self, request: ReviewCheckout) -> Result<CreateResult> {
        let requests = self
            .client
            .fetch_review_requests(&self.context.cancellation)
            .await
            .context("recheck review request before checkout")?;
        let current = requests
            .iter()
            .find(|pr| {
                pr.url == request.url
                    && pr.updated_at == request.updated_at
                    && pr.head_ref_name.as_deref() == Some(request.branch.as_str())
            })
            .ok_or_else(|| {
                wt_app_core::host_errors::stale(
                    "review request changed after confirmation; refresh the review list and retry",
                )
            })?;
        let head = current.head_ref_oid.as_deref().ok_or_else(|| {
            anyhow::anyhow!("GitHub omitted the reviewed PR head; refusing an unpinned checkout")
        })?;

        let lifecycle = wt_ops::lifecycle_ops::service(&self.context)?;
        let created = lifecycle
            .create_from_pull_request(
                &request.branch,
                current.number,
                head,
                CreateOptions::default(),
                &self.context.cancellation,
            )
            .await
            .context("create review worktree")?;
        let slug = created.target.slug().to_owned();
        self.context
            .database
            .call(move |store| {
                store.set_worktree_section(&slug, Some(REVIEW_SECTION))?;
                Ok(())
            })
            .await
            .context("place review worktree in Reviews section")?;
        Ok(created)
    }
}

/// Read the list [`AFTER_DELIVERY`] after each report. Reports that arrive
/// during those reads are one more round, not one each.
async fn read_after_deliveries(
    cancellation: CancellationToken,
    mut signalled: mpsc::Receiver<()>,
    read: impl Fn(),
) {
    loop {
        tokio::select! {
            _ = cancellation.cancelled() => return,
            signal = signalled.recv() => if signal.is_none() { return },
        }
        for wait in AFTER_DELIVERY {
            tokio::select! {
                _ = cancellation.cancelled() => return,
                _ = tokio::time::sleep(wait) => read(),
            }
        }
    }
}

fn dismissals_spec() -> SourceSpec<Vec<ReviewRequestDismissal>> {
    SourceSpec {
        name: "review-dismissals",
        domain: Domain::Reviews,
        persistence: Persistence::Never("authoritative SQLite; read directly"),
        policy: RefreshPolicy::default(),
    }
}

fn combine_snapshot(
    scope: &TaskScope,
    requests: SourceHandle<Vec<ReviewRequestPr>>,
    dismissals: SourceHandle<Vec<ReviewRequestDismissal>>,
    issue_url_template: Option<String>,
) -> SourceHandle<ReviewRequestSnapshot> {
    let (handle, mut publisher) = derived_channel(scope, "review-requests-snapshot");
    let cancellation = scope.token();
    scope.spawn(async move {
        let mut request_updates = requests.subscribe();
        let mut dismissal_updates = dismissals.subscribe();
        request_updates.mark_changed();
        dismissal_updates.mark_changed();
        let mut latest_requests = request_updates.borrow().clone();
        let mut latest_dismissals = dismissal_updates.borrow().clone();
        loop {
            publish_snapshot(
                &publisher,
                &latest_requests,
                &latest_dismissals,
                issue_url_template.as_deref(),
            );
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => break,
                request = publisher.requested() => {
                    if request.is_none() { break; }
                    let demand = publisher.take_demand();
                    requests.forward(&demand);
                    dismissals.forward(&demand);
                }
                changed = request_updates.changed() => {
                    if changed.is_err() { break; }
                    latest_requests = request_updates.borrow_and_update().clone();
                }
                changed = dismissal_updates.changed() => {
                    if changed.is_err() { break; }
                    latest_dismissals = dismissal_updates.borrow_and_update().clone();
                }
            }
        }
    });
    handle
}

fn publish_snapshot(
    publisher: &DerivedPublisher<ReviewRequestSnapshot>,
    requests: &SourceSnapshot<Vec<ReviewRequestPr>>,
    dismissals: &SourceSnapshot<Vec<ReviewRequestDismissal>>,
    issue_url_template: Option<&str>,
) {
    let data = requests
        .data()
        .zip(dismissals.data())
        .map(|(requests, dismissals)| ReviewRequestSnapshot {
            requests: requests.as_ref().clone(),
            dismissals: dismissals.as_ref().clone(),
            issue_url_template: issue_url_template.map(str::to_owned),
        });
    let state = match (requests.state(), dismissals.state()) {
        (SourceState::Failed(error), _) | (_, SourceState::Failed(error)) => {
            SourceState::Failed(error.clone())
        }
        (SourceState::Refreshing, _) | (_, SourceState::Refreshing) => SourceState::Refreshing,
        (SourceState::Ready, SourceState::Ready) => SourceState::Ready,
        _ => SourceState::Empty,
    };
    let next = requests
        .derive(data.map(Arc::new))
        .with_input(dismissals)
        .with_state(state);
    publisher.publish_if_changed(next);
}

pub fn overlay(
    scope: &TaskScope,
    board: SourceHandle<Board>,
    requests: SourceHandle<ReviewRequestSnapshot>,
) -> SourceHandle<Board> {
    let (handle, mut publisher) = derived_channel(scope, "review-requests-board");
    let cancellation = scope.token();
    scope.spawn(async move {
        let mut board_updates = board.subscribe();
        let mut request_updates = requests.subscribe();
        board_updates.mark_changed();
        request_updates.mark_changed();
        let mut latest_board = board_updates.borrow().clone();
        let mut latest_requests = request_updates.borrow().clone();
        loop {
            publisher.publish_if_changed(board_snapshot(&latest_board, &latest_requests));
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => break,
                request = publisher.requested() => {
                    if request.is_none() { break; }
                    let demand = publisher.take_demand();
                    board.forward(&demand);
                    requests.forward(&demand);
                }
                changed = board_updates.changed() => {
                    if changed.is_err() { break; }
                    latest_board = board_updates.borrow_and_update().clone();
                }
                changed = request_updates.changed() => {
                    if changed.is_err() { break; }
                    latest_requests = request_updates.borrow_and_update().clone();
                }
            }
        }
    });
    handle
}

fn board_snapshot(
    base: &SourceSnapshot<Board>,
    requests: &SourceSnapshot<ReviewRequestSnapshot>,
) -> SourceSnapshot<Board> {
    let Some(board) = base.data() else {
        return base.clone();
    };
    let mut projected = board.as_ref().clone();
    projected.review_requests = requests
        .data()
        .map(|snapshot| review_rows(board, snapshot))
        .unwrap_or_default();
    let state = match (base.state(), requests.state(), requests.data().is_some()) {
        (SourceState::Ready, SourceState::Failed(error), false) => {
            SourceState::Failed(error.clone())
        }
        (state, _, _) => state.clone(),
    };
    base.clone()
        .with_data(Some(Arc::new(projected)))
        .with_input(requests)
        .with_state(state)
}

fn review_rows(board: &Board, snapshot: &ReviewRequestSnapshot) -> Vec<ReviewRequestRow> {
    let live_branches = board
        .rows
        .iter()
        .map(|row| row.branch.as_str())
        .collect::<HashSet<_>>();
    let dismissed = snapshot
        .dismissals
        .iter()
        .map(|entry| (entry.url.as_str(), entry.updated_at.as_str()))
        .collect::<HashSet<_>>();
    snapshot
        .requests
        .iter()
        .filter_map(|pr| {
            let raw_branch = pr.head_ref_name.as_deref()?.trim();
            let branch = wt_core::sanitize_terminal_text(raw_branch);
            if branch.is_empty()
                || branch != raw_branch
                || live_branches.contains(branch.as_str())
                || dismissed.contains(&(pr.url.as_str(), pr.updated_at.as_str()))
            {
                return None;
            }
            let mut details = vec![format!("{} checks", check_label(pr.checks))];
            if let Some(review) = &pr.review_decision {
                details.push(wt_core::sanitize_terminal_text(&format!(
                    "review {}",
                    review.to_ascii_lowercase()
                )));
            }
            details.push(wt_core::sanitize_terminal_text(&format!(
                "+{} / -{} · {} files · {} comments",
                pr.additions, pr.deletions, pr.changed_files, pr.comment_count
            )));
            let issue_url = wt_app_core::issue_identity::resolve(&branch, None).and_then(|issue| {
                if let Some(number) = issue.strip_prefix("GH-") {
                    let number = number.parse::<u64>().ok()?;
                    if pr.url.starts_with("https://github.com/") {
                        return Some(format!(
                            "https://github.com/{}/issues/{number}",
                            pr.repo_name_with_owner
                        ));
                    }
                }
                snapshot
                    .issue_url_template
                    .as_deref()
                    .map(|template| template.replace("{id}", &issue))
            });
            Some(ReviewRequestRow {
                host: None,
                url: wt_core::sanitize_terminal_text(&pr.url),
                updated_at: pr.updated_at.clone(),
                branch,
                title: wt_core::sanitize_terminal_text(&pr.title),
                number: pr.number,
                author: wt_core::sanitize_terminal_text(pr.author.as_deref().unwrap_or("unknown")),
                details,
                issue_url: issue_url.map(|url| wt_core::sanitize_terminal_text(&url)),
                draft: pr.is_draft,
                checks: match pr.checks {
                    PrChecks::Pass => wt_board::CheckState::Pass,
                    PrChecks::Fail => wt_board::CheckState::Fail,
                    PrChecks::Pending => wt_board::CheckState::Pending,
                    PrChecks::None => wt_board::CheckState::None,
                },
            })
        })
        .collect()
}

fn check_label(checks: PrChecks) -> &'static str {
    match checks {
        PrChecks::Pass => "passing",
        PrChecks::Fail => "failing",
        PrChecks::Pending => "pending",
        PrChecks::None => "no checks",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projection_hides_only_exact_dismissal_and_live_branch() {
        let mut board = Board::default();
        board.rows.push(wt_board::BoardRow {
            branch: "feature/live".into(),
            ..Default::default()
        });
        let request = |url: &str, updated_at: &str, branch: &str| ReviewRequestPr {
            number: 1,
            url: url.into(),
            title: "Review".into(),
            repo_name_with_owner: "org/repo".into(),
            head_ref_name: Some(branch.into()),
            head_ref_oid: Some("a".repeat(40)),
            author: Some("author".into()),
            is_draft: false,
            checks: PrChecks::Pending,
            review_decision: Some("REVIEW_REQUIRED".into()),
            additions: 2,
            deletions: 1,
            changed_files: 1,
            comment_count: 0,
            created_at: "created".into(),
            updated_at: updated_at.into(),
        };
        let snapshot = ReviewRequestSnapshot {
            requests: vec![
                request(
                    "https://github.com/org/repo/pull/1",
                    "old",
                    "feature/dismissed",
                ),
                request(
                    "https://github.com/org/repo/pull/1",
                    "new",
                    "feature/dismissed",
                ),
                request("https://github.com/org/repo/pull/2", "now", "feature/live"),
                request(
                    "https://github.com/org/repo/pull/3",
                    "now",
                    "feature/visible",
                ),
            ],
            dismissals: vec![ReviewRequestDismissal {
                url: "https://github.com/org/repo/pull/1".into(),
                updated_at: "old".into(),
                dismissed_at: "dismissed".into(),
                extra: Default::default(),
            }],
            issue_url_template: None,
        };
        let rows = review_rows(&board, &snapshot);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].updated_at, "new");
        assert_eq!(rows[1].branch, "feature/visible");
    }

    /// A delivery is followed by two reads, and deliveries during them by
    /// one more round.
    #[tokio::test(start_paused = true)]
    async fn a_reported_delivery_reads_the_list_twice() {
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = || reads.load(std::sync::atomic::Ordering::SeqCst);
        let (signal, signalled) = mpsc::channel(1);
        let cancellation = CancellationToken::new();
        let task = tokio::spawn(read_after_deliveries(cancellation.clone(), signalled, {
            let reads = reads.clone();
            move || {
                reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }));
        tokio::time::sleep(Duration::from_secs(600)).await;
        assert_eq!(count(), 0);

        signal.try_send(()).unwrap();
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert_eq!(count(), 1);
        for _ in 0..5 {
            let _ = signal.try_send(());
        }
        tokio::time::sleep(Duration::from_secs(27)).await;
        assert_eq!(count(), 2);
        tokio::time::sleep(Duration::from_secs(600)).await;
        assert_eq!(count(), 4);

        cancellation.cancel();
        task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn review_requests_meet_the_persisted_source_contract() {
        let sample = vec![ReviewRequestPr {
            number: 812,
            url: "https://github.com/org/repo/pull/812".into(),
            title: "Batch GitHub reads by chunk".into(),
            repo_name_with_owner: "org/repo".into(),
            head_ref_name: Some("feature/batched-reads".into()),
            head_ref_oid: Some("3f2a".repeat(10)),
            author: Some("octocat".into()),
            is_draft: false,
            checks: PrChecks::Pass,
            review_decision: Some("REVIEW_REQUIRED".into()),
            additions: 120,
            deletions: 14,
            changed_files: 6,
            comment_count: 2,
            created_at: "2026-10-01T09:00:00Z".into(),
            updated_at: "2026-10-02T11:30:00Z".into(),
        }];
        wt_runtime::conformance::persisted_source("review-requests", Domain::Reviews, sample).await;
    }
}
