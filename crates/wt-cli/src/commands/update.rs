use anyhow::{Result, bail};
use clap::Args;
use wt_config::LoadOptions;
use wt_update::StateStore;

/// Refuses `--channel preview` in one line. `stable` passes because
/// install scripts through v0.2.19 send it.
pub(super) fn retired_channel(channel: Option<&str>) -> Result<()> {
    match channel {
        None | Some("stable") => Ok(()),
        Some(_) => bail!("the preview channel was retired; stable is the only release line"),
    }
}

#[derive(Clone, Debug, Args)]
pub struct UpdateArgs {
    /// `log` prints the update and rollback journal instead of updating.
    #[arg(value_name = "ACTION")]
    pub action: Option<String>,
    /// Check release metadata without downloading or installing.
    #[arg(long)]
    pub check: bool,
    #[arg(long, hide = true)]
    pub channel: Option<String>,
    /// Explicitly select a GitHub release tag, including a withdrawn one.
    #[arg(long)]
    pub release: Option<String>,
    /// Legacy source-updater option; native releases always require CI metadata.
    #[arg(long)]
    pub head: bool,
}

pub async fn run(
    options: &LoadOptions,
    args: &UpdateArgs,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<i32> {
    if options
        .env
        .get("WT_UPDATE")
        .is_some_and(|value| value == "off")
    {
        bail!("native update system is disabled for this run by WT_UPDATE=off")
    }
    retired_channel(args.channel.as_deref())?;
    if args.head {
        bail!(
            "`wt update --head` is not supported for native releases; updates only use CI-published release manifests"
        )
    }
    if args.action.as_deref() == Some("log") {
        if args.check || args.release.is_some() {
            bail!("`wt update log` does not accept --check or --release")
        }
        let paths = wt_ops::updates::install_paths(options)?;
        let store = StateStore::new(paths);
        let state = tokio::task::spawn_blocking(move || store.load()).await??;
        println!(
            "current: {}",
            state.current.as_ref().map_or("none".into(), |v| format!(
                "{} ({})",
                v.release_version(),
                v.build_id()
            ))
        );
        println!(
            "last good: {}",
            state.last_good.as_ref().map_or("none".into(), |v| format!(
                "{} ({})",
                v.release_version(),
                v.build_id()
            ))
        );
        println!(
            "declined build: {}",
            state.declined_build_id.as_deref().unwrap_or("none")
        );
        for entry in state.history.iter().rev() {
            println!(
                "{} {}: {} -> {}{}",
                entry.at_unix,
                entry.operation,
                entry.from.as_ref().map_or("none", |v| v.build_id()),
                entry.to.as_ref().map_or("none", |v| v.build_id()),
                entry
                    .detail
                    .as_ref()
                    .map_or(String::new(), |d| format!(" ({d})"))
            );
        }
        return Ok(0);
    }
    if args.action.is_some() {
        bail!("unknown `wt update` action; use `wt update log`")
    }
    let paths = wt_ops::updates::install_paths(options)?;
    if !args.check {
        wt_ops::updates::require_stable_launcher(&paths)?;
    }
    let repository = wt_ops::updates::repository(options)?;
    let before = installed(&paths).await;
    let result = wt_ops::updates::update_once(
        paths.clone(),
        repository,
        wt_app_core::build_info::target().to_owned(),
        args.release.clone(),
        args.check,
        cancel,
    )
    .await?;
    match result {
        wt_ops::updates::UpdateOutcome::Current => match installed(&paths).await {
            Some(current) => println!("wt is up to date: {current}"),
            None => println!("wt is up to date"),
        },
        wt_ops::updates::UpdateOutcome::Declined => {
            println!("latest release was declined; run `wt update` to explicitly reapply it");
            print_installed(before.as_deref());
        }
        wt_ops::updates::UpdateOutcome::Available { release, build_id } => {
            println!("update available: {release} ({build_id})");
            print_installed(before.as_deref());
        }
        wt_ops::updates::UpdateOutcome::Installed { release, build_id } => {
            println!("installed {release} ({build_id}); it will run next time wt starts");
            if let Some(before) = before {
                println!("replaced {before}");
            }
            wt_ops::updates::reconcile_after_install(&paths, cancel).await;
        }
    }
    Ok(0)
}

/// The installed release and build, as `wt --version` of the next start
/// would name them.
async fn installed(paths: &wt_update::InstallPaths) -> Option<String> {
    let store = StateStore::new(paths.clone());
    let state = tokio::task::spawn_blocking(move || store.load())
        .await
        .ok()?
        .ok()?;
    state
        .current
        .map(|version| format!("{} ({})", version.release_version(), version.build_id()))
}

fn print_installed(installed: Option<&str>) {
    if let Some(installed) = installed {
        println!("installed: {installed}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_retired_channel_is_refused() {
        assert!(retired_channel(None).is_ok());
        assert!(retired_channel(Some("stable")).is_ok());
        assert_eq!(
            retired_channel(Some("preview")).unwrap_err().to_string(),
            "the preview channel was retired; stable is the only release line"
        );
    }
}
