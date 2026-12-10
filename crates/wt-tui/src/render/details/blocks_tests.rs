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
