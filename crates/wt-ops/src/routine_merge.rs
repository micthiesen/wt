//! Whether a routine's run may merge its own pull request.
//!
//! The agent rates the risk, and this checks what a rating cannot be trusted
//! with: that the rule opted in, that everything GitHub knows is settled on
//! the exact commit, and that the change stays within the routine's limits.
//! It only ever withholds a merge. One it allows takes the path of any
//! `wt merge`, so branch protection and a merge queue still apply.

use anyhow::{Context, Result};
use globset::{Glob, GlobSetBuilder};
use wt_app_core::context::AppContext;
use wt_config::RoutineDef;
use wt_core::{WorkRisk, WorkState, WorkStatusRecord};
use wt_github::{MergeMethod, MergeReadiness, PrChecks, PrReview, PullRequest};

use crate::commands::resolve::run_git;

/// What stands between a run and its merge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// GitHub has not finished; asking again later may be answered otherwise.
    Wait(String),
    /// The agent can put it right.
    Fix(String),
    /// A person merges this one.
    Person(String),
}

/// One file of the change; `lines` is `None` for a binary one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: String,
    pub lines: Option<u64>,
}

/// Files whose change can widen what an unattended agent may do: CI, wt's
/// configuration, and what agents read as instructions or settings. Matched in
/// lower case, since macOS reads `agents.md` as `AGENTS.md`.
fn guarded(path: &str) -> bool {
    let path = path.to_ascii_lowercase();
    path.split('/').any(|part| {
        matches!(
            part,
            ".github"
                | ".circleci"
                | ".buildkite"
                | ".gitlab-ci.yml"
                | "jenkinsfile"
                | "codeowners"
                | ".wt.toml"
                | ".claude"
                | ".codex"
                | ".cursor"
                | ".opencode"
                | "opencode.json"
                | ".agents"
                | ".mcp.json"
                | ".cursorrules"
                | "agents.md"
                | "agents.override.md"
                | "claude.md"
                | "claude.local.md"
                | "gemini.md"
        )
    })
}

pub fn refusal(
    routine: &RoutineDef,
    status: Option<&WorkStatusRecord>,
    pr: &PullRequest,
    head: &str,
    trunk: &str,
    files: &[ChangedFile],
) -> Option<Refusal> {
    use Refusal::{Fix, Person, Wait};
    if !routine.auto_merge {
        return Some(Person("this routine does not set auto_merge".into()));
    }
    let Some(status) = status.filter(|status| status.state == WorkState::Ready) else {
        return Some(Fix("assert `wt status ready --risk <level>` first".into()));
    };
    if status.risk != Some(WorkRisk::Low) {
        return Some(Person("its risk is not low".into()));
    }
    if wt_core::is_gated(Some(status)) {
        return Some(Person("its status waits on a gate".into()));
    }
    if !status.open_checks().is_empty() {
        return Some(Person("it owes a check after merging".into()));
    }
    if pr.base_ref_name != trunk {
        return Some(Person(format!(
            "it merges into {}, not {trunk}",
            pr.base_ref_name
        )));
    }
    if let Some(file) = files.iter().find(|file| guarded(&file.path)) {
        return Some(Person(format!(
            "it changes {}, which configures CI, wt or agents",
            file.path
        )));
    }
    if let Some(file) = files.iter().find(|file| file.lines.is_none()) {
        return Some(Person(format!("it changes a binary file, {}", file.path)));
    }
    if let Some(file) = outside(&routine.merge_paths, files) {
        return Some(Person(format!("{file} is outside merge_paths")));
    }
    let lines: u64 = files.iter().filter_map(|file| file.lines).sum();
    if lines > routine.merge_max_lines {
        return Some(Person(format!(
            "it changes {lines} lines, more than merge_max_lines = {}",
            routine.merge_max_lines
        )));
    }
    if pr.head_ref_oid.as_deref() != Some(head) {
        return Some(Fix(
            "the pull request is not at this worktree's HEAD: push first".into(),
        ));
    }
    if status.sha.as_deref() != Some(head) {
        return Some(Fix(
            "ready was asserted at another commit: check this one and assert it again".into(),
        ));
    }
    if pr.unresolved_threads_total > 0 || pr.unresolved_threads_more {
        return Some(Fix("a review comment is not resolved".into()));
    }
    match pr.review {
        PrReview::ChangesRequested => return Some(Fix("a review requests changes".into())),
        PrReview::Pending => return Some(Person("a person's review was requested".into())),
        PrReview::Approved | PrReview::Unrequested | PrReview::None => {}
    }
    if pr.review_requests > 0 {
        return Some(Person("a person's review was requested".into()));
    }
    if let Some(bot) = &pr.review_bot {
        if bot.unresolved > 0 {
            return Some(Fix("the review bot has open findings".into()));
        }
        if bot.state == "pending" {
            return Some(Wait("the review bot has not finished".into()));
        }
    }
    match pr.checks {
        PrChecks::Pass => None,
        PrChecks::Pending => Some(Wait("its checks have not finished".into())),
        PrChecks::Fail => Some(Fix(format!(
            "checks failed: {}",
            pr.failed_checks.join(", ")
        ))),
        PrChecks::None => Some(Wait(
            "no check has reported on this commit; a repository without CI needs a person".into(),
        )),
    }
}

/// How to merge a pull request [`refusal`] allows, where no queue does it.
/// Only a state GitHub calls clean will do: an administrator's merge is not
/// held back by a rule that is still unmet.
pub fn merge_method(ready: &MergeReadiness, head: &str) -> Result<MergeMethod, Refusal> {
    use Refusal::{Fix, Person, Wait};
    if ready.head_ref_oid != head {
        return Err(Fix("the pull request changed while it was checked".into()));
    }
    match ready.state.as_str() {
        "CLEAN" | "HAS_HOOKS" => ready
            .repository
            .preferred()
            .ok_or_else(|| Person("the repository allows no way to merge".into())),
        "UNKNOWN" => Err(Wait("GitHub is still working out whether it merges".into())),
        "BEHIND" => Err(Fix("the branch is behind its base: restack it".into())),
        "DIRTY" => Err(Fix("it conflicts with its base: restack it".into())),
        state => Err(Person(format!(
            "GitHub says it is {}: a rule of the repository is not met",
            state.to_lowercase()
        ))),
    }
}

/// The first file no pattern matches. A pattern that does not compile was
/// refused when the configuration was read; here it matches nothing.
fn outside<'a>(patterns: &[String], files: &'a [ChangedFile]) -> Option<&'a str> {
    if patterns.is_empty() {
        return None;
    }
    let mut set = GlobSetBuilder::new();
    for glob in patterns
        .iter()
        .filter_map(|pattern| Glob::new(pattern).ok())
    {
        set.add(glob);
    }
    let set = set.build().unwrap_or_default();
    files
        .iter()
        .map(|file| file.path.as_str())
        .find(|path| !set.is_match(path))
}

/// Every file the branch changes since it left `trunk`. A rename counts as
/// both of its paths.
pub async fn changed_files(
    ctx: &AppContext,
    checkout: &str,
    trunk: &str,
) -> Result<Vec<ChangedFile>> {
    let output = run_git(
        ctx,
        checkout,
        [
            "diff",
            "--numstat",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            &format!("origin/{trunk}...HEAD"),
        ],
    )
    .await?
    .checked("git diff")?;
    parse_numstat(&output.stdout_text()).context("read what the branch changes")
}

fn parse_numstat(text: &str) -> Option<Vec<ChangedFile>> {
    text.split('\0')
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let mut parts = entry.splitn(3, '\t');
            let (added, removed, path) = (parts.next()?, parts.next()?, parts.next()?);
            let lines = if (added, removed) == ("-", "-") {
                None
            } else {
                Some(added.parse::<u64>().ok()? + removed.parse::<u64>().ok()?)
            };
            Some(ChangedFile {
                path: path.to_owned(),
                lines,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Case {
        routine: RoutineDef,
        status: WorkStatusRecord,
        pr: PullRequest,
        files: Vec<ChangedFile>,
    }

    fn case() -> Case {
        let mut status = WorkStatusRecord::new(WorkState::Ready, "2026-12-23T09:00:00Z");
        status.risk = Some(WorkRisk::Low);
        status.sha = Some("head".into());
        Case {
            routine: RoutineDef {
                schedule: "0 9 * * mon".into(),
                prompt: "tidy".into(),
                model: None,
                max_hours: 3.0,
                auto_merge: true,
                merge_paths: Vec::new(),
                merge_max_lines: 100,
            },
            status,
            pr: serde_json::from_value(serde_json::json!({
                "number": 7, "url": "", "headRefName": "one", "headRefOid": "head",
                "baseRefName": "main", "mergeCommitOid": null, "title": "", "isDraft": false,
                "state": "OPEN", "mergeable": null, "mergeStateStatus": null, "checks": "pass",
                "failedChecks": [], "review": "none", "reviewRequests": 0,
                "requestedReviewers": [], "autoMerge": null, "comments": [],
                "unresolvedThreads": 0, "unresolvedThreadsTotal": 0, "mergedAt": null,
                "closedAt": null
            }))
            .unwrap(),
            files: vec![file("src/lib.rs", Some(40)), file("guide/a.txt", Some(60))],
        }
    }

    fn file(path: &str, lines: Option<u64>) -> ChangedFile {
        ChangedFile {
            path: path.into(),
            lines,
        }
    }

    fn judged(change: impl FnOnce(&mut Case)) -> Option<Refusal> {
        let mut case = case();
        change(&mut case);
        refusal(
            &case.routine,
            Some(&case.status),
            &case.pr,
            "head",
            "main",
            &case.files,
        )
    }

    #[test]
    fn a_direct_merge_needs_githubs_own_word_that_nothing_is_missing() {
        let method = |state: &str, head: &str| {
            let ready = serde_json::from_value(serde_json::json!({
                "mergeStateStatus": state, "headRefOid": head,
                "repository": {
                    "rebaseMergeAllowed": false, "squashMergeAllowed": true,
                    "mergeCommitAllowed": true
                }
            }))
            .unwrap();
            merge_method(&ready, "head")
        };
        assert_eq!(method("CLEAN", "head"), Ok(MergeMethod::Squash));
        assert!(matches!(method("CLEAN", "other"), Err(Refusal::Fix(_))));
        assert!(matches!(method("UNKNOWN", "head"), Err(Refusal::Wait(_))));
        assert!(matches!(method("BEHIND", "head"), Err(Refusal::Fix(_))));
        for state in ["BLOCKED", "UNSTABLE", "SOMETHING_NEW"] {
            assert!(matches!(method(state, "head"), Err(Refusal::Person(_))));
        }
    }

    /// What a refusal says, and the change that brings it about.
    type Refused = (&'static str, fn(&mut Case));

    #[test]
    fn only_a_settled_low_risk_change_within_the_limits_merges() {
        assert_eq!(judged(|_| {}), None);
        let person: [Refused; 11] = [
            ("auto_merge", |c| c.routine.auto_merge = false),
            ("not low", |c| c.status.risk = Some(WorkRisk::Medium)),
            ("not low", |c| c.status.risk = None),
            ("gate", |c| c.status.blocked_on = Some("#3".into())),
            ("into release", |c| c.pr.base_ref_name = "release".into()),
            ("101 lines", |c| c.files.push(file("b.rs", Some(1)))),
            ("binary", |c| c.files.push(file("a.png", None))),
            ("outside merge_paths", |c| {
                c.routine.merge_paths = vec!["guide/**".into()];
            }),
            ("Agents.md", |c| {
                c.files[0].path = "crates/x/Agents.md".into()
            }),
            (".github/workflows/ci.yml", |c| {
                c.files[0].path = ".github/workflows/ci.yml".into();
            }),
            ("review was requested", |c| c.pr.review_requests = 1),
        ];
        for (reason, change) in person {
            match judged(change) {
                Some(Refusal::Person(text)) => assert!(text.contains(reason), "{text}"),
                other => panic!("{reason}: {other:?}"),
            }
        }
        let fix: [Refused; 7] = [
            ("ready", |c| c.status.state = WorkState::NeedsHuman),
            ("push first", |c| c.pr.head_ref_oid = Some("old".into())),
            ("another commit", |c| c.status.sha = Some("old".into())),
            ("not resolved", |c| c.pr.unresolved_threads_total = 1),
            ("not resolved", |c| c.pr.unresolved_threads_more = true),
            ("requests changes", |c| {
                c.pr.review = PrReview::ChangesRequested
            }),
            ("checks failed", |c| c.pr.checks = PrChecks::Fail),
        ];
        for (reason, change) in fix {
            match judged(change) {
                Some(Refusal::Fix(text)) => assert!(text.contains(reason), "{text}"),
                other => panic!("{reason}: {other:?}"),
            }
        }
        for checks in [PrChecks::Pending, PrChecks::None] {
            let refused = judged(|case| case.pr.checks = checks);
            assert!(matches!(refused, Some(Refusal::Wait(_))), "{refused:?}");
        }
    }

    #[test]
    fn a_file_list_reads_binaries_and_odd_names() {
        assert_eq!(
            parse_numstat("3\t4\ta\tb.rs\0-\t-\timg.png\0").unwrap(),
            [file("a\tb.rs", Some(7)), file("img.png", None)]
        );
        assert_eq!(parse_numstat("").unwrap(), []);
        assert_eq!(parse_numstat("garbage"), None);
    }
}
