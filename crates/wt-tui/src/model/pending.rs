//! The user's pending requests over the source board: beginning, settling
//! and projecting them, including creation rows bound before host mutation.

use std::sync::Arc;

use wt_runtime::SourceSnapshot;

use super::{Board, Interaction, Model, ToastTone};
use crate::{PickerAction, UiAction, UiReply};

/// A section chosen while its row is still being created. The host places the
/// row as requested at creation and can only move a row it lists, so the move
/// waits for that and then runs as an ordinary section move. It carries no
/// witness: what the user saw was a placeholder, and the host may have placed
/// the row elsewhere, which must not cost them the section they chose.
pub(crate) struct CreationMove {
    section: Option<String>,
    /// The created row, once the host has reported it.
    key: Option<String>,
}

/// The repository whose service took `at`: the one whose reads are stamped
/// on the same clock. A change that names no row (a fold, a rename, a
/// cleanup) is known to be another repository's only by this.
fn clock_host(
    hosts: &std::collections::BTreeMap<String, wt_runtime::DomainMap>,
    at: &wt_runtime::Stamp,
) -> Option<String> {
    hosts
        .iter()
        .find(|(_, domains)| {
            domains
                .values()
                .any(|meta| meta.observed().epoch() == at.epoch())
        })
        .map(|(host, _)| host.clone())
}

/// The host a qualified row key names; `None` for one of this board's own.
fn key_host(key: Option<&str>) -> Option<String> {
    match wt_core::parse_worktree_ledger_key(key?)? {
        wt_core::WorktreeRef::Remote { host, .. } => Some(host),
        wt_core::WorktreeRef::Local { .. } => None,
    }
}

impl Model {
    pub fn apply(&mut self, snapshot: SourceSnapshot<Board>) {
        let clock = self.controller_clock.epoch();
        if let Some(previous) = self.applied_clock.replace(clock)
            && previous != clock
        {
            self.pending.rebase_accepted(previous, clock);
        }
        self.source_state = snapshot.state().clone();
        self.local_domains = snapshot.domains().clone();
        if let Some(board) = snapshot.data() {
            self.source_board = board.clone();
            self.list_reanchor = true;
            self.reproject(tokio::time::Instant::now());
        }
    }

    /// The latest fetch-start stamp for a target on its host's domain: the
    /// read of the target's own row where the domain is read row by row, else
    /// the domain's. Restored data has no ordered stamp, so it can never
    /// confirm a pending change.
    pub(super) fn observed(
        &self,
        target: &wt_runtime::Target,
        domain: wt_core::Domain,
    ) -> Option<wt_runtime::Stamp> {
        let domains = match &target.host {
            None => &self.local_domains,
            Some(host) => self.source_board.host_domains.get(host)?,
        };
        let meta = domains.get(&domain).filter(|meta| meta.is_live())?;
        Some(match (&target.key, &target.host) {
            (None, _) => meta.observed(),
            (Some(key), None) => meta.observed_for(key),
            // A remote host stamps its rows under its own keys.
            (Some(key), Some(host)) => {
                let local = meta.keyed().and_then(|keyed| {
                    keyed
                        .keys()
                        .find(|local| wt_core::remote_worktree_ledger_key(host, local) == *key)
                });
                meta.observed_for(local.unwrap_or(key))
            }
        })
    }

    /// Settle pending changes against the latest source board and present it
    /// with the remaining ones applied.
    pub(crate) fn reproject(&mut self, now: tokio::time::Instant) {
        let source = self.source_board.clone();
        // Keep J/K selection until the confirming layout arrives. Capture it
        // before settlement removes the completed mutation. Filing through the
        // section picker keeps its separate neighbor-selection behavior.
        let reordered_selection = self.selected_row().and_then(|row| {
            self.pending.mutations().find_map(|mutation| {
                let reordering = matches!(
                    mutation.kind,
                    crate::MutationKind::Layout(
                        crate::LayoutChange::Pass { .. } | crate::LayoutChange::Cross { .. }
                    )
                );
                (reordering && mutation.target.key.as_deref() == Some(row.key.as_str()))
                    .then(|| row.key.clone())
            })
        });
        let mut pending = std::mem::take(&mut self.pending);
        let expired = pending.settle(&source, |target, domain| self.observed(target, domain), now);
        self.pending = pending;
        for change in &expired {
            let text = crate::render::status::expired_notice(change);
            let source = change.mutation.target.key.as_deref().unwrap_or("wt");
            tracing::warn!(target: "wt_attention", event_channel = "attention", event_source = %source, event_text = %text, "pending change expired");
        }
        if let Some(first) = expired.first()
            && self.pending_request.is_none()
            && !self
                .toast
                .as_ref()
                .is_some_and(|(_, tone)| *tone == ToastTone::Failed)
        {
            self.toast = Some((
                crate::render::status::expired_notice(first),
                ToastTone::Notice,
            ));
        }
        let board = if self.pending.is_empty() {
            source
        } else {
            let mut board = self.pending.project(&source);
            board.pending_views.extend(self.pending.views());
            Arc::new(board)
        };
        if let Some(key) = reordered_selection {
            self.pending_selection = Some(key);
        }
        self.present(board);
        self.rebuild_local_menu();
        self.settle_palette_wait(now);
    }

    /// The creation behind a row that is still a placeholder. The request
    /// can be accepted while the row waits to be listed, and until then the
    /// host still cannot move it.
    fn creation_request(&self, key: &str) -> Option<(u64, Option<String>)> {
        if !self
            .board
            .rows
            .iter()
            .any(|row| row.key == key && row.pending_creation)
        {
            return None;
        }
        self.pending
            .mutations()
            .find_map(|mutation| match &mutation.kind {
                crate::MutationKind::Lifecycle(crate::LifecycleChange::Create {
                    request_id,
                    resolved,
                    ..
                }) if mutation.target.key.as_deref() == Some(key) => {
                    Some((*request_id, resolved.clone()))
                }
                _ => None,
            })
    }

    /// File a row still being created: show it in `section` now and move it
    /// once it exists. `None` when `key` is an ordinary row.
    pub(super) fn defer_creation_move(
        &mut self,
        key: &str,
        section: &Option<String>,
    ) -> Option<super::InputResult> {
        let (id, resolved) = self.creation_request(key)?;
        self.pending.refine(id, |mutation| {
            if let crate::MutationKind::Lifecycle(crate::LifecycleChange::Create {
                placement,
                ..
            }) = &mut mutation.kind
            {
                *placement = Some(crate::CreatePlacement {
                    section: section.clone(),
                    after: None,
                    unfiled: false,
                });
            }
        });
        self.creation_moves.insert(
            id,
            CreationMove {
                section: section.clone(),
                key: resolved.clone(),
            },
        );
        if let Some(key) = resolved {
            self.hold_creation_move(&key, section);
        }
        self.reproject(tokio::time::Instant::now());
        let name = section.as_deref().unwrap_or("Inbox");
        Some(self.notify(format!("moves to {name} once it is created")))
    }

    /// Whether a move chosen for `key` while it was being created has yet
    /// to be sent.
    pub(super) fn creation_move_owed(&self, key: &str) -> bool {
        self.creation_moves.iter().any(|(id, moved)| {
            moved.key.as_deref() == Some(key)
                || self
                    .pending
                    .mutation(*id)
                    .is_some_and(|mutation| mutation.target.key.as_deref() == Some(key))
        })
    }

    /// Keep showing a filed row in its chosen section from the moment its
    /// creation is accepted until the move itself is sent, which replaces
    /// this entry. Without it the row shows where the host created it
    /// whenever the creation settles before the move can go out.
    fn hold_creation_move(&mut self, key: &str, section: &Option<String>) {
        let action = UiAction::MoveSection {
            key: key.to_owned(),
            section: section.clone(),
            seen: None,
        };
        if let crate::Effect::Mutation(mutation) = action.effect(&self.board) {
            let id = self.next_op_id();
            crate::mutations::begin(&mut self.pending, id, mutation, tokio::time::Instant::now());
        }
    }

    /// Queue a filed row's move once the host lists the row. A foreground
    /// request is left alone: starting another would cancel a loading menu.
    pub(crate) fn release_creation_moves(&mut self) {
        let pending = &self.pending;
        self.creation_moves
            .retain(|id, moved| moved.key.is_some() || pending.contains(*id));
        if self.follow_up.is_some() || self.pending_request.is_some() {
            return;
        }
        let board = &self.board;
        let ready = self.creation_moves.iter().find_map(|(id, moved)| {
            let key = moved.key.as_deref()?;
            board
                .rows
                .iter()
                .any(|row| row.key == key && !row.pending_creation)
                .then_some(*id)
        });
        if let Some(moved) = ready.and_then(|id| self.creation_moves.remove(&id)) {
            self.follow_up = moved.key.map(|key| UiAction::MoveSection {
                key,
                section: moved.section,
                seen: None,
            });
        }
    }

    /// When a pending change next needs re-checking against its deadline.
    pub fn next_deadline(&self) -> Option<tokio::time::Instant> {
        [
            self.pending.next_deadline(),
            self.palette_wait_deadline(),
            self.stale_hold_deadline(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub(crate) fn next_op_id(&mut self) -> u64 {
        self.next_op = self.next_op.wrapping_add(1);
        self.next_op
    }

    /// Bind the operation row before the controller lets its host create a
    /// checkout. Manual navigation is independent and is never undone here.
    pub(super) fn creation_prepared(&mut self, id: Option<u64>, prepared: crate::CreationPrepared) {
        let Some(id) = id else {
            return;
        };
        let bound = self.bind_creation(id, prepared);
        self.events.push(crate::UiEvent {
            operation_id: id,
            kind: if bound {
                crate::UiEventKind::CreationBound
            } else {
                crate::UiEventKind::CreationDeclined
            },
        });
    }

    /// Whether the creation's row now carries its key. Without that the
    /// controller sends no checkout mutation.
    fn bind_creation(&mut self, id: u64, prepared: crate::CreationPrepared) -> bool {
        let Some(mutation) = self.pending.mutation(id) else {
            return false;
        };
        if !matches!(
            mutation.kind,
            crate::MutationKind::Lifecycle(crate::LifecycleChange::Create { .. })
        ) {
            return false;
        }
        let selected = self.selected_row().is_some_and(|row| {
            Some(&row.key) == mutation.target.key.as_ref() && row.host == mutation.target.host
        });
        // A section menu open on the placeholder follows it to its real key.
        let placeholder = mutation.target.key.clone();
        if let Some(UiAction::PrepareSection { key }) = &mut self.local_menu
            && Some(&*key) == placeholder.as_ref()
        {
            key.clone_from(&prepared.key);
        }
        if let Interaction::Picker(picker) = &mut self.interaction
            && let PickerAction::Section { key, .. } = &mut picker.action
            && Some(&*key) == placeholder.as_ref()
        {
            key.clone_from(&prepared.key);
        }
        self.pending.refine(id, |mutation| {
            mutation.target.key = Some(prepared.key.clone());
            if prepared.already_exists
                && let crate::MutationKind::Lifecycle(crate::LifecycleChange::Create {
                    placement,
                    ..
                }) = &mut mutation.kind
            {
                *placement = None;
            }
        });
        if selected {
            self.pending_selection = Some(prepared.key);
        }
        self.reproject(tokio::time::Instant::now());
        true
    }

    /// Resolve what the user saw into the request the host executes: toggles
    /// become explicit directions and GitHub writes carry the PR they named.
    pub(crate) fn resolve(&self, action: UiAction) -> UiAction {
        let pin = |key: &str| {
            self.board
                .rows
                .iter()
                .find(|row| row.key == key)
                .and_then(|row| row.pr.as_ref())
                .and_then(|pr| {
                    pr.number.map(|number| crate::PrPin {
                        number,
                        head_sha: pr.head_sha.clone(),
                    })
                })
        };
        match action {
            UiAction::PrepareCreate { initial, placement } => UiAction::PrepareCreate {
                initial,
                placement: placement.or_else(|| self.creation_placement()),
            },
            UiAction::OnHost { host, action } => UiAction::OnHost {
                host,
                action: Box::new(self.resolve(*action)),
            },
            UiAction::GithubSetAutoMerge {
                key,
                enable,
                pin: None,
            } => UiAction::GithubSetAutoMerge {
                pin: pin(&key),
                key,
                enable,
            },
            UiAction::GithubMarkReady { key, pin: None } => UiAction::GithubMarkReady {
                pin: pin(&key),
                key,
            },
            UiAction::GithubShip { key, pin: None } => UiAction::GithubShip {
                pin: pin(&key),
                key,
            },
            action => action,
        }
    }

    /// Show the change an accepted request will make, before the host runs it.
    pub(crate) fn begin_action(&mut self, id: u64, action: &UiAction) {
        self.next_op = self.next_op.max(id);
        let mut inner = action;
        while let UiAction::OnHost { action, .. } = inner {
            inner = action;
        }
        self.earlier_failure = None;
        self.begun.push_back(id);
        if self.begun.len() > super::reply::BEGUN_LIMIT {
            self.begun.pop_front();
        }
        self.begun_actions.push_back((id, inner.clone()));
        if self.begun_actions.len() > super::reply::BEGUN_LIMIT {
            self.begun_actions.pop_front();
        }
        self.last_menu = self.committed_menu.take().map(|menu| (id, menu));
        // An overlay not yet waiting on a request opened for this one: the
        // key that opens it produces the request, and one that is not sent
        // closes it again. An overlay waiting on another request lost it to
        // this one: replacing the request in flight cancels it, so nothing
        // would ever fill it.
        match &mut self.interaction {
            Interaction::Loading(loading) if loading.request.is_none() => {
                loading.request = Some(id);
                loading.action = action.clone();
            }
            // No generation bump here: this request was already sent at
            // the current one, and its own reply must still count.
            Interaction::Loading(loading) => {
                let request = loading.request;
                self.abandon_overlay(request);
                self.interaction = Interaction::None;
            }
            _ => {}
        }
        self.pending_request = Some(super::PendingRequest {
            id,
            generation: self.ui_generation,
            action: inner.clone(),
            _cancel_on_drop: None,
        });
        let crate::Effect::Mutation(mut mutation) = action.effect(&self.board) else {
            return;
        };
        if mutation.assign_creation(id) {
            self.pending_selection = mutation.target.key.clone();
        }
        let now = tokio::time::Instant::now();
        crate::mutations::begin(&mut self.pending, id, mutation, now);
        self.reproject(now);
    }

    /// Advance pending changes whose deadline passed.
    pub fn tick(&mut self, now: tokio::time::Instant) {
        if self.next_deadline().is_some_and(|deadline| deadline <= now) {
            self.reproject(now);
        }
    }

    /// Finish the same pending row without allowing late replies to reclaim
    /// selection after the user navigated elsewhere.
    pub(super) fn reply_pending(&mut self, reply: &UiReply) -> bool {
        let selected_create = reply
            .operation_id
            .and_then(|id| self.pending.mutation(id))
            .filter(|mutation| {
                matches!(
                    mutation.kind,
                    crate::MutationKind::Lifecycle(crate::LifecycleChange::Create { .. })
                )
            })
            .is_some_and(|mutation| {
                self.selected_row().is_some_and(|row| {
                    Some(&row.key) == mutation.target.key.as_ref()
                        && row.host == mutation.target.host
                })
            });
        // A refused J or K loses its entry before the board is presented
        // again, and the row is then no longer where it was shown. Keep the
        // cursor on it; left on a neighbour there, a held key would move
        // that row next.
        let moved = reply
            .operation_id
            .and_then(|id| self.pending.mutation(id))
            .filter(|mutation| {
                matches!(
                    mutation.kind,
                    crate::MutationKind::Layout(
                        crate::LayoutChange::Pass { .. } | crate::LayoutChange::Cross { .. }
                    )
                )
            })
            .and_then(|mutation| mutation.target.key.clone())
            .filter(|key| self.selected_row().is_some_and(|row| row.key == *key));
        if self.finish_pending(reply) {
            if moved.is_some() {
                self.pending_selection = moved;
            }
            self.reproject(tokio::time::Instant::now());
        }
        selected_create
    }

    /// A move a later one of its burst took over has no entry of its own:
    /// its answer is kept with it, and a failed or empty write stops showing
    /// it.
    fn reply_carried_press(&mut self, reply: &UiReply) -> bool {
        let Some(id) = reply.operation_id else {
            return false;
        };
        let Some(op) = self.pending.mutations().find_map(|mutation| {
            mutation
                .carries_press(id)
                .then(|| match &mutation.kind {
                    crate::MutationKind::Layout(change) => change.burst().map(|burst| burst.press),
                    _ => None,
                })
                .flatten()
        }) else {
            return false;
        };
        let dropped = reply.failed
            || reply.modal.is_some()
            || matches!(
                reply.outcome,
                Some(crate::ReplyOutcome::NoChange | crate::ReplyOutcome::Deferred)
            );
        let controller = &self.controller_clock;
        let hosts = &self.source_board.host_domains;
        self.pending.refine(op, |burst| {
            if dropped {
                burst.drop_press(id);
                return;
            }
            let Some(press) = burst.carried_press(id) else {
                return;
            };
            let state = match reply.outcome {
                Some(crate::ReplyOutcome::Accepted(at)) => {
                    // As for a claim of its own: see `finish_pending`.
                    if controller.owns(&at) {
                        press.target.host = None;
                    } else if press.target.host.is_none() {
                        press.target.host = clock_host(hosts, &at)
                            .or_else(|| key_host(press.target.key.as_deref()));
                    }
                    crate::mutations::PressReply::Accepted(at)
                }
                _ => crate::mutations::PressReply::Uncertain,
            };
            if let Some(own) = press.change.burst_mut() {
                own.reply = state;
            }
        });
        dropped
    }

    /// Classify the host's answer for a pending change.
    fn finish_pending(&mut self, reply: &UiReply) -> bool {
        let Some(id) = reply.operation_id.filter(|id| self.pending.contains(*id)) else {
            return self.reply_carried_press(reply);
        };
        let now = tokio::time::Instant::now();
        if matches!(
            reply.outcome,
            Some(crate::ReplyOutcome::Accepted(_) | crate::ReplyOutcome::Uncertain)
        ) {
            // Remote replies settle against stamps relayed by this process.
            wt_runtime::hold_for_settlement(std::time::Duration::from_secs(30));
        }
        let is_create = self.pending.mutation(id).is_some_and(|mutation| {
            matches!(
                mutation.kind,
                crate::MutationKind::Lifecycle(crate::LifecycleChange::Create { .. })
            )
        });
        if reply.failed || reply.modal.is_some() {
            crate::mutations::withdraw(&mut self.pending, id, now);
        } else {
            match reply.outcome {
                Some(crate::ReplyOutcome::Accepted(at)) => {
                    let resolved = reply.select_when_visible.clone();
                    let held = self.creation_moves.get_mut(&id).and_then(|moved| {
                        moved.key.clone_from(&resolved);
                        Some((moved.key.clone()?, moved.section.clone()))
                    });
                    if is_create && resolved.is_none() {
                        self.pending.remove(id);
                    } else {
                        self.pending.accept_with(id, at, now, |mutation| {
                            // The stamp names the host that executed the
                            // write. The controller runs some writes for
                            // remote rows itself (sections, session
                            // entry); those are confirmed by the
                            // controller's own reads, on the clock the
                            // stamp came from, which need not be this
                            // process's.
                            if self.controller_clock.owns(&at) && !is_create {
                                mutation.target.host = None;
                            } else if mutation.target.host.is_none() {
                                // A write for a row of another repository
                                // that its own service ran (a move, a
                                // filing): that service's reads confirm it.
                                mutation.target.host =
                                    clock_host(&self.source_board.host_domains, &at)
                                        .or_else(|| key_host(mutation.target.key.as_deref()));
                            }
                            mutation.on_accepted(reply);
                            mutation.record_reply(crate::mutations::PressReply::Accepted(at));
                        });
                        if let Some((key, section)) = held {
                            self.hold_creation_move(&key, &section);
                        }
                    }
                }
                Some(crate::ReplyOutcome::NoChange | crate::ReplyOutcome::Deferred) => {
                    crate::mutations::withdraw(&mut self.pending, id, now);
                }
                // An unclassified reply is treated as uncertain so a missing
                // classification shows up instead of silently reverting.
                Some(crate::ReplyOutcome::Uncertain) | None => {
                    self.pending.refine(id, |mutation| {
                        mutation.record_reply(crate::mutations::PressReply::Uncertain);
                    });
                    self.pending.uncertain(id, now);
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use wt_core::Domain;
    use wt_runtime::{KeyedStamps, SourceState, Stamp, Target};

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_row_is_confirmed_by_the_read_of_that_row_on_its_own_host() {
        let old = Stamp::now();
        tokio::time::advance(Duration::from_millis(10)).await;
        let listed = Stamp::now();
        tokio::time::advance(Duration::from_millis(10)).await;
        let new = Stamp::now();
        let keyed = KeyedStamps::new(
            listed,
            [("one".to_owned(), new), ("two".to_owned(), old)].into(),
        );
        let local =
            SourceSnapshot::test_live(Some(Board::default()), SourceState::Ready, Domain::Metadata)
                .test_keyed(Domain::Git, keyed);
        let whole = local.domains()[&Domain::Metadata].observed();
        // A remote host reports the same rows under its own keys.
        let mut board = Board::default();
        board
            .host_domains
            .insert("devbox".into(), local.domains().clone());
        let mut model = Model::default();
        model.apply(local.with_data(Some(Arc::new(board))));

        let git = |target: Target| model.observed(&target, Domain::Git);
        assert_eq!(git(Target::row(None, "one")), Some(new));
        assert_eq!(git(Target::row(None, "two")), Some(old));
        // A change to the whole board waits for the oldest row.
        assert_eq!(git(Target::board(None)), Some(old));
        // A row that is not listed was absent when the rows were listed.
        assert_eq!(git(Target::row(None, "gone")), Some(listed));
        let remote = |slug: &str| {
            Target::row(
                Some("devbox".into()),
                wt_core::remote_worktree_ledger_key("devbox", slug),
            )
        };
        assert_eq!(git(remote("one")), Some(new));
        assert_eq!(git(remote("two")), Some(old));
        assert_eq!(git(remote("gone")), Some(listed));
        assert_eq!(git(Target::board(Some("devbox".into()))), Some(old));
        assert_eq!(git(Target::row(Some("elsewhere".into()), "one")), None);
        // A domain read whole has one stamp for every row.
        assert_eq!(
            model.observed(&Target::row(None, "one"), Domain::Metadata),
            Some(whole)
        );
    }

    /// A write the replaced wt service accepted settles on the new service's
    /// first read of its rows instead of waiting out its cap.
    #[tokio::test(start_paused = true)]
    async fn a_write_accepted_before_the_service_restarted_settles_on_the_new_clock() {
        let mut model = Model::default();
        let first =
            SourceSnapshot::test_live(Some(Board::default()), SourceState::Ready, Domain::Metadata);
        model.apply(first.clone());
        let now = tokio::time::Instant::now();
        model.pending.begin(
            1,
            crate::UiMutation {
                target: Target::board(None),
                kind: crate::MutationKind::Unprojected {
                    label: "writing",
                    domains: &[Domain::Git],
                },
            },
            now,
        );
        model.pending.accept(1, Stamp::now(), now);
        let next = Stamp::process_epoch() ^ 2;
        let read = KeyedStamps::new(Stamp::on_clock_for_test(next, 5), Default::default());
        let fresh = first.clone().test_keyed(Domain::Git, read);
        // Still on the old clock, the new one's read orders against nothing.
        model.apply(fresh.clone());
        assert_eq!(model.pending.len(), 1);
        model.controller_clock.set(next);
        model.apply(fresh);
        assert!(
            model.pending.is_empty(),
            "the new service's read settled it"
        );
    }
}
