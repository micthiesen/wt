//! `wt routines`: the scheduled routines, from their durable records, so it
//! answers whether or not an engine runs.

use std::io::Write;

use anyhow::{Result, bail};
use clap::{Args, Subcommand};
use serde::Serialize;
use wt_app_core::context::AppContext;
use wt_config::{AutomationDef, RoutineDef};
use wt_core::{
    routine::{RoutineRecord, RoutineRun, RoutineState, RunRow, describe},
    watch::{LocalClock, describe_instant},
};
use wt_ops::routines::local_offset;
use wt_tui::RoutineChange;

use super::automations::{ENGINE_WHERE, ago, clock, engine_running, now_ms};

const NOTE_CHARS: usize = 1000;

#[derive(Debug, Clone, Args, Default)]
#[command(
    args_conflicts_with_subcommands = true,
    after_help = "A routine is an [[automations]] rule with on = \"schedule\"; each run starts an agent in a new worktree. The README links the reference of its keys."
)]
pub struct RoutinesArgs {
    #[command(subcommand)]
    pub command: Option<RoutinesCommand>,
    /// Print every routine with its record, runs included, as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Subcommand)]
pub enum RoutinesCommand {
    /// Show one routine's settings and its last runs.
    Show {
        /// The rule's `id`.
        #[arg(value_name = "ID")]
        id: String,
    },
    /// Run a routine now, even one that is paused or stopped. Refused while
    /// its last run is not finished.
    Run {
        /// The rule's `id`.
        #[arg(value_name = "ID")]
        id: String,
    },
    /// Stop scheduling a routine until it is resumed. A run already at work
    /// goes on.
    Pause {
        /// The rule's `id`.
        #[arg(value_name = "ID")]
        id: String,
    },
    /// Schedule a routine again after a pause, or after failed runs stopped
    /// it. What it missed is not made up.
    Resume {
        /// The rule's `id`.
        #[arg(value_name = "ID")]
        id: String,
    },
    /// From a run's own session: leave a note that later runs of the routine
    /// are given. Replaces the run's earlier note.
    Note {
        /// What this run covered or left, so the next one does not repeat it.
        #[arg(value_name = "TEXT", required = true, trailing_var_arg = true)]
        text: Vec<String>,
    },
}

pub async fn run(ctx: &AppContext, args: &RoutinesArgs) -> Result<i32> {
    let out = &mut std::io::stdout();
    match &args.command {
        None => list(ctx, args.json, out).await,
        Some(RoutinesCommand::Show { id }) => show(ctx, id, out).await,
        Some(RoutinesCommand::Run { id }) => {
            let engine = engine_running(ctx).await;
            run_now(ctx, id, engine, out).await
        }
        Some(RoutinesCommand::Pause { id }) => {
            configured(ctx, id)?;
            let done = wt_ops::routines::set(ctx, id, RoutineChange::Pause, None).await?;
            writeln!(out, "{done}")?;
            Ok(0)
        }
        Some(RoutinesCommand::Resume { id }) => {
            configured(ctx, id)?;
            let done = wt_ops::routines::set(ctx, id, RoutineChange::Resume, None).await?;
            writeln!(out, "{done}")?;
            Ok(0)
        }
        Some(RoutinesCommand::Note { text }) => {
            note(ctx, super::watch::agent().as_deref(), &text.join(" "), out).await
        }
    }
}

async fn change<R: Send + 'static>(
    ctx: &AppContext,
    id: &str,
    change: impl FnOnce(&mut RoutineRecord, i64) -> R + Send + 'static,
) -> Result<R> {
    let id = id.to_owned();
    ctx.database
        .call(move |store| Ok(store.change_routine(&id, |record| change(record, now_ms()))?))
        .await
}

/// The routine configured under `id`.
fn configured<'a>(ctx: &'a AppContext, id: &str) -> Result<(&'a AutomationDef, &'a RoutineDef)> {
    if let Some(found) = ctx.config.routines().find(|(rule, _)| rule.id == id) {
        return Ok(found);
    }
    let known: Vec<&str> = ctx
        .config
        .routines()
        .map(|(rule, _)| rule.id.as_str())
        .collect();
    if let Some(skipped) = ctx
        .config
        .skipped_routines
        .iter()
        .find(|skipped| skipped.id == id)
    {
        bail!("{id} is not loaded: {}", skipped.problem);
    }
    if known.is_empty() {
        bail!("no routine is configured");
    }
    bail!(
        "no routine {id}; the configured ones are {}",
        known.join(", ")
    )
}

/// What the state says of an open run's worktree. Whether it landed is the
/// engine's to find out, which then ends the run.
fn row(state: &serde_json::Value, run: &RoutineRun) -> RunRow {
    let work = wt_store::stored_work_status(state, &run.slug).and_then(|work| work.to_core());
    RunRow {
        state: work.map(|work| work.state),
        merging: !state["slugs"][&run.slug]["babysat"].is_null(),
        ..RunRow::default()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Listed<'a> {
    id: &'a str,
    schedule: &'a str,
    auto_merge: bool,
    next_ms: Option<i64>,
    state: RoutineState,
    detail: String,
    record: RoutineRecord,
}

async fn listed<'a>(ctx: &'a AppContext, now: i64) -> Result<Vec<Listed<'a>>> {
    let state = ctx
        .database
        .call(|store| Ok(store.read_wt_state()?))
        .await?;
    let mut records = wt_store::stored_routines(&state);
    let at_work = records
        .values()
        .filter(|record| {
            let row = record.open_run().map(|run| row(&state, run));
            record.occupies(row.as_ref(), now)
        })
        .count();
    Ok(ctx
        .config
        .routines()
        .filter_map(|(rule, routine)| {
            let mut record = records.remove(&rule.id).unwrap_or_default();
            // As the engine will on its next pass.
            record.adopt(&routine.schedule, now);
            let standing =
                record.standing(&rule.id, &routine.times()?, at_work, now, &local_offset);
            let row = record.open_run().map(|run| row(&state, run));
            let asks = record.asks(|slug| {
                wt_store::stored_work_status(&state, slug)
                    .and_then(|work| work.to_core())
                    .is_some_and(|work| work.state == wt_core::WorkState::NeedsHuman)
            });
            let (now_state, detail) = describe(&record, &standing, row.as_ref(), asks);
            Some(Listed {
                id: &rule.id,
                schedule: &routine.schedule,
                auto_merge: routine.auto_merge,
                next_ms: standing.next_ms,
                state: now_state,
                detail,
                record,
            })
        })
        .collect())
}

/// `merged (#12) 2d ago`, or how far a run that is not over has come.
fn run_words(run: &RoutineRun, now: i64) -> String {
    let pr = run.pr.map(|pr| format!(" (#{pr})")).unwrap_or_default();
    match (run.outcome, run.started_ms) {
        (Some(outcome), _) => format!(
            "{}{pr} {} ago",
            outcome.text(),
            ago(now - run.ended_ms.unwrap_or(run.due_ms))
        ),
        (None, Some(started)) => format!("started {} ago{pr}", ago(now - started)),
        (None, None) => format!("starting, due {} ago", ago(now - run.due_ms)),
    }
}

async fn list(ctx: &AppContext, json: bool, out: &mut dyn Write) -> Result<i32> {
    let now = now_ms();
    let routines = listed(ctx, now).await?;
    if json {
        writeln!(out, "{}", serde_json::to_string_pretty(&routines)?)?;
        return Ok(0);
    }
    let skipped = &ctx.config.skipped_routines;
    if routines.is_empty() && skipped.is_empty() {
        writeln!(
            out,
            "no routines are configured: add an [[automations]] rule with on = \"schedule\""
        )?;
        return Ok(0);
    }
    if !engine_running(ctx).await {
        writeln!(out, "nothing runs routines now: {ENGINE_WHERE}")?;
    } else if let Some(paused) = globally_paused(ctx, now).await? {
        writeln!(out, "{paused}")?;
    }
    let names = routines
        .iter()
        .map(|one| one.id)
        .chain(skipped.iter().map(|one| one.id.as_str()));
    let width = names.map(str::len).max().unwrap_or(0);
    for one in &routines {
        writeln!(out, "{:width$}  {}", one.id, line(one, clock(now)))?;
    }
    for one in skipped {
        let (state, problem) = (RoutineState::NotLoaded.text(), &one.problem);
        writeln!(out, "{:width$}  {state}  {problem}", one.id)?;
    }
    Ok(0)
}

fn line(one: &Listed<'_>, clock: LocalClock) -> String {
    let mut parts = Vec::new();
    if let Some(next) = one.next_ms {
        parts.push(format!("next {}", describe_instant(next, clock)));
    }
    let last = one.record.runs.iter().rev().find(|run| !run.open());
    parts.push(last.map_or_else(
        || "no runs yet".to_owned(),
        |run| run_words(run, clock.now_ms),
    ));
    if !one.detail.is_empty() {
        parts.push(one.detail.clone());
    }
    format!("{:10}  {}", one.state.text(), parts.join(" · "))
}

async fn globally_paused(ctx: &AppContext, now: i64) -> Result<Option<String>> {
    let state = ctx
        .database
        .call(|store| Ok(store.read_wt_state()?))
        .await?;
    Ok(wt_store::stored_global_pause(&state)
        .active(now)
        .then(|| "automations are paused, so no routine starts: wt automations resume".to_owned()))
}

async fn show(ctx: &AppContext, id: &str, out: &mut dyn Write) -> Result<i32> {
    let (_, routine) = configured(ctx, id)?;
    let now = now_ms();
    let routines = listed(ctx, now).await?;
    let Some(one) = routines.iter().find(|one| one.id == id) else {
        bail!("no routine {id}");
    };
    writeln!(out, "{id}  {}", line(one, clock(now)))?;
    writeln!(out, "  schedule: {}", one.schedule)?;
    let merges = if routine.auto_merge {
        let paths = if routine.merge_paths.is_empty() {
            String::new()
        } else {
            format!(", only {}", routine.merge_paths.join(" "))
        };
        format!(
            "itself, when low risk and checks pass (up to {} lines{paths})",
            routine.merge_max_lines
        )
    } else {
        "a person".to_owned()
    };
    writeln!(out, "  merged by: {merges}")?;
    writeln!(out, "  time limit: {}h", routine.max_hours)?;
    if one.record.runs.is_empty() {
        writeln!(out, "  no runs yet")?;
    }
    for run in one.record.runs.iter().rev() {
        writeln!(out, "  {}: {}", run.slug, run_words(run, now))?;
        if let Some(reason) = &run.reason {
            writeln!(out, "    result: {reason}")?;
        }
        if let Some(note) = &run.note {
            writeln!(out, "    note for later runs: {note}")?;
        }
    }
    Ok(0)
}

async fn run_now(ctx: &AppContext, id: &str, engine: bool, out: &mut dyn Write) -> Result<i32> {
    configured(ctx, id)?;
    if let Err(error) = wt_ops::routines::set(ctx, id, RoutineChange::Run, None).await {
        eprintln!("{error:#}");
        return Ok(1);
    }
    let when = if !engine {
        format!("when an engine runs: {ENGINE_WHERE}")
    } else if let Some(paused) = globally_paused(ctx, now_ms()).await? {
        format!("later: {paused}")
    } else {
        "in a few seconds; wt routines shows it".to_owned()
    };
    writeln!(out, "✓ {id} starts {when}")?;
    Ok(0)
}

async fn note(
    ctx: &AppContext,
    agent: Option<&str>,
    text: &str,
    out: &mut dyn Write,
) -> Result<i32> {
    let text = wt_core::sanitize_terminal_text(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if text.is_empty() || text.chars().count() > NOTE_CHARS {
        bail!("a note is 1 to {NOTE_CHARS} characters");
    }
    let state = ctx
        .database
        .call(|store| Ok(store.read_wt_state()?))
        .await?;
    let Some((id, run)) = agent
        .and_then(|slug| wt_store::stored_routine_run(&state, slug))
        .filter(|(_, run)| run.open())
    else {
        bail!("wt routines note is for the session of a routine's run that is not over");
    };
    change(ctx, &id, move |record, _| {
        if let Some(open) = record
            .runs
            .iter_mut()
            .find(|open| open.open() && open.slug == run.slug)
        {
            open.note = Some(text);
        }
    })
    .await?;
    writeln!(out, "✓ later runs of {id} will read this note")?;
    Ok(0)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use wt_app_core::test_support::CommandFixture;
    use wt_core::routine::{DueRun, RoutineOutcome};

    async fn fixture() -> CommandFixture {
        let mut fixture = CommandFixture::new().await.unwrap();
        let mut config = (*fixture.ctx.config).clone();
        config.automations = vec![AutomationDef {
            id: "docs".into(),
            on: wt_config::AutomationTrigger::Schedule,
            routine: Some(RoutineDef {
                schedule: "0 9 * * *".into(),
                prompt: "Fix the docs.".into(),
                model: None,
                max_hours: 3.0,
                auto_merge: false,
                merge_paths: Vec::new(),
                merge_max_lines: 500,
            }),
            ..AutomationDef::default()
        }];
        config.skipped_routines = vec![wt_config::SkippedRoutine {
            id: "bad".into(),
            problem: "schedule is required".into(),
        }];
        fixture.ctx.config = std::sync::Arc::new(config);
        fixture
    }

    async fn said(ctx: &AppContext, command: Option<RoutinesCommand>) -> String {
        let mut out = Vec::new();
        match command {
            None => list(ctx, false, &mut out).await.unwrap(),
            Some(RoutinesCommand::Show { id }) => show(ctx, &id, &mut out).await.unwrap(),
            Some(RoutinesCommand::Run { id }) => run_now(ctx, &id, true, &mut out).await.unwrap(),
            _ => unreachable!(),
        };
        String::from_utf8(out).unwrap()
    }

    #[tokio::test]
    async fn a_run_asked_for_begins_once_and_its_note_reaches_the_listing() {
        let fixture = fixture().await;
        let ctx = &fixture.ctx;
        let listing = said(ctx, None).await;
        assert!(
            listing.contains("bad   not loaded  schedule is required"),
            "{listing}"
        );
        assert!(listing.contains("docs  scheduled   next "), "{listing}");
        assert!(
            run_now(ctx, "bad", true, &mut Vec::new())
                .await
                .unwrap_err()
                .to_string()
                .contains("schedule is required")
        );

        let run = || RoutinesCommand::Run { id: "docs".into() };
        assert!(said(ctx, Some(run())).await.starts_with("✓ docs starts in"));
        assert!(said(ctx, None).await.contains("docs  due now "));
        let begun = change(ctx, "docs", |record, now| {
            let due = DueRun {
                routine: "docs".into(),
                due_ms: record.run_now_ms.unwrap(),
                attempt: 1,
            };
            let run = record.begin(&due, now, || "docs-x".into());
            record.started("docs-x", now);
            run
        })
        .await
        .unwrap();
        assert!(begun.is_some_and(|run| run.by_hand));
        assert_eq!(
            run_now(ctx, "docs", true, &mut Vec::new()).await.unwrap(),
            1
        );

        let out = &mut Vec::new();
        assert!(note(ctx, Some("else"), "text", out).await.is_err());
        note(ctx, Some("docs-x"), "covered\n  the intro", out)
            .await
            .unwrap();
        change(ctx, "docs", |record, now| {
            record.finish("docs-x", RoutineOutcome::Nothing, None, now)
        })
        .await
        .unwrap();
        let shown = said(ctx, Some(RoutinesCommand::Show { id: "docs".into() })).await;
        assert!(shown.contains("docs-x: nothing to do"), "{shown}");
        assert!(
            shown.contains("note for later runs: covered the intro"),
            "{shown}"
        );
        assert!(shown.contains("merged by: a person"), "{shown}");
        fixture.close().await.unwrap();
    }
}
