use std::sync::Arc;

use super::*;
use crate::Board;
use crate::render::details::test_support::*;

#[test]
fn pr_line_guide_shrinks_to_its_glyph_then_drops_before_pr_facts() {
    let row = BoardRow {
        pr: Some(PrPresentation {
            number: Some(1234),
            state: Some("OPEN".into()),
            checks: CheckState::Pass,
            ..Default::default()
        }),
        guide: Some(GuideView {
            url: "https://guides.example/g".into(),
            current: Some(false),
        }),
        ..Default::default()
    };
    let policy = DisplayPolicy {
        guides: true,
        ..Default::default()
    };
    let text = |row: &BoardRow, policy: &DisplayPolicy, width| {
        pr_value(row, policy, width)
            .concat()
            .iter()
            .map(|span| span.content.to_string())
            .collect::<String>()
    };
    let book = glyphs::BOOK;
    let wide = text(&row, &policy, 80);
    assert!(wide.contains("#1234") && wide.ends_with(&format!("{book}  guide")));
    let narrow = text(&row, &policy, wide.width() - 2);
    assert!(narrow.contains("checks") && narrow.ends_with(&format!("{book}  ")));
    let tight = text(&row, &policy, narrow.width() - 4);
    assert!(tight.contains("checks") && !tight.contains(book));
    // Off, or shown in its own row, the PR line carries no guide.
    let off = DisplayPolicy::default();
    assert!(!text(&row, &off, 80).contains(book));
    let mut own_row = row.clone();
    own_row.detail_groups.push(PreparedDetailGroup {
        id: "guide".into(),
        ..Default::default()
    });
    assert!(!text(&own_row, &policy, 80).contains(book));
}

#[test]
fn a_pull_request_dropped_from_the_merge_queue_says_why_on_its_line() {
    let why = "removed from the merge queue: merge_conflict";
    let row = BoardRow {
        pr: Some(PrPresentation {
            number: Some(1234),
            state: Some("OPEN".into()),
            checks: CheckState::Pass,
            queue_removal: Some(why.into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let line = |row: &BoardRow, width| pr_value(row, &DisplayPolicy::default(), width).concat();
    let text = |row: &BoardRow, width| {
        line(row, width)
            .iter()
            .map(|span| span.content.to_string())
            .collect::<String>()
    };
    let wide = line(&row, 100);
    let said = wide
        .iter()
        .find(|span| span.content.contains(why))
        .expect("the reason is on the PR line");
    assert_eq!(said.style.fg, Some(theme::WARN));
    // A narrow pane keeps the fact and drops the reason.
    let narrow = text(&row, 30);
    assert!(
        narrow.contains("removed") && !narrow.contains("merge_conflict"),
        "{narrow}"
    );
    let mut queued = row.clone();
    queued.pr.as_mut().unwrap().queue_removal = None;
    assert!(!text(&queued, 100).contains("removed"));
}

#[test]
fn labels_are_right_aligned_in_one_column_with_shared_glyphs() {
    let lines = screen(row(), 70, 40);
    // Widest label "branch" plus one gap: values start at the same cell.
    let branch = find(
        &lines,
        &format!("branch {}  feature/eng-12 → main", glyphs::BRANCH),
    );
    let git = find(&lines, "   git ");
    // Every value's text starts past a glyph, the branch's too.
    assert_eq!(
        branch.find("feature/"),
        git.find("dirty"),
        "{branch}\n{git}"
    );
    let pr = find(&lines, "    pr ");
    let ai = find(&lines, "    ai ");
    let column = |line: &str, label: &str| line.find(label).unwrap() + label.len();
    let start = column(branch, "branch ");
    assert_eq!(column(git, "   git "), start);
    assert_eq!(column(pr, "    pr "), start);
    assert_eq!(column(ai, "    ai "), start);
    assert!(pr.contains(&format!("{}  #42", glyphs::PR_OPEN)), "{pr}");
    assert!(
        pr.contains(&format!("{}  checks: lint", glyphs::CHECK_FAIL)),
        "{pr}"
    );
    assert!(git.contains(&format!("{}  dirty", glyphs::PENCIL)), "{git}");
    assert!(git.contains("+10 −4 (2 files)"), "{git}");
    assert!(git.contains("(↑2) [↑3 ↓1]"), "{git}");
    assert!(ai.contains("primary: OpenCode · F12 to start"), "{ai}");
    assert!(find(&lines, "issue").contains("#ENG-12 · In Progress"));
}

#[test]
fn prose_blocks_are_body_gray_not_metadata_gray() {
    let mut prose = row();
    prose.details = vec!["A leftover detail line.".into()];
    prose.sessions = vec![SessionView {
        summary: Some("Session summary prose.".into()),
        ..Default::default()
    }];
    let model = Model {
        board: Arc::new(Board {
            rows: vec![prose],
            ..Default::default()
        }),
        ..Model::default()
    };
    let lines = row_lines(&model.board.rows[0], &model, 60);
    for needle in ["A leftover detail line.", "Session summary prose."] {
        let line = lines
            .iter()
            .find(|line| line.to_string() == needle)
            .unwrap_or_else(|| panic!("{needle} missing"));
        assert_eq!(line.style.fg, Some(theme::FG_MID), "{needle}");
    }
}

#[test]
fn narrow_panes_drop_low_priority_git_segments_first() {
    let lines = screen(row(), 34, 40);
    let git = find(&lines, "   git ");
    // The sticky verb survives; ages and the base counts go first.
    assert!(git.contains(&format!("{}  dirty", glyphs::PENCIL)), "{git}");
    assert!(!git.contains("committed"), "{git}");
    for line in &lines {
        assert_eq!(line.width(), 34);
    }
}

#[test]
fn content_starts_below_a_blank_row_and_the_title_is_regular_weight() {
    let mut plain = row();
    plain.work = None;
    for row in [row(), plain] {
        let lines = screen(row, 70, 40);
        assert!(lines[1].trim_matches(|c| c == '│' || c == ' ').is_empty());
        assert!(
            lines[2].contains("Fix the flaky login test"),
            "{}",
            lines[2]
        );
    }
    let title = title_lines("Fix it", None, 40);
    assert!(!title[0].style.add_modifier.contains(Modifier::BOLD));
    assert_eq!(title[0].style.fg, Some(theme::FG_BRIGHT));
}

#[test]
fn landed_rows_name_the_base_they_merged_into() {
    let mut landed = row();
    landed.git.landed_on = Some(crate::LandingKind::Base);
    landed.detail_groups[0] = group("branch", &["feature/eng-12", "origin/main"]);
    let lines = screen(landed, 90, 40);
    assert!(find(&lines, "   git ").contains("merged into origin/main"));
}

#[test]
fn an_empty_value_starts_where_a_value_after_a_glyph_does() {
    let row = BoardRow {
        issue_id: None,
        dev_status: Some("not running".into()),
        detail_groups: vec![group("issue", &[]), group("dev", &[])],
        ..row()
    };
    let shown = screen(row, 100, 30);
    let column = |needle: &str| {
        let line = shown.iter().find(|line| line.contains(needle)).unwrap();
        line[..line.find(needle).unwrap()].width()
    };
    assert_eq!(column("—"), column("not running"), "{shown:#?}");
}

/// A side of the git line with no counts is left out, not drawn empty.
#[test]
fn the_git_line_omits_a_sync_group_it_has_no_counts_for() {
    let text = |row: &BoardRow| Line::from(git_value(row, 200, 0)).to_string();
    assert!(text(&row()).ends_with("(↑2) [↑3 ↓1]"), "{}", text(&row()));
    let mut local = row();
    local.git.upstream = None;
    assert!(text(&local).ends_with("· [↑3 ↓1]"), "{}", text(&local));
    local.git.base_ahead = None;
    assert!(!text(&local).contains('—'), "{}", text(&local));
    assert!(!text(&local).ends_with("· "), "{}", text(&local));
}

/// Yellow and red mean needs-testing and needs-human on this board, so the
/// git line's counts never borrow them, and a zero count is left out.
#[test]
fn git_counts_are_body_text_and_a_zero_side_is_left_out() {
    let mut row = row();
    row.git.diff.as_mut().unwrap().removed = 0;
    row.git.behind = Some(10);
    let spans = git_value(&row, 200, 0);
    let text = Line::from(spans.clone()).to_string();
    assert!(text.contains("· +10 (2 files) ·"), "{text}");
    assert!(text.ends_with("(↑2 ↓10) [↑3 ↓1]"), "{text}");
    let counts: Vec<_> = spans
        .iter()
        .filter(|span| span.content.starts_with(['+', '−', '↑', '↓']))
        .collect();
    assert_eq!(counts.len(), 5, "{counts:?}");
    for span in counts {
        assert_eq!(span.style.fg, Some(theme::FG), "{span:?}");
    }
}

/// A new worktree's last commit is its base's, so it has not committed yet.
#[test]
fn a_row_with_nothing_ahead_of_its_base_says_no_commit_age() {
    let text = |row: &BoardRow| Line::from(git_value(row, 200, 60_000)).to_string();
    let mut fresh = row();
    fresh.git.last_commit_ms = Some(0);
    fresh.git.created_ms = Some(0);
    assert!(text(&fresh).contains("committed 1m"), "{}", text(&fresh));
    fresh.git.base_ahead = Some(0);
    let shown = text(&fresh);
    assert!(!shown.contains("committed"), "{shown}");
    assert!(shown.contains("created 1m"), "{shown}");
}
