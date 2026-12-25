//! What a digit may and may not answer. Each test draws real frames: only a
//! decision that was drawn can be answered.

use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{Terminal, backend::TestBackend};
use wt_core::prompt::{Choice, DetailLine, DetailMark, Question, QuestionOption};
use wt_runtime::{SourceSnapshot, SourceState};

use super::*;
use crate::{Board, BoardRow, BoardSection, WorkPresentation};

struct Screen {
    model: Model,
    board: Board,
    terminal: Terminal<TestBackend>,
}

impl Screen {
    fn new(board: Board) -> Self {
        Self::sized(board, 150, 45)
    }

    fn sized(board: Board, width: u16, height: u16) -> Self {
        let mut screen = Self {
            model: Model::default(),
            board,
            terminal: Terminal::new(TestBackend::new(width, height)).unwrap(),
        };
        screen.publish();
        screen
    }

    /// Apply the board as it is now and draw it.
    fn publish(&mut self) {
        self.model.apply(SourceSnapshot::test_live(
            Some(self.board.clone()),
            SourceState::Ready,
            wt_core::Domain::Git,
        ));
        self.draw();
    }

    fn draw(&mut self) -> String {
        self.terminal
            .draw(|frame| crate::render::render(frame, &mut self.model))
            .unwrap();
        let buffer = self.terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    + "\n"
            })
            .collect()
    }

    fn press(&mut self, code: KeyCode) -> InputResult {
        let result = self.model.input(KeyEvent::from(code), 40);
        self.draw();
        result
    }

    fn ch(&mut self, letter: char) -> InputResult {
        self.press(KeyCode::Char(letter))
    }

    fn write(&mut self, text: &str) -> InputResult {
        for letter in text.chars() {
            self.ch(letter);
        }
        self.press(KeyCode::Enter)
    }

    fn close_prompt(&mut self, row: &str) {
        self.board.prompts.remove(row);
        self.publish();
    }
}

async fn wait(millis: u64) {
    tokio::time::advance(Duration::from_millis(millis)).await;
}

fn choice(label: &str, does: ChoiceDoes) -> Choice {
    Choice {
        label: label.into(),
        does,
    }
}

fn bash(id: &str, command: &str) -> OpenPrompt {
    OpenPrompt {
        id: id.into(),
        tool: "Bash".into(),
        agent: None,
        asked_at: 1,
        body: PromptBody::Permission {
            about: Some("Look up a package".into()),
            detail: command
                .lines()
                .map(|line| DetailLine {
                    mark: DetailMark::Plain,
                    text: line.into(),
                })
                .collect(),
            asks: vec!["Do you want to proceed?".into()],
            choices: vec![
                choice("Yes", ChoiceDoes::Send),
                choice("Yes, and don't ask again for: npm view *", ChoiceDoes::Send),
                choice("No", ChoiceDoes::Send),
                choice("No, and tell Claude what to do instead", ChoiceDoes::Write),
            ],
        },
        open_only: None,
    }
}

fn question(header: &str, options: &[&str], multi: bool) -> Question {
    Question {
        header: header.into(),
        text: format!("Which {header}?"),
        options: options
            .iter()
            .map(|label| QuestionOption {
                label: (*label).into(),
                description: format!("About {label}"),
                preview: None,
            })
            .collect(),
        multi,
    }
}

fn asks(id: &str, questions: Vec<Question>) -> OpenPrompt {
    OpenPrompt {
        tool: "AskUserQuestion".into(),
        body: PromptBody::Questions { questions },
        ..bash(id, "")
    }
}

fn board(prompts: Vec<(&str, OpenPrompt)>) -> Board {
    let row = |name: &str| BoardRow {
        key: name.into(),
        slug: name.into(),
        title: format!("Title {name}"),
        ..Default::default()
    };
    let mut board = Board {
        rows: ["one", "two", "three", "aside"].map(row).to_vec(),
        ..Board::default()
    };
    board.sections = vec![BoardSection {
        key: "s".into(),
        title: "Fleet".into(),
        rows: vec![0, 1, 2],
        ..Default::default()
    }];
    board.later = vec![BoardSection {
        key: "s".into(),
        title: "Fleet".into(),
        rows: vec![3],
        ..Default::default()
    }];
    for (row, prompt) in prompts {
        board.prompts.entry(row.into()).or_default().push(prompt);
    }
    board
}

fn sent(result: InputResult) -> (String, PromptAnswer) {
    match result {
        InputResult::Action(UiAction::AnswerPrompt { seen, answer, .. }) => (seen.0.id, answer),
        other => panic!("no answer: {other:?}"),
    }
}

fn pick(index: usize) -> PromptAnswer {
    PromptAnswer::Choice { index, text: None }
}

fn nothing_sent(result: &InputResult) {
    assert!(!matches!(result, InputResult::Action(_)), "{result:?}");
}

#[tokio::test(start_paused = true)]
async fn one_digit_answers_the_prompt_the_pane_shows() {
    let prompt = bash("a", "npm view left-pad");
    let mut screen = Screen::new(board(vec![("one", prompt.clone())]));
    let text = screen.draw();
    for shown in [
        "permission · Bash",
        "npm view left-pad",
        "1  Yes",
        "2  Yes, and don't ask again for: npm view *",
        "4  No, and tell Claude what to do instead…",
        "1 prompt (space)",
    ] {
        assert!(text.contains(shown), "{shown}\n{text}");
    }
    wait(500).await;
    let InputResult::Action(UiAction::AnswerPrompt { key, seen, .. }) = screen.ch('2') else {
        panic!("no answer")
    };
    assert_eq!((key.as_deref(), seen.0), (Some("one"), prompt.seen()));
    assert!(screen.draw().contains("sent: Yes, and don't ask again"));
    assert_eq!(
        screen.model.selected_place(),
        Some(Place::Row("one".into()))
    );
    // It is answered once, however long the board still shows it.
    wait(5_000).await;
    nothing_sent(&screen.ch('1'));
}

#[tokio::test(start_paused = true)]
async fn a_digit_typed_as_the_prompt_appears_answers_nothing() {
    let mut screen = Screen::new(board(vec![]));
    wait(1_000).await;
    screen.board = board(vec![("one", bash("a", "rm -rf build"))]);
    // The board has it, but no frame has shown it.
    screen.model.apply(SourceSnapshot::test_live(
        Some(screen.board.clone()),
        SourceState::Ready,
        wt_core::Domain::Git,
    ));
    let early = screen.model.input(KeyEvent::from(KeyCode::Char('1')), 40);
    nothing_sent(&early);
    screen.draw();
    wait(300).await;
    nothing_sent(&screen.ch('1'));
    wait(300).await;
    sent(screen.ch('1'));
}

#[tokio::test(start_paused = true)]
async fn a_prompt_that_changed_since_it_was_drawn_is_not_answered() {
    let mut screen = Screen::new(board(vec![("one", bash("a", "ls"))]));
    wait(1_000).await;
    screen.board = board(vec![("one", bash("b", "rm -rf /"))]);
    screen.publish();
    nothing_sent(&screen.ch('1'));
    wait(1_000).await;
    assert_eq!(sent(screen.ch('1')).0, "b");
}

#[tokio::test(start_paused = true)]
async fn a_held_digit_does_not_reach_the_next_prompt() {
    let mut screen = Screen::new(board(vec![("one", bash("a", "ls"))]));
    wait(1_000).await;
    sent(screen.ch('1'));
    screen.board = board(vec![("one", bash("b", "rm -rf /"))]);
    screen.publish();
    // The longest usual delay before a held key repeats, then its rate.
    wait(700).await;
    nothing_sent(&screen.ch('1'));
    for _ in 0..40 {
        wait(80).await;
        nothing_sent(&screen.ch('1'));
    }
    wait(300).await;
    assert_eq!(sent(screen.ch('1')).0, "b");
}

#[tokio::test(start_paused = true)]
async fn space_and_a_digit_clear_the_prompts_one_by_one() {
    let mut screen = Screen::new(board(vec![
        ("two", bash("b", "ls")),
        (
            "three",
            asks("c", vec![question("color", &["red", "blue"], false)]),
        ),
        ("aside", bash("d", "ls")),
        ("\0Manager", bash("m", "ls")),
    ]));
    screen.board.rows[0].needs_attention = true;
    screen.publish();
    assert!(
        screen.draw().contains("3 prompts (space)"),
        "set aside is quiet"
    );
    screen.ch(' ');
    wait(450).await;
    assert_eq!(sent(screen.ch('1')), ("b".into(), pick(0)));
    screen.ch(' ');
    wait(450).await;
    let (id, answer) = sent(screen.ch('2'));
    let blue = QuestionAnswer {
        options: vec![1],
        own: None,
    };
    assert_eq!(
        (id.as_str(), answer),
        ("c", PromptAnswer::Questions(vec![blue]))
    );
    // The manager has no row: its prompt opens over the board.
    screen.ch(' ');
    assert!(screen.draw().contains(" manager "));
    wait(450).await;
    let InputResult::Action(UiAction::AnswerPrompt { key, target, .. }) = screen.ch('3') else {
        panic!("no answer")
    };
    assert_eq!((key, target), (None, SessionTarget::Manager));
    // With no prompt left, Space is what it was.
    screen.ch(' ');
    assert_eq!(
        screen.model.selected_place(),
        Some(Place::Row("one".into()))
    );
}

#[tokio::test(start_paused = true)]
async fn space_moves_on_from_a_prompt_left_open() {
    let mut screen = Screen::new(board(vec![
        ("one", bash("a", "ls")),
        ("three", bash("c", "ls")),
    ]));
    screen.board.rows[1].needs_attention = true;
    screen.publish();
    screen.ch(' ');
    assert_eq!(
        screen.model.selected_place(),
        Some(Place::Row("three".into()))
    );
    screen.ch(' ');
    assert_eq!(
        screen.model.selected_place(),
        Some(Place::Row("two".into()))
    );
}

#[tokio::test(start_paused = true)]
async fn several_answers_are_sent_together_with_the_last() {
    let mut screen = Screen::new(board(vec![(
        "one",
        asks(
            "a",
            vec![
                question("base", &["main", "dev"], false),
                question("tests", &["unit", "e2e", "none"], true),
            ],
        ),
    )]));
    assert!(screen.draw().contains("question 1 of 2"));
    wait(450).await;
    nothing_sent(&screen.ch('2'));
    let text = screen.draw();
    assert!(
        text.contains("question 2 of 2") && text.contains("base: dev"),
        "{text}"
    );
    // The next question is new on screen too.
    nothing_sent(&screen.ch('1'));
    assert!(!screen.draw().contains("[x]"));
    wait(450).await;
    nothing_sent(&screen.ch('0'));
    nothing_sent(&screen.ch('3'));
    nothing_sent(&screen.ch('1'));
    nothing_sent(&screen.ch('3'));
    assert!(screen.draw().contains("[x] unit"));
    // Own words go beside what is ticked, and send nothing by themselves.
    nothing_sent(&screen.ch('4'));
    nothing_sent(&screen.write("smoke"));
    assert!(screen.draw().contains("smoke"));
    wait(450).await;
    let (_, answer) = sent(screen.ch('0'));
    assert_eq!(
        answer,
        PromptAnswer::Questions(vec![
            QuestionAnswer {
                options: vec![1],
                own: None
            },
            QuestionAnswer {
                options: vec![0],
                own: Some("smoke".into())
            },
        ])
    );
}

#[tokio::test(start_paused = true)]
async fn escape_starts_a_half_given_answer_over() {
    let questions = vec![
        question("base", &["main", "dev"], false),
        question("name", &["x", "y"], false),
    ];
    let mut screen = Screen::new(board(vec![("one", asks("a", questions))]));
    wait(450).await;
    screen.ch('1');
    screen.press(KeyCode::Esc);
    assert!(screen.draw().contains("question 1 of 2"));
}

#[tokio::test(start_paused = true)]
async fn own_words_go_with_the_choice_they_were_written_for() {
    let mut screen = Screen::new(board(vec![("one", bash("a", "ls"))]));
    wait(450).await;
    nothing_sent(&screen.ch('4'));
    // A digit in the textarea is text.
    assert_eq!(
        sent(screen.write("use 1 pnpm")).1,
        PromptAnswer::Choice {
            index: 3,
            text: Some("use 1 pnpm".into())
        }
    );
}

#[tokio::test(start_paused = true)]
async fn words_for_a_prompt_answered_meanwhile_stay_and_are_not_sent() {
    let mut screen = Screen::new(board(vec![("one", bash("a", "ls"))]));
    wait(450).await;
    screen.ch('4');
    screen.board = board(vec![("one", bash("b", "rm -rf /"))]);
    screen.publish();
    nothing_sent(&screen.write("fine, go on"));
    assert!(screen.draw().contains("fine, go on"));
}

#[tokio::test(start_paused = true)]
async fn an_answer_that_may_have_arrived_is_not_offered_again_unasked() {
    let mut screen = Screen::new(board(vec![("one", bash("a", "ls"))]));
    wait(450).await;
    let InputResult::Action(action) = screen.ch('1') else {
        panic!("no answer")
    };
    screen.model.begin_action(7, &action);
    screen.model.reply(UiReply {
        operation_id: Some(7),
        ..UiReply::uncertain("no reply")
    });
    wait(2_000).await;
    let text = screen.draw();
    assert!(
        text.contains("wt cannot tell whether your answer arrived"),
        "{text}"
    );
    nothing_sent(&screen.ch('1'));
    screen.press(KeyCode::Esc);
    wait(450).await;
    sent(screen.ch('1'));
}

#[tokio::test(start_paused = true)]
async fn a_refused_answer_can_be_given_again() {
    let mut screen = Screen::new(board(vec![("one", bash("a", "ls"))]));
    wait(450).await;
    let InputResult::Action(action) = screen.ch('1') else {
        panic!("no answer")
    };
    screen.model.begin_action(7, &action);
    screen.model.reply(UiReply {
        operation_id: Some(7),
        failed: true,
        message: "the terminal shows something else".into(),
        ..Default::default()
    });
    screen.draw();
    wait(2_000).await;
    sent(screen.ch('1'));
}

#[tokio::test(start_paused = true)]
async fn a_long_command_says_what_is_below_and_the_overlay_has_the_rest() {
    let command: String = (0..60).map(|n| format!("echo step-{n}\n")).collect();
    let mut screen = Screen::new(board(vec![("one", bash("a", &command))]));
    let text = screen.draw();
    assert!(text.contains("more lines below · ctrl+j scrolls"), "{text}");
    assert!(text.contains("1  Yes") && !text.contains("step-59"));
    screen.ch('V');
    for _ in 0..80 {
        screen.ch('j');
    }
    let text = screen.draw();
    assert!(
        text.contains("step-59") && text.contains("4  No, and tell"),
        "{text}"
    );
    wait(450).await;
    sent(screen.ch('1'));
    assert!(matches!(screen.model.interaction, Interaction::None));
}

#[tokio::test(start_paused = true)]
async fn where_the_pane_has_no_room_a_digit_opens_the_decision_first() {
    let mut screen = Screen::sized(board(vec![("one", bash("a", "ls"))]), 58, 26);
    let text = screen.draw();
    assert!(text.contains("V shows it"), "{text}");
    wait(1_000).await;
    nothing_sent(&screen.ch('1'));
    assert!(matches!(screen.model.interaction, Interaction::Decision(_)));
    nothing_sent(&screen.ch('1'));
    wait(450).await;
    sent(screen.ch('1'));
}

#[tokio::test(start_paused = true)]
async fn a_layer_over_the_prompt_starts_its_time_again() {
    let mut screen = Screen::new(board(vec![("one", bash("a", "ls"))]));
    wait(1_000).await;
    screen.ch('?');
    screen.press(KeyCode::Esc);
    screen.press(KeyCode::Esc);
    assert!(!screen.model.help);
    nothing_sent(&screen.ch('1'));
}

#[tokio::test(start_paused = true)]
async fn a_prompt_the_board_cannot_answer_points_to_the_session() {
    let prompt = OpenPrompt {
        open_only: Some("wt does not know this dialog".into()),
        ..bash("a", "ls")
    };
    let mut screen = Screen::new(board(vec![("one", prompt)]));
    let text = screen.draw();
    assert!(text.contains("wt does not know this dialog"), "{text}");
    assert!(!text.contains("1  Yes"), "{text}");
    wait(1_000).await;
    nothing_sent(&screen.ch('1'));
    assert!(matches!(
        screen.press(KeyCode::Enter),
        InputResult::Action(UiAction::Session { .. })
    ));
}

#[tokio::test(start_paused = true)]
async fn a_question_of_an_unknown_form_draws_and_points_to_the_session() {
    let mut prompt = asks("p1", Vec::new());
    prompt.open_only = Some("wt cannot answer this form of question".into());
    let mut screen = Screen::new(board(vec![("one", prompt)]));
    wait(1000).await;
    assert!(
        screen
            .draw()
            .contains("wt cannot answer this form of question")
    );
    nothing_sent(&screen.ch('1'));
    screen.ch('V');
    assert!(screen.draw().contains("answer in the session"));
}

#[tokio::test(start_paused = true)]
async fn the_next_prompt_starts_at_its_first_line() {
    let long = |name: &str| -> String { (0..80).map(|n| format!("echo {name} {n}\n")).collect() };
    let mut screen = Screen::new(board(vec![("one", bash("p1", &long("first")))]));
    let down = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL);
    for overlay in [false, true] {
        if overlay {
            screen.ch('V');
        }
        for _ in 0..4 {
            screen.model.input(down, 40);
            screen.draw();
        }
        assert!(!screen.draw().contains("echo first 0 "), "{overlay}");
        screen
            .board
            .prompts
            .insert("one".into(), vec![bash("p2", &long("second"))]);
        screen.publish();
        assert!(screen.draw().contains("echo second 0 "), "{overlay}");
        screen
            .board
            .prompts
            .insert("one".into(), vec![bash("p1", &long("first"))]);
        screen.publish();
    }
}

#[tokio::test(start_paused = true)]
async fn a_recommendation_is_whole_in_its_choice() {
    let recommend = "word ".repeat(60);
    let note = format!("ASK: {} RECOMMEND: {recommend}END", "why ".repeat(200));
    let mut screen = Screen::new(needs_human(&note));
    wait(1000).await;
    let text = screen.draw();
    if text.contains("1  Do what you recommend: word") {
        assert!(text.contains("END"), "{text}");
    } else {
        assert!(text.contains("V shows it"), "{text}");
        screen.ch('V');
        assert!(screen.draw().contains("END"));
    }
}

#[tokio::test(start_paused = true)]
async fn a_screen_too_small_for_the_decision_says_so() {
    let mut screen = Screen::sized(board(vec![("one", bash("p1", "ls"))]), 60, 9);
    screen.ch('V');
    wait(1000).await;
    nothing_sent(&screen.ch('1'));
    assert!(screen.draw().contains("enter opens the session"));
}

#[test]
fn hidden_characters_of_a_command_are_written_out() {
    let mut screen = Screen::new(board(vec![(
        "one",
        bash("a", "echo ok\u{202E}\u{200B}\x1b[2K; rm x"),
    )]));
    let text = screen.draw();
    assert!(
        text.contains("echo ok<U+202E><U+200B><U+001B>[2K; rm x"),
        "{text}"
    );
}

fn needs_human(note: &str) -> Board {
    let mut board = board(vec![]);
    board.rows[0].work = Some(WorkPresentation {
        record: Some(wt_core::WorkStatusRecord {
            note: Some(note.into()),
            ..wt_core::WorkStatusRecord::new(WorkState::NeedsHuman, "2026-01-01T00:00:00Z")
        }),
        effective_state: Some(WorkState::NeedsHuman),
        ..Default::default()
    });
    board
}

#[tokio::test(start_paused = true)]
async fn an_ask_takes_the_recommendation_or_own_words() {
    let note = "ASK: which base? RECOMMEND: rebase onto main. WHY: it moved.";
    let mut screen = Screen::new(needs_human(note));
    let text = screen.draw();
    assert!(text.contains("1  Do what you recommend"), "{text}");
    assert!(text.contains("which base?"), "{text}");
    wait(450).await;
    let InputResult::Action(UiAction::AnswerAsk { key, seen, text }) = screen.ch('1') else {
        panic!("no answer")
    };
    assert_eq!(key, "one");
    assert_eq!(seen.0.note.as_deref(), Some(note));
    assert_eq!(text, "Do what you recommend: rebase onto main.");
    wait(2_000).await;
    nothing_sent(&screen.ch('1'));

    // Once the ask is gone, the same words asked again are a new ask.
    screen.board = board(vec![]);
    screen.publish();
    screen.board = needs_human(note);
    screen.publish();
    wait(2_000).await;
    nothing_sent(&screen.ch('2'));
    let InputResult::Action(UiAction::AnswerAsk { text, .. }) = screen.write("wait for Monday")
    else {
        panic!("no answer")
    };
    assert_eq!(text, "wait for Monday");
}

#[tokio::test(start_paused = true)]
async fn an_ask_without_a_recommendation_only_takes_own_words() {
    let mut screen = Screen::new(needs_human("which base?"));
    assert!(!screen.draw().contains("Do what you recommend"));
    wait(450).await;
    nothing_sent(&screen.ch('1'));
    assert!(matches!(screen.model.interaction, Interaction::Text(_)));
}

#[tokio::test(start_paused = true)]
async fn an_open_prompt_comes_before_the_rows_ask() {
    let mut both = needs_human("ASK: a? RECOMMEND: b");
    both.prompts.insert("one".into(), vec![bash("a", "ls")]);
    let mut screen = Screen::new(both);
    wait(450).await;
    sent(screen.ch('1'));
    screen.close_prompt("one");
    assert!(screen.draw().contains("1  Do what you recommend"));
}
