//! Fleet projection combines independent snapshots of the same host service.
use crate::{host_service::HostService, remote_host::RemoteHost};
use std::sync::Arc;
use wt_app_core::feeds::FailureClock;
use wt_app_core::{
    context::AppContext,
    host_protocol::{HostSnapshot, HostState},
};
use wt_core::Domain;
use wt_runtime::{
    DomainMap, SourceHandle, SourceSnapshot, SourceState, TaskScope, derived_channel, merge_domains,
};
use wt_sources::local_source::Metadata;
use wt_tui::{Board, HostChoice};

pub struct Fleet {
    pub board: SourceHandle<Board>,
    pub local: Arc<HostService>,
    pub remotes: Vec<RemoteHost>,
}

pub fn start(scope: &TaskScope, context: &AppContext, local: Arc<HostService>) -> Fleet {
    let remotes = context
        .config
        .remotes
        .iter()
        .map(|remote| RemoteHost::start(scope, context, remote.clone()))
        .collect::<Vec<_>>();
    let (board, mut publisher) = derived_channel(scope, "fleet");
    let (changed, mut changes) = tokio::sync::mpsc::channel(1);
    for remote in &remotes {
        let mut updates = remote.snapshot.subscribe();
        let mut managed = remote.managed.clone();
        let changed = changed.clone();
        let cancelled = scope.token();
        scope.spawn(async move {
            loop {
                tokio::select! {
                    _ = cancelled.cancelled() => break,
                    next = updates.changed() => {
                        if next.is_err() { break; }
                        updates.borrow_and_update();
                        let _ = changed.try_send(());
                    }
                    next = managed.changed() => {
                        if next.is_err() { break; }
                        managed.borrow_and_update();
                        let _ = changed.try_send(());
                    }
                }
            }
        });
    }
    let owned_local = local.clone();
    let owned_remotes = remotes.clone();
    let config = context.config.clone();
    let cancelled = scope.token();
    scope.spawn(async move {
        let mut updates = owned_local.sources.board.subscribe();
        let mut metadata = owned_local.sources.metadata.subscribe();
        updates.mark_changed(); metadata.mark_changed();
        let mut failures = FailureClock::default();
        loop {
            tokio::select! {
                biased;
                _ = cancelled.cancelled() => break,
                refresh = publisher.requested() => {
                    if refresh.is_none() { break; }
                    owned_local.sources.board.forward(&publisher.take_demand());
                    // A remote host takes only whole refreshes; it rereads
                    // its own sources and sends the board back.
                    for remote in &owned_remotes { remote.refresh(); }
                    continue;
                }
                update = updates.changed() => { if update.is_err() { break; } updates.borrow_and_update(); }
                update = metadata.changed() => { if update.is_err() { break; } metadata.borrow_and_update(); }
                _ = changes.recv(), if !owned_remotes.is_empty() => {}
            }
            let snapshots = owned_remotes.iter().map(|remote| (&remote.endpoint, remote.snapshot.snapshot(), remote.managed.borrow().clone())).collect::<Vec<_>>();
            let snapshot = compose(&mut failures, &config, updates.borrow().clone(), metadata.borrow().clone(), &snapshots);
            publisher.publish_if_changed(snapshot);
        }
    });
    Fleet {
        board,
        local,
        remotes,
    }
}

/// One remote's latest snapshot and, for a managed remote, its provisioning report.
type ComposedHost<'a> = (
    &'a wt_config::RemoteConfig,
    SourceSnapshot<HostSnapshot>,
    Option<Arc<wt_ops::managed::ManagedStatus>>,
);

/// What the controller stores of a remote row's placement.
const REMOTE_LAYOUT: [&str; 6] = [
    "section",
    "order",
    "creationAfter",
    "creationSlot",
    "creationAs",
    "unitIdentity",
];

/// The fleet board carries the local board's provenance; each remote's
/// provenance goes to `Board.host_domains`, keyed by the rows' `host`.
fn compose(
    failures: &mut FailureClock,
    config: &wt_config::Config,
    snapshot: SourceSnapshot<Board>,
    metadata: SourceSnapshot<Metadata>,
    hosts: &[ComposedHost<'_>],
) -> SourceSnapshot<Board> {
    let mut board = snapshot
        .data()
        .map(|board| (**board).clone())
        .unwrap_or_else(|| Board {
            name: config.repo_id.clone(),
            ..Board::default()
        });
    board.hosts = vec![HostChoice {
        id: None,
        label: "This machine".into(),
        sign_in_needed: Vec::new(),
    }];
    let mut state = metadata
        .data()
        .map(|m| (**m).clone())
        .unwrap_or_else(|| serde_json::json!({"slugs": {}}));
    if !state.is_object() {
        state = serde_json::json!({"slugs": {}});
    }
    if !state["slugs"].is_object() {
        state["slugs"] = serde_json::json!({});
    }
    // A remote row's placement outlives the host listing it. A row created
    // after it is still drawn by where it was.
    let placements = state["remoteLayouts"].as_object().cloned();
    for (key, layout) in placements.into_iter().flatten() {
        if !state["slugs"][&key].is_object() {
            let mut entry = serde_json::json!({});
            for field in REMOTE_LAYOUT {
                if let Some(value) = layout.get(field) {
                    entry[field] = value.clone();
                }
            }
            state["slugs"][&key] = entry;
        }
    }
    board.attention_seen_ms = state["attentionSeenTs"].as_u64().unwrap_or_default();
    for (endpoint, source, managed) in hosts {
        let host = endpoint.key();
        let label = wt_core::sanitize_terminal_text(&endpoint.label);
        if let Some(status) = managed {
            for line in wt_ops::managed::notices(&status.report) {
                let text = wt_core::sanitize_terminal_text(&line);
                board.activity.push(wt_tui::ActivityLine {
                    id: None,
                    at_ms: status.at_ms,
                    level: "WARN".into(),
                    channel: "attention".into(),
                    source: label.clone(),
                    text: text.clone(),
                    event: None,
                    folded: 0,
                });
                board.attention.push(wt_tui::AttentionLine::from_text(
                    status.at_ms,
                    label.clone(),
                    "WARN",
                    text,
                ));
            }
        }
        board.hosts.push(HostChoice {
            id: Some(host.clone()),
            label: label.clone(),
            sign_in_needed: managed
                .as_ref()
                .map(|status| {
                    status
                        .report
                        .sign_ins()
                        .iter()
                        .map(|provider| provider.label().to_owned())
                        .collect()
                })
                .unwrap_or_default(),
        });
        let restored = source.is_restored();
        // Restored data skipped the stream's validation; never show a cache
        // that no longer has valid row identities.
        let data = source
            .data()
            .filter(|data| !restored || data.validate().is_ok());
        let error = match source.state() {
            SourceState::Failed(error) => Some(error.to_string()),
            _ => data.and_then(|s| match &s.state {
                HostState::Failed(error) => Some(error.clone()),
                _ => None,
            }),
        };
        // Rows from a cache or a lost connection are last known state: their
        // sessions are not known to be live.
        let current = error.is_none() && !restored;
        if let Some(domains) = host_domains(source, data) {
            board.host_domains.insert(host.clone(), domains);
        }
        if let Some(error) = &error {
            board
                .host_errors
                .insert(host.clone(), wt_core::sanitize_terminal_text(error));
        } else if data.is_none_or(|data| data.board.is_none()) {
            board
                .host_errors
                .insert(host.clone(), "background inventory is still loading".into());
        }
        if let Some(data) = data {
            for mut row in data.board.iter().flat_map(|b| &b.rows).cloned() {
                let local_key = row.key.clone();
                row.key = wt_core::remote_worktree_ledger_key(&host, &local_key);
                row.host = Some(host.clone());
                // The host gives its rows IDs from its own store; IDs on
                // this board name this controller's worktrees only, so a
                // remote row carries its host's ID qualified by that host.
                row.hosted_id = row
                    .id
                    .take()
                    .map(|id| wt_core::HostedWorktreeId::new(id, label.clone()));
                row.badge = format!("▣ {label} {}", row.badge);
                row.details.insert(0, format!("Host: {label}"));
                if let Some(error) = &error {
                    row.details.insert(
                        1,
                        format!("Unavailable: {}", wt_core::sanitize_terminal_text(error)),
                    );
                    row.needs_attention = true;
                }
                if !current {
                    row.live_sessions.clear();
                    for session in &mut row.sessions {
                        session.live = false;
                        session.state = "unknown".into();
                    }
                }
                // Layout belongs to this controller; facts belong to the host.
                let layout = state["remoteLayouts"][&row.key].as_object().cloned();
                let entry = &mut state["slugs"][&row.key];
                if !entry.is_object() {
                    *entry = serde_json::json!({});
                }
                if let Some(layout) = layout {
                    for field in REMOTE_LAYOUT {
                        if let Some(value) = layout.get(field) {
                            entry[field] = value.clone();
                        }
                    }
                }
                if let Some(layout) = data.layout.get(&local_key) {
                    entry["baseBranch"] = serde_json::json!(layout.base_branch);
                    entry["work"] = serde_json::json!(layout.work);
                }
                // Preserve pre-rewrite controller pins until an explicit edit.
                if let Some(title) = entry["manualTitle"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                {
                    row.title = wt_core::sanitize_terminal_text(title);
                    row.title_source = wt_tui::TitleSource::User;
                }
                for value in [
                    &mut row.title,
                    &mut row.slug,
                    &mut row.branch,
                    &mut row.path,
                    &mut row.badge,
                ] {
                    *value = wt_core::sanitize_terminal_text(value);
                }
                for detail in &mut row.details {
                    *detail = wt_core::sanitize_terminal_text(detail);
                }
                for log in &mut row.logs {
                    log.title = wt_core::sanitize_terminal_text(&log.title);
                    for line in &mut log.lines {
                        *line = wt_core::sanitize_terminal_text(line);
                    }
                }
                for session in &mut row.sessions {
                    for value in [&mut session.name, &mut session.harness, &mut session.state] {
                        *value = wt_core::sanitize_terminal_text(value);
                    }
                    for line in &mut session.output {
                        *line = wt_core::sanitize_terminal_text(line);
                    }
                }
                for slot in &mut row.live_sessions {
                    slot.harness = wt_core::sanitize_terminal_text(&slot.harness);
                    slot.state = wt_core::sanitize_terminal_text(&slot.state);
                }
                // What the row waits for is stored, evaluated and delivered
                // on its host; this board only draws it.
                for watch in &mut row.watches {
                    watch.id = wt_core::sanitize_terminal_text(&watch.id);
                    watch.by = wt_core::sanitize_terminal_text(&watch.by);
                    for cond in &mut watch.conditions {
                        for value in [&mut cond.key, &mut cond.text, &mut cond.label] {
                            *value = wt_core::sanitize_terminal_text(value);
                        }
                        for value in [&mut cond.reason, &mut cond.due_in].into_iter().flatten() {
                            *value = wt_core::sanitize_terminal_text(value);
                        }
                    }
                }
                for value in row
                    .watches
                    .iter_mut()
                    .filter_map(|watch| watch.headline.as_mut())
                    .chain(row.created_at.as_mut())
                {
                    *value = wt_core::sanitize_terminal_text(value);
                }
                row.owes.iter_mut().for_each(sanitize_owed);
                if let Some(run) = &mut row.action_facts.active_run {
                    run.action_name = wt_core::sanitize_terminal_text(&run.action_name);
                }
                if let Some(pr) = &mut row.pr {
                    if let Some(why) = &mut pr.queue_removal {
                        *why = wt_core::sanitize_terminal_text(why);
                    }
                    for reviewer in &mut pr.suggested_reviewers {
                        reviewer.login = wt_core::sanitize_terminal_text(&reviewer.login);
                    }
                }
                board.rows.push(row);
            }
            if let Some(remote) = &data.board {
                // The host's rows are listed with its own action catalog and
                // palette state, which its menus are built from here.
                board
                    .host_display
                    .insert(host.clone(), sanitize_display(remote.display.clone()));
                board
                    .host_actions
                    .insert(host.clone(), sanitize_actions(remote.actions.clone()));
                if let Some(pool) = &remote.reviewers {
                    board
                        .host_reviewers
                        .insert(host.clone(), sanitize_reviewers(pool.clone()));
                }
                // Which sessions and terminals run is only known of a host
                // that is connected now. Their absence here is what makes
                // its rows' menus say so instead of listing none.
                if current {
                    list_sessions(&mut board, &host, remote);
                }
                for mut review in remote.review_requests.clone() {
                    review.host = Some(host.clone());
                    for value in [&mut review.title, &mut review.author] {
                        *value = wt_core::sanitize_terminal_text(value);
                    }
                    review.title = format!("{label} · {}", review.title);
                    review.details.insert(0, format!("Host: {label}"));
                    for line in &mut review.details {
                        *line = wt_core::sanitize_terminal_text(line);
                    }
                    if let Some(error) = &error {
                        review.details.insert(
                            0,
                            format!("Unavailable: {}", wt_core::sanitize_terminal_text(error)),
                        );
                    }
                    board.review_requests.push(review);
                }
                if !remote.perf.is_empty() {
                    board.perf.push(format!("Host: {label}"));
                    board.perf.extend(
                        remote
                            .perf
                            .iter()
                            .map(|line| wt_core::sanitize_terminal_text(line)),
                    );
                }
                for mut row in remote.removed_history.rows.clone() {
                    row.key = wt_core::remote_worktree_ledger_key(&host, &row.key);
                    row.host = Some(host.clone());
                    row.hosted_id = row
                        .id
                        .take()
                        .map(|id| wt_core::HostedWorktreeId::new(id, label.clone()));
                    for value in [
                        &mut row.slug,
                        &mut row.title,
                        &mut row.branch,
                        &mut row.removed_at,
                    ] {
                        *value = wt_core::sanitize_terminal_text(value);
                    }
                    for line in &mut row.details {
                        *line = wt_core::sanitize_terminal_text(line);
                    }
                    row.owes.iter_mut().for_each(sanitize_owed);
                    for value in [
                        &mut row.work_state,
                        &mut row.blocked_on,
                        &mut row.git_state,
                        &mut row.pr_state,
                        &mut row.issue_status,
                    ]
                    .into_iter()
                    .flatten()
                    {
                        *value = wt_core::sanitize_terminal_text(value);
                    }
                    if let Some(error) = &error {
                        row.details.insert(
                            0,
                            format!("Unavailable: {}", wt_core::sanitize_terminal_text(error)),
                        );
                    }
                    board.removed_history.rows.push(row);
                }
                // A row's history comes from the host that owns the row,
                // under that row's own key. The same slug on another host
                // is another worktree.
                for (key, events) in &remote.row_history {
                    let mut events = events.clone();
                    for event in &mut events {
                        wt_app_core::worktree_history::sanitize(&mut event.event);
                    }
                    board
                        .row_history
                        .insert(wt_core::remote_worktree_ledger_key(&host, key), events);
                }
                board
                    .activity
                    .extend(remote.activity.iter().cloned().map(|mut line| {
                        line.source =
                            format!("{label}: {}", wt_core::sanitize_terminal_text(&line.source));
                        line.text = wt_core::sanitize_terminal_text(&line.text);
                        line.id = None;
                        line
                    }));
                board
                    .attention
                    .extend(remote.attention.iter().cloned().map(|mut line| {
                        line.source =
                            format!("{label}: {}", wt_core::sanitize_terminal_text(&line.source));
                        line.text = wt_core::sanitize_terminal_text(&line.text);
                        line.id = None;
                        line
                    }));
                // Usage describes the account, which the local header already shows.
                for (slot, logs) in &remote.slot_logs {
                    let mut logs = logs.clone();
                    for log in &mut logs {
                        log.title = wt_core::sanitize_terminal_text(&log.title);
                        for line in &mut log.lines {
                            *line = wt_core::sanitize_terminal_text(line);
                        }
                    }
                    board
                        .slot_logs
                        .insert(wt_core::remote_worktree_ledger_key(&host, slot), logs);
                }
                if current {
                    for (slot, statuses) in &remote.live_slots {
                        board.live_slots.insert(
                            wt_core::remote_worktree_ledger_key(&host, slot),
                            statuses.clone(),
                        );
                    }
                }
                for (slot, sessions) in &remote.slot_sessions {
                    let mut sessions = sessions.clone();
                    for session in &mut sessions {
                        session.name = wt_core::sanitize_terminal_text(&session.name);
                        session.harness = wt_core::sanitize_terminal_text(&session.harness);
                        session.state = if current {
                            wt_core::sanitize_terminal_text(&session.state)
                        } else {
                            "unknown".into()
                        };
                        session.live &= current;
                        for line in &mut session.output {
                            *line = wt_core::sanitize_terminal_text(line);
                        }
                    }
                    board
                        .slot_sessions
                        .insert(wt_core::remote_worktree_ledger_key(&host, slot), sessions);
                }
            }
        }
        if let Some(error) = error {
            let text = wt_core::sanitize_terminal_text(&error);
            let at_ms = failures.at("attention", &label, &text);
            board.activity.push(wt_tui::ActivityLine {
                id: None,
                at_ms,
                level: "ERROR".into(),
                channel: "attention".into(),
                source: label.clone(),
                text: text.clone(),
                event: None,
                folded: 0,
            });
            board.attention.push(wt_tui::AttentionLine::from_text(
                at_ms,
                label.clone(),
                "ERROR",
                text,
            ));
        }
    }
    failures.sweep();
    board.removed_history.rows.sort_by(|a, b| {
        b.removed_at
            .cmp(&a.removed_at)
            .then_with(|| a.key.cmp(&b.key))
    });
    wt_sources::board_layout::prepare(&mut board, &state, &config.branch.base);
    wt_app_core::feeds::bound_feeds(&mut board);
    snapshot.derive(Some(Arc::new(board)))
}

/// What a remote row owes is derived on its host; this board only draws it.
/// Another host's action catalog is drawn here. An id that sanitizing
/// changes no longer names an action on that host, whose commit check then
/// refuses it.
fn sanitize_display(mut display: wt_tui::DisplayPolicy) -> wt_tui::DisplayPolicy {
    let actions = &mut display.actions;
    for entry in actions
        .row
        .iter_mut()
        .chain(&mut actions.manager)
        .chain(&mut actions.slot)
    {
        for value in [&mut entry.id, &mut entry.name]
            .into_iter()
            .chain(&mut entry.group)
            .chain(&mut entry.key)
            .chain(&mut entry.arg_prompt)
        {
            *value = wt_core::sanitize_terminal_text(value);
        }
    }
    for group in &mut actions.groups_last {
        *group = wt_core::sanitize_terminal_text(group);
    }
    display.primary_harness = wt_core::sanitize_terminal_text(&display.primary_harness);
    display
}

/// A host's session pickers and terminals, listed under the keys its rows
/// have on this board, so their menus are built here as a local row's are.
/// Each choice names its row by that key and is routed back by it. Identity
/// fields return to the host unchanged; only what is drawn is cleaned.
fn list_sessions(board: &mut Board, host: &str, remote: &Board) {
    for (key, entries) in &remote.session_menus {
        // Only a worktree's picker is keyed by its row. The slot pickers
        // (manager, main clone) are this machine's own.
        if !remote.rows.iter().any(|row| row.key == *key) {
            continue;
        }
        let listed = wt_core::remote_worktree_ledger_key(host, key);
        let entries = entries
            .iter()
            .filter(|entry| entry.selection.key.as_deref() == Some(key.as_str()))
            .cloned()
            .map(|mut entry| {
                entry.selection.key = Some(listed.clone());
                entry.display_name = wt_core::sanitize_terminal_text(&entry.display_name);
                if let Some(state) = &mut entry.state {
                    *state = wt_core::sanitize_terminal_text(state);
                }
                entry
            })
            .collect();
        if let Some(harness) = remote.session_harness.get(key) {
            board.session_harness.insert(listed.clone(), *harness);
        }
        if remote.session_full_permissions.contains(key) {
            board.session_full_permissions.insert(listed.clone());
        }
        board.session_menus.insert(listed, entries);
    }
    for (key, terminals) in &remote.terminals {
        if !remote.rows.iter().any(|row| row.key == *key) {
            continue;
        }
        let mut terminals = terminals.clone();
        for terminal in &mut terminals {
            terminal.name = wt_core::sanitize_terminal_text(&terminal.name);
        }
        board
            .terminals
            .insert(wt_core::remote_worktree_ledger_key(host, key), terminals);
    }
}

/// Another host's reviewer pool is drawn here. A login that cleaning
/// changes is not one GitHub knows, and that host refuses it on commit.
fn sanitize_reviewers(mut pool: wt_tui::ReviewerPool) -> wt_tui::ReviewerPool {
    pool.viewer = wt_core::sanitize_terminal_text(&pool.viewer);
    for contributor in &mut pool.contributors {
        contributor.login = wt_core::sanitize_terminal_text(&contributor.login);
    }
    pool
}

/// What another host says about its palettes is drawn here; the argument
/// values themselves go back to that host unchanged.
fn sanitize_actions(mut actions: wt_tui::ActionState) -> wt_tui::ActionState {
    for value in actions.recent_args.values_mut().flatten() {
        value.shown = wt_core::sanitize_terminal_text(&value.shown);
        if let Some(label) = &mut value.label {
            *label = wt_core::sanitize_terminal_text(label);
        }
    }
    for run in actions.runs.values_mut() {
        run.action_name = wt_core::sanitize_terminal_text(&run.action_name);
    }
    for reason in actions.slots_blocked.values_mut() {
        *reason = wt_core::sanitize_terminal_text(reason);
    }
    actions
}

fn sanitize_owed(item: &mut wt_tui::OwedView) {
    // The text keeps its lines: the pane draws them as written.
    item.what = wt_core::sanitize_terminal_lines(&item.what);
    for value in [&mut item.headline, &mut item.when] {
        *value = wt_core::sanitize_terminal_text(value);
    }
    for value in [
        &mut item.id,
        &mut item.due_at,
        &mut item.not_before_in,
        &mut item.due_in,
        &mut item.by,
    ]
    .into_iter()
    .flatten()
    {
        *value = wt_core::sanitize_terminal_text(value);
    }
    for cond in &mut item.conditions {
        for value in [&mut cond.key, &mut cond.text, &mut cond.label] {
            *value = wt_core::sanitize_terminal_text(value);
        }
        for value in [&mut cond.reason, &mut cond.due_in].into_iter().flatten() {
            *value = wt_core::sanitize_terminal_text(value);
        }
    }
}

/// A remote's per-domain provenance: the host's own board domains plus this
/// controller's connection lane (`Domain::Host`). While the lane is not live
/// and connected (restored cache, or a lost connection), every domain reads
/// as the lane does, so nothing shown from it counts as current there.
fn host_domains(
    source: &SourceSnapshot<HostSnapshot>,
    data: Option<&Arc<HostSnapshot>>,
) -> Option<DomainMap> {
    let lane = source.domains();
    let mut domains = data.map(|data| data.domains.clone()).unwrap_or_default();
    if let Some(meta) = lane.get(&Domain::Host)
        && !(meta.is_live() && !matches!(meta.state(), SourceState::Failed(_)))
    {
        let remote = domains.keys().copied().collect::<Vec<_>>();
        for domain in remote {
            merge_domains(&mut domains, &DomainMap::from([(domain, meta.clone())]));
        }
    }
    merge_domains(&mut domains, lane);
    (!domains.is_empty()).then_some(domains)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn ready<T>(data: T) -> SourceSnapshot<T> {
        SourceSnapshot::test_live(Some(data), SourceState::Ready, Domain::Metadata)
    }
    fn host(data: HostSnapshot) -> SourceSnapshot<HostSnapshot> {
        SourceSnapshot::test_live(Some(data), SourceState::Ready, Domain::Host)
    }
    #[tokio::test]
    async fn remote_layout_uses_controller_section_and_preserves_worker_title() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let endpoint = wt_config::RemoteConfig {
            host: "builder".into(),
            ..Default::default()
        };
        let key = wt_core::remote_worktree_ledger_key(&endpoint.key(), "one");
        let metadata = ready(serde_json::json!({
            "slugs": {"local": {"section": "Review", "order": 1}},
            "remoteLayouts": { &key: { "section": "Review", "order": 9 } },
            "sectionsOrder": ["Review"]
        }));
        let mut local_work =
            wt_core::WorkStatusRecord::new(wt_core::WorkState::Ready, "2026-10-09T00:00:00Z");
        local_work.risk = Some(wt_core::WorkRisk::High);
        let mut remote_work =
            wt_core::WorkStatusRecord::new(wt_core::WorkState::NeedsHuman, "2026-10-09T00:00:00Z");
        remote_work.blocked_on = Some("waiting for review".into());
        let source = host(HostSnapshot {
            board: Some(Board {
                rows: vec![wt_tui::BoardRow {
                    key: "one".into(),
                    slug: "one".into(),
                    title: "Worker title".into(),
                    branch: "branch".into(),
                    work: Some(wt_tui::WorkPresentation {
                        record: Some(remote_work),
                        effective_state: Some(wt_core::WorkState::NeedsHuman),
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            state: HostState::Ready,
            domains: Default::default(),
            layout: Default::default(),
        });
        let local_work = wt_tui::BoardRow {
            key: "local".into(),
            slug: "local".into(),
            title: "Local work".into(),
            work: Some(wt_tui::WorkPresentation {
                record: Some(local_work),
                effective_state: Some(wt_core::WorkState::Ready),
                ..Default::default()
            }),
            ..Default::default()
        };
        let result = compose(
            &mut FailureClock::default(),
            &fixture.ctx.config,
            ready(Board {
                rows: vec![local_work],
                ..Default::default()
            }),
            metadata,
            &[(&endpoint, source, None)],
        );
        let board = result.data().cloned().unwrap();
        assert_eq!(
            board
                .rows
                .iter()
                .find(|row| row.slug == "one")
                .unwrap()
                .title,
            "Worker title"
        );
        let review = board
            .sections
            .iter()
            .find(|section| section.key == "Review")
            .unwrap();
        assert_eq!(review.rows.len(), 2);
        fixture.close().await.unwrap();
    }
    #[tokio::test]
    async fn a_remote_rows_history_stays_with_that_hosts_row() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let endpoint = wt_config::RemoteConfig {
            host: "builder".into(),
            ..Default::default()
        };
        let mut row = wt_tui::BoardRow {
            key: "one".into(),
            slug: "one".into(),
            branch: "feature/one".into(),
            ..Default::default()
        };
        row.watches = vec![wt_tui::WatchView {
            id: "abc234".into(),
            by: "one".into(),
            conditions: vec![wt_tui::WatchConditionView {
                key: "check:probe".into(),
                text: "check probe".into(),
                state: wt_tui::WatchTruth::Unknown,
                reason: Some("exited 2: \u{1b}[31mboom".into()),
                at_ms: None,
                due_in: None,
                label: "check [31mprobe".into(),
            }],
            actions: vec![wt_tui::WatchActionKind::Wake],
            headline: Some("run \u{1b}[31mit".into()),
            met: false,
            held: false,
        }];
        let mut owed = wt_tui::OwedView::new(
            wt_core::OwedKind::Step,
            wt_core::OwedState::Due,
            "confirm \u{1b}[31mthe logs",
        );
        owed.id = Some("abc234".into());
        owed.when = "due since \u{1b}[31m11:36".into();
        row.owes = vec![owed];
        row.owed_phase = Some(wt_core::OwedPhase::Due);
        let message = |text: &str| wt_core::WorktreeEvent {
            at_ms: 1,
            event: wt_core::WorktreeEventKind::Message {
                from: None,
                text: text.into(),
                delivered: None,
            },
        };
        let board = |text: &str| Board {
            rows: vec![row.clone()],
            row_history: [("one".to_owned(), vec![message(text)])].into(),
            ..Default::default()
        };
        let source = host(HostSnapshot {
            board: Some(board("from the \u{1b}[31mbuilder")),
            state: HostState::Ready,
            domains: Default::default(),
            layout: Default::default(),
        });
        let result = compose(
            &mut FailureClock::default(),
            &fixture.ctx.config,
            ready(board("local")),
            ready(serde_json::json!({"slugs": {}})),
            &[(&endpoint, source, None)],
        );
        let composed = result.data().cloned().unwrap();
        let remote_key = wt_core::remote_worktree_ledger_key(&endpoint.key(), "one");
        assert_eq!(composed.row_history.len(), 2);
        assert_eq!(composed.row_history["one"], [message("local")]);
        let remote = &composed.row_history[&remote_key];
        assert!(
            matches!(
                &remote[0].event,
                wt_core::WorktreeEventKind::Message { text, .. }
                    if text.contains("builder") && !text.contains('\u{1b}')
            ),
            "{remote:?}"
        );
        // The remote row keeps what it waits for, cleaned like its history.
        let remote_row = composed
            .rows
            .iter()
            .find(|row| row.key == remote_key)
            .unwrap();
        let [watch] = remote_row.watches.as_slice() else {
            panic!("{:?}", remote_row.watches)
        };
        assert_eq!(watch.headline.as_deref(), Some("run it"));
        assert_eq!(
            watch.conditions[0].reason.as_deref(),
            Some("exited 2: boom")
        );
        assert_eq!(watch.conditions[0].state, wt_tui::WatchTruth::Unknown);
        // And what it owes, with where it stands.
        let [owed] = remote_row.owes.as_slice() else {
            panic!("{:?}", remote_row.owes)
        };
        assert_eq!(
            (
                owed.what.as_str(),
                owed.headline.as_str(),
                owed.when.as_str()
            ),
            ("confirm the logs", "confirm the logs", "due since 11:36")
        );
        assert_eq!(remote_row.owed_phase, Some(wt_core::OwedPhase::Due));
        fixture.close().await.unwrap();
    }
    /// A remote row's session picker, terminal stop and reviewer picker are
    /// built on this board, from what its own host listed.
    #[tokio::test]
    async fn a_connected_hosts_sessions_terminals_and_reviewers_are_listed_under_its_rows() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let endpoint = wt_config::RemoteConfig {
            host: "builder".into(),
            label: "Builder".into(),
            ..Default::default()
        };
        let host_key = endpoint.key();
        let selection = |key: Option<&str>, target| wt_tui::SessionSelection {
            key: key.map(str::to_owned),
            target,
            harness: wt_core::HarnessId::Codex,
            session_id: Some("exact".into()),
            live_slot: Some(wt_tui::LiveSessionIdentity {
                id: "$1".into(),
                created_at: 5,
            }),
            managed_name: None,
            mode: wt_tui::SessionMode::Resume,
            live: true,
            seen_live: None,
        };
        let entry = |key: Option<&str>, target| wt_tui::SessionMenuEntry {
            slot: true,
            selection: selection(key, target),
            display_name: "pri\u{1b}[31mmary".into(),
            state: Some("work\u{1b}[31ming".into()),
            is_live: true,
            last_active_ms: None,
            attached: false,
            live_status: false,
            session_state: None,
        };
        let harness = wt_tui::SessionTarget::Harness;
        let manager = wt_tui::SessionTarget::Manager;
        let mut remote = Board {
            rows: vec![wt_tui::BoardRow {
                key: "one".into(),
                slug: "one".into(),
                branch: "feature/one".into(),
                ..Default::default()
            }],
            session_menus: [
                ("one".to_owned(), vec![entry(Some("one"), harness)]),
                // That host's manager slot is not a row of this board.
                (
                    wt_tui::session_menu_key(None, manager),
                    vec![entry(None, manager)],
                ),
            ]
            .into(),
            session_harness: [
                ("one".to_owned(), wt_core::HarnessId::Codex),
                (
                    wt_tui::session_menu_key(None, manager),
                    wt_core::HarnessId::Pi,
                ),
            ]
            .into(),
            session_full_permissions: ["one".to_owned(), wt_tui::session_menu_key(None, manager)]
                .into(),
            terminals: [(
                "one".to_owned(),
                vec![wt_tui::TerminalSlotView {
                    target: wt_tui::SessionTarget::Shell,
                    name: "one-\u{1b}[31mshell".into(),
                    id: "$7".into(),
                    created_at: 42,
                    retained: true,
                }],
            )]
            .into(),
            reviewers: Some(wt_tui::ReviewerPool {
                viewer: "me".into(),
                contributors: vec![wt_tui::ContributorView {
                    login: "a\u{1b}[31mna".into(),
                    contributions: 3,
                }],
                fetched_at_ms: 9,
            }),
            ..Default::default()
        };
        // The palette offers the harnesses that host shows.
        remote.display.harnesses = vec![wt_core::HarnessId::Claude, wt_core::HarnessId::Codex];
        let snapshot = |board: &Board| HostSnapshot {
            board: Some(board.clone()),
            state: HostState::Ready,
            domains: Default::default(),
            layout: Default::default(),
        };
        // This machine's own slot picker shares that host's slot key.
        let local = Board {
            session_menus: [(wt_tui::session_menu_key(None, manager), Vec::new())].into(),
            ..Default::default()
        };
        let metadata = || ready(serde_json::json!({"slugs": {}}));
        let composed = compose(
            &mut FailureClock::default(),
            &fixture.ctx.config,
            ready(local.clone()),
            metadata(),
            &[(&endpoint, host(snapshot(&remote)), None)],
        );
        let board = composed.data().cloned().unwrap();
        let listed = wt_core::remote_worktree_ledger_key(&host_key, "one");
        assert_eq!(board.rows[0].key, listed);
        let entries = &board.session_menus[&listed];
        assert_eq!(entries.len(), 1);
        // The choice names the row as this board does, so its commit is
        // routed to that host; what the host must match is untouched.
        assert_eq!(entries[0].selection.key.as_deref(), Some(listed.as_str()));
        assert_eq!(entries[0].selection.live_slot.as_ref().unwrap().id, "$1");
        assert_eq!(entries[0].selection.session_id.as_deref(), Some("exact"));
        assert_eq!(entries[0].display_name, "primary");
        assert_eq!(entries[0].state.as_deref(), Some("working"));
        assert!(
            board.session_menus[&wt_tui::session_menu_key(None, manager)].is_empty(),
            "another host's slot picker replaced this machine's"
        );
        assert_eq!(board.session_menus.len(), 2);
        // The host's harness choice for its row comes with the row's picker;
        // its slot's choice is not this machine's.
        assert_eq!(
            board.session_harness,
            [(listed.clone(), wt_core::HarnessId::Codex)].into()
        );
        assert_eq!(board.session_full_permissions, [listed.clone()].into());
        let terminal = &board.terminals[&listed][0];
        assert_eq!(
            (
                terminal.name.as_str(),
                terminal.id.as_str(),
                terminal.created_at
            ),
            ("one-shell", "$7", 42)
        );
        assert!(terminal.retained);
        assert_eq!(board.host_reviewers[&host_key].contributors[0].login, "ana");
        // The menus the model opens for that row are answered here.
        for action in [
            wt_tui::UiAction::PrepareSessions {
                key: Some(listed.clone()),
                target: harness,
            },
            wt_tui::UiAction::PrepareStopTerminal {
                key: listed.clone(),
                target: wt_tui::SessionTarget::Shell,
            },
        ] {
            assert!(
                matches!(
                    action.menu(&board),
                    wt_tui::Menu::Local(wt_tui::LocalMenu::Modal { .. })
                ),
                "{action:?}"
            );
        }

        // A host that is not connected now says nothing about what runs
        // there: its rows stay, their session menus are not offered.
        for stale in [
            host(snapshot(&remote)).with_state(SourceState::Failed("SSH disconnected".into())),
            SourceSnapshot::test_restored(snapshot(&remote), Domain::Host, 1_000),
        ] {
            let composed = compose(
                &mut FailureClock::default(),
                &fixture.ctx.config,
                ready(local.clone()),
                metadata(),
                &[(&endpoint, stale, None)],
            );
            let board = composed.data().cloned().unwrap();
            assert_eq!(board.rows[0].key, listed);
            assert!(!board.session_menus.contains_key(&listed));
            assert!(!board.terminals.contains_key(&listed));
            assert!(matches!(
                wt_tui::UiAction::PrepareStopTerminal {
                    key: listed.clone(),
                    target: wt_tui::SessionTarget::Shell,
                }
                .menu(&board),
                wt_tui::Menu::Local(wt_tui::LocalMenu::Notice(_) | wt_tui::LocalMenu::NotYet(..))
            ));
        }
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn same_slugs_on_three_hosts_stay_separate_when_one_host_disconnects() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let row = wt_tui::BoardRow {
            key: "one".into(),
            slug: "one".into(),
            title: "Local".into(),
            branch: "feature/one".into(),
            ..Default::default()
        };
        let local = ready(Board {
            rows: vec![row.clone()],
            ..Default::default()
        });
        let metadata = ready(serde_json::json!({"slugs":{}}));
        let first = wt_config::RemoteConfig {
            host: "builder-a".into(),
            label: "A".into(),
            ..Default::default()
        };
        let second = wt_config::RemoteConfig {
            host: "builder-b".into(),
            label: "B".into(),
            ..Default::default()
        };
        let source = host(HostSnapshot {
            board: Some(Board {
                rows: vec![row],
                ..Default::default()
            }),
            state: HostState::Ready,
            domains: Default::default(),
            layout: Default::default(),
        });
        let failed = source
            .clone()
            .with_state(SourceState::Failed("SSH disconnected".into()));
        let result = compose(
            &mut FailureClock::default(),
            &fixture.ctx.config,
            local,
            metadata,
            &[(&first, source, None), (&second, failed, None)],
        );
        let board = result.data().cloned().unwrap();
        assert_eq!(board.rows.len(), 3);
        assert_eq!(
            board
                .rows
                .iter()
                .map(|row| &row.key)
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            3
        );
        assert!(board.rows[2].needs_attention);
        assert_eq!(
            board.host_errors.get(&second.key()).map(String::as_str),
            Some("SSH disconnected")
        );
        assert!(!board.rows[1].needs_attention);
        assert!(
            board.rows[2]
                .details
                .iter()
                .any(|line| line.contains("SSH disconnected"))
        );
        fixture.close().await.unwrap();
    }

    /// An ID on this board is resolved against this controller's store,
    /// which gives IDs only to its local worktrees. A host gives its own rows
    /// IDs from its own store, so a host's `B4` can be another worktree than
    /// the local `B4`: a remote row and its feed lines carry none.
    #[tokio::test]
    async fn a_hosts_own_ids_never_reach_this_board() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let row = wt_tui::BoardRow {
            key: "one".into(),
            slug: "one".into(),
            branch: "feature/one".into(),
            id: wt_core::WorktreeId::parse("B4"),
            ..Default::default()
        };
        let local = ready(Board {
            rows: vec![row.clone()],
            ..Default::default()
        });
        let metadata = ready(serde_json::json!({"slugs":{}}));
        let remote = wt_config::RemoteConfig {
            host: "builder-a".into(),
            label: "A".into(),
            ..Default::default()
        };
        let mut line = wt_tui::AttentionLine::of(1, "one", wt_core::feed::FeedEvent::Removed);
        line.id = wt_core::WorktreeId::parse("B4");
        let source = host(HostSnapshot {
            board: Some(Board {
                rows: vec![row],
                attention: vec![line.clone()],
                activity: vec![wt_tui::ActivityLine {
                    at_ms: 1,
                    level: "INFO".into(),
                    channel: "attention".into(),
                    source: "one".into(),
                    id: wt_core::WorktreeId::parse("B4"),
                    text: line.text.clone(),
                    event: None,
                    folded: 0,
                }],
                removed_history: wt_tui::RemovedHistorySnapshot {
                    rows: vec![wt_tui::RemovedHistoryRow {
                        key: "gone".into(),
                        slug: "gone".into(),
                        id: wt_core::WorktreeId::parse("B5"),
                        ..Default::default()
                    }],
                },
                ..Default::default()
            }),
            state: HostState::Ready,
            domains: Default::default(),
            layout: Default::default(),
        });
        let board = compose(
            &mut FailureClock::default(),
            &fixture.ctx.config,
            local,
            metadata,
            &[(&remote, source, None)],
        )
        .data()
        .cloned()
        .unwrap();
        let numbered: Vec<_> = board
            .rows
            .iter()
            .filter_map(|row| Some((row.id?, row.host.clone())))
            .collect();
        assert_eq!(
            numbered,
            [(wt_core::WorktreeId::parse("B4").unwrap(), None)],
            "only the local row is B4"
        );
        // The host's own ID stays with the row, qualified by its host.
        let hosted = board.rows.iter().find(|row| row.host.is_some()).unwrap();
        assert_eq!(hosted.hosted_id.as_ref().unwrap().to_string(), "B4@A");
        assert_eq!(hosted.name(), "B4@A one");
        let [gone] = board.removed_history.rows.as_slice() else {
            panic!("{:?}", board.removed_history.rows);
        };
        assert_eq!(gone.id, None);
        assert_eq!(gone.name(), "B5@A gone");
        assert!(board.attention.iter().all(|line| line.id.is_none()));
        assert!(board.activity.iter().all(|line| line.id.is_none()));
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn managed_host_needing_sign_in_reaches_attention_before_it_has_rows() {
        use wt_remote::managed::{CheckState, ManagedCheck, ManagedReport, SignIn};
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let endpoint = wt_config::RemoteConfig {
            host: "beast".into(),
            label: "Beast".into(),
            managed: true,
            ..Default::default()
        };
        let status = Arc::new(wt_ops::managed::ManagedStatus {
            report: ManagedReport {
                protocol: 1,
                codex_auth_generation: None,
                checks: vec![
                    ManagedCheck::ok("repository", "cloned"),
                    ManagedCheck::new(
                        "codex-login",
                        CheckState::SignInNeeded,
                        "Codex sign-in needed before agents can start",
                        Some(SignIn::Codex),
                    ),
                ],
            },
            at_ms: 42,
        });
        let empty = host(HostSnapshot {
            board: Some(Board::default()),
            state: HostState::Ready,
            domains: Default::default(),
            layout: Default::default(),
        });
        let result = compose(
            &mut FailureClock::default(),
            &fixture.ctx.config,
            ready(Board::default()),
            ready(serde_json::json!({"slugs": {}})),
            &[(&endpoint, empty, Some(status))],
        );
        let board = result.data().cloned().unwrap();
        let line = board
            .attention
            .iter()
            .find(|line| line.source == "Beast")
            .expect("managed notice");
        assert_eq!(line.at_ms, 42);
        assert!(
            line.text
                .starts_with("Codex sign-in needed before agents can start.")
        );
        assert!(
            !board
                .attention
                .iter()
                .any(|line| line.text.contains("cloned"))
        );
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn restored_remote_reads_as_cached_until_its_stream_is_live() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let endpoint = wt_config::RemoteConfig {
            host: "builder".into(),
            label: "Builder".into(),
            ..Default::default()
        };
        let host = endpoint.key();
        let remote = HostSnapshot {
            board: Some(Board {
                rows: vec![wt_tui::BoardRow {
                    key: "one".into(),
                    slug: "one".into(),
                    branch: "feature/one".into(),
                    live_sessions: vec![wt_tui::LiveSlotView {
                        harness: "Codex".into(),
                        state: "working".into(),
                    }],
                    sessions: vec![wt_tui::SessionView {
                        name: "codex".into(),
                        live: true,
                        state: "working".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }),
            state: HostState::Ready,
            // The worker's own Git lane was live when this was saved.
            domains: SourceSnapshot::test_live(Some(()), SourceState::Ready, Domain::Git)
                .domains()
                .clone(),
            layout: Default::default(),
        };
        let restored = SourceSnapshot::test_restored(remote.clone(), Domain::Host, 1_000);
        let result = compose(
            &mut FailureClock::default(),
            &fixture.ctx.config,
            ready(Board::default()),
            ready(serde_json::json!({"slugs": {}})),
            &[(&endpoint, restored, None)],
        );
        // The fleet snapshot keeps the local board's provenance.
        assert!(!result.is_restored());
        let board = result.data().cloned().unwrap();
        let domains = &board.host_domains[&host];
        for domain in [Domain::Host, Domain::Git] {
            assert_eq!(
                domains[&domain].provenance(),
                wt_runtime::Provenance::Restored { saved_at_ms: 1_000 },
                "{domain:?}"
            );
        }
        let row = &board.rows[0];
        assert_eq!(row.host.as_deref(), Some(host.as_str()));
        // Cached is not unavailable: no failure text, but sessions are unknown.
        assert!(
            !row.details
                .iter()
                .any(|line| line.starts_with("Unavailable:"))
        );
        assert!(!row.needs_attention);
        assert!(!row.sessions[0].live);
        assert!(row.live_sessions.is_empty());
        assert!(board.attention.is_empty());

        // Once the stream delivers, the worker's own provenance shows through.
        let live = SourceSnapshot::test_live(Some(remote), SourceState::Ready, Domain::Host);
        let result = compose(
            &mut FailureClock::default(),
            &fixture.ctx.config,
            ready(Board::default()),
            ready(serde_json::json!({"slugs": {}})),
            &[(&endpoint, live, None)],
        );
        let board = result.data().cloned().unwrap();
        let domains = &board.host_domains[&host];
        assert!(domains[&Domain::Host].is_live());
        assert!(domains[&Domain::Git].is_live());
        assert!(board.rows[0].sessions[0].live);
        assert_eq!(board.rows[0].live_sessions[0].harness, "Codex");
        fixture.close().await.unwrap();
    }
}
