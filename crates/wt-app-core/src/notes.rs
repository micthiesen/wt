//! Where the notes inbox meets the harness. A worktree's notes are stored
//! state; the marker file kept here beside the Claude Code hook snapshots is
//! what tells the hook command, without loading anything, that a prompt in
//! that checkout has notes to carry (`wt_harness::claude_hooks`).

use std::path::Path;

use wt_config::Config;
use wt_harness::claude_hooks;

/// List `slug`, checked out at `checkout`, as having notes waiting.
pub fn mark_waiting(config: &Config, slug: &str, checkout: &Path) -> std::io::Result<()> {
    let dir = claude_hooks::note_marker_dir(&config.paths.cache_root);
    claude_hooks::mark_notes_waiting(&dir, slug, checkout)
}

/// Stop listing `slug`: nothing waits for its agent.
pub fn clear_waiting(config: &Config, slug: &str) {
    claude_hooks::clear_notes_waiting(
        &claude_hooks::note_marker_dir(&config.paths.cache_root),
        slug,
    );
}
