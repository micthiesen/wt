//! Who waits on a session's close after its compaction
//! (`wt_core::compact_close`). The waiting process holds a lock file
//! named in the session's marker for as long as it waits; a marker whose
//! lock nobody holds belongs to a process that ended (a wt service restart,
//! even one in place, since the lock does not survive an exec; a board that
//! quit; a remote connection that dropped) and counts for nothing.

use std::{
    fs,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

/// The lock a waiting close holds; dropping it ends the claim.
#[derive(Debug)]
pub struct CloseOwner {
    file: fs::File,
    path: PathBuf,
    id: String,
}

impl CloseOwner {
    /// Claim a new close in `lock_dir`.
    pub fn take(lock_dir: &Path) -> std::io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let id = format!(
            "{}-{nanos}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        fs::create_dir_all(lock_dir)?;
        let path = lock_path(lock_dir, &id);
        let file = fs::OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)?;
        // SAFETY: flock only uses the live descriptor and LOCK_NB never blocks.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = std::io::Error::last_os_error();
            let _ = fs::remove_file(&path);
            return Err(error);
        }
        Ok(Self { file, path, id })
    }

    pub fn id(&self) -> &str {
        &self.id
    }
}

impl Drop for CloseOwner {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        // SAFETY: as in take.
        let _ = unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

fn lock_path(lock_dir: &Path, id: &str) -> PathBuf {
    lock_dir.join(format!("close-after-compact-{id}.lock"))
}

/// The marker value for a close asked for at `requested_ms` by the owner
/// named `owner` (`CloseOwner::id`).
pub fn marker(requested_ms: i64, owner: &str) -> String {
    format!("{requested_ms}/{owner}")
}

/// Whether the process that took `id` still waits on its close.
pub fn owner_alive(lock_dir: &Path, id: &str) -> bool {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_digit() || c == '-') {
        return false;
    }
    let path = lock_path(lock_dir, id);
    let Ok(file) = fs::OpenOptions::new().read(true).write(true).open(&path) else {
        return false;
    };
    // SAFETY: as in take.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        // Its owner is gone: nobody will wait on this file again.
        let _ = fs::remove_file(&path);
        return false;
    }
    true
}

/// Drop each session's close marker whose owner no longer waits on it, so
/// a stale one creates no freeze.
pub fn resolve(sessions: &mut [wt_tmux::SessionInfo], lock_dir: &Path) {
    for session in sessions {
        if session.close_requested_at.is_some()
            && !session
                .close_owner
                .as_deref()
                .is_some_and(|owner| owner_alive(lock_dir, owner))
        {
            session.close_requested_at = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(owner: Option<&str>) -> wt_tmux::SessionInfo {
        wt_tmux::SessionInfo {
            name: "one".into(),
            id: "$1".into(),
            created_at: 1,
            attached_clients: 0,
            window_count: 1,
            harness_session_id: None,
            close_requested_at: Some(5),
            close_owner: owner.map(str::to_owned),
        }
    }

    /// A marker counts only while its owner holds its lock: one whose owner
    /// ended, or that names none or a malformed one, is ignored at once.
    #[test]
    fn a_marker_counts_only_while_its_owner_waits() {
        let dir = tempfile::tempdir().unwrap();
        let owner = CloseOwner::take(dir.path()).unwrap();
        let id = owner.id().to_owned();
        assert!(owner_alive(dir.path(), &id));
        assert_eq!(marker(5, &id), format!("5/{id}"));
        let mut sessions = vec![
            session(Some(&id)),
            session(None),
            session(Some("../x")),
            session(Some("1-2-3")),
        ];
        resolve(&mut sessions, dir.path());
        assert_eq!(
            sessions
                .iter()
                .map(|session| session.close_requested_at)
                .collect::<Vec<_>>(),
            [Some(5), None, None, None]
        );
        drop(owner);
        assert!(!owner_alive(dir.path(), &id));
        let mut gone = vec![session(Some(&id))];
        resolve(&mut gone, dir.path());
        assert_eq!(gone[0].close_requested_at, None);
        // A file left by an owner that died holding nothing reads as gone.
        fs::write(lock_path(dir.path(), "7-8-9"), "").unwrap();
        assert!(!owner_alive(dir.path(), "7-8-9"));
    }
}
