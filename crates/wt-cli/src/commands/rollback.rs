use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Result, bail};
use clap::Args;
use tokio_util::sync::CancellationToken;
use wt_config::LoadOptions;

#[derive(Clone, Debug, Args)]
pub struct RollbackArgs {
    /// A prior installed release version or build SHA.
    pub reference: Option<String>,
}

/// Bounds the probe of whether the rolled-back build has the service.
const SERVICE_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

pub async fn run(options: &LoadOptions, args: &RollbackArgs) -> Result<i32> {
    if options
        .env
        .get("WT_UPDATE")
        .is_some_and(|value| value == "off")
    {
        bail!("native update system is disabled for this run by WT_UPDATE=off")
    }
    let paths = wt_ops::updates::install_paths(options)?;
    wt_ops::updates::require_stable_launcher(&paths)?;
    let candidate = wt_ops::updates::rollback_once(paths.clone(), args.reference.clone()).await?;
    println!(
        "activated rollback candidate {} ({}) for the next start",
        candidate.release_version(),
        candidate.build_id()
    );
    // What runs on must follow the build now active: services move onto it
    // as after an install, or, when it predates the service, go away, since
    // its boards run their own engine and could not start or restart one.
    match has_service(&paths.app_binary(&candidate)).await {
        Some(true) => {
            wt_ops::updates::reconcile_after_install(&paths, &CancellationToken::new()).await
        }
        Some(false) => {
            super::service::retire_for_rollback(options, &paths, candidate.build_id()).await
        }
        None => eprintln!(
            "could not tell whether build {} has the wt service; run `wt service reconcile`, or `wt service stop` and `wt service uninstall` in each repository if it has none",
            candidate.build_id()
        ),
    }
    Ok(0)
}

/// Whether `binary` knows `wt service`; `None` when it neither shows the
/// command's help nor refuses it as unknown. Asked of the build rather than
/// read from its version, because preview builds carry the version of the
/// last release. Only a refusal retires services: a build that merely
/// failed to answer may have them.
async fn has_service(binary: &Path) -> Option<bool> {
    let mut command = tokio::process::Command::new(binary);
    command
        .args(["service", "--help"])
        .env("WT_UPDATE", "off")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = tokio::time::timeout(SERVICE_PROBE_TIMEOUT, command.output())
        .await
        .ok()?
        .ok()?;
    if output.status.success() {
        return Some(true);
    }
    String::from_utf8_lossy(&output.stderr)
        .contains("unrecognized subcommand")
        .then_some(false)
}
