use super::*;
use crate::{PrPresentation, UiAction};
use wt_runtime::conformance;

fn board() -> Board {
    Board {
        rows: vec![BoardRow {
            key: "a".into(),
            title: "Old".into(),
            pr: Some(PrPresentation {
                number: Some(7),
                head_sha: Some("abc".into()),
                state: Some("OPEN".into()),
                draft: true,
                ..Default::default()
            }),
            ..Default::default()
        }],
        sections: vec![
            BoardSection {
                key: INBOX_SECTION.into(),
                title: "Inbox".into(),
                rows: vec![0],
                ..Default::default()
            },
            BoardSection {
                key: "Batch".into(),
                title: "Batch".into(),
                ..Default::default()
            },
        ],
        ..Default::default()
    }
}

fn row(kind: impl Into<MutationKind>) -> UiMutation {
    UiMutation {
        target: Target::row(None, "a"),
        kind: kind.into(),
    }
}

fn whole(kind: impl Into<MutationKind>) -> UiMutation {
    UiMutation {
        target: Target::board(None),
        kind: kind.into(),
    }
}

fn with(edit: impl FnOnce(&mut Board)) -> Board {
    let mut board = board();
    edit(&mut board);
    board
}

fn note(id: &str, text: &str) -> crate::NoteView {
    crate::NoteView {
        id: id.into(),
        text: text.into(),
        at_ms: 1,
    }
}

/// The board with its row set aside, as a read lays it out.
fn set_aside() -> Board {
    with(|b| {
        b.rows[0].later = Some(wt_core::SetAside::Open);
        b.sections[0].rows.clear();
        b.later = vec![BoardSection {
            key: format!("{}{INBOX_SECTION}", crate::LATER_PREFIX),
            title: "Inbox".into(),
            rows: vec![0],
            ..Default::default()
        }];
    })
}

fn pr(board: &mut Board) -> &mut PrPresentation {
    board.rows[0].pr.as_mut().unwrap()
}

/// Bringing back one row of a unit set aside a moment ago is a claim of its
/// own, and must not hold the unit's claim until its deadline.
#[test]
fn a_later_claim_is_shown_by_its_first_row() {
    let unit = LayoutChange::Later {
        rows: vec!["a".into(), "stacked".into()],
        aside: Some(wt_core::SetAside::Open),
    };
    let mut read = set_aside();
    let mut stacked = read.rows[0].clone();
    stacked.key = "stacked".into();
    stacked.later = None;
    read.rows.push(stacked);
    read.sections[0].rows.push(1);
    assert_eq!(read.rows[0].key, "a");
    assert!(unit.observed(&Target::board(None), &read));
    assert!(!unit.observed(&Target::board(None), &board()));
}

/// Every mutation kind meets the shared optimistic contract against data a
/// real fetch would return.
#[tokio::test(start_paused = true)]
async fn every_mutation_kind_meets_the_contract() {
    let cases: Vec<(UiMutation, Board, Board)> = vec![
        (
            row(GithubChange::AutoMerge { enable: true }),
            board(),
            with(|b| pr(b).auto_merge_armed = true),
        ),
        (
            row(GithubChange::AutoMerge { enable: false }),
            with(|b| pr(b).auto_merge_armed = true),
            board(),
        ),
        (
            row(GithubChange::MarkReady),
            board(),
            with(|b| pr(b).draft = false),
        ),
        (
            row(GithubChange::Ship),
            board(),
            with(|b| {
                pr(b).draft = false;
                pr(b).merge_queue = Some(Default::default());
            }),
        ),
        (
            row(RowChange::Status {
                state: wt_core::WorkState::Review,
            }),
            board(),
            with(|b| {
                b.rows[0].work = Some(crate::WorkPresentation {
                    record: Some(wt_core::WorkStatusRecord::new(
                        wt_core::WorkState::Review,
                        "2026-10-11T00:00:00Z",
                    )),
                    ..Default::default()
                })
            }),
        ),
        (
            row(RowChange::FullPermissions {
                menu_key: "a".into(),
                on: true,
            }),
            board(),
            with(|b| {
                b.session_full_permissions.insert("a".into());
            }),
        ),
        (
            row(RowChange::FullPermissions {
                menu_key: "a".into(),
                on: false,
            }),
            with(|b| {
                b.session_full_permissions.insert("a".into());
            }),
            board(),
        ),
        (
            row(LayoutChange::MoveSection {
                section: Some("batch".into()),
                burst: Burst::default(),
            }),
            board(),
            with(|b| {
                b.sections[0].rows.clear();
                b.sections[1].rows.push(0);
            }),
        ),
        (
            whole(LayoutChange::FoldSection {
                section: "Batch".into(),
                folded: true,
            }),
            board(),
            with(|b| b.sections[1].folded = true),
        ),
        (
            whole(LayoutChange::Later {
                rows: vec!["a".into()],
                aside: Some(wt_core::SetAside::Open),
            }),
            board(),
            set_aside(),
        ),
        (
            whole(LayoutChange::Later {
                rows: vec!["a".into()],
                aside: None,
            }),
            set_aside(),
            board(),
        ),
        (
            row(LayoutChange::Pass {
                section: INBOX_SECTION.into(),
                unit: "a".into(),
                past: "b".into(),
                down: true,
                burst: Burst::default(),
            }),
            with(|b| {
                b.rows.push(BoardRow {
                    key: "b".into(),
                    ..Default::default()
                });
                b.sections[0].rows = vec![0, 1];
            }),
            with(|b| {
                b.rows.push(BoardRow {
                    key: "b".into(),
                    ..Default::default()
                });
                b.sections[0].rows = vec![1, 0];
            }),
        ),
        (
            row(LayoutChange::Cross {
                unit: "a".into(),
                rows: vec!["a".into()],
                to: "Batch".into(),
                top: true,
                burst: Burst::default(),
            }),
            board(),
            with(|b| {
                b.sections[0].rows.clear();
                b.sections[1].rows.push(0);
            }),
        ),
        (
            whole(LayoutChange::SectionPass {
                section: INBOX_SECTION.into(),
                past: "Batch".into(),
                down: true,
                burst: Burst::default(),
            }),
            board(),
            with(|b| b.sections.swap(0, 1)),
        ),
        (
            whole(LayoutChange::RenameSection {
                old: "Batch".into(),
                new: "Later".into(),
            }),
            board(),
            with(|b| {
                b.sections[1].key = "Later".into();
                b.sections[1].title = "Later".into();
            }),
        ),
        (
            row(RowChange::Title {
                title: "New".into(),
            }),
            board(),
            with(|b| b.rows[0].title = "New".into()),
        ),
        (
            row(RowChange::Base {
                base: Some("feature".into()),
            }),
            board(),
            with(|b| b.rows[0].base_branch = Some("feature".into())),
        ),
        (
            row(RowChange::Issue {
                issue_id: Some("ENG-1".into()),
            }),
            board(),
            with(|b| b.rows[0].issue_id = Some("ENG-1".into())),
        ),
        (
            row(RowChange::Automations { paused: true }),
            board(),
            with(|b| b.rows[0].automations_paused = true),
        ),
        (
            whole(RowChange::Automations { paused: true }),
            board(),
            with(|b| b.automations_pause = wt_core::GlobalPause::toggled(true)),
        ),
        (
            whole(LayoutChange::AttentionSeen { at_ms: 5 }),
            board(),
            with(|b| b.attention_seen_ms = 9),
        ),
        (
            whole(LifecycleChange::Create {
                placement: None,
                request_id: 1,
                input: "new".into(),
                resolved: Some("new".into()),
            }),
            board(),
            with(|b| {
                b.rows.push(BoardRow {
                    key: "new".into(),
                    ..Default::default()
                })
            }),
        ),
        (
            whole(LifecycleChange::Remove {
                keys: vec!["a".into()],
            }),
            board(),
            with(|b| {
                b.rows.clear();
                b.sections[0].rows.clear();
            }),
        ),
        (
            whole(RowChange::Primary {
                harness: Some("OpenCode".into()),
            }),
            board(),
            with(|b| b.display.primary_harness = "opencode".into()),
        ),
        (
            row(RowChange::NoteAdded {
                text: "read the other branch first".into(),
            }),
            board(),
            with(|b| b.rows[0].notes = vec![note("7", "read the other branch first")]),
        ),
        (
            row(RowChange::NoteRemoved { id: "7".into() }),
            with(|b| b.rows[0].notes = vec![note("7", "old"), note("8", "kept")]),
            with(|b| b.rows[0].notes = vec![note("8", "kept")]),
        ),
    ];
    for (mutation, before, after) in cases {
        if matches!(
            mutation.kind,
            MutationKind::Lifecycle(LifecycleChange::Remove { .. })
        ) {
            conformance::mutation_with_projection(mutation, before, after, |mutation, board| {
                let MutationKind::Lifecycle(LifecycleChange::Remove { keys }) = &mutation.kind
                else {
                    unreachable!();
                };
                keys.iter().all(|key| {
                    board
                        .rows
                        .iter()
                        .find(|row| &row.key == key)
                        .is_none_or(|row| {
                            matches!(row.badge.as_str(), "removing" | "checking removal")
                                && row.busy.as_ref().is_some_and(|busy| busy.op == "remove")
                        })
                })
            })
            .await;
        } else if matches!(
            mutation.kind,
            MutationKind::Lifecycle(LifecycleChange::Create { .. })
        ) {
            conformance::mutation_progress_only(mutation, before, after).await;
        } else {
            conformance::mutation(mutation, before, after).await;
        }
    }
}

#[test]
fn every_action_declares_an_effect_and_toggles_use_the_shown_state() {
    let shown = with(|b| {
        pr(b).auto_merge_armed = true;
    });
    let paused = with(|b| {
        b.rows[0].automations_paused = true;
        b.automations_paused = true;
    });
    for (action, expected) in [
        (
            UiAction::ToggleAutomations {
                key: Some("a".into()),
                seen: Some(crate::Seen(false)),
            },
            true,
        ),
        (
            UiAction::ToggleAutomations {
                key: None,
                seen: Some(crate::Seen(false)),
            },
            true,
        ),
        (
            UiAction::ToggleAutomations {
                key: Some("a".into()),
                seen: None,
            },
            false,
        ),
    ] {
        let Effect::Mutation(mutation) = action.effect(&paused) else {
            panic!("automation toggles are mutations");
        };
        assert!(
            matches!(
                mutation.kind,
                MutationKind::Row(RowChange::Automations { paused }) if paused == expected
            ),
            "{action:?}"
        );
    }
    let remote = UiAction::OnHost {
        host: Some("box".into()),
        action: Box::new(UiAction::GithubSetAutoMerge {
            key: "missing".into(),
            enable: false,
            pin: None,
        }),
    }
    .effect(&shown);
    let Effect::Mutation(mutation) = remote else {
        panic!("a GitHub write is a mutation");
    };
    assert_eq!(mutation.target.host.as_deref(), Some("box"));
    assert_eq!(mutation.domains(), [Domain::Github]);
    assert_eq!(
        UiAction::PrepareRemove { key: "a".into() }.effect(&shown),
        Effect::ReadOnly
    );
}

#[test]
fn interactive_entry_never_waits_for_a_board_mutation_stamp() {
    use crate::{SessionMode, SessionSelection, SessionTarget};
    let mut actions = [
        SessionTarget::Shell,
        SessionTarget::Diff,
        SessionTarget::Harness,
        SessionTarget::Manager,
        SessionTarget::WtSource,
        SessionTarget::Dotfiles,
    ]
    .into_iter()
    .map(|target| UiAction::Session {
        key: Some("a".into()),
        target,
    })
    .collect::<Vec<_>>();
    actions.push(UiAction::SelectSession {
        selection: SessionSelection {
            key: Some("a".into()),
            target: SessionTarget::Harness,
            harness: wt_core::HarnessId::Opencode,
            session_id: None,
            live_slot: None,
            managed_name: None,
            mode: SessionMode::New,
            live: false,
            seen_live: None,
        },
    });
    actions.push(UiAction::EnterHarness {
        key: "a".into(),
        harness: wt_core::HarnessId::Opencode,
    });
    for action in actions {
        assert_eq!(action.effect(&board()), Effect::ReadOnly);
        let remote = UiAction::OnHost {
            host: Some("MaxBook".into()),
            action: Box::new(action),
        };
        assert_eq!(remote.effect(&board()), Effect::ReadOnly);
    }
}

#[test]
fn every_declared_domain_can_settle() {
    use crate::{ActionSurface, RemovalRevision, SessionMode, SessionSelection, SessionTarget};
    let revision = RemovalRevision {
        key: "a".into(),
        path: String::new(),
        branch: String::new(),
        head: String::new(),
        digest: String::new(),
        hazards: Vec::new(),
        published_base: None,
    };
    let selection = SessionSelection {
        key: Some("a".into()),
        target: SessionTarget::Harness,
        harness: wt_core::HarnessId::Claude,
        session_id: None,
        live_slot: None,
        managed_name: None,
        mode: SessionMode::New,
        live: false,
        seen_live: None,
    };
    let actions = vec![
        UiAction::HardRefresh,
        UiAction::SetAttentionSeen { at_ms: 1 },
        UiAction::ToggleAutomations {
            key: Some("a".into()),
            seen: None,
        },
        UiAction::ToggleAutomations {
            key: None,
            seen: None,
        },
        UiAction::CancelAutomations,
        UiAction::RestoreRemoved {
            key: "a".into(),
            removed_at: String::new(),
            branch: String::new(),
        },
        UiAction::ToggleRemovedAutomations {
            key: "a".into(),
            seen: None,
        },
        UiAction::PerfInvestigate { report: Vec::new() },
        UiAction::Restack { key: "a".into() },
        UiAction::GithubMarkReady {
            key: "a".into(),
            pin: None,
        },
        UiAction::GithubSetAutoMerge {
            key: "a".into(),
            enable: true,
            pin: None,
        },
        UiAction::GithubShip {
            key: "a".into(),
            pin: None,
        },
        UiAction::KillAction {
            action_key: String::new(),
            run_id: String::new(),
        },
        UiAction::RunAction {
            surface: ActionSurface::Row { key: "a".into() },
            id: String::new(),
            arg: None,
            extras: String::new(),
            seen: None,
        },
        UiAction::FoldSection {
            key: "Batch".into(),
            folded: true,
        },
        UiAction::SetLater {
            keys: vec!["a".into()],
            aside: Some(wt_core::SetAside::Open),
        },
        UiAction::AddNote {
            key: "a".into(),
            text: "one\n  two  ".into(),
        },
        UiAction::DeleteNote {
            key: "a".into(),
            id: "7".into(),
        },
        UiAction::MoveSection {
            key: "a".into(),
            section: Some("Batch".into()),
            seen: None,
        },
        UiAction::Reorder {
            key: Some("a".into()),
            section: INBOX_SECTION.into(),
            down: true,
            step: ReorderStep::Pass {
                unit: "a".into(),
                past: "b".into(),
                units: vec!["a".into(), "b".into()],
            },
        },
        UiAction::Reorder {
            key: Some("a".into()),
            section: INBOX_SECTION.into(),
            down: true,
            step: ReorderStep::Cross {
                unit: "a".into(),
                rows: vec!["a".into()],
                units: vec!["a".into()],
                to: "Batch".into(),
                to_units: Vec::new(),
                meeting: Default::default(),
            },
        },
        UiAction::Reorder {
            key: None,
            section: INBOX_SECTION.into(),
            down: true,
            step: ReorderStep::Section {
                past: "Batch".into(),
                sections: vec![INBOX_SECTION.into(), "Batch".into()],
            },
        },
        UiAction::RenameSection {
            old: "Batch".into(),
            new: "Later".into(),
        },
        UiAction::CyclePrimary,
        UiAction::SetTitle {
            key: "a".into(),
            title: "t".into(),
        },
        UiAction::Create {
            placement: None,
            input: "n".into(),
        },
        UiAction::Remove {
            key: "a".into(),
            force: false,
            revision: Some(revision.clone()),
            seen: None,
        },
        UiAction::SetStatus {
            key: "a".into(),
            state: Some("review".into()),
            note: None,
            verify_after_merge: None,
            verify_in: None,
            seen: None,
        },
        UiAction::SetStatus {
            key: "a".into(),
            state: None,
            note: None,
            verify_after_merge: None,
            verify_in: None,
            seen: None,
        },
        UiAction::SetBase {
            key: "a".into(),
            base: None,
            seen: None,
        },
        UiAction::SetIssueOverride {
            key: "a".into(),
            issue_id: None,
        },
        UiAction::KillSession {
            selection: selection.clone(),
        },
        UiAction::StopSession { selection },
        UiAction::StopTerminal {
            key: "a".into(),
            target: SessionTarget::Shell,
            session_id: String::new(),
            created_at: 0,
        },
    ];
    for action in actions {
        let Effect::Mutation(mutation) = action.effect(&board()) else {
            panic!("{action:?} is a write");
        };
        for domain in mutation.domains() {
            assert!(
                SETTLING_DOMAINS.contains(domain),
                "{action:?} waits on {domain:?}, which no source publishes"
            );
        }
    }
}

#[test]
fn creation_projection_replaces_placeholder_with_the_exact_inventory_row() {
    let mut creating = whole(LifecycleChange::Create {
        placement: None,
        request_id: 1,
        input: "new".into(),
        resolved: None,
    });
    creating.assign_creation(1);
    let mut projected = board();
    creating.apply(&mut projected);
    assert!(projected.rows.last().unwrap().pending_creation);
    creating.target.key = Some("new".into());
    let mut source = board();
    source.rows.push(BoardRow {
        key: "new".into(),
        title: "Real title".into(),
        path: "/actual/new".into(),
        ..Default::default()
    });
    creating.apply(&mut source);
    assert_eq!(source.rows.iter().filter(|row| row.key == "new").count(), 1);
    let actual = source.rows.last().unwrap();
    assert_eq!(actual.title, "Real title");
    assert_eq!(actual.path, "/actual/new");
    assert!(actual.pending_creation);
}

#[test]
fn removal_stays_in_place_until_the_worker_accepts_it() {
    let removing = whole(LifecycleChange::Remove {
        keys: vec!["a".into()],
    });
    let mut latest = with(|b| b.rows[0].title = "New title".into());
    removing.apply(&mut latest);
    assert_eq!(latest.rows[0].title, "New title");
    assert_eq!(latest.rows[0].badge, "checking removal");
    assert!(latest.sections[0].rows.contains(&0));
}

#[test]
fn removal_waits_for_inventory_after_worker_acceptance() {
    let removal = LifecycleChange::Remove {
        keys: vec!["a".into()],
    };
    let target = Target::row(None, "a");
    let mut latest = board();
    assert!(!removal.observed(&target, &latest));
    latest.rows[0].removal = Some(crate::RemovalView::default());
    assert!(!removal.observed(&target, &latest));
    removal.apply(&target, &mut latest);
    assert_eq!(latest.rows[0].badge, "removing");
    latest.rows.clear();
    assert!(removal.observed(&target, &latest));
}

#[test]
fn pending_removal_does_not_hide_a_durable_failure() {
    let removal = LifecycleChange::Remove {
        keys: vec!["a".into()],
    };
    let target = Target::row(None, "a");
    let mut latest = board();
    latest.rows[0].removal = Some(crate::RemovalView {
        error: Some("denied".into()),
        ..Default::default()
    });
    latest.rows[0].badge = "Removal failed".into();
    removal.apply(&target, &mut latest);
    assert_eq!(latest.rows[0].badge, "Removal failed");
    assert!(latest.rows[0].busy.is_none());
}

#[test]
fn a_git_backed_change_names_the_rows_its_host_reads_again() {
    let board = board();
    let rows = |action: UiAction| action.effect(&board).rows();
    assert_eq!(
        rows(UiAction::Restack { key: "a".into() }),
        Some(vec!["a".to_owned()])
    );
    // Creation's row does not exist yet: listing the rows again shows it.
    assert_eq!(
        rows(UiAction::Create {
            input: "new".into(),
            placement: None,
        }),
        Some(Vec::new())
    );
    // With no row to name, every row is read.
    assert_eq!(rows(UiAction::PerfInvestigate { report: Vec::new() }), None);
    // One entry that removes several rows is confirmed by each of them.
    let removal = whole(LifecycleChange::Remove {
        keys: vec!["a".into(), "b".into()],
    });
    assert_eq!(
        removal.confirming(),
        vec![Target::row(None, "a"), Target::row(None, "b")]
    );
    assert_eq!(
        Effect::Mutation(removal).rows(),
        Some(vec!["a".to_owned(), "b".to_owned()])
    );
}

/// The host records a cleared fork base as the trunk, so the confirming
/// read shows the trunk where the person chose "none". Read as a different
/// base, the change stayed pending until its deadline and was then reported
/// as never shown.
#[test]
fn a_cleared_fork_base_is_shown_by_the_trunk_the_host_records() {
    let on = |base: Option<&str>| {
        with(|b| {
            b.display.trunk = "main".into();
            b.rows[0].base_branch = base.map(str::to_owned);
        })
    };
    let cleared = row(RowChange::Base { base: None });
    assert!(cleared.observed(&on(Some("main"))));
    assert!(cleared.observed(&on(None)));
    assert!(!cleared.observed(&on(Some("feature"))));
    let stacked = row(RowChange::Base {
        base: Some("feature".into()),
    });
    assert!(stacked.observed(&on(Some("feature"))));
    assert!(!stacked.observed(&on(Some("main"))));
}

/// Filing a row in a section not on the board shows it where the next read
/// will draw it: a remembered one at its stored place, a new one after the
/// stored ones, either before the Landed block.
#[test]
fn a_section_not_on_the_board_is_shown_where_it_is_stored() {
    let section = |key: &str, rows: Vec<usize>| BoardSection {
        key: key.into(),
        title: key.trim_start_matches('\0').into(),
        rows,
        ..Default::default()
    };
    let shown = Board {
        rows: ["a", "b", "c"]
            .map(|key| BoardRow {
                key: key.into(),
                ..Default::default()
            })
            .to_vec(),
        sections: vec![
            section(INBOX_SECTION, vec![0]),
            section("First", vec![1]),
            section("Third", vec![2]),
            section(crate::LANDED_SECTION, vec![]),
        ],
        section_order: vec!["First".into(), "Second".into(), "Third".into()],
        ..Default::default()
    };
    for (name, drawn) in [
        ("Second", ["First", "Second", "Third"]),
        ("New", ["First", "Third", "New"]),
    ] {
        let mut board = shown.clone();
        row(LayoutChange::MoveSection {
            section: Some(name.into()),
            burst: Burst::default(),
        })
        .apply(&mut board);
        let keys: Vec<&str> = board
            .sections
            .iter()
            .filter(|section| section.drawn() || section.owed_block())
            .map(|section| section.key.as_str())
            .collect();
        let mut expected = drawn.to_vec();
        expected.push(crate::LANDED_SECTION);
        assert_eq!(keys, expected, "{name}");
    }
}
