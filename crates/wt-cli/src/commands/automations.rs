//! `wt automations`: the automation queue as the running engine last saw it.

use std::collections::BTreeSet;

use anyhow::{Result, bail};
use clap::{Args, Subcommand};
use serde::Deserialize;
use wt_core::{
    GlobalPause,
    watch::{Condition, LocalClock},
};

use wt_app_core::context::AppContext;
use wt_sources::automation_source::queue_report_path;

/// The engine rewrites its report at least this often while it runs.
const STALE_AFTER_MS: i64 = 3 * 60 * 1000;

#[derive(Debug, Clone, Args, Default)]
#[command(args_conflicts_with_subcommands = true)]
pub struct AutomationsArgs {
    #[command(subcommand)]
    pub command: Option<AutomationsCommand>,
    /// Print the engine's raw report: pid, paused, error, and queued runs
    /// (rule, target, detail, waiting_for). Rules and triggers are configured
    /// under `[[automations]]`; see docs/automations.md.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Subcommand)]
pub enum AutomationsCommand {
    /// Pause all automations, as the board's `A` does, replacing any pause
    /// already set.
    #[command(after_help = "Examples:
  wt automations pause --until \"tomorrow 09:00\"
  wt automations pause --until 2d --except B4")]
    Pause(PauseArgs),
    /// End the pause, its end time and exceptions with it. What it held
    /// fires now.
    Resume,
}

#[derive(Debug, Clone, Args)]
pub struct PauseArgs {
    /// End the pause by itself then, a time as wt wake reads one (3h, 17:00,
    /// "tomorrow 09:00", 2030-01-15T09:00). Without it the pause lasts until
    /// resumed.
    #[arg(long, value_name = "TIME")]
    pub until: Option<String>,
    /// Leave this worktree's automations running, by slug or ID; repeat or
    /// list several.
    #[arg(long, value_name = "SLUG|ID", num_args = 1..)]
    pub except: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct Report {
    pid: u32,
    updated_at_ms: i64,
    error: Option<String>,
    queued: Vec<Queued>,
}

#[derive(Debug, Deserialize)]
struct Queued {
    rule: String,
    target: String,
    detail: String,
    queued_at_ms: i64,
    waiting_for: String,
}

pub async fn run(ctx: &AppContext, args: &AutomationsArgs) -> Result<i32> {
    match &args.command {
        Some(AutomationsCommand::Pause(pause)) => return run_pause(ctx, pause).await,
        Some(AutomationsCommand::Resume) => return run_resume(ctx).await,
        None => {}
    }
    let path = queue_report_path(&ctx.config);
    let raw = match tokio::fs::read_to_string(&path).await {
        Ok(raw) => raw,
        // Watches run with no rule configured, so only a repository whose
        // engine never ran has nothing to say.
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && ctx.config.automations.is_empty() =>
        {
            println!("no automations are configured");
            return Ok(0);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            println!("automations have not run for this repository yet: {ENGINE_WHERE}");
            return Ok(1);
        }
        Err(error) => return Err(error.into()),
    };
    if args.json {
        println!("{raw}");
        return Ok(0);
    }
    let report: Report = serde_json::from_str(&raw)?;
    let now = now_ms();
    let state = ctx
        .database
        .call(|store| Ok(store.read_wt_state()?))
        .await?;
    let pause = wt_store::stored_global_pause(&state);
    let alive = wt_ops::events::pid_alive(report.pid);
    let age = now.saturating_sub(report.updated_at_ms);
    if !alive || age > STALE_AFTER_MS {
        println!(
            "automations are not running: the last report (pid {}) is {} old{}. Start the wt service (wt service start) or open a wt board for this repository to resume them",
            report.pid,
            ago(age),
            if alive {
                ""
            } else {
                " and that process has exited"
            }
        );
    } else if pause.active(now) {
        println!(
            "automations are {} (pid {})",
            paused_words(&pause, &wt_store::last_worktree_ids(&state), clock(now)),
            report.pid
        );
    } else {
        println!(
            "automations are running (pid {}, checked {} ago)",
            report.pid,
            ago(age)
        );
    }
    if let Some(error) = &report.error {
        println!("error: {error}");
    }
    if report.queued.is_empty() {
        println!("nothing queued");
    } else {
        println!("{} queued:", report.queued.len());
    }
    for fire in &report.queued {
        println!(
            "  {} for {}: waiting for {} (queued {} ago)",
            fire.rule,
            fire.target,
            fire.waiting_for,
            ago(now.saturating_sub(fire.queued_at_ms))
        );
        if !fire.detail.is_empty() {
            println!("    {}", fire.detail);
        }
    }
    let delivery = tokio::fs::read_to_string(wt_sources::mcp_delivery::report_path(&ctx.config))
        .await
        .ok();
    for line in wt_sources::mcp_delivery::doctor_lines(
        &ctx.config.automations,
        delivery.as_deref(),
        now,
        wt_ops::events::pid_alive,
    ) {
        println!("{line}");
    }
    if ctx
        .config
        .automations
        .iter()
        .any(|rule| !rule.filter.is_empty())
    {
        for line in wt_sources::mcp_delivery::filter_lines(&ctx.config.automations, &state, now) {
            println!("{line}");
        }
    }
    Ok(0)
}

async fn run_pause(ctx: &AppContext, args: &PauseArgs) -> Result<i32> {
    let clock = clock(now_ms());
    let until_ms = args
        .until
        .as_deref()
        .map(|until| until_time(until, clock))
        .transpose()?;
    let mut except = BTreeSet::new();
    if !args.except.is_empty() {
        let inventory = wt_ops::commands::resolve::Inventory::read(ctx).await?;
        for name in &args.except {
            except.insert(inventory.resolve(Some(name))?.target.slug().to_owned());
        }
    }
    let pause = GlobalPause {
        paused: true,
        until_ms,
        except,
    };
    let written = pause.clone();
    let state = ctx
        .database
        .call(move |store| {
            store.pause_global_automations(&written)?;
            Ok(store.read_wt_state()?)
        })
        .await?;
    println!(
        "✓ automations {}; wt automations resume ends it",
        paused_words(&pause, &wt_store::last_worktree_ids(&state), clock)
    );
    Ok(0)
}

async fn run_resume(ctx: &AppContext) -> Result<i32> {
    let now = now_ms();
    let held = ctx
        .database
        .call(move |store| Ok(store.resume_global_automations(now)?))
        .await?;
    println!(
        "{}",
        if held {
            "✓ automations resumed; what the pause held fires now"
        } else {
            "automations were not paused"
        }
    );
    Ok(0)
}

/// `--until` read as `wt wake` reads a time.
fn until_time(text: &str, clock: LocalClock) -> Result<i64> {
    let cond = wt_core::watch::parse(text, clock)
        .map_err(|error| anyhow::anyhow!("--until {}: {}", error.arg, error.problem))?;
    match cond.cond {
        Condition::At { at_ms } if cond.delay.is_none() => Ok(at_ms),
        _ => bail!(
            "--until takes a time, as wt wake reads one: 3h, 17:00, \"tomorrow 09:00\" or 2030-01-15T09:00"
        ),
    }
}

/// `paused until 09:00AM tomorrow, except B4 my-slug`.
fn paused_words(
    pause: &GlobalPause,
    ids: &std::collections::BTreeMap<String, wt_core::WorktreeId>,
    clock: LocalClock,
) -> String {
    let mut words = String::from("paused");
    if let Some(until) = pause.until_ms {
        words.push_str(" until ");
        words.push_str(&wt_core::watch::describe_instant(until, clock));
    }
    if !pause.except.is_empty() {
        let names = pause
            .except
            .iter()
            .map(|slug| wt_core::worktree_display_name(ids.get(slug).copied(), slug))
            .collect::<Vec<_>>();
        words.push_str(", except ");
        words.push_str(&names.join(", "));
    }
    words
}

fn clock(now_ms: i64) -> LocalClock {
    LocalClock {
        now_ms,
        utc_offset_minutes: u64::try_from(now_ms)
            .ok()
            .and_then(wt_app_core::display_time::local_utc_offset_minutes)
            .unwrap_or(0),
    }
}

/// Whether an engine is evaluating this repository now: the wt service
/// holds its lock, or an engine's report (an in-process board's, or the
/// service's) names a live process and is recent.
pub(crate) async fn engine_running(ctx: &AppContext) -> bool {
    let paths = super::service::ServicePaths::new(&ctx.home, &ctx.config.repo_id);
    if super::service::lock_held(&paths).await {
        return true;
    }
    let Ok(raw) = tokio::fs::read_to_string(queue_report_path(&ctx.config)).await else {
        return false;
    };
    serde_json::from_str::<Report>(&raw).is_ok_and(|report| {
        wt_ops::events::pid_alive(report.pid)
            && now_ms().saturating_sub(report.updated_at_ms) <= STALE_AFTER_MS
    })
}

/// Where the engine runs, for messages that say nothing runs it now.
pub(crate) const ENGINE_WHERE: &str = "the engine runs in the wt service (wt service start), or in an open wt board run with WT_SERVICE=off";

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

pub(super) fn ago(ms: i64) -> String {
    wt_core::age(ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOON: i64 = 1_795_521_600_000;
    const CLOCK: LocalClock = LocalClock {
        now_ms: NOON,
        utc_offset_minutes: 0,
    };

    #[test]
    fn the_listing_says_until_when_and_except_whom() {
        let ids = [("kept".to_owned(), wt_core::parse_worktree_id("B4").unwrap())].into();
        let pause = GlobalPause {
            paused: true,
            until_ms: Some(NOON + 3 * 3_600_000),
            except: ["kept".to_owned(), "gone".to_owned()].into(),
        };
        assert_eq!(
            paused_words(&pause, &ids, CLOCK),
            "paused until 03:00PM, except gone, B4 kept"
        );
        assert_eq!(
            paused_words(&GlobalPause::toggled(true), &ids, CLOCK),
            "paused"
        );
    }

    #[test]
    fn until_takes_a_time_as_wt_wake_reads_one() {
        assert_eq!(until_time("3h", CLOCK).unwrap(), NOON + 3 * 3_600_000);
        assert!(until_time("merged", CLOCK).is_err());
        assert!(until_time("2020-01-01T09:00", CLOCK).is_err());
    }
}
