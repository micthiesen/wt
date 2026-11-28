//! Names of the per-slot locks harness operations hold, one place for
//! every holder and for the idle close that tries them. Each is the key of
//! `<lock dir>/<key>.lock`, an flock shared with `wt_platform::lock`.

/// Held while a slot is started (Codex, Pi, OpenCode) or checked for an
/// idle close.
pub fn start_lock_key(tmux_name: &str) -> String {
    format!("__start__{tmux_name}")
}

/// Held by Claude Code's start, ensure and stop of a slot.
pub fn claude_session_lock_key(tmux_name: &str) -> String {
    format!("__claude_session__{tmux_name}")
}

/// Held by a sender while it delivers to a Claude Code slot.
pub fn claude_send_lock_key(tmux_name: &str) -> String {
    format!("__claude_send__{tmux_name}")
}

/// Held by a sender across a Codex enqueue, steer or terminal fallback.
pub fn codex_send_lock_key(tmux_name: &str) -> String {
    format!("__codex_send__{tmux_name}")
}

/// Held by a Pi send from its cold start until Pi accepted the message.
pub fn pi_send_lock_key(tmux_name: &str) -> String {
    format!("__pi_send__{tmux_name}")
}
