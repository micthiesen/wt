//! The verification provider (`[verification]`): running its command,
//! folding the answer into the state's mirror, and the prompt that brings
//! its due checks to a worktree's session.
//!
//! wt only reads the provider. A result is recorded with the provider's own
//! commands, which its answer carries and wt prints.

use std::{collections::BTreeSet, time::Duration};

use tokio_util::sync::CancellationToken;
use wt_app_core::{
    automation_engine::{AutomationOutcome, DeliverySlot},
    context::AppContext,
};
use wt_automations::AutomationFire;
use wt_config::VerificationConfig;
use wt_core::{
    OwedItem, OwedState,
    feed::{FeedEvent, Prompt},
    provided::{ProvidedBy, ProvidedStanding, ProviderAnswer, RowProvided},
};
use wt_platform::process::CommandSpec;
use wt_store::LandedPr;

const OUTPUT_LIMIT: usize = 2 * 1024 * 1024;
const MAX_ERROR_CHARS: usize = 240;
const REFRESH_TIMEOUT_SECONDS: u64 = 10;

fn bounded(text: &str) -> String {
    let clean = wt_core::sanitize_terminal_text(text);
    if clean.chars().count() <= MAX_ERROR_CHARS {
        return clean;
    }
    let mut cut: String = clean.chars().take(MAX_ERROR_CHARS).collect();
    cut.push('…');
    cut
}

/// Run the provider's command for `prs` and read what it prints. Any
/// failure (the command, its exit, its output) is an error: nothing is
/// taken from half an answer.
pub async fn ask(
    ctx: &AppContext,
    config: &VerificationConfig,
    prs: &[u64],
    cancel: &CancellationToken,
) -> Result<ProviderAnswer, String> {
    let (program, args) = config
        .run
        .split_first()
        .ok_or("no provider command is configured")?;
    let mut spec = CommandSpec::new(program)
        .args(args)
        .args(prs.iter().map(u64::to_string))
        .cwd(&ctx.config.paths.main_clone);
    spec.timeout = Duration::from_secs(config.timeout_seconds);
    spec.output_limit = OUTPUT_LIMIT;
    let output = ctx
        .processes
        .run(spec, cancel)
        .await
        .map_err(|error| bounded(&error.to_string()))?;
    if !output.status.success() {
        let stderr = output.stderr_text();
        let detail = stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("no error output");
        // By its file name: the path is in the configuration.
        let program = std::path::Path::new(program).file_name().map_or_else(
            || program.clone(),
            |name| name.to_string_lossy().into_owned(),
        );
        return Err(bounded(&format!(
            "{program} exited with {}: {detail}",
            output
                .status
                .code()
                .map_or_else(|| "a signal".to_owned(), |code| code.to_string()),
        )));
    }
    wt_core::provided::parse_answer(&output.stdout_text()).map_err(|error| bounded(&error))
}

/// Read the provider now for the pull requests of `slug` and write what
/// it says, so a result recorded a moment ago shows without waiting for the
/// engine's next read. `Ok(false)` when no provider is configured or the
/// worktree has nothing to ask about.
pub async fn refresh(ctx: &AppContext, slug: &str) -> Result<bool, String> {
    let Some(config) = ctx.config.verification.clone() else {
        return Ok(false);
    };
    let state = ctx
        .database
        .call(|store| Ok(store.read_wt_state()?))
        .await
        .map_err(|error| bounded(&format!("{error:#}")))?;
    let created_at = state["slugs"][slug]["createdAt"].as_str();
    let now_ms = now_ms();
    let asked: Vec<u64> = wt_store::stored_provided(&state)
        .prs
        .iter()
        .filter(|entry| {
            entry.slug.as_deref() == Some(slug)
                && entry.incarnation.as_deref() == created_at
                && entry.asked(now_ms)
        })
        .map(|entry| entry.pr)
        .collect();
    if asked.is_empty() {
        return Ok(false);
    }
    // A command a person or an agent is waiting on gives the provider less
    // time than the engine's own read does.
    let config = VerificationConfig {
        timeout_seconds: config.timeout_seconds.min(REFRESH_TIMEOUT_SECONDS),
        ..config
    };
    let answer = ask(ctx, &config, &asked, &ctx.cancellation).await?;
    let asked: BTreeSet<u64> = asked.into_iter().collect();
    let answer = answer.only(&asked);
    ctx.database
        .call(move |store| {
            Ok(store.provided_answer(&answer, &asked, &[], now_ms, self::now_ms())?)
        })
        .await
        .map_err(|error| bounded(&format!("{error:#}")))?;
    Ok(true)
}

/// [`poll`] for a command that lists every worktree: the provider is read
/// now for everything the mirror holds, so results recorded a moment ago
/// show. `Ok(false)` when no provider is configured.
pub async fn refresh_all(ctx: &AppContext) -> Result<bool, String> {
    let Some(config) = ctx.config.verification.clone() else {
        return Ok(false);
    };
    let config = VerificationConfig {
        timeout_seconds: config.timeout_seconds.min(REFRESH_TIMEOUT_SECONDS),
        ..config
    };
    // New merges are the engine's to record: it sees them land.
    poll(ctx, &config, Vec::new(), &ctx.cancellation).await?;
    Ok(true)
}

/// One full read for the engine: plan what to ask from the worktrees'
/// landed pull requests, ask, and write the answer.
pub async fn poll(
    ctx: &AppContext,
    config: &VerificationConfig,
    landed: Vec<LandedPr>,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let now = now_ms();
    let name = config.name.clone();
    let planned = landed.clone();
    let (asked, _) = ctx
        .database
        .call(move |store| Ok(store.provided_plan(&name, &planned, now)?))
        .await
        .map_err(|error| bounded(&format!("{error:#}")))?;
    let started = now_ms();
    let answer = ask(ctx, config, &asked, cancel).await?;
    let asked: BTreeSet<u64> = asked.into_iter().collect();
    ctx.database
        .call(move |store| {
            Ok(store.provided_answer(&answer, &asked, &landed, started, now_ms())?)
        })
        .await
        .map_err(|error| bounded(&format!("{error:#}")))?;
    Ok(())
}

/// Make `pr`, which the worktree has just left for its next branch, its
/// own in the mirror: the engine may not have seen the merge before the
/// row's pull request changed, and it then never would.
pub async fn track(ctx: &AppContext, slug: &str, pr: u64) -> Result<(), String> {
    let Some(config) = ctx.config.verification.clone() else {
        return Ok(());
    };
    let slug = slug.to_owned();
    ctx.database
        .call(move |store| {
            let state = store.read_wt_state()?;
            let landed = [LandedPr {
                created_at: state["slugs"][slug.as_str()]["createdAt"]
                    .as_str()
                    .map(str::to_owned),
                slug,
                pr,
                merged_at_ms: None,
            }];
            Ok(store.provided_track(&config.name, &landed, now_ms())?)
        })
        .await
        .map(drop)
        .map_err(|error| bounded(&format!("{error:#}")))
}

fn now_ms() -> i64 {
    i64::try_from(wt_app_core::feeds::epoch_ms()).unwrap_or(i64::MAX)
}

/// The worktree's due checks from the provider, as its owed list has them.
fn due_items(state: &serde_json::Value, slug: &str, now_ms: i64) -> (RowProvided, Vec<OwedItem>) {
    let created_at = state["slugs"][slug]["createdAt"].as_str();
    let provided =
        wt_core::provided::row_provided(&wt_store::stored_provided(state), slug, created_at);
    let items = wt_core::owed_items(None, &wt_core::Landing::NONE, &[], &[], &provided, now_ms)
        .into_iter()
        .filter(|item| item.state == OwedState::Due && item.provided.is_some())
        .collect();
    (provided, items)
}

/// The due checks a fire is for, by its keys (one per check and round). A
/// check that came due since the fire was queued has its own key and its
/// own prompt, and one already prompted for is not repeated beside it.
fn for_fire(provided: &RowProvided, mut items: Vec<OwedItem>, keys: &[String]) -> Vec<OwedItem> {
    let named: BTreeSet<(u64, &str)> = provided
        .prs
        .iter()
        .flat_map(|entry| {
            entry.checks.iter().filter_map(move |check| {
                let suffix = format!(":{}:{}:{}", entry.pr, check.id, check.round(entry.stage)?);
                keys.iter()
                    .any(|key| key.ends_with(&suffix))
                    .then_some((entry.pr, check.id.as_str()))
            })
        })
        .collect();
    items.retain(|item| {
        item.provided.as_ref().is_some_and(|check| {
            named.contains(&(check.pr, check.check_id.as_deref().unwrap_or_default()))
        })
    });
    items
}

/// Bring the provider's due checks to the worktree's session. The provider
/// is read again first: a check recorded since the fire was queued (by the
/// session itself, mid-task) is not asked for.
pub async fn dispatch(
    ctx: &AppContext,
    fire: &AutomationFire,
) -> (AutomationOutcome, Option<String>) {
    let defer = |reason: String| AutomationOutcome::Deferred {
        reason,
        frozen: Default::default(),
    };
    if let Err(error) = refresh(ctx, &fire.slug).await {
        // Not sent from the last known list: the agent could not record a
        // result while the provider is unreachable either.
        return (
            defer(format!("the verification provider cannot be read: {error}")),
            None,
        );
    }
    let state = match ctx.database.call(|store| Ok(store.read_wt_state()?)).await {
        Ok(state) => state,
        Err(error) => return (defer(format!("cannot read state: {error:#}")), None),
    };
    let (provided, items) = due_items(&state, &fire.slug, now_ms());
    let items = for_fire(&provided, items, &fire.fire_keys);
    if items.is_empty() {
        return (
            AutomationOutcome::Delivered {
                slot: DeliverySlot::None,
            },
            None,
        );
    }
    let outcome =
        crate::action_dispatch::wake_session(ctx, &fire.slug, &prompt(&provided, &items)).await;
    if matches!(outcome, AutomationOutcome::Ambiguous { .. }) {
        wt_app_core::feeds::record(
            &fire.slug,
            None,
            FeedEvent::PromptUnconfirmed {
                slug: fire.slug.clone(),
                prompt: Prompt::Provided {
                    source: provided.source.clone(),
                },
            },
        );
    }
    (outcome, None)
}

/// The prompt that brings a worktree's due provider checks to its session:
/// each check with its text and the commands that record it, grouped by
/// pull request.
pub fn prompt(provided: &RowProvided, items: &[OwedItem]) -> String {
    let source = &provided.source;
    let mut text = format!(
        "[wt] Checks {source} lists for work this worktree merged are due. {source} keeps their results: record each one with the command under it, not with wt done."
    );
    let mut person = false;
    let mut broken = false;
    let mut last_pr = None;
    for item in items {
        let Some(check) = &item.provided else {
            continue;
        };
        if last_pr != Some(check.pr) {
            let stage = item.stage.map_or("staging", |stage| stage.as_str());
            text.push_str(&format!("\n\n#{}, run in {stage}:", check.pr));
            last_pr = Some(check.pr);
        }
        let id = check.check_id.as_deref().unwrap_or("check");
        let mut notes = Vec::new();
        if item.before_release {
            notes.push("holds the next release".to_owned());
        }
        match check.standing {
            ProvidedStanding::Broken => {
                broken = true;
                notes.push("recorded broken, needs a fix".to_owned());
            }
            ProvidedStanding::Recheck(fix) => {
                notes.push(format!("fix #{fix} is deployed, check it again"));
            }
            _ => {}
        }
        if check.by == ProvidedBy::Person {
            person = true;
            notes.push("needs a person".to_owned());
        }
        let notes = if notes.is_empty() {
            String::new()
        } else {
            format!(" ({})", notes.join("; "))
        };
        text.push_str(&format!(
            "\n- {id}{notes}\n  {}",
            wt_core::sanitize_terminal_lines(&item.what).replace('\n', "\n  ")
        ));
        if let Some(note) = &check.note {
            text.push_str(&format!(
                "\n  What went wrong: {}",
                wt_core::sanitize_terminal_lines(note).replace('\n', "\n  ")
            ));
        }
        for (label, command) in check.commands() {
            text.push_str(&format!("\n  {label}: {command}"));
        }
    }
    text.push_str("\n\nIf a check fails, record the failure, fix it from this worktree (wt next), link the fix with the command the failed check then shows in wt owed, and check again when wt says the fix is deployed.");
    if broken {
        text.push_str(" A check already recorded broken needs that fix now.");
    }
    if person {
        text.push_str("\nFor a check that needs a person: prepare everything up to the step only they can do, ask for exactly that with wt status needs-human, and record their own words.");
    }
    text.push_str(
        "\nAlready recorded? Then there is nothing to do: wt owed shows what is still open.",
    );
    text
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use wt_core::provided::{Provided, parse_answer};

    use super::*;

    const NOON: i64 = 1_795_521_600_000;

    #[test]
    fn the_prompt_groups_due_checks_by_pull_request_with_their_commands() {
        let mut mirror = Provided {
            source: "relay".into(),
            ..Provided::default()
        };
        mirror.track("one", None, 7, NOON);
        mirror.track("one", None, 8, NOON);
        let answer = parse_answer(
            r#"{"prs":[
            {"pr":7,"stage":"staging","checks":[
              {"id":"config","what":"Confirm the variable is set\n1. open the dashboard","holds":true,
               "pass":"relay pass 7 config","fail":"relay fail 7 config"},
              {"id":"look","what":"Read the banner","by":"person","pass":"relay pass 7 look --quote \"<their words>\""},
              {"id":"calls","what":"Call test","by":"automatic"},
              {"id":"old","what":"Closed","state":"done"}]},
            {"pr":8,"stage":"production","checks":[
              {"id":"reported","what":"Export is blank","state":"broken","evidence":"zero bytes","fix":"relay fixed-by 8 <fix>"}]}]}"#,
        )
        .unwrap();
        let asked: BTreeSet<u64> = [7, 8].into();
        mirror.apply(&answer, &asked, NOON);
        let state = serde_json::json!({ "provided": mirror });
        let (provided, items) = due_items(&state, "one", NOON);
        assert_eq!(
            items.len(),
            3,
            "the automatic and the closed check ask nobody"
        );
        let text = prompt(&provided, &items);
        let expected = "[wt] Checks relay lists for work this worktree merged are due. relay keeps their results: record each one with the command under it, not with wt done.\n\
\n\
#7, run in staging:\n\
- config (holds the next release)\n  Confirm the variable is set\n  1. open the dashboard\n  pass: relay pass 7 config\n  fail: relay fail 7 config\n\
- look (needs a person)\n  Read the banner\n  pass: relay pass 7 look --quote \"<their words>\"\n\
\n\
#8, run in production:\n\
- reported (recorded broken, needs a fix)\n  Export is blank\n  What went wrong: zero bytes\n  fix: relay fixed-by 8 <fix>\n\
\n\
If a check fails, record the failure, fix it from this worktree (wt next), link the fix with the command the failed check then shows in wt owed, and check again when wt says the fix is deployed. A check already recorded broken needs that fix now.\n\
For a check that needs a person: prepare everything up to the step only they can do, ask for exactly that with wt status needs-human, and record their own words.\n\
Already recorded? Then there is nothing to do: wt owed shows what is still open.";
        assert_eq!(text, expected);
    }

    #[test]
    fn a_prompt_carries_only_the_checks_its_fire_is_for() {
        let mut mirror = Provided::default();
        mirror.track("one", None, 7, NOON);
        let asked: BTreeSet<u64> = [7].into();
        let read = |mirror: &mut Provided, json: &str, at: i64| {
            mirror.apply(&parse_answer(json).unwrap(), &asked, at);
        };
        read(
            &mut mirror,
            r#"{"prs":[{"pr":7,"stage":"staging","checks":[{"id":"a","what":"x"}]}]}"#,
            NOON,
        );
        let key = |mirror: &Provided, id: &str| {
            let entry = mirror.get(7).unwrap();
            let check = entry.checks.iter().find(|check| check.id == id).unwrap();
            format!(
                "wt.provided:one::7:{id}:{}",
                check.round(entry.stage).unwrap()
            )
        };
        let first = key(&mirror, "a");
        // A second check comes due after the fire for the first was queued.
        read(
            &mut mirror,
            r#"{"prs":[{"pr":7,"stage":"staging","checks":[{"id":"a","what":"x"},{"id":"b","what":"y"}]}]}"#,
            NOON + 1000,
        );
        let sent = |mirror: &Provided, keys: &[String]| -> Vec<String> {
            let state = serde_json::json!({ "provided": mirror });
            let (provided, items) = due_items(&state, "one", NOON + 2000);
            for_fire(&provided, items, keys)
                .iter()
                .map(|item| item.provided.as_ref().unwrap().check_id.clone().unwrap())
                .collect()
        };
        assert_eq!(sent(&mirror, std::slice::from_ref(&first)), ["a"]);
        assert_eq!(sent(&mirror, &[key(&mirror, "b")]), ["b"]);
        // Recorded since: the fire's check is no longer due, and the
        // other is not sent in its place.
        read(
            &mut mirror,
            r#"{"prs":[{"pr":7,"stage":"staging","checks":[{"id":"a","what":"x","state":"done"},{"id":"b","what":"y"}]}]}"#,
            NOON + 3000,
        );
        assert!(sent(&mirror, &[first]).is_empty());
    }

    #[test]
    fn nothing_due_is_nothing_to_send() {
        let mut mirror = Provided::default();
        mirror.track("one", None, 7, NOON);
        let (_, items) = due_items(&serde_json::json!({ "provided": mirror }), "one", NOON);
        assert!(
            items.is_empty(),
            "an unlisted merge waits; nobody is prompted"
        );
    }
}
