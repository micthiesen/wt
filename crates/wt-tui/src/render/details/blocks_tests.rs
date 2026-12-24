use super::*;
use crate::render::details::test_support::*;

#[test]
fn a_row_holding_another_pr_says_so_in_warn_colour() {
    let mut holding = row();
    assert!(other_prs_block(&holding, 80).is_empty());
    holding.other_prs = vec![
        crate::OtherPrView {
            branch: "michael/retire-x".into(),
            number: Some(12),
            state: wt_core::OtherPrState::Open,
            draft: true,
        },
        crate::OtherPrView {
            branch: "michael/landed".into(),
            number: Some(9),
            state: wt_core::OtherPrState::Merged,
            draft: false,
        },
        crate::OtherPrView {
            branch: "michael/pushed".into(),
            ..crate::OtherPrView::default()
        },
    ];
    let block = other_prs_block(&holding, 200);
    assert_eq!(block.len(), 1);
    let text = block[0].to_string();
    assert!(
        text.ends_with(
            "Holds more than one PR: also draft #12 on michael/retire-x, michael/pushed (PR unknown)"
        ),
        "{text}"
    );
    assert_eq!(block[0].style.fg, Some(theme::WARN));
    find(&screen(holding, 120, 40), "Holds more than one PR");
}

#[test]
fn conflict_files_keep_their_name_and_headers_wrap_past_the_glyph() {
    let mut clashing = row();
    clashing.git.base_conflicts = Some(vec![
        "crates/app/src/features/authentication/login_form.rs".into(),
    ]);
    let policy = DisplayPolicy::default();
    let text = |lines: Vec<Line<'static>>| -> Vec<String> {
        lines.iter().map(ToString::to_string).collect()
    };
    let block = text(rebase_block(&clashing, &policy, 30));
    assert!(block.iter().all(|line| line.width() <= 30), "{block:?}");
    let file = block.last().unwrap();
    assert!(
        file.starts_with("   …") && file.ends_with("login_form.rs"),
        "{file}"
    );
    // The count is the tail of the header: wrapped, never cut.
    assert!(block.len() > 2, "{block:?}");
    assert!(block[0].starts_with(&format!("{}  Won't", glyphs::CONFLICT)));
    let header = &block[..block.len() - 1];
    assert!(header.join(" ").contains("1 conflicting file"), "{block:?}");
    for line in &header[1..] {
        assert!(
            line.starts_with("   ") && !line.starts_with("    "),
            "{line:?}"
        );
    }

    let mut rebasing = row();
    rebasing.git.base_conflicts = None;
    rebasing.git.rebasing = true;
    rebasing.git.conflict_files = vec!["src/a.rs".into()];
    let block = text(rebase_block(&rebasing, &policy, 30));
    assert!(block[0].contains("  Mid-rebase:"), "{block:?}");
    assert!(block[1].starts_with("   ") && !block[1].starts_with("    "));
    assert_eq!(block.last().unwrap(), "   src/a.rs");
}

/// Every worktree it conflicts with is named with its ID, whole, and its
/// files are counted past the ones listed.
#[test]
fn a_row_names_the_worktrees_it_will_conflict_with() {
    let mut row = row();
    row.git.base_conflicts = Some(Vec::new());
    assert!(pair_conflicts_block(&row, 40).is_empty());
    row.pair_conflicts = vec![
        crate::PairConflictView {
            slug: "eng-40-session-refresh".into(),
            id: wt_core::WorktreeId::parse("B4"),
            files: (0..5).map(|at| format!("src/{at}.rs")).collect(),
            file_count: 31,
        },
        crate::PairConflictView {
            slug: "eng-41-import".into(),
            id: wt_core::WorktreeId::parse("C7"),
            files: vec!["src/import.rs".into()],
            file_count: 1,
        },
    ];
    let block = pair_conflicts_block(&row, 80);
    let text = block.iter().map(ToString::to_string).collect::<Vec<_>>();
    assert_eq!(
        text,
        [
            &format!(
                "{}  Will conflict with B4 eng-40-session-refresh once either merges · 31 files",
                glyphs::CONFLICT
            ),
            "   src/0.rs",
            "   src/1.rs",
            "   +29 more",
            &format!(
                "{}  Will conflict with C7 eng-41-import once either merges · 1 file",
                glyphs::CONFLICT
            ),
            "   src/import.rs",
        ]
    );
    assert_eq!(block[0].style.fg, Some(theme::WARN));
    row.pair_conflicts.truncate(1);
    let alone = pair_conflicts_block(&row, 80);
    assert_eq!(alone.last().unwrap().to_string(), "   +27 more");
    find(&screen(row, 120, 40), "Will conflict with B4");
}
