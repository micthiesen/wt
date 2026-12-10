//! Prints the session surfaces (list, details, picker, `C`, `S`) for
//! review; run with `--ignored --nocapture`.

use std::sync::Arc;

use ratatui::{Terminal, backend::TestBackend};
use wt_core::HarnessId;

use crate::{
    Board, BoardRow, BoardSection, IdleScope, LiveSessionIdentity, LocalMenu, Model,
    SessionMenuEntry, SessionMode, SessionSelection, SessionTarget, SessionView, UiModal, theme,
};

fn colour_name(color: ratatui::style::Color) -> &'static str {
    for (known, name) in [
        (theme::ACCENT, "cyan"),
        (theme::SESSION_NEEDS, "purple"),
        (theme::SESSION_PENDING, "teal"),
        (theme::CLAUDE, "orange"),
        (theme::SESSION_ERRORED, "yellow"),
        (theme::SESSION_UNKNOWN, "mauve-grey (not known yet)"),
        (theme::ERR, "red"),
        (theme::SESSION_EXITED, "dim"),
    ] {
        if known == color {
            return name;
        }
    }
    "other"
}

struct Case {
    key: &'static str,
    title: &'static str,
    word: &'static str,
    typed: Option<wt_core::SessionState>,
}

fn cases() -> Vec<Case> {
    let mut cases = vec![
        Case {
            key: "work",
            title: "Working on the importer",
            word: "working",
            typed: None,
        },
        Case {
            key: "ask",
            title: "Asked which column wins",
            word: "asking",
            typed: None,
        },
        Case {
            key: "shell",
            title: "Finished, a background sleep runs",
            word: "polling",
            typed: None,
        },
        Case {
            key: "done",
            title: "Finished its turn",
            word: "waiting",
            typed: None,
        },
        Case {
            key: "unknown",
            title: "State not proven",
            word: "unknown",
            typed: None,
        },
    ];
    use wt_core::session_state::{
        Activity, AskKind, Attention, ErrorKind, Pending, PendingUnknown, PendingWork, StateSource,
        Wake, WorkKind,
    };
    let live = |activity, pending| {
        Some(wt_core::SessionState {
            activity,
            pending,
            attention: Attention::default(),
            source: StateSource::Live,
            as_of: None,
        })
    };
    cases.extend([
        Case {
            key: "bash",
            title: "Running a test command",
            word: "working",
            typed: live(
                Activity::Working {
                    work: WorkKind::Command {
                        tool: Some("Bash".into()),
                    },
                },
                Pending::NONE,
            ),
        },
        Case {
            key: "write",
            title: "Approval to write a file",
            word: "asking",
            typed: live(
                Activity::AwaitingUser {
                    ask: AskKind::Permission {
                        tool: Some("Write".into()),
                    },
                },
                Pending::NONE,
            ),
        },
        Case {
            key: "loop",
            title: "A loop wakes it every 10 minutes",
            word: "waiting",
            typed: live(
                Activity::Finished,
                Pending::Known(PendingWork {
                    wakes: vec![Wake {
                        next_at: None,
                        recurring: true,
                    }],
                    ..PendingWork::NONE
                }),
            ),
        },
        Case {
            key: "limit",
            title: "Hit the rate limit",
            word: "waiting",
            typed: live(
                Activity::Errored {
                    error: ErrorKind::RateLimit,
                },
                Pending::NONE,
            ),
        },
        Case {
            key: "start",
            title: "Just launched, at the trust dialog",
            word: "unknown",
            typed: live(Activity::Starting, Pending::NONE),
        },
        Case {
            key: "hookless",
            title: "Started before wt's hooks",
            word: "waiting",
            typed: live(
                Activity::Finished,
                Pending::Unknown {
                    why: PendingUnknown::NoHooks,
                },
            ),
        },
    ]);
    cases
}

fn board() -> Board {
    let cases = cases();
    let mut board = Board {
        sections: vec![BoardSection {
            key: "Batch".into(),
            title: "Batch".into(),
            folded: false,
            rows: (0..cases.len()).collect(),
        }],
        ..Default::default()
    };
    for case in &cases {
        board.rows.push(BoardRow {
            key: case.key.into(),
            slug: case.key.into(),
            title: case.title.into(),
            detail_groups: vec![crate::PreparedDetailGroup {
                id: "claude".into(),
                label: "claude".into(),
                ..Default::default()
            }],
            git: crate::GitPresentation {
                head_sha: Some("abc123".into()),
                ..Default::default()
            },
            sessions: vec![SessionView {
                id: format!("{}-id", case.key),
                harness: "Claude".into(),
                name: case.key.into(),
                state: case.word.into(),
                live: true,
                session_state: case.typed.clone(),
                ..Default::default()
            }],
            ..Default::default()
        });
        board.session_menus.insert(
            case.key.into(),
            vec![SessionMenuEntry {
                slot: true,
                selection: SessionSelection {
                    key: Some(case.key.into()),
                    target: SessionTarget::Harness,
                    harness: HarnessId::Claude,
                    session_id: Some(format!("{}-id", case.key)),
                    live_slot: Some(LiveSessionIdentity {
                        id: format!("${}", case.key),
                        created_at: 1,
                    }),
                    managed_name: Some(case.key.into()),
                    mode: SessionMode::Resume,
                    live: true,
                    seen_live: None,
                },
                display_name: case.key.into(),
                state: Some({
                    let mut word = case.word.to_owned();
                    word[..1].make_ascii_uppercase();
                    word
                }),
                is_live: true,
                last_active_ms: None,
                attached: false,
                live_status: true,
                session_state: case.typed.clone(),
            }],
        );
    }
    board
}

fn lines(menu: LocalMenu) -> Vec<String> {
    match menu {
        LocalMenu::Modal { modal, .. } => match *modal {
            UiModal::Confirm { title, lines, .. } => std::iter::once(title).chain(lines).collect(),
            UiModal::Picker { title, options, .. } => std::iter::once(title)
                .chain(options.into_iter().map(|option| match option.detail {
                    Some(detail) => format!("{} · {detail}", option.label),
                    None => option.label,
                }))
                .collect(),
            other => vec![format!("{other:?}")],
        },
        LocalMenu::Notice(text) => vec![text],
        other => vec![format!("{other:?}")],
    }
}

#[test]
#[ignore = "prints renders for review"]
fn print_session_renders() {
    let board = board();
    let mut model = Model {
        board: Arc::new(board.clone()),
        ..Model::default()
    };
    model.rebuild_items();
    for (index, case) in cases().iter().enumerate() {
        model.selected = Some(index);
        let mut terminal = Terminal::new(TestBackend::new(90, 30)).unwrap();
        terminal
            .draw(|frame| crate::render::details::render(frame, &mut model, frame.area()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let glyph = crate::badges::harness_glyph("Claude");
        for y in 0..30u16 {
            let text: String = (0..90u16).map(|x| buffer[(x, y)].symbol()).collect();
            if let Some(x) = (0..90u16).find(|&x| buffer[(x, y)].symbol() == glyph) {
                let colour = colour_name(buffer[(x, y)].fg);
                println!(
                    "{:<10} details: {} [{colour}]",
                    case.key,
                    text.trim_end().trim_start_matches('│').trim()
                );
            }
        }
    }
    println!();
    println!("=== list glyph for each row (the badge cluster)");
    let gone = |key: &str, mid_turn: bool, retained: bool| BoardRow {
        key: key.into(),
        slug: key.into(),
        sessions: vec![SessionView {
            harness: "Claude".into(),
            name: key.into(),
            live: false,
            slot_retained: retained,
            session_state: Some(wt_core::SessionState {
                activity: wt_core::session_state::Activity::Exited { mid_turn },
                pending: wt_core::session_state::Pending::NONE,
                attention: Default::default(),
                source: wt_core::session_state::StateSource::Process,
                as_of: None,
            }),
            ..Default::default()
        }],
        ..Default::default()
    };
    let rows = board
        .rows
        .iter()
        .cloned()
        .chain([
            gone("killed", false, true),
            gone("crashed", true, false),
            gone("closed", false, false),
        ])
        .collect::<Vec<_>>();
    for row in &rows {
        let colour = crate::badges::cluster(row, &board.display)
            .iter()
            .find(|slot| {
                slot.span(2)
                    .content
                    .contains(crate::badges::harness_glyph("Claude"))
            })
            .map(|slot| colour_name(slot.span(2).style.fg.unwrap()));
        println!(
            "{:<10} list: {}",
            row.key,
            colour.map_or("no glyph".to_owned(), |colour| format!("[{colour}]"))
        );
    }
    println!();
    println!("=== palette (;) title for each row");
    let mut shown = board.clone();
    shown.display.harnesses = vec![HarnessId::Claude];
    for case in cases() {
        match crate::menus::sessions::sessions_menu(&shown, Some(case.key), SessionTarget::Harness)
        {
            LocalMenu::Modal { modal, .. } => {
                if let UiModal::Picker { title, .. } = *modal {
                    println!("{title}");
                }
            }
            other => println!("{other:?}"),
        }
    }
    println!();
    println!("=== C on the board");
    match crate::menus::idle::plan(&board, &IdleScope::Board) {
        Ok(sessions) => println!("closes {} sessions", sessions.len()),
        Err(menu) => lines(menu).iter().for_each(|line| println!("{line}")),
    }
    println!();
    println!("=== S confirmation");
    for line in lines(crate::menus::restack_idle::confirm_menu(
        &board,
        &IdleScope::Board,
    )) {
        println!("{line}");
    }
}
