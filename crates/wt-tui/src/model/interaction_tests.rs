//! Key sequences pinned to the actions, selection and toasts they produce.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use wt_runtime::{SourceSnapshot, SourceState};

use super::*;
use crate::{ActionSurface, Seen, SessionMode, SessionSelection};
use crate::{
    ConfirmAction, PickerAction, PickerOption, SessionTarget, TextAction, UiAction, UiModal,
    UiReply,
};

fn press(model: &mut Model, code: KeyCode) -> InputResult {
    model.input(KeyEvent::from(code), 20)
}

fn press_with(model: &mut Model, code: KeyCode, modifiers: KeyModifiers) -> InputResult {
    model.input(KeyEvent::new(code, modifiers), 20)
}

fn ch(model: &mut Model, letter: char) -> InputResult {
    press(model, KeyCode::Char(letter))
}

fn toast(model: &Model) -> Option<&str> {
    model.toast.as_ref().map(|(text, _)| text.as_str())
}

fn board(keys: &[&str]) -> Board {
    Board {
        rows: keys
            .iter()
            .map(|key| BoardRow {
                key: (*key).into(),
                slug: (*key).into(),
                title: (*key).into(),
                branch: format!("branch-{key}"),
                ..BoardRow::default()
            })
            .collect(),
        ..Board::default()
    }
}

fn ready(board: Board) -> SourceSnapshot<Board> {
    SourceSnapshot::test_live(Some(board), SourceState::Ready, wt_core::Domain::Git)
}

fn section(key: &str, rows: Vec<usize>, folded: bool) -> BoardSection {
    BoardSection {
        key: key.into(),
        title: key.into(),
        folded,
        rows,
    }
}

fn model_with(keys: &[&str]) -> Model {
    let mut model = Model::default();
    model.apply(ready(board(keys)));
    model
}

fn picker_selected(model: &Model) -> Option<usize> {
    match &model.interaction {
        Interaction::Picker(picker) => Some(picker.selected),
        _ => None,
    }
}

/// The section picker as `l` builds it for a row filed in Batch.
fn section_picker(model: &mut Model) {
    let listed = |value: Option<&str>, label: &str, detail: Option<&str>| PickerOption {
        value: value.map(str::to_owned),
        label: label.into(),
        chord: None,
        note: None,
        verify_after_merge: None,
        verify_in: None,
        detail: detail.map(str::to_owned),
        group: None,
    };
    model.reply(UiReply {
        modal: Some(UiModal::Picker {
            action: PickerAction::Section {
                key: "one".into(),
                seen: Some(Seen(Some("Batch".into()))),
            },
            title: "Move one to section".into(),
            options: vec![
                listed(None, "Inbox", None),
                listed(Some("Batch"), "Batch", Some("here")),
                listed(
                    Some("Later this week"),
                    "Later this week",
                    Some("2 worktrees"),
                ),
                listed(Some("Release"), "Release", Some("3d ago")),
            ],
            selected: 0,
        }),
        ..Default::default()
    });
}

fn typed(model: &mut Model, text: &str) {
    for letter in text.chars() {
        ch(model, letter);
    }
}

fn shown_choices(model: &Model) -> (Vec<crate::model::SectionChoice>, usize) {
    let Interaction::Picker(picker) = &model.interaction else {
        panic!("the section picker should be open")
    };
    let choices = crate::model::section_choices(picker);
    let cursor = crate::model::section_cursor(picker, &choices);
    (choices, cursor)
}

#[test]
fn the_section_picker_opens_on_the_list_where_the_standard_keys_move() {
    let mut model = model_with(&["one"]);
    section_picker(&mut model);
    typed(&mut model, "j");
    assert_eq!(shown_choices(&model).1, 1);
    typed(&mut model, "jk");
    assert_eq!(shown_choices(&model).1, 1);
    typed(&mut model, "G");
    assert_eq!(shown_choices(&model).1, 3);
    typed(&mut model, "g");
    assert_eq!(shown_choices(&model).1, 0);
    press(&mut model, KeyCode::End);
    assert_eq!(shown_choices(&model).1, 3);
    // Nothing typed: the list is whole and offers no new section.
    assert_eq!(shown_choices(&model).0.len(), 4);
    assert_eq!(press(&mut model, KeyCode::Char('q')), InputResult::Draw);
    assert!(matches!(model.interaction, Interaction::None));
}

#[test]
fn slash_searches_the_section_picker_and_enter_moves_to_the_match() {
    use crate::model::SectionChoice::{Create, Listed};
    let mut model = model_with(&["one"]);
    section_picker(&mut model);
    // In a search, letters type, even the ones the list takes as keys.
    typed(&mut model, "/l");
    assert_eq!(
        shown_choices(&model),
        (vec![Listed(2), Listed(3), Create("l".into())], 0)
    );
    typed(&mut model, "at");
    assert_eq!(
        shown_choices(&model),
        (vec![Listed(2), Create("lat".into())], 0)
    );
    press(&mut model, KeyCode::Down);
    assert_eq!(shown_choices(&model).1, 1);
    press(&mut model, KeyCode::Up);
    assert_eq!(
        press(&mut model, KeyCode::Enter),
        InputResult::Action(UiAction::MoveSection {
            key: "one".into(),
            section: Some("Later this week".into()),
            seen: Some(Seen(Some("Batch".into()))),
        })
    );
}

#[test]
fn a_name_the_search_does_not_list_is_the_one_row_and_enter_creates_it() {
    use crate::model::SectionChoice::Create;
    let mut model = model_with(&["one"]);
    section_picker(&mut model);
    typed(&mut model, "/Ship Friday");
    assert_eq!(
        shown_choices(&model),
        (vec![Create("Ship Friday".into())], 0)
    );
    assert_eq!(
        press(&mut model, KeyCode::Enter),
        InputResult::Action(UiAction::MoveSection {
            key: "one".into(),
            section: Some("Ship Friday".into()),
            seen: Some(Seen(Some("Batch".into()))),
        })
    );
    // A paste starts the search with the name.
    section_picker(&mut model);
    model.paste("Ship Friday");
    assert_eq!(
        shown_choices(&model),
        (vec![Create("Ship Friday".into())], 0)
    );
    // A listed name in another case is that section, not a new one.
    section_picker(&mut model);
    typed(&mut model, "/release");
    assert_eq!(shown_choices(&model).0.len(), 1);
    assert!(matches!(
        press(&mut model, KeyCode::Enter),
        InputResult::Action(UiAction::MoveSection { section: Some(name), .. }) if name == "Release"
    ));
}

#[test]
fn esc_leaves_the_section_search_then_closes_the_picker() {
    let mut model = model_with(&["one"]);
    section_picker(&mut model);
    typed(&mut model, "/zz");
    assert_eq!(shown_choices(&model).0.len(), 1);
    assert_eq!(press(&mut model, KeyCode::Esc), InputResult::Draw);
    let Interaction::Picker(picker) = &model.interaction else {
        panic!("the first Esc only leaves the search")
    };
    assert!(picker.filter.is_none());
    assert_eq!(shown_choices(&model).0.len(), 4);
    // Back on the list, j moves again rather than typing.
    typed(&mut model, "j");
    assert_eq!(shown_choices(&model).1, 1);
    assert_eq!(press(&mut model, KeyCode::Esc), InputResult::Draw);
    assert!(matches!(model.interaction, Interaction::None));
    // Ctrl+C closes from inside a search.
    section_picker(&mut model);
    typed(&mut model, "/z");
    model.input(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL), 20);
    assert!(matches!(model.interaction, Interaction::None));
}

#[test]
fn the_section_picker_moves_closes_and_says_when_the_row_is_already_there() {
    let mut model = model_with(&["one"]);
    section_picker(&mut model);
    press(&mut model, KeyCode::Down);
    assert_eq!(shown_choices(&model).1, 1);
    assert_eq!(press(&mut model, KeyCode::Enter), InputResult::Draw);
    assert!(matches!(model.interaction, Interaction::None));
    assert_eq!(
        model.toast.as_ref().map(|(text, _)| text.as_str()),
        Some("already in Batch")
    );
}

#[test]
fn backspace_on_an_empty_extras_prompt_keeps_it_open() {
    let mut model = model_with(&["one"]);
    model.reply(UiReply {
        modal: Some(UiModal::Text {
            action: TextAction::ActionExtras {
                surface: ActionSurface::Row { key: "one".into() },
                id: "custom".into(),
                arg: None,
                seen: None,
            },
            prompt: "Prompt: ".into(),
            initial: String::new(),
            allow_empty: false,
        }),
        ..Default::default()
    });
    assert_eq!(
        press(&mut model, KeyCode::Backspace),
        InputResult::Unchanged
    );
    assert!(matches!(model.interaction, Interaction::Text(_)));
    press(&mut model, KeyCode::Esc);
    assert!(!matches!(model.interaction, Interaction::Text(_)));
}

#[test]
fn confirm_cancels_on_n() {
    let mut model = model_with(&["one"]);
    model.reply(UiReply {
        modal: Some(UiModal::Confirm {
            action: ConfirmAction::HardRefresh,
            title: "Clear?".into(),
            lines: vec![],
            cancel_key: None,
        }),
        ..Default::default()
    });
    assert_eq!(ch(&mut model, 'n'), InputResult::Draw);
    assert!(matches!(model.interaction, Interaction::None));
}

#[test]
fn palettes_confirm_on_their_own_opener_and_ignore_digits() {
    // The first entry of each palette: a row's shell action commits; the
    // manager's and a slot's is their session, which says why it cannot be
    // offered before its sessions are read.
    for (opener, first) in [('M', ""), ('<', ""), ('!', "teardown")] {
        let mut shown = crate::menus::palette::fixtures::board();
        shown.rows[0].action_facts.tracker_id = true;
        let mut model = Model::default();
        model.apply(SourceSnapshot::test_live(
            Some(shown),
            SourceState::Ready,
            wt_core::Domain::Git,
        ));
        assert_eq!(ch(&mut model, opener), InputResult::Draw);
        assert_eq!(ch(&mut model, '1'), InputResult::Unchanged);
        let committed = ch(&mut model, opener);
        if first.is_empty() {
            assert_eq!(committed, InputResult::Draw, "{opener}");
            assert_eq!(
                toast(&model),
                Some("sessions: session list not loaded yet"),
                "{opener}"
            );
            continue;
        }
        match &model.interaction {
            Interaction::Text(prompt) => assert!(
                matches!(&prompt.action, TextAction::ActionExtras { id, .. } if id == first),
                "{opener}"
            ),
            _ => assert!(
                matches!(&committed, InputResult::Action(UiAction::RunAction { id, .. }) if id == first),
                "{opener}: {committed:?}"
            ),
        }
    }
}

#[test]
fn shift_f12_opens_the_harness_picker_and_letters_or_f12_commit() {
    use wt_core::HarnessId::*;
    let mut prepared = board(&["one"]);
    prepared.display.harnesses = vec![Claude, Codex, Opencode];
    prepared.display.primary = Some(Codex);
    let mut model = Model::default();
    model.apply(ready(prepared));
    // The board builds the chooser: no host request, cursor on the primary.
    assert_eq!(
        press_with(&mut model, KeyCode::F(12), KeyModifiers::SHIFT),
        InputResult::Draw
    );
    assert_eq!(picker_selected(&model), Some(1));
    let harness_picker = || UiReply {
        modal: Some(UiModal::Picker {
            action: PickerAction::Harness { key: "one".into() },
            title: "Start agent".into(),
            options: ["claude", "codex", "opencode"]
                .into_iter()
                .zip(['c', 'x', 'o'])
                .map(|(value, chord)| PickerOption {
                    value: Some(value.into()),
                    label: value.into(),
                    chord: Some(chord),
                    note: None,
                    verify_after_merge: None,
                    verify_in: None,
                    detail: None,
                    group: None,
                })
                .collect(),
            selected: 0,
        }),
        ..Default::default()
    };
    model.reply(harness_picker());
    assert_eq!(
        ch(&mut model, 'x'),
        InputResult::Action(UiAction::EnterHarness {
            key: "one".into(),
            harness: wt_core::HarnessId::Codex,
        })
    );
    model.reply(harness_picker());
    ch(&mut model, 'j');
    ch(&mut model, 'j');
    assert_eq!(
        press_with(&mut model, KeyCode::F(12), KeyModifiers::SHIFT),
        InputResult::Action(UiAction::EnterHarness {
            key: "one".into(),
            harness: wt_core::HarnessId::Opencode,
        })
    );
}

#[test]
fn reorder_across_sections_keeps_the_cursor_on_the_moved_row() {
    let mut model = Model::default();
    let mut first = board(&["a", "b", "c"]);
    first.sections = vec![
        section("One", vec![0, 1], false),
        section("Two", vec![2], false),
    ];
    model.apply(ready(first.clone()));
    ch(&mut model, 'j');
    assert_eq!(model.selected_row().unwrap().key, "b");
    let InputResult::Action(action @ UiAction::Reorder { .. }) = ch(&mut model, 'J') else {
        panic!("J must reorder the selected row");
    };
    model.begin_action(1, &action);
    // Request setup and unrelated reads can present the old layout first.
    model.apply(ready(first.clone()));
    model.apply(ready(first.clone()));
    let mut moved = first;
    moved.sections = vec![
        section("One", vec![0], false),
        section("Two", vec![1, 2], false),
    ];
    model.reply(UiReply {
        operation_id: Some(1),
        outcome: Some(crate::ReplyOutcome::Accepted(wt_runtime::Stamp::now())),
        ..Default::default()
    });
    model.apply(SourceSnapshot::test_live(
        Some(moved),
        SourceState::Ready,
        wt_core::Domain::Metadata,
    ));
    assert!(model.pending.is_empty());
    assert_eq!(model.selected_row().unwrap().key, "b");
}

#[test]
fn reorder_follows_the_row_up_into_the_previous_section() {
    let mut model = Model::default();
    let mut first = board(&["a", "b", "c"]);
    first.sections = vec![
        section("One", vec![0], false),
        section("Two", vec![1, 2], false),
    ];
    model.apply(ready(first.clone()));
    model.select(model.row_position("b").unwrap());
    let InputResult::Action(action @ UiAction::Reorder { .. }) = ch(&mut model, 'K') else {
        panic!("K must reorder the selected row");
    };
    model.begin_action(1, &action);
    model.apply(ready(first.clone()));
    first.sections = vec![
        section("One", vec![0, 1], false),
        section("Two", vec![2], false),
    ];
    model.apply(ready(first));
    assert_eq!(model.selected_row().unwrap().key, "b");
}

#[test]
fn reorder_does_not_take_selection_back_after_manual_navigation() {
    let mut model = Model::default();
    let mut first = board(&["a", "b", "c"]);
    first.sections = vec![
        section("One", vec![0, 1], false),
        section("Two", vec![2], false),
    ];
    model.apply(ready(first.clone()));
    model.select(model.row_position("b").unwrap());
    let InputResult::Action(action) = ch(&mut model, 'J') else {
        panic!("J must reorder the selected row");
    };
    model.begin_action(1, &action);
    ch(&mut model, 'k');
    assert_eq!(model.selected_row().unwrap().key, "a");
    first.sections = vec![
        section("One", vec![0], false),
        section("Two", vec![1, 2], false),
    ];
    model.apply(ready(first));
    assert_eq!(model.selected_row().unwrap().key, "a");
}

#[test]
fn filing_in_another_section_keeps_the_cursor_on_the_neighbor() {
    let mut model = Model::default();
    let mut first = board(&["a", "b", "c"]);
    first.sections = vec![
        section("One", vec![0, 1], false),
        section("Two", vec![2], false),
    ];
    model.apply(ready(first));
    model.begin_action(
        1,
        &UiAction::MoveSection {
            key: "a".into(),
            section: Some("Two".into()),
            seen: None,
        },
    );
    assert_eq!(model.selected_row().unwrap().key, "b");
}

fn landed_section(rows: Vec<usize>, folded: bool) -> BoardSection {
    BoardSection {
        key: crate::LANDED_SECTION.into(),
        title: crate::LANDED_TITLE.into(),
        folded,
        rows,
    }
}

#[test]
fn a_row_wt_moves_to_the_landed_block_keeps_the_cursor() {
    let mut model = Model::default();
    let mut first = board(&["a", "b", "c"]);
    first.sections = vec![
        section("One", vec![0, 1], false),
        landed_section(vec![2], false),
    ];
    model.apply(ready(first.clone()));
    // It lands: nobody filed it, so the cursor goes with it.
    model.select(model.row_position("a").unwrap());
    first.sections = vec![
        section("One", vec![1], false),
        landed_section(vec![2, 0], false),
    ];
    model.apply(ready(first.clone()));
    assert_eq!(model.selected_row().unwrap().key, "a");
    assert_eq!(model.selected_section().unwrap().key, crate::LANDED_SECTION);
    // Into the folded block, its header stands for the row.
    model.select(model.row_position("b").unwrap());
    first.sections = vec![
        section("One", vec![], false),
        landed_section(vec![2, 0, 1], true),
    ];
    model.apply(ready(first.clone()));
    assert!(model.selected_row().is_none());
    assert_eq!(model.selected_section().unwrap().key, crate::LANDED_SECTION);
    // A row someone else files by hand still leaves the cursor in place.
    let mut second = board(&["a", "b", "c", "d"]);
    second.sections = vec![
        section("One", vec![1, 3], false),
        landed_section(vec![2, 0], false),
    ];
    model.apply(ready(second.clone()));
    model.select(model.row_position("b").unwrap());
    second.sections = vec![
        section("One", vec![3], false),
        section("Two", vec![1], false),
        landed_section(vec![2, 0], false),
    ];
    model.apply(ready(second));
    assert_ne!(model.selected_row().map(|row| row.key.as_str()), Some("b"));
}

#[test]
fn rows_in_the_landed_block_are_not_filed_reordered_or_built_on() {
    let mut model = Model::default();
    let mut value = board(&["a", "b"]);
    value.section_order = vec!["One".into()];
    value.sections = vec![
        section("One", vec![0], false),
        landed_section(vec![1], false),
    ];
    model.apply(ready(value.clone()));
    model.select(model.row_position("b").unwrap());
    let refusal = "Landed is derived from what landed rows owe; its rows cannot be moved by hand";
    for key in ['J', 'K'] {
        assert_eq!(ch(&mut model, key), InputResult::Draw);
        assert_eq!(toast(&model), Some(refusal));
    }
    assert!(model.pending_selection.is_none());
    // A new worktree started from here is not filed under the block.
    assert_eq!(model.creation_placement(), None);
    // The move menu refuses the row, and never offers the block.
    let menu = |key: &str| UiAction::PrepareSection { key: key.into() }.menu(&value);
    let crate::Menu::Local(crate::LocalMenu::Notice(text)) = menu("b") else {
        panic!("a derived row must not open the picker")
    };
    assert_eq!(text, refusal);
    let crate::Menu::Local(crate::LocalMenu::Modal { modal, .. }) = menu("a") else {
        panic!("a filed row opens the picker")
    };
    let UiModal::Picker { options, .. } = *modal else {
        panic!("expected a picker")
    };
    assert!(
        options.iter().all(|option| option.label != "Landed"
            && !option
                .value
                .as_deref()
                .is_some_and(|value| value.starts_with(crate::OWED_BLOCK_PREFIX))),
        "{options:?}"
    );
    // Neither can it be renamed or deleted.
    model.apply(ready({
        let mut folded = value.clone();
        folded.sections[1].folded = true;
        folded
    }));
    model.select(model.section_position(crate::LANDED_SECTION).unwrap());
    assert_eq!(ch(&mut model, 'L'), InputResult::Unchanged);
    ch(&mut model, 'D');
    assert_eq!(
        toast(&model),
        Some("Landed is not a section you can delete")
    );
}

#[test]
fn tab_unfold_lands_on_the_first_row_and_rows_outside_sections_toast() {
    let mut model = Model::default();
    let mut folded = board(&["a", "b"]);
    folded.sections = vec![section("One", vec![0, 1], true)];
    model.apply(ready(folded.clone()));
    assert!(matches!(
        model.selected_item(),
        Some(VisualItem::Section(0))
    ));
    assert_eq!(
        press(&mut model, KeyCode::Tab),
        InputResult::Action(UiAction::FoldSection {
            key: "One".into(),
            folded: false,
        })
    );
    let mut open = folded;
    open.sections[0].folded = false;
    model.apply(ready(open));
    assert_eq!(model.selected_row().unwrap().key, "a");

    let mut model = model_with(&["a"]);
    assert_eq!(press(&mut model, KeyCode::Tab), InputResult::Draw);
    assert_eq!(toast(&model), Some("no section here to fold"));
}

#[test]
fn n_is_always_local_and_ctrl_n_needs_a_remote() {
    let mut remote = board(&["one"]);
    remote.hosts = vec![
        HostChoice {
            id: None,
            label: "local".into(),
            sign_in_needed: Vec::new(),
        },
        HostChoice {
            id: Some("builder".into()),
            label: "builder".into(),
            sign_in_needed: Vec::new(),
        },
    ];
    let mut model = Model::default();
    model.apply(ready(remote));
    assert_eq!(ch(&mut model, 'n'), InputResult::Draw);
    assert!(matches!(
        &model.interaction,
        Interaction::Text(TextPrompt {
            action: TextAction::Create { placement: None },
            ..
        })
    ));
    press(&mut model, KeyCode::Esc);
    // Ctrl+N builds the host picker from the board, without a host request.
    assert_eq!(
        press_with(&mut model, KeyCode::Char('n'), KeyModifiers::CONTROL),
        InputResult::Draw
    );
    let Interaction::Picker(picker) = &model.interaction else {
        panic!("Ctrl+N should open the host picker");
    };
    assert_eq!(picker.title, "Choose host");
    assert_eq!(picker.options.len(), 2);

    let mut model = model_with(&["one"]);
    assert_eq!(
        press_with(&mut model, KeyCode::Char('n'), KeyModifiers::CONTROL),
        InputResult::Draw
    );
    assert_eq!(toast(&model), Some("[[remotes]] is not configured"));
}

#[test]
fn tab_moves_a_new_worktree_between_hosts_and_n_remembers_the_choice() {
    let mut remote = board(&["one"]);
    remote.hosts = vec![
        HostChoice {
            id: None,
            label: "This machine".into(),
            sign_in_needed: Vec::new(),
        },
        HostChoice {
            id: Some("beast".into()),
            label: "Beast".into(),
            sign_in_needed: Vec::new(),
        },
    ];
    let mut model = Model::default();
    model.apply(ready(remote));
    let prompt = |model: &Model| match &model.interaction {
        Interaction::Text(prompt) => prompt.prompt.clone(),
        _ => String::new(),
    };

    ch(&mut model, 'n');
    assert_eq!(prompt(&model), "New worktree on This machine (Tab: host): ");
    assert_eq!(press(&mut model, KeyCode::Tab), InputResult::Draw);
    assert_eq!(prompt(&model), "New worktree on Beast (Tab: host): ");
    for letter in "fix".chars() {
        ch(&mut model, letter);
    }
    assert_eq!(
        press(&mut model, KeyCode::Enter),
        InputResult::Action(UiAction::OnHost {
            host: Some("beast".into()),
            action: Box::new(UiAction::Create {
                placement: None,
                input: "fix".into()
            }),
        })
    );

    // The next `n` starts on the remembered host; Tab wraps back to local.
    ch(&mut model, 'n');
    assert_eq!(prompt(&model), "New worktree on Beast (Tab: host): ");
    press(&mut model, KeyCode::Tab);
    assert_eq!(prompt(&model), "New worktree on This machine (Tab: host): ");
    ch(&mut model, 'x');
    assert_eq!(
        press(&mut model, KeyCode::Enter),
        InputResult::Action(UiAction::Create {
            placement: None,
            input: "x".into()
        })
    );
}

#[test]
fn a_single_host_keeps_the_plain_create_prompt_and_tab_edits_nothing() {
    let mut model = model_with(&["one"]);
    ch(&mut model, 'n');
    match &model.interaction {
        Interaction::Text(prompt) => assert_eq!(prompt.prompt, "New worktree name: "),
        _ => panic!("create prompt expected"),
    }
    press(&mut model, KeyCode::Tab);
    assert!(model.interaction_host.is_none());
}

#[test]
fn esc_returns_output_focus_and_o_opens_the_main_clone() {
    let mut model = model_with(&["one"]);
    ch(&mut model, '"');
    assert_ne!(model.output.feed, crate::output::Feed::Attention);
    assert_eq!(press(&mut model, KeyCode::Esc), InputResult::Draw);
    assert_eq!(model.output.feed, crate::output::Feed::Attention);
    assert_eq!(
        ch(&mut model, 'O'),
        InputResult::Action(UiAction::OpenSlotEditor {
            target: SessionTarget::Manager
        })
    );
    model.history.active = true;
    assert_eq!(
        ch(&mut model, 'O'),
        InputResult::Action(UiAction::OpenSlotEditor {
            target: SessionTarget::Manager
        })
    );
}

#[test]
fn history_shares_the_activity_feed_keys() {
    let mut model = model_with(&["one"]);
    model.history.active = true;
    assert_eq!(model.output.feed, crate::output::Feed::Attention);
    assert_eq!(ch(&mut model, 'x'), model.notify("attention feed is empty"));
    std::sync::Arc::make_mut(&mut model.board).attention = vec![Default::default()];
    assert!(matches!(
        ch(&mut model, 'x'),
        InputResult::Action(UiAction::SetAttentionSeen { .. })
    ));
    assert_eq!(ch(&mut model, '"'), InputResult::Draw);
    assert_ne!(model.output.feed, crate::output::Feed::Attention);
    // Still in history: its own keys keep working.
    assert!(model.history.active);
}

fn review_board() -> Board {
    let mut value = board(&["a"]);
    value.sections = vec![section("Inbox", vec![0], false)];
    value.review_requests = (1..=3)
        .map(|number| ReviewRequestRow {
            url: format!("https://github.com/a/b/pull/{number}"),
            number,
            updated_at: "rev".into(),
            branch: format!("review-{number}"),
            ..Default::default()
        })
        .collect();
    value
}

#[test]
fn review_rows_open_their_pr_and_dismiss_to_the_next() {
    let mut model = Model::default();
    model.apply(ready(review_board()));
    ch(&mut model, 'j');
    ch(&mut model, 'j');
    assert_eq!(model.selected_review().unwrap().number, 2);
    assert_eq!(
        press(&mut model, KeyCode::Enter),
        InputResult::Action(UiAction::OpenLink {
            url: "https://github.com/a/b/pull/2".into()
        })
    );
    assert!(matches!(
        ch(&mut model, 'd'),
        InputResult::Action(UiAction::OnHost { .. })
    ));
    let mut dismissed = review_board();
    dismissed.review_requests.remove(1);
    model.apply(ready(dismissed));
    assert_eq!(model.selected_review().unwrap().number, 3);
}

#[test]
fn review_fold_keeps_the_cursor_on_the_header() {
    let mut model = Model::default();
    model.apply(ready(review_board()));
    ch(&mut model, 'j');
    assert_eq!(press(&mut model, KeyCode::Tab), InputResult::Draw);
    assert!(matches!(
        model.selected_item(),
        Some(VisualItem::ReviewHeader)
    ));
    press(&mut model, KeyCode::Tab);
    assert_eq!(model.selected_review().unwrap().number, 1);
}

#[test]
fn perf_i_investigates_and_c_toggles_continuous() {
    let mut model = model_with(&["a"]);
    ch(&mut model, 'P');
    assert_eq!(ch(&mut model, 'i'), InputResult::Draw);
    assert_eq!(toast(&model), Some("no perf sample yet"));
    let mut value = board(&["a"]);
    value.perf = vec!["cpu 90%".into()];
    model.apply(ready(value));
    assert_eq!(
        ch(&mut model, 'i'),
        InputResult::Action(UiAction::PerfInvestigate {
            report: vec!["cpu 90%".into()]
        })
    );
    assert_eq!(
        ch(&mut model, 'c'),
        InputResult::Action(UiAction::SetPerf {
            active: true,
            continuous: true,
            refresh: false,
        })
    );
}

#[test]
fn feedback_toasts_replace_silent_no_ops() {
    let mut model = model_with(&["a"]);
    assert_eq!(ch(&mut model, ' '), InputResult::Draw);
    assert_eq!(toast(&model), Some("nothing needs you"));
    ch(&mut model, 'p');
    assert_eq!(toast(&model), Some("no PR for this branch"));
    ch(&mut model, 's');
    assert_eq!(toast(&model), Some("no dev server running"));
    ch(&mut model, 'x');
    assert_eq!(toast(&model), Some("attention feed is empty"));
    ch(&mut model, 'A');
    assert_eq!(
        toast(&model),
        Some("no [[automations]] configured and nothing is waiting")
    );
    ch(&mut model, 'Q');
    assert!(matches!(model.interaction, Interaction::None));
    // A row that waits for something has fires to list and to pause.
    let mut waiting = board(&["a"]);
    waiting.rows[0].watches = vec![crate::WatchView::default()];
    let mut model = Model::default();
    model.apply(ready(waiting));
    ch(&mut model, 'Q');
    assert!(matches!(model.interaction, Interaction::Automations { .. }));

    let mut model = Model::default();
    assert_eq!(ch(&mut model, '!'), InputResult::Draw);
    assert_eq!(toast(&model), Some("select a worktree first"));
}

#[test]
fn yank_keeps_unavailable_entries_in_place() {
    let mut value = board(&["a"]);
    value.rows[0].dev_url = Some("http://localhost:8701".into());
    let mut model = Model::default();
    model.apply(ready(value));
    ch(&mut model, 'y');
    let letters: Vec<_> = model.yank_choices().iter().map(|(key, ..)| *key).collect();
    assert_eq!(letters, ['b', 'd', 'p', 'n', 'i', 'I', 'r']);
    assert_eq!(
        ch(&mut model, 'd'),
        InputResult::Action(UiAction::Copy {
            value: "http://localhost:8701".into(),
            label: "dev URL".into(),
        })
    );
    let mut model = Model::default();
    model.apply(ready(board(&["a"])));
    ch(&mut model, 'y');
    assert_eq!(ch(&mut model, '2'), InputResult::Draw);
    assert_eq!(toast(&model), Some("nothing to yank"));
}

#[test]
fn status_note_starts_empty() {
    let mut model = model_with(&["a"]);
    model.reply(UiReply {
        modal: Some(UiModal::Picker {
            action: PickerAction::Status {
                key: "a".into(),
                seen: None,
            },
            title: "Status".into(),
            options: vec![PickerOption {
                value: Some("working".into()),
                label: "working".into(),
                chord: Some('w'),
                note: Some("old note".into()),
                verify_after_merge: None,
                verify_in: None,
                detail: None,
                group: None,
            }],
            selected: 0,
        }),
        ..Default::default()
    });
    ch(&mut model, 'm');
    let Interaction::Text(prompt) = &model.interaction else {
        panic!("note prompt missing");
    };
    assert_eq!(prompt.editor.text(), "");
}

#[test]
fn live_log_closes_on_its_key_and_refresh_keeps_scroll() {
    let mut model = model_with(&["a"]);
    let refresh = UiAction::PrepareDevLogs { key: "a".into() };
    let log = |lines: usize| UiReply {
        modal: Some(UiModal::Log {
            title: "a dev logs".into(),
            lines: (0..lines).map(|line| line.to_string()).collect(),
            close_key: Some('l'),
            refresh: Some(Box::new(refresh.clone())),
        }),
        ..Default::default()
    };
    model.reply(log(50));
    ch(&mut model, 'j');
    ch(&mut model, 'j');
    model.reply(log(60));
    assert!(matches!(
        model.interaction,
        Interaction::Log { scroll: 6, .. }
    ));
    assert_eq!(model.log_refresh, Some(refresh));
    ch(&mut model, 'l');
    assert!(matches!(model.interaction, Interaction::None));
    assert!(model.log_refresh.is_none());
}

#[test]
fn edges_scroll_the_list_and_wheel_never_moves_the_cursor() {
    let mut model = model_with(&["a", "b"]);
    ch(&mut model, 'j');
    // The cursor stops at an edge and the viewport keeps following it.
    assert_eq!(ch(&mut model, 'j'), InputResult::Unchanged);
    assert!(!model.list_free_scroll);
    assert_eq!(model.selected_row().unwrap().key, "b");
    ch(&mut model, 'k');

    model.offset = 0;
    let area = ratatui::layout::Rect::new(0, 0, 100, 30);
    let wheel = crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::ScrollDown,
        column: 5,
        row: 5,
        modifiers: KeyModifiers::NONE,
    };
    assert!(crate::mouse::scroll(&mut model, wheel, area));
    assert_eq!(model.selected_row().unwrap().key, "a");
    assert!(model.list_free_scroll);
    assert_eq!(model.offset, 3);
}

#[test]
fn drag_selects_inside_the_pane_and_copies_trimmed_text() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use ratatui::buffer::Buffer;
    let mut model = model_with(&["a"]);
    let area = ratatui::layout::Rect::new(0, 0, 100, 30);
    let at = |kind, column, row| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let list = crate::render::panes(area, false).list;
    let (x, y) = (list.x + 2, list.y + 1);
    crate::mouse::select(
        &mut model,
        at(MouseEventKind::Down(MouseButton::Left), x, y),
        area,
    );
    assert!(crate::mouse::select(
        &mut model,
        at(MouseEventKind::Drag(MouseButton::Left), x + 3, y + 1),
        area
    ));
    assert!(crate::mouse::select(
        &mut model,
        at(MouseEventKind::Up(MouseButton::Left), x + 3, y + 1),
        area
    ));
    let selection = model
        .mouse_selection
        .expect("selection kept for the next frame");
    assert!(selection.finished);
    let mut buffer = Buffer::empty(area);
    buffer.set_string(list.x + 1, y, " hello world", ratatui::style::Style::new());
    buffer.set_string(list.x + 1, y + 1, " second", ratatui::style::Style::new());
    assert_eq!(
        crate::mouse::extract(&buffer, &selection),
        "hello world\n seco"
    );

    // A plain click selects nothing.
    let mut model = model_with(&["a"]);
    crate::mouse::select(
        &mut model,
        at(MouseEventKind::Down(MouseButton::Left), x, y),
        area,
    );
    crate::mouse::select(
        &mut model,
        at(MouseEventKind::Up(MouseButton::Left), x, y),
        area,
    );
    assert!(model.mouse_selection.is_none());
}

#[test]
fn failed_remote_create_keeps_host_name_and_retry_input() {
    let mut data = board(&["one"]);
    data.hosts = vec![
        HostChoice {
            id: None,
            label: "This machine".into(),
            sign_in_needed: Vec::new(),
        },
        HostChoice {
            id: Some("maxbook".into()),
            label: "MaxBook".into(),
            sign_in_needed: Vec::new(),
        },
    ];
    let mut model = Model::default();
    model.apply(ready(data));
    ch(&mut model, 'n');
    press(&mut model, KeyCode::Tab);
    for letter in "remote-task".chars() {
        ch(&mut model, letter);
    }
    let InputResult::Action(action) = press(&mut model, KeyCode::Enter) else {
        panic!("create action");
    };
    model.begin_action(91, &action);
    assert!(model.selected_row().unwrap().pending_creation);
    assert_eq!(
        model.selected_row().unwrap().host.as_deref(),
        Some("maxbook")
    );
    model.reply(UiReply {
        operation_id: Some(91),
        failed: true,
        message: "MaxBook worker is not connected; no command was sent".into(),
        modal_host: Some("maxbook".into()),
        modal: Some(UiModal::Text {
            action: TextAction::Create { placement: None },
            prompt: "New worktree name: ".into(),
            initial: "remote-task".into(),
            allow_empty: false,
        }),
        ..Default::default()
    });
    let Interaction::Text(prompt) = &model.interaction else {
        panic!("retry input");
    };
    assert_eq!(prompt.prompt, "New worktree on MaxBook (Tab: host): ");
    assert_eq!(prompt.editor.text(), "remote-task");
    model.expire_toast();
    assert!(
        matches!(model.toast, Some((_, ToastTone::Failed))),
        "retry errors remain visible after the ordinary toast deadline"
    );
    assert!(
        !model
            .board
            .rows
            .iter()
            .any(|row| row.key.starts_with("\0creating:"))
    );
    assert_eq!(
        press(&mut model, KeyCode::Enter),
        InputResult::Action(action)
    );
    assert!(
        model.toast.is_none(),
        "submitting a retry clears the old error"
    );
}

#[test]
fn deferred_remote_create_confirms_sign_in_with_original_input_and_host() {
    let mut model = model_with(&["one"]);
    let create = UiAction::Create {
        placement: None,
        input: "remote-task --no-install".into(),
    };
    model.begin_action(
        92,
        &UiAction::OnHost {
            host: Some("maxbook".into()),
            action: Box::new(create.clone()),
        },
    );
    model.reply(UiReply {
        operation_id: Some(92),
        outcome: Some(crate::ReplyOutcome::Deferred),
        modal_host: Some("maxbook".into()),
        modal: Some(UiModal::Confirm {
            action: ConfirmAction::ManagedSignIn {
                provider: "github".into(),
                then: Some(Box::new(create.clone())),
            },
            title: "Sign in on MaxBook".into(),
            lines: vec!["GitHub sign-in is needed before creating this worktree.".into()],
            cancel_key: None,
        }),
        ..Default::default()
    });
    assert!(
        !model
            .board
            .rows
            .iter()
            .any(|row| row.key.starts_with("\0creating:"))
    );
    // The prompt has been on screen past its settle window.
    model.confirm_settles_at = None;
    assert_eq!(
        press(&mut model, KeyCode::Enter),
        InputResult::Action(UiAction::OnHost {
            host: Some("maxbook".into()),
            action: Box::new(UiAction::ManagedSignIn {
                provider: "github".into(),
                then: Some(Box::new(create))
            }),
        })
    );
}

#[test]
fn delete_opens_a_dirty_remote_confirmation_without_a_host_request() {
    let mut snapshot = board(&["one"]);
    let row = &mut snapshot.rows[0];
    row.key = wt_core::remote_worktree_ledger_key("builder", "one");
    row.host = Some("builder".into());
    row.path = "/worktrees/one".into();
    row.git.head_sha = Some("head".into());
    row.git.tracked_changes = Some(2);
    row.git.untracked_files = Some(1);
    let key = row.key.clone();
    let mut model = Model::default();
    model.apply(ready(snapshot));
    assert_eq!(ch(&mut model, 'd'), InputResult::Draw);
    assert!(matches!(model.interaction, Interaction::Confirm(_)));
    assert!(
        matches!(ch(&mut model, 'y'), InputResult::Action(UiAction::Remove {
        key: selected, force: false, revision: None, seen: Some(_),
    }) if selected == key)
    );
}

#[test]
fn session_entry_on_a_row_being_removed_is_refused_without_an_action() {
    let mut removing = board(&["one", "two"]);
    removing.rows[0].removal = Some(crate::RemovalView::default());
    let mut model = Model::default();
    model.apply(ready(removing.clone()));
    assert_eq!(model.selected_row().unwrap().key, "one");
    for (code, modifiers) in [
        (KeyCode::F(12), KeyModifiers::NONE),
        (KeyCode::F(10), KeyModifiers::NONE),
        (KeyCode::F(11), KeyModifiers::NONE),
        (KeyCode::F(12), KeyModifiers::SHIFT),
        (KeyCode::Char(';'), KeyModifiers::NONE),
    ] {
        model.toast = None;
        // Each key is its own press, not typed behind the one before.
        model.keys_settle = None;
        assert_eq!(
            press_with(&mut model, code, modifiers),
            InputResult::Draw,
            "{code:?} {modifiers:?}"
        );
        assert_eq!(toast(&model), Some("removal is already in progress"));
    }
    // A picker opened before the removal was accepted cannot commit entry.
    model.reply(UiReply {
        modal: Some(UiModal::Picker {
            action: PickerAction::Harness { key: "one".into() },
            title: "Start agent".into(),
            options: vec![PickerOption {
                value: Some("codex".into()),
                label: "codex".into(),
                chord: Some('x'),
                note: None,
                verify_after_merge: None,
                verify_in: None,
                detail: None,
                group: None,
            }],
            selected: 0,
        }),
        ..Default::default()
    });
    model.toast = None;
    model.keys_settle = None;
    assert_eq!(ch(&mut model, 'x'), InputResult::Draw);
    assert_eq!(toast(&model), Some("removal is already in progress"));
    // Unrelated rows still enter immediately.
    ch(&mut model, 'j');
    assert_eq!(model.selected_row().unwrap().key, "two");
    assert_eq!(
        press(&mut model, KeyCode::F(12)),
        InputResult::Action(UiAction::Session {
            key: Some("two".into()),
            target: SessionTarget::Harness,
        })
    );
    // A failed removal leaves the checkout usable again.
    removing.rows[0].removal.as_mut().unwrap().error = Some("denied".into());
    model.apply(ready(removing));
    ch(&mut model, 'k');
    assert_eq!(model.selected_row().unwrap().key, "one");
    assert_eq!(
        press(&mut model, KeyCode::F(12)),
        InputResult::Action(UiAction::Session {
            key: Some("one".into()),
            target: SessionTarget::Harness,
        })
    );
}

#[test]
fn missing_remote_build_dialog_dismisses_and_copies_on_this_device() {
    let details = "Local build: custom\nRemote platform: Linux\nGitHub returned HTTP status 404";
    for code in [KeyCode::Esc, KeyCode::Enter, KeyCode::Char('c')] {
        let mut model = model_with(&["one"]);
        model.reply(UiReply {
            modal: Some(UiModal::Confirm {
                action: ConfirmAction::CopyDetails {
                    details: details.into(),
                },
                title: "Cannot open remote session".into(),
                lines: vec!["Your local wt build is custom.".into()],
                cancel_key: None,
            }),
            ..UiReply::failure("Cannot open remote session")
        });
        let result = press(&mut model, code);
        if code == KeyCode::Char('c') {
            assert_eq!(
                result,
                InputResult::Action(UiAction::Copy {
                    value: details.into(),
                    label: "error details".into()
                })
            );
        } else {
            assert_eq!(result, InputResult::Draw);
        }
        assert!(matches!(model.interaction, Interaction::None));
        assert_eq!(model.selected, Some(0));
    }
}

fn menu_entry(
    harness: wt_core::HarnessId,
    id: &str,
    live: bool,
    tmux: Option<&str>,
    slot: bool,
) -> crate::SessionMenuEntry {
    crate::SessionMenuEntry {
        slot,
        selection: SessionSelection {
            key: Some("one".into()),
            target: SessionTarget::Harness,
            harness,
            session_id: Some(id.into()),
            live_slot: tmux.map(|id| crate::LiveSessionIdentity {
                id: id.into(),
                created_at: 1,
            }),
            managed_name: (!slot).then(|| id.into()),
            mode: SessionMode::Resume,
            live,
            seen_live: None,
        },
        display_name: id.into(),
        state: live.then(|| "Working".into()),
        is_live: live,
        last_active_ms: None,
        attached: false,
        live_status: false,
        session_state: None,
    }
}

/// Row `one` showing Claude and Codex, with these session entries.
fn session_board(entries: Vec<crate::SessionMenuEntry>) -> Board {
    use wt_core::HarnessId::*;
    let mut prepared = board(&["one", "two"]);
    prepared.display.harnesses = vec![Claude, Codex];
    prepared.display.primary = Some(Claude);
    prepared.session_menus.insert(
        crate::session_menu_key(Some("one"), SessionTarget::Harness),
        entries,
    );
    prepared
}

/// `;` on row `one`, opened from the board without a host request.
fn open_session_palette(prepared: &Board) -> Model {
    let mut model = Model::default();
    model.apply(ready(prepared.clone()));
    assert_eq!(ch(&mut model, ';'), InputResult::Draw);
    assert!(model.pending_request.is_none());
    assert!(
        matches!(
            &model.interaction,
            Interaction::Picker(PickerPrompt {
                action: PickerAction::Actions {
                    sessions: Some(_),
                    ..
                },
                ..
            })
        ),
        "; opened no session palette"
    );
    model
}

/// Press `code` on a fresh palette, after moving the cursor to `value`.
fn palette_key(prepared: &Board, on: Option<&str>, code: KeyCode) -> (InputResult, Model) {
    let mut model = open_session_palette(prepared);
    if let Some(on) = on {
        let Interaction::Picker(picker) = &mut model.interaction else {
            panic!()
        };
        picker.selected = picker
            .options
            .iter()
            .position(|option| option.value.as_deref() == Some(on))
            .unwrap_or_else(|| panic!("{on} is not listed"));
    }
    (press(&mut model, code), model)
}

/// `k` moves up in the session palette, as `j` moves down: kill is `x`,
/// so a mistyped move never kills.
#[test]
fn k_and_j_move_in_the_session_palette_and_never_act() {
    use wt_core::HarnessId::*;
    let prepared = session_board(vec![menu_entry(Claude, "own", true, Some("$1"), true)]);
    let mut model = open_session_palette(&prepared);
    let selected = |model: &Model| match &model.interaction {
        Interaction::Picker(picker) => picker.selected,
        _ => panic!("the palette closed"),
    };
    assert_eq!(press(&mut model, KeyCode::Char('j')), InputResult::Draw);
    assert_eq!(press(&mut model, KeyCode::Char('j')), InputResult::Draw);
    assert_eq!(selected(&model), 2);
    assert_eq!(press(&mut model, KeyCode::Char('k')), InputResult::Draw);
    assert_eq!(selected(&model), 1);
}

#[test]
fn a_live_slots_ops_commit_its_own_selection_and_witness() {
    use wt_core::HarnessId::*;
    let own = menu_entry(Claude, "own", true, Some("$1"), true);
    let named = menu_entry(Claude, "named", true, Some("$2"), false);
    let prepared = session_board(vec![own.clone(), named.clone()]);
    let mine = own.selection.clone();
    for (code, expected) in [
        (
            KeyCode::Enter,
            UiAction::SelectSession {
                selection: mine.clone(),
            },
        ),
        (
            KeyCode::Char(';'),
            UiAction::SelectSession {
                selection: mine.clone(),
            },
        ),
        (
            KeyCode::Char('n'),
            UiAction::FreshSession {
                selection: mine.clone(),
            },
        ),
        (
            KeyCode::Char('r'),
            UiAction::BackSession {
                selection: mine.clone(),
            },
        ),
        (
            KeyCode::Char('d'),
            UiAction::StopSession {
                selection: mine.clone(),
            },
        ),
        (
            KeyCode::Char('x'),
            UiAction::KillSession {
                selection: mine.clone(),
            },
        ),
        (
            KeyCode::Char('p'),
            UiAction::SetFullPermissions {
                selection: mine.clone(),
                on: true,
            },
        ),
    ] {
        let (result, model) = palette_key(&prepared, None, code);
        assert_eq!(result, InputResult::Action(expected), "{code:?}");
        assert!(matches!(model.interaction, Interaction::None), "{code:?}");
    }
    // On a named session listed beside the slot, Enter attaches it and
    // close and kill act on it, never on the slot.
    let value = format!("session:{}", crate::session_value(&named.selection));
    for (code, expected) in [
        (
            KeyCode::Enter,
            UiAction::SelectSession {
                selection: named.selection.clone(),
            },
        ),
        (
            KeyCode::Char('d'),
            UiAction::StopSession {
                selection: named.selection.clone(),
            },
        ),
        (
            KeyCode::Char('x'),
            UiAction::KillSession {
                selection: named.selection.clone(),
            },
        ),
    ] {
        let (result, _) = palette_key(&prepared, Some(&value), code);
        assert_eq!(result, InputResult::Action(expected), "{code:?}");
    }
}

#[test]
fn a_slot_not_running_starts_fresh_or_back_beside_the_live_slots_it_showed() {
    use wt_core::HarnessId::*;
    let prepared = session_board(vec![
        menu_entry(Claude, "own", false, None, true),
        menu_entry(Claude, "named", true, Some("$2"), false),
        menu_entry(Codex, "codex", true, Some("$5"), true),
    ]);
    let start = SessionSelection {
        key: Some("one".into()),
        target: SessionTarget::Harness,
        harness: Claude,
        session_id: None,
        live_slot: None,
        managed_name: None,
        mode: SessionMode::New,
        live: false,
        // Only Claude's live slots: Codex's is another harness's.
        seen_live: Some(crate::Seen(vec!["$2".into()])),
    };
    for (code, expected) in [
        (
            KeyCode::Enter,
            UiAction::SelectSession {
                selection: start.clone(),
            },
        ),
        (
            KeyCode::Char('n'),
            UiAction::FreshSession {
                selection: start.clone(),
            },
        ),
        (
            KeyCode::Char('r'),
            UiAction::BackSession {
                selection: start.clone(),
            },
        ),
        (
            KeyCode::Char('p'),
            UiAction::SetFullPermissions {
                selection: start.clone(),
                on: true,
            },
        ),
    ] {
        let (result, model) = palette_key(&prepared, None, code);
        assert_eq!(result, InputResult::Action(expected), "{code:?}");
        // No name prompt: one session per harness.
        assert!(matches!(model.interaction, Interaction::None), "{code:?}");
    }
    for close in ['d', 'x'] {
        let (result, model) = palette_key(&prepared, None, KeyCode::Char(close));
        assert_eq!(result, InputResult::Draw);
        assert_eq!(toast(&model), Some("session isn't live, nothing to close"));
        assert!(matches!(model.interaction, Interaction::Picker(_)));
    }
}

/// `p` asks for the state the palette offered, resolved against the board
/// the person saw, and the board shows it while the host works on it.
#[test]
fn p_sets_the_permissions_state_the_palette_offered_and_shows_it_at_once() {
    use wt_core::HarnessId::*;
    let own = menu_entry(Claude, "own", true, Some("$1"), true);
    let mut prepared = session_board(vec![own.clone()]);
    prepared.session_full_permissions.insert("one".into());
    let (result, mut model) = palette_key(&prepared, None, KeyCode::Char('p'));
    let action = UiAction::SetFullPermissions {
        selection: own.selection.clone(),
        on: false,
    };
    assert_eq!(result, InputResult::Action(action.clone()));
    // Like a fresh start, the op closes the palette.
    assert!(matches!(model.interaction, Interaction::None));
    model.begin_action(1, &action);
    assert!(!model.board.session_full_permissions.contains("one"));
    let mut model = open_session_palette(&session_board(vec![own.clone()]));
    let on = UiAction::SetFullPermissions {
        selection: own.selection,
        on: true,
    };
    assert_eq!(
        press(&mut model, KeyCode::Char('p')),
        InputResult::Action(on.clone())
    );
    model.begin_action(2, &on);
    assert!(model.board.session_full_permissions.contains("one"));
}

#[test]
fn tab_switches_the_harness_and_the_open_palette_rebuilds_on_it() {
    use wt_core::HarnessId::*;
    let prepared = session_board(vec![
        menu_entry(Claude, "own", true, Some("$1"), true),
        menu_entry(Codex, "codex", true, Some("$5"), true),
    ]);
    let mut model = open_session_palette(&prepared);
    let ops = |model: &Model| match &model.interaction {
        Interaction::Picker(PickerPrompt {
            action:
                PickerAction::Actions {
                    sessions: Some(ops),
                    ..
                },
            title,
            ..
        }) => (ops.harness, title.clone()),
        other => panic!("the palette closed: {}", matches!(other, Interaction::None)),
    };
    assert_eq!(ops(&model).0, Claude);
    let action = UiAction::SetSessionHarness {
        key: Some("one".into()),
        target: SessionTarget::Harness,
        harness: Codex,
    };
    assert_eq!(
        press(&mut model, KeyCode::Tab),
        InputResult::Action(action.clone())
    );
    // The palette stays open, and once the host accepts the switch its
    // projection retargets the ops before any read confirms it.
    assert!(matches!(model.interaction, Interaction::Picker(_)));
    model.begin_action(1, &action);
    let (harness, title) = ops(&model);
    assert_eq!(harness, Codex);
    assert!(title.ends_with(" · Codex · working"), "{title}");
    assert_eq!(model.board.session_harness.get("one"), Some(&Codex));
    // Enter now attaches Codex's own slot.
    let InputResult::Action(UiAction::SelectSession { selection }) =
        press(&mut model, KeyCode::Enter)
    else {
        panic!("Enter did not attach")
    };
    assert_eq!(selection.harness, Codex);
    assert_eq!(
        selection.live_slot.map(|slot| slot.id),
        Some("$5".to_owned())
    );
}

#[test]
fn board_built_session_palette_keeps_the_cursor_on_its_choice() {
    use wt_core::HarnessId::*;
    let named = menu_entry(Codex, "named", true, Some("$2"), false);
    let prepared = session_board(vec![named.clone()]);
    let value = format!("session:{}", crate::session_value(&named.selection));
    let (_, mut model) = palette_key(&prepared, Some(&value), KeyCode::Null);
    let selected = picker_selected(&model);
    // A fresh snapshot that adds a session above keeps the same choice.
    let mut grown = prepared.clone();
    grown
        .session_menus
        .get_mut("one")
        .unwrap()
        .insert(0, menu_entry(Claude, "other", true, Some("$3"), false));
    model.apply(ready(grown));
    let Interaction::Picker(picker) = &model.interaction else {
        panic!()
    };
    assert_eq!(
        picker.options[picker.selected].value.as_deref(),
        Some(value.as_str())
    );
    assert_ne!(Some(picker.selected), selected);
    assert_eq!(
        press(&mut model, KeyCode::Enter),
        InputResult::Action(UiAction::SelectSession {
            selection: named.selection,
        })
    );
}

#[test]
fn a_vanished_picker_option_drops_the_next_commit_key() {
    use wt_core::HarnessId::Claude;
    let named = |name: &str, tmux: &str| menu_entry(Claude, name, true, Some(tmux), false);
    let before = session_board(vec![
        named("s1", "$1"),
        named("s2", "$2"),
        named("s3", "$3"),
    ]);
    let mut after = before.clone();
    after
        .session_menus
        .insert("one".into(), vec![named("s1", "$1"), named("s3", "$3")]);
    let s2 = format!(
        "session:{}",
        crate::session_value(&named("s2", "$2").selection)
    );
    for commit in [KeyCode::Char('x'), KeyCode::Enter] {
        let (_, mut model) = palette_key(&before, Some(&s2), KeyCode::Null);
        // s2 exits; s3 now sits where the cursor was.
        model.apply(ready(after.clone()));
        let result = press(&mut model, commit);
        assert!(
            !matches!(result, InputResult::Action(_)),
            "{commit:?} acted on a session the user never chose: {result:?}"
        );
        assert!(matches!(model.interaction, Interaction::Picker(_)));
        assert!(toast(&model).is_some());
        // The user has now seen where the cursor is; the next key is theirs.
        assert!(matches!(
            press(&mut model, commit),
            InputResult::Action(
                UiAction::KillSession { selection } | UiAction::SelectSession { selection }
            ) if selection.session_id.as_deref() == Some("s3")
        ));
    }
}

#[test]
fn a_rows_palette_opens_its_editor_and_continues_through_the_row_actions() {
    let mut prepared = session_board(Vec::new());
    prepared.display.actions = crate::menus::palette::fixtures::catalog();
    let (result, _) = palette_key(&prepared, None, KeyCode::Char('z'));
    assert_eq!(
        result,
        InputResult::Action(UiAction::OpenEditor { key: "one".into() })
    );
    // `g` is the row's own continue entry, committed as `!` would.
    let (result, model) = palette_key(&prepared, None, KeyCode::Char('g'));
    assert_eq!(result, InputResult::Draw);
    assert!(matches!(
        &model.interaction,
        Interaction::Text(TextPrompt {
            action: TextAction::ActionExtras { id, surface, .. },
            ..
        }) if id == "agent-continue" && *surface == ActionSurface::Row { key: "one".into() }
    ));
}

#[test]
fn m_keeps_its_fleet_plays_beside_capital_session_ops() {
    use wt_core::HarnessId::*;
    let mut prepared = session_board(Vec::new());
    prepared.display.actions = crate::menus::palette::fixtures::catalog();
    let own = crate::SessionMenuEntry {
        selection: SessionSelection {
            key: None,
            target: SessionTarget::Manager,
            ..menu_entry(Claude, "mgr", true, Some("$7"), true).selection
        },
        ..menu_entry(Claude, "mgr", true, Some("$7"), true)
    };
    prepared.session_menus.insert(
        crate::session_menu_key(None, SessionTarget::Manager),
        vec![own.clone()],
    );
    let open = || {
        let mut model = Model::default();
        model.apply(ready(prepared.clone()));
        assert_eq!(ch(&mut model, 'M'), InputResult::Draw);
        model
    };
    for (letter, expected) in [
        (
            'N',
            UiAction::FreshSession {
                selection: own.selection.clone(),
            },
        ),
        (
            'R',
            UiAction::BackSession {
                selection: own.selection.clone(),
            },
        ),
        (
            'D',
            UiAction::StopSession {
                selection: own.selection.clone(),
            },
        ),
        (
            'X',
            UiAction::KillSession {
                selection: own.selection.clone(),
            },
        ),
    ] {
        let mut model = open();
        assert_eq!(
            press_with(&mut model, KeyCode::Char(letter), KeyModifiers::SHIFT),
            InputResult::Action(expected),
            "{letter}"
        );
    }
    // `d` is still the digest and `m` compacts; `M M` confirms the
    // highlighted row, the manager's attach.
    let mut model = open();
    let InputResult::Action(UiAction::RunAction { id, .. }) = ch(&mut model, 'm') else {
        panic!("m did not compact")
    };
    assert_eq!(id, "manager-compact");
    let mut model = open();
    assert_eq!(ch(&mut model, 'd'), InputResult::Draw);
    assert!(matches!(
        &model.interaction,
        Interaction::Text(TextPrompt {
            action: TextAction::ActionExtras { id, .. },
            ..
        }) if id == "manager-digest"
    ));
    let mut model = open();
    assert_eq!(
        ch(&mut model, 'M'),
        InputResult::Action(UiAction::SelectSession {
            selection: own.selection,
        })
    );
}

#[test]
fn w_opens_the_notify_menu_from_the_board_and_commits_what_it_showed() {
    let mut value = board(&["a"]);
    value.rows[0].created_at = Some("2026-11-01T00:00:00Z".into());
    let mut model = Model::default();
    model.apply(ready(value.clone()));
    assert_eq!(ch(&mut model, 'W'), InputResult::Draw);
    assert!(model.pending_request.is_none(), "no host round trip");
    // No PR: the row stays listed, and picking it says why and keeps the menu.
    assert_eq!(ch(&mut model, 'c'), InputResult::Draw);
    assert_eq!(toast(&model), Some("checks green: no PR"));
    assert!(matches!(model.interaction, Interaction::Picker(_)));
    let seen = crate::Seen(Some("2026-11-01T00:00:00Z".to_owned()));
    assert_eq!(
        ch(&mut model, 'm'),
        InputResult::Action(UiAction::SetNotify {
            key: "a".into(),
            change: crate::NotifyChange::Add {
                state: "merged".into()
            },
            seen: seen.clone(),
        })
    );
    assert!(matches!(model.interaction, Interaction::None));

    // Once stored, the same row offers to cancel it, by id. `W W` confirms.
    value.rows[0].watches = vec![crate::WatchView {
        id: "abc234".into(),
        by: "human".into(),
        conditions: vec![crate::WatchConditionView {
            key: "ready".into(),
            text: "ready".into(),
            ..Default::default()
        }],
        actions: vec![crate::WatchActionKind::Notify],
        ..Default::default()
    }];
    model.apply(ready(value));
    ch(&mut model, 'W');
    assert_eq!(
        ch(&mut model, 'r'),
        InputResult::Action(UiAction::SetNotify {
            key: "a".into(),
            change: crate::NotifyChange::Cancel {
                id: "abc234".into()
            },
            seen,
        })
    );
    ch(&mut model, 'W');
    let Interaction::Picker(picker) = &model.interaction else {
        panic!("the notify menu opens")
    };
    // The cursor starts on the first choice that sets something.
    assert_eq!(picker.options[picker.selected].label, "merged");
    assert!(matches!(
        ch(&mut model, 'W'),
        InputResult::Action(UiAction::SetNotify {
            change: crate::NotifyChange::Add { .. },
            ..
        })
    ));

    let mut empty = Model::default();
    assert_eq!(ch(&mut empty, 'W'), InputResult::Draw);
    assert_eq!(toast(&empty), Some("select a worktree first"));
}

fn status_picker(model: &mut Model) {
    let option = |state: &str, chord| PickerOption {
        value: Some(state.into()),
        label: state.into(),
        chord: Some(chord),
        note: None,
        verify_after_merge: None,
        verify_in: None,
        detail: None,
        group: None,
    };
    model.reply(UiReply {
        modal: Some(UiModal::Picker {
            action: PickerAction::Status {
                key: "one".into(),
                seen: None,
            },
            title: "Status".into(),
            options: vec![
                option("todo", 't'),
                option("review", 'r'),
                option("ready", 'y'),
            ],
            selected: 0,
        }),
        ..Default::default()
    });
}

fn chosen_state(result: InputResult) -> Option<String> {
    match result {
        InputResult::Action(UiAction::SetStatus { state, .. }) => state,
        other => panic!("expected a status commit, got {other:?}"),
    }
}

#[test]
fn every_picker_moves_with_the_standard_keys_and_searches_with_slash() {
    let mut model = model_with(&["one"]);
    status_picker(&mut model);
    ch(&mut model, 'j');
    assert_eq!(picker_selected(&model), Some(1));
    ch(&mut model, 'G');
    assert_eq!(picker_selected(&model), Some(2));
    ch(&mut model, 'g');
    assert_eq!(picker_selected(&model), Some(0));
    press_with(&mut model, KeyCode::Char('d'), KeyModifiers::CONTROL);
    assert_eq!(picker_selected(&model), Some(2));
    // A search narrows the list; its letters type instead of picking.
    typed(&mut model, "/re");
    assert_eq!(picker_selected(&model), Some(1));
    let Interaction::Picker(picker) = &model.interaction else {
        panic!("picker open")
    };
    assert_eq!(crate::model::picker_matches(picker), vec![1, 2]);
    press(&mut model, KeyCode::Down);
    assert_eq!(picker_selected(&model), Some(2));
    assert_eq!(
        chosen_state(press(&mut model, KeyCode::Enter)).as_deref(),
        Some("ready")
    );
}

#[test]
fn esc_clears_a_picker_search_then_closes_and_letters_pick_again() {
    let mut model = model_with(&["one"]);
    status_picker(&mut model);
    typed(&mut model, "/zz");
    // Nothing matches, so Enter has nothing to choose.
    assert_eq!(press(&mut model, KeyCode::Enter), InputResult::Unchanged);
    assert_eq!(press(&mut model, KeyCode::Esc), InputResult::Draw);
    let Interaction::Picker(picker) = &model.interaction else {
        panic!("the first Esc only leaves the search")
    };
    assert!(picker.filter.is_none());
    assert_eq!(chosen_state(ch(&mut model, 'y')).as_deref(), Some("ready"));
    status_picker(&mut model);
    typed(&mut model, "/t");
    assert_eq!(press(&mut model, KeyCode::Esc), InputResult::Draw);
    assert_eq!(press(&mut model, KeyCode::Esc), InputResult::Draw);
    assert!(matches!(model.interaction, Interaction::None));
    // q types inside a search and closes outside one.
    status_picker(&mut model);
    typed(&mut model, "/q");
    assert!(matches!(model.interaction, Interaction::Picker(_)));
    press_with(&mut model, KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(matches!(model.interaction, Interaction::None));
}

#[test]
fn the_yank_menu_jumps_to_its_edges() {
    let mut model = model_with(&["one"]);
    ch(&mut model, 'y');
    ch(&mut model, 'G');
    assert_eq!(model.yank, Some(model.yank_choices().len() - 1));
    ch(&mut model, 'g');
    assert_eq!(model.yank, Some(0));
    ch(&mut model, 'j');
    assert_eq!(model.yank, Some(1));
}

#[test]
fn a_log_search_types_its_close_key_and_esc_clears_before_closing() {
    let mut model = model_with(&["one"]);
    model.log_close_key = Some('f');
    model.interaction = Interaction::Log {
        title: "Failed checks".into(),
        lines: vec!["ok".into(), "failed: lint".into()],
        scroll: 0,
    };
    typed(&mut model, "/fail");
    assert_eq!(model.log_search.text(), "fail");
    press(&mut model, KeyCode::Enter);
    assert!(!model.log_search.typing);
    // The kept filter stays while j scrolls; Esc clears it, then closes.
    ch(&mut model, 'j');
    assert_eq!(model.log_search.text(), "fail");
    press(&mut model, KeyCode::Esc);
    assert!(model.log_search.text().is_empty());
    assert!(matches!(model.interaction, Interaction::Log { .. }));
    press(&mut model, KeyCode::Esc);
    assert!(matches!(model.interaction, Interaction::None));
}

#[test]
fn a_changed_choice_still_refuses_enter_from_a_search() {
    let mut model = model_with(&["one"]);
    status_picker(&mut model);
    typed(&mut model, "/re");
    model.picker_choice_lost = true;
    assert_eq!(press(&mut model, KeyCode::Enter), InputResult::Draw);
    assert_eq!(
        toast(&model),
        Some("key ignored: the highlighted choice changed")
    );
    assert!(matches!(model.interaction, Interaction::Picker(_)));
    assert_eq!(
        chosen_state(press(&mut model, KeyCode::Enter)).as_deref(),
        Some("review")
    );
}
