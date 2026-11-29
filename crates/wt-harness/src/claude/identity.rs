use std::path::{Path, PathBuf};
use uuid::{Uuid, uuid};

const WT_SESSION_NAMESPACE: Uuid = uuid!("ad7c39f4-4b63-4d1c-9b9a-66c44e5a1e58");

/// Stable UUIDv5 identity shared with wt's Claude sessions.
pub fn claude_session_id(worktree_path: &Path, managed_name: Option<&str>) -> String {
    let key = match managed_name {
        Some(name) => format!("{} {name}", worktree_path.to_string_lossy()),
        None => worktree_path.to_string_lossy().into_owned(),
    };
    Uuid::new_v5(&WT_SESSION_NAMESPACE, key.as_bytes()).to_string()
}

/// Claude slugifies every non-ASCII-alphanumeric character in cwd to `-`.
pub fn project_dir(home: &Path, worktree_path: &Path) -> PathBuf {
    home.join(".claude")
        .join("projects")
        .join(project_slug(worktree_path))
}

/// The name of a checkout's directory under Claude Code's `projects`.
pub(crate) fn project_slug(worktree_path: &Path) -> String {
    worktree_path
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

pub fn session_jsonl_path(home: &Path, worktree_path: &Path, session_id: &str) -> PathBuf {
    project_dir(home, worktree_path).join(format!("{session_id}.jsonl"))
}

/// The transcript of conversation `session_id` that Claude Code keeps for a
/// process whose own cwd is `cwd` (its registry entry's), under its
/// configuration directory `config_dir`: under the slug of that cwd, or of
/// its canonical form, else wherever a project directory holds it (Claude
/// Code shortens a long cwd's slug with a hash wt does not reproduce). The
/// search reads at most a few thousand project directories. `None` when
/// none holds it.
pub fn locate_transcript(config_dir: &Path, cwd: &Path, session_id: &str) -> Option<PathBuf> {
    if session_id.is_empty() || session_id.contains(['/', '\\']) || session_id.starts_with('.') {
        return None;
    }
    let projects = config_dir.join("projects");
    let file = format!("{session_id}.jsonl");
    let canonical = std::fs::canonicalize(cwd).ok();
    for cwd in std::iter::once(cwd).chain(canonical.as_deref()) {
        let path = projects.join(project_slug(cwd)).join(&file);
        if path.is_file() {
            return Some(path);
        }
    }
    std::fs::read_dir(&projects)
        .ok()?
        .flatten()
        .take(4096)
        .map(|entry| entry.path().join(&file))
        .find(|path| path.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_v5_matches_stable_identity_inputs() {
        let path = Path::new("/Users/michael/.wt");
        assert_eq!(
            claude_session_id(path, None),
            Uuid::new_v5(&WT_SESSION_NAMESPACE, b"/Users/michael/.wt").to_string()
        );
        assert_ne!(
            claude_session_id(path, None),
            claude_session_id(path, Some("review"))
        );
        assert_ne!(
            claude_session_id(path, Some("review")),
            claude_session_id(Path::new("/other"), Some("review"))
        );
    }

    #[test]
    fn project_slug_collapses_all_non_ascii_alphanumeric_characters() {
        assert_eq!(
            project_dir(Path::new("/home/u"), Path::new("/a_b/c.d")),
            PathBuf::from("/home/u/.claude/projects/-a-b-c-d")
        );
    }
}
