//! Git reads: the worktree inventory, status, and the proofs that work landed
//! or was deployed. A read that failed proves nothing and never counts as one.
//! The writes here are the origin fetch with the upkeep after it
//! (fast-forwarding local bases, the main clone's install) and the refs that
//! record deployed commits. Creating and removing worktrees belongs to
//! `wt-lifecycle`, rewriting branches to `wt-stack`.

mod backup;
mod deployed;
mod mainline;
mod origin;
mod repository;
mod status;
mod unpushed;

pub use backup::backup_owner;
pub use deployed::{
    DeployProofError, UnresolvedCommit, deployed_contains, deployed_oid, parse_probe_output,
    record_deployed, resolve_deployed_commit,
};
pub use mainline::{
    BeyondBase, BroughtIn, GitRead, MAINLINE_WALK, base_holds_everything, branch_reflog_args,
    brought_in, brought_in_args, cherry_all_in_base, cherry_args, cherry_unmatched,
    committed_on_branch, contained_head_landed, mainline_args, on_first_parent_line,
    published_head_holds_everything,
};
pub use origin::{FetchOriginOptions, FetchOriginReport, FetchedRefs};
pub use repository::{
    FleetScan, GitRepository, RepositoryConfig, RepositoryError, WorktreeRecord, WorktreeSnapshot,
    git_metadata_paths, operation_in_progress, stack_parent_refs,
};
pub use status::GitStatus;
pub use unpushed::{origin_base_refs, origin_moved_past, unpushed_beyond};
