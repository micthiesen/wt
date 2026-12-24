//! Exact session selection and lifecycle operations shared by local UI actions
//! and the remote `_session` host command.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use wt_board::{
    LiveSessionIdentity, SessionMenuEntry, SessionMode, SessionSelection, SessionTarget,
};
use wt_core::HarnessId;
use wt_harness::{HarnessSession, HarnessSpawnRequest};
use wt_platform::lock::FileLock;
use wt_tmux::PaneTarget;

use crate::{
    context::AppContext,
    harness::{AgentTarget, AppHarness, PreparedSession},
};

fn ensure_picker_target(target: SessionTarget) -> Result<()> {
    if !matches!(
        target,
        SessionTarget::Harness
            | SessionTarget::Manager
            | SessionTarget::WtSource
            | SessionTarget::Dotfiles
    ) {
        bail!("session picker is only available for harness targets");
    }
    Ok(())
}

/// Session harnesses the picker and board offer, in `HarnessId::ALL` order.
pub fn visible_harnesses(config: &wt_config::Config) -> Vec<HarnessId> {
    HarnessId::ALL
        .into_iter()
        .filter(|harness| !config.harness.hidden.contains(harness))
        .collect()
}

/// The agent a picker or terminal action names, after the checks every
/// picker applies. Only a local worktree or slot can host a session.
async fn picker_agent(
    context: &AppContext,
    key: Option<&str>,
    target: SessionTarget,
) -> Result<AgentTarget> {
    ensure_picker_target(target)?;
    let agent = resolve_target(context, key, target).await?;
    if agent.remote {
        bail!("session discovery must run on the worktree host");
    }
    Ok(agent)
}

/// The slug whose history a picker discovery refreshes.
pub async fn picker_slug(
    context: &AppContext,
    key: Option<&str>,
    target: SessionTarget,
) -> Result<String> {
    Ok(picker_agent(context, key, target).await?.slug)
}

/// Prepared picker entries for one target, from the discovery snapshot and one
/// tmux inventory. Every host's board builds its pickers from here,
/// so a row means the same thing wherever it is shown.
pub fn picker_entries(
    visible: &[HarnessId],
    agent: &AgentTarget,
    key: Option<String>,
    target: SessionTarget,
    discoveries: &[crate::session_discovery::DiscoveredSession],
    live: &[wt_tmux::SessionInfo],
) -> Vec<SessionMenuEntry> {
    let mut options = Vec::new();
    for harness in HarnessId::ALL {
        if !visible.contains(&harness) {
            continue;
        }
        for entry in discoveries
            .iter()
            .filter(|entry| entry.key.slug == agent.slug && entry.key.harness == harness)
        {
            let slot = live.iter().find(|slot| {
                slot.name == entry.session.tmux_session_name
                    && slot_matches_selection(harness, slot, &entry.session.session_id)
            });
            let mut option = option_for(target, key.clone(), harness, entry.session.clone(), slot);
            option.slot = entry.session.tmux_session_name == session_name(agent, harness);
            options.push(option);
        }
        if harness == HarnessId::Claude {
            let prefix = format!("{}~", agent.slug);
            for slot in live.iter().filter(|slot| {
                slot.name == session_name(agent, harness)
                    || (target == SessionTarget::Harness && slot.name.starts_with(&prefix))
            }) {
                let shown = options.iter().any(|option| {
                    option
                        .selection
                        .live_slot
                        .as_ref()
                        .is_some_and(|identity| identity.id == slot.id)
                });
                if !shown {
                    let mut option = live_slot_option(target, key.clone(), harness, slot);
                    option.slot = slot.name == session_name(agent, harness);
                    option.selection.managed_name = slot
                        .name
                        .strip_prefix(&prefix)
                        .map(str::to_owned)
                        .or_else(|| agent.managed_name.clone());
                    option.display_name = option
                        .selection
                        .managed_name
                        .clone()
                        .unwrap_or_else(|| "primary".into());
                    options.push(option);
                }
            }
        }
        if harness != HarnessId::Claude
            && let Some(slot) = live
                .iter()
                .find(|slot| slot.name == session_name(agent, harness))
            && !options
                .iter()
                .any(|option| option.selection.harness == harness && option.is_live)
        {
            let mut option = live_slot_option(target, key.clone(), harness, slot);
            option.slot = true;
            options.push(option);
        }
    }
    options.sort_by(|left, right| {
        right
            .is_live
            .cmp(&left.is_live)
            .then_with(|| left.selection.harness.cmp(&right.selection.harness))
            .then_with(|| right.last_active_ms.cmp(&left.last_active_ms))
            .then_with(|| left.display_name.cmp(&right.display_name))
    });
    options
}

/// A prepared agent attach with the tmux listing it was decided from, so the
/// caller can retain the attached slot's identity without reading tmux again.
pub(super) struct Attached {
    pub(super) prepared: PreparedSession,
    /// The attached session's tmux id, when the listing holds it.
    pub(super) slot: Option<String>,
    pub(super) live: Vec<wt_tmux::SessionInfo>,
}

/// Resume a live slot with the same identity checks as the session picker.
/// A named Claude slot must retain its name; the harness alone is not enough.
/// `agent` and `live` are the request's own resolution, so the witness the
/// entry carries is checked against the listing it was built from.
pub(super) async fn prepare_live_session(
    context: &AppContext,
    app: &AppHarness,
    agent: &AgentTarget,
    key: Option<String>,
    target: SessionTarget,
    harness: HarnessId,
    live: &[wt_tmux::SessionInfo],
) -> Result<Option<Attached>> {
    ensure_picker_target(target)?;
    if agent.remote {
        bail!("session discovery must run on the worktree host");
    }
    let options = picker_entries(&[harness], agent, key, target, &[], live);
    let selected = options
        .iter()
        .find(|entry| entry.selection.managed_name == agent.managed_name)
        .or_else(|| options.first());
    match selected {
        Some(entry) => prepare_selected(context, app, agent.clone(), &entry.selection, Some(live))
            .await
            .map(Some),
        None => Ok(None),
    }
}

pub(super) fn ensure_harness_selection(target: SessionTarget) -> Result<()> {
    if !matches!(
        target,
        SessionTarget::Harness
            | SessionTarget::Manager
            | SessionTarget::WtSource
            | SessionTarget::Dotfiles
    ) {
        bail!("selected target does not accept a harness session");
    }
    Ok(())
}

/// Prepare the exact selected conversation for terminal handoff. It never
/// replaces a live slot; the caller must first obtain explicit user intent and
/// stop that exact managed session.
pub async fn prepare_session(
    context: &AppContext,
    selection: &SessionSelection,
) -> Result<PreparedSession> {
    ensure_harness_selection(selection.target)?;
    let app = AppHarness::new(context);
    let agent = resolve_target(context, selection.key.as_deref(), selection.target).await?;
    Ok(prepare_selected(context, &app, agent, selection, None)
        .await?
        .prepared)
}

/// Whether `tmux_name` is a Claude slot whose agent pane
/// (`wt_harness::slots::agent_pane`) is dead. Unknown reads as not dead:
/// the slot is then opened as it is.
async fn claude_agent_dead(
    context: &AppContext,
    app: &AppHarness,
    harness: HarnessId,
    tmux_name: &str,
) -> bool {
    harness == HarnessId::Claude
        && app
            .tmux
            .list_panes(tmux_name, &context.cancellation)
            .await
            .ok()
            .and_then(|panes| wt_harness::slots::agent_pane(&panes).map(|pane| pane.dead))
            .unwrap_or(false)
}

/// [`prepare_session`] for a target the caller resolved. `live` is a tmux
/// listing the caller already took for this request; without one, the
/// listing is read here.
pub(super) async fn prepare_selected(
    context: &AppContext,
    app: &AppHarness,
    mut agent: AgentTarget,
    selection: &SessionSelection,
    live: Option<&[wt_tmux::SessionInfo]>,
) -> Result<Attached> {
    ensure_harness_selection(selection.target)?;
    if selection.harness == HarnessId::Claude
        && let Some(managed_name) = selection.managed_name.as_ref()
    {
        agent.managed_name = Some(managed_name.clone());
    }
    if agent.remote {
        bail!("session preparation must run on the worktree host");
    }
    if selection.harness == HarnessId::Claude
        && let Some(name) = selection.managed_name.as_deref()
        && name != "manager"
        && let Some(reason) = wt_harness::validate_session_name(name)
    {
        bail!("invalid Claude session name {name:?}: {reason}");
    }
    let managed_name = selection
        .managed_name
        .as_deref()
        .or(agent.managed_name.as_deref());
    let expected_claude_id = (selection.harness == HarnessId::Claude).then(|| {
        wt_harness::claude_conversation_id(
            &agent.cwd,
            managed_name,
            agent.claude_generation_of(managed_name),
        )
    });
    let wanted_id = selection
        .session_id
        .as_deref()
        .or(expected_claude_id.as_deref());
    let tmux_name = session_name(&agent, selection.harness);
    if selection.live_slot.is_some()
        && !claude_agent_dead(context, app, selection.harness, &tmux_name).await
    {
        if selection.mode != SessionMode::Resume {
            bail!("new session selection must not include a live slot");
        }
        let sessions = match live {
            Some(live) => live.to_vec(),
            None => app.session_inventory(context).await?,
        };
        let live = sessions
            .iter()
            .find(|slot| slot.name == tmux_name)
            .ok_or_else(|| {
                crate::host_errors::stale(
                    "selected live session has ended; reopen the session picker",
                )
            })?;
        validate_live_selection(&agent, selection, live)?;
        return Ok(Attached {
            prepared: app.attach_command(&live.id, &agent.cwd),
            slot: Some(live.id.clone()),
            live: sessions,
        });
    }
    if selection.mode == SessionMode::Resume && wanted_id.is_none() {
        bail!("resume selection is missing its exact session id");
    }
    if selection.mode == SessionMode::New && selection.session_id.is_some() {
        bail!("new session selection must not include an existing session id");
    }

    let live = match live {
        Some(live) => live.to_vec(),
        None => app.session_inventory(context).await?,
    };
    if selection.mode == SessionMode::New
        && let Some(wt_board::Seen(shown)) = &selection.seen_live
    {
        let prefix = format!("{}~", agent.slug);
        let primary = session_name(
            &AgentTarget {
                managed_name: None,
                ..agent.clone()
            },
            selection.harness,
        );
        let unseen = live.iter().find(|slot| {
            let same_harness = slot.name == tmux_name
                || slot.name == primary
                || (selection.harness == HarnessId::Claude
                    && selection.target == SessionTarget::Harness
                    && slot.name.starts_with(&prefix));
            same_harness && !shown.contains(&slot.id)
        });
        if let Some(slot) = unseen {
            return Err(crate::host_errors::stale(format!(
                "{} started since the picker opened",
                slot.name
            )));
        }
    }
    // A new session is the harness's own slot, entered as `F12` enters it:
    // Claude starts its stored conversation, the others their latest one.
    if selection.mode == SessionMode::New && !live.iter().any(|slot| slot.name == tmux_name) {
        // Boxed: the F12 path can come back here to adopt a live slot.
        let attached = Box::pin(super::start_agent_slot(
            context,
            app,
            &agent,
            selection.key.clone(),
            selection.target,
            selection.harness,
            live,
        ))
        .await?;
        super::record_target_harness(context, &agent, selection.harness).await;
        return Ok(attached);
    }
    // A Claude slot whose agent pane is dead (killed, crashed) while a
    // window a person opened in it still runs is started again through
    // `ensure_started`, not opened on its crash screen.
    let agent_dead = claude_agent_dead(context, app, selection.harness, &tmux_name).await;
    if !agent_dead && let Some(live_session) = live.iter().find(|session| session.name == tmux_name)
    {
        let attached = Attached {
            prepared: app.attach_command(&tmux_name, &agent.cwd),
            slot: Some(live_session.id.clone()),
            live: live.clone(),
        };
        if let Some(wanted_id) = wanted_id
            && live_session.harness_session_id.as_deref() == Some(wanted_id)
        {
            return Ok(attached);
        }
        if selection.harness == HarnessId::Claude
            && wanted_id == expected_claude_id.as_deref()
            && selection.mode == SessionMode::Resume
        {
            return Ok(attached);
        }
        bail!(
            "{} is already live with a different or unknown conversation; select that session or stop it explicitly",
            tmux_name
        );
    }

    // Only a resume has a conversation to find; a new session reads no history.
    if selection.mode == SessionMode::Resume {
        let discovered = app
            .service
            .discover(
                selection.harness,
                &agent.discovery_request(wanted_id.map(str::to_owned)),
                &[],
                &context.cancellation,
            )
            .await
            .with_context(|| {
                format!(
                    "discover {:?} sessions for {}",
                    selection.harness, agent.slug
                )
            })?;
        let wanted_id = wanted_id.expect("validated above");
        let exact = discovered
            .iter()
            .find(|session| session.session_id == wanted_id);
        // A Claude slot's own conversation is always there to start: one
        // killed before its first prompt left no transcript, and Claude Code
        // takes `--session-id` again for an id that never wrote one.
        let own_slot = selection.harness == HarnessId::Claude
            && Some(wanted_id) == expected_claude_id.as_deref();
        match exact {
            None if own_slot => {}
            None => {
                return Err(crate::host_errors::stale(format!(
                    "selected {:?} conversation {wanted_id} is no longer available",
                    selection.harness
                )));
            }
            Some(exact)
                if selection.harness == HarnessId::Claude
                    && exact.extras.managed_name.as_deref() != managed_name =>
            {
                return Err(crate::host_errors::stale(
                    "selected Claude conversation no longer matches its managed name",
                ));
            }
            Some(_) => {}
        }
    }

    let named_added = if selection.harness == HarnessId::Claude
        && selection.mode == SessionMode::New
        && let Some(name) = managed_name
        && name != "manager"
    {
        !wt_harness::list_claude_names(&context.config.paths.cache_root, &agent.slug)?
            .iter()
            .any(|stored| stored == name)
    } else {
        false
    };
    if named_added {
        wt_harness::add_claude_name(
            &context.config.paths.cache_root,
            &agent.slug,
            managed_name.expect("name checked"),
        )?;
    }
    let request = HarnessSpawnRequest {
        generation: agent.claude_generation_of(managed_name),
        worktree_path: agent.cwd.clone(),
        slug: agent.slug.clone(),
        managed_name: managed_name.map(str::to_owned),
        resume_session_id: (selection.mode == SessionMode::Resume)
            .then(|| wanted_id.unwrap().to_owned()),
        display_label: None,
        full_permissions: agent.sessions.full_permissions(),
    };
    if let Err(error) = app
        .ensure_started(selection.harness, &request, context)
        .await
    {
        if named_added {
            let _ = wt_harness::remove_claude_name(
                &context.config.paths.cache_root,
                &agent.slug,
                managed_name.expect("name checked"),
            );
        }
        return Err(error).context("start selected harness session");
    }
    let after = app.session_inventory(context).await?;
    let Some(started) = after.iter().find(|session| session.name == tmux_name) else {
        // A harness that exits at once (not installed, failing at launch)
        // can be dead again before this listing, which omits a session whose
        // only pane is dead. Remain-on-exit keeps that pane with its exit
        // screen and retry key: open it, as a first start of the slot does.
        if app
            .tmux
            .session_exists(&tmux_name, &context.cancellation)
            .await?
        {
            return Ok(Attached {
                prepared: app.attach_command(&tmux_name, &agent.cwd),
                slot: None,
                live: after,
            });
        }
        bail!("harness start completed without a tmux session");
    };
    if selection.mode == SessionMode::Resume
        && selection.harness != HarnessId::Claude
        && started.harness_session_id.as_deref() != wanted_id
    {
        bail!("harness slot started with a different or unknown conversation; refusing to attach");
    }
    Ok(Attached {
        prepared: app.attach_command(&tmux_name, &agent.cwd),
        slot: Some(started.id.clone()),
        live: after,
    })
}

/// How a live session is ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionEnd {
    /// `; d`: Claude's tmux session is killed (its pane is never an input
    /// transport); other harnesses get Ctrl+D twice.
    Graceful,
    /// `; x`: every harness's tmux session is killed.
    Kill,
}

/// Stop only the currently live conversation named by a picker selection.
/// Single-slot harnesses are checked against tmux's persisted session UUID.
/// Returns whether a live session was actually ended.
pub async fn stop_managed_session(
    context: &AppContext,
    selection: &SessionSelection,
    end: SessionEnd,
) -> Result<bool> {
    if selection.mode != SessionMode::Resume {
        bail!("only an exact resumed session can be stopped");
    }
    let app = AppHarness::new(context);
    let mut agent = resolve_target(context, selection.key.as_deref(), selection.target).await?;
    if selection.harness == HarnessId::Claude
        && let Some(managed_name) = selection.managed_name.as_ref()
    {
        agent.managed_name = Some(managed_name.clone());
    }
    let name = session_name(&agent, selection.harness);
    if selection.live_slot.is_some() {
        let lock_dir = context.config.paths.cache_root.join("locks");
        let _guard = FileLock::acquire(
            &lock_dir,
            &wt_harness::locks::start_lock_key(&name),
            "stop selected harness session",
            &context.cancellation,
        )
        .await?;
        let sessions = app.session_inventory(context).await?;
        let live = sessions
            .iter()
            .find(|slot| slot.name == name)
            .ok_or_else(|| {
                crate::host_errors::stale(
                    "selected live session has ended; reopen the session picker",
                )
            })?;
        validate_live_selection(&agent, selection, live)?;
        if end == SessionEnd::Kill || selection.harness == HarnessId::Claude {
            return Ok(app
                .tmux
                .kill_session_id(&live.id, &context.cancellation)
                .await?);
        }
        return close_exact_pane(context, &app, &agent, selection, live).await;
    }
    let claude_name = selection
        .managed_name
        .clone()
        .or_else(|| agent.managed_name.clone());
    let generation = agent.claude_generation_of(claude_name.as_deref());
    let expected = if selection.harness == HarnessId::Claude {
        wt_harness::claude_conversation_id(&agent.cwd, claude_name.as_deref(), generation)
    } else {
        selection
            .session_id
            .clone()
            .context("selected conversation has no session id")?
    };
    if selection.session_id.as_deref() != Some(expected.as_str()) {
        bail!("selected session identity is invalid; refusing to stop {name}");
    }
    if selection.harness == HarnessId::Claude {
        app.claude_sessions
            .stop_exact(
                &wt_harness::ClaudeSessionTarget {
                    generation,
                    full_permissions: agent.sessions.full_permissions(),
                    slug: agent.slug,
                    cwd: agent.cwd,
                    managed_name: claude_name,
                },
                &expected,
                &context.cancellation,
            )
            .await
            .context("stop selected Claude session")
    } else {
        let lock_dir = context.config.paths.cache_root.join("locks");
        let _guard = FileLock::acquire(
            &lock_dir,
            &wt_harness::locks::start_lock_key(&name),
            "stop selected harness session",
            &context.cancellation,
        )
        .await?;
        let sessions = app.session_inventory(context).await?;
        let Some(live) = sessions.iter().find(|session| session.name == name) else {
            return Ok(false);
        };
        if live.harness_session_id.as_deref() != Some(expected.as_str()) {
            return Err(crate::host_errors::stale(format!(
                "live {name} slot no longer matches the selected conversation; refusing to stop it"
            )));
        }
        if end == SessionEnd::Kill {
            return Ok(app
                .tmux
                .kill_session_id(&live.id, &context.cancellation)
                .await?);
        }
        close_exact_pane(context, &app, &agent, selection, live).await
    }
}

/// What became of one session an idle close named.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdleClose {
    /// Closed, in the state a fresh read found it in.
    Closed(wt_board::IdleKind),
    /// It ended before it was reached.
    Gone,
    /// Left running: what changed since the board showed it.
    Kept(String),
    /// Asked to compact first; it closes once that finishes
    /// (`close_after_compaction`).
    Compacting,
}

/// What asked for an idle close, for the lines a close that compacts
/// first writes when it ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CloseCause {
    /// `C` or `; d`.
    Person,
    /// `[harness] close_idle_landed_after`, after this long idle.
    Landed(String),
}

impl CloseCause {
    fn closed(&self, label: &str) -> String {
        match self {
            Self::Person => format!("closed the {label} session after compacting it"),
            Self::Landed(after) => {
                format!("closed the {label} session after {after} idle in Landed, compacted first")
            }
        }
    }

    fn closed_uncompacted(&self, label: &str, why: &str) -> String {
        let after = match self {
            Self::Person => String::new(),
            Self::Landed(after) => format!(" after {after} idle in Landed"),
        };
        format!("closed the {label} session{after} without compacting it: {why}")
    }
}

/// Whether a session in this state has no turn in progress, and why. The
/// rule the board's `C` menu applies to the same states.
pub fn idle_kind(state: Option<wt_harness::DerivedState>) -> Option<wt_board::IdleKind> {
    use wt_harness::DerivedState as State;
    match state? {
        State::Waiting | State::Idle => Some(wt_board::IdleKind::Finished),
        State::Asking => Some(wt_board::IdleKind::Asking),
        State::Working | State::Polling | State::Unknown | State::Abandoned => None,
    }
}

/// Why a freshly discovered session is not idle now, or what it is. Idle
/// only on the live process's own current status: a transcript is
/// `state unknown`.
/// The shared predicate a decider applies to a classified state:
/// `SessionState::close_kept` for `C`, `SessionState::restack_blocks` for
/// `S`.
type Decide = fn(&wt_core::SessionState) -> Option<wt_core::session_state::KeptReason>;

fn idle_now(
    session: Option<&HarnessSession>,
    decide: Decide,
) -> Result<wt_board::IdleKind, &'static str> {
    use wt_harness::DerivedState as State;
    // A harness that classifies its own state decides with the shared
    // predicate, the same for every harness; a prompt is reported as
    // asking, which every caller keeps.
    if let Some(state) = session.and_then(|session| session.extras.session_state.as_ref()) {
        return match decide(state) {
            None => Ok(wt_board::IdleKind::Finished),
            Some(wt_core::session_state::KeptReason::AwaitingUser(_)) => {
                Ok(wt_board::IdleKind::Asking)
            }
            Some(kept) => Err(kept.text()),
        };
    }
    let Some(session) = session.filter(|session| session.extras.live_status) else {
        return Err("state unknown: no live status from its process");
    };
    if session.extras.queued > 0 {
        return Err("a message is queued for it");
    }
    match session.extras.derived_state {
        Some(State::Working) => Err("working now"),
        Some(State::Polling) => Err("running a command now"),
        state => idle_kind(state).ok_or("state unknown"),
    }
}

/// The lock a harness's message delivery holds for this slot, when it has
/// one. A close tries it and keeps the session while it is held.
pub(super) fn send_lock_key(harness: HarnessId, tmux_name: &str) -> Option<String> {
    match harness {
        HarnessId::Opencode => Some(wt_harness::locks::opencode_send_lock_key(tmux_name)),
        HarnessId::Claude => None,
    }
}

/// How long closing an idle session waits for a start of its slot, the
/// same bound Claude Code's close uses.
const IDLE_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// `lock_dir/key`, or `None` when another holder kept it for `wait`.
async fn lock_within(
    lock_dir: &std::path::Path,
    key: &str,
    wait: std::time::Duration,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Option<FileLock>> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        if let Some(lock) =
            FileLock::try_acquire(lock_dir, key, "close idle harness session").await?
        {
            return Ok(Some(lock));
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(None);
        }
        tokio::select! {
            _ = cancel.cancelled() => bail!("cancelled while waiting for {key}"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(80)) => {}
        }
    }
}

/// Why the session's pane is still at work although its agent's turn is
/// over: a command it runs (a background `wt wait`), or no process list to
/// tell. `None` when only the agent and its helpers run there.
async fn background_work(
    context: &AppContext,
    app: &AppHarness,
    live: &wt_tmux::SessionInfo,
    harness: HarnessId,
) -> Result<Option<String>> {
    let panes = app.tmux.list_panes(&live.id, &context.cancellation).await?;
    let pids = panes.iter().filter_map(|pane| pane.pid).collect::<Vec<_>>();
    let Some(processes) =
        wt_harness::process_tree::list_processes(&context.processes, &context.cancellation).await
    else {
        return Ok(Some(
            "state unknown: the process list is unavailable".into(),
        ));
    };
    let allow = wt_harness::process_tree::Allowlist::builtin();
    Ok(
        match wt_harness::process_tree::pane_work(&processes, &pids, harness, None, &allow) {
            wt_harness::process_tree::PaneWork::Idle => None,
            wt_harness::process_tree::PaneWork::Running(command) => {
                Some(format!("running {command}"))
            }
            wt_harness::process_tree::PaneWork::Unknown(why) => Some(why),
        },
    )
}

/// Close one live worktree agent session that the board showed as idle,
/// gracefully as `; d` does, and only while it is still the session
/// shown, in the kind shown (`seen`), no terminal is attached, nothing is
/// being delivered to it, and its own live status still says no turn is in
/// progress. Claude Code is checked under its session and send locks (see
/// `ClaudeSessionManager::close_if_idle`); the other harnesses under the
/// slot's start lock with their send lock tried, and Ctrl+D counts as a
/// close only once the pane has exited.
///
/// A Claude Code session worth compacting first (`wt_core::compact_close`,
/// with `[harness] compact_before_close` on) is asked to compact instead,
/// and closed by a task of this process once that finishes
/// (`close_after_compaction`).
pub async fn close_idle_session(
    context: &AppContext,
    selection: &SessionSelection,
    seen: wt_board::IdleKind,
    cause: CloseCause,
) -> Result<IdleClose> {
    close_idle_session_with(context, &AppHarness::new(context), selection, seen, cause).await
}

/// `; d` on a live session: a Claude Code session idle by `C`'s rule and
/// worth compacting first closes as `C` would close it, after its
/// compaction; anything else, and a second `; d` on a session waiting for
/// its compaction, stops at once (`stop_managed_session`). Whether a
/// session was ended now, or `None` while it compacts first.
pub async fn stop_session(
    context: &AppContext,
    selection: &SessionSelection,
) -> Result<Option<bool>> {
    stop_session_with(context, &AppHarness::new(context), selection).await
}

async fn stop_session_with(
    context: &AppContext,
    app: &AppHarness,
    selection: &SessionSelection,
) -> Result<Option<bool>> {
    if context.config.harness.compact_before_close
        && selection.harness == HarnessId::Claude
        && selection.target == SessionTarget::Harness
        && selection.mode == SessionMode::Resume
        && selection.managed_name.as_deref() != Some(wt_board::IDLE_MANAGER_NAME)
        && let Some(witness) = &selection.live_slot
    {
        // Markers nobody waits on are already dropped (`close_marker`).
        let inventory = app.session_inventory(context).await?;
        let pending = inventory.iter().any(|live| {
            live.id == witness.id && crate::session_overrides::closing(live.close_requested_at)
        });
        if !pending {
            match close_idle_session_with(
                context,
                app,
                selection,
                wt_board::IdleKind::Finished,
                CloseCause::Person,
            )
            .await
            {
                Ok(IdleClose::Closed(_)) => return Ok(Some(true)),
                Ok(IdleClose::Gone) => return Ok(Some(false)),
                Ok(IdleClose::Compacting) => return Ok(None),
                // Not idle: `; d` ends it now, as it always has.
                Ok(IdleClose::Kept(why)) => {
                    tracing::debug!(%why, "stopping a session that is not idle");
                }
                Err(error) => {
                    tracing::debug!(error = %format!("{error:#}"), "idle close refused; stopping");
                }
            }
        }
    }
    stop_managed_session(context, selection, SessionEnd::Graceful)
        .await
        .map(Some)
}

/// The Claude Code build a session wt starts now would run, when the
/// install says (`ClaudeSessionManager::installed_version`).
pub fn installed_claude_version(context: &AppContext) -> Option<String> {
    AppHarness::new(context).claude_sessions.installed_version()
}

/// How many live Claude Code sessions a restart onto an update leaves
/// alone until a person starts them again, because they began before wt's
/// mod could report their settings; `None` when wt's tmux server cannot
/// be read.
pub async fn claude_sessions_predating_settings(context: &AppContext) -> Option<usize> {
    AppHarness::new(context)
        .claude_sessions
        .sessions_predating_settings(&context.cancellation)
        .await
        .ok()
}

/// Answer Claude Code's resume-from-summary dialog in any wt Claude
/// session started in the last two minutes, whichever process started it
/// (`ClaudeSessionManager::answer_resume_prompts`).
pub async fn answer_claude_resume_prompts(context: AppContext) {
    AppHarness::new(&context)
        .claude_sessions
        .answer_resume_prompts(&context.cancellation)
        .await;
}

/// Restart one live Claude Code session the board showed as idle onto the
/// installed build `installed`, on the conversation F12 resumes and with the
/// permissions, account and arguments F12 starts it with. The session must
/// still be the one shown and idle by the rule `C` closes on, checked under
/// its locks (`ClaudeSessionManager::restart_if_outdated`).
pub async fn restart_outdated_session(
    context: &AppContext,
    selection: &SessionSelection,
    installed: &str,
) -> Result<wt_harness::UpdateRestart> {
    if selection.harness != HarnessId::Claude || selection.mode != SessionMode::Resume {
        bail!("only a live Claude Code session restarts onto an update");
    }
    let Some(witness) = &selection.live_slot else {
        bail!("a restart names the live session it showed");
    };
    let mut agent = resolve_target(context, selection.key.as_deref(), selection.target).await?;
    if agent.remote {
        bail!("a session restarts on its own host");
    }
    if let Some(managed_name) = selection.managed_name.as_ref() {
        agent.managed_name = Some(managed_name.clone());
    }
    AppHarness::new(context)
        .claude_sessions
        .restart_if_outdated(
            &wt_harness::ClaudeSessionTarget {
                generation: agent.claude_generation(),
                slug: agent.slug.clone(),
                cwd: agent.cwd.clone(),
                managed_name: agent.managed_name.clone(),
                full_permissions: agent.sessions.full_permissions(),
            },
            &wt_harness::LiveWitness {
                tmux_id: witness.id.clone(),
                created_at: witness.created_at,
            },
            installed,
            &context.processes,
            &context.cancellation,
        )
        .await
        .context("restart the Claude Code session onto its update")
}

/// Ask one live Claude Code session the board showed as idle to compact
/// its conversation and stay open (`[harness] compact_idle`), when it is
/// worth it now (`ClaudeSessionManager::compact_if_idle`). Any slot: a
/// worktree's, the manager's, `wt`'s or `dotfiles`'.
pub async fn compact_idle_session(
    context: &AppContext,
    selection: &SessionSelection,
) -> Result<wt_harness::IdleCompactOutcome> {
    if selection.harness != HarnessId::Claude || selection.mode != SessionMode::Resume {
        bail!("only a live Claude Code session is compacted while idle");
    }
    let Some(witness) = &selection.live_slot else {
        bail!("an idle compaction names the live session it showed");
    };
    let mut agent = resolve_target(context, selection.key.as_deref(), selection.target).await?;
    if agent.remote {
        bail!("a session is compacted on its own host");
    }
    if let Some(managed_name) = selection.managed_name.as_ref() {
        agent.managed_name = Some(managed_name.clone());
    }
    let args = if selection.target == SessionTarget::Manager {
        crate::action_builtins::MANAGER_IDLE_COMPACT_ARGS
    } else {
        ""
    };
    AppHarness::new(context)
        .claude_sessions
        .compact_if_idle(
            &wt_harness::ClaudeSessionTarget {
                generation: agent.claude_generation(),
                slug: agent.slug.clone(),
                cwd: agent.cwd.clone(),
                managed_name: agent.managed_name.clone(),
                full_permissions: agent.sessions.full_permissions(),
            },
            &wt_harness::LiveWitness {
                tmux_id: witness.id.clone(),
                created_at: witness.created_at,
            },
            args,
            &context.processes,
            &context.cancellation,
        )
        .await
        .context("compact the idle Claude Code session")
}

async fn close_idle_session_with(
    context: &AppContext,
    app: &AppHarness,
    selection: &SessionSelection,
    seen: wt_board::IdleKind,
    cause: CloseCause,
) -> Result<IdleClose> {
    if selection.target != SessionTarget::Harness || selection.mode != SessionMode::Resume {
        bail!("only a worktree's live agent session closes as idle");
    }
    if selection.managed_name.as_deref() == Some(wt_board::IDLE_MANAGER_NAME) {
        bail!("the manager session is never closed as idle");
    }
    // Only a finished turn is closable, whatever the request carried.
    if !seen.is_idle() {
        return Ok(IdleClose::Kept(seen.kept_reason().into()));
    }
    let (Some(witness), Some(session_id)) = (&selection.live_slot, selection.session_id.as_deref())
    else {
        bail!("an idle close names the live session and conversation it showed");
    };
    let mut agent = resolve_target(context, selection.key.as_deref(), selection.target).await?;
    if selection.harness == HarnessId::Claude
        && let Some(managed_name) = selection.managed_name.as_ref()
    {
        agent.managed_name = Some(managed_name.clone());
    }
    let changed = |now: wt_board::IdleKind| {
        IdleClose::Kept(format!(
            "it was {}, it is {} now",
            idle_label(seen),
            idle_label(now)
        ))
    };
    if selection.harness == HarnessId::Claude {
        let target = wt_harness::ClaudeSessionTarget {
            generation: agent.claude_generation(),
            slug: agent.slug.clone(),
            cwd: agent.cwd.clone(),
            managed_name: agent.managed_name.clone(),
            full_permissions: agent.sessions.full_permissions(),
        };
        let witness = wt_harness::LiveWitness {
            tmux_id: witness.id.clone(),
            created_at: witness.created_at,
        };
        // Whoever waits on a close that compacts first holds this until it
        // is done; a marker naming an owner that is gone counts for nothing.
        let owner = if context.config.harness.compact_before_close {
            wt_harness::close_marker::CloseOwner::take(
                &context.config.paths.cache_root.join("locks"),
            )
            .inspect_err(|error| {
                tracing::warn!(%error, "cannot wait on a compaction; closing without one");
            })
            .ok()
        } else {
            None
        };
        let request = wt_harness::IdleCloseRequest {
            // No instructions, so no date in the summary, for the reason
            // `MANAGER_IDLE_COMPACT_ARGS` gives.
            compact: owner.as_ref().map(|_| String::new()),
            owner: owner.as_ref().map(|owner| owner.id().to_owned()),
            after_compaction: None,
        };
        let outcome = app
            .claude_sessions
            .close_if_idle(
                &target,
                &witness,
                &request,
                &context.processes,
                &context.cancellation,
            )
            .await
            .context("close the idle Claude Code session")?;
        return Ok(match outcome {
            wt_harness::IdleCloseOutcome::Closed { asking } => IdleClose::Closed(if asking {
                wt_board::IdleKind::Asking
            } else {
                wt_board::IdleKind::Finished
            }),
            wt_harness::IdleCloseOutcome::Gone => IdleClose::Gone,
            wt_harness::IdleCloseOutcome::Kept(why) => IdleClose::Kept(why),
            wt_harness::IdleCloseOutcome::Compacting {
                requested_ms,
                conversation,
                command,
            } => {
                let context = context.clone();
                let owner =
                    owner.context("a compaction was asked for with no one to wait on it")?;
                tokio::spawn(async move {
                    close_after_compaction(
                        context,
                        PendingCompaction {
                            target,
                            witness,
                            requested_ms,
                            conversation,
                            command,
                            cause,
                        },
                        owner,
                    )
                    .await;
                });
                IdleClose::Compacting
            }
        });
    }
    let name = session_name(&agent, selection.harness);
    let lock_dir = context.config.paths.cache_root.join("locks");
    let Some(_guard) = lock_within(
        &lock_dir,
        &wt_harness::locks::start_lock_key(&name),
        IDLE_LOCK_WAIT,
        &context.cancellation,
    )
    .await?
    else {
        return Ok(IdleClose::Kept("it is starting or stopping".into()));
    };
    let _sending = match send_lock_key(selection.harness, &name) {
        Some(key) => {
            match FileLock::try_acquire(&lock_dir, &key, "close idle harness session").await? {
                Some(lock) => Some(lock),
                None => return Ok(IdleClose::Kept("a message is being delivered".into())),
            }
        }
        None => None,
    };
    let sessions = app.session_inventory(context).await?;
    let Some(live) = sessions.iter().find(|slot| slot.name == name) else {
        return Ok(IdleClose::Gone);
    };
    if !witness_matches(selection, live) {
        return Ok(IdleClose::Kept("replaced since the board showed it".into()));
    }
    if live.attached_clients > 0 {
        return Ok(IdleClose::Kept("a terminal is attached".into()));
    }
    if let Err(error) = validate_live_selection(&agent, selection, live) {
        if crate::host_errors::error_reply(&error).stale {
            return Ok(IdleClose::Kept("its conversation changed".into()));
        }
        return Err(error);
    }
    let now = match agent_evidence(
        context,
        app,
        &agent,
        selection.harness,
        live,
        session_id,
        &sessions,
        wt_core::SessionState::close_kept,
    )
    .await?
    {
        Ok(now) => now,
        Err(why) => return Ok(IdleClose::Kept(why)),
    };
    if !now.is_idle() {
        return Ok(IdleClose::Kept(now.kept_reason().into()));
    }
    if now != seen {
        return Ok(changed(now));
    }
    tracing::info!(
        slug = %agent.slug,
        decision = %format!("close: {}", wt_core::compact_close::Plain::Harness.text()),
        "idle close"
    );
    close_by_eof(context, app, &agent, selection, live, now).await
}

/// A close waiting for its session's compaction
/// (`IdleCloseOutcome::Compacting`).
struct PendingCompaction {
    target: wt_harness::ClaudeSessionTarget,
    witness: wt_harness::LiveWitness,
    requested_ms: i64,
    conversation: String,
    command: String,
    cause: CloseCause,
}

/// How often a close waiting for a compaction reads the session.
const COMPACTION_POLL: std::time::Duration = std::time::Duration::from_secs(2);

/// Wait for the compaction `pending` asked for, then close the session
/// through the ordinary idle close, which reads everything again under the
/// session's locks (`wt_core::compact_close::PendingClose`). A session that
/// does anything but compact and settle is left open, its close taken
/// back. This runs in the process that asked, holding `owner` throughout:
/// the wt service, or a board running the engine itself. If it ends first, the
/// session's mark names an owner that is gone and stops counting at once
/// (`wt_harness::close_marker`): it stays open, compacted.
async fn close_after_compaction(
    context: AppContext,
    pending: PendingCompaction,
    owner: wt_harness::close_marker::CloseOwner,
) {
    let host = ClaudeCompaction {
        sessions: AppHarness::new(&context).claude_sessions,
        context: &context,
        pending: &pending,
    };
    let slug = pending.target.slug.clone();
    drive_close(
        &host,
        pending.requested_ms,
        &pending.cause,
        COMPACTION_POLL,
        crate::credentials::now_ms,
        &context.cancellation,
        |text| {
            tracing::info!(
                event_channel = "activity",
                event_source = %slug,
                event_text = %text,
                "close after compaction"
            );
        },
    )
    .await;
    drop(owner);
}

/// What a close waiting for a compaction does to its session.
trait CompactionHost {
    /// How the compaction is going (`compaction_progress`).
    async fn progress(&self) -> Result<wt_core::compact_close::Seen>;
    /// The idle close that finishes it (`after_compaction`).
    async fn close(&self) -> Result<wt_harness::IdleCloseOutcome>;
    /// The idle close of a session that will not compact.
    async fn close_uncompacted(&self) -> Result<wt_harness::IdleCloseOutcome>;
    /// Take the close back (`forget_close`).
    async fn forget(&self) -> Result<()>;
}

struct ClaudeCompaction<'a> {
    sessions: wt_harness::ClaudeSessionManager,
    context: &'a AppContext,
    pending: &'a PendingCompaction,
}

impl ClaudeCompaction<'_> {
    async fn close_with(
        &self,
        request: &wt_harness::IdleCloseRequest,
    ) -> Result<wt_harness::IdleCloseOutcome> {
        Ok(self
            .sessions
            .close_if_idle(
                &self.pending.target,
                &self.pending.witness,
                request,
                &self.context.processes,
                &self.context.cancellation,
            )
            .await?)
    }
}

impl CompactionHost for ClaudeCompaction<'_> {
    async fn progress(&self) -> Result<wt_core::compact_close::Seen> {
        Ok(self
            .sessions
            .compaction_progress(
                &self.pending.target,
                &self.pending.witness,
                self.pending.requested_ms,
                &self.pending.conversation,
                &self.pending.command,
                &self.context.cancellation,
            )
            .await?)
    }

    async fn close(&self) -> Result<wt_harness::IdleCloseOutcome> {
        let request = wt_harness::IdleCloseRequest {
            compact: None,
            owner: None,
            after_compaction: Some(self.pending.requested_ms),
        };
        self.close_with(&request).await
    }

    async fn close_uncompacted(&self) -> Result<wt_harness::IdleCloseOutcome> {
        // An idle close leaves a session alone while another waits on it.
        self.forget().await?;
        self.close_with(&Default::default()).await
    }

    async fn forget(&self) -> Result<()> {
        Ok(self
            .sessions
            .forget_close(
                &self.pending.target,
                &self.pending.witness,
                self.pending.requested_ms,
                &self.context.cancellation,
            )
            .await?)
    }
}

/// `close_after_compaction`'s wait, reading `host` every `poll` on the
/// clock `now_ms` and writing its ending to the feed through `feed`.
/// Cancellation and a session that ended return without a line; a close
/// that does not happen is taken back.
async fn drive_close(
    host: &impl CompactionHost,
    requested_ms: i64,
    cause: &CloseCause,
    poll: std::time::Duration,
    now_ms: impl Fn() -> i64,
    cancel: &tokio_util::sync::CancellationToken,
    feed: impl Fn(String),
) {
    use wt_core::compact_close::{PendingClose, Seen, Step};
    let label = wt_board::harness_label(HarnessId::Claude);
    let mut machine = PendingClose::new(requested_ms);
    let step = loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(poll) => {}
        }
        let seen = host.progress().await.unwrap_or(Seen::Unknown);
        match machine.step(seen, now_ms()) {
            Step::Wait => {}
            step => break step,
        }
    };
    let why = match step {
        Step::Wait | Step::Gone => return,
        Step::Close => match host.close().await {
            Ok(wt_harness::IdleCloseOutcome::Closed { .. }) => {
                feed(cause.closed(label));
                return;
            }
            Ok(wt_harness::IdleCloseOutcome::Gone) => return,
            Ok(wt_harness::IdleCloseOutcome::Kept(why)) => format!("after compacting it: {why}"),
            Ok(wt_harness::IdleCloseOutcome::Compacting { .. }) => {
                "after compacting it: it was asked to compact again".to_owned()
            }
            Err(error) => format!("after compacting it: {error:#}"),
        },
        Step::CloseUncompacted(refused) => match host.close_uncompacted().await {
            Ok(wt_harness::IdleCloseOutcome::Closed { .. }) => {
                feed(cause.closed_uncompacted(label, &refused));
                return;
            }
            Ok(wt_harness::IdleCloseOutcome::Gone) => return,
            Ok(wt_harness::IdleCloseOutcome::Kept(why)) => why,
            Ok(wt_harness::IdleCloseOutcome::Compacting { .. }) => refused,
            Err(error) => format!("{error:#}"),
        },
        Step::Cancel(why) => why,
        Step::GiveUp => format!(
            "its compaction had not finished after {} minutes",
            wt_core::compact_close::COMPACT_WAIT_MS / 60_000
        ),
    };
    if let Err(error) = host.forget().await {
        tracing::warn!(error = %format!("{error:#}"), "could not take back a close after compaction");
    }
    feed(format!("kept the {label} session open: {why}"));
}

/// Whether a live single-slot session has no turn in progress: a fresh read
/// of the harness's own live status for `session_id` says idle, and nothing
/// but its helpers runs in its pane. The caller holds its start and send
/// locks.
#[allow(clippy::too_many_arguments)]
async fn agent_evidence(
    context: &AppContext,
    app: &AppHarness,
    agent: &AgentTarget,
    harness: HarnessId,
    live: &wt_tmux::SessionInfo,
    session_id: &str,
    sessions: &[wt_tmux::SessionInfo],
    decide: Decide,
) -> Result<std::result::Result<wt_board::IdleKind, String>> {
    let names = sessions
        .iter()
        .map(|slot| slot.name.clone())
        .collect::<Vec<_>>();
    let discovered = app
        .service
        .discover(
            harness,
            &agent.discovery_request(live.harness_session_id.clone()),
            &names,
            &context.cancellation,
        )
        .await
        .with_context(|| format!("read the state of {}", live.name))?;
    let now = match idle_now(
        discovered
            .iter()
            .find(|session| session.session_id == session_id),
        decide,
    ) {
        Ok(now) => now,
        Err(why) => return Ok(Err(why.into())),
    };
    if let Some(why) = background_work(context, app, live, harness).await? {
        return Ok(Err(why));
    }
    Ok(Ok(now))
}

/// What a restack of a checkout holds while it runs: the checkout's gate,
/// which keeps every wt delivery (a wake, a nudge, `wt send`, to any slot,
/// a cold start included) from starting a turn there meanwhile, and the
/// agent sessions a terminal is attached to (no agent at work, but someone
/// may be looking).
pub struct RestackHold {
    pub guards: Vec<Box<dyn Send>>,
    pub attached: Vec<String>,
}

/// For a restack: whether no agent is at work in the worktree with this
/// slug, on the evidence closing an idle session needs, read for a
/// restack: only a finished turn (or no session) lets it run
/// (`wt_board::IdleKind::is_idle`). A session that works, runs a
/// command, asks a question, waits for an approval, has a message queued
/// or being delivered, is starting, or whose state is unknown is at work
/// (`Err(why)`). The checkout's gate is taken first and held in the
/// result, so every session read after it stays as read until the restack
/// ends, except for what a person types into a pane.
pub async fn hold_idle_agents(
    context: &AppContext,
    slug: &str,
) -> Result<std::result::Result<RestackHold, String>> {
    let app = AppHarness::new(context);
    hold_idle_agents_with(context, &app, slug, IDLE_LOCK_WAIT).await
}

async fn hold_idle_agents_with(
    context: &AppContext,
    app: &AppHarness,
    slug: &str,
    gate_wait: std::time::Duration,
) -> Result<std::result::Result<RestackHold, String>> {
    let agent = resolve_target(context, Some(slug), SessionTarget::Harness).await?;
    let lock_dir = context.config.paths.cache_root.join("locks");
    let cancel = &context.cancellation;
    // Waits out a delivery or action start in flight; from here none can
    // begin.
    let Some(gate) =
        wt_harness::locks::CheckoutGate::close(&lock_dir, &agent.slug, gate_wait, cancel).await?
    else {
        return Ok(Err(format!(
            "{}: a delivery or action start is in progress",
            agent.slug
        )));
    };
    let mut hold = RestackHold {
        guards: vec![Box::new(gate)],
        attached: Vec::new(),
    };
    let open_turn = |slot: &str, kind: wt_board::IdleKind| {
        (!kind.is_idle()).then(|| format!("{slot}: an agent is {}", kind.kept_reason()))
    };
    // Claude Code: the primary slot always, and every named slot that runs
    // now. A stopped one cannot start a turn: a start without a delivery
    // asks nothing of it, and every delivery needs the gate.
    let sessions = app.session_inventory(context).await?;
    let named = sessions
        .iter()
        .filter_map(|slot| {
            wt_harness::parse_claude_tmux_name(&slot.name, &agent.slug)
                .flatten()
                .filter(|name| name != wt_board::IDLE_MANAGER_NAME)
        })
        .collect::<Vec<_>>();
    for managed_name in std::iter::once(None).chain(named.into_iter().map(Some)) {
        let target = wt_harness::ClaudeSessionTarget {
            generation: agent.claude_generation_of(managed_name.as_deref()),
            slug: agent.slug.clone(),
            cwd: agent.cwd.clone(),
            managed_name: managed_name.clone(),
            full_permissions: agent.sessions.full_permissions(),
        };
        let slot = wt_harness::claude_tmux_name(&agent.slug, managed_name.as_deref());
        match app
            .claude_sessions
            .restack_check(&target, &context.processes, cancel)
            .await
            .context("check the Claude Code session")?
        {
            Ok(check) => {
                let kind = if check.asking {
                    wt_board::IdleKind::Asking
                } else {
                    wt_board::IdleKind::Finished
                };
                if let Some(why) = open_turn(&slot, kind) {
                    return Ok(Err(why));
                }
                if check.attached {
                    hold.attached.push(slot);
                }
            }
            Err(why) => return Ok(Err(format!("{slot}: {why}"))),
        }
    }
    let name = slot_name(&agent.slug, None, HarnessId::Opencode);
    if sessions.iter().any(|slot| slot.name == name) {
        return Ok(Err(format!(
            "{name}: state unknown: OpenCode's live status is not read"
        )));
    }
    Ok(Ok(hold))
}

/// When an agent session of the worktree with this slug was last active,
/// across every shown harness, on the sessions' own records; `None` when
/// it has none.
pub async fn last_activity_ms(context: &AppContext, slug: &str) -> Result<Option<i64>> {
    let app = AppHarness::new(context);
    let agent = resolve_target(context, Some(slug), SessionTarget::Harness).await?;
    let names = app
        .session_inventory(context)
        .await?
        .into_iter()
        .map(|slot| slot.name)
        .collect::<Vec<_>>();
    latest_activity_ms(context, &app, &agent, &names).await
}

/// A hidden harness's history is not read: hiding OpenCode is how a person
/// who does not use it keeps wt out of its database on every restack.
async fn latest_activity_ms(
    context: &AppContext,
    app: &AppHarness,
    agent: &AgentTarget,
    names: &[String],
) -> Result<Option<i64>> {
    let slug = &agent.slug;
    let hidden = &app.harness_config().hidden;
    let mut latest = None;
    for harness in HarnessId::ALL
        .into_iter()
        .filter(|harness| !hidden.contains(harness))
    {
        let found = app
            .service
            .discover(
                harness,
                &agent.discovery_request(None),
                names,
                &context.cancellation,
            )
            .await
            .with_context(|| format!("read {slug}'s {harness:?} sessions"))?;
        latest = latest.max(
            found
                .iter()
                .filter_map(|session| session.last_active_ms)
                .max(),
        );
    }
    Ok(latest)
}

fn idle_label(kind: wt_board::IdleKind) -> &'static str {
    match kind {
        wt_board::IdleKind::Finished => "finished",
        wt_board::IdleKind::Asking => "asking",
    }
}

/// How long a pane has to exit after its Ctrl+D before the close is
/// reported as not done.
const EOF_EXIT_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// Ctrl+D twice, as `; d` sends, then wait for the pane to exit. A harness
/// that took the keys as an edit (a draft in its composer, an open prompt)
/// is still running, and is reported so rather than as closed.
async fn close_by_eof(
    context: &AppContext,
    app: &AppHarness,
    agent: &AgentTarget,
    selection: &SessionSelection,
    live: &wt_tmux::SessionInfo,
    kind: wt_board::IdleKind,
) -> Result<IdleClose> {
    if !close_exact_pane(context, app, agent, selection, live).await? {
        return Ok(IdleClose::Gone);
    }
    let deadline = tokio::time::Instant::now() + EOF_EXIT_WAIT;
    loop {
        let running = match app
            .session_inventory(context)
            .await?
            .iter()
            .find(|slot| slot.id == live.id)
        {
            None => false,
            Some(_) => app
                .tmux
                .list_panes(&live.id, &context.cancellation)
                .await
                .map(|panes| panes.iter().any(|pane| !pane.dead))
                .unwrap_or(false),
        };
        if !running {
            return Ok(IdleClose::Closed(kind));
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(IdleClose::Kept(
                "it did not exit on Ctrl+D and is still running".into(),
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// Keep both EOFs bound to the pane process selected before the first send.
/// Closing a pane can focus another pane without ending the tmux session.
async fn close_exact_pane(
    context: &AppContext,
    app: &AppHarness,
    agent: &AgentTarget,
    selection: &SessionSelection,
    live: &wt_tmux::SessionInfo,
) -> Result<bool> {
    let before = app.tmux.list_panes(&live.id, &context.cancellation).await?;
    let pane = before
        .iter()
        .find(|pane| pane.active && !pane.dead && pane.pid.is_some())
        .context("selected session has no live active pane; no input was sent")?;
    let target = PaneTarget::id(&pane.id);
    app.tmux
        .send_keys(&target, &["C-d"], &context.cancellation)
        .await?;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let after = app.session_inventory(context).await?;
    let Some(after) = after.iter().find(|slot| slot.name == live.name) else {
        return Ok(true);
    };
    let mut captured = selection.clone();
    captured.live_slot = Some(live_identity(live));
    validate_live_selection(agent, &captured, after)?;
    let panes = app.tmux.list_panes(&live.id, &context.cancellation).await?;
    let Some(current) = panes.iter().find(|current| current.id == pane.id) else {
        return Ok(true);
    };
    if !same_pane_process(pane, current) {
        bail!("selected pane process changed while closing it; no further input was sent");
    }
    app.tmux
        .send_keys(&target, &["C-d"], &context.cancellation)
        .await?;
    Ok(true)
}

fn same_pane_process(before: &wt_tmux::PaneInfo, after: &wt_tmux::PaneInfo) -> bool {
    before.id == after.id && before.pid.is_some() && before.pid == after.pid && !after.dead
}

/// Forget a dead Claude session's stored name so it leaves the picker.
/// Refuses while the named session is live.
pub async fn forget_claude_session(
    context: &AppContext,
    selection: &SessionSelection,
) -> Result<String> {
    if selection.harness != HarnessId::Claude {
        bail!("only Claude session names can be forgotten");
    }
    let name = selection
        .managed_name
        .clone()
        .context("this Claude session has no stored name to forget")?;
    let mut agent = resolve_target(context, selection.key.as_deref(), selection.target).await?;
    agent.managed_name = Some(name.clone());
    let tmux_name = wt_harness::claude_tmux_name(&agent.slug, Some(&name));
    let app = AppHarness::new(context);
    if app
        .session_inventory(context)
        .await?
        .iter()
        .any(|session| session.name == tmux_name)
    {
        bail!("{tmux_name} is live; it was not forgotten");
    }
    wt_harness::remove_claude_name(&context.config.paths.cache_root, &agent.slug, &name)?;
    Ok(name)
}

fn option_for(
    target: SessionTarget,
    key: Option<String>,
    harness: HarnessId,
    session: HarnessSession,
    live: Option<&wt_tmux::SessionInfo>,
) -> SessionMenuEntry {
    let is_live = live.is_some();
    // The same overrides the board applies: the discovery just read, the
    // inventory current as given.
    let session_state = crate::session_overrides::observed_state(
        &session,
        crate::session_overrides::SessionEvidence {
            inputs_ready: true,
            identity_unproven: false,
            tmux_gone: !is_live,
            tmux_live: is_live,
            attached: live.is_some_and(|slot| slot.attached_clients > 0),
            closing: crate::session_overrides::closing(
                live.and_then(|slot| slot.close_requested_at),
            ),
        },
    );
    SessionMenuEntry {
        slot: false,
        selection: SessionSelection {
            key,
            target,
            harness,
            session_id: Some(session.session_id),
            live_slot: live.map(live_identity),
            managed_name: session.extras.managed_name,
            mode: SessionMode::Resume,
            live: is_live,
            seen_live: None,
        },
        display_name: session.display_name,
        state: session
            .extras
            .derived_state
            .map(|state| format!("{state:?}")),
        is_live,
        last_active_ms: session.last_active_ms,
        attached: live.is_some_and(|slot| slot.attached_clients > 0),
        live_status: session.extras.live_status,
        session_state: Some(session_state),
    }
}

fn live_identity(slot: &wt_tmux::SessionInfo) -> LiveSessionIdentity {
    LiveSessionIdentity {
        id: slot.id.clone(),
        created_at: slot.created_at,
    }
}

fn live_slot_option(
    target: SessionTarget,
    key: Option<String>,
    harness: HarnessId,
    slot: &wt_tmux::SessionInfo,
) -> SessionMenuEntry {
    SessionMenuEntry {
        slot: false,
        selection: SessionSelection {
            key,
            target,
            harness,
            session_id: None,
            live_slot: Some(live_identity(slot)),
            managed_name: None,
            mode: SessionMode::Resume,
            live: true,
            seen_live: None,
        },
        display_name: "current session (conversation not identified)".into(),
        state: None,
        is_live: true,
        last_active_ms: None,
        attached: slot.attached_clients > 0,
        live_status: false,
        session_state: None,
    }
}

fn witness_matches(selection: &SessionSelection, live: &wt_tmux::SessionInfo) -> bool {
    selection
        .live_slot
        .as_ref()
        .is_some_and(|witness| witness.id == live.id && witness.created_at == live.created_at)
}

fn validate_live_selection(
    agent: &AgentTarget,
    selection: &SessionSelection,
    live: &wt_tmux::SessionInfo,
) -> Result<()> {
    if !witness_matches(selection, live) {
        return Err(crate::host_errors::stale(
            "live session changed since selection; reopen the session picker",
        ));
    }
    let Some(id) = selection.session_id.as_deref() else {
        return Ok(());
    };
    if selection.harness == HarnessId::Claude {
        let managed_name = selection
            .managed_name
            .as_deref()
            .or(agent.managed_name.as_deref());
        let expected = wt_harness::claude_conversation_id(
            &agent.cwd,
            managed_name,
            agent.claude_generation_of(managed_name),
        );
        if id != expected {
            return Err(crate::host_errors::stale(
                "selected Claude identity no longer matches its managed name",
            ));
        }
    }
    if slot_matches_selection(selection.harness, live, id) {
        return Ok(());
    }
    Err(crate::host_errors::stale(
        "live session no longer matches the selected conversation; reopen the session picker",
    ))
}

pub(super) async fn resolve_target(
    context: &AppContext,
    key: Option<&str>,
    target: SessionTarget,
) -> Result<AgentTarget> {
    let mut agent = match target {
        SessionTarget::Harness | SessionTarget::Shell | SessionTarget::Diff => {
            let key = key.context("worktree session requires a target key")?;
            let inventory = context.repository.inventory(&context.cancellation).await?;
            worktree_target(&inventory, key)
        }
        SessionTarget::Manager | SessionTarget::WtSource | SessionTarget::Dotfiles => {
            let paths = &context.config.paths;
            super::slot_agent_at(
                &paths.main_clone,
                &paths.dotfiles,
                paths.wt_source.as_deref(),
                target,
            )
            .context(match target {
                SessionTarget::WtSource => "wt source checkout is unavailable",
                SessionTarget::Dotfiles => "dotfiles checkout is unavailable",
                _ => "session slot is unavailable",
            })
        }
    }?;
    super::load_target_sessions(context, std::slice::from_mut(&mut agent)).await?;
    Ok(agent)
}

/// The local worktree a target key names in an inventory already taken.
pub(super) fn worktree_target(
    inventory: &[wt_vcs::WorktreeRecord],
    key: &str,
) -> Result<AgentTarget> {
    let record = inventory
        .iter()
        .find(|record| wt_core::worktree_target_key(&record.target) == key)
        .context("selected worktree no longer exists")?;
    if record.is_main {
        bail!("the main clone has no worktree session; m opens the manager there");
    }
    if matches!(
        record.target.location(),
        wt_core::WorktreeLocation::Remote { .. }
    ) {
        bail!("remote session operation must be dispatched to its host");
    }
    Ok(AgentTarget {
        sessions: Default::default(),
        slug: record.target.slug().to_owned(),
        kind: super::AgentTargetKind::Worktree,
        branch: Some(record.target.branch.clone()),
        cwd: PathBuf::from(record.target.path.clone()),
        managed_name: None,
        remote: false,
    })
}

pub(super) fn session_name(agent: &AgentTarget, harness: HarnessId) -> String {
    slot_name(&agent.slug, agent.managed_name.as_deref(), harness)
}

/// The tmux session one harness occupies for a slug. Only Claude has named
/// sessions (`slug~name`); every other harness has one slot per target.
pub(super) fn slot_name(slug: &str, managed_name: Option<&str>, harness: HarnessId) -> String {
    match harness {
        HarnessId::Claude => wt_harness::claude_tmux_name(slug, managed_name),
        HarnessId::Opencode => format!("{slug}-opencode"),
    }
}

fn slot_matches_selection(
    harness: HarnessId,
    live: &wt_tmux::SessionInfo,
    selected_id: &str,
) -> bool {
    harness == HarnessId::Claude || live.harness_session_id.as_deref() == Some(selected_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host whose compaction reads as `script` says, one entry per read
    /// (the last repeating), and whose final close answers `close`.
    struct FakeCompaction {
        script: Vec<wt_core::compact_close::Seen>,
        reads: std::sync::Mutex<usize>,
        close: std::sync::Mutex<Option<Result<wt_harness::IdleCloseOutcome>>>,
        closes: std::sync::Mutex<usize>,
        forgets: std::sync::Mutex<usize>,
    }

    impl FakeCompaction {
        fn new(
            script: Vec<wt_core::compact_close::Seen>,
            close: Result<wt_harness::IdleCloseOutcome>,
        ) -> Self {
            Self {
                script,
                reads: Default::default(),
                close: std::sync::Mutex::new(Some(close)),
                closes: Default::default(),
                forgets: Default::default(),
            }
        }
    }

    impl CompactionHost for FakeCompaction {
        async fn progress(&self) -> Result<wt_core::compact_close::Seen> {
            let mut reads = self.reads.lock().unwrap();
            let seen = self.script[(*reads).min(self.script.len() - 1)].clone();
            *reads += 1;
            Ok(seen)
        }

        async fn close(&self) -> Result<wt_harness::IdleCloseOutcome> {
            *self.closes.lock().unwrap() += 1;
            self.close.lock().unwrap().take().expect("closed once")
        }

        async fn close_uncompacted(&self) -> Result<wt_harness::IdleCloseOutcome> {
            self.close().await
        }

        async fn forget(&self) -> Result<()> {
            *self.forgets.lock().unwrap() += 1;
            Ok(())
        }
    }

    /// The close a compaction waits on, driven to each of its endings: the
    /// close it was waiting for writes the cause's line; a close that does
    /// not happen is taken back and says why; an ended session and a
    /// cancelled wait return without a line or a take-back.
    #[tokio::test]
    async fn a_close_after_compaction_ends_each_way_and_takes_itself_back() {
        use wt_core::compact_close::{COMPACT_WAIT_MS, Seen};
        use wt_harness::IdleCloseOutcome as Outcome;
        const REQUESTED: i64 = 1_800_000_000_000;
        let settled = Seen::Compacted { settled: true };
        let kept = |why: &str| format!("kept the Claude Code session open: {why}");
        let landed = CloseCause::Landed("1h".into());
        type Case<'a> = (
            &'a str,
            Vec<Seen>,
            Result<Outcome>,
            &'a CloseCause,
            Vec<String>,
            usize,
            usize,
        );
        let cases: Vec<Case> = vec![
            (
                "closed",
                vec![
                    Seen::Waiting,
                    Seen::Compacting,
                    Seen::Compacted { settled: false },
                    settled.clone(),
                ],
                Ok(Outcome::Closed { asking: false }),
                &CloseCause::Person,
                vec!["closed the Claude Code session after compacting it".into()],
                1,
                0,
            ),
            (
                "closed in Landed",
                vec![Seen::Compacting, settled.clone()],
                Ok(Outcome::Closed { asking: false }),
                &landed,
                vec![
                    "closed the Claude Code session after 1h idle in Landed, compacted first"
                        .into(),
                ],
                1,
                0,
            ),
            (
                "refused after it was taken",
                vec![Seen::Waiting, Seen::Refused("no /compact command".into())],
                Ok(Outcome::Closed { asking: false }),
                &landed,
                vec![
                    "closed the Claude Code session after 1h idle in Landed without compacting it: no /compact command"
                        .into(),
                ],
                1,
                0,
            ),
            (
                "refused, and kept",
                vec![Seen::Refused("no /compact command".into())],
                Ok(Outcome::Kept("a terminal is attached".into())),
                &CloseCause::Person,
                vec![kept("a terminal is attached")],
                1,
                1,
            ),
            (
                "kept by the final close",
                vec![settled.clone()],
                Ok(Outcome::Kept(
                    "it ran another turn after its compaction".into(),
                )),
                &CloseCause::Person,
                vec![kept(
                    "after compacting it: it ran another turn after its compaction",
                )],
                1,
                1,
            ),
            (
                "asked to compact again",
                vec![settled.clone()],
                Ok(Outcome::Compacting {
                    requested_ms: 1,
                    conversation: "c".into(),
                    command: "m".into(),
                }),
                &CloseCause::Person,
                vec![kept("after compacting it: it was asked to compact again")],
                1,
                1,
            ),
            (
                "the final close failed",
                vec![settled.clone()],
                Err(anyhow::anyhow!("tmux went away")),
                &CloseCause::Person,
                vec![kept("after compacting it: tmux went away")],
                1,
                1,
            ),
            (
                "ended before its close",
                vec![settled.clone()],
                Ok(Outcome::Gone),
                &CloseCause::Person,
                vec![],
                1,
                0,
            ),
            (
                "cancelled",
                vec![
                    Seen::Compacting,
                    Seen::Changed("a terminal attached".into()),
                ],
                Ok(Outcome::Gone),
                &CloseCause::Person,
                vec![kept("a terminal attached")],
                0,
                1,
            ),
            (
                "gave up",
                vec![Seen::Compacting],
                Ok(Outcome::Gone),
                &CloseCause::Person,
                vec![kept("its compaction had not finished after 10 minutes")],
                0,
                1,
            ),
            (
                "ended on its own",
                vec![Seen::Compacting, Seen::Gone],
                Ok(Outcome::Gone),
                &CloseCause::Person,
                vec![],
                0,
                0,
            ),
        ];
        for (name, script, close, cause, lines, closes, forgets) in cases {
            let host = FakeCompaction::new(script, close);
            // Each read is ten seconds later.
            let clock = std::sync::Mutex::new(REQUESTED);
            let now = || {
                let mut at = clock.lock().unwrap();
                *at += 10_000;
                *at
            };
            let fed = std::sync::Mutex::new(Vec::new());
            drive_close(
                &host,
                REQUESTED,
                cause,
                std::time::Duration::from_millis(1),
                now,
                &tokio_util::sync::CancellationToken::new(),
                |line| fed.lock().unwrap().push(line),
            )
            .await;
            assert_eq!(fed.into_inner().unwrap(), lines, "{name}");
            assert_eq!(*host.closes.lock().unwrap(), closes, "{name}: closes");
            assert_eq!(*host.forgets.lock().unwrap(), forgets, "{name}: take-backs");
        }
        assert_eq!(
            COMPACT_WAIT_MS,
            10 * 60_000,
            "the give-up line names 10 minutes"
        );
        // A cancelled wait (the process shutting down) leaves the mark to
        // its owner's end: no line, no take-back, no close.
        let host = FakeCompaction::new(vec![settled], Ok(Outcome::Closed { asking: false }));
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let fed = std::sync::Mutex::new(Vec::new());
        drive_close(
            &host,
            REQUESTED,
            &CloseCause::Person,
            std::time::Duration::from_secs(60),
            || REQUESTED,
            &cancel,
            |line| fed.lock().unwrap().push(line),
        )
        .await;
        assert!(fed.into_inner().unwrap().is_empty());
        assert_eq!(*host.reads.lock().unwrap(), 0);
        assert_eq!(*host.forgets.lock().unwrap(), 0);
    }

    /// `; d` on a session whose close waits for its compaction stops it at
    /// once, without the idle close's checks; on a session the idle close
    /// keeps, it falls back to the plain stop it always was.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_stop_ends_a_compacting_session_at_once() {
        let mut fixture = crate::test_support::CommandFixture::new().await.unwrap();
        std::sync::Arc::make_mut(&mut fixture.ctx.config)
            .tmux
            .socket = format!(
            "wt-stop-compacting-{}",
            fixture._root.path().file_name().unwrap().to_string_lossy()
        );
        let cancel = &fixture.ctx.cancellation;
        let app = AppHarness::isolated(&fixture.ctx);
        let _server = KillServer(fixture.ctx.config.tmux.socket.clone());
        let agent = resolve_target(&fixture.ctx, Some("one"), SessionTarget::Harness)
            .await
            .unwrap();
        let cwd = std::fs::canonicalize(&agent.cwd).unwrap();
        let lock_dir = fixture.ctx.config.paths.cache_root.join("locks");
        // The idle close waits out a held session lock before it keeps the
        // session: only a stop that skips it returns at once.
        let _starting = FileLock::try_acquire(
            &lock_dir,
            &wt_harness::locks::claude_session_lock_key("one"),
            "test start",
        )
        .await
        .unwrap()
        .unwrap();
        let start = async || {
            app.tmux
                .create_session(
                    &wt_tmux::CreateSession {
                        name: "one".into(),
                        cwd: fixture.ctx.cwd.clone(),
                        command: vec![
                            "bash".into(),
                            "-c".into(),
                            "exec -a claude sleep 300".into(),
                        ],
                        width: None,
                        height: None,
                    },
                    cancel,
                )
                .await
                .unwrap();
            let live = app
                .session_inventory(&fixture.ctx)
                .await
                .unwrap()
                .into_iter()
                .find(|slot| slot.name == "one")
                .unwrap();
            SessionSelection {
                key: Some("one".into()),
                target: SessionTarget::Harness,
                harness: HarnessId::Claude,
                session_id: Some(wt_harness::claude_session_id(&cwd, None)),
                live_slot: Some(live_identity(&live)),
                managed_name: None,
                mode: SessionMode::Resume,
                live: true,
                seen_live: None,
            }
        };
        let running = async || {
            app.session_inventory(&fixture.ctx)
                .await
                .unwrap()
                .iter()
                .any(|slot| slot.name == "one")
        };

        let marked = start().await;
        let owner = wt_harness::close_marker::CloseOwner::take(&lock_dir).unwrap();
        app.tmux
            .set_option(
                &wt_tmux::OptionScope::Session("one".into()),
                wt_tmux::CLOSE_AFTER_COMPACT_OPTION,
                Some(&wt_harness::close_marker::marker(
                    crate::credentials::now_ms(),
                    owner.id(),
                )),
                cancel,
            )
            .await
            .unwrap();
        let began = std::time::Instant::now();
        let stopped = stop_session(&fixture.ctx, &marked).await.unwrap();
        let took = began.elapsed();
        assert_eq!(stopped, Some(true));
        assert!(took < std::time::Duration::from_secs(4), "took {took:?}");
        assert!(
            !running().await,
            "a compacting session survived a second ; d"
        );

        // Not marked: the idle close keeps it (its lock is held), and `; d`
        // stops it as it always has.
        let plain = start().await;
        let wait = std::time::Duration::from_secs(1);
        let mut brief = AppHarness::new(&fixture.ctx);
        brief.claude_sessions = brief.claude_sessions.with_close_lock_wait(wait);
        let began = std::time::Instant::now();
        let stopped = stop_session_with(&fixture.ctx, &brief, &plain)
            .await
            .unwrap();
        assert_eq!(stopped, Some(true));
        assert!(
            began.elapsed() >= wait,
            "the idle close was not tried first"
        );
        assert!(!running().await, "a kept session survived ; d");
        drop(owner);
    }

    /// Stops a test's own tmux server when the test ends, a panic included.
    struct KillServer(String);

    impl Drop for KillServer {
        fn drop(&mut self) {
            let _ = std::process::Command::new("tmux")
                .args(["-L", &self.0, "kill-server"])
                .stderr(std::process::Stdio::null())
                .status();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn session_identity_and_routes_do_not_scan_git_status() {
        use std::os::unix::fs::PermissionsExt;

        let mut fixture = crate::test_support::CommandFixture::new().await.unwrap();
        let root = fixture._root.path();
        let monitor = root.join("status-monitor");
        let calls = root.join("status-monitor.calls");
        std::fs::write(
            &monitor,
            "#!/bin/sh\nprintf status >> \"$0.calls\"\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&monitor, std::fs::Permissions::from_mode(0o700)).unwrap();
        let git = |args: &[&std::ffi::OsStr]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&fixture.ctx.cwd)
                .output()
                .unwrap();
            assert!(output.status.success(), "{:?}", output.stderr);
        };
        git(&[
            "config".as_ref(),
            "core.fsmonitor".as_ref(),
            monitor.as_os_str(),
        ]);
        // Prove the witness detects a status scan, including scans that ignore
        // status errors. Identity-only operations must never invoke it.
        git(&["status".as_ref(), "--porcelain=v2".as_ref()]);
        assert!(calls.exists());
        std::fs::remove_file(&calls).unwrap();
        std::sync::Arc::make_mut(&mut fixture.ctx.config)
            .tmux
            .socket = format!(
            "wt-session-identity-{}",
            root.file_name().unwrap().to_string_lossy()
        );
        let target = resolve_target(&fixture.ctx, Some("one"), SessionTarget::Harness)
            .await
            .unwrap();
        assert_eq!(target.slug, "one");
        let routes = super::super::AppHarness::new(&fixture.ctx)
            .routes(&fixture.ctx)
            .await
            .unwrap();
        assert!(routes.iter().any(|route| route.target.slug == "one"));
        assert!(!calls.exists(), "session routing scanned checkout contents");
        assert!(
            resolve_target(&fixture.ctx, Some("missing"), SessionTarget::Harness)
                .await
                .is_err()
        );
        fixture.close().await.unwrap();
    }

    #[test]
    fn only_a_session_with_no_turn_in_progress_is_idle() {
        use wt_harness::DerivedState as State;
        assert_eq!(
            idle_kind(Some(State::Waiting)),
            Some(wt_board::IdleKind::Finished)
        );
        assert_eq!(
            idle_kind(Some(State::Idle)),
            Some(wt_board::IdleKind::Finished)
        );
        assert_eq!(
            idle_kind(Some(State::Asking)),
            Some(wt_board::IdleKind::Asking)
        );
        for busy in [
            None,
            Some(State::Working),
            Some(State::Polling),
            Some(State::Unknown),
            Some(State::Abandoned),
        ] {
            assert_eq!(idle_kind(busy), None, "{busy:?}");
        }
    }

    /// The host closes a Claude Code session only on its live registry
    /// entry for the conversation the slot was launched on, under the locks
    /// its start and its senders hold; anything else is reported and left
    /// running. A tmux server of the fixture's own stands in for wt's, and
    /// this test process stands in for the live Claude.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_idle_claude_session_closes_only_on_its_live_status() {
        /// What wt's mod does with a settings read: claim it and answer
        /// with an empty prompt box.
        fn answer_settings(inbox: &std::path::Path) {
            for part in ["new", "cur", "tmp"] {
                let _ = std::fs::create_dir_all(inbox.join(part));
            }
            let _ = std::fs::write(
                inbox.join("ready"),
                r#"{"protocol":1,"steer":true,"settings":true}"#,
            );
            for entry in std::fs::read_dir(inbox.join("new"))
                .into_iter()
                .flatten()
                .flatten()
            {
                let name = entry.file_name().to_string_lossy().into_owned();
                let Some(id) = name.strip_suffix(".json") else {
                    continue;
                };
                if std::fs::rename(entry.path(), inbox.join("cur").join(&name)).is_ok() {
                    let _ = std::fs::write(
                        inbox.join("cur").join(format!("{id}.result")),
                        r#"{"settings":{"draftChars":0,"mode":"default","model":"m","sessionGrants":0}}"#,
                    );
                }
            }
        }

        use wt_board::IdleKind::{Asking, Finished};
        let mut fixture = crate::test_support::CommandFixture::new().await.unwrap();
        std::sync::Arc::make_mut(&mut fixture.ctx.config)
            .tmux
            .socket = format!(
            "wt-idle-close-{}",
            fixture._root.path().file_name().unwrap().to_string_lossy()
        );
        let cancel = &fixture.ctx.cancellation;
        let app = AppHarness::isolated(&fixture.ctx);
        let _server = KillServer(fixture.ctx.config.tmux.socket.clone());
        let agent = resolve_target(&fixture.ctx, Some("one"), SessionTarget::Harness)
            .await
            .unwrap();
        let cwd = std::fs::canonicalize(&agent.cwd).unwrap();
        // Each pane runs a process whose program is `claude`, as Claude Code's
        // does, under whatever wrapper the pane puts around it.
        let primary = wt_tmux::CreateSession {
            name: "one".into(),
            cwd: fixture.ctx.cwd.clone(),
            command: vec![
                "bash".into(),
                "-c".into(),
                "exec -a claude sleep 300".into(),
            ],
            width: None,
            height: None,
        };
        app.tmux.create_session(&primary, cancel).await.unwrap();
        let live = app
            .session_inventory(&fixture.ctx)
            .await
            .unwrap()
            .into_iter()
            .find(|slot| slot.name == "one")
            .unwrap();
        let launched = wt_harness::claude_session_id(&cwd, None);
        let shown = SessionSelection {
            key: Some("one".into()),
            target: SessionTarget::Harness,
            harness: HarnessId::Claude,
            session_id: Some(launched.clone()),
            live_slot: Some(live_identity(&live)),
            managed_name: None,
            mode: SessionMode::Resume,
            live: true,
            seen_live: None,
        };
        let running = async || {
            app.session_inventory(&fixture.ctx)
                .await
                .unwrap()
                .iter()
                .any(|slot| slot.id == live.id)
        };
        let registry = fixture.ctx.home.join(".claude").join("sessions");
        std::fs::create_dir_all(&registry).unwrap();
        // wt's mod in each slot, reporting an empty prompt box.
        let cache_dir =
            wt_harness::ClaudePaths::new(&fixture.ctx.home, &fixture.ctx.config.paths.cache_root)
                .cache_dir;
        let mods = tokio::spawn(async move {
            loop {
                for name in ["one", "one~srv"] {
                    answer_settings(&wt_harness::claude_inbox_dir(&cache_dir, name));
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        });
        // The registry names the live Claude Code by its pid: the `claude`
        // process in the slot's pane.
        let agent_in = async |slot: &wt_tmux::SessionInfo| {
            let pane = app
                .tmux
                .list_panes(&slot.id, cancel)
                .await
                .unwrap()
                .iter()
                .find_map(|pane| pane.pid)
                .unwrap();
            for _ in 0..50 {
                let processes =
                    wt_harness::process_tree::list_processes(&fixture.ctx.processes, cancel)
                        .await
                        .unwrap();
                let mut tree = vec![pane];
                let mut index = 0;
                while index < tree.len() {
                    let parent = tree[index];
                    tree.extend(
                        processes
                            .iter()
                            .filter(|row| row.ppid == parent)
                            .map(|row| row.pid),
                    );
                    index += 1;
                }
                if let Some(row) = processes.iter().find(|row| {
                    tree.contains(&row.pid)
                        && wt_harness::process_tree::program(&row.args) == "claude"
                }) {
                    return row.pid;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            panic!("no claude process in {}", slot.name)
        };
        let pane_pid = agent_in(&live).await;
        let entry = registry.join(format!("{pane_pid}.json"));
        let register = |session_id: &str, status: &str| {
            std::fs::write(
                &entry,
                serde_json::json!({"pid": pane_pid,
                    "sessionId": session_id, "cwd": cwd, "name": "one",
                    "status": status, "startedAt": 1, "updatedAt": 2})
                .to_string(),
            )
            .unwrap();
        };
        let kept = |why: &str| IdleClose::Kept(why.into());
        let close = async |selection: &SessionSelection, seen| {
            close_idle_session_with(&fixture.ctx, &app, selection, seen, CloseCause::Person)
                .await
                .unwrap()
        };

        // Replaced since the board showed it: another tmux identity.
        let mut replaced = shown.clone();
        replaced.live_slot = Some(LiveSessionIdentity {
            id: live.id.clone(),
            created_at: live.created_at + 1,
        });
        assert_eq!(
            close(&replaced, Finished).await,
            kept("replaced since the board showed it")
        );
        // Not registered (still starting, or started outside wt): its
        // transcript, absent here, would read as waiting. Unknown is kept.
        assert_eq!(
            close(&shown, Finished).await,
            kept("state unknown: Claude Code has not registered it")
        );
        // Busy after `/clear`: the live process registers another sessionId.
        // Its current conversation decides, as on the board; a lookup by the
        // launch id would miss it and read the old conversation.
        register("after-clear", "busy");
        assert_eq!(close(&shown, Finished).await, kept("working"));
        register(&launched, "busy");
        assert_eq!(close(&shown, Finished).await, kept("working"));
        // A background command still running after the turn: `shell`.
        register(&launched, "shell");
        assert_eq!(
            close(&shown, Finished).await,
            kept("running background work")
        );
        // Idle, but a sender is typing a message into it.
        register(&launched, "idle");
        let lock_dir = fixture.ctx.config.paths.cache_root.join("locks");
        let sending = FileLock::try_acquire(
            &lock_dir,
            &wt_harness::locks::claude_send_lock_key("one"),
            "test sender",
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            close(&shown, Finished).await,
            kept("a message is being delivered")
        );
        drop(sending);
        // A start or stop of the slot holds its session lock.
        let starting = FileLock::try_acquire(
            &lock_dir,
            &wt_harness::locks::claude_session_lock_key("one"),
            "test start",
        )
        .await
        .unwrap()
        .unwrap();
        let mut brief = app.clone();
        brief.claude_sessions = brief
            .claude_sessions
            .with_close_lock_wait(std::time::Duration::from_millis(300));
        assert_eq!(
            close_idle_session_with(&fixture.ctx, &brief, &shown, Finished, CloseCause::Person)
                .await
                .unwrap(),
            kept("it is starting or stopping")
        );
        drop(starting);
        // Only a finished turn closes: a question or approval prompt is an
        // open turn, found now or carried by the confirmation.
        assert_eq!(
            close(&shown, Asking).await,
            kept("waiting on a question or approval")
        );
        register(&launched, "waiting");
        assert_eq!(close(&shown, Finished).await, kept("waiting on a prompt"));
        register(&launched, "idle");
        // Without wt's hooks, a conversation that ever scheduled a wake it
        // did not cancel may wake by itself; with them, the last stopped
        // turn's crons say so.
        let transcript = wt_harness::session_jsonl_path(&fixture.ctx.home, &cwd, &launched);
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(
            &transcript,
            serde_json::json!({"type": "assistant", "message": {"content": [
                {"type": "tool_use", "id": "t1", "name": "ScheduleWakeup", "input": {}}]}})
            .to_string()
                + "\n",
        )
        .unwrap();
        assert_eq!(
            close(&shown, Finished).await,
            kept("may have a scheduled wake (launched without wt's hooks)")
        );
        // A conversation read whole with no scheduling tool use proves none.
        std::fs::write(&transcript, "{\"type\":\"user\"}\n").unwrap();
        let hooks = wt_harness::claude_hooks::hook_state_dir(&fixture.ctx.config.paths.cache_root);
        let stop = |crons: serde_json::Value| {
            wt_harness::claude_hooks::record(
                &hooks,
                serde_json::json!({"hook_event_name": "Stop", "session_id": launched,
                    "background_tasks": [], "session_crons": crons})
                .to_string()
                .as_bytes(),
                pane_pid,
                1,
            )
            .unwrap();
        };
        stop(serde_json::json!([{"id": "c1", "recurring": true}]));
        assert_eq!(close(&shown, Finished).await, kept("has a scheduled wake"));
        stop(serde_json::json!([]));
        // The rest of this test is about sessions launched without hooks.
        std::fs::remove_dir_all(&hooks).unwrap();
        // Someone has a terminal on it, idle or not.
        let mut client = std::process::Command::new("tmux")
            .args(["-L", &fixture.ctx.config.tmux.socket])
            .args(["-C", "attach-session", "-t", "=one"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        for _ in 0..100 {
            let listed = app.session_inventory(&fixture.ctx).await.unwrap();
            if listed
                .iter()
                .any(|slot| slot.id == live.id && slot.attached_clients > 0)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let attached = close(&shown, Finished).await;
        let _ = client.kill();
        let _ = client.wait();
        assert_eq!(attached, kept("a terminal is attached"));
        for _ in 0..100 {
            let listed = app.session_inventory(&fixture.ctx).await.unwrap();
            if listed.iter().all(|slot| slot.attached_clients == 0) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        // Its turn ended on a background command (`wt wait` and the like):
        // the registry says idle, and the command would be killed with it.
        // The pane's process stands in for Claude Code (its argv0 is
        // `claude`) and for its registry entry.
        let background = wt_tmux::CreateSession {
            name: "one~bg".into(),
            cwd: fixture.ctx.cwd.clone(),
            command: vec![
                "bash".into(),
                "-c".into(),
                "exec -a claude bash -c \"sh -c 'sleep 301; :' & wait\"".into(),
            ],
            width: None,
            height: None,
        };
        app.tmux.create_session(&background, cancel).await.unwrap();
        let bg = app
            .session_inventory(&fixture.ctx)
            .await
            .unwrap()
            .into_iter()
            .find(|slot| slot.name == "one~bg")
            .unwrap();
        let pane_pid = agent_in(&bg).await;
        let bg_id = wt_harness::claude_session_id(&cwd, Some("bg"));
        // Its conversation, read whole, scheduled nothing.
        let bg_transcript = wt_harness::session_jsonl_path(&fixture.ctx.home, &cwd, &bg_id);
        std::fs::create_dir_all(bg_transcript.parent().unwrap()).unwrap();
        std::fs::write(&bg_transcript, "{\"type\":\"user\"}\n").unwrap();
        std::fs::write(
            registry.join(format!("{pane_pid}.json")),
            serde_json::json!({"pid": pane_pid, "sessionId": bg_id, "cwd": cwd,
                "name": "one~bg", "status": "idle", "startedAt": 1, "updatedAt": 2})
            .to_string(),
        )
        .unwrap();
        let shown_bg = SessionSelection {
            session_id: Some(bg_id),
            live_slot: Some(live_identity(&bg)),
            managed_name: Some("bg".into()),
            ..shown.clone()
        };
        let mut found = None;
        for _ in 0..50 {
            found = Some(close(&shown_bg, Finished).await);
            if found == Some(kept("running sleep 301")) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(found, Some(kept("running sleep 301")));
        assert!(
            app.session_inventory(&fixture.ctx)
                .await
                .unwrap()
                .iter()
                .any(|slot| slot.id == bg.id),
            "a session waiting on its background command was closed"
        );
        // A named session that has ended is reported, not an error.
        let mut ended = shown.clone();
        ended.managed_name = Some("ended".into());
        ended.session_id = Some(wt_harness::claude_session_id(&cwd, Some("ended")));
        assert_eq!(close(&ended, Finished).await, IdleClose::Gone);
        // The manager and slot sessions are refused outright.
        let mut manager = shown.clone();
        manager.managed_name = Some(wt_board::IDLE_MANAGER_NAME.into());
        assert!(
            close_idle_session_with(&fixture.ctx, &app, &manager, Finished, CloseCause::Person)
                .await
                .is_err()
        );
        let mut slot = shown.clone();
        slot.target = SessionTarget::WtSource;
        assert!(
            close_idle_session_with(&fixture.ctx, &app, &slot, Finished, CloseCause::Person)
                .await
                .is_err()
        );
        assert!(running().await, "a session that was kept was closed");
        // The registry names a live process that is not in this slot's pane
        // (this test process): the agent is not found, nothing is known.
        std::fs::remove_file(&entry).unwrap();
        let elsewhere = registry.join(format!("{}.json", std::process::id()));
        std::fs::write(
            &elsewhere,
            serde_json::json!({"pid": std::process::id(), "sessionId": launched, "cwd": cwd,
                "name": "one", "status": "idle", "startedAt": 1, "updatedAt": 2})
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            close(&shown, Finished).await,
            kept("state unknown: the agent is not in its pane")
        );
        std::fs::remove_file(&elsewhere).unwrap();
        register(&launched, "idle");
        // Idle by its registry, but one of its background agents has not
        // finished and is writing: kept.
        let subagents = wt_harness::project_dir(&fixture.ctx.home, &cwd)
            .join(&launched)
            .join("subagents");
        std::fs::create_dir_all(&subagents).unwrap();
        std::fs::write(subagents.join("agent-a1.meta.json"), r#"{"agentType":"x"}"#).unwrap();
        std::fs::write(subagents.join("agent-a1.jsonl"), "{}\n").unwrap();
        assert_eq!(
            close(&shown, Finished).await,
            kept("a background agent is running")
        );
        std::fs::write(
            subagents.join("agent-a1.meta.json"),
            r#"{"agentType":"x","finished":true}"#,
        )
        .unwrap();
        // A slot whose only child is an MCP server the checkout configures
        // (its `.mcp.json`) is idle and closes.
        std::fs::write(
            agent.cwd.join(".mcp.json"),
            r#"{"mcpServers":{"local":{"command":"sleep","args":["310"]}}}"#,
        )
        .unwrap();
        let served = wt_tmux::CreateSession {
            name: "one~srv".into(),
            cwd: fixture.ctx.cwd.clone(),
            command: vec![
                "bash".into(),
                "-c".into(),
                "exec -a claude bash -c 'sleep 310 & wait'".into(),
            ],
            width: None,
            height: None,
        };
        app.tmux.create_session(&served, cancel).await.unwrap();
        let srv = app
            .session_inventory(&fixture.ctx)
            .await
            .unwrap()
            .into_iter()
            .find(|slot| slot.name == "one~srv")
            .unwrap();
        let srv_pid = agent_in(&srv).await;
        let srv_id = wt_harness::claude_session_id(&cwd, Some("srv"));
        let srv_transcript = wt_harness::session_jsonl_path(&fixture.ctx.home, &cwd, &srv_id);
        std::fs::create_dir_all(srv_transcript.parent().unwrap()).unwrap();
        std::fs::write(&srv_transcript, "{\"type\":\"user\"}\n").unwrap();
        std::fs::write(
            registry.join(format!("{srv_pid}.json")),
            serde_json::json!({"pid": srv_pid, "sessionId": srv_id, "cwd": cwd,
                "name": "one~srv", "status": "idle", "startedAt": 1, "updatedAt": 2})
            .to_string(),
        )
        .unwrap();
        let shown_srv = SessionSelection {
            session_id: Some(srv_id),
            live_slot: Some(live_identity(&srv)),
            managed_name: Some("srv".into()),
            ..shown.clone()
        };
        let mut served_close = None;
        for _ in 0..50 {
            served_close = Some(close(&shown_srv, Finished).await);
            if served_close == Some(IdleClose::Closed(Finished)) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(served_close, Some(IdleClose::Closed(Finished)));
        std::fs::remove_file(agent.cwd.join(".mcp.json")).unwrap();
        // Its live registry entry, for the conversation `;` resumes, says
        // its turn is over, and nothing else holds it: it closes.
        assert_eq!(close(&shown, Finished).await, IdleClose::Closed(Finished));
        assert!(!running().await);
        mods.abort();

        let _ = app.tmux.kill_server(cancel).await;
        fixture.close().await.unwrap();
    }

    /// Restack's "has the agent moved since the handoff" check reads no
    /// history of a hidden harness.
    #[tokio::test]
    async fn a_hidden_harness_is_not_read_for_last_activity() {
        let mut fixture = crate::test_support::CommandFixture::new().await.unwrap();
        let database = fixture._root.path().join("opencode.db");
        std::fs::write(&database, "not a database").unwrap();
        let agent = resolve_target(&fixture.ctx, Some("one"), SessionTarget::Harness)
            .await
            .unwrap();
        let read = |ctx: &AppContext| {
            let mut app = AppHarness::new(ctx);
            let cache_root = &ctx.config.paths.cache_root;
            app.service = wt_harness::HarnessService::new(
                wt_harness::ClaudePaths::new(&ctx.home, cache_root),
                wt_harness::OpenCodePaths::new(&ctx.home, cache_root)
                    .with_database(database.clone()),
                ctx.processes.clone(),
                app.tmux.clone(),
            );
            app
        };
        let shown = read(&fixture.ctx);
        let error = latest_activity_ms(&fixture.ctx, &shown, &agent, &[])
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("Opencode sessions"),
            "{error:#}"
        );
        std::sync::Arc::make_mut(&mut fixture.ctx.config)
            .harness
            .hidden
            .insert(HarnessId::Opencode);
        let hidden = read(&fixture.ctx);
        assert_eq!(
            latest_activity_ms(&fixture.ctx, &hidden, &agent, &[])
                .await
                .unwrap(),
            None
        );
    }

    /// OpenCode: kept while a send holds the slot, kept without the
    /// harness's own live status, and a Ctrl+D the pane ignores is not
    /// reported as a close.
    #[tokio::test(flavor = "multi_thread")]
    async fn opencode_closes_only_on_live_status_and_an_exited_pane() {
        use wt_board::IdleKind::Finished;
        let mut fixture = crate::test_support::CommandFixture::new().await.unwrap();
        std::sync::Arc::make_mut(&mut fixture.ctx.config)
            .tmux
            .socket = format!(
            "wt-idle-eof-{}",
            fixture._root.path().file_name().unwrap().to_string_lossy()
        );
        let cancel = &fixture.ctx.cancellation;
        let app = AppHarness::isolated(&fixture.ctx);
        let _server = KillServer(fixture.ctx.config.tmux.socket.clone());
        let agent = resolve_target(&fixture.ctx, Some("one"), SessionTarget::Harness)
            .await
            .unwrap();
        let lock_dir = fixture.ctx.config.paths.cache_root.join("locks");
        let start = |name: &'static str, command: Vec<String>| {
            let app = app.clone();
            let cwd = fixture.ctx.cwd.clone();
            async move {
                app.tmux
                    .create_session_with_options(
                        &wt_tmux::CreateSession {
                            name: name.into(),
                            cwd,
                            command,
                            width: None,
                            height: None,
                        },
                        &[("@wt-harness-session-id", "thread")],
                        cancel,
                    )
                    .await
                    .unwrap();
            }
        };
        // A keeper holds the server, so its session ids stay unique.
        let sleep = || vec!["sleep".to_owned(), "300".to_owned()];
        start("keeper", sleep()).await;
        start("one-opencode", sleep()).await;
        let shown = |live: &wt_tmux::SessionInfo| SessionSelection {
            key: Some("one".into()),
            target: SessionTarget::Harness,
            harness: HarnessId::Opencode,
            session_id: Some("thread".into()),
            live_slot: Some(live_identity(live)),
            managed_name: None,
            mode: SessionMode::Resume,
            live: true,
            seen_live: None,
        };
        let slot = || async {
            app.session_inventory(&fixture.ctx)
                .await
                .unwrap()
                .into_iter()
                .find(|slot| slot.name == "one-opencode")
                .unwrap()
        };
        let live = slot().await;
        let opencode = shown(&live);
        let key = wt_harness::locks::opencode_send_lock_key("one-opencode");
        let sending = FileLock::try_acquire(&lock_dir, &key, "test sender")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            close_idle_session_with(&fixture.ctx, &app, &opencode, Finished, CloseCause::Person)
                .await
                .unwrap(),
            IdleClose::Kept("a message is being delivered".into())
        );
        drop(sending);
        // Nothing here says what the live TUI is doing.
        assert!(matches!(
            close_idle_session_with(&fixture.ctx, &app, &opencode, Finished, CloseCause::Person)
                .await
                .unwrap(),
            IdleClose::Kept(why) if why.starts_with("state unknown")
        ));
        // A command under the agent keeps it, whatever its status said.
        start(
            "two-opencode",
            vec![
                "bash".into(),
                "-c".into(),
                "exec -a opencode bash -c \"sh -c 'sleep 302; :' & wait\"".into(),
            ],
        )
        .await;
        let busy = app
            .session_inventory(&fixture.ctx)
            .await
            .unwrap()
            .into_iter()
            .find(|slot| slot.name == "two-opencode")
            .unwrap();
        let mut work = None;
        for _ in 0..50 {
            work = background_work(&fixture.ctx, &app, &busy, HarnessId::Opencode)
                .await
                .unwrap();
            if work.as_deref() == Some("running sleep 302") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(work.as_deref(), Some("running sleep 302"));
        // An agent with nothing under it runs nothing.
        start(
            "three-opencode",
            vec![
                "bash".into(),
                "-c".into(),
                "exec -a opencode sleep 303".into(),
            ],
        )
        .await;
        let quiet = app
            .session_inventory(&fixture.ctx)
            .await
            .unwrap()
            .into_iter()
            .find(|slot| slot.name == "three-opencode")
            .unwrap();
        let mut work = Some(String::new());
        for _ in 0..50 {
            work = background_work(&fixture.ctx, &app, &quiet, HarnessId::Opencode)
                .await
                .unwrap();
            if work.is_none() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(work, None);
        // Past the checks, Ctrl+D: `sleep` ignores it, `cat` exits.
        assert_eq!(
            close_by_eof(&fixture.ctx, &app, &agent, &opencode, &live, Finished)
                .await
                .unwrap(),
            IdleClose::Kept("it did not exit on Ctrl+D and is still running".into())
        );
        app.tmux.kill_session_id(&live.id, cancel).await.unwrap();
        start("one-opencode", vec!["cat".into()]).await;
        let live = slot().await;
        assert_eq!(
            close_by_eof(&fixture.ctx, &app, &agent, &shown(&live), &live, Finished)
                .await
                .unwrap(),
            IdleClose::Closed(Finished)
        );
        let after = app.session_inventory(&fixture.ctx).await.unwrap();
        assert!(!after.iter().any(|slot| slot.name == "one-opencode"));

        let _ = app.tmux.kill_server(cancel).await;
        fixture.close().await.unwrap();
    }

    /// A restack waits for no agent: with no session it holds the
    /// checkout's gate (so no delivery starts one mid-restack); a Claude Code
    /// session whose registry says it works, or that asks a question, blocks
    /// it with why, and one whose turn is over does not.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_restack_holds_idle_agents_and_is_refused_by_a_working_one() {
        let mut fixture = crate::test_support::CommandFixture::new().await.unwrap();
        std::sync::Arc::make_mut(&mut fixture.ctx.config)
            .tmux
            .socket = format!(
            "wt-idle-restack-{}",
            fixture._root.path().file_name().unwrap().to_string_lossy()
        );
        let cancel = &fixture.ctx.cancellation;
        let app = AppHarness::isolated(&fixture.ctx);
        let _server = KillServer(fixture.ctx.config.tmux.socket.clone());
        let lock_dir = fixture.ctx.config.paths.cache_root.join("locks");
        let held = hold_idle_agents_with(&fixture.ctx, &app, "one", IDLE_LOCK_WAIT)
            .await
            .unwrap()
            .expect("no session is at work");
        assert!(held.attached.is_empty());
        // Every delivery into the checkout is refused for the restack, and
        // another checkout's are not.
        assert!(
            wt_harness::locks::CheckoutGate::enter(&lock_dir, "one")
                .unwrap()
                .is_none()
        );
        assert!(
            wt_harness::locks::CheckoutGate::enter(&lock_dir, "two")
                .unwrap()
                .is_some()
        );
        drop(held);
        // A Claude Code session whose registry entry says busy, then asking,
        // then idle.
        let agent = resolve_target(&fixture.ctx, Some("one"), SessionTarget::Harness)
            .await
            .unwrap();
        let cwd = std::fs::canonicalize(&agent.cwd).unwrap();
        app.tmux
            .create_session(
                &wt_tmux::CreateSession {
                    name: "one".into(),
                    cwd: fixture.ctx.cwd.clone(),
                    command: vec![
                        "bash".into(),
                        "-c".into(),
                        "exec -a claude sleep 300".into(),
                    ],
                    width: None,
                    height: None,
                },
                cancel,
            )
            .await
            .unwrap();
        let live = app
            .tmux
            .list_sessions(cancel)
            .await
            .unwrap()
            .into_iter()
            .find(|session| session.name == "one")
            .unwrap();
        let pane = app.tmux.list_panes(&live.id, cancel).await.unwrap()[0]
            .pid
            .unwrap();
        // The pane may run under wt's supervisor, and bash takes a moment to
        // exec: the registry names the `claude` process itself.
        let mut agent_pid = None;
        for _ in 0..50 {
            let processes =
                wt_harness::process_tree::list_processes(&fixture.ctx.processes, cancel)
                    .await
                    .unwrap();
            let mut under = vec![pane];
            let mut at = 0;
            while at < under.len() {
                let parent = under[at];
                under.extend(
                    processes
                        .iter()
                        .filter(|row| row.ppid == parent && row.pid != parent)
                        .map(|row| row.pid),
                );
                at += 1;
            }
            agent_pid = processes
                .iter()
                .find(|row| under.contains(&row.pid) && row.args.starts_with("claude"))
                .map(|row| row.pid);
            if agent_pid.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        }
        let pane = agent_pid.expect("a claude process under the pane");
        // Its conversation, read whole, scheduled nothing.
        let transcript = wt_harness::session_jsonl_path(
            &fixture.ctx.home,
            &cwd,
            &wt_harness::claude_session_id(&cwd, None),
        );
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(&transcript, "{\"type\":\"user\"}\n").unwrap();
        let registry = fixture.ctx.home.join(".claude").join("sessions");
        std::fs::create_dir_all(&registry).unwrap();
        let register = |status: &str| {
            std::fs::write(
                registry.join(format!("{pane}.json")),
                serde_json::json!({"pid": pane,
                    "sessionId": wt_harness::claude_session_id(&cwd, None), "cwd": cwd,
                    "name": "one", "status": status, "startedAt": 1, "updatedAt": 2})
                .to_string(),
            )
            .unwrap();
        };
        let check = || hold_idle_agents_with(&fixture.ctx, &app, "one", IDLE_LOCK_WAIT);
        register("busy");
        assert_eq!(
            check().await.unwrap().err().as_deref(),
            Some("one: working")
        );
        register("waiting");
        assert_eq!(
            check().await.unwrap().err().as_deref(),
            Some("one: waiting on a prompt")
        );
        register("idle");
        let held = check().await.unwrap().expect("a finished turn lets it run");
        drop(held);
        std::fs::remove_dir_all(&registry).unwrap();
        app.tmux.kill_session("one", cancel).await.unwrap();
        // So does a delivery holding the checkout's gate. A child another
        // test forks can carry the last hold's descriptor until it execs.
        let mut delivering = None;
        for _ in 0..50 {
            delivering = wt_harness::locks::CheckoutGate::enter(&lock_dir, "one").unwrap();
            if delivering.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        }
        let delivering = delivering.expect("the gate is free once the restack ends");
        let soon = std::time::Duration::from_millis(300);
        assert_eq!(
            hold_idle_agents_with(&fixture.ctx, &app, "one", soon)
                .await
                .unwrap()
                .err()
                .as_deref(),
            Some("one: a delivery or action start is in progress")
        );
        drop(delivering);
        fixture.close().await.unwrap();
    }

    #[test]
    fn idle_needs_the_live_processs_own_current_status() {
        use wt_harness::DerivedState as State;
        let session = |state, live_status, queued| HarnessSession {
            display_name: String::new(),
            session_id: "id".into(),
            tmux_session_name: "one-opencode".into(),
            last_active_ms: None,
            is_live: true,
            extras: wt_harness::HarnessExtras {
                derived_state: Some(state),
                live_status,
                queued,
                ..Default::default()
            },
        };
        let unknown = Err("state unknown: no live status from its process");
        assert_eq!(idle_now(None, wt_core::SessionState::close_kept), unknown);
        // A transcript that says the turn ended is not the live process.
        assert_eq!(
            idle_now(
                Some(&session(State::Waiting, false, 0)),
                wt_core::SessionState::close_kept
            ),
            unknown
        );
        assert_eq!(
            idle_now(
                Some(&session(State::Waiting, true, 0)),
                wt_core::SessionState::close_kept
            ),
            Ok(wt_board::IdleKind::Finished)
        );
        assert_eq!(
            idle_now(
                Some(&session(State::Asking, true, 0)),
                wt_core::SessionState::close_kept
            ),
            Ok(wt_board::IdleKind::Asking)
        );
        assert_eq!(
            idle_now(
                Some(&session(State::Waiting, true, 1)),
                wt_core::SessionState::close_kept
            ),
            Err("a message is queued for it")
        );
        assert_eq!(
            idle_now(
                Some(&session(State::Working, true, 0)),
                wt_core::SessionState::close_kept
            ),
            Err("working now")
        );
        assert_eq!(
            idle_now(
                Some(&session(State::Polling, true, 0)),
                wt_core::SessionState::close_kept
            ),
            Err("running a command now")
        );
        assert_eq!(
            idle_now(
                Some(&session(State::Unknown, true, 0)),
                wt_core::SessionState::close_kept
            ),
            Err("state unknown")
        );
        // A harness's own classification decides with the shared rule: an
        // errored turn with nothing pending is kept by `C` and passes `S`,
        // whichever harness it is.
        let mut errored = session(State::Waiting, true, 0);
        errored.extras.session_state = Some(wt_core::SessionState {
            activity: wt_core::session_state::Activity::Errored {
                error: wt_core::session_state::ErrorKind::Server,
            },
            pending: wt_core::session_state::Pending::NONE,
            attention: Default::default(),
            source: wt_core::session_state::StateSource::Live,
            as_of: None,
        });
        assert_eq!(
            idle_now(Some(&errored), wt_core::SessionState::close_kept),
            Err("stopped on an error")
        );
        assert_eq!(
            idle_now(Some(&errored), wt_core::SessionState::restack_blocks),
            Ok(wt_board::IdleKind::Finished)
        );
    }

    fn info(name: &str, session_id: Option<&str>) -> wt_tmux::SessionInfo {
        wt_tmux::SessionInfo {
            name: name.into(),
            id: "$1".into(),
            created_at: 0,
            attached_clients: 0,
            window_count: 1,
            harness_session_id: session_id.map(str::to_owned),
            close_requested_at: None,
            close_owner: None,
        }
    }

    #[tokio::test]
    async fn moved_live_slot_refuses_with_a_stale_reply() {
        let fixture = crate::test_support::CommandFixture::new().await.unwrap();
        let agent = resolve_target(&fixture.ctx, Some("one"), SessionTarget::Harness)
            .await
            .unwrap();
        let selection = SessionSelection {
            key: Some("one".into()),
            target: SessionTarget::Harness,
            harness: HarnessId::Opencode,
            session_id: Some("exact".into()),
            live_slot: Some(LiveSessionIdentity {
                id: "$1".into(),
                created_at: 0,
            }),
            managed_name: None,
            mode: SessionMode::Resume,
            live: true,
            seen_live: None,
        };
        // The same slot name, recreated under a new tmux identity.
        let mut replaced = info("one-opencode", Some("exact"));
        replaced.id = "$2".into();
        let error = validate_live_selection(&agent, &selection, &replaced).unwrap_err();
        assert!(crate::host_errors::error_reply(&error).stale);
        // The selected conversation moved to another live slot identity.
        let mut current = info("one-opencode", Some("other"));
        current.id = "$1".into();
        let error = validate_live_selection(&agent, &selection, &current).unwrap_err();
        assert!(crate::host_errors::error_reply(&error).stale);
    }

    #[tokio::test]
    async fn new_session_beside_an_unseen_live_slot_is_stale() {
        let mut fixture = crate::test_support::CommandFixture::new().await.unwrap();
        std::sync::Arc::make_mut(&mut fixture.ctx.config)
            .tmux
            .socket = format!(
            "wt-unseen-slot-{}",
            fixture._root.path().file_name().unwrap().to_string_lossy()
        );
        let app = AppHarness::new(&fixture.ctx);
        app.tmux
            .create_session(
                &wt_tmux::CreateSession {
                    name: "one-opencode".into(),
                    cwd: fixture.ctx.cwd.clone(),
                    command: vec!["sleep".into(), "30".into()],
                    width: None,
                    height: None,
                },
                &fixture.ctx.cancellation,
            )
            .await
            .unwrap();
        let slot = app
            .session_inventory(&fixture.ctx)
            .await
            .unwrap()
            .into_iter()
            .find(|slot| slot.name == "one-opencode")
            .unwrap();
        let selection = |shown: Vec<String>| SessionSelection {
            key: Some("one".into()),
            target: SessionTarget::Harness,
            harness: HarnessId::Opencode,
            session_id: None,
            live_slot: None,
            managed_name: None,
            mode: SessionMode::New,
            live: false,
            seen_live: Some(wt_board::Seen(shown)),
        };
        // The picker came from a board without this slot: reopen, never start.
        let unseen = prepare_session(&fixture.ctx, &selection(Vec::new())).await;
        // Seen and still chosen: the ordinary live-slot refusal applies.
        let seen = prepare_session(&fixture.ctx, &selection(vec![slot.id.clone()])).await;
        app.tmux
            .kill_session("one-opencode", &fixture.ctx.cancellation)
            .await
            .unwrap();
        fixture.close().await.unwrap();
        assert!(crate::host_errors::error_reply(&unseen.err().unwrap()).stale);
        assert!(!crate::host_errors::error_reply(&seen.err().unwrap()).stale);
    }

    #[tokio::test]
    async fn cached_picker_keeps_live_slots_and_does_not_trust_old_conversation_identity() {
        let fixture = crate::test_support::CommandFixture::new().await.unwrap();
        let agent = resolve_target(&fixture.ctx, Some("one"), SessionTarget::Harness)
            .await
            .unwrap();
        let history = vec![crate::session_discovery::DiscoveredSession {
            key: crate::session_discovery::SessionKey {
                slug: "one".into(),
                harness: HarnessId::Opencode,
                session_id: "old".into(),
            },
            session: HarnessSession {
                display_name: "old history".into(),
                session_id: "old".into(),
                tmux_session_name: "one-opencode".into(),
                last_active_ms: Some(1),
                is_live: true,
                extras: Default::default(),
            },
        }];
        let live = vec![info("one-opencode", Some("new")), info("one~review", None)];
        let options = picker_entries(
            HarnessId::ALL.as_slice(),
            &agent,
            Some("one".into()),
            SessionTarget::Harness,
            &history,
            &live,
        );
        let old = options
            .iter()
            .find(|option| option.selection.session_id.as_deref() == Some("old"))
            .unwrap();
        assert!(!old.is_live);
        assert!(old.selection.live_slot.is_none());
        let current = options
            .iter()
            .find(|option| option.is_live && option.selection.harness == HarnessId::Opencode)
            .unwrap();
        assert!(current.selection.session_id.is_none());
        assert_eq!(current.selection.live_slot.as_ref().unwrap().id, "$1");
        assert!(
            options.iter().any(|option| option.is_live
                && option.selection.managed_name.as_deref() == Some("review"))
        );
        let cold = picker_entries(
            HarnessId::ALL.as_slice(),
            &agent,
            Some("one".into()),
            SessionTarget::Harness,
            &[],
            &live,
        );
        assert_eq!(cold.len(), 2);
        assert!(cold.iter().all(|option| option.is_live));
    }

    #[test]
    fn graceful_close_never_retargets_a_new_active_pane_or_restarted_process() {
        let before = wt_tmux::PaneInfo {
            title: String::new(),
            id: "%10".into(),
            session_name: "feature-opencode".into(),
            window_id: "@1".into(),
            window_index: 0,
            index: 0,
            active: true,
            pid: Some(100),
            current_path: PathBuf::from("/tmp"),
            width: 80,
            height: 24,
            dead: false,
        };
        let target = PaneTarget::id(&before.id);
        let mut other = before.clone();
        other.id = "%11".into();
        other.pid = Some(101);
        assert!(!same_pane_process(&before, &other));
        assert_eq!(target.as_str(), "%10");
        let mut restarted = before.clone();
        restarted.pid = Some(102);
        assert!(!same_pane_process(&before, &restarted));
        restarted.pid = before.pid;
        restarted.dead = true;
        assert!(!same_pane_process(&before, &restarted));
        let mut unfocused = before.clone();
        unfocused.active = false;
        assert!(same_pane_process(&before, &unfocused));
        let mut unknown = before.clone();
        unknown.pid = None;
        assert!(!same_pane_process(&unknown, &unknown));
    }

    #[test]
    fn unidentified_live_slot_is_explicit_and_never_assigned_a_conversation() {
        let slot = info("feature-opencode", None);
        let option = live_slot_option(
            SessionTarget::Harness,
            Some("feature".into()),
            HarnessId::Opencode,
            &slot,
        );
        assert!(option.is_live);
        assert!(option.selection.session_id.is_none());
        assert_eq!(
            option.display_name,
            "current session (conversation not identified)"
        );
        assert!(witness_matches(&option.selection, &slot));
        let mut replacement = slot.clone();
        replacement.id = "$2".into();
        assert!(!witness_matches(&option.selection, &replacement));
        replacement.id = slot.id.clone();
        replacement.created_at += 1;
        assert!(!witness_matches(&option.selection, &replacement));
        assert!(!slot_matches_selection(
            HarnessId::Opencode,
            &slot,
            "historical-thread"
        ));
        let wire = serde_json::to_value(&option.selection).unwrap();
        let restored: SessionSelection = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(restored, option.selection);
        let mut legacy = wire;
        legacy.as_object_mut().unwrap().remove("live_slot");
        let legacy: SessionSelection = serde_json::from_value(legacy).unwrap();
        assert!(legacy.live_slot.is_none());
    }

    #[test]
    fn identified_live_choice_captures_physical_witness() {
        let slot = info("feature-opencode", Some("thread-a"));
        let session = HarnessSession {
            session_id: "thread-a".into(),
            tmux_session_name: slot.name.clone(),
            display_name: "primary".into(),
            last_active_ms: None,
            is_live: false,
            extras: Default::default(),
        };
        let option = option_for(
            SessionTarget::Harness,
            None,
            HarnessId::Opencode,
            session,
            Some(&slot),
        );
        assert_eq!(option.selection.session_id.as_deref(), Some("thread-a"));
        assert_eq!(option.selection.live_slot, Some(live_identity(&slot)));
    }

    #[test]
    fn single_slot_resume_requires_exact_recorded_conversation_identity() {
        let live = info("feature-opencode", Some("session-a"));
        assert!(slot_matches_selection(
            HarnessId::Opencode,
            &live,
            "session-a"
        ));
        assert!(!slot_matches_selection(
            HarnessId::Opencode,
            &live,
            "session-b"
        ));
        assert!(!slot_matches_selection(
            HarnessId::Opencode,
            &info("feature-opencode", None),
            "session-a"
        ));
    }
}
