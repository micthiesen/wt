//! The worker protocol: the standing rules for an agent working in a wt
//! worktree. wt gives it to each Claude Code worktree session it starts,
//! through the harness's own system instructions, so it versions with this
//! binary rather than with a file installed into the person's global
//! instructions. `wt protocol` prints it for every other session: one wt did
//! not start, and OpenCode's, which run in a shared per-home service.
//!
//! It is not a skill, because a skill loads only when invoked: too late for a
//! rule about ending a session or waiting, and too late to correct a
//! repository's own CLAUDE.md where that is wrong inside a worktree.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};

pub const WORKER_PROTOCOL: &str = include_str!("../../../skills/protocol.md");

/// The protocol under `<cache>/protocol/<content hash>.md`. A pane tmux
/// starts again later (`respawn-pane`, with no wt process to write it)
/// names the same file, and a newer wt writes a new file beside it rather
/// than changing the one a live session was started with.
pub fn protocol_file(cache_dir: &Path) -> io::Result<PathBuf> {
    let digest = Sha256::digest(WORKER_PROTOCOL.as_bytes());
    let id: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    let dir = cache_dir.join("protocol");
    let path = dir.join(format!("{id}.md"));
    if fs::read_to_string(&path).ok().as_deref() == Some(WORKER_PROTOCOL) {
        return Ok(path);
    }
    fs::create_dir_all(&dir)?;
    let staging = dir.join(format!(".{id}.{}.tmp", std::process::id()));
    fs::write(&staging, WORKER_PROTOCOL)?;
    fs::rename(&staging, &path).inspect_err(|_| {
        let _ = fs::remove_file(&staging);
    })?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The protocol reaches every worktree session as standing
    /// instructions, so it is edited by replacement, not accretion. Without
    /// this it grew to 2.5x the budget one reasonable-looking addition at a
    /// time; raising the number is a deliberate decision, not a formality.
    ///
    /// Each line is a rule its reader can act on without knowing why: no
    /// incident, date, measurement or reason, which belong beside the code.
    /// A rule wt can refuse or print where it applies goes there instead.
    #[test]
    fn the_worker_protocol_stays_within_its_line_budget() {
        assert!(
            WORKER_PROTOCOL.trim_end().lines().count() <= 100,
            "skills/protocol.md exceeds its 100-line budget"
        );
    }

    #[test]
    fn the_file_holds_the_protocol_and_is_named_by_it() {
        let dir = tempfile::tempdir().unwrap();
        let first = protocol_file(dir.path()).unwrap();
        assert_eq!(fs::read_to_string(&first).unwrap(), WORKER_PROTOCOL);
        assert_eq!(protocol_file(dir.path()).unwrap(), first);
        fs::write(&first, "edited").unwrap();
        assert_eq!(
            fs::read_to_string(protocol_file(dir.path()).unwrap()).unwrap(),
            WORKER_PROTOCOL
        );
    }
}
