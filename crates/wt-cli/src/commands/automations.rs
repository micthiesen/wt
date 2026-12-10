//! `wt automations`: the automation queue as the running engine last saw it.

use anyhow::Result;
use clap::Args;
use serde::Deserialize;

use wt_app_core::context::AppContext;
use wt_sources::automation_source::queue_report_path;

/// The engine rewrites its report at least this often while it runs.
const STALE_AFTER_MS: i64 = 3 * 60 * 1000;

#[derive(Debug, Clone, Args, Default)]
pub struct AutomationsArgs {
    /// Print the engine's raw report: pid, paused, error, and queued runs
    /// (rule, target, detail, waiting_for). Rules and triggers are configured
    /// under `[[automations]]`; see docs/automations.md.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Deserialize)]
struct Report {
    pid: u32,
    updated_at_ms: i64,
    paused: bool,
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
    } else if report.paused {
        println!(
            "automations are paused for this repository (pid {})",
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
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await?;
        for line in wt_sources::mcp_delivery::filter_lines(&ctx.config.automations, &state, now) {
            println!("{line}");
        }
    }
    Ok(0)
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
pub(crate) const ENGINE_WHERE: &str = "the engine runs in the wt service (wt service start), or in an open wt board when [service] enabled is false";

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

pub(super) fn ago(ms: i64) -> String {
    wt_core::age(ms)
}
