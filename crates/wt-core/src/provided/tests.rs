use std::collections::BTreeSet;

use super::*;
use crate::{
    Landing, OwedItem, OwedState, owed_hazards, owed_items, owes_anything, watch::LocalClock,
};

/// 2026-11-24 12:00:00 UTC.
const NOON: i64 = 1_795_521_600_000;
const BORN: &str = "2026-11-01T00:00:00Z";
const UTC: LocalClock = LocalClock {
    now_ms: NOON,
    utc_offset_minutes: 0,
};

fn answer(json: &str) -> ProviderAnswer {
    parse_answer(json).unwrap_or_else(|error| panic!("{error}"))
}

fn asked(prs: &[u64]) -> BTreeSet<u64> {
    prs.iter().copied().collect()
}

/// A mirror whose worktree "one" landed each of the pull requests ten minutes ago.
fn tracking(prs: &[u64]) -> Provided {
    let mut mirror = Provided {
        source: "relay".into(),
        ..Provided::default()
    };
    for pr in prs {
        assert!(mirror.track("one", Some(BORN), *pr, NOON - 600_000));
    }
    mirror
}

fn items(mirror: &Provided, now_ms: i64) -> Vec<OwedItem> {
    owed_items(
        None,
        &Landing::NONE,
        &[],
        &[],
        &row_provided(mirror, "one", Some(BORN)),
        now_ms,
    )
}

fn owes(mirror: &Provided, now_ms: i64) -> bool {
    owes_anything(
        None,
        &[],
        &[],
        &row_provided(mirror, "one", Some(BORN)),
        now_ms,
    )
}

fn standing(item: &OwedItem) -> ProvidedStanding {
    item.provided.as_ref().expect("a provider's item").standing
}

const ONE_AGENT_CHECK: &str = r#"{"source":"relay","prs":[{"pr":7,"stage":"staging","title":"Add a thing","checks":[
    {"id":"deploy-config","what":"Confirm the new variable is set","holds":true,
     "pass":"relay pass 7 deploy-config","fail":"relay fail 7 deploy-config","fix":"relay fixed-by 7 <fix>"}]}]}"#;

#[test]
fn an_answer_is_read_whole_or_not_at_all() {
    let read = answer(ONE_AGENT_CHECK);
    assert!(!read.lists_open);
    assert_eq!(read.prs[0].stage, ProvidedStage::Staging);
    assert_eq!(read.prs[0].checks[0].by, ProvidedBy::Agent);
    assert_eq!(read.prs[0].checks[0].state, ProvidedState::Open);

    for (bad, why) in [
        ("", "nothing printed"),
        ("[]", "not an object"),
        (r#"{"open":[]}"#, "no prs"),
        (r#"{"prs":[{"pr":0}]}"#, "no number"),
        (r#"{"prs":[{"pr":7,"stage":"canary"}]}"#, "an unknown stage"),
        (
            r#"{"prs":[{"pr":7,"checks":[{"id":"a","what":"x","state":"skipped"}]}]}"#,
            "an unknown state",
        ),
        (
            r#"{"prs":[{"pr":7,"checks":[{"id":"a","what":"x","by":"robot"}]}]}"#,
            "an unknown doer",
        ),
        (
            r#"{"prs":[{"pr":7,"checks":[{"id":"a","what":"x"},{"id":"a","what":"y"}]}]}"#,
            "two checks with one id",
        ),
        (
            r#"{"prs":[{"pr":7,"checks":[{"id":"a b","what":"x"}]}]}"#,
            "an id with a space",
        ),
        // One good pull request beside a bad one: nothing is taken.
        (
            r#"{"prs":[{"pr":7,"checks":[{"id":"a","what":"x"}]},{"pr":8,"stage":"nowhere"}]}"#,
            "half an answer",
        ),
    ] {
        assert!(parse_answer(bad).is_err(), "{why} was read as an answer");
    }
}

#[test]
fn an_answer_cannot_carry_terminal_controls_or_unbounded_text() {
    let long = "x".repeat(20_000);
    let read = answer(&format!(
        r#"{{"source":"re\u001b[31mlay","prs":[{{"pr":7,"title":"a\u0007b","checks":[
            {{"id":"a","what":"{long}","pass":"run\u001b]0;x\u0007 it"}}]}}]}}"#
    ));
    assert!(!read.prs[0].title.as_ref().unwrap().contains('\x07'));
    let check = &read.prs[0].checks[0];
    assert!(check.what.chars().count() <= 4000);
    assert!(!check.pass.as_ref().unwrap().contains('\x1b'));
}

#[test]
fn a_merge_the_provider_has_not_listed_holds_the_worktree() {
    // Landed, never answered for: one waiting item, so the one cleanup
    // predicate holds the worktree before its checks exist.
    let mut mirror = tracking(&[7]);
    let listed = items(&mirror, NOON);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].state, OwedState::Waiting);
    assert_eq!(standing(&listed[0]), ProvidedStanding::Unlisted);
    assert_eq!(listed[0].when_words(UTC), "not listed by relay yet");
    assert!(owes(&mirror, NOON));
    assert_eq!(mirror.asked(NOON), [7]);

    // "Not known" is not "nothing owed" either, until an hour after the
    // merge: the provider lists a pull request some minutes after it lands.
    mirror.apply(
        &answer(r#"{"prs":[{"pr":7,"tracked":false}]}"#),
        &asked(&[7]),
        NOON,
    );
    assert!(owes(&mirror, NOON));
    assert_eq!(mirror.asked(NOON), [7], "it is asked about again");
    let later = NOON + UNLISTED_HOLD_MS;
    assert!(!owes(&mirror, later));
    assert!(items(&mirror, later).is_empty());
    assert!(mirror.asked(later).is_empty());
}

#[test]
fn a_check_follows_the_provider_from_merge_to_closed() {
    let mut mirror = tracking(&[7]);
    // Merged, not on staging yet: waiting, and already holding the release.
    mirror.apply(
        &answer(&ONE_AGENT_CHECK.replace(r#""stage":"staging""#, r#""stage":"pending""#)),
        &asked(&[7]),
        NOON,
    );
    let waiting = items(&mirror, NOON);
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].state, OwedState::Waiting);
    assert_eq!(standing(&waiting[0]), ProvidedStanding::AwaitingDeploy);
    assert!(waiting[0].before_release);
    assert!(waiting[0].provided.as_ref().unwrap().commands().is_empty());

    // On staging: due, with the commands that record it.
    let changes = mirror.apply(&answer(ONE_AGENT_CHECK), &asked(&[7]), NOON + 1);
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].was, Some(ProvidedStanding::AwaitingDeploy));
    assert_eq!(changes[0].now, ProvidedStanding::Due);
    let due = items(&mirror, NOON + 1);
    assert_eq!(due[0].state, OwedState::Due);
    assert_eq!(due[0].due_at_ms, Some(NOON + 1));
    assert_eq!(due[0].done_target(), None, "wt done does not close it");
    let provided = due[0].provided.as_ref().unwrap();
    assert_eq!(provided.label(), "relay #7 deploy-config");
    assert_eq!(
        provided.commands(),
        [
            ("pass", "relay pass 7 deploy-config"),
            ("fail", "relay fail 7 deploy-config")
        ]
    );

    // Closed in the provider: gone from the list at the next read, and
    // nothing holds the worktree.
    let done = ONE_AGENT_CHECK.replace(
        r#""holds":true,"#,
        r#""holds":true,"state":"done","evidence":"saw it set","recorded_by":"ada","#,
    );
    let changes = mirror.apply(&answer(&done), &asked(&[7]), NOON + 2);
    assert_eq!(changes[0].now, ProvidedStanding::Closed);
    assert!(items(&mirror, NOON + 2).is_empty());
    assert!(!owes(&mirror, NOON + 2));
    assert!(
        mirror.asked(NOON + 2).is_empty(),
        "a settled one is not asked about"
    );
}

#[test]
fn a_failed_read_leaves_what_was_owed() {
    let mut mirror = tracking(&[7]);
    mirror.apply(&answer(ONE_AGENT_CHECK), &asked(&[7]), NOON);
    // A read fails by never reaching apply: the store only notes since
    // when. Everything said before stands, marked as last known.
    mirror.failed_since_ms = Some(NOON + 60_000);
    mirror.error = Some("timed out".into());
    assert!(owes(&mirror, NOON + 120_000));
    let listed = items(&mirror, NOON + 120_000);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].state, OwedState::Due);
    assert!(
        listed[0]
            .when_words(UTC)
            .starts_with("due in staging; relay unreachable, last read "),
        "{}",
        listed[0].when_words(UTC)
    );
    // The removal hazard names the check the same way throughout.
    assert_eq!(
        owed_hazards(
            None,
            &[],
            &[],
            &row_provided(&mirror, "one", Some(BORN)),
            UTC
        ),
        ["still owes: check: Confirm the new variable is set (relay #7 deploy-config)"]
    );
    // The next good read clears the mark.
    mirror.apply(&answer(ONE_AGENT_CHECK), &asked(&[7]), NOON + 180_000);
    assert_eq!(mirror.stale_since_ms(), None);
}

#[test]
fn a_pull_request_missing_from_an_answer_keeps_its_checks() {
    let mut mirror = tracking(&[7]);
    mirror.apply(&answer(ONE_AGENT_CHECK), &asked(&[7]), NOON);
    let changes = mirror.apply(&answer(r#"{"prs":[]}"#), &asked(&[7]), NOON + 1);
    assert!(changes.is_empty());
    assert_eq!(items(&mirror, NOON + 1).len(), 1);
}

#[test]
fn a_broken_check_is_not_due_again_until_its_fix_is_deployed() {
    let broken = |extra: &str| {
        format!(
            r#"{{"prs":[{{"pr":7,"stage":"staging","checks":[{{"id":"a","what":"Open the page","holds":true,
            "state":"broken","evidence":"it 500s","pass":"relay pass 7 a","fail":"relay fail 7 a","fix":"relay fixed-by 7 <fix>"{extra}}}]}}]}}"#
        )
    };
    let mut mirror = tracking(&[7]);
    // Broken with no fix: due, as a fix to make. No way to pass it.
    mirror.apply(&answer(&broken("")), &asked(&[7]), NOON);
    let item = &items(&mirror, NOON)[0];
    assert_eq!(item.state, OwedState::Due);
    assert_eq!(standing(item), ProvidedStanding::Broken);
    let provided = item.provided.as_ref().unwrap();
    assert_eq!(provided.commands(), [("fix", "relay fixed-by 7 <fix>")]);
    assert_eq!(provided.note.as_deref(), Some("it 500s"));
    assert_eq!(standing(item).round().as_deref(), Some("broken"));

    // A fix is linked and not deployed: waiting, still holding the release
    // and the worktree, and nothing can be recorded.
    mirror.apply(&answer(&broken(r#","fix_pr":9"#)), &asked(&[7]), NOON + 1);
    let item = &items(&mirror, NOON + 1)[0];
    assert_eq!(item.state, OwedState::Waiting);
    assert_eq!(standing(item), ProvidedStanding::AwaitingFix(9));
    assert!(item.before_release);
    assert!(item.provided.as_ref().unwrap().commands().is_empty());
    assert_eq!(standing(item).round(), None);
    assert!(owes(&mirror, NOON + 1));
    assert_eq!(
        item.when_words(UTC),
        "broken, awaiting the deploy of fix #9"
    );

    // The fix is deployed: due again, as a new round, so it is prompted for.
    mirror.apply(
        &answer(&broken(r#","fix_pr":9,"fix_deployed":true"#)),
        &asked(&[7]),
        NOON + 2,
    );
    let item = &items(&mirror, NOON + 2)[0];
    assert_eq!(item.state, OwedState::Due);
    assert_eq!(standing(item).round().as_deref(), Some("recheck-9"));
    assert_eq!(
        item.provided.as_ref().unwrap().commands(),
        [("pass", "relay pass 7 a"), ("fail", "relay fail 7 a")]
    );
}

#[test]
fn an_automatic_check_holds_and_asks_nobody() {
    let mut mirror = tracking(&[7]);
    mirror.apply(
        &answer(
            r#"{"prs":[{"pr":7,"stage":"staging","checks":[{"id":"calls","what":"Call test","by":"automatic","holds":true}]}]}"#,
        ),
        &asked(&[7]),
        NOON,
    );
    let item = &items(&mirror, NOON)[0];
    assert_eq!(item.state, OwedState::Waiting);
    assert_eq!(item.when_words(UTC), "runs by itself");
    assert_eq!(standing(item).round(), None);
    assert!(owes(&mirror, NOON));
}

#[test]
fn a_person_check_says_so() {
    let mut mirror = tracking(&[7]);
    mirror.apply(
        &answer(
            r#"{"prs":[{"pr":7,"stage":"staging","checks":[{"id":"look","what":"Look at it","by":"person"}]}]}"#,
        ),
        &asked(&[7]),
        NOON,
    );
    let item = &items(&mirror, NOON)[0];
    assert_eq!(item.when_words(UTC), "due in staging, needs a person");
    assert_eq!(
        item.provided.as_ref().unwrap().brief().as_deref(),
        Some("needs a person")
    );
}

#[test]
fn two_pull_requests_of_one_worktree_are_both_listed() {
    let mut mirror = tracking(&[7, 8]);
    mirror.apply(
        &answer(
            r#"{"prs":[
            {"pr":7,"stage":"production","checks":[{"id":"a","what":"First"}]},
            {"pr":8,"stage":"pending","checks":[{"id":"a","what":"Second"},{"id":"b","what":"Third","state":"waived"}]}]}"#,
        ),
        &asked(&[7, 8]),
        NOON,
    );
    let listed = items(&mirror, NOON);
    let named: Vec<_> = listed
        .iter()
        .map(|item| (item.provided.as_ref().unwrap().label(), item.state))
        .collect();
    assert_eq!(
        named,
        [
            ("relay #7 a".to_owned(), OwedState::Due),
            ("relay #8 a".to_owned(), OwedState::Waiting)
        ]
    );
    assert_eq!(listed[0].stage, Some(crate::VerifyStage::Production));
    // Another worktree's part of the mirror is not this one's.
    assert!(row_provided(&mirror, "two", Some(BORN)).prs.is_empty());
    assert!(
        row_provided(&mirror, "one", Some("another life"))
            .prs
            .is_empty()
    );
}

#[test]
fn a_check_added_later_reaches_a_settled_pull_request() {
    let mut mirror = tracking(&[7]);
    mirror.apply(
        &answer(
            r#"{"prs":[{"pr":7,"stage":"production","checks":[{"id":"a","what":"First","state":"done"}]}],"open":[]}"#,
        ),
        &asked(&[7]),
        NOON,
    );
    assert!(!owes(&mirror, NOON));
    assert!(mirror.asked(NOON).is_empty());
    // Not asked about by number any more; the provider's list of what is
    // open names it, with the new check alone.
    let changes = mirror.apply(
        &answer(
            r#"{"prs":[],"open":[{"pr":7,"stage":"production","checks":[{"id":"reported","what":"It broke","state":"broken"}]}]}"#,
        ),
        &asked(&[]),
        NOON + 1,
    );
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].slug, "one");
    let listed = items(&mirror, NOON + 1);
    assert_eq!(listed.len(), 1);
    assert_eq!(standing(&listed[0]), ProvidedStanding::Broken);
    assert_eq!(
        mirror.get(7).unwrap().checks.len(),
        2,
        "the closed one stays"
    );
    assert_eq!(mirror.asked(NOON + 1), [7]);
}

#[test]
fn open_checks_with_no_worktree_are_kept_only_for_the_users_own() {
    let mut mirror = tracking(&[7]);
    let open = r#"{"prs":[],"open":[
        {"pr":20,"stage":"staging","mine":true,"title":"Mine","checks":[{"id":"a","what":"Do it"}]},
        {"pr":21,"stage":"staging","mine":false,"checks":[{"id":"a","what":"Theirs"}]}]}"#;
    mirror.apply(&answer(open), &asked(&[]), NOON);
    let unowned_prs: Vec<u64> = unowned(&mirror).iter().map(|entry| entry.pr).collect();
    assert_eq!(unowned_prs, [20]);
    // It is nobody's to be woken for, and holds no worktree.
    assert!(mirror.asked(NOON).iter().all(|pr| *pr != 20));
    assert!(
        row_provided(&mirror, "one", Some(BORN))
            .prs
            .iter()
            .all(|entry| entry.pr != 20)
    );
    // Closed there: the list drops it, and so does the mirror.
    mirror.apply(&answer(r#"{"prs":[],"open":[]}"#), &asked(&[]), NOON + 1);
    assert!(unowned(&mirror).is_empty());
    assert!(
        mirror.get(7).is_some(),
        "a worktree's own entry is not dropped by the list"
    );
    // A provider that gives no list says nothing about them.
    mirror.apply(&answer(open), &asked(&[]), NOON + 2);
    mirror.apply(&answer(r#"{"prs":[]}"#), &asked(&[]), NOON + 3);
    assert_eq!(unowned(&mirror).len(), 1);
}

#[test]
fn a_removed_worktrees_open_checks_stay_as_unowned() {
    let mut mirror = tracking(&[7, 8]);
    mirror.apply(
        &answer(
            r#"{"prs":[{"pr":7,"stage":"staging","checks":[{"id":"a","what":"First"}]},
                       {"pr":8,"stage":"staging","checks":[{"id":"a","what":"Second","state":"done"}]}]}"#,
        ),
        &asked(&[7, 8]),
        NOON,
    );
    assert!(mirror.prune(|_, _| false));
    assert_eq!(mirror.prs.len(), 1, "the settled one is forgotten");
    assert_eq!(unowned(&mirror)[0].pr, 7);
    // This provider gives no list of open checks, so it goes on being
    // asked about by number.
    assert_eq!(mirror.asked(NOON), [7]);
    // A new worktree of the same name is not handed the old one's checks.
    assert!(row_provided(&mirror, "one", Some(BORN)).prs.is_empty());
}

#[test]
fn the_worktrees_own_steps_become_the_text_of_the_described_check() {
    let mut mirror = tracking(&[7]);
    assert_eq!(
        mirror.adopt(7, "1. open /login\n2. sign in"),
        None,
        "not listed yet"
    );
    mirror.apply(
        &answer(
            r#"{"prs":[{"pr":7,"stage":"staging","checks":[
            {"id":"paths","what":"A rule's check"},
            {"id":"described","what":"open /login","from_description":true}]}]}"#,
        ),
        &asked(&[7]),
        NOON,
    );
    assert_eq!(
        mirror.adopt(7, "1. open /login\n2. sign in").as_deref(),
        Some("described")
    );
    let listed = items(&mirror, NOON);
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[1].what, "1. open /login\n2. sign in");
    // The steps survive the next read, which knows nothing of them.
    mirror.apply(
        &answer(
            r#"{"prs":[{"pr":7,"stage":"staging","checks":[
            {"id":"described","what":"open /login","from_description":true}]}]}"#,
        ),
        &asked(&[7]),
        NOON + 1,
    );
    assert_eq!(
        items(&mirror, NOON + 1)[0].what,
        "1. open /login\n2. sign in"
    );
    // A provider with no described check takes nothing over.
    let mut other = tracking(&[9]);
    other.apply(
        &answer(r#"{"prs":[{"pr":9,"stage":"staging","checks":[{"id":"paths","what":"x"}]}]}"#),
        &asked(&[9]),
        NOON,
    );
    assert_eq!(other.adopt(9, "steps"), None);
}

#[test]
fn the_mirror_round_trips_through_the_state() {
    let mut mirror = tracking(&[7]);
    mirror.apply(&answer(ONE_AGENT_CHECK), &asked(&[7]), NOON);
    let state = serde_json::json!({ PROVIDED: mirror });
    assert_eq!(Provided::read(&state), mirror);
    assert_eq!(Provided::read(&serde_json::json!({})), Provided::default());
    assert_eq!(
        Provided::read(&serde_json::json!({ PROVIDED: "garbage" })),
        Provided::default()
    );
}

#[test]
fn a_check_that_comes_due_again_is_a_new_round() {
    let mut mirror = tracking(&[7]);
    let mut at = NOON;
    let mut round = |mirror: &mut Provided, check: &str| {
        at += 60_000;
        mirror.apply(
            &answer(&format!(
                r#"{{"prs":[{{"pr":7,"stage":"staging","checks":[{check}]}}]}}"#
            )),
            &asked(&[7]),
            at,
        );
        let entry = mirror.get(7).unwrap();
        entry.checks[0].round(entry.stage)
    };
    let due = round(&mut mirror, r#"{"id":"a","what":"x"}"#).unwrap();
    assert_eq!(
        round(&mut mirror, r#"{"id":"a","what":"x"}"#).as_ref(),
        Some(&due),
        "read again unchanged, it is the same round"
    );
    let broken = round(&mut mirror, r#"{"id":"a","what":"x","state":"broken"}"#).unwrap();
    assert_ne!(broken, due);
    assert_eq!(
        round(
            &mut mirror,
            r#"{"id":"a","what":"x","state":"broken","fix_pr":9}"#
        ),
        None,
        "nobody is asked while the fix is not deployed"
    );
    let recheck = round(
        &mut mirror,
        r#"{"id":"a","what":"x","state":"broken","fix_pr":9,"fix_deployed":true}"#,
    )
    .unwrap();
    // The recheck failed and the fix was unlinked: it needs a second fix,
    // and the session is told again.
    let broken_again = round(&mut mirror, r#"{"id":"a","what":"x","state":"broken"}"#).unwrap();
    assert!(broken_again != broken && broken_again != recheck);
    // A result taken back is due again.
    round(&mut mirror, r#"{"id":"a","what":"x","state":"done"}"#);
    let reopened = round(&mut mirror, r#"{"id":"a","what":"x"}"#).unwrap();
    assert_ne!(reopened, due);
}

#[test]
fn a_mirror_this_build_cannot_read_whole_still_holds_what_it_names() {
    // Another build wrote a state this one does not know.
    let state = serde_json::json!({ "provided": {
        "source": "relay",
        "prs": [
            { "pr": 7, "slug": "one", "incarnation": BORN, "sinceMs": NOON, "tracked": true,
              "stage": "staging", "checks": [{ "id": "a", "what": "x", "state": "deferred" }] },
            { "pr": 8, "slug": "one", "incarnation": BORN, "sinceMs": NOON, "tracked": true,
              "stage": "staging", "checks": [{ "id": "b", "what": "y", "state": "done" }] }
        ]
    }});
    let mirror = Provided::read(&state);
    assert_eq!(mirror.source, "relay");
    assert!(owes(&mirror, NOON + 10 * UNLISTED_HOLD_MS));
    assert_eq!(mirror.asked(NOON), [7], "and it is asked about again");
    assert!(mirror.get(8).unwrap().checks[0].state.closed());
    // Not an object at all: nothing can be named, and nothing is invented.
    assert_eq!(
        Provided::read(&serde_json::json!({ "provided": 3 })),
        Provided::default()
    );
}

#[test]
fn a_pull_request_with_no_worktree_is_asked_about_until_it_closes() {
    // A provider that gives no list of open checks.
    let mut mirror = tracking(&[7]);
    mirror.apply(
        &answer(r#"{"prs":[{"pr":7,"stage":"staging","checks":[{"id":"a","what":"x"}]}]}"#),
        &asked(&[7]),
        NOON,
    );
    mirror.prune(|_, _| false);
    assert_eq!(unowned(&mirror).len(), 1);
    assert_eq!(mirror.asked(NOON), [7]);
    mirror.apply(
        &answer(
            r#"{"prs":[{"pr":7,"stage":"staging","checks":[{"id":"a","what":"x","state":"done"}]}]}"#,
        ),
        &asked(&[7]),
        NOON,
    );
    assert!(mirror.prs.is_empty());
}

#[test]
fn a_page_is_a_plain_web_address_and_the_row_opens_the_one_that_owes() {
    let said = answer(
        r#"{"prs": [
            {"pr": 1, "url": "https://relay.example/page/1"},
            {"pr": 2, "url": "javascript:alert(1)"},
            {"pr": 3, "url": "https://relay.example/a b"},
            {"pr": 4}
        ]}"#,
    );
    let urls: Vec<_> = said.prs.iter().map(|pr| pr.url.as_deref()).collect();
    assert_eq!(
        urls,
        [Some("https://relay.example/page/1"), None, None, None]
    );

    let pr = |pr: u64, state: ProvidedState| ProvidedPr {
        pr,
        slug: Some("one".into()),
        tracked: Some(true),
        stage: ProvidedStage::Staging,
        url: Some(format!("https://relay.example/page/{pr}")),
        checks: vec![ProvidedCheck {
            id: "c".into(),
            state,
            ..ProvidedCheck::default()
        }],
        ..ProvidedPr::default()
    };
    let row = |prs| RowProvided {
        prs,
        ..RowProvided::default()
    };
    // The pull request that still owes something, else the latest.
    let owing = row(vec![pr(7, ProvidedState::Open), pr(9, ProvidedState::Done)]);
    assert_eq!(owing.page(0), Some("https://relay.example/page/7"));
    let settled = row(vec![pr(7, ProvidedState::Done), pr(9, ProvidedState::Done)]);
    assert_eq!(settled.page(0), Some("https://relay.example/page/9"));
    assert_eq!(row(Vec::new()).page(0), None);
}
