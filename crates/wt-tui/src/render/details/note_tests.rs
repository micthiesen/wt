use super::*;
use crate::render::details::test_support::*;

#[test]
fn note_sections_and_verify_steps_parse() {
    let sections = split_note_sections("Ships it. OPS: none REVERT: no: migration IF WRONG: 500s");
    assert_eq!(
        sections,
        [
            (None, "Ships it.".to_owned()),
            (Some("OPS"), "none".to_owned()),
            (Some("REVERT"), "no: migration".to_owned()),
            (Some("IF WRONG"), "500s".to_owned()),
        ]
    );
    // What a worktree owes is tracked in its list: the phased labels of
    // older notes are prose, and only "OPS: none" still stands apart.
    let phased = split_note_sections(
        "Ships it.\nOPS BEFORE MERGE: rotate key\nOPS: run the backfill\nREVERT: safe",
    );
    assert_eq!(
        phased,
        [
            (
                None,
                "Ships it.\nOPS BEFORE MERGE: rotate key\nOPS: run the backfill".to_owned()
            ),
            (Some("REVERT"), "safe".to_owned()),
        ]
    );
    let rendered: Vec<String> = note_lines("Ships it. OPS: none REVERT: safe", theme::OK, 40)
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        rendered,
        ["│ Ships it.", "│ OPS     none", "│ REVERT  safe"]
    );
    let narrow = note_lines("UNTESTED: the rotation of the key", theme::OK, 12);
    assert!(narrow.iter().all(|line| line.width() <= 12), "{narrow:?}");
    let (preamble, steps) = parse_verify_steps(
        "Check prod after deploy. STEPS: 1. open /health 2. expect 200 within 30s",
    );
    assert_eq!(preamble, "Check prod after deploy.");
    assert_eq!(steps, ["open /health", "expect 200 within 30s"]);
    // A step ending in the next step's number does not start it early.
    let (_, steps) = parse_verify_steps(
        "STEPS: 1. open two tabs 2. expect fewer than 3. 3. switch tabs 4. done",
    );
    assert_eq!(
        steps,
        [
            "open two tabs",
            "expect fewer than 3.",
            "switch tabs",
            "done"
        ]
    );
    let escalation = split_note_sections(
        "ASK:       rotate the secret\nRECOMMEND: rotate it now\nWHY:       it leaked",
    );
    assert_eq!(
        escalation,
        [
            (Some("ASK"), "rotate the secret".to_owned()),
            (Some("RECOMMEND"), "rotate it now".to_owned()),
            (Some("WHY"), "it leaked".to_owned()),
        ]
    );
    let asked = note_lines("ASK: rotate the secret WHY: it leaked", theme::ERR, 40);
    assert_eq!(
        plain(&asked),
        ["│ ASK  rotate the secret", "│ WHY  it leaked"]
    );
    assert_eq!(color_of(&asked, "ASK"), Some(theme::ERR));
    assert_eq!(truncate_start("/a/b/worktree", 8), "…orktree");
}
