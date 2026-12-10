//! The host-local application boundary. Both an in-process controller and the
//! SSH worker call this service, so commands and sources have one implementation.
use anyhow::Result;
use tokio_util::sync::CancellationToken;
use wt_core::Domain;
use wt_runtime::{SourceSnapshot, Stamp, TaskScope};
use wt_tui::{ActionSurface, Board, ReplyOutcome, UiAction, UiReply};

use wt_app_core::context::AppContext;
use wt_sources::{github_actions::GithubAction, sources::BoardSources};

pub struct HostService {
    pub context: AppContext,
    pub sources: BoardSources,
}

/// How long stamp-only changes keep flowing after an accepted write; the
/// longest pending deadline for an accepted or unconfirmed change.
const SETTLEMENT_WINDOW: std::time::Duration = std::time::Duration::from_secs(30);

/// Complete an operation executed by this process, before scheduling its
/// confirming reads. Never use this to classify a foreign or aggregate write.
/// Explicit outcomes retain their original ownership and clock.
pub fn complete_local(effect: &wt_tui::Effect, mut reply: UiReply) -> UiReply {
    if !reply.failed && reply.outcome.is_none() && matches!(effect, wt_tui::Effect::Mutation(_)) {
        // A mutation can discover changed preconditions and ask for a new
        // confirmation instead of writing. Its optimistic effect must settle
        // as no change, not as an accepted write waiting for readback.
        reply.outcome = Some(if reply.modal.is_some() {
            ReplyOutcome::NoChange
        } else {
            ReplyOutcome::Accepted(Stamp::now())
        });
    }
    if matches!(
        reply.outcome,
        Some(ReplyOutcome::Accepted(_) | ReplyOutcome::Uncertain)
    ) {
        wt_runtime::hold_for_settlement(SETTLEMENT_WINDOW);
    }
    reply
}

/// The oldest GitHub read a GitHub write may rely on for its PR checks. The
/// board's action facts go unknown at the same age, so a palette does not
/// offer what this bound would refuse.
const WRITE_EVIDENCE_AGE: std::time::Duration = wt_sources::action_source::PR_EVIDENCE_AGE;

/// A PR-dependent request can arrive before the shared GitHub leaf has a
/// recent enough read of its branch: wait briefly for that leaf rather than
/// treating the restored board as proof of presence or absence. A palette
/// waits for the board to show the read before it sends, so a palette commit
/// only waits here when the read aged out or failed in between.
const ACTION_GITHUB_WAIT: std::time::Duration = std::time::Duration::from_secs(12);

impl HostService {
    /// The host's current board and row layout, as the wire protocol sends it.
    pub fn snapshot(&self) -> wt_app_core::host_protocol::HostSnapshot {
        let snapshot = self.sources.board.snapshot();
        let metadata = self.sources.metadata.snapshot();
        let mut layout = std::collections::BTreeMap::new();
        if let Some(board) = snapshot.data() {
            for row in &board.rows {
                let entry = metadata.data().map(|data| &data["slugs"][&row.key]);
                layout.insert(
                    row.key.clone(),
                    wt_app_core::host_protocol::RowLayout {
                        base_branch: entry
                            .and_then(|e| e["baseBranch"].as_str())
                            .map(str::to_owned),
                        work: entry.and_then(|e| wt_core::parse_work_status(&e["work"])),
                    },
                );
            }
        }
        wt_app_core::host_protocol::HostSnapshot {
            board: snapshot.data().map(|board| (**board).clone()),
            state: snapshot.state().into(),
            domains: snapshot.domains().clone(),
            layout,
        }
    }

    pub async fn shutdown_automations(&self) -> Result<()> {
        self.sources.automation_drain.shutdown().await
    }

    pub fn start(scope: &TaskScope, mut context: AppContext, commands: CancellationToken) -> Self {
        // Closing the view stops reads. An accepted mutation instead belongs to
        // its command drain, including when an SSH connection disappears.
        context.cancellation = commands;
        let sources = wt_sources::sources::start(scope, &context);
        sources.board.refresh();
        let adopting = context.clone();
        let metadata = sources.metadata.clone();
        scope.spawn(async move {
            match crate::section_actions::adopt_explicit_sections(&adopting).await {
                Ok(true) => {
                    metadata.refresh();
                }
                Ok(false) => {}
                Err(error) => tracing::warn!(%error, "could not adopt explicit sections"),
            }
        });
        // Give an ID to each worktree that has none (an existing fleet on
        // the first run of a build with IDs, or one made outside wt), then
        // redraw with them. Commands only read IDs, so this is the backfill.
        // It runs when a live listing names a slug the one before it did not,
        // so a worktree made outside wt is named within a refresh; the store
        // decides inside the write whether anything is issued.
        let backfilling = context.clone();
        let git = sources.git.clone();
        let metadata = sources.metadata.clone();
        let token = scope.token();
        scope.spawn(async move {
            let mut listings = git.subscribe();
            listings.mark_changed();
            let mut known = std::collections::BTreeSet::new();
            loop {
                tokio::select! {
                    biased;
                    () = token.cancelled() => return,
                    changed = listings.changed() => if changed.is_err() { return },
                }
                let snapshot = listings.borrow_and_update().clone();
                let Some(listing) = git.confirm(&snapshot) else {
                    continue;
                };
                let listed = wt_ops::commands::resolve::listed_slugs(
                    listing.iter().map(|snapshot| &snapshot.worktree),
                );
                if listed.is_subset(&known) {
                    known = listed;
                    continue;
                }
                match wt_ops::commands::resolve::backfill_worktree_ids(&backfilling, listed.clone())
                    .await
                {
                    Ok(_) => {
                        known = listed;
                        metadata.refresh();
                    }
                    Err(error) => tracing::warn!(%error, "could not give the worktrees IDs"),
                }
            }
        });
        // wt no longer generates titles or summaries; drop their cache.
        let retired = context.config.paths.cache_root.join("naming-v1.json");
        scope.spawn(async move {
            match tokio::fs::remove_file(&retired).await {
                Ok(()) => {
                    tracing::info!(path = %retired.display(), "removed the retired naming cache")
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => tracing::warn!(%error, "could not remove the retired naming cache"),
            }
        });
        Self { context, sources }
    }

    /// Run one host-owned request, then refresh exactly the domains its
    /// effect names and classify the reply for the TUI's pending engine.
    pub async fn execute(&self, command: UiAction) -> Result<UiReply> {
        self.execute_with_shutdown(command, None, None).await
    }

    /// Run a request owned by a scheduler: the interactive controller or a
    /// worker's command loop. Shutdown may stop waiting for a durable removal
    /// only after its worker is proven running; other accepted mutations
    /// continue through their normal completion. `hold` is the request's
    /// place in that scheduler, which a removal narrows once its worker runs.
    pub async fn execute_with_shutdown(
        &self,
        command: UiAction,
        shutdown: Option<&CancellationToken>,
        hold: Option<&wt_app_core::lanes::LaneHold>,
    ) -> Result<UiReply> {
        let snapshot = self.sources.board.snapshot();
        let empty = Board::default();
        let effect = command.effect(snapshot.data().map_or(&empty, |board| board.as_ref()));
        let result = self.run(command, &snapshot, shutdown, hold).await;
        // Stamp the write before any refresh is queued, so the confirming
        // fetch always starts at or after it.
        let reply = match result {
            Ok(reply) => reply,
            Err(error)
                if error
                    .downcast_ref::<wt_ops::commands::_destroy::RemovalUncertain>()
                    .is_some() =>
            {
                UiReply::uncertain(format!("{error:#}"))
            }
            Err(error) => {
                // A mutation that failed partway may still have changed
                // something; re-read what it touches.
                self.refresh_after(&effect, &UiReply::default());
                // A stale refusal says the board is behind for this row, and
                // the person is looking at the reopened menu now: GitHub is
                // asked for the row's branch itself, not the next snapshot.
                if wt_app_core::host_errors::error_reply(&error).stale
                    && effect.domains().contains(&Domain::Github)
                    && let (Some(rows), Some(board)) = (effect.rows(), snapshot.data())
                {
                    for row in board.rows.iter().filter(|row| rows.contains(&row.key)) {
                        self.sources.github_refresh.refresh_live_branch(&row.branch);
                    }
                }
                return Err(error);
            }
        };
        let reply = complete_local(&effect, reply);
        self.refresh_after(&effect, &reply);
        Ok(reply)
    }

    fn refresh_after(&self, effect: &wt_tui::Effect, reply: &UiReply) {
        // Domains without a handle here are reread through the board
        // pipeline: from its last stage, or from the local board stage.
        let mut refresh_full_board = false;
        let mut refresh_local_board = false;
        for domain in effect.domains() {
            match domain {
                // A user-caused read of the rows the change names, ahead of
                // background reads; a change that names none reads them all.
                // A created row is only named by the reply.
                Domain::Git => {
                    match effect.rows() {
                        Some(rows) => self.sources.git.request_keys(
                            wt_runtime::Request::Direct,
                            rows.into_iter().chain(reply.select_when_visible.clone()),
                        ),
                        None => self.sources.git.request(wt_runtime::Request::Direct),
                    };
                }
                Domain::Metadata => {
                    self.sources.metadata.refresh();
                }
                // The read that may confirm an accepted write must be a
                // direct fetch that started after it, not a daemon snapshot.
                Domain::Github => match &reply.outcome {
                    Some(ReplyOutcome::Accepted(at)) => {
                        self.sources.github_refresh.refresh_live_since(*at)
                    }
                    _ => self.sources.github_refresh.refresh(),
                },
                Domain::Reviews => self.sources.review_requests.refresh(),
                Domain::Sessions => {
                    self.sources.sessions.inventory.refresh();
                    self.sources.sessions.discoveries.refresh();
                    self.sources.session_activity.refresh();
                    // Discovery stamps what it found with the checkout
                    // listing it read paths from, so the session lanes are
                    // newer than the write only once the Git leaf lists the
                    // checkouts again: one `git worktree list`, no status.
                    // Without it a session change settled on the next
                    // listing backstop, up to a minute later.
                    self.sources
                        .git
                        .request_keys(wt_runtime::Request::Refresh, Vec::<String>::new());
                }
                // Starting, stopping or restacking changes the action runs.
                // The rows it names are read through `Domain::Git`, so the
                // whole board, and a status of every checkout, is not.
                Domain::Actions => self.sources.actions.refresh(),
                Domain::Issues => refresh_full_board = true,
                Domain::Activity
                | Domain::Dev
                | Domain::Origin
                | Domain::Presentation
                | Domain::History
                | Domain::Perf
                | Domain::Automations
                | Domain::Host => refresh_local_board = true,
            }
        }
        if refresh_full_board {
            self.sources.board.refresh();
        }
        if refresh_local_board {
            self.sources.local.refresh();
        }
    }

    /// Refresh tmux and saved-conversation history for one slug. The picker
    /// open on the board rebuilds from the discoveries source as each
    /// harness completes.
    fn queue_session_discovery(&self, context: &AppContext, slug: &str) {
        self.sources.sessions.inventory.refresh();
        for harness in wt_app_core::harness::visible_harnesses(&context.config) {
            self.sources
                .sessions
                .commands
                .discover(slug.to_owned(), harness);
        }
    }

    async fn run(
        &self,
        command: UiAction,
        snapshot: &SourceSnapshot<Board>,
        shutdown: Option<&CancellationToken>,
        hold: Option<&wt_app_core::lanes::LaneHold>,
    ) -> Result<UiReply> {
        if command.is_board_menu() {
            anyhow::bail!("this menu is built from the board and never asks the host");
        }
        let context = self.context.for_action(&command)?;
        // Background read behind an open picker, which the board built: no
        // reply, and a target without a slug has nothing to refresh.
        if let UiAction::DiscoverSessions { key, target } = &command {
            if let Ok(slug) =
                wt_app_core::harness::picker_slug(&context, key.as_deref(), *target).await
            {
                self.queue_session_discovery(&context, &slug);
            }
            return Ok(UiReply::default());
        }
        // Background read behind "no PR for this branch": one direct read of
        // that branch, which the board then shows. No reply.
        if let UiAction::ReadPullRequest { key } = &command {
            if let Some(row) = snapshot
                .data()
                .and_then(|board| board.rows.iter().find(|row| row.key == *key))
            {
                self.sources.github_refresh.refresh_live_branch(&row.branch);
            }
            return Ok(UiReply::default());
        }
        if matches!(command, UiAction::HardRefresh) {
            self.sources
                .hard_refresh
                .refresh()
                .await
                .map_err(anyhow::Error::msg)?;
            return Ok(UiReply {
                message: "Cleared caches; refreshing…".into(),
                ..Default::default()
            });
        }
        // Safety and identity checks read only live-fetched GitHub data; the
        // board is display data used to resolve rows.
        let board = snapshot.data().map(|board| board.as_ref());
        let branch = self.pr_dependent_branch(&command, board);
        let github = self.sources.github.confirmed();
        let github_ready = github.as_ref().is_some_and(|github| {
            github.fresh_within(WRITE_EVIDENCE_AGE)
                && branch.as_deref().is_none_or(|branch| {
                    !matches!(github.covered_pr(branch), wt_github::CoveredPr::Uncovered)
                })
        });
        let github = if !github_ready && self.pr_dependent_command(&command) {
            self.await_confirmed_github(branch.as_deref())
                .await
                .or_else(|| github.filter(|github| github.fresh_within(WRITE_EVIDENCE_AGE)))
        } else {
            github
        };
        let github = github.as_ref();
        // A GitHub write must also not act on a read from long ago (a lane
        // that has been failing, say): its PR and head checks need a recent
        // read. Landing evidence for cleanup stays valid at any age.
        let github_for_writes = github.filter(|github| github.fresh_within(WRITE_EVIDENCE_AGE));
        if let UiAction::SubmitReviewers {
            key,
            pr_number,
            original,
            selected,
        } = &command
        {
            let board = board.ok_or_else(|| anyhow::anyhow!("worktree board is still loading"))?;
            return Box::pin(self.sources.github_pickers.submit_reviewers(
                wt_sources::github_pickers::ReviewerSubmission {
                    key,
                    pr_number: *pr_number,
                    original,
                    selected,
                    board,
                    github: github_for_writes,
                },
            ))
            .await;
        }
        let github_action = match &command {
            UiAction::GithubMarkReady { key, pin } => Some(GithubAction::MarkReady {
                key: key.clone(),
                pin: pin.clone(),
            }),
            UiAction::GithubSetAutoMerge { key, enable, pin } => Some(GithubAction::SetAutoMerge {
                key: key.clone(),
                enable: *enable,
                pin: pin.clone(),
            }),
            UiAction::GithubShip { key, pin } => Some(GithubAction::Ship {
                key: key.clone(),
                pin: pin.clone(),
            }),
            UiAction::GithubFailedChecks { key } => {
                Some(GithubAction::FailedChecks { key: key.clone() })
            }
            _ => None,
        };
        if let Some(action) = github_action {
            let board = board.ok_or_else(|| anyhow::anyhow!("worktree board is still loading"))?;
            return Box::pin(
                self.sources
                    .github_actions
                    .execute(action, board, github_for_writes),
            )
            .await;
        }
        let reply = match command {
            UiAction::ReviewCheckout {
                url,
                updated_at,
                branch,
            } => {
                let created = Box::pin(self.sources.review_requests.checkout(
                    wt_sources::review_requests::ReviewCheckout {
                        url,
                        updated_at,
                        branch,
                    },
                ))
                .await?;
                UiReply {
                    message: format!(
                        "Created {} for review",
                        wt_ops::commands::resolve::worktree_label(
                            &self.context,
                            created.target.slug()
                        )
                        .await
                    ),
                    select_when_visible: Some(wt_core::worktree_target_key(&created.target)),
                    ..Default::default()
                }
            }
            UiAction::DismissReviewRequest { url, updated_at } => {
                self.sources
                    .review_requests
                    .dismiss(&url, &updated_at)
                    .await?;
                UiReply {
                    message: "Dismissed the review request until it changes".into(),
                    ..Default::default()
                }
            }
            UiAction::RestoreRemoved {
                key,
                removed_at,
                branch,
            } => {
                Box::pin(crate::history_actions::restore(
                    &context,
                    &key,
                    &removed_at,
                    &branch,
                ))
                .await?
            }
            UiAction::ToggleRemovedAutomations { key, seen } => {
                Box::pin(crate::history_actions::toggle_automations_paused_seen(
                    &context, &key, seen,
                ))
                .await?
            }
            UiAction::Restack { key } => {
                Box::pin(wt_ops::restack_action::start(&context, &key, github, board)).await?
            }
            UiAction::RestackIdle { units } => {
                Box::pin(wt_ops::restack_action::start_idle(
                    &context, units, github, board,
                ))
                .await?
            }
            UiAction::CancelAutomations => {
                let cancelled = self.sources.automations.cancel_pending().await?;
                UiReply {
                    message: format!(
                        "Cancelled {cancelled} queued automations; running actions continue"
                    ),
                    ..Default::default()
                }
            }
            action @ (UiAction::PrepareDevLogs { .. } | UiAction::RunAction { .. }) => {
                Box::pin(crate::action_palette::execute(
                    &context,
                    action,
                    board,
                    github.filter(|github| github.fresh_within(WRITE_EVIDENCE_AGE)),
                ))
                .await?
            }
            command => {
                Box::pin(crate::controller_actions::execute_with_shutdown(
                    &context, command, board, github, shutdown, hold,
                ))
                .await?
            }
        };
        Ok(reply)
    }

    fn action_requires_pr(&self, command: &UiAction) -> bool {
        let UiAction::RunAction { surface, id, .. } = command else {
            return false;
        };
        self.surface_action_requires_pr(surface, id)
    }

    fn surface_action_requires_pr(&self, surface: &ActionSurface, id: &str) -> bool {
        wt_ops::action_dispatch::definitions(&self.context, surface)
            .into_iter()
            .find(|definition| definition.id == *id)
            .is_some_and(|definition| {
                definition.requires.iter().any(|requirement| {
                    matches!(
                        requirement,
                        wt_config::RequireTag::Pr | wt_config::RequireTag::PrReady
                    )
                })
            })
    }

    fn pr_dependent_command(&self, command: &UiAction) -> bool {
        self.action_requires_pr(command)
            || matches!(
                command,
                UiAction::SubmitReviewers { .. }
                    | UiAction::GithubMarkReady { .. }
                    | UiAction::GithubSetAutoMerge { .. }
                    | UiAction::GithubShip { .. }
                    | UiAction::GithubFailedChecks { .. }
            )
    }

    fn pr_dependent_branch(&self, command: &UiAction, board: Option<&Board>) -> Option<String> {
        let key = match command {
            UiAction::RunAction { surface, id, .. }
                if self.surface_action_requires_pr(surface, id) =>
            {
                match surface {
                    ActionSurface::Row { key } | ActionSurface::Manager { key: Some(key) } => {
                        key.as_str()
                    }
                    _ => return None,
                }
            }
            UiAction::SubmitReviewers { key, .. }
            | UiAction::GithubMarkReady { key, .. }
            | UiAction::GithubSetAutoMerge { key, .. }
            | UiAction::GithubShip { key, .. }
            | UiAction::GithubFailedChecks { key } => key.as_str(),
            _ => return None,
        };
        board?
            .rows
            .iter()
            .find(|row| row.key == key)
            .map(|row| row.branch.clone())
    }

    async fn await_confirmed_github(
        &self,
        branch: Option<&str>,
    ) -> Option<wt_runtime::Confirmed<wt_github::GithubData>> {
        self.sources.github_refresh.refresh();
        wait_for_confirmed_github(
            self.sources.github.clone(),
            branch.map(str::to_owned),
            ACTION_GITHUB_WAIT,
            self.context.cancellation.clone(),
        )
        .await
    }
}

async fn wait_for_confirmed_github(
    source: wt_runtime::LeafHandle<wt_github::GithubData>,
    branch: Option<String>,
    wait: std::time::Duration,
    cancellation: CancellationToken,
) -> Option<wt_runtime::Confirmed<wt_github::GithubData>> {
    let covers_branch = |github: &wt_runtime::Confirmed<wt_github::GithubData>| {
        github.fresh_within(WRITE_EVIDENCE_AGE)
            && branch.as_deref().is_none_or(|branch| {
                !matches!(github.covered_pr(branch), wt_github::CoveredPr::Uncovered)
            })
    };
    if let Some(github) = source.confirmed()
        && covers_branch(&github)
    {
        return Some(github);
    }
    let mut updates = source.subscribe();
    let wait_for_read = async {
        loop {
            let confirmed = {
                let snapshot = updates.borrow_and_update();
                source.confirm(&snapshot)
            };
            if let Some(github) = confirmed.filter(|github| covers_branch(github)) {
                return Some(github);
            }
            if updates.changed().await.is_err() {
                return None;
            }
        }
    };
    tokio::select! {
        biased;
        _ = cancellation.cancelled() => None,
        result = tokio::time::timeout(wait, wait_for_read) => result.ok().flatten(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wt_runtime::{Persistence, RefreshPolicy, SourceSpec, TaskScope, leaf_channel};

    #[tokio::test]
    async fn the_engine_gives_a_worktree_made_outside_wt_an_id_when_it_lists_it() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let ctx = &fixture.ctx;
        let scope = TaskScope::new();
        let host = HostService::start(&scope, ctx.clone(), CancellationToken::new());
        // Made after the engine has listed the worktrees once.
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            while host.sources.git.confirmed().is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        let added = std::process::Command::new("git")
            .current_dir(&ctx.config.paths.main_clone)
            .args(["worktree", "add", "-b", "feature/three"])
            .arg(ctx.config.paths.worktree_root.join("three"))
            .arg("main")
            .output()
            .unwrap();
        assert!(added.status.success(), "{added:?}");
        host.sources.git.refresh();
        let id = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                if let Some(id) = wt_ops::commands::resolve::stored_worktree_ids(ctx)
                    .await
                    .get("three")
                {
                    return *id;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the engine never gave the new worktree an ID");
        let ids = wt_ops::commands::resolve::stored_worktree_ids(ctx).await;
        assert_eq!(ids.len(), 3, "{ids:?}");
        assert!(ids["one"] != id && ids["two"] != id, "{ids:?}");
        scope
            .shutdown(std::time::Duration::from_secs(5))
            .await
            .unwrap();
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn board_menus_never_reach_the_host() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let scope = TaskScope::new();
        let host = HostService::start(
            &scope,
            fixture.ctx.clone(),
            tokio_util::sync::CancellationToken::new(),
        );
        // A board menu reaching a host means a second, unwitnessed path to
        // the same menu. Hosts refuse it rather than answer from their state.
        for action in [
            UiAction::PrepareStatus { key: "one".into() },
            UiAction::PrepareHarnesses { key: "one".into() },
            UiAction::PrepareSessions {
                key: Some("one".into()),
                target: wt_tui::SessionTarget::Harness,
            },
            UiAction::PrepareStopTerminal {
                key: "one".into(),
                target: wt_tui::SessionTarget::Shell,
            },
            UiAction::PrepareReviewers { key: "one".into() },
            UiAction::PrepareGithub {
                key: "one".into(),
                ship: true,
            },
            UiAction::OnHost {
                host: None,
                action: Box::new(UiAction::PrepareCreate {
                    initial: String::new(),
                    placement: None,
                }),
            },
        ] {
            assert!(action.is_board_menu());
            let error = host.execute(action).await.unwrap_err();
            assert!(
                error.to_string().contains("built from the board"),
                "{error:#}"
            );
        }
        // The read behind "no PR for this branch" asks GitHub for that
        // branch and answers nothing, for a listed row and for one that
        // has gone.
        for key in ["one", "gone"] {
            let reply = host
                .execute(UiAction::ReadPullRequest { key: key.into() })
                .await
                .unwrap();
            assert!(reply.message.is_empty() && !reply.failed && reply.outcome.is_none());
        }
        // Content a host fetches is asked of it, whatever the board lists.
        for action in [
            UiAction::GithubFailedChecks { key: "one".into() },
            UiAction::PrepareDevLogs { key: "one".into() },
        ] {
            assert!(!action.is_board_menu(), "{action:?}");
        }
        scope
            .shutdown(std::time::Duration::from_secs(5))
            .await
            .unwrap();
        fixture.close().await.unwrap();
    }

    /// The whole path of a board-built confirmation, on the real source
    /// graph and a tmux server of the fixture's own: the board lists the
    /// terminal, the menu built from it names that exact terminal, and the
    /// host stops that one or nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_terminal_stops_by_the_identity_the_board_showed_or_not_at_all() {
        let mut fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        std::sync::Arc::make_mut(&mut fixture.ctx.config)
            .tmux
            .socket = format!(
            "wt-stop-terminal-{}",
            fixture._root.path().file_name().unwrap().to_string_lossy()
        );
        let cancel = &fixture.ctx.cancellation;
        let tmux = wt_tmux::TmuxClient::new(
            fixture.ctx.processes.clone(),
            wt_tmux::TmuxServer::named(fixture.ctx.config.tmux.socket.clone())
                .with_cwd(fixture.ctx.home.clone()),
        );
        let shell = wt_tmux::CreateSession {
            name: "one-shell".into(),
            cwd: fixture.ctx.cwd.clone(),
            command: vec!["sleep".into(), "300".into()],
            width: None,
            height: None,
        };
        // A server left with no session exits and numbers its sessions from
        // the start again; a real one outlives any one terminal.
        let other = wt_tmux::CreateSession {
            name: "two-shell".into(),
            ..shell.clone()
        };
        tmux.create_session(&other, cancel).await.unwrap();
        tmux.create_session(&shell, cancel).await.unwrap();
        let scope = TaskScope::new();
        let host = HostService::start(
            &scope,
            fixture.ctx.clone(),
            tokio_util::sync::CancellationToken::new(),
        );
        // The confirmation the model opens for Shift+F10, from this board.
        let confirmed = |board: &Board| {
            let menu = UiAction::PrepareStopTerminal {
                key: "one".into(),
                target: wt_tui::SessionTarget::Shell,
            }
            .menu(board);
            let wt_tui::Menu::Local(wt_tui::LocalMenu::Modal { modal, .. }) = menu else {
                return None;
            };
            let wt_tui::UiModal::Confirm {
                action:
                    wt_tui::ConfirmAction::StopTerminal {
                        key,
                        target,
                        session_id,
                        created_at,
                    },
                ..
            } = *modal
            else {
                panic!("a stop confirmation")
            };
            Some(UiAction::StopTerminal {
                key,
                target,
                session_id,
                created_at,
            })
        };
        let mut updates = host.sources.board.subscribe();
        let mut listed = async |other_than: Option<&UiAction>| {
            let snapshot = tokio::time::timeout(
                std::time::Duration::from_secs(60),
                updates.wait_for(|snapshot| {
                    snapshot
                        .data()
                        .and_then(|board| confirmed(board))
                        .is_some_and(|stop| Some(&stop) != other_than)
                }),
            )
            .await
            .expect("the board lists the terminal")
            .unwrap();
            confirmed(snapshot.data().unwrap()).unwrap()
        };
        let shown = listed(None).await;
        let running = async || {
            tmux.list_sessions(cancel)
                .await
                .unwrap()
                .into_iter()
                .any(|session| session.name == "one-shell")
        };

        // The shell is replaced after the confirmation was drawn.
        tmux.kill_session("one-shell", cancel).await.unwrap();
        tmux.create_session(&shell, cancel).await.unwrap();
        let refused = host.execute(shown.clone()).await.unwrap_err();
        assert!(
            wt_app_core::host_errors::error_reply(&refused).stale,
            "{refused:#}"
        );
        assert!(running().await, "a terminal nobody confirmed was stopped");

        // The board catches up, and the confirmation rebuilt from it stops
        // the terminal that is there now.
        host.sources.sessions.inventory.refresh();
        let current = listed(Some(&shown)).await;
        let reply = host.execute(current).await.unwrap();
        assert!(!reply.failed, "{}", reply.message);
        assert!(!running().await);

        let _ = tmux.kill_server(cancel).await;
        scope
            .shutdown(std::time::Duration::from_secs(5))
            .await
            .unwrap();
        fixture.close().await.unwrap();
    }

    #[test]
    fn local_completion_classifies_only_successful_unclassified_mutations() {
        let effect = UiAction::FoldSection {
            key: "inbox".into(),
            folded: true,
        }
        .effect(&Board::default());
        let before = Stamp::now();
        let reply = complete_local(&effect, UiReply::default());
        let Some(ReplyOutcome::Accepted(stamp)) = reply.outcome else {
            panic!("local write must be accepted")
        };
        assert_eq!(stamp.at_or_after(&before), Some(true));
        assert_eq!(Stamp::now().at_or_after(&stamp), Some(true));
        assert!(
            complete_local(
                &effect,
                UiReply {
                    failed: true,
                    ..Default::default()
                }
            )
            .outcome
            .is_none()
        );
        let read = UiAction::PrepareSection { key: "one".into() }.effect(&Board::default());
        assert!(complete_local(&read, UiReply::default()).outcome.is_none());
        // Reading failed checks writes nothing. Its plain answer must not be
        // stamped as an accepted write, which would mark the row pending and
        // refresh session sources.
        let failed_checks = UiAction::GithubFailedChecks { key: "one".into() };
        let failed_checks = failed_checks.effect(&Board::default());
        assert!(failed_checks.domains().is_empty());
        assert!(
            complete_local(&failed_checks, UiReply::message("no failing checks"))
                .outcome
                .is_none()
        );
        let recheck = complete_local(
            &effect,
            UiReply {
                modal: Some(wt_tui::UiModal::Log {
                    title: "Review changed preconditions".into(),
                    lines: Vec::new(),
                    close_key: None,
                    refresh: None,
                }),
                ..Default::default()
            },
        );
        assert_eq!(recheck.outcome, Some(ReplyOutcome::NoChange));
        assert!(
            recheck.modal.is_some(),
            "the new prompt must remain visible"
        );
        let foreign: Stamp =
            serde_json::from_value(serde_json::json!({"epoch": 2, "offset_ms": 42})).unwrap();
        for outcome in [
            ReplyOutcome::NoChange,
            ReplyOutcome::Deferred,
            ReplyOutcome::Uncertain,
            ReplyOutcome::Accepted(foreign),
        ] {
            let reply = complete_local(
                &effect,
                UiReply {
                    outcome: Some(outcome),
                    ..Default::default()
                },
            );
            assert_eq!(reply.outcome, Some(outcome));
        }
    }

    /// What an accepted action, restack or stop asks the sources to read
    /// must reach the board as reads that started after the acceptance, in
    /// every domain its effect names, or its pending change waits out its
    /// deadline (a "starting action" spinner for a minute).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_narrowed_refresh_settles_every_domain_its_effect_names() {
        let mut fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        // A private tmux server, so the session lanes read live state.
        std::sync::Arc::make_mut(&mut fixture.ctx.config)
            .tmux
            .socket = format!(
            "wt-narrowed-settle-{}",
            fixture._root.path().file_name().unwrap().to_string_lossy()
        );
        let tmux = wt_tmux::TmuxClient::new(
            fixture.ctx.processes.clone(),
            wt_tmux::TmuxServer::named(fixture.ctx.config.tmux.socket.clone())
                .with_cwd(fixture.ctx.home.clone()),
        );
        tmux.create_session(
            &wt_tmux::CreateSession {
                name: "one-shell".into(),
                cwd: fixture.ctx.cwd.clone(),
                command: vec!["sleep".into(), "300".into()],
                width: None,
                height: None,
            },
            &fixture.ctx.cancellation,
        )
        .await
        .unwrap();
        let scope = TaskScope::new();
        let host = HostService::start(
            &scope,
            fixture.ctx.clone(),
            tokio_util::sync::CancellationToken::new(),
        );
        let mut updates = host.sources.board.subscribe();
        tokio::time::timeout(
            std::time::Duration::from_secs(20),
            updates.wait_for(|snapshot| {
                snapshot.data().is_some_and(|board| !board.rows.is_empty())
                    && snapshot
                        .domains()
                        .get(&Domain::Git)
                        .is_some_and(|meta| meta.is_live())
            }),
        )
        .await
        .expect("the board never loaded")
        .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let board = host.sources.board.snapshot().data().cloned().unwrap();
        for action in [
            UiAction::RunAction {
                surface: wt_tui::ActionSurface::Row { key: "one".into() },
                id: "echo".into(),
                arg: None,
                extras: String::new(),
                seen: None,
            },
            UiAction::Restack { key: "one".into() },
            UiAction::KillAction {
                action_key: "one".into(),
                run_id: "run".into(),
            },
        ] {
            let effect = action.effect(&board);
            // As the terminal does while a change is pending: stages pass on
            // a newer read even when it shows the same data.
            wt_runtime::hold_for_settlement(std::time::Duration::from_secs(30));
            let accepted = Stamp::now();
            host.refresh_after(&effect, &UiReply::default());
            let settled = |snapshot: &wt_runtime::SourceSnapshot<Board>| {
                effect.domains().iter().all(|domain| {
                    snapshot.domains().get(domain).is_some_and(|meta| {
                        // As the terminal's pending engine reads it.
                        let stamp = meta.observed_for("one");
                        stamp.at_or_after(&accepted) == Some(true)
                    })
                })
            };
            // Each leaf of a domain the effect names publishes a read that
            // began after the accept, and then the board carries it. Waited
            // on leaf by leaf, so a failure says which one did not.
            let leaf_stamp = |domain: Domain| -> Vec<(&'static str, Option<wt_runtime::Stamp>)> {
                let stamp = |meta: Option<&wt_runtime::DomainMeta>| {
                    meta.map(|meta| meta.observed_for("one"))
                };
                match domain {
                    Domain::Sessions => vec![
                        (
                            "session inventory",
                            stamp(
                                host.sources
                                    .sessions
                                    .inventory
                                    .snapshot()
                                    .domains()
                                    .get(&domain),
                            ),
                        ),
                        (
                            "session discoveries",
                            stamp(
                                host.sources
                                    .sessions
                                    .discoveries
                                    .snapshot()
                                    .domains()
                                    .get(&domain),
                            ),
                        ),
                        (
                            "session activity",
                            stamp(
                                host.sources
                                    .session_activity
                                    .snapshot()
                                    .domains()
                                    .get(&domain),
                            ),
                        ),
                    ],
                    Domain::Git => vec![(
                        "git",
                        stamp(host.sources.git.snapshot().domains().get(&domain)),
                    )],
                    _ => Vec::new(),
                }
            };
            let relative = |stamp: Option<wt_runtime::Stamp>| -> String {
                match stamp
                    .and_then(|stamp| Some((stamp.local_instant()?, accepted.local_instant()?)))
                {
                    Some((at, accepted)) if at >= accepted => {
                        format!("+{}ms", (at - accepted).as_millis())
                    }
                    Some((at, accepted)) => format!("-{}ms", (accepted - at).as_millis()),
                    None => format!("{stamp:?}"),
                }
            };
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
            loop {
                let snapshot = host.sources.board.snapshot();
                if settled(&snapshot) {
                    break;
                }
                if tokio::time::Instant::now() >= deadline {
                    let leaves = effect
                        .domains()
                        .iter()
                        .flat_map(|domain| leaf_stamp(*domain))
                        .map(|(name, stamp)| format!("{name} {}", relative(stamp)))
                        .collect::<Vec<_>>();
                    let board = effect
                        .domains()
                        .iter()
                        .map(|domain| {
                            format!(
                                "{domain:?} {}",
                                relative(
                                    snapshot
                                        .domains()
                                        .get(domain)
                                        .map(|meta| meta.observed_for("one"))
                                )
                            )
                        })
                        .collect::<Vec<_>>();
                    panic!(
                        "{action:?}: not settled in 20 s; board {board:?}; leaves (stamp relative to the accept) {leaves:?}"
                    );
                }
                let _ =
                    tokio::time::timeout(std::time::Duration::from_millis(200), updates.changed())
                        .await;
            }
        }
        scope
            .shutdown(std::time::Duration::from_secs(5))
            .await
            .unwrap();
        let _ = tmux.kill_server(&CancellationToken::new()).await;
        fixture.close().await.unwrap();
    }

    /// A second edit to an already-dirty file changes no status, only the
    /// line counts. The row on screen reads its diff stat again with its
    /// reread; no other row's is read sooner than the shared minute.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_selected_rows_line_counts_follow_a_second_edit_within_its_reread() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let scope = TaskScope::new();
        let host = HostService::start(
            &scope,
            fixture.ctx.clone(),
            tokio_util::sync::CancellationToken::new(),
        );
        let root = fixture.ctx.config.paths.worktree_root.clone();
        // A tracked file below the top level, which no detector watches.
        for slug in ["one", "two"] {
            let checkout = root.join(slug);
            std::fs::create_dir_all(checkout.join("src/deep")).unwrap();
            std::fs::write(checkout.join("src/deep/file.txt"), "base\n").unwrap();
            for args in [&["add", "src"][..], &["commit", "-q", "-m", "deep"][..]] {
                let output = std::process::Command::new("git")
                    .args(args)
                    .current_dir(&checkout)
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{output:?}");
            }
        }
        let mut updates = host.sources.board.subscribe();
        let added = |snapshot: &wt_runtime::SourceSnapshot<Board>, key: &str| {
            snapshot
                .data()
                .and_then(|board| board.rows.iter().find(|row| row.key == key).cloned())
                .and_then(|row| row.git.diff)
                .map(|diff| diff.added)
        };
        tokio::time::timeout(
            std::time::Duration::from_secs(20),
            updates.wait_for(|snapshot| snapshot.data().is_some_and(|board| board.rows.len() >= 2)),
        )
        .await
        .expect("the board never loaded")
        .unwrap();
        // The shared minute is the wall clock's (`activity_epoch`): a
        // boundary between the first edit and the check below rereads the
        // unselected row too. Start well clear of one.
        let minute = || {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                / 60
        };
        let into_minute = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis()
            % 60_000;
        if into_minute > 35_000 {
            tokio::time::sleep(std::time::Duration::from_millis(
                61_000 - into_minute as u64,
            ))
            .await;
        }
        let first_minute = minute();
        // Selected only now: a wait above with it set would back its reread
        // off past the bound below.
        host.sources.selected.send_replace(Some(("one".into(), 0)));
        // The first edit makes the rows dirty, which is a status change.
        for slug in ["one", "two"] {
            std::fs::write(root.join(slug).join("src/deep/file.txt"), "base\nfirst\n").unwrap();
            let output = std::process::Command::new("git")
                .args(["status", "--short"])
                .current_dir(root.join(slug))
                .output()
                .unwrap();
            assert!(output.status.success());
        }
        // Counted since the fork point, so the commit's line is in them.
        tokio::time::timeout(
            std::time::Duration::from_secs(20),
            updates.wait_for(|snapshot| {
                added(snapshot, "one") == Some(2) && added(snapshot, "two") == Some(2)
            }),
        )
        .await
        .expect("the first edit never showed")
        .unwrap();
        // The line counts can show before the dirty status they follow: a
        // diff read for the commit can already see the edit. A status read
        // that arrived later (the rolling backstop's, say) would change the
        // unselected row's facts and read its diff again after the second
        // edit, so wait for both statuses too.
        let dirty = |slug: &str| {
            host.sources.git.snapshot().data().is_some_and(|rows| {
                rows.iter().any(|row| {
                    wt_core::worktree_target_key(&row.worktree.target) == slug
                        && row
                            .status
                            .as_ref()
                            .is_some_and(|status| status.tracked_changes > 0)
                })
            })
        };
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
        while !(dirty("one") && dirty("two")) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the first edit's status never showed"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        // Let the reads the first edit caused finish.
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        assert_eq!(added(&host.sources.board.snapshot(), "two"), Some(2));
        // Still one changed file: only the line counts move.
        for slug in ["one", "two"] {
            std::fs::write(
                root.join(slug).join("src/deep/file.txt"),
                "base\nfirst\nsecond\nthird\n",
            )
            .unwrap();
        }
        // The unselected row as it stood in the very snapshot that first
        // showed the selected one: a later look could meet its own reread.
        let mut other_then = None;
        tokio::time::timeout(
            crate::host_service::tests::SELECTED_BOUND,
            updates.wait_for(|snapshot| {
                let shown = added(snapshot, "one") == Some(4);
                if shown {
                    other_then = added(snapshot, "two");
                }
                shown
            }),
        )
        .await
        .expect("the selected row's line counts did not follow the second edit")
        .unwrap();
        // The unselected row waits for the shared minute, unless a slow
        // machine took the test past its boundary.
        if minute() == first_minute {
            assert_eq!(
                other_then,
                Some(2),
                "the unselected row's line counts moved before the shared minute"
            );
        }
        scope
            .shutdown(std::time::Duration::from_secs(5))
            .await
            .unwrap();
        fixture.close().await.unwrap();
    }

    /// The selected row's reread period plus room for one status and one
    /// diff stat read on a loaded machine.
    const SELECTED_BOUND: std::time::Duration = std::time::Duration::from_secs(15);

    #[tokio::test]
    async fn folding_durable_metadata_returns_accepted_on_the_local_clock() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let action = UiAction::FoldSection {
            key: "test-section".into(),
            folded: true,
        };
        assert!(wt_app_core::host_routing::controller_owned(&action));
        let board = Board::default();
        let effect = action.effect(&board);
        let result = crate::controller_actions::execute(&fixture.ctx, action, Some(&board), None)
            .await
            .unwrap();
        let reply = complete_local(&effect, result);
        let Some(ReplyOutcome::Accepted(stamp)) = reply.outcome else {
            panic!("successful fold must not become unconfirmed")
        };
        assert!(stamp.local_instant().is_some());
        assert!(
            fixture
                .ctx
                .database
                .call(|store| Ok(store.is_section_folded("test-section")?))
                .await
                .unwrap()
        );
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn waits_for_the_shared_github_leaf_to_cover_the_selected_branch() {
        let scope = TaskScope::new();
        let (source, publisher) = leaf_channel(
            &scope,
            SourceSpec {
                name: "github-action-wait-test",
                domain: Domain::Github,
                persistence: Persistence::Never("test fixture"),
                policy: RefreshPolicy::default(),
            },
        );
        let wait = tokio::spawn(wait_for_confirmed_github(
            source,
            Some("feature/one".into()),
            std::time::Duration::from_secs(1),
            CancellationToken::new(),
        ));
        tokio::task::yield_now().await;
        let mut data = wt_github::GithubData::default();
        data.covered_branches.insert("feature/one".into());
        publisher.publish_live(data, Stamp::now());

        let confirmed = wait.await.unwrap().expect("shared leaf should confirm");
        assert!(matches!(
            confirmed.covered_pr("feature/one"),
            wt_github::CoveredPr::Absent
        ));
    }
}
