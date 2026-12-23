use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use serde_json::json;
use wt_app_core::{context::AppContext, dev};
use wt_dev::{
    DevServerStatus, DevStartOptions, DevWorktree, ReadyOutcome, WaitOutcome, describe_args,
};
use wt_ops::commands::resolve::{WorktreeIds, resolve_worktree, worktree_ids, worktree_label};

const SLOT_FULL: i32 = 75;

#[derive(Debug, Clone, Args)]
pub struct DevArgs {
    #[command(subcommand)]
    pub command: DevCommand,
}

#[derive(Debug, Clone, Subcommand)]
pub enum DevCommand {
    /// Start (or join) this worktree's supervised dev server.
    #[command(
        after_help = "Also restarts a running server; a launch still starting is joined, not restarted. Exit 75 means every slot (`[dev_server] max_concurrent`) is taken: queue with `--wait` instead of stopping another worktree's server.

Words after `--` are passed to the configured command, each as one argument, and kept for later starts, resets and crash restarts until `stop`. A server already up with other arguments is not replaced: stop it first.

Examples:
  wt dev start --wait
  wt dev start --wait -- --postgrest
  wt dev status --all"
    )]
    Start {
        /// The worktree, by slug, branch or ID (default: the current one).
        slug: Option<String>,
        /// Queue for a slot when all are taken, then wait until the server
        /// listens and `[dev_server] health_command` passes.
        #[arg(long)]
        wait: bool,
        /// With --wait: give up after this many seconds in all, with exit 75
        /// while still queued and 1 once started (default: 1800).
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<u64>,
        /// Reset the project state first, as `reset` does.
        #[arg(long)]
        rebuild: bool,
        /// Extra arguments for the dev command (default: the ones it last
        /// started with).
        #[arg(last = true, value_name = "ARGS")]
        args: Vec<String>,
    },
    /// Stop, reset project state, then start the server.
    #[command(
        after_help = "Keeps the server's extra arguments; words after `--` replace them. Exit 75 as for `start`. Exit 1, with nothing reset, when the stop hook fails."
    )]
    Reset {
        /// The worktree, by slug, branch or ID (default: the current one).
        slug: Option<String>,
        /// Queue for a slot when all are taken, then wait until the server
        /// listens and `[dev_server] health_command` passes.
        #[arg(long)]
        wait: bool,
        /// With --wait: give up after this many seconds in all, with exit 75
        /// while still queued and 1 once started (default: 1800).
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<u64>,
        /// Extra arguments for the dev command (default: the ones it last
        /// started with).
        #[arg(last = true, value_name = "ARGS")]
        args: Vec<String>,
    },
    /// Stop this worktree's dev server, keeping its port reserved and
    /// forgetting its extra arguments.
    Stop {
        /// The worktree, by slug, branch or ID (default: the current one).
        slug: Option<String>,
    },
    /// Show server state, optionally for the fleet.
    Status {
        /// The worktree, by slug, branch or ID (default: the current one).
        slug: Option<String>,
        /// The fleet: slots in use, every server, the wait queue and the
        /// machine's load. Works from anywhere.
        #[arg(long)]
        all: bool,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Inspect or reprioritize the fleet wait queue.
    Queue {
        /// The queued worktree to move, by slug, branch or ID.
        slug: Option<String>,
        /// Move it ahead of every ordinary waiter, for this wait only. Not
        /// for your own worktree: ask the manager instead.
        #[arg(long, conflicts_with = "normal")]
        first: bool,
        /// Give its place back: an ordinary waiter again.
        #[arg(long)]
        normal: bool,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show recent supervisor output.
    Logs {
        /// The worktree, by slug, branch or ID (default: the current one).
        slug: Option<String>,
        /// How many trailing lines to show.
        #[arg(long, short = 'n', visible_alias = "tail", default_value_t = 200)]
        lines: u32,
    },
}

/// Entry point used by the hidden tmux-owned process. The supervisor is
/// resolved back to the current inventory so argv cannot name an arbitrary
/// directory for the child command.
#[derive(Debug, Clone, Args)]
pub struct DevSupervisorArgs {
    #[arg(long)]
    pub slug: String,
    #[arg(long)]
    pub path: String,
    #[arg(long)]
    pub port: u16,
}

pub async fn run_supervisor_command(context: &AppContext, args: &DevSupervisorArgs) -> Result<i32> {
    let record = resolve_worktree(context, Some(&args.slug)).await?;
    if record.target.path != args.path {
        bail!(
            "dev supervisor path no longer matches worktree {}",
            args.slug
        );
    }
    let service = dev::service(context)?;
    service
        .run_supervisor(
            &DevWorktree::from(&record),
            args.port,
            context.cancellation.clone(),
        )
        .await?;
    Ok(0)
}

pub async fn run(context: &AppContext, args: &DevArgs) -> Result<i32> {
    match &args.command {
        DevCommand::Start {
            slug,
            wait,
            timeout,
            rebuild,
            args,
        } => run_start(context, slug.as_deref(), *wait, *timeout, *rebuild, args).await,
        DevCommand::Reset {
            slug,
            wait,
            timeout,
            args,
        } => run_start(context, slug.as_deref(), *wait, *timeout, true, args).await,
        DevCommand::Stop { slug } => {
            let record = resolve_worktree(context, slug.as_deref()).await?;
            let service = dev::service(context)?;
            let port = wt_ops::host_cleanup::stored_dev_port(context, record.target.slug()).await;
            let stopped = service
                .stop(&DevWorktree::from(&record), &context.cancellation)
                .await;
            for warning in
                wt_ops::host_cleanup::after_dev_stop(context, record.target.slug(), port).await
            {
                eprintln!("warning: {warning}");
            }
            stopped?;
            println!(
                "stopped dev server for {}",
                worktree_label(context, record.target.slug()).await
            );
            Ok(0)
        }
        DevCommand::Status {
            slug,
            all,
            json: as_json,
        } => run_status(context, slug.as_deref(), *all, *as_json).await,
        DevCommand::Queue {
            slug,
            first,
            normal,
            json: as_json,
        } => run_queue(context, slug.as_deref(), *first, *normal, *as_json).await,
        DevCommand::Logs { slug, lines } => {
            let record = resolve_worktree(context, slug.as_deref()).await?;
            match dev::service(context)?
                .logs(
                    record.target.slug(),
                    (*lines).clamp(1, 5000),
                    &context.cancellation,
                )
                .await?
            {
                Some(logs) => print!("{logs}"),
                None => println!(
                    "no dev-server logs for {}",
                    worktree_label(context, record.target.slug()).await
                ),
            }
            Ok(0)
        }
    }
}

async fn run_start(
    context: &AppContext,
    slug: Option<&str>,
    wait: bool,
    timeout_seconds: Option<u64>,
    rebuild: bool,
    args: &[String],
) -> Result<i32> {
    let args = (!args.is_empty()).then(|| args.to_vec());
    let record = resolve_worktree(context, slug).await?;
    let worktree = DevWorktree::from(&record);
    let service = dev::service(context)?;
    let timeout = Duration::from_secs(timeout_seconds.unwrap_or(1800).max(1));
    let deadline = tokio::time::Instant::now() + timeout;
    let stopped_port = if rebuild {
        wt_ops::host_cleanup::stored_dev_port(context, &worktree.slug).await
    } else {
        None
    };
    let started_sha = if rebuild {
        None
    } else {
        service
            .status(&worktree.slug, &worktree.path, &context.cancellation)
            .await?
            .rebased_since
    };
    let outcome = loop {
        if wait {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let outcome = service
                .wait_for_slot(&worktree.slug, remaining, &context.cancellation, |rank| {
                    eprintln!("waiting for dev-server slot, queue position {}", rank + 1)
                })
                .await?;
            if outcome == WaitOutcome::TimedOut {
                eprintln!("no dev-server slot after {}s", timeout.as_secs());
                return Ok(SLOT_FULL);
            }
        }
        let result = if rebuild {
            service
                .reset(&worktree, args.clone(), &context.cancellation)
                .await
        } else {
            let options = DevStartOptions {
                args: args.clone(),
                ..DevStartOptions::default()
            };
            service
                .start(&worktree, options, &context.cancellation)
                .await
        };
        if rebuild && !matches!(&result, Err(wt_dev::DevServerError::SlotFull { .. })) {
            for warning in
                wt_ops::host_cleanup::after_dev_stop(context, &worktree.slug, stopped_port).await
            {
                eprintln!("warning: {warning}");
            }
        }
        match result {
            Ok(outcome) => {
                if wait {
                    service.clear_waiter(&worktree.slug).await?;
                }
                break outcome;
            }
            Err(wt_dev::DevServerError::SlotFull { .. }) if wait => continue,
            Err(error @ wt_dev::DevServerError::SlotFull { .. }) => {
                eprintln!(
                    "{error}. Run `wt dev start --wait` to queue; do not stop another worktree's server."
                );
                return Ok(SLOT_FULL);
            }
            Err(error) => {
                if wait {
                    service.clear_waiter(&worktree.slug).await?;
                }
                if let wt_dev::DevServerError::ArgsDiffer {
                    running, requested, ..
                } = &error
                {
                    eprintln!(
                        "the dev server for {} is up with {}; to start it with {}, stop it first: wt dev stop {}",
                        worktree_label(context, &worktree.slug).await,
                        describe_args(running),
                        describe_args(requested),
                        worktree.slug
                    );
                    return Ok(1);
                }
                return Err(error.into());
            }
        }
    };
    let (port, url, adopted) = match outcome {
        wt_dev::DevStartOutcome::Started { port, url } => (port, url, false),
        wt_dev::DevStartOutcome::Adopted { port, url } => (port, url, true),
    };
    if !wait {
        println!(
            "{} dev server for {}",
            if adopted { "joining" } else { "launching" },
            worktree_label(context, &worktree.slug).await
        );
        println!("port: {port}\nurl:  {url}");
        println!(
            "still starting; use `wt dev start {} --wait` to block until ready",
            worktree.slug
        );
        return Ok(0);
    }
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    match service
        .wait_ready(&worktree, remaining, &context.cancellation)
        .await?
    {
        ReadyOutcome::Ready { health } => {
            if started_sha == Some(true) {
                eprintln!(
                    "warning: the environment last started before a rebase; `wt dev reset {}` rebuilds it",
                    worktree.slug
                );
            }
            println!(
                "dev server ready for {}\nport: {port}\nurl:  {url}",
                worktree_label(context, &worktree.slug).await
            );
            if let Some(health) = health {
                println!("health: {}", health.message);
            }
            Ok(0)
        }
        ReadyOutcome::Crashed => {
            eprintln!(
                "dev server crashed; inspect `wt dev logs {}`",
                worktree.slug
            );
            Ok(1)
        }
        ReadyOutcome::Timeout => {
            eprintln!(
                "dev server not ready after {}s; inspect `wt dev logs {}`",
                timeout.as_secs(),
                worktree.slug
            );
            Ok(1)
        }
        ReadyOutcome::Unhealthy(health) => {
            eprintln!("dev server health check failed: {}", health.message);
            Ok(1)
        }
    }
}

async fn run_status(
    context: &AppContext,
    slug: Option<&str>,
    all: bool,
    as_json: bool,
) -> Result<i32> {
    let service = dev::service(context)?;
    if all {
        let records = context.repository.inventory(&context.cancellation).await?;
        let ids = worktree_ids(context).await?;
        let records = records
            .into_iter()
            .filter(|record| !record.is_main)
            .collect::<Vec<_>>();
        let worktrees = records.iter().map(DevWorktree::from).collect::<Vec<_>>();
        let snapshot = service
            .status_all(&worktrees, &context.cancellation)
            .await?;
        let mut rows = Vec::new();
        for (record, row) in records.iter().zip(snapshot.worktrees.iter()) {
            let health = if row.status.as_ref().is_some_and(|status| status.running) {
                service
                    .health(&DevWorktree::from(record), &context.cancellation)
                    .await?
            } else {
                None
            };
            rows.push(json!({"slug":record.target.slug(),"id":ids.get(record.target.slug()),"branch":record.target.branch,"status":row.status,"error":row.error,"health":health}));
        }
        let value = json!({"worktrees":rows,"slots":snapshot.slots,"queue":snapshot.slots.waiters});
        if as_json {
            println!("{}", serde_json::to_string_pretty(&value)?);
        } else {
            for row in &rows {
                print_status_row(row);
            }
            if let Some(limit) = snapshot.slots.limit {
                println!(
                    "slots: {}/{} used",
                    limit.saturating_sub(snapshot.slots.free.unwrap_or(0)),
                    limit
                );
            }
            print_queue(&snapshot.slots.waiters, &ids);
        }
    } else {
        let record = resolve_worktree(context, slug).await?;
        let id = wt_ops::commands::resolve::stored_worktree_ids(context)
            .await
            .get(record.target.slug())
            .copied();
        let status = service
            .status(
                record.target.slug(),
                std::path::Path::new(&record.target.path),
                &context.cancellation,
            )
            .await?;
        let health = if status.running {
            service
                .health(&DevWorktree::from(&record), &context.cancellation)
                .await?
        } else {
            None
        };
        if as_json {
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &json!({"slug":record.target.slug(),"id":id,"branch":record.target.branch,"status":status,"health":health})
                )?
            );
        } else {
            print_status(
                &wt_core::worktree_display_name(id, record.target.slug()),
                record.target.slug(),
                &status,
            );
            if let Some(health) = health {
                println!("health: {}", health.message);
            }
        }
    }
    Ok(0)
}

async fn run_queue(
    context: &AppContext,
    slug: Option<&str>,
    first: bool,
    normal: bool,
    as_json: bool,
) -> Result<i32> {
    let service = dev::service(context)?;
    if first || normal {
        // Resolve like every other dev subcommand, so a branch or unique
        // prefix names the waiter and the self-promotion check compares slugs.
        let slug = resolve_worktree(context, slug)
            .await?
            .target
            .slug()
            .to_owned();
        let agent = std::env::var("WT_AGENT")
            .ok()
            .is_some_and(|agent| agent == slug);
        if first && agent {
            bail!("a worktree cannot promote itself; ask the manager to prioritize it");
        }
        let priority = if first { 1 } else { 0 };
        let waiter = service
            .set_waiter_priority(&slug, priority, &context.cancellation)
            .await?
            .with_context(|| format!("{slug} is not waiting for a dev-server slot"))?;
        if !as_json {
            println!(
                "{} is {} in the dev-server queue",
                slug,
                if waiter.priority > 0 {
                    "prioritized"
                } else {
                    "back to normal"
                }
            );
        }
    }
    let report = service.queue_report(&context.cancellation).await?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        let ids = wt_ops::commands::resolve::stored_worktree_ids(context).await;
        print_queue(&report.waiters, &ids);
    }
    Ok(0)
}

fn print_queue(waiters: &[wt_dev::DevWaiter], ids: &WorktreeIds) {
    if waiters.is_empty() {
        println!("dev-server queue: empty");
        return;
    }
    println!("dev-server queue:");
    for (rank, waiter) in waiters.iter().enumerate() {
        println!(
            "  #{} {}{}",
            rank + 1,
            wt_core::worktree_display_name(ids.get(&waiter.slug).copied(), &waiter.slug),
            if waiter.priority > 0 { " (first)" } else { "" }
        );
    }
}

fn print_status_row(row: &serde_json::Value) {
    let slug = row.get("slug").and_then(|v| v.as_str()).unwrap_or("?");
    let id = row
        .get("id")
        .and_then(serde_json::Value::as_str)
        .and_then(wt_core::WorktreeId::parse);
    if let Ok(status) =
        serde_json::from_value::<DevServerStatus>(row.get("status").cloned().unwrap_or_default())
    {
        print_status(&wt_core::worktree_display_name(id, slug), slug, &status);
    }
}

/// One dev server's state, headed by the worktree's `label`; the commands
/// it suggests take the `slug`.
fn print_status(label: &str, slug: &str, status: &DevServerStatus) {
    let state = if status.running {
        "running"
    } else if status.starting {
        "starting"
    } else if status.crashed {
        "crashed"
    } else {
        "stopped"
    };
    println!(
        "{label}: {state}{}",
        status
            .port
            .map(|port| format!(" on :{port}"))
            .unwrap_or_default()
    );
    if let Some(url) = &status.url {
        println!("  {url}");
    }
    if !status.args.is_empty() {
        println!("  with {}", describe_args(&status.args));
    }
    if status.rebased_since == Some(true) {
        println!("  warning: started before current history; consider `wt dev reset {slug}`");
    }
}
