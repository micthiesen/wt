//! The effect of every `UiAction`, declared with an exhaustive match so a
//! new action cannot ship without deciding how it appears while pending.
use wt_core::Domain;
use wt_runtime::{Mutation, Target};

use super::{
    GithubChange, LayoutChange, LifecycleChange, MutationKind, RowChange, SETTLING_DOMAINS,
    UiMutation, row,
};
use crate::{Board, UiAction};

/// How an action affects what the board shows.
#[derive(Clone, Debug, PartialEq)]
pub enum Effect {
    /// Opens a prompt, reads, or acts outside wt's own data.
    ReadOnly,
    /// Changes data the board shows; tracked until a fetch confirms it.
    Mutation(UiMutation),
}

impl Effect {
    /// What the executing host refreshes after the action.
    pub fn domains(&self) -> &'static [Domain] {
        match self {
            Self::ReadOnly => &[],
            Self::Mutation(mutation) => mutation.domains(),
        }
    }

    /// The rows whose reads confirm the change, for a host whose source can
    /// read rows one at a time. `None` means the whole domain. Creation
    /// names no row before the host has resolved its key: the row is new, so
    /// listing the rows again is what shows it.
    pub fn rows(&self) -> Option<Vec<String>> {
        let Self::Mutation(mutation) = self else {
            return None;
        };
        if let MutationKind::Lifecycle(LifecycleChange::Create { resolved, .. }) = &mutation.kind {
            return Some(resolved.iter().cloned().collect());
        }
        mutation
            .confirming()
            .into_iter()
            .map(|target| target.key)
            .collect()
    }
}

impl UiAction {
    /// What a stale refusal of this action may have been about beyond the
    /// domains its effect writes: the facts its commit's witness carried.
    /// A palette run is refused when the pull request or the checkout the
    /// palette showed changed; a removal or a restack when the branch's
    /// landing, its base or the advertised origin did.
    pub fn witnessed(&self) -> &'static [Domain] {
        match self {
            UiAction::OnHost { action, .. } => action.witnessed(),
            UiAction::RunAction { .. } => &[Domain::Github, Domain::Git],
            UiAction::Restack { .. } => &[Domain::Github, Domain::Git, Domain::Metadata],
            UiAction::Remove { .. }
            | UiAction::CleanupTargets { .. }
            | UiAction::DismissFailedRemoval { .. }
            | UiAction::RestoreRemoved { .. } => &[
                Domain::Github,
                Domain::Git,
                Domain::Origin,
                Domain::Metadata,
            ],
            _ => &[],
        }
    }

    /// The effect of this action given the board the user is looking at.
    /// Direction-dependent actions (toggles) resolve against that board, so
    /// the request carries what the user saw rather than what the host's
    /// possibly older data says.
    pub fn effect(&self, board: &Board) -> Effect {
        effect(self, None, board)
    }
}

/// A change to one row, aimed at the host that row lives on.
fn on_row(
    board: &Board,
    host: &Option<String>,
    key: &str,
    kind: impl Into<MutationKind>,
) -> Effect {
    let host = row(board, key)
        .map(|row| row.host.clone())
        .unwrap_or_else(|| host.clone());
    Effect::Mutation(UiMutation {
        target: Target::row(host, key),
        kind: kind.into(),
    })
}

fn on_board(host: &Option<String>, kind: impl Into<MutationKind>) -> Effect {
    Effect::Mutation(UiMutation {
        target: Target::board(host.clone()),
        kind: kind.into(),
    })
}

fn unprojected(
    host: &Option<String>,
    key: Option<&str>,
    label: &'static str,
    domains: &'static [Domain],
) -> Effect {
    debug_assert!(
        domains
            .iter()
            .all(|domain| SETTLING_DOMAINS.contains(domain)),
        "{label} waits on a domain no source publishes"
    );
    Effect::Mutation(UiMutation {
        target: Target {
            host: host.clone(),
            key: key.map(str::to_owned),
        },
        kind: MutationKind::Unprojected { label, domains },
    })
}

fn effect(action: &UiAction, host: Option<String>, board: &Board) -> Effect {
    let host = &host;
    match action {
        UiAction::OnHost { host, action } => effect(action, host.clone(), board),
        UiAction::PrepareCreate { .. }
        | UiAction::ResolveCreation { .. }
        | UiAction::PrepareHardRefresh
        | UiAction::SetHistoryActive { .. }
        | UiAction::SetPerf { .. }
        | UiAction::PrepareRestoreRemoved { .. }
        | UiAction::OpenLink { .. }
        | UiAction::OpenSlotEditor { .. }
        | UiAction::PrepareGithub { .. }
        | UiAction::PrepareActions { .. }
        | UiAction::PrepareDevLogs { .. }
        // What a wt command changed is not known here; the host asks every
        // source to read again when it finishes.
        | UiAction::RunCommand { .. }
        | UiAction::PrepareSetAside { .. }
        | UiAction::PrepareSection { .. }
        | UiAction::PrepareDeleteSection { .. }
        | UiAction::Copy { .. }
        | UiAction::OpenEditor { .. }
        | UiAction::PrepareRoutines
        | UiAction::PrepareRemove { .. }
        | UiAction::PrepareStatus { .. }
        | UiAction::PrepareBase { .. }
        | UiAction::OpenUrl { .. }
        | UiAction::PrepareSessions { .. }
        | UiAction::PrepareHarnesses { .. }
        | UiAction::PrepareStopTerminal { .. }
        | UiAction::PrepareIdleSessions { .. }
        | UiAction::PrepareCloseIdleSessions { .. }
        | UiAction::PrepareRestackIdle { .. }
        | UiAction::PrepareRestackIdleConfirm { .. }
        | UiAction::DiscoverSessions { .. }
        | UiAction::ReadPullRequest { .. } => Effect::ReadOnly,
        UiAction::HardRefresh => unprojected(host, None, "refreshing", &[]),
        UiAction::SetAttentionSeen { at_ms } => {
            on_board(host, LayoutChange::AttentionSeen { at_ms: *at_ms })
        }
        // A toggle resolves against what the user saw: its witness when it
        // carries one, else the board it is resolved against.
        UiAction::ToggleAutomations {
            key: Some(key),
            seen,
        } => {
            let paused = seen.as_ref().map_or_else(
                || row(board, key).is_some_and(|row| row.automations_paused),
                |seen| seen.0,
            );
            on_row(board, host, key, RowChange::Automations { paused: !paused })
        }
        UiAction::ToggleAutomations { key: None, seen } => on_board(
            host,
            RowChange::Automations {
                paused: !seen
                    .as_ref()
                    .map_or(board.automations_paused, |seen| seen.0),
            },
        ),
        UiAction::CancelAutomations => unprojected(host, None, "cancelling automations", &[]),
        UiAction::SetRoutine { change, .. } => unprojected(
            host,
            None,
            match change {
                crate::RoutineChange::Run => "asking for a routine run",
                crate::RoutineChange::Pause => "pausing a routine",
                crate::RoutineChange::Resume => "resuming a routine",
            },
            &[Domain::Metadata],
        ),
        UiAction::RestoreRemoved { key, .. } => unprojected(
            host,
            Some(key),
            "restoring",
            &[Domain::Git, Domain::Metadata],
        ),
        UiAction::ToggleRemovedAutomations { key, .. } => {
            unprojected(host, Some(key), "toggling automations", &[Domain::Metadata])
        }
        UiAction::PerfInvestigate { .. } => {
            unprojected(host, None, "sending investigation", &[Domain::Sessions])
        }
        UiAction::Restack { key } => unprojected(
            host,
            Some(key),
            "restacking",
            &[Domain::Actions, Domain::Git],
        ),
        UiAction::GithubMarkReady { key, .. } => on_row(board, host, key, GithubChange::MarkReady),
        UiAction::GithubSetAutoMerge { key, enable, .. } => on_row(
            board,
            host,
            key,
            GithubChange::AutoMerge { enable: *enable },
        ),
        UiAction::GithubShip { key, .. } => on_row(board, host, key, GithubChange::Ship),
        // Reads the failed run's log into an overlay; it writes nothing.
        UiAction::GithubFailedChecks { .. } => Effect::ReadOnly,
        UiAction::KillAction { .. } => {
            unprojected(host, None, "stopping action", &[Domain::Actions])
        }
        UiAction::RunAction { surface, .. } => {
            let key = match surface {
                crate::ActionSurface::Row { key } => Some(key.as_str()),
                _ => None,
            };
            unprojected(
                host,
                key,
                "starting action",
                &[Domain::Actions, Domain::Sessions],
            )
        }
        UiAction::FoldSection { key, folded } => on_board(
            host,
            LayoutChange::FoldSection {
                section: key.clone(),
                folded: *folded,
            },
        ),
        UiAction::SetLater { keys, aside } => on_board(
            host,
            LayoutChange::Later {
                rows: keys.clone(),
                aside: *aside,
            },
        ),
        UiAction::MoveSection { key, section, .. } => on_row(
            board,
            host,
            key,
            LayoutChange::MoveSection {
                section: section.clone(),
                burst: Default::default(),
            },
        ),
        UiAction::Reorder {
            key,
            section,
            down,
            step,
        } => {
            let change = LayoutChange::reorder(section, *down, step);
            match key {
                // The controller stores the layout of every row, a remote
                // host's included, so its own reads confirm the change from
                // the first press; a row's host never does.
                Some(key) => Effect::Mutation(UiMutation {
                    target: Target::row(host.clone(), key.clone()),
                    kind: change.into(),
                }),
                None => on_board(host, change),
            }
        }
        UiAction::DeleteSection { .. } => {
            unprojected(host, None, "deleting section", &[Domain::Metadata])
        }
        UiAction::RenameSection { old, new } => on_board(
            host,
            LayoutChange::RenameSection {
                old: old.clone(),
                new: new.clone(),
            },
        ),
        UiAction::CyclePrimary => on_board(host, RowChange::Primary { harness: None }),
        UiAction::SetTitle { key, title } => on_row(
            board,
            host,
            key,
            // Shown as the store saves it and the inventory cleans it, so
            // the edit settles on the first board that carries it.
            RowChange::Title {
                title: wt_core::sanitize_terminal_text(title.trim()),
            },
        ),
        UiAction::Create { input, placement } => on_board(
            host,
            LifecycleChange::Create {
                request_id: 0,
                input: input.clone(),
                resolved: None,
                placement: placement.clone(),
            },
        ),
        UiAction::CreateResolved { plan } => on_board(
            host,
            LifecycleChange::Create {
                request_id: 0,
                input: plan.branch.clone(),
                resolved: Some(plan.key.clone()),
                placement: None,
            },
        ),
        UiAction::Remove { key, .. } => on_row(
            board,
            host,
            key,
            LifecycleChange::Remove {
                keys: vec![key.clone()],
            },
        ),
        // The record leaves the board once a metadata fetch started after
        // acceptance no longer lists it; nothing is projected before that.
        UiAction::DismissFailedRemoval { key, .. } => unprojected(
            host,
            Some(key),
            "dismissing failed removal",
            &[Domain::Metadata],
        ),
        UiAction::CleanupTargets { targets } => on_board(
            host,
            LifecycleChange::Remove {
                keys: targets.iter().map(|target| target.key.clone()).collect(),
            },
        ),
        UiAction::SetStatus { key, state, .. } => {
            match state.as_deref().and_then(wt_core::resolve_work_state) {
                Some(state) => on_row(board, host, key, RowChange::Status { state }),
                None => unprojected(host, Some(key), "updating status", &[Domain::Metadata]),
            }
        }
        UiAction::SetBase { key, base, .. } => {
            on_row(board, host, key, RowChange::Base { base: base.clone() })
        }
        UiAction::SetIssueOverride { key, issue_id } => on_row(
            board,
            host,
            key,
            RowChange::Issue {
                issue_id: issue_id.clone(),
            },
        ),
        UiAction::AddNote { key, text } => on_row(
            board,
            host,
            key,
            RowChange::NoteAdded {
                text: crate::NoteView::shown(text),
            },
        ),
        UiAction::DeleteNote { key, id } => {
            on_row(board, host, key, RowChange::NoteRemoved { id: id.clone() })
        }
        UiAction::AnswerPrompt { key, .. } => unprojected(
            host,
            key.as_deref(),
            "answering the prompt",
            &[Domain::Sessions],
        ),
        UiAction::AnswerAsk { key, .. } => unprojected(
            host,
            Some(key),
            "answering the agent",
            &[Domain::Metadata],
        ),
        // Entry hands the terminal to an interactive process, which may run
        // indefinitely. It has no host write stamp to settle against; session
        // inventory independently observes anything the process creates.
        UiAction::Session { .. }
        | UiAction::SelectSession { .. }
        | UiAction::EnterHarness { .. } => Effect::ReadOnly,
        UiAction::KillSession { .. } => {
            unprojected(host, None, "stopping session", &[Domain::Sessions])
        }
        UiAction::StopTerminal { key, .. } => {
            unprojected(host, Some(key), "stopping terminal", &[Domain::Sessions])
        }
        UiAction::StopSession { .. } => {
            unprojected(host, None, "stopping session", &[Domain::Sessions])
        }
        UiAction::FreshSession { selection } => unprojected(
            host,
            selection.key.as_deref(),
            "starting a fresh conversation",
            &[Domain::Sessions],
        ),
        UiAction::BackSession { selection } => unprojected(
            host,
            selection.key.as_deref(),
            "resuming the earlier conversation",
            &[Domain::Sessions],
        ),
        UiAction::SetSessionHarness {
            key,
            target,
            harness,
        } => {
            let change = RowChange::SessionHarness {
                menu_key: crate::session_menu_key(key.as_deref(), *target),
                harness: *harness,
            };
            match (target, key) {
                (crate::SessionTarget::Harness, Some(key)) => on_row(board, host, key, change),
                _ => on_board(host, change),
            }
        }
        UiAction::SetFullPermissions { selection, on } => {
            let change = RowChange::FullPermissions {
                menu_key: crate::session_menu_key(selection.key.as_deref(), selection.target),
                on: *on,
            };
            match (selection.target, &selection.key) {
                (crate::SessionTarget::Harness, Some(key)) => on_row(board, host, key, change),
                _ => on_board(host, change),
            }
        }
        UiAction::CloseIdleSessions { sessions } => {
            let owner = owning_host(
                host,
                sessions
                    .iter()
                    .map(|session| session.selection.key.as_deref()),
            );
            unprojected(&owner, None, "closing idle sessions", &[Domain::Sessions])
        }
        UiAction::RestackIdle { units } => {
            let owner = owning_host(
                host,
                units
                    .iter()
                    .map(|unit| unit.root().map(|root| root.key.as_str())),
            );
            unprojected(
                &owner,
                None,
                "restacking idle stacks",
                &[Domain::Actions, Domain::Git],
            )
        }
    }
}

/// The host a request over several rows settles on: the one that owns them
/// all, or this one for rows on several hosts.
fn owning_host<'a>(
    host: &Option<String>,
    keys: impl Iterator<Item = Option<&'a str>>,
) -> Option<String> {
    let mut hosts = keys.map(
        |key| match key.and_then(wt_core::parse_worktree_ledger_key) {
            Some(wt_core::WorktreeRef::Remote { host, .. }) => Some(host),
            _ => host.clone(),
        },
    );
    match hosts.next() {
        Some(first) if hosts.all(|other| other == first) => first,
        _ => host.clone(),
    }
}
