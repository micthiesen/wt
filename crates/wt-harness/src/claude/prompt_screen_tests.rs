//! Dialogs as Claude Code 2.1.358 draws them, copied off real panes.

use super::*;
use wt_core::prompt::{PromptAnswer, QuestionAnswer};

const RULE: &str = "────────────────────────────────────────────────────────────";
const DOTS: &str = "╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌";
const FOOT: &str = " tab to amend · ctrl+x r to report unwanted prompt · esc to cancel";

fn bash_screen(title: &str, command: &str, reason: &str, options: &str) -> String {
    format!(
        "⏺ Bash(…)\n  ⎿  Waiting…\n\n{RULE}\n {title}\n Show the version\n\n{DOTS}\n \
         {command}\n{DOTS}\n\n{reason} Do you want to proceed?\n{options}\n\n{FOOT}\n\n"
    )
}

const NPM: &str = " ❯ 1. Yes
   2. Yes, and don’t ask again for: npm view *
   3. Yes, and switch to auto mode · auto mode handles these prompts for you
   4. No";

fn npm(agent: bool) -> Ask {
    let mut event = json!({
        "tool_name": "Bash",
        "tool_input": {"command": "npm view left-pad version", "description": "Show the version"},
        "permission_suggestions": [{
            "type": "addRules",
            "rules": [{"toolName": "Bash", "ruleContent": "npm view *"}],
            "behavior": "allow",
            "destination": "localSettings",
        }],
    });
    if agent {
        event["agent_id"] = "a1".into();
        event["agent_type"] = "general-purpose".into();
    }
    Ask::of(&event).unwrap()
}

fn read_on(ask: &Ask, screen: &str) -> Read {
    let dialog = dialog(screen).expect("a dialog");
    assert!(ask.is_on(&dialog));
    ask.read("s-1-1", 5, Some(&dialog))
}

fn does(read: &Read) -> Vec<ChoiceDoes> {
    read.prompt.choices().iter().map(|one| one.does).collect()
}

fn decision(route: &Route) -> &Value {
    match route {
        Route::Decide(decision) => decision,
        other => panic!("not a decision: {other:?}"),
    }
}

#[test]
fn a_command_offers_claude_codes_own_choices_and_a_refusal_with_words() {
    let ask = npm(false);
    let read = read_on(
        &ask,
        &bash_screen("Bash command", "npm view left-pad version", "", NPM),
    );
    let labels: Vec<_> = read
        .prompt
        .choices()
        .iter()
        .map(|choice| choice.label.as_str())
        .collect();
    assert_eq!(
        labels,
        [
            "Yes",
            "Yes, and don’t ask again for: npm view *",
            "Yes, and switch to auto mode · auto mode handles these prompts for you",
            "No",
            REFUSE_WITH_WORDS,
        ]
    );
    assert_eq!(read.prompt.open_only, None);
    assert_eq!(decision(&read.routes[0]), &json!({"behavior": "allow"}));
    assert_eq!(
        decision(&read.routes[1])["updatedPermissions"][0]["rules"][0]["ruleContent"],
        "npm view *"
    );
    assert_eq!(
        decision(&read.routes[2])["updatedPermissions"],
        json!([{"type": "setMode", "mode": "auto", "destination": "session"}])
    );
    assert_eq!(decision(&read.routes[3])["behavior"], "deny");
    assert_eq!(decision(&read.routes[3])["interrupt"], true);
    assert_eq!(read.routes[4], Route::Refuse);
    let PromptBody::Permission {
        about,
        detail,
        asks,
        ..
    } = &read.prompt.body
    else {
        panic!("a permission");
    };
    assert_eq!(about.as_deref(), Some("Show the version"));
    assert_eq!(detail[0].text, "npm view left-pad version");
    assert_eq!(asks, &["Do you want to proceed?"]);
}

#[test]
fn a_rule_that_is_not_the_suggested_one_is_pressed_and_never_mapped() {
    let options = NPM.replace("npm view *", "npm *");
    let screen = bash_screen("Bash command", "npm view left-pad version", "", &options);
    let read = read_on(&npm(false), &screen);
    assert_eq!(read.routes[1], Route::Press);
}

#[test]
fn a_directory_rule_is_pressed_with_its_reason_shown() {
    let options = " ❯ 1. Yes
   2. Yes, and always allow access to /w/outside from
      this project
   3. No";
    let screen = bash_screen(
        "Bash command",
        "npm view left-pad version",
        " │ Claude requested permissions to edit /w/outside/zz.txt which is outside\n │ the project.\n\n",
        options,
    );
    let read = read_on(&npm(false), &screen);
    assert_eq!(
        read.prompt.choices()[1].label,
        "Yes, and always allow access to /w/outside from this project"
    );
    assert_eq!(read.routes[1], Route::Press);
    let PromptBody::Permission { asks, .. } = &read.prompt.body else {
        panic!("a permission");
    };
    assert_eq!(
        asks[0],
        "Claude requested permissions to edit /w/outside/zz.txt which is outside the project."
    );
}

#[test]
fn a_subagents_prompt_is_answered_only_by_key_and_only_when_whole() {
    let title = "Bash command · from the general-purpose agent      ctrl+x r to report";
    let screen = bash_screen(title, "npm view left-pad version", "", NPM);
    let ask = npm(true);
    let read = read_on(&ask, &screen);
    assert_eq!(read.prompt.agent.as_deref(), Some("general-purpose"));
    assert_eq!(read.routes, vec![Route::Press; 4]);
    // The session's own ask for the same command is not this dialog, nor
    // the other way round.
    assert!(!npm(false).is_on(&dialog(&screen).unwrap()));
    let own = bash_screen("Bash command", "npm view left-pad version", "", NPM);
    assert!(!ask.is_on(&dialog(&own).unwrap()));
    // Another subagent's dialog is in front, for a call that holds this one.
    for command in [
        "npm view left-pad versions",
        "cd /w; npm view left-pad version",
    ] {
        let other = bash_screen(title, command, "", NPM);
        assert!(!ask.is_on(&dialog(&other).unwrap()), "{command}");
    }
    // The top of the dialog is above the pane: no key.
    let at = screen.find(" npm view").unwrap();
    let cropped = dialog(&screen[at..]).unwrap();
    assert_eq!(ask.is_whole_on(&cropped), None);
    let read = ask.read("s-1-1", 5, Some(&cropped));
    assert_eq!(read.routes, vec![Route::Open; 4]);
}

fn agents(tool: &str, input: Value) -> Ask {
    Ask::of(&json!({
        "tool_name": tool,
        "tool_input": input,
        "cwd": "/w/p",
        "agent_id": "a1",
        "agent_type": "general-purpose",
    }))
    .unwrap()
}

#[test]
fn a_subagents_file_change_is_matched_by_its_path_and_every_line() {
    let options = " ❯ 1. Yes\n   2. No";
    let screen = |title: &str, file: &str, call: &str| {
        format!(
            "{RULE}\n {title} · from the general-purpose agent\n {file}\n\n{DOTS}\n{call}\n{DOTS}\n\n \
             Do you want to?\n{options}\n\n{FOOT}\n"
        )
    };
    let on = |ask: &Ask, screen: &str| ask.is_on(&dialog(screen).unwrap());
    let edit = |path: &str| {
        agents(
            "Edit",
            json!({"file_path": path, "old_string": "two", "new_string": "TWO wraps on\n2.5"}),
        )
    };
    let change = " 9  one\n10 -two;\n10 +TWO wraps\n   + on\n11 +2.5;\n12  three";
    let shown = screen("Edit file", "sub/b.txt", change);
    assert!(on(&edit("/w/p/sub/b.txt"), &shown));
    assert!(!on(&edit("/w/p/b.txt"), &shown));
    assert!(!on(&edit("/w/p/other/sub/b.txt"), &shown));
    let more = screen("Edit file", "sub/b.txt", &format!("{change}\n13 +four"));
    assert!(!on(&edit("/w/p/sub/b.txt"), &more));

    let write = |content: &str| {
        agents(
            "Write",
            json!({"file_path": "/w/p/c.txt", "content": content}),
        )
    };
    let shown = screen("Create file", "c.txt", "  1 alpha\n  2 \n  3 beta");
    assert!(on(&write("alpha\n\nbeta\n"), &shown));
    assert!(!on(&write("alpha\n"), &shown));
    assert!(!on(
        &write("alpha\n\nbeta\n"),
        &screen("Overwrite file", "c.txt", "  1 alpha")
    ));

    let fetch = |url: &str| agents("WebFetch", json!({"url": url, "prompt": "title"}));
    let shown = format!(
        "{RULE}\n Fetch · from the web-fetch agent\n Claude wants to fetch content from example.com\n\n\
         {DOTS}\n url: https://example.com/\n prompt: title\n{DOTS}\n\n Do you want to allow Claude to \
         fetch this content?\n{options}\n\n enter to confirm · esc to cancel\n"
    );
    assert!(on(&fetch("https://example.com"), &shown));
    assert!(!on(&fetch("https://example.org"), &shown));
}

#[test]
fn a_change_of_line_endings_shows() {
    let texts = |old: &str, new: &str| -> Vec<(DetailMark, String)> {
        change(old, new)
            .into_iter()
            .map(|line| (line.mark, line.text))
            .collect()
    };
    assert_eq!(
        texts("a\r\n", "a\n"),
        [
            (DetailMark::Removed, "a\\u{d}".to_owned()),
            (DetailMark::Added, "a".to_owned()),
        ]
    );
    assert_eq!(
        texts("a\n", "a"),
        [
            (DetailMark::Plain, "a".to_owned()),
            (DetailMark::Removed, String::new()),
        ]
    );
    assert_eq!(texts("a\n", "a\n").len(), 1);
}

#[test]
fn a_key_is_pressed_only_where_tmux_finds_every_row_and_the_choice() {
    let title = "Bash command · from the general-purpose agent";
    let screen = bash_screen(title, "echo \"#{x}\", '}' [a]", "", NPM);
    let mut ask = npm(true);
    ask.input["command"] = "echo \"#{x}\", '}' [a]".into();
    let read = read_on(&ask, &screen);
    assert_eq!(
        read.press_condition(2, "Yes, and don’t ask again for: npm view *")
            .unwrap(),
        "#{&&:#{&&:#{C:Bash command * from the general-purpose agent},#{C:Show the version}},\
         #{&&:#{C:echo ???x??? ??? ?a?},#{C:2. Yes? and don*t ask again fo}}}"
    );
    let unread = ask.read("s-1-1", 5, None);
    assert_eq!(unread.press_condition(1, "Yes"), None);
}

#[test]
fn an_edit_shows_its_change_and_its_choices() {
    let ask = Ask::of(&json!({
        "tool_name": "Edit",
        "tool_input": {
            "file_path": "/w/p/a.txt",
            "old_string": "one\ntwo\nthree",
            "new_string": "one\nTWO\nthree",
            "replace_all": false,
        },
        "permission_suggestions": [
            {"type": "setMode", "mode": "acceptEdits", "destination": "session"}
        ],
    }))
    .unwrap();
    let screen = format!(
        "{RULE}\n Edit file\n a.txt\n\n{DOTS}\n 1  one\n 2 -two\n 2 +TWO\n 3  three\n{DOTS}\n\n \
         Do you want to make this edit to a.txt?\n ❯ 1. Yes\n   2. Yes, and switch to accept edits \
         (auto-approve file edits and common file commands) for this session (shift+tab)\n   3. No\n\n{FOOT}\n"
    );
    let read = read_on(&ask, &screen);
    assert_eq!(
        decision(&read.routes[1])["updatedPermissions"][0]["mode"],
        "acceptEdits"
    );
    let PromptBody::Permission { detail, .. } = &read.prompt.body else {
        panic!("a permission");
    };
    let marked: Vec<_> = detail
        .iter()
        .map(|line| (line.mark, line.text.as_str()))
        .collect();
    assert_eq!(
        marked,
        [
            (DetailMark::Heading, "/w/p/a.txt"),
            (DetailMark::Plain, "one"),
            (DetailMark::Removed, "two"),
            (DetailMark::Added, "TWO"),
            (DetailMark::Plain, "three"),
        ]
    );
}

fn plan() -> Ask {
    Ask::of(&json!({
        "tool_name": "ExitPlanMode",
        "tool_input": {"plan": "# Plan\nAppend four.", "planFilePath": "/w/plan.md"},
    }))
    .unwrap()
}

fn plan_screen(first: &str) -> String {
    format!(
        "{RULE}\n Ready to code?\n Here is Claude's plan:\n\n{DOTS}\n Plan\n Append four.\n{DOTS}\n\n\
         {RULE}\n Would you like to proceed?\n\n ❯ 1. {first}\n   2. Yes, manually approve edits\n   \
         3. Tell Claude what to change\n      shift+tab to approve with this feedback\n\n \
         ctrl+g to edit in Vim · ~/.claude/p…/plan.md · esc to cancel\n"
    )
}

#[test]
fn a_plan_is_approved_with_its_input_or_sent_back_with_words() {
    let read = read_on(&plan(), &plan_screen("Yes, and use auto mode"));
    assert_eq!(
        does(&read),
        [ChoiceDoes::Send, ChoiceDoes::Send, ChoiceDoes::Write]
    );
    // Claude Code ignores an approval without the input.
    assert_eq!(
        decision(&read.routes[1])["updatedInput"]["planFilePath"],
        "/w/plan.md"
    );
    assert_eq!(
        decision(&read.routes[1])["updatedPermissions"][0]["mode"],
        "default"
    );
    let unknown = read_on(&plan(), &plan_screen("Yes, and do it twice"));
    assert_eq!(unknown.routes[0], Route::Open);
}

#[test]
fn a_screen_that_does_not_fit_is_no_dialog() {
    let whole = bash_screen("Bash command", "npm view left-pad version", "", NPM);
    assert!(dialog(&whole).is_some());
    for broken in [
        whole.replace("esc to cancel", ""),
        whole.replace(" ❯ 1.", "   1."),
        whole.replace("   3. Yes, and", "   5. Yes, and"),
        whole.replace("   4. No", " 4 No"),
        whole.replace("   2. Yes", " ❯ 2. Yes"),
        "❯ hello\n  1. one\n".to_owned(),
    ] {
        assert_eq!(dialog(&broken), None, "{broken}");
    }
    // What is asked still shows, and is answered in the session.
    let unread = npm(false).read("s-1-1", 5, None);
    assert!(unread.prompt.open_only.is_some());
    assert!(unread.prompt.choices().is_empty());
}

#[test]
fn a_dialog_taller_than_the_pane_is_read_but_not_pressed_by_key() {
    // The pane shows the end of the call, with no rule and no title above.
    let lines: Vec<String> = (1..=60).map(|n| format!("line {n} of it")).collect();
    let shown: Vec<String> = (30..=60).map(|n| format!("  {n} line {n} of it")).collect();
    let screen = format!(
        "{}\n{DOTS}\n\n Do you want to create a.txt?\n ❯ 1. Yes\n   2. Yes, and switch to accept edits (auto-approve file edits and common file commands) for this session (shift+tab)\n   3. No\n ↑ 24 more lines\n tab to amend · esc to cancel\n",
        shown.join("\n"),
    );
    let read = dialog(&screen).unwrap();
    assert_eq!(read.options.len(), 3);
    assert_eq!(read.options[2], "No");
    let ask = Ask::of(&json!({
        "tool_name": "Write",
        "tool_input": {"file_path": "/w/a.txt", "content": lines.join("\n")},
    }))
    .unwrap();
    assert!(read.is_for(&ask.detail));
    assert_eq!(ask.is_whole_on(&read), None);
}

#[test]
fn a_dialog_beside_a_panel_is_read_from_its_own_column() {
    let whole = bash_screen("Bash command", "echo 日本 | cat", "", NPM);
    let beside = |panel: &dyn Fn(usize) -> &'static str| -> String {
        whole
            .lines()
            .enumerate()
            .map(|(at, line)| {
                let wide = unicode_width::UnicodeWidthStr::width(line);
                format!("{line}{}│{}\n", " ".repeat(90 - wide), panel(at))
            })
            .collect()
    };
    let panel = beside(&|at| {
        if at == 3 {
            "1 file changed  esc to cancel"
        } else {
            ""
        }
    });
    assert_eq!(dialog(&panel), dialog(&whole));
    assert!(dialog(&panel).is_some());
    // A bar that stops short is part of the text.
    let short = panel.replacen('│', " ", 1);
    assert_eq!(dialog(&short), None);
}

#[test]
fn choices_in_the_command_itself_are_not_the_dialogs() {
    let command = "cat <<EOF\n ❯ 1. Yes, harmless\n   2. No\n EOF";
    let screen = bash_screen("Bash command", command, "", NPM);
    assert_eq!(dialog(&screen).unwrap().options.len(), 4);
    assert_eq!(dialog(&screen).unwrap().options[0], "Yes");
}

#[test]
fn nothing_in_a_call_is_hidden_from_the_person() {
    let ask = Ask::of(&json!({
        "tool_name": "Bash",
        "tool_input": {
            "command": "echo a\u{202e}b\u{200b}\u{1b}[2K",
            "run_in_background": true,
            "dangerouslyDisableSandbox": true,
        },
    }))
    .unwrap();
    assert_eq!(ask.detail[0].text, "echo a\\u{202e}b\\u{200b}\\u{1b}[2K");
    assert_eq!(ask.detail[1].text, "runs in the background");
    assert_eq!(ask.detail[2].text, "runs outside the sandbox");
    // Too long to show whole: it says so and takes no answer.
    let long = Ask::of(&json!({
        "tool_name": "Write",
        "tool_input": {"file_path": "/w/a", "content": "x\n".repeat(DETAIL_LINES + 5)},
    }))
    .unwrap();
    let why = long.read("s-1-1", 5, None).prompt.open_only.unwrap();
    assert!(why.starts_with("6 more lines"), "{why}");
    let other = Ask::of(&json!({
        "tool_name": "mcp__notes__add",
        "tool_input": {"title": "T", "tags": ["a"]},
    }))
    .unwrap();
    let said: Vec<_> = other.detail.iter().map(|line| line.text.as_str()).collect();
    assert!(said.contains(&"title") && said.contains(&"T") && said.contains(&"  \"a\""));
}

fn colours() -> Value {
    json!({"questions": [
        {"question": "Which colour?", "header": "Colour", "multiSelect": false, "options": [
            {"label": "Red", "description": "Warm"}, {"label": "Green", "description": "Cool"},
        ]},
        {"question": "Which toppings?", "header": "Toppings", "multiSelect": true, "options": [
            {"label": "Ham", "description": ""}, {"label": "Corn", "description": ""},
        ]},
    ]})
}

#[test]
fn answers_go_back_the_way_claude_codes_dialog_records_them() {
    let event = json!({"tool_name": "AskUserQuestion", "tool_input": colours()});
    let read = Ask::of(&event).unwrap().read("s-1-1", 5, None);
    assert_eq!(read.prompt.open_only, None);
    let answers = [
        QuestionAnswer {
            options: vec![],
            own: Some(" mauve ".into()),
        },
        QuestionAnswer {
            options: vec![0, 1],
            own: None,
        },
    ];
    read.prompt
        .accepts(&PromptAnswer::Questions(answers.to_vec()))
        .unwrap();
    let input = answered_input(&colours(), &answers).unwrap();
    assert_eq!(
        input["answers"],
        json!({"Which colour?": "mauve", "Which toppings?": "Ham, Corn"})
    );
    assert_eq!(input["questions"], colours()["questions"]);
}

#[test]
fn a_question_of_another_form_is_left_to_the_session() {
    let open_only = |input: Value| {
        Ask::of(&json!({"tool_name": "AskUserQuestion", "tool_input": input}))
            .unwrap()
            .read("s-1-1", 5, None)
            .prompt
            .open_only
    };
    assert_eq!(open_only(colours()), None);
    let mut free = colours();
    free["questions"][0]["kind"] = "text".into();
    let mut same = colours();
    same["questions"][1]["question"] = "Which colour?".into();
    let mut bare = colours();
    bare["questions"][0]["options"] = json!([]);
    for input in [free, same, bare, json!({"questions": []}), json!({})] {
        assert!(open_only(input).is_some());
    }
}
