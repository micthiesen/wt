use wt_core::{OwedPhase, OwedState, VerifyStage};

use super::*;
use crate::render::details::test_support::*;

#[test]
fn an_owed_prompt_leads_with_its_first_sentence_and_underlines_links() {
    let item = step(
        OwedState::Waiting,
        "Publish the report. Read the brief at https://example.com/brief, then post it.",
    );
    let lines = owed_item_lines(
        &item,
        "eng-12-fix",
        &Times::new(),
        120,
        &mut Said::default(),
    );
    assert_eq!(color_of(&lines, "Publish the report."), Some(theme::FG_MID));
    assert_eq!(color_of(&lines, "Read the brief"), Some(theme::FG_DIM));
    let link = lines
        .iter()
        .flat_map(|line| &line.spans)
        .find(|span| span.content == "https://example.com/brief")
        .expect("the address is a span of its own, without its comma");
    assert_eq!(link.style, link_style());
    // A check's opening line leads; the why after it recedes.
    let check = check(
        VerifyStage::Staging,
        OwedState::Due,
        "Logins survive a deploy\nOnly staging restarts the workers.",
    );
    let lines = owed_item_lines(
        &check,
        "eng-12-fix",
        &Times::new(),
        120,
        &mut Said::default(),
    );
    assert_eq!(color_of(&lines, "Logins survive"), Some(theme::FG));
    assert_eq!(color_of(&lines, "Only staging"), Some(theme::FG_MID));
}

/// `left` with `right` ending at the pane's edge.
fn edge(left: &str, right: &str, width: usize) -> String {
    format!(
        "{left}{}{right}",
        " ".repeat(width - left.width() - right.width())
    )
}

#[test]
fn what_a_row_owes_is_listed_in_full_in_one_column_after_its_mark() {
    let row = owing_row();
    let bell = glyphs::WATCH;
    let styled = owes_block(&row, &Times::new(), 86);
    let lines = plain(&styled);
    assert_eq!(
        lines,
        [
            // Due first, then staging, production, a known time, other
            // work and the gate; what only tells the person comes last.
            edge("\u{f111} since 11:36", "wt done 93co6q", 86),
            "  confirm prod logs, then open the PR retiring the old path".to_owned(),
            String::new(),
            edge("\u{f10c} staging", "3 steps", 86),
            "  Chat topic sweep and queue run on the Worker crons.".to_owned(),
            "  1. post three 50+ char messages in one channel of a brand with topics".to_owned(),
            "  2. after the next :07/:22/:37/:52, entity_topics rows exist for the brand and the"
                .to_owned(),
            "     queue table is empty again".to_owned(),
            "  3. the Worker log shows one sweep and no retries".to_owned(),
            String::new(),
            edge("\u{f10c} production", "2 steps", 86),
            "  1. curl the endpoint".to_owned(),
            "  2. read the Worker log".to_owned(),
            String::new(),
            edge("\u{f10c} 17:00 · by manager", "in 2h10m", 86),
            "  Run the smoke test against staging".to_owned(),
            String::new(),
            edge("\u{f10c} merged", "before release", 86),
            "  Before the release carrying #3879: confirm api-prod's add-on route answers 200 for a"
                .to_owned(),
            "  brand with the add-on, and 404 without it.".to_owned(),
            String::new(),
            "\u{f468} before merge".to_owned(),
            "  prod secret missing from the vault the worker reads".to_owned(),
            "  clears when \u{f10c} #3806 in production".to_owned(),
            String::new(),
            format!("{bell} tells you when \u{f10c} in production"),
        ]
    );
    // Due is the mark and the color of the "when", not a word.
    assert_eq!(color_of(&styled[..1], "\u{f111}"), Some(theme::WARN));
    assert_eq!(color_of(&styled[..1], "since 11:36"), Some(theme::WARN));
    assert_eq!(color_of(&styled[..1], "wt done"), Some(theme::FG_DIM));
    assert_eq!(color_of(&styled[1..2], "confirm"), Some(theme::FG));
    assert_eq!(color_of(&styled[3..4], "\u{f10c}"), Some(theme::FG_DIM));
    assert_eq!(color_of(&styled[3..4], "staging"), Some(theme::FG_MID));
    assert_eq!(color_of(&styled[4..5], "Chat"), Some(theme::FG_MID));
    assert_eq!(color_of(&styled[21..22], "\u{f468}"), Some(theme::WARN));
    assert_eq!(
        color_of(&styled[23..24], "clears when"),
        Some(theme::FG_DIM)
    );
    assert_eq!(color_of(&styled[25..], "tells you"), Some(theme::FG_DIM));
    // Every width keeps the one column and the right edge.
    for width in [196, 116, 86, 56, 30, 20] {
        let lines = plain(&owes_block(&row, &Times::new(), width));
        assert!(lines.iter().all(|line| line.width() <= width), "{lines:#?}");
        for line in lines.iter().filter(|line| !line.is_empty()) {
            let mut chars = line.chars();
            let (mark, gap) = (chars.next(), chars.next());
            assert!(
                gap == Some(' ') && (mark == Some(' ') || chars.next() != Some(' ')),
                "{line:?}"
            );
        }
        if width >= 56 {
            assert_eq!(
                lines[0],
                edge("\u{f111} since 11:36", "wt done 93co6q", width)
            );
        }
    }
    // Too narrow to set a detail apart, it follows the "when".
    let narrow = plain(&owes_block(&row, &Times::new(), 20));
    assert_eq!(narrow[..2], ["\u{f111} since 11:36 · wt", "  done 93co6q"]);
    // Nothing folds and nothing is left for wt owed to list.
    let mut many = owing_row();
    many.owes = (0..12)
        .map(|index| step(OwedState::Waiting, &format!("step {index}")))
        .collect();
    let lines = block(&many, 86);
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.starts_with("  step "))
            .count(),
        12
    );
    let said = lines.join("\n");
    assert!(!said.contains("more (wt owed)") && !said.contains("steps\n  V "));
}

#[test]
fn owed_items_say_who_set_them_and_how_delivery_stands() {
    let labelled = |key: &str, text: &str, label: &str, state| WatchConditionView {
        label: label.into(),
        ..waits(key, text, state)
    };
    let mut sealed = labelled(
        "check:vault=X",
        "check vault=X",
        "check vault",
        WatchTruth::Unknown,
    );
    sealed.reason = Some("exited 2: vault sealed".into());
    let mut unknown = step(OwedState::Waiting, "rotate the key");
    unknown.conditions = vec![sealed];
    let mut both = step(OwedState::Waiting, "retire the flag\nthen report");
    both.before_release = true;
    both.due_in = Some("6d".into());
    both.conditions = vec![
        labelled(
            "#38:staging",
            "#38 on staging",
            "#38 staging",
            WatchTruth::Holds,
        ),
        labelled("merged", "merged", "merged", WatchTruth::NotYet),
    ];
    let mut unsure = step(OwedState::Due, "confirm the dashboard");
    unsure.id = Some("abc234".into());
    unsure.unconfirmed = true;
    let mut awaiting = check(VerifyStage::Staging, OwedState::Waiting, "open /health");
    awaiting.awaiting_deploy = true;
    let mut overdue = check(VerifyStage::Production, OwedState::Due, "open /health");
    overdue.overdue = true;
    let mut clearing = gate("QA sign-off");
    clearing.conditions = vec![waits("merged", "merged", WatchTruth::Holds)];
    clearing.met = true;
    clearing.wakes = true;
    let mut row = row();
    // The pane orders them, whatever order the host sent.
    row.owes = vec![
        gate("QA sign-off"),
        clearing,
        unknown,
        both,
        awaiting,
        unsure,
        overdue,
    ];
    let styled = owes_block(&row, &Times::new(), 100);
    assert_eq!(
        plain(&styled),
        [
            edge(
                "\u{f111} due · delivery not confirmed",
                "wt done abc234",
                100
            ),
            "  confirm the dashboard".to_owned(),
            String::new(),
            edge("\u{f111} production", "overdue", 100),
            "  open /health".to_owned(),
            String::new(),
            edge("\u{f10c} staging", "awaiting deploy", 100),
            "  open /health".to_owned(),
            String::new(),
            edge("\u{f420} check vault · exited 2: vault sealed", "", 100)
                .trim_end()
                .to_owned(),
            "  rotate the key".to_owned(),
            String::new(),
            // A detail of its own leaves "before release" beside the
            // "when"; the author's lines are kept.
            edge(
                "\u{f10c} #38 staging & merged · before release",
                "in 6d",
                100
            ),
            "  retire the flag".to_owned(),
            "  then report".to_owned(),
            String::new(),
            "\u{f468} before merge".to_owned(),
            "  QA sign-off".to_owned(),
            "  a person clears it".to_owned(),
            String::new(),
            "\u{f468} before merge".to_owned(),
            "  QA sign-off".to_owned(),
            "  clears when \u{f42e} merged, then wakes the session · delivering".to_owned(),
        ]
    );
    assert_eq!(color_of(&styled[3..4], "overdue"), Some(theme::ERR));
    assert_eq!(color_of(&styled[3..4], "production"), Some(theme::ERR));
    // A known time orders what is scheduled, soonest first, ahead of
    // other work; the host's own filing wins over the view's.
    let timed = |what: &str, at_ms: u64| {
        let mut item = step(OwedState::Waiting, what);
        item.next_at_ms = Some(at_ms);
        item
    };
    let mut deploy = timed("after the deploy", 5);
    deploy.block = Some(crate::OwedBlock::WaitingProduction);
    row.owes = vec![
        step(OwedState::Waiting, "other"),
        timed("later", 9_000),
        timed("sooner", 2_000),
        deploy,
    ];
    let order: Vec<String> = plain(&owes_block(&row, &Times::new(), 100))
        .into_iter()
        .filter_map(|line| line.strip_prefix("  ").map(str::to_owned))
        .collect();
    assert_eq!(order, ["after the deploy", "sooner", "later", "other"]);
}

#[test]
fn a_step_due_since_a_time_reads_the_controllers_clock() {
    let at_ms = 1_800_000_000_000;
    let mut due = step(OwedState::Due, "confirm prod logs");
    due.due_at_ms = Some(at_ms);
    due.due_at = Some("11:36".into());
    let row = landed(OwedPhase::Due, vec![due]);
    assert!(plain(&owes_block(&row, &Times::new(), 80))[0].starts_with("\u{f111} since 11:36"));
    let times: Times = [(
        at_ms,
        LocalStamp {
            day: "today".into(),
            clock: "12:36".into(),
            terse: "12:36".into(),
        },
    )]
    .into();
    assert!(plain(&owes_block(&row, &times, 80))[0].starts_with("\u{f111} since 12:36"));
}

#[test]
fn notifications_are_dim_lines_after_the_block_and_six_are_listed() {
    let at_ms = 1_800_000_000_000;
    let mut due = waits("at:1800000000000", "17:00", WatchTruth::NotYet);
    due.at_ms = Some(at_ms);
    due.due_in = Some("2h10m".into());
    let tell = |id: &str, conditions| WatchView {
        id: id.into(),
        by: "human".into(),
        conditions,
        actions: vec![WatchActionKind::Notify],
        ..Default::default()
    };
    let mut row = row();
    row.work = None;
    row.watches = vec![
        tell(
            "tell44",
            vec![waits("merged", "merged", WatchTruth::NotYet)],
        ),
        WatchView {
            by: "manager".into(),
            headline: Some("time to cut the release".into()),
            ..tell("tell55", vec![due])
        },
        // Its wake is in the owed list; it is not said again here.
        WatchView {
            id: "wake33".into(),
            actions: vec![WatchActionKind::Wake],
            ..Default::default()
        },
    ];
    let bell = glyphs::WATCH;
    let styled = notify_lines(&row, &Times::new(), 200);
    assert_eq!(
        plain(&styled),
        [
            format!("{bell} tells you when \u{f10c} merged"),
            edge(
                &format!("{bell} tells you at 17:00 · time to cut the release · by manager"),
                "in 2h10m",
                200
            ),
        ]
    );
    assert_eq!(styled[0].spans[0].style.fg, Some(badges::WAITING));
    // Met under paused automations: held, not delivering.
    let mut held = row.clone();
    held.watches.truncate(1);
    held.watches[0].conditions[0].state = WatchTruth::Holds;
    held.watches[0].met = true;
    held.watches[0].held = true;
    assert_eq!(
        plain(&notify_lines(&held, &Times::new(), 200)),
        [format!(
            "{bell} tells you when \u{f42e} merged · held: automations paused"
        )]
    );
    held.watches[0].held = false;
    let styled = notify_lines(&held, &Times::new(), 200);
    assert!(plain(&styled)[0].ends_with("\u{f42e} merged · delivering"));
    assert_eq!(styled[0].spans[0].style.fg, Some(theme::OK));
    // Unreadable: the bell warns and the reason follows dimly.
    held.watches[0].met = false;
    held.watches[0].conditions[0].state = WatchTruth::Unknown;
    held.watches[0].conditions[0].reason = Some("no current data".into());
    let styled = notify_lines(&held, &Times::new(), 200);
    assert_eq!(
        plain(&styled),
        [format!(
            "{bell} tells you when \u{f420} merged (no current data)"
        )]
    );
    assert_eq!(styled[0].spans[0].style.fg, Some(theme::WARN));
    let mut busy = row.clone();
    busy.watches = (0..8)
        .map(|index| {
            tell(
                &format!("tell{index}"),
                vec![waits("merged", "merged", WatchTruth::NotYet)],
            )
        })
        .collect();
    let lines = plain(&notify_lines(&busy, &Times::new(), 200));
    assert_eq!(lines.len(), 7);
    assert_eq!(lines[6], "  +2 more · V shows all");
    // Narrow panes wrap under the words, not under the bell.
    let narrow = notify_lines(&row, &Times::new(), 30);
    assert!(narrow.iter().all(|line| line.width() <= 30), "{narrow:?}");
    let narrow = plain(&narrow);
    let hang = " ".repeat(bell.width() + 1);
    assert!(narrow.len() > 2);
    assert!(
        narrow[2].starts_with(&hang) && !narrow[2][hang.len()..].starts_with(' '),
        "{narrow:?}"
    );
}

#[test]
fn a_reason_every_condition_shares_is_said_once_per_pane() {
    let off = "automations are off (WT_AUTOMATIONS=off), so nothing evaluates it";
    let unread = |key: &str| WatchConditionView {
        reason: Some(off.into()),
        ..waits(key, key, WatchTruth::Unknown)
    };
    let mut first = step(OwedState::Waiting, "rebase");
    first.conditions = vec![unread("merged")];
    let mut second = step(OwedState::Waiting, "report");
    second.conditions = vec![unread("production")];
    let mut gated = gate("QA sign-off");
    gated.conditions = vec![unread("green")];
    let mut row = row();
    row.owes = vec![first, second, gated];
    row.watches = vec![WatchView {
        id: "tell55".into(),
        conditions: vec![unread("released")],
        actions: vec![WatchActionKind::Notify],
        ..Default::default()
    }];
    let text = plain(&owes_block(&row, &Times::new(), 200)).join("\n");
    assert_eq!(text.matches(off).count(), 1, "{text}");
    // Each condition is still listed, marked as unreadable.
    for key in ["merged", "production", "green", "released"] {
        assert!(text.contains(key), "{text}");
    }
    // A reason of its own is still given beside the condition it explains.
    let mut sealed = step(OwedState::Waiting, "rotate the key");
    sealed.conditions = vec![WatchConditionView {
        reason: Some("exited 2: vault sealed".into()),
        ..waits("check:vault=X", "check vault=X", WatchTruth::Unknown)
    }];
    row.owes.push(sealed);
    let text = plain(&owes_block(&row, &Times::new(), 200)).join("\n");
    assert_eq!(text.matches(off).count(), 1, "{text}");
    assert!(text.contains("vault sealed"), "{text}");
}
