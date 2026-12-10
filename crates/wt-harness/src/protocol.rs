//! The worker protocol: the standing rules for an agent working in a wt
//! worktree. wt gives it to each worktree session it starts, through the
//! harness's own system or developer instructions, so it versions with this
//! binary rather than with a file installed into the person's global
//! instructions; `wt protocol` prints it for a session wt did not start.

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

/// Codex's root `-c` override carrying the protocol as its
/// `developer_instructions`, which Codex puts in a new thread's first
/// context and in the context it rebuilds after compacting. The value is a
/// TOML basic string; JSON's string escapes are a subset of TOML's.
pub fn codex_config_override() -> [String; 2] {
    [
        "-c".to_owned(),
        format!(
            "developer_instructions={}",
            serde_json::to_string(WORKER_PROTOCOL).expect("a string serializes")
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The protocol reaches every worktree session as standing
    /// instructions, so it is edited by replacement, not accretion
    /// (docs/skills.md, "What belongs in the block"). It once grew to 2.5x
    /// this budget one reasonable-looking addition at a time; raising the
    /// number is a deliberate decision, not a formality.
    #[test]
    fn the_worker_protocol_stays_within_its_line_budget() {
        assert!(
            WORKER_PROTOCOL.trim_end().lines().count() <= 140,
            "skills/protocol.md exceeds its 140-line budget"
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

    #[test]
    fn the_codex_override_parses_back_to_the_protocol() {
        let [flag, value] = codex_config_override();
        assert_eq!(flag, "-c");
        let (key, toml) = value.split_once('=').unwrap();
        let document: toml_edit::DocumentMut = format!("{key} = {toml}").parse().unwrap();
        assert_eq!(document[key].as_str(), Some(WORKER_PROTOCOL));
    }
}
