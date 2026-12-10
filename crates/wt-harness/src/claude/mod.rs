mod activity;
mod auth;
pub mod hooks;
mod identity;
mod injection;
mod inspector;
mod lifecycle;
mod messaging;
mod names;
mod plugin;
mod registry;
mod sessions;
pub mod state;
mod summaries;
mod transcript;
mod trust;
mod update;
mod usage;

pub use crate::shims::{GH_GUARD_REFUSED, stale_harness_shims};
pub use activity::{ActivityDelta, ActivityKind, ActivityLine, ActivityPatch, ClaudeEventParser};
pub use auth::{
    CLAUDE_OAUTH_TOKEN_ENV, ClaudeAuthError, ClaudeLaunchAuth, LAUNCH_AUTH_OPTION,
    OVERRIDING_AUTH_ENV, TOKEN_HELPER_TIMEOUT,
};
pub use identity::{claude_conversation_id, claude_session_id, project_dir, session_jsonl_path};
pub use injection::{
    ClaudeInjectFailureKind, ClaudeInjectOutcome, ClaudeInjector, ClaudeSelftestOutcome,
};
pub use inspector::{InspectorClient, InspectorError, inspector_socket_path};
pub use lifecycle::{
    ClaudeLaunchArgs, ClaudeSessionInfo, ClaudeSessionManager, ClaudeSessionManagerError,
    ClaudeSessionTarget, FULL_PERMISSIONS_ARGS,
};
pub use messaging::{
    ClaudeMessageOutcome, ClaudeMessageTransport, ClaudeMessenger, ClaudeModSkip, ClaudeModSkipKind,
};
pub use names::{
    ClaudeSessionPickerEntry, add_claude_name, build_claude_session_entries, claude_names_by_slug,
    forget_claude_slugs, list_claude_names, next_auto_name, remove_claude_name,
    validate_session_name,
};
pub use plugin::{
    InboxLiveness, inbox_dir as claude_inbox_dir, inbox_liveness_now, sideload_blocked,
};
pub use registry::{RegistrySession, RegistryStatus};
pub use sessions::{ClaudeHarness, ClaudeHarnessError, ClaudePaths};
pub use summaries::read_session_summaries;
pub use transcript::{
    ClaudeStatus, LastEntryKind, SessionContextUsage, SessionTail, TranscriptFollower,
};
pub use trust::{
    TrustError, ensure_trusted_paths, ensure_trusted_paths_retry, sibling_paths_to_repair,
};
pub use usage::{
    ClaudeUsage, UsagePeriod, parse_claude_usage, read_claude_usage, usage_window_key,
};

pub fn claude_tmux_name(slug: &str, managed_name: Option<&str>) -> String {
    match managed_name {
        Some(name) => format!("{slug}~{name}"),
        None => slug.to_owned(),
    }
}

pub fn parse_claude_tmux_name(name: &str, slug: &str) -> Option<Option<String>> {
    if name == slug {
        return Some(None);
    }
    name.strip_prefix(&format!("{slug}~"))
        .map(|managed| Some(managed.to_owned()))
}
