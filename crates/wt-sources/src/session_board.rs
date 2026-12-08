//! Prepare session presentation once per changed source, on its owning host.

use std::sync::Arc;

use std::path::PathBuf;

use wt_core::{HarnessId, sanitize_terminal_text};
use wt_harness::DerivedState;
use wt_runtime::{SourceHandle, SourceSnapshot, SourceState, TaskScope, derived_channel};
use wt_tui::{Board, SessionTarget, SessionView, TerminalSlotView};

use crate::session_activity::{SessionActivitySnapshot, UsagePeriodDto, UsageSnapshot};
use crate::session_source::{SessionDiscoveries, SessionInventory, SessionSources};
use wt_app_core::feeds::FailureClock;
use wt_app_core::harness::{AgentTarget, AgentTargetKind, AppHarness};

pub fn overlay(
    scope: &TaskScope,
    board: SourceHandle<Board>,
    sessions: &SessionSources,
    activity: SourceHandle<SessionActivitySnapshot>,
    app: AppHarness,
) -> SourceHandle<Board> {
    let (source, mut publisher) = derived_channel(scope, "session-board");
    let cancel = scope.token();
    let inventory = sessions.inventory.view();
    let discoveries = sessions.discoveries.view();
    scope.spawn(async move {
        let mut board_updates = board.subscribe();
        let mut inventory_updates = inventory.subscribe();
        let mut discovery_updates = discoveries.subscribe();
        let mut activity_updates = activity.subscribe();
        board_updates.mark_changed();
        inventory_updates.mark_changed();
        discovery_updates.mark_changed();
        activity_updates.mark_changed();
        let mut failures = FailureClock::default();
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                request = publisher.requested() => {
                    if request.is_none() { break; }
                    let demand = publisher.take_demand();
                    board.forward(&demand); inventory.forward(&demand);
                    continue;
                },
                changed = board_updates.changed() => if changed.is_err() { break; },
                changed = inventory_updates.changed() => if changed.is_err() { break; },
                changed = discovery_updates.changed() => if changed.is_err() { break; },
                changed = activity_updates.changed() => if changed.is_err() { break; },
            }
            let prepared = compose(
                &mut failures,
                board_updates.borrow_and_update().clone(),
                inventory_updates.borrow_and_update().clone(),
                discovery_updates.borrow_and_update().clone(),
                activity_updates.borrow_and_update().clone(),
                &app.slot_agents(),
                app.harness_config(),
            );
            publisher.publish_if_changed(prepared);
        }
    });
    source
}

/// The harness `F12` and the session palette use on a target, decided as
/// the host decides it (`wt_app_core::harness::entry_harness`) from what
/// this board shows.
fn entry_harness(
    board: &Board,
    config: &wt_config::HarnessConfig,
    agent: &AgentTarget,
    entries: &[wt_tui::SessionMenuEntry],
) -> HarnessId {
    let visible = &board.display.harnesses;
    let primary = board
        .display
        .primary
        .filter(|id| visible.contains(id))
        .or_else(|| visible.first().copied())
        .unwrap_or(HarnessId::Claude);
    let mut live = Vec::new();
    for entry in entries.iter().filter(|entry| entry.slot && entry.is_live) {
        if !live.contains(&entry.selection.harness) {
            live.push(entry.selection.harness);
        }
    }
    wt_app_core::harness::entry_harness(
        wt_app_core::harness::pinned_harness(config, &agent.slug, agent.kind),
        agent.sticky_harness(&config.hidden),
        primary,
        &live,
    )
    .0
}

fn compose(
    failures: &mut FailureClock,
    source: SourceSnapshot<Board>,
    inventory: SourceSnapshot<SessionInventory>,
    discoveries: SourceSnapshot<SessionDiscoveries>,
    activity: SourceSnapshot<SessionActivitySnapshot>,
    slots: &[(SessionTarget, AgentTarget)],
    harness_config: &wt_config::HarnessConfig,
) -> SourceSnapshot<Board> {
    let Some(prepared) = source.data() else {
        // This compose reports nothing, so every tracked failure has cleared.
        failures.sweep();
        return source;
    };
    let mut board = prepared.as_ref().clone();
    for (label, state) in [
        ("Session inventory", inventory.state()),
        ("Session discovery", discoveries.state()),
        ("Agent activity", activity.state()),
    ] {
        if let SourceState::Failed(error) = state {
            failures.attention(
                &mut board,
                label,
                &format!("{}: {}", label, sanitize_terminal_text(error)),
            );
        }
    }
    failures.sweep();
    let inventory_ok = matches!(inventory.state(), SourceState::Ready);
    let discoveries_ok = matches!(discoveries.state(), SourceState::Ready);
    board.live_slots.clear();
    for row in &mut board.rows {
        row.live_sessions.clear();
    }
    if inventory_ok && let Some(inventory) = inventory.data() {
        for name in inventory.all.keys() {
            // Managed Claude sessions are `slug~name`, whatever the name
            // ends with; classify them first, as session inventory does.
            let (slug, harness) = if board.rows.iter().any(|row| row.slug == *name) {
                (name.as_str(), "Claude")
            } else if let Some((slug, _)) =
                name.rsplit_once('~').filter(|(slug, _)| !slug.is_empty())
            {
                (slug, "Claude")
            } else if let Some(slug) = name.strip_suffix("-codex") {
                (slug, "Codex")
            } else if let Some(slug) = name.strip_suffix("-pi") {
                (slug, "Pi")
            } else if let Some(slug) = name.strip_suffix("-opencode") {
                (slug, "OpenCode")
            } else if ["main", "manager", "wt", "dotfiles"].contains(&name.as_str()) {
                (name.as_str(), "Claude")
            } else {
                continue;
            };
            board
                .live_slots
                .entry(slug.into())
                .or_default()
                .push(wt_tui::LiveSlotView {
                    harness: harness.into(),
                    state: inventory
                        .pane_activity
                        .get(name)
                        .cloned()
                        .unwrap_or_else(|| "unknown".into()),
                });
        }
    }
    for row in &mut board.rows {
        // This stage owns only host-local inventory. A same-named row on a
        // remote host can never inherit a local physical slot.
        if row.host.is_none() {
            row.live_sessions = board.live_slots.get(&row.slug).cloned().unwrap_or_default();
            row.needs_attention |= row.live_sessions.iter().any(|slot| {
                slot.session().list_state() == wt_core::session_state::ListState::AwaitingUser
            });
        }
    }
    for entry in discoveries.data().iter().flat_map(|data| data.iter()) {
        let session = &entry.session;
        let inventory_data = inventory.data();
        let live = inventory_ok
            && inventory_data.is_some_and(|all| {
                crate::session_source::is_session_live(all, entry.key.harness, session)
            });
        // A live Codex/OpenCode slot without a captured UUID cannot be
        // attributed to this historical transcript (or declared idle).
        let identity_unproven = inventory_ok
            && matches!(
                entry.key.harness,
                wt_core::HarnessId::Codex | wt_core::HarnessId::Opencode | wt_core::HarnessId::Pi
            )
            && inventory_data.is_some_and(|all| {
                all.all.contains_key(&session.tmux_session_name)
                    && !all
                        .harness_session_ids
                        .contains_key(&session.tmux_session_name)
            });
        let mut state = if !inventory_ok || !discoveries_ok || identity_unproven {
            "unknown"
        } else {
            state_name(session.extras.derived_state)
        };
        // The transcript was last read while the session ran. Its process is
        // gone now, and only a running one can be working or waiting: say
        // nothing of it until the read that follows its exit says how it
        // ended, as the row's glyph already does.
        if inventory_ok && !live && matches!(state, "working" | "asking" | "polling" | "waiting") {
            state = "unknown";
        }
        if live
            && !identity_unproven
            && let Some(inputs) = activity.data()
        {
            state = opencode_input_state(inputs, &entry.key, state);
            if entry.key.harness == wt_core::HarnessId::Opencode {
                if let Some(slots) = board.live_slots.get_mut(&entry.key.slug) {
                    for slot in slots.iter_mut().filter(|slot| slot.harness == "OpenCode") {
                        slot.state = state.into();
                    }
                }
                if let Some(row) = board
                    .rows
                    .iter_mut()
                    .find(|row| row.host.is_none() && row.slug == entry.key.slug)
                {
                    for slot in row
                        .live_sessions
                        .iter_mut()
                        .filter(|slot| slot.harness == "OpenCode")
                    {
                        slot.state = state.into();
                    }
                }
            }
        }
        let session_state = wt_app_core::session_overrides::observed_state(
            session,
            wt_app_core::session_overrides::SessionEvidence {
                inputs_ready: inventory_ok && discoveries_ok,
                identity_unproven,
                tmux_gone: inventory_ok && !live,
                tmux_live: inventory_ok && live,
                attached: inventory_data
                    .and_then(|all| all.all.get(&session.tmux_session_name))
                    .is_some_and(|descriptor| descriptor.attached_clients > 0),
            },
        );
        let output = activity
            .data()
            .and_then(|data| data.tails.iter().find(|tail| tail.key == entry.key))
            .map(|tail| {
                tail.lines
                    .iter()
                    .rev()
                    .take(120)
                    .rev()
                    .map(|line| {
                        sanitize_terminal_text(&line.text)
                            .chars()
                            .take(2048)
                            .collect()
                    })
                    .collect()
            })
            .unwrap_or_default();
        let view = SessionView {
            id: session.session_id.clone(),
            harness: match entry.key.harness {
                wt_core::HarnessId::Claude => "Claude",
                wt_core::HarnessId::Codex => "Codex",
                wt_core::HarnessId::Opencode => "OpenCode",
                wt_core::HarnessId::Pi => "Pi",
            }
            .into(),
            name: sanitize_terminal_text(&session.display_name),
            state: state.into(),
            live,
            queued: session.extras.queued,
            summary: session
                .extras
                .session_summary
                .as_deref()
                .map(sanitize_terminal_text)
                .filter(|summary| !summary.is_empty()),
            context_percent: session.extras.context_percent,
            output,
            session_state: Some(match entry.key.harness {
                wt_core::HarnessId::Opencode => wt_tui::with_input_word(session_state, state),
                _ => session_state,
            }),
            slot_retained: inventory_data
                .is_some_and(|all| all.retained.contains_key(&session.tmux_session_name)),
        };
        if let Some(row) = board.rows.iter_mut().find(|row| row.slug == entry.key.slug) {
            if live {
                let shown = view.session().list_state();
                row.badge
                    .push_str(&format!("  {} {}", view.harness, shown.word()));
                row.needs_attention |= shown == wt_core::session_state::ListState::AwaitingUser;
            }
            row.sessions.push(view);
        } else if ["main", "manager", "wt", "dotfiles"].contains(&entry.key.slug.as_str()) {
            board
                .slot_sessions
                .entry(entry.key.slug.clone())
                .or_default()
                .push(view);
        }
    }
    // Prepared picker entries. Built only from a Ready inventory, so an unknown
    // tmux state never reads as "nothing is running": a row without an entry
    // is one whose sessions have not been read, and its menus say so.
    board.session_menus.clear();
    board.session_harness.clear();
    board.session_full_permissions.clear();
    board.terminals.clear();
    if inventory_ok && let Some(inventory) = inventory.data() {
        let live = inventory.live_sessions();
        let visible = board.display.harnesses.clone();
        let discovered: &[crate::session_source::DiscoveredSession] =
            discoveries.data().map_or(&[], |data| data.as_slice());
        for row in board
            .rows
            .iter()
            .filter(|row| row.host.is_none() && !row.is_main)
        {
            let agent = AgentTarget {
                sessions: inventory.stored.get(&row.slug).cloned().unwrap_or_default(),
                slug: row.slug.clone(),
                kind: AgentTargetKind::Worktree,
                branch: Some(row.branch.clone()),
                cwd: PathBuf::from(&row.path),
                managed_name: None,
                remote: false,
            };
            let entries = wt_app_core::harness::picker_entries(
                &visible,
                &agent,
                Some(row.key.clone()),
                SessionTarget::Harness,
                discovered,
                &live,
            );
            let menu_key = wt_tui::session_menu_key(Some(&row.key), SessionTarget::Harness);
            let harness = entry_harness(&board, harness_config, &agent, &entries);
            board.session_harness.insert(menu_key.clone(), harness);
            if agent.sessions.full_permissions {
                board.session_full_permissions.insert(menu_key.clone());
            }
            board.session_menus.insert(menu_key, entries);
            board
                .terminals
                .insert(row.key.clone(), terminal_slots(inventory, &row.slug));
        }
        for (target, agent) in slots {
            let mut agent = agent.clone();
            agent.sessions = inventory
                .stored
                .get(&agent.slug)
                .cloned()
                .unwrap_or_default();
            let entries = wt_app_core::harness::picker_entries(
                &visible, &agent, None, *target, discovered, &live,
            );
            let menu_key = wt_tui::session_menu_key(None, *target);
            let harness = entry_harness(&board, harness_config, &agent, &entries);
            board.session_harness.insert(menu_key.clone(), harness);
            if agent.sessions.full_permissions {
                board.session_full_permissions.insert(menu_key.clone());
            }
            board.session_menus.insert(menu_key, entries);
        }
    }
    if let Some(feed) = activity.data() {
        for event in feed.events.iter().rev().take(100).rev() {
            let at_ms = u64::try_from(event.timestamp_ms).unwrap_or_default();
            let text = sanitize_terminal_text(&event.text);
            let (level, attention) = match event.level {
                crate::session_activity::ActivityKindDto::Warn => ("WARN", true),
                crate::session_activity::ActivityKindDto::ToolError => ("ERROR", true),
                _ => ("INFO", false),
            };
            board.activity.push(wt_tui::ActivityLine {
                at_ms,
                level: level.into(),
                channel: if attention { "attention" } else { "activity" }.into(),
                source: "agent session".into(),
                text: text.clone(),
            });
            if attention {
                board.attention.push(wt_tui::AttentionLine {
                    at_ms,
                    source: "agent session".into(),
                    text,
                });
            }
        }
        if let Some(usage) = &feed.usage {
            board.usage.extend(rate_limit_items(usage));
            for (period, cost) in [
                ("5h", usage.opencode_five_hour),
                ("7d", usage.opencode_seven_day),
            ] {
                if let Some(cost) = cost.filter(|cost| cost.is_finite()) {
                    board.usage.push(wt_tui::UsageItem {
                        harness: "OpenCode".into(),
                        period: period.into(),
                        cost: Some(if cost >= 100.0 {
                            format!("${cost:.0}")
                        } else {
                            format!("${cost:.2}")
                        }),
                        ..Default::default()
                    });
                }
            }
        }
        if let Some(primary) = &feed.primary {
            board.display.primary_harness = primary.clone();
            board.display.primary = HarnessId::ALL
                .into_iter()
                .find(|harness| harness.as_str() == primary);
        }
    }
    wt_app_core::feeds::bound_feeds(&mut board);
    source
        .with_data(Some(Arc::new(board)))
        .with_input(&inventory)
        .with_input(&discoveries)
        .with_input(&activity)
}

/// Shell and diff terminals of one worktree, with the exact tmux identity a
/// stop request must match: the running ones, and one whose process exited
/// and whose pane tmux keeps.
fn terminal_slots(inventory: &SessionInventory, slug: &str) -> Vec<TerminalSlotView> {
    [
        (SessionTarget::Shell, "shell"),
        (SessionTarget::Diff, "diff"),
    ]
    .into_iter()
    .filter_map(|(target, label)| {
        let name = format!("{slug}-{label}");
        let (descriptor, retained) = match inventory.all.get(&name) {
            Some(descriptor) => (descriptor, false),
            None => (inventory.retained.get(&name)?, true),
        };
        Some(TerminalSlotView {
            target,
            name,
            id: descriptor.id.clone(),
            created_at: descriptor.created_at,
            retained,
        })
    })
    .collect()
}

/// Claude and Codex windows in display order. Claude's matches its status
/// line: session, each per-model weekly (already sorted busiest first), then
/// the account weekly. Absent windows are left out, never shown as 0%.
fn rate_limit_items(usage: &UsageSnapshot) -> Vec<wt_tui::UsageItem> {
    let claude_observed = usage
        .claude_observed_at_ms
        .and_then(|ms| u64::try_from(ms).ok());
    let scoped = usage
        .claude_seven_day_scoped
        .iter()
        .map(|value| (scoped_window_key(value), Some(value)));
    let claude = std::iter::once(("5h".to_owned(), usage.claude_five_hour.as_ref()))
        .chain(scoped)
        .chain(std::iter::once((
            "7d".to_owned(),
            usage.claude_seven_day.as_ref(),
        )))
        .map(|(period, value)| ("Claude", period, value, claude_observed));
    let codex = [
        ("5h", usage.codex_five_hour.as_ref()),
        ("7d", usage.codex_seven_day.as_ref()),
    ]
    .into_iter()
    .map(|(period, value)| ("Codex", period.to_owned(), value, None));
    claude
        .chain(codex)
        .filter_map(|(harness, period, value, observed)| {
            usage_item(harness, &period, value, observed)
        })
        .collect()
}

/// `7` plus the initial of the model's last name word: "Fable" is `7f`.
fn scoped_window_key(value: &UsagePeriodDto) -> String {
    wt_harness::usage_window_key(
        &wt_harness::UsagePeriod {
            utilization: value.utilization,
            resets_at: None,
            label: value.label.clone(),
        },
        true,
    )
}

fn usage_item(
    harness: &str,
    period: &str,
    value: Option<&UsagePeriodDto>,
    observed_at_ms: Option<u64>,
) -> Option<wt_tui::UsageItem> {
    let value = value.filter(|value| value.utilization.is_finite())?;
    Some(wt_tui::UsageItem {
        harness: harness.into(),
        period: period.into(),
        percent: Some(value.utilization.round().clamp(0.0, 100.0) as u8),
        resets_at_ms: value
            .resets_at
            .as_deref()
            .and_then(wt_core::parse_iso_millis)
            .and_then(|ms| u64::try_from(ms).ok()),
        observed_at_ms,
        cost: None,
    })
}

fn opencode_input_state<'a>(
    activity: &crate::session_activity::SessionActivitySnapshot,
    key: &crate::session_source::SessionKey,
    observed: &'a str,
) -> &'a str {
    if key.harness != wt_core::HarnessId::Opencode {
        return observed;
    }
    match activity
        .opencode_inputs
        .iter()
        .find(|input| &input.key == key)
    {
        Some(input) => match input.pending {
            Some(true) => "asking",
            Some(false) => observed,
            None => "unknown",
        },
        None => observed,
    }
}

fn state_name(state: Option<DerivedState>) -> &'static str {
    match state {
        Some(DerivedState::Working) => "working",
        Some(DerivedState::Asking) => "asking",
        Some(DerivedState::Polling) => "polling",
        Some(DerivedState::Waiting) => "waiting",
        Some(DerivedState::Abandoned) => "abandoned",
        Some(DerivedState::Idle) => "idle",
        Some(DerivedState::Unknown) | None => "unknown",
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn claude_windows_follow_the_status_line_and_omit_what_the_plan_lacks() {
        use crate::session_activity::{UsagePeriodDto, UsageSnapshot};
        let period = |utilization, label: Option<&str>| UsagePeriodDto {
            utilization,
            resets_at: Some("2026-11-23T14:00:00+00:00".into()),
            label: label.map(str::to_owned),
        };
        // A verified account reports no session window at all.
        let usage = UsageSnapshot {
            claude_seven_day: Some(period(20.0, None)),
            claude_seven_day_scoped: vec![
                period(31.0, Some("Claude Fable")),
                period(4.0, Some("Sonnet")),
            ],
            ..Default::default()
        };
        let periods: Vec<_> = super::rate_limit_items(&usage)
            .into_iter()
            .map(|item| (item.harness, item.period, item.percent))
            .collect();
        assert_eq!(
            periods,
            [
                ("Claude".into(), "7f".into(), Some(31)),
                ("Claude".into(), "7s".into(), Some(4)),
                ("Claude".into(), "7d".into(), Some(20)),
            ]
        );
    }

    #[test]
    fn native_pending_input_is_exact_and_clears_back_to_observed_state() {
        use crate::session_activity::{OpenCodeInputSnapshot, SessionActivitySnapshot};
        use crate::session_source::SessionKey;
        let key = SessionKey {
            slug: "one".into(),
            harness: wt_core::HarnessId::Opencode,
            session_id: "ses_one".into(),
        };
        let mut activity = SessionActivitySnapshot {
            opencode_inputs: vec![OpenCodeInputSnapshot {
                key: key.clone(),
                pending: Some(true),
            }],
            ..Default::default()
        };
        assert_eq!(
            super::opencode_input_state(&activity, &key, "working"),
            "asking"
        );
        activity.opencode_inputs[0].pending = Some(false);
        assert_eq!(
            super::opencode_input_state(&activity, &key, "working"),
            "working"
        );
        assert_eq!(super::opencode_input_state(&activity, &key, "idle"), "idle");
        activity.opencode_inputs[0].pending = None;
        assert_eq!(
            super::opencode_input_state(&activity, &key, "idle"),
            "unknown"
        );
        let other = SessionKey {
            session_id: "replacement".into(),
            ..key.clone()
        };
        assert_eq!(
            super::opencode_input_state(&activity, &other, "working"),
            "working"
        );
        let codex = SessionKey {
            harness: wt_core::HarnessId::Codex,
            ..key
        };
        assert_eq!(
            super::opencode_input_state(&activity, &codex, "idle"),
            "idle"
        );
    }

    use super::*;
    use crate::session_source::{DiscoveredSession, SessionKey};
    use wt_core::Domain;
    use wt_harness::{HarnessExtras, HarnessSession};
    use wt_tui::BoardRow;

    /// Every typed state the harness reports reaches the board as it is,
    /// with the attachment from tmux; the board's own overrides become the
    /// corresponding typed variants.
    #[test]
    fn the_board_carries_each_typed_state_and_its_own_overrides() {
        use wt_core::session_state::{
            Activity, AskKind, ErrorKind, Pending, PendingUnknown, PendingWork, StateSource,
            UnknownWhy, Wake, WorkKind,
        };
        let state = |activity, pending| wt_core::SessionState {
            activity,
            pending,
            attention: Default::default(),
            source: StateSource::Live,
            as_of: None,
        };
        let variants = [
            state(Activity::Starting, Pending::NONE),
            state(
                Activity::Working {
                    work: WorkKind::Command {
                        tool: Some("Bash".into()),
                    },
                },
                Pending::NONE,
            ),
            state(
                Activity::AwaitingUser {
                    ask: AskKind::Question,
                },
                Pending::NONE,
            ),
            state(Activity::Finished, Pending::NONE),
            state(
                Activity::Finished,
                Pending::Known(PendingWork {
                    shells: 1,
                    wakes: vec![Wake {
                        next_at: Some(9),
                        recurring: true,
                    }],
                    ..PendingWork::NONE
                }),
            ),
            state(
                Activity::Finished,
                Pending::Unknown {
                    why: PendingUnknown::NoHooks,
                },
            ),
            state(
                Activity::Errored {
                    error: ErrorKind::RateLimit,
                },
                Pending::NONE,
            ),
            state(
                Activity::Unknown {
                    why: UnknownWhy::Unrecognized,
                },
                Pending::NONE,
            ),
            state(Activity::Exited { mid_turn: true }, Pending::NONE),
        ];
        let source = SourceSnapshot::test_live(
            Some(Board {
                rows: vec![BoardRow {
                    slug: "one".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            SourceState::Ready,
            Domain::Git,
        );
        let descriptor = crate::session_source::SessionDescriptor {
            name: "one".into(),
            id: "$1".into(),
            created_at: 1,
            attached_clients: 1,
            window_count: 1,
            harness_session_id: None,
        };
        let mut inventory = SessionInventory::default();
        inventory.all.insert("one".into(), descriptor);
        let discovered = |typed: &wt_core::SessionState, live: bool| {
            vec![DiscoveredSession {
                key: SessionKey {
                    slug: "one".into(),
                    harness: wt_core::HarnessId::Claude,
                    session_id: "id".into(),
                },
                session: HarnessSession {
                    display_name: "one".into(),
                    session_id: "id".into(),
                    tmux_session_name: if live { "one".into() } else { "gone".into() },
                    last_active_ms: None,
                    is_live: live,
                    extras: HarnessExtras {
                        session_state: Some(typed.clone()),
                        ..Default::default()
                    },
                },
            }]
        };
        let shown = |typed: &wt_core::SessionState, live: bool, ready: SourceState| {
            let result = compose(
                &mut FailureClock::default(),
                source.clone(),
                SourceSnapshot::test_live(Some(inventory.clone()), ready, Domain::Sessions),
                SourceSnapshot::test_live(
                    Some(discovered(typed, live)),
                    SourceState::Ready,
                    Domain::Sessions,
                ),
                SourceSnapshot::test_live(
                    Some(SessionActivitySnapshot::default()),
                    SourceState::Ready,
                    Domain::Sessions,
                ),
                &[],
                &Default::default(),
            );
            result.data().unwrap().rows[0].sessions[0]
                .session_state
                .clone()
                .unwrap()
        };
        for typed in &variants {
            let mut expected = typed.clone();
            expected.attention.attached = true;
            // An exit read while the slot was gone is not current once tmux
            // has it live again: not read until the next discovery.
            if matches!(typed.activity, Activity::Exited { .. }) {
                expected.activity = Activity::Unknown {
                    why: UnknownWhy::NotRead,
                };
                expected.pending = Pending::Unknown {
                    why: PendingUnknown::NotRead,
                };
            }
            assert_eq!(shown(typed, true, SourceState::Ready), expected);
        }
        // The process is gone: a reading taken while it ran is not current.
        let gone = shown(&variants[1], false, SourceState::Ready);
        assert_eq!(
            gone.activity,
            Activity::Unknown {
                why: UnknownWhy::NotRead
            }
        );
        assert_eq!(
            gone.pending,
            Pending::Unknown {
                why: PendingUnknown::NotRead
            }
        );
        // Its exit stays what it is.
        assert_eq!(
            shown(&variants[8], false, SourceState::Ready).activity,
            variants[8].activity
        );
        // An inventory that is not current makes every state unread.
        let unread = shown(&variants[3], true, SourceState::Refreshing);
        assert_eq!(
            unread.activity,
            Activity::Unknown {
                why: UnknownWhy::NotRead
            }
        );
        assert_eq!(unread.source, StateSource::Restored);
        assert!(unread.busy() && !unread.closable());
    }

    #[test]
    fn opencode_pending_input_updates_slots_and_session_view_together() {
        let key = SessionKey {
            slug: "one".into(),
            harness: wt_core::HarnessId::Opencode,
            session_id: "ses_one".into(),
        };
        let source = SourceSnapshot::test_live(
            Some(Board {
                rows: vec![BoardRow {
                    slug: "one".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            SourceState::Ready,
            Domain::Git,
        );
        let mut inventory = SessionInventory::default();
        inventory.all.insert(
            "one-opencode".into(),
            crate::session_source::SessionDescriptor {
                name: "one-opencode".into(),
                id: "$1".into(),
                created_at: 1,
                attached_clients: 0,
                window_count: 1,
                harness_session_id: Some("ses_one".into()),
            },
        );
        inventory
            .harness_session_ids
            .insert("one-opencode".into(), "ses_one".into());
        let discoveries = SourceSnapshot::test_live(
            Some(vec![DiscoveredSession {
                key: key.clone(),
                session: HarnessSession {
                    display_name: "one".into(),
                    session_id: "ses_one".into(),
                    tmux_session_name: "one-opencode".into(),
                    last_active_ms: None,
                    is_live: true,
                    extras: HarnessExtras {
                        derived_state: Some(DerivedState::Working),
                        ..Default::default()
                    },
                },
            }]),
            SourceState::Ready,
            Domain::Sessions,
        );
        for (pending, expected) in [
            (Some(true), "asking"),
            (Some(false), "working"),
            (None, "unknown"),
        ] {
            let activity = SessionActivitySnapshot {
                opencode_inputs: vec![crate::session_activity::OpenCodeInputSnapshot {
                    key: key.clone(),
                    pending,
                }],
                ..Default::default()
            };
            let result = compose(
                &mut FailureClock::default(),
                source.clone(),
                SourceSnapshot::test_live(
                    Some(inventory.clone()),
                    SourceState::Ready,
                    Domain::Sessions,
                ),
                discoveries.clone(),
                SourceSnapshot::test_live(Some(activity), SourceState::Ready, Domain::Sessions),
                &[],
                &Default::default(),
            );
            let board = result.data().unwrap();
            assert_eq!(board.live_slots["one"][0].state, expected);
            assert_eq!(board.rows[0].live_sessions[0].state, expected);
            assert_eq!(board.rows[0].sessions[0].state, expected);
        }
    }

    #[test]
    fn physical_slot_activity_does_not_require_or_fabricate_history_identity() {
        let source = SourceSnapshot::test_live(
            Some(Board {
                rows: vec![
                    BoardRow {
                        slug: "manager".into(),
                        ..Default::default()
                    },
                    BoardRow {
                        slug: "manager".into(),
                        host: Some("remote".into()),
                        ..Default::default()
                    },
                    BoardRow {
                        slug: "other".into(),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }),
            SourceState::Ready,
            Domain::Git,
        );
        let mut inventory = SessionInventory::default();
        inventory.all.insert(
            "manager-codex".into(),
            crate::session_source::SessionDescriptor {
                name: "manager-codex".into(),
                id: "$42".into(),
                created_at: 42,
                attached_clients: 0,
                window_count: 1,
                harness_session_id: None,
            },
        );
        for state in ["working", "asking", "unknown"] {
            inventory
                .pane_activity
                .insert("manager-codex".into(), state.into());
            let result = compose(
                &mut FailureClock::default(),
                source.clone(),
                SourceSnapshot::test_live(
                    Some(inventory.clone()),
                    SourceState::Ready,
                    Domain::Sessions,
                ),
                SourceSnapshot::default(),
                SourceSnapshot::default(),
                &[],
                &Default::default(),
            );
            let board = result.data().unwrap();
            assert_eq!(board.live_slots["manager"][0].state, state);
            assert_eq!(board.rows[0].live_sessions[0].state, state);
            assert!(board.rows[0].sessions.is_empty(), "no invented transcript");
            assert!(
                board.rows[1].live_sessions.is_empty(),
                "same slug on another host"
            );
            assert!(board.rows[2].live_sessions.is_empty(), "unrelated row");
            assert!(board.slot_sessions.is_empty());
        }
        let result = compose(
            &mut FailureClock::default(),
            source.clone(),
            SourceSnapshot::test_live(
                Some(inventory),
                SourceState::Failed("offline".into()),
                Domain::Sessions,
            ),
            SourceSnapshot::default(),
            SourceSnapshot::default(),
            &[],
            &Default::default(),
        );
        assert!(result.data().unwrap().live_slots.is_empty());
        assert!(
            result
                .data()
                .unwrap()
                .rows
                .iter()
                .all(|row| row.live_sessions.is_empty())
        );
        let result = compose(
            &mut FailureClock::default(),
            source,
            SourceSnapshot::test_live(
                Some(SessionInventory::default()),
                SourceState::Ready,
                Domain::Sessions,
            ),
            SourceSnapshot::default(),
            SourceSnapshot::default(),
            &[],
            &Default::default(),
        );
        assert!(result.data().unwrap().live_slots.is_empty());
    }

    #[test]
    fn prepared_menus_need_a_ready_inventory_and_skip_remote_rows() {
        let source = SourceSnapshot::test_live(
            Some(Board {
                rows: vec![
                    BoardRow {
                        key: "one".into(),
                        slug: "one".into(),
                        path: "/work/one".into(),
                        branch: "one".into(),
                        ..Default::default()
                    },
                    BoardRow {
                        key: "remote:one".into(),
                        slug: "one".into(),
                        host: Some("remote".into()),
                        ..Default::default()
                    },
                ],
                display: wt_tui::DisplayPolicy {
                    harnesses: wt_core::HarnessId::ALL.to_vec(),
                    ..Default::default()
                },
                ..Default::default()
            }),
            SourceState::Ready,
            Domain::Git,
        );
        let mut inventory = SessionInventory::default();
        for (name, id, created_at) in [("one-shell", "$3", 7), ("one-codex", "$1", 5)] {
            inventory.all.insert(
                name.into(),
                crate::session_source::SessionDescriptor {
                    name: name.into(),
                    id: id.into(),
                    created_at,
                    attached_clients: 0,
                    window_count: 1,
                    harness_session_id: (name == "one-codex").then(|| "exact".into()),
                },
            );
        }
        let discoveries = SourceSnapshot::test_live(
            Some(vec![DiscoveredSession {
                key: SessionKey {
                    slug: "one".into(),
                    harness: wt_core::HarnessId::Codex,
                    session_id: "exact".into(),
                },
                session: HarnessSession {
                    display_name: "primary".into(),
                    session_id: "exact".into(),
                    tmux_session_name: "one-codex".into(),
                    last_active_ms: None,
                    is_live: true,
                    extras: Default::default(),
                },
            }]),
            SourceState::Ready,
            Domain::Sessions,
        );
        let inventory =
            SourceSnapshot::test_live(Some(inventory), SourceState::Ready, Domain::Sessions);
        let result = compose(
            &mut FailureClock::default(),
            source.clone(),
            inventory.clone(),
            discoveries.clone(),
            SourceSnapshot::default(),
            &[],
            &Default::default(),
        );
        let board = result.data().unwrap();
        let entries = &board.session_menus
            [&wt_tui::session_menu_key(Some("one"), wt_tui::SessionTarget::Harness)];
        assert_eq!(entries.len(), 1);
        assert!(entries[0].is_live);
        assert_eq!(
            entries[0].selection.live_slot.as_ref().unwrap().id,
            "$1",
            "the entry carries the exact tmux identity a selection witnesses"
        );
        assert!(!board.session_menus.contains_key("remote:one"));
        assert_eq!(board.terminals["one"][0].name, "one-shell");
        assert_eq!(board.terminals["one"][0].id, "$3");
        assert_eq!(board.terminals["one"][0].created_at, 7);
        assert!(!board.terminals["one"][0].retained);
        assert!(!board.terminals.contains_key("remote:one"));

        // A terminal whose process exited is listed with the identity a
        // stop must match, and a read row with none still has its entry:
        // that is what tells "none running" from "not read yet".
        let mut exited = inventory.data().unwrap().as_ref().clone();
        let shell = exited.all.remove("one-shell").unwrap();
        exited.retained.insert("one-shell".into(), shell);
        let result = compose(
            &mut FailureClock::default(),
            source.clone(),
            SourceSnapshot::test_live(Some(exited), SourceState::Ready, Domain::Sessions),
            discoveries.clone(),
            SourceSnapshot::default(),
            &[],
            &Default::default(),
        );
        let board = result.data().unwrap();
        let [terminal] = board.terminals["one"].as_slice() else {
            panic!("{:?}", board.terminals)
        };
        assert!(terminal.retained);
        assert_eq!((terminal.id.as_str(), terminal.created_at), ("$3", 7));
        // An agent slot tmux keeps with a dead pane: the row's session is no
        // longer live, and says its slot is retained, so the list still
        // draws it.
        let mut killed = inventory.data().unwrap().as_ref().clone();
        let agent = killed.all.remove("one-codex").unwrap();
        killed.retained.insert("one-codex".into(), agent);
        let result = compose(
            &mut FailureClock::default(),
            source.clone(),
            SourceSnapshot::test_live(Some(killed), SourceState::Ready, Domain::Sessions),
            discoveries.clone(),
            SourceSnapshot::default(),
            &[],
            &Default::default(),
        );
        let board = result.data().unwrap();
        let row = board.rows.iter().find(|row| row.key == "one").unwrap();
        assert!(!row.sessions[0].live);
        assert!(row.sessions[0].slot_retained);
        let result = compose(
            &mut FailureClock::default(),
            source.clone(),
            SourceSnapshot::test_live(
                Some(SessionInventory::default()),
                SourceState::Ready,
                Domain::Sessions,
            ),
            discoveries.clone(),
            SourceSnapshot::default(),
            &[],
            &Default::default(),
        );
        assert_eq!(result.data().unwrap().terminals["one"], Vec::new());

        // Without a Ready inventory nothing is claimed as prepared or stopped.
        let failed = compose(
            &mut FailureClock::default(),
            source,
            SourceSnapshot::default().with_state(SourceState::Failed("tmux down".into())),
            discoveries,
            SourceSnapshot::default(),
            &[],
            &Default::default(),
        );
        let failed = failed.data().unwrap();
        assert!(failed.session_menus.is_empty());
        assert!(failed.terminals.is_empty());
    }

    /// A lasting discovery failure recomposed on every activity update keeps
    /// one attention time: the board does not change, so it is not
    /// republished, and an acknowledgement of the line sticks.
    #[test]
    fn a_lasting_lane_failure_recomposes_to_the_same_board() {
        let board =
            SourceSnapshot::test_live(Some(Board::default()), SourceState::Ready, Domain::Git);
        let failed = SourceSnapshot::<SessionDiscoveries>::default()
            .with_state(SourceState::Failed("opencode unavailable".into()));
        let mut failures = FailureClock::default();
        let mut pass = || {
            compose(
                &mut failures,
                board.clone(),
                SourceSnapshot::default(),
                failed.clone(),
                SourceSnapshot::default(),
                &[],
                &Default::default(),
            )
        };
        let first = pass();
        assert_eq!(first.data().unwrap().attention.len(), 1);
        std::thread::sleep(std::time::Duration::from_millis(3));
        assert!(first.same_view(&pass()));
    }

    /// A failure that clears while the board has no data and then recurs is
    /// a new event, not the old one still running.
    #[test]
    fn a_failure_recurring_after_a_board_gap_gets_a_new_time() {
        let board =
            SourceSnapshot::test_live(Some(Board::default()), SourceState::Ready, Domain::Git);
        let failed = SourceSnapshot::<SessionDiscoveries>::default()
            .with_state(SourceState::Failed("opencode unavailable".into()));
        let mut failures = FailureClock::default();
        let mut pass = |board: SourceSnapshot<Board>| {
            compose(
                &mut failures,
                board,
                SourceSnapshot::default(),
                failed.clone(),
                SourceSnapshot::default(),
                &[],
                &Default::default(),
            )
        };
        let first = pass(board.clone()).data().unwrap().attention[0].at_ms;
        pass(SourceSnapshot::default());
        std::thread::sleep(std::time::Duration::from_millis(3));
        let recurred = pass(board).data().unwrap().attention[0].at_ms;
        assert!(recurred > first);
    }

    /// The row's glyph clears when its session's process exits. The details
    /// line reads the same prepared state: what the transcript said while
    /// the session ran (waiting, working) is not said of one that is gone.
    #[test]
    fn a_session_whose_process_exited_is_not_shown_in_a_running_state() {
        let board = SourceSnapshot::test_live(
            Some(Board {
                rows: vec![BoardRow {
                    key: "one".into(),
                    slug: "one".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            SourceState::Ready,
            Domain::Git,
        );
        let discovered = |state| {
            SourceSnapshot::test_live(
                Some(vec![DiscoveredSession {
                    key: SessionKey {
                        slug: "one".into(),
                        harness: wt_core::HarnessId::Claude,
                        session_id: "id".into(),
                    },
                    session: HarnessSession {
                        display_name: "primary".into(),
                        session_id: "id".into(),
                        tmux_session_name: "one".into(),
                        last_active_ms: None,
                        is_live: true,
                        extras: HarnessExtras {
                            derived_state: Some(state),
                            ..Default::default()
                        },
                    },
                }]),
                SourceState::Ready,
                Domain::Sessions,
            )
        };
        let mut running = SessionInventory::default();
        running.all.insert(
            "one".into(),
            crate::session_source::SessionDescriptor {
                name: "one".into(),
                id: "$1".into(),
                created_at: 0,
                attached_clients: 0,
                window_count: 1,
                harness_session_id: None,
            },
        );
        let shown = |inventory: SessionInventory, state| {
            let result = compose(
                &mut FailureClock::default(),
                board.clone(),
                SourceSnapshot::test_live(Some(inventory), SourceState::Ready, Domain::Sessions),
                discovered(state),
                SourceSnapshot::default(),
                &[],
                &Default::default(),
            );
            let row = &result.data().unwrap().rows[0];
            (
                row.sessions[0].state.clone(),
                row.sessions[0].live,
                row.live_sessions.len(),
            )
        };
        assert_eq!(
            shown(running, DerivedState::Waiting),
            ("waiting".into(), true, 1)
        );
        // The process is gone; the transcript has not been read again yet.
        for stale in [
            DerivedState::Waiting,
            DerivedState::Working,
            DerivedState::Asking,
            DerivedState::Polling,
        ] {
            assert_eq!(
                shown(SessionInventory::default(), stale),
                ("unknown".into(), false, 0),
                "{stale:?}"
            );
        }
        // How it ended is said once that is read.
        for ended in [DerivedState::Idle, DerivedState::Abandoned] {
            let (state, live, _) = shown(SessionInventory::default(), ended);
            assert_eq!((state.as_str(), live), (state_name(Some(ended)), false));
        }
    }

    #[test]
    fn failed_inventory_does_not_claim_a_cached_session_is_live() {
        let board = SourceSnapshot::test_live(
            Some(Board {
                rows: vec![BoardRow {
                    slug: "one".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            SourceState::Ready,
            Domain::Git,
        );
        let discoveries = SourceSnapshot::test_live(
            Some(vec![DiscoveredSession {
                key: SessionKey {
                    slug: "one".into(),
                    harness: wt_core::HarnessId::Codex,
                    session_id: "id".into(),
                },
                session: HarnessSession {
                    display_name: "primary".into(),
                    session_id: "id".into(),
                    tmux_session_name: "one-codex".into(),
                    last_active_ms: None,
                    is_live: true,
                    extras: HarnessExtras {
                        derived_state: Some(DerivedState::Working),
                        session_summary: Some("Finished the review".into()),
                        ..Default::default()
                    },
                },
            }]),
            SourceState::Ready,
            Domain::Sessions,
        );
        let result = compose(
            &mut FailureClock::default(),
            board,
            SourceSnapshot::default().with_state(SourceState::Failed("tmux unavailable".into())),
            discoveries,
            SourceSnapshot::default(),
            &[],
            &Default::default(),
        );
        assert!(result.domains()[&Domain::Sessions].is_live());
        let board = result.data().unwrap();
        assert_eq!(board.rows[0].sessions[0].state, "unknown");
        assert_eq!(
            board.rows[0].sessions[0].summary.as_deref(),
            Some("Finished the review")
        );
        assert!(!board.rows[0].sessions[0].live);
        assert!(
            board
                .activity
                .iter()
                .any(|line| line.text.contains("tmux unavailable"))
        );
    }

    #[test]
    fn unproven_reused_slots_are_unknown_until_exact_uuid_is_captured() {
        for harness in [wt_core::HarnessId::Codex, wt_core::HarnessId::Pi] {
            let slot = format!("one-{}", harness.as_str());
            let board = SourceSnapshot::test_live(
                Some(Board {
                    rows: vec![BoardRow {
                        slug: "one".into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                SourceState::Ready,
                Domain::Git,
            );
            let discoveries = SourceSnapshot::test_live(
                Some(
                    vec!["old", "current"]
                        .into_iter()
                        .map(|id| DiscoveredSession {
                            key: SessionKey {
                                slug: "one".into(),
                                harness,
                                session_id: id.into(),
                            },
                            session: HarnessSession {
                                display_name: id.into(),
                                session_id: id.into(),
                                tmux_session_name: slot.clone(),
                                last_active_ms: None,
                                is_live: true,
                                extras: HarnessExtras {
                                    derived_state: Some(DerivedState::Idle),
                                    ..Default::default()
                                },
                            },
                        })
                        .collect(),
                ),
                SourceState::Ready,
                Domain::Sessions,
            );
            let mut inventory = SessionInventory::default();
            inventory.all.insert(
                slot.clone(),
                crate::session_source::SessionDescriptor {
                    name: slot.clone(),
                    id: "tmux-id".into(),
                    created_at: 0,
                    attached_clients: 1,
                    window_count: 1,
                    harness_session_id: None,
                },
            );
            let inventory =
                SourceSnapshot::test_live(Some(inventory), SourceState::Ready, Domain::Sessions);
            let activity = SourceSnapshot::default();
            let result = compose(
                &mut FailureClock::default(),
                board.clone(),
                inventory.clone(),
                discoveries.clone(),
                activity.clone(),
                &[],
                &Default::default(),
            );
            let sessions = &result.data().unwrap().rows[0].sessions;
            assert!(
                sessions
                    .iter()
                    .all(|session| !session.live && session.state == "unknown")
            );
            assert!(result.data().unwrap().rows[0].badge.is_empty());

            let mut inventory = inventory.data().unwrap().as_ref().clone();
            inventory
                .harness_session_ids
                .insert(slot.clone(), "current".into());
            let inventory =
                SourceSnapshot::test_live(Some(inventory), SourceState::Ready, Domain::Sessions);
            let result = compose(
                &mut FailureClock::default(),
                board,
                inventory,
                discoveries,
                activity,
                &[],
                &Default::default(),
            );
            let sessions = &result.data().unwrap().rows[0].sessions;
            let old = sessions.iter().find(|session| session.id == "old").unwrap();
            let current = sessions
                .iter()
                .find(|session| session.id == "current")
                .unwrap();
            assert!(!old.live);
            assert_eq!(old.state, "idle");
            assert!(current.live);
            assert_eq!(current.state, "idle");
        }
    }
}
