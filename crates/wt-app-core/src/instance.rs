//! The processes of one repository's wt instance beyond the caller's own:
//! its service, found through the state file the service records, and the
//! boards attached to it. Every repository's service runs the same install,
//! so a binary path cannot tell them apart.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use sha2::{Digest, Sha256};

/// Where every repository's service directory lives.
pub fn services_root(home: &Path) -> PathBuf {
    home.join(".local/state/wt/service")
}

/// The state directory of `repo_id`'s service.
pub fn service_dir(home: &Path, repo_id: &str) -> PathBuf {
    services_root(home).join(short_digest(repo_id.as_bytes()))
}

pub fn short_digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))[..16].to_owned()
}

/// The PID `repo_id`'s service (or an in-process board holding its lock)
/// last recorded. It may be stale: check it names a wt process before use.
pub fn recorded_service_pid(home: &Path, repo_id: &str) -> Option<u32> {
    let state = std::fs::read(service_dir(home, repo_id).join("state.json")).ok()?;
    let state: serde_json::Value = serde_json::from_slice(&state).ok()?;
    u32::try_from(state.get("pid")?.as_u64()?).ok()
}

static ATTACHED: Mutex<BTreeMap<u32, usize>> = Mutex::new(BTreeMap::new());

/// A board attached to this process's service, listed while it lives.
pub struct AttachedBoard(u32);

impl AttachedBoard {
    pub fn attach(pid: u32) -> Self {
        *ATTACHED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(pid)
            .or_default() += 1;
        Self(pid)
    }
}

impl Drop for AttachedBoard {
    fn drop(&mut self) {
        let mut attached = ATTACHED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(count) = attached.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                attached.remove(&self.0);
            }
        }
    }
}

/// The PIDs of the boards attached to this process now.
pub fn attached_boards() -> Vec<u32> {
    ATTACHED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .keys()
        .copied()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_board_is_listed_while_any_of_its_connections_lives() {
        let first = AttachedBoard::attach(4_000_001);
        let second = AttachedBoard::attach(4_000_001);
        drop(first);
        assert!(attached_boards().contains(&4_000_001));
        drop(second);
        assert!(!attached_boards().contains(&4_000_001));
    }

    #[test]
    fn the_recorded_pid_is_read_from_the_repositorys_own_state() {
        let home = tempfile::tempdir().unwrap();
        let dir = service_dir(home.path(), "repo");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("state.json"), r#"{"pid": 42, "build": "b"}"#).unwrap();
        assert_eq!(recorded_service_pid(home.path(), "repo"), Some(42));
        assert_eq!(recorded_service_pid(home.path(), "other"), None);
    }
}
