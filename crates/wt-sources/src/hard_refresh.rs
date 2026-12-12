//! Confirmed full refresh of native source snapshots.

use wt_board::Board;
use wt_runtime::SourceHandle;
use wt_vcs::FetchOriginReport;

use crate::github_source::GithubRefresh;

#[derive(Clone)]
pub struct HardRefreshCommands {
    board: SourceHandle<Board>,
    github: GithubRefresh,
    origin: Option<SourceHandle<FetchOriginReport>>,
}

impl HardRefreshCommands {
    pub fn new(
        board: SourceHandle<Board>,
        github: GithubRefresh,
        origin: Option<SourceHandle<FetchOriginReport>>,
    ) -> Self {
        Self {
            board,
            github,
            origin,
        }
    }

    /// Ask every active source to reread live state. Durable worktree state,
    /// actions, and automation history stay intact.
    pub async fn refresh(&self) -> Result<(), String> {
        self.board.refresh();
        self.github.refresh_live();
        if let Some(origin) = &self.origin {
            origin.refresh();
        }
        Ok(())
    }
}
