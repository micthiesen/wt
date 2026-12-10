use anyhow::Result;
use clap::Args;
use wt_config::LoadOptions;

use super::update::retired_channel;

#[derive(Clone, Debug, Args)]
pub struct InstallArgs {
    #[arg(long, hide = true)]
    pub channel: Option<String>,
    /// Install an exact immutable GitHub release tag, including a withdrawn one.
    #[arg(long)]
    pub release: Option<String>,
    /// Ensure `~/.local/bin/wt` points to this install's stable launcher.
    #[arg(long)]
    pub path: bool,
    /// Verify that the downloaded release matches the bootstrap binary.
    #[arg(long, hide = true)]
    pub expected_build_id: Option<String>,
}

pub async fn run(
    options: &LoadOptions,
    args: &InstallArgs,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<i32> {
    retired_channel(args.channel.as_deref())?;
    let result = wt_ops::install::install_once(
        options,
        args.release.clone(),
        args.expected_build_id.clone(),
        args.path,
        cancel,
    )
    .await?;
    match result {
        wt_ops::install::InstallResult::Installed { release, build_id } => {
            println!("installed wt {release} ({build_id})")
        }
        wt_ops::install::InstallResult::AlreadyCurrent { release, build_id } => {
            println!("wt {release} ({build_id}) is already installed")
        }
    }
    Ok(0)
}
