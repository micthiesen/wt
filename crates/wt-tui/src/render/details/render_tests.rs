use std::sync::Arc;

use ratatui::{Terminal, backend::TestBackend};
use wt_core::{OwedState, VerifyStage};

use super::*;
use crate::render::details::test_support::*;
use crate::{Board, TitleSource};

#[test]
fn title_carries_its_source_and_the_border_names_the_slug() {
    let lines = screen(row(), 70, 40);
    assert!(lines[0].contains("eng-12-fix"), "{}", lines[0]);
    assert!(!find(&lines, "Fix the flaky login test").contains("(agent)"));
    // A worktree with an ID: the border names it bare, as the list does.
    let numbered = BoardRow {
        id: wt_core::WorktreeId::parse("B4"),
        ..row()
    };
    let marker = badges::marker(&numbered, &DisplayPolicy::default());
    let lines = screen(numbered, 70, 40);
    assert!(lines[0].contains("─ B4 eng-12-fix "), "{}", lines[0]);
    // The marker is on the list row beside it, not in the border.
    assert!(!lines[0].contains(marker.glyph), "{}", lines[0]);
}

/// With or without a status line under the title, one blank row sets
/// the facts apart.
#[test]
fn a_blank_row_comes_before_the_facts_with_or_without_a_status_line() {
    let mut bare = row();
    bare.work = None;
    for row in [row(), bare] {
        let lines = screen(row, 70, 40);
        let branch = lines
            .iter()
            .position(|line| line.contains("branch"))
            .unwrap_or_else(|| panic!("{}", lines.join("\n")));
        assert!(
            lines[branch - 1]
                .trim_matches(|ch| ch == '│' || ch == ' ')
                .is_empty(),
            "{}",
            lines.join("\n")
        );
        assert!(
            !lines[branch - 2]
                .trim_matches(|ch| ch == '│' || ch == ' ')
                .is_empty(),
            "{}",
            lines.join("\n")
        );
    }
}

#[test]
fn work_status_conflicts_and_comments_render_as_blocks() {
    let lines = screen(row(), 70, 40);
    assert!(
        find(&lines, "\u{f111} ready").contains(&format!("{}  low · 2h ago", glyphs::RISK_LOW))
    );
    assert!(find(&lines, "│ Lead sentence.").starts_with("│ │ Lead"));
    assert!(find(&lines, "OPS").contains("OPS     none"));
    assert!(find(&lines, "Won't rebase cleanly onto main").contains("1 conflicting file"));
    assert!(find(&lines, "src/login.rs").contains("   src/login.rs"));
    assert!(find(&lines, "@reviewer").contains("@reviewer · 3h ago"));
    find(&lines, "+2 unresolved threads");
    // A count GitHub cut short is a lower bound.
    let mut more = row();
    more.pr.as_mut().unwrap().unresolved_threads_more = true;
    find(&screen(more, 70, 40), "+2 or more unresolved threads");
}

#[test]
fn scroll_is_clamped_to_the_content() {
    let mut model = Model {
        board: Arc::new(Board {
            rows: vec![row()],
            ..Default::default()
        }),
        selected: Some(0),
        details_scroll: 500,
        ..Model::default()
    };
    model.rebuild_items();
    model.selected = Some(0);
    let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();
    terminal
        .draw(|frame| render(frame, &mut model, frame.area()))
        .unwrap();
    assert!(model.details_scroll > 0 && model.details_scroll < 500);
}

#[test]
fn the_pane_reads_the_same_at_every_width_and_scrolls_to_its_end() {
    for width in [200u16, 120, 90] {
        let lines = screen(owing_row(), width, 60);
        let at = |needle: &str| {
            lines
                .iter()
                .position(|line| line.contains(needle))
                .unwrap_or_else(|| panic!("{needle:?} missing from:\n{}", lines.join("\n")))
        };
        // The banner and its note, the facts, one blank line, then all
        // of what is owed and what the person is told.
        let order = [
            at("Fix the flaky login test"),
            at(&format!(
                "\u{f468} blocked · ready · {}  low · 2h ago · owes 6",
                glyphs::RISK_LOW
            )),
            at("REVERT"),
            at(&format!("branch {}  feature/eng-12", glyphs::BRANCH)),
            at("   git "),
            at("\u{f111} since 11:36"),
            at("\u{f10c} staging"),
            at("3. the Worker log shows one sweep"),
            at("\u{f10c} production"),
            at("\u{f10c} 17:00"),
            at("\u{f10c} merged"),
            at("\u{f468} before merge"),
            at("clears when"),
            at("tells you when"),
            at("Won't rebase cleanly"),
        ];
        assert!(order.is_sorted(), "{order:?}\n{}", lines.join("\n"));
        assert_eq!(at("   git ") + 2, at("\u{f111} since 11:36"));
        let blank = |line: &str| line.trim_matches(|c| c == '│' || c == ' ').is_empty();
        assert!(blank(&lines[at("   git ") + 1]));
        // Right-hand details end one cell inside the border.
        for detail in ["wt done 93co6q", "3 steps", "in 2h10m", "before release"] {
            let line = find(&lines, detail);
            assert!(
                line.trim_end_matches('│').ends_with(&format!("{detail} ")),
                "{line}"
            );
        }
        let said = lines.join("\n");
        assert!(!said.contains("/very/long/path"), "{said}");
        assert!(!said.contains("(agent)") && !said.contains("V shows"));
    }
    // Scrolled as far as it goes, a short pane ends on the last line.
    let mut model = Model {
        board: Arc::new(Board {
            rows: vec![owing_row()],
            ..Default::default()
        }),
        selected: Some(0),
        details_scroll: u16::MAX,
        ..Model::default()
    };
    model.rebuild_items();
    model.selected = Some(0);
    let mut terminal = Terminal::new(TestBackend::new(90, 14)).unwrap();
    terminal
        .draw(|frame| render(frame, &mut model, frame.area()))
        .unwrap();
    let buffer = terminal.backend().buffer();
    let last: String = (0..90).map(|x| buffer[(x, 12)].symbol()).collect();
    assert!(last.contains("+2 unresolved threads"), "{last}");
}

#[test]
fn the_title_sits_one_row_below_the_border_however_it_wraps() {
    let long = "Sweep chat topics on the Worker crons and drain the queue after every run so nothing is left behind";
    let blank = |line: &str| {
        line.trim_matches(|c| c == '│' || c == '┃' || c == ' ')
            .is_empty()
    };
    for (title, source) in [
        ("Fix the flaky login test", TitleSource::Agent),
        (long, TitleSource::Agent),
        (long, TitleSource::User),
    ] {
        // Content that fits, and content that overflows the pane.
        for height in [60, 12] {
            let mut row = owing_row();
            row.title = title.into();
            row.title_source = source;
            let lines = screen(row, 60, height);
            assert!(blank(&lines[1]), "{}", lines.join("\n"));
            assert!(lines[2].contains(&title[..20]), "{}", lines.join("\n"));
            assert!(!lines.join("\n").contains("(agent)"));
        }
    }
    // Only a person's title says whose it is.
    let mut named = row();
    named.title_source = TitleSource::User;
    let lines = screen(named, 70, 40);
    assert!(find(&lines, "Fix the flaky login test").contains("(user)"));
    // A pane too short to spare a row spends them all on content.
    let lines = screen(row(), 70, 5);
    assert!(
        lines[1].contains("Fix the flaky login test"),
        "{}",
        lines[1]
    );
}

#[test]
fn the_pane_orders_header_note_facts_then_what_is_owed() {
    let mut waiting = row();
    waiting.owes = vec![check(
        VerifyStage::Staging,
        OwedState::Waiting,
        "Look. STEPS: 1. open /health",
    )];
    waiting.watches = vec![WatchView {
        id: "tell44".into(),
        by: "human".into(),
        conditions: vec![waits("merged", "merged", WatchTruth::NotYet)],
        actions: vec![WatchActionKind::Notify],
        ..Default::default()
    }];
    let lines = screen(waiting, 70, 40);
    let at = |needle: &str| {
        lines
            .iter()
            .position(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} missing from:\n{}", lines.join("\n")))
    };
    let order = [
        at(&format!(
            "\u{f111} ready · {}  low · 2h ago · owes 1",
            glyphs::RISK_LOW
        )),
        at("REVERT"),
        at("feature/eng-12"),
        at("\u{f10c} staging"),
        at("1. open /health"),
        at("tells you when"),
    ];
    assert!(order.is_sorted(), "{order:?}\n{}", lines.join("\n"));
    // A row with no saved status still shows what it waits for.
    let mut bare = row();
    bare.work = None;
    bare.watches = vec![WatchView {
        actions: vec![WatchActionKind::Notify],
        conditions: vec![waits("ready", "ready", WatchTruth::NotYet)],
        ..Default::default()
    }];
    let lines = screen(bare, 70, 40);
    assert!(find(&lines, "tells you when").contains("ready"));
}

/// The cells each link covers, by URL, in screen order.
fn drawn_links(row: BoardRow, width: u16, scroll: u16) -> Vec<(String, String)> {
    let mut model = Model {
        board: Arc::new(Board {
            rows: vec![row],
            ..Default::default()
        }),
        selected: Some(0),
        details_scroll: scroll,
        ..Model::default()
    };
    model.rebuild_items();
    model.selected = Some(0);
    let mut terminal = Terminal::new(TestBackend::new(width, 40)).unwrap();
    terminal
        .draw(|frame| render(frame, &mut model, frame.area()))
        .unwrap();
    let buffer = terminal.backend().buffer();
    model
        .hyperlinks
        .iter()
        .map(|link| {
            let text = (link.area.left()..link.area.right())
                .map(|x| buffer[(x, link.area.y)].symbol().to_owned())
                .collect();
            (link.url.clone(), text)
        })
        .collect()
}

#[test]
fn a_web_address_wrapped_across_rows_links_every_row_to_the_whole_address() {
    let url = "https://github.com/example/repository/pull/4242/files";
    let mut row = row();
    if let Some(record) = row.work.as_mut().and_then(|work| work.record.as_mut()) {
        record.note = Some(format!("See {url}. OPS: none"));
    }
    let links = drawn_links(row.clone(), 40, 0);
    assert!(links.len() > 1, "the address wraps: {links:?}");
    assert!(links.iter().all(|(target, _)| target == url), "{links:?}");
    let shown: String = links.iter().map(|(_, text)| text.as_str()).collect();
    assert_eq!(shown, url, "every drawn part is linked, the period is not");
    // A pane wide enough for it links it once.
    assert_eq!(drawn_links(row, 120, 0), [(url.to_owned(), url.to_owned())]);
}

#[test]
fn a_wrapped_address_scrolled_half_away_still_opens_whole() {
    let style = link_style();
    let lines = vec![
        Line::from(vec![
            Span::raw("│ see "),
            Span::styled("https://exa", style),
        ]),
        Line::from(vec![
            Span::raw("│ "),
            Span::styled("mple.com/a", style),
            Span::raw(", and "),
            Span::styled("change guide", style),
        ]),
    ];
    let links = link_areas(&lines, 1, Rect::new(10, 5, 30, 4));
    assert_eq!(
        links,
        [super::super::Hyperlink {
            area: Rect::new(12, 5, 10, 1),
            url: "https://example.com/a".into(),
        }],
        "underlined text that is no address is not a link"
    );
}
