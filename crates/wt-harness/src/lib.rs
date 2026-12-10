//! AI coding harness session discovery and adapters.
//!
//! Paths and process execution are explicit so callers can isolate test homes,
//! caches, and tmux servers. This crate does not read wt's global configuration.

mod claude;
pub use claude::{hooks as claude_hooks, state as claude_state};
mod codex;
pub mod locks;
mod message;
mod opencode;
pub use opencode::service::{OpenCodeConnection, OpenCodeService};
mod output;
mod persist;
mod pi;
pub mod process_tree;
mod service;
mod shims;
pub mod slots;
mod status;
mod types;
mod worktree_ids;

pub use claude::{
    ActivityDelta, ActivityKind, ActivityLine, ActivityPatch, CLAUDE_OAUTH_TOKEN_ENV,
    ClaudeAuthError, ClaudeEventParser, ClaudeHarness, ClaudeHarnessError, ClaudeInjectFailureKind,
    ClaudeInjectOutcome, ClaudeInjector, ClaudeLaunchArgs, ClaudeLaunchAuth, ClaudeMessageOutcome,
    ClaudeMessageTransport, ClaudeMessenger, ClaudeModSkip, ClaudeModSkipKind, ClaudePaths,
    ClaudeSelftestOutcome, ClaudeSessionInfo, ClaudeSessionManager, ClaudeSessionManagerError,
    ClaudeSessionPickerEntry, ClaudeSessionTarget, ClaudeStatus, ClaudeUsage,
    FULL_PERMISSIONS_ARGS, GH_GUARD_REFUSED, InboxLiveness, InspectorClient, InspectorError,
    LAUNCH_AUTH_OPTION, LastEntryKind, OVERRIDING_AUTH_ENV, RegistrySession, RegistryStatus,
    SessionContextUsage, SessionTail, TOKEN_HELPER_TIMEOUT, TranscriptFollower, TrustError,
    UsagePeriod, add_claude_name, build_claude_session_entries, claude_conversation_id,
    claude_inbox_dir, claude_names_by_slug, claude_session_id, claude_tmux_name,
    ensure_trusted_paths, ensure_trusted_paths_retry, forget_claude_slugs, inbox_liveness_now,
    inspector_socket_path, list_claude_names, next_auto_name, parse_claude_tmux_name,
    parse_claude_usage, project_dir, read_claude_usage, read_session_summaries, remove_claude_name,
    session_jsonl_path, sibling_paths_to_repair, sideload_blocked, stale_harness_shims,
    usage_window_key, validate_session_name,
};
pub use codex::{
    CodexActivityBatch, CodexActivityTracker, CodexAppServerError, CodexAppServerFailureKind,
    CodexAppServerInfo, CodexEvent, CodexEventLevel, CodexHarness, CodexHarnessError,
    CodexLaunchedThreads, CodexMessageOutcome, CodexMessageTarget, CodexMessenger,
    CodexOutputTracker, CodexPaths, CodexQueueDelivery, CodexQueueSubmission, CodexTail,
    CodexThreadStatus, CodexTrustError, CodexUsage, PendingInteraction, QueueState,
    ensure_trusted_project, read_codex_tail, read_codex_usage,
};
pub use message::{Message, Subject};
pub use opencode::{
    OpenCodeActivityBatch, OpenCodeActivityTracker, OpenCodeCost, OpenCodeError, OpenCodeEvent,
    OpenCodeEventLevel, OpenCodeHarness, OpenCodeOutputTracker, OpenCodePaths, OpenCodeSendOutcome,
    opencode_display_title,
};
pub use output::{HarnessOutputKind, HarnessOutputLine, HarnessOutputTarget, HarnessOutputUpdate};
pub use pi::{PI_VERSION, PiError, PiHarness, PiOutputTracker, PiPaths, PiSendOutcome, PiStatus};
pub use service::{HarnessMessageOutcome, HarnessService, HarnessServiceError, HarnessTarget};
pub use status::{DerivedState, derive_session_state, registry_status_to_state, session_state_of};
pub use types::{
    DiscoveryRequest, HarnessExtras, HarnessSession, HarnessSpawnRequest, IdleCheck,
    IdleCloseOutcome, LiveWitness, ReplaceOutcome, SessionSummary, SessionSummarySource,
    SpawnCommand, UpdateRestart,
};
pub use worktree_ids::WorktreeIds;
pub use wt_core::HarnessId;
