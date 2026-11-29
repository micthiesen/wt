use anyhow::Result;
use clap::Args;

use wt_app_core::context::AppContext;
use wt_ops::restack_action;

#[derive(Debug, Clone, Args)]
pub struct RestackWorkerArgs {
    #[arg(long)]
    pub branch: String,
    /// An idle restack (`S`): the rows its confirmation showed, as
    /// `slug=head`, comma separated. The worker refuses when one left the
    /// stack or moved, or an agent is at work in any of the stack's
    /// checkouts.
    #[arg(long, value_delimiter = ',')]
    pub idle_members: Option<Vec<String>>,
}

pub async fn run(context: &AppContext, args: &RestackWorkerArgs) -> Result<i32> {
    let idle = args
        .idle_members
        .as_ref()
        .map(|members| {
            members
                .iter()
                .map(|member| restack_action::IdleMember::parse(member))
                .collect::<Result<Vec<_>>>()
        })
        .transpose()?;
    restack_action::worker(context, &args.branch, idle).await
}
