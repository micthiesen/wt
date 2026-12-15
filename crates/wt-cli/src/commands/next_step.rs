//! What an agent is told at the point of use instead of in always-on
//! instructions: the shape of the handoff notes it writes about its own
//! worktree, and the one next step bare `wt status` ends with.

use serde_json::Value;
use wt_app_core::context::AppContext;
use wt_core::{OwedItem, OwedKind, OwedState, OwedWhen, WorkRisk, WorkState, WorkStatusRecord};
use wt_ops::commands::resolve::run_git;
use wt_store::GuideRecord;
use wt_vcs::WorktreeRecord;

/// Whether the note shapes apply: the worktree's own agent is writing its
/// handoff. The manager recording another row, and a person (no `WT_AGENT`),
/// write what they like.
pub(crate) fn own_handoff(by: Option<&str>, slug: &str) -> bool {
    by == Some(slug)
}

/// Why a note the worktree's own agent gives `ready` or `needs-human` is
/// refused, with the command that would be accepted. The labels are what a
/// reader of the board scans for; length stays a hint, never a refusal.
pub(crate) fn note_shape_refusal(
    state: WorkState,
    note: Option<&str>,
    risk: Option<WorkRisk>,
) -> Option<String> {
    let (name, labels, template): (&str, &[&str], String) = match state {
        WorkState::Ready => (
            "ready",
            &["REVERT:", "IF WRONG:"],
            format!(
                "wt status ready --risk {} -m \"<what changes, in user terms> REVERT: <safe, or no: the reason> IF WRONG: <who sees it, where, the symptom> UNTESTED: <checks nobody ran; leave out when none>\"",
                risk.map_or("<low|medium|high>", WorkRisk::as_str)
            ),
        ),
        WorkState::NeedsHuman => (
            "needs-human",
            &["ASK:", "RECOMMEND:", "WHY:"],
            "wt status needs-human -m \"ASK: <the question, one sentence> RECOMMEND: <the default action, one sentence> WHY: <the fact that decides it>\"".to_owned(),
        ),
        _ => return None,
    };
    let note = note.unwrap_or_default();
    // ASCII case folding keeps byte offsets, so a label's position in the
    // folded note is its position in the note.
    let folded = note.to_ascii_uppercase();
    let mut missing = labels
        .iter()
        .filter(|label| !folded.contains(**label))
        .map(|label| (*label).to_owned())
        .collect::<Vec<_>>();
    if state == WorkState::Ready {
        let first = labels
            .iter()
            .filter_map(|label| folded.find(label))
            .min()
            .unwrap_or(note.len());
        if note[..first].trim().is_empty() {
            missing.insert(0, "a first line saying what changes".to_owned());
        }
    }
    (!missing.is_empty()).then(|| {
        format!(
            "{name} needs its note in the handoff shape; missing {}. Assert it as:\n  {template}",
            missing.join(", ")
        )
    })
}

/// The one step bare `wt status` ends with for this worktree, from what wt
/// already holds: something due first, then a gate nobody watches, then the
/// state's own next step. `None` when there is nothing to say.
pub(crate) fn next_step(
    work: Option<&WorkStatusRecord>,
    head: Option<&str>,
    owed: &[OwedItem],
    guide: Option<String>,
) -> Option<String> {
    let due = owed
        .iter()
        .filter(|item| item.state == OwedState::Due)
        .collect::<Vec<_>>();
    if let Some(first) = due.first() {
        // A provider's check is recorded with the provider's own command.
        let recorded = first.provided.as_ref().and_then(|provided| {
            let (label, command) = provided.commands().into_iter().next()?;
            Some(match label {
                "fix" => format!(", fix it with wt next, then {command}"),
                _ => format!(", then record it: {command}"),
            })
        });
        let close = recorded
            .or_else(|| {
                first
                    .done_target()
                    .map(|target| format!(", then wt done {target} -m \"<evidence>\""))
            })
            .unwrap_or_default();
        let headline = wt_core::sanitize_terminal_text(&first.headline());
        return Some(if due.len() == 1 {
            format!("due now: {headline}; do it{close}")
        } else {
            format!(
                "{} items are due (wt owed lists them); first: {headline}; do it{close}",
                due.len()
            )
        });
    }
    let Some(work) = work else {
        return Some("wt status working once work begins".into());
    };
    if let Some(gate) = owed
        .iter()
        .find(|item| item.kind == OwedKind::Gate && item.when == OwedWhen::Person)
    {
        return Some(format!(
            "blocked on \"{}\", which nothing watches: wt status --unblock once it holds, or --until <condition> if wt can observe it",
            wt_core::sanitize_terminal_text(&gate.headline())
        ));
    }
    const READY: &str = "wt status ready --risk <low|medium|high> -m \"<note>\"";
    match work.state {
        WorkState::Todo => Some("wt status working when you pick it up".into()),
        WorkState::Working => Some(format!("review and test it yourself, then {READY}")),
        WorkState::Review => Some(format!("test it yourself, then {READY}")),
        WorkState::NeedsTesting => Some(format!(
            "the verification is yours, not the human's: run it, then {READY}"
        )),
        WorkState::Ready => {
            let stale = work
                .sha
                .as_deref()
                .zip(head)
                .is_some_and(|(asserted, head)| asserted != head);
            if stale {
                Some(format!(
                    "commits since this ready: assert it again for the new head, {READY}"
                ))
            } else {
                guide
            }
        }
        WorkState::NeedsHuman | WorkState::Verified | WorkState::Dropped => None,
    }
}

/// What to say when change guides are on and none describes this head, with
/// the size of the change so the agent can apply its own threshold. `None`
/// with guides off, a current guide, or nothing changed.
pub(crate) async fn guide_prompt(
    ctx: &AppContext,
    state: &Value,
    record: &WorktreeRecord,
) -> Option<String> {
    if !ctx.config.guides.enabled {
        return None;
    }
    let head = record.head_sha.as_deref()?;
    let slug = record.target.slug();
    let guide = serde_json::from_value::<GuideRecord>(state["slugs"][slug]["guide"].clone()).ok();
    if guide
        .as_ref()
        .is_some_and(|guide| guide.sha.as_deref() == Some(head))
    {
        return None;
    }
    let lines = changed_lines(ctx, state, record).await;
    if lines == Some(0) {
        return None;
    }
    let size = lines
        .map(|lines| format!(" ({lines} lines changed)"))
        .unwrap_or_default();
    Some(match guide {
        Some(_) => format!(
            "the change guide describes an older head{size}: bring it up to date and record it again with wt guide <url>"
        ),
        None => format!(
            "no change guide recorded{size}: publish one and record it with wt guide <url>, unless your instructions exempt this change"
        ),
    })
}

/// Lines added plus removed since the branch left its base, as `git diff
/// --shortstat` counts them; `None` when Git cannot say.
async fn changed_lines(ctx: &AppContext, state: &Value, record: &WorktreeRecord) -> Option<u64> {
    let base = state["slugs"][record.target.slug()]["baseBranch"]
        .as_str()
        .filter(|base| !base.is_empty())
        .unwrap_or(&ctx.config.branch.base);
    for base in [format!("origin/{base}"), base.to_owned()] {
        let range = format!("{base}...HEAD");
        let Ok(output) = run_git(
            ctx,
            &record.target.path,
            ["diff", "--shortstat", range.as_str()],
        )
        .await
        else {
            continue;
        };
        if output.status.success() {
            return Some(shortstat_lines(&output.stdout_text()));
        }
    }
    None
}

/// "3 files changed, 40 insertions(+), 12 deletions(-)" counts 52.
fn shortstat_lines(text: &str) -> u64 {
    text.split(',')
        .filter(|part| part.contains("insertion") || part.contains("deletion"))
        .filter_map(|part| part.split_whitespace().next()?.parse::<u64>().ok())
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(state: WorkState, sha: Option<&str>) -> WorkStatusRecord {
        let mut record = WorkStatusRecord::new(state, "2026-12-10T12:00:00Z");
        record.sha = sha.map(str::to_owned);
        record
    }

    #[test]
    fn only_the_worktrees_own_agent_owes_the_shapes() {
        assert!(own_handoff(Some("fix-login"), "fix-login"));
        assert!(!own_handoff(Some("manager"), "fix-login"));
        assert!(!own_handoff(None, "fix-login"));
    }

    #[test]
    fn a_ready_note_needs_an_outcome_revert_and_if_wrong() {
        let refusal =
            |note: Option<&str>| note_shape_refusal(WorkState::Ready, note, Some(WorkRisk::Low));
        assert_eq!(
            refusal(Some(
                "Login keeps the session. REVERT: safe IF WRONG: users on Safari are logged out"
            )),
            None
        );
        assert_eq!(
            refusal(Some(
                "Login keeps the session. revert: safe if wrong: Safari users"
            )),
            None
        );
        let missing = refusal(Some("done, tests pass")).unwrap();
        assert!(
            missing.starts_with(
                "ready needs its note in the handoff shape; missing REVERT:, IF WRONG:."
            )
        );
        assert!(missing.contains("wt status ready --risk low -m"));
        assert_eq!(missing.lines().count(), 2);
        let headless = refusal(Some("REVERT: safe IF WRONG: nobody")).unwrap();
        assert!(
            headless.contains("missing a first line saying what changes."),
            "{headless}"
        );
        let none = refusal(None).unwrap();
        assert!(
            none.contains("missing a first line saying what changes, REVERT:, IF WRONG:."),
            "{none}"
        );
        assert!(
            note_shape_refusal(WorkState::Ready, None, None)
                .unwrap()
                .contains("--risk <low|medium|high>")
        );
    }

    #[test]
    fn an_escalation_needs_ask_recommend_and_why() {
        let refusal = |note: &str| note_shape_refusal(WorkState::NeedsHuman, Some(note), None);
        assert_eq!(
            refusal("ASK: rotate the key? RECOMMEND: rotate it today WHY: it leaked in a log"),
            None
        );
        let missing = refusal("need the staging password").unwrap();
        assert!(
            missing.contains("missing ASK:, RECOMMEND:, WHY:."),
            "{missing}"
        );
        assert!(missing.contains("wt status needs-human -m \"ASK: "));
        assert_eq!(
            note_shape_refusal(WorkState::Working, Some("anything"), None),
            None
        );
    }

    fn item(kind: OwedKind, state: OwedState, when: OwedWhen) -> OwedItem {
        OwedItem {
            id: Some("w1".into()),
            kind,
            state,
            stage: Some(wt_core::VerifyStage::Staging),
            what: "1. open /login and sign in".into(),
            when,
            by: None,
            before_release: false,
            overdue: false,
            awaiting_deploy: false,
            unconfirmed: false,
            due_at_ms: None,
            next_at_ms: None,
            problem: None,
            provided: None,
        }
    }

    #[test]
    fn the_next_step_follows_the_state_and_what_is_due() {
        assert_eq!(
            next_step(None, None, &[], None).as_deref(),
            Some("wt status working once work begins")
        );
        let working = record(WorkState::Working, Some("a1"));
        assert!(
            next_step(Some(&working), Some("a1"), &[], None)
                .unwrap()
                .starts_with("review and test it yourself, then wt status ready")
        );
        let testing = record(WorkState::NeedsTesting, Some("a1"));
        assert!(
            next_step(Some(&testing), Some("a1"), &[], None)
                .unwrap()
                .starts_with("the verification is yours")
        );
        let ready = record(WorkState::Ready, Some("a1"));
        assert_eq!(next_step(Some(&ready), Some("a1"), &[], None), None);
        assert_eq!(
            next_step(
                Some(&ready),
                Some("a1"),
                &[],
                Some("no change guide recorded".into())
            )
            .as_deref(),
            Some("no change guide recorded")
        );
        assert!(
            next_step(Some(&ready), Some("b2"), &[], None)
                .unwrap()
                .starts_with("commits since this ready")
        );
        for quiet in [
            WorkState::NeedsHuman,
            WorkState::Verified,
            WorkState::Dropped,
        ] {
            assert_eq!(next_step(Some(&record(quiet, None)), None, &[], None), None);
        }
        let check = item(
            OwedKind::Check,
            OwedState::Due,
            OwedWhen::Stage {
                stage: wt_core::VerifyStage::Staging,
                not_before_ms: None,
            },
        );
        let verified = record(WorkState::Verified, None);
        assert_eq!(
            next_step(Some(&verified), None, std::slice::from_ref(&check), None).as_deref(),
            Some(
                "due now: check: 1. open /login and sign in; do it, then wt done staging -m \"<evidence>\""
            )
        );
        assert!(
            next_step(Some(&ready), Some("a1"), &[check.clone(), check], None)
                .unwrap()
                .starts_with("2 items are due (wt owed lists them); first: check:")
        );
        let unwatched = item(OwedKind::Gate, OwedState::Waiting, OwedWhen::Person);
        assert!(
            next_step(Some(&ready), Some("a1"), &[unwatched], None)
                .unwrap()
                .starts_with("blocked on \"1. open /login and sign in\", which nothing watches")
        );
        let watched = item(
            OwedKind::Gate,
            OwedState::Waiting,
            OwedWhen::Conditions { when: Vec::new() },
        );
        assert_eq!(next_step(Some(&ready), Some("a1"), &[watched], None), None);
    }

    #[test]
    fn shortstat_counts_insertions_and_deletions() {
        assert_eq!(
            shortstat_lines(" 3 files changed, 40 insertions(+), 12 deletions(-)\n"),
            52
        );
        assert_eq!(shortstat_lines(" 1 file changed, 1 insertion(+)\n"), 1);
        assert_eq!(shortstat_lines(""), 0);
    }
}
