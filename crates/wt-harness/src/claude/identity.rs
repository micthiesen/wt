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

/// The conversation a Claude slot holds at `generation`. Generation 0 is
/// [`claude_session_id`], the id every slot had before conversations could
/// be replaced; each later one is derived from the same key and the number,
/// so every host and process computes the same id from the stored count.
pub fn claude_conversation_id(
    worktree_path: &Path,
    managed_name: Option<&str>,
    generation: u32,
) -> String {
    if generation == 0 {
        return claude_session_id(worktree_path, managed_name);
    }
    let key = match managed_name {
        Some(name) => format!("{} {name}", worktree_path.to_string_lossy()),
        None => worktree_path.to_string_lossy().into_owned(),
    };
    Uuid::new_v5(
        &WT_SESSION_NAMESPACE,
        format!("{key}\0generation {generation}").as_bytes(),
    )
    .to_string()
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

/// Where a lookup for a conversation's transcript ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TranscriptLookup {
    Found(PathBuf),
    /// Every project directory was read and none holds it.
    Missing,
    /// The search stopped before it read every project directory, or one
    /// could not be read: absence is not proven.
    Incomplete,
}

impl TranscriptLookup {
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::Found(path) => Some(path),
            _ => None,
        }
    }
}

/// The most project directories one search reads.
const PROJECT_SEARCH_LIMIT: usize = 4096;

/// How long a miss is believed before the next search.
const MISS_TTL: std::time::Duration = std::time::Duration::from_secs(30);

/// The transcript of conversation `session_id` that Claude Code keeps for a
/// process whose own cwd is `cwd` (its registry entry's), under its
/// configuration directory `config_dir`: under the slug of that cwd, or of
/// its canonical form, else wherever a project directory holds it (Claude
/// Code shortens a long cwd's slug with a hash wt does not reproduce). A
/// search that finds nothing is remembered for a short while, so a session
/// that has not been prompted yet does not cost a walk on every discovery.
pub fn locate_transcript(config_dir: &Path, cwd: &Path, session_id: &str) -> TranscriptLookup {
    use std::sync::Mutex;
    type Miss = (PathBuf, String, std::time::Instant, TranscriptLookup);
    static MISSES: Mutex<Vec<Miss>> = Mutex::new(Vec::new());
    if session_id.is_empty() || session_id.contains(['/', '\\']) || session_id.starts_with('.') {
        return TranscriptLookup::Incomplete;
    }
    let projects = config_dir.join("projects");
    let file = format!("{session_id}.jsonl");
    let canonical = std::fs::canonicalize(cwd).ok();
    for cwd in std::iter::once(cwd).chain(canonical.as_deref()) {
        let path = projects.join(project_slug(cwd)).join(&file);
        if path.is_file() {
            return TranscriptLookup::Found(path);
        }
    }
    let now = std::time::Instant::now();
    {
        let mut misses = MISSES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        misses.retain(|(_, _, at, _)| now.duration_since(*at) < MISS_TTL);
        if let Some((_, _, _, lookup)) = misses
            .iter()
            .find(|(dir, id, _, _)| *dir == projects && id == session_id)
        {
            return lookup.clone();
        }
    }
    let lookup = search_projects(&projects, &file);
    if !matches!(lookup, TranscriptLookup::Found(_)) {
        let mut misses = MISSES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        misses.push((projects, session_id.to_owned(), now, lookup.clone()));
        if misses.len() > 256 {
            misses.remove(0);
        }
    }
    lookup
}

fn search_projects(projects: &Path, file: &str) -> TranscriptLookup {
    let entries = match std::fs::read_dir(projects) {
        Ok(entries) => entries,
        // No projects directory: no conversation has a transcript.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return TranscriptLookup::Missing;
        }
        Err(_) => return TranscriptLookup::Incomplete,
    };
    let mut read = 0;
    for entry in entries {
        let Ok(entry) = entry else {
            return TranscriptLookup::Incomplete;
        };
        read += 1;
        if read > PROJECT_SEARCH_LIMIT {
            return TranscriptLookup::Incomplete;
        }
        let path = entry.path().join(file);
        if path.is_file() {
            return TranscriptLookup::Found(path);
        }
    }
    TranscriptLookup::Missing
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A lookup finds the transcript under a slug wt cannot compute, says
    /// Missing only after reading every project directory, and Incomplete
    /// when the search was capped.
    #[test]
    fn a_transcript_lookup_says_whether_absence_is_proven() {
        let dir = tempfile::tempdir().unwrap();
        let projects = dir.path().join("projects");
        std::fs::create_dir_all(projects.join("-long-hashed-slug")).unwrap();
        std::fs::write(projects.join("-long-hashed-slug/found.jsonl"), "{}").unwrap();
        assert_eq!(
            locate_transcript(dir.path(), Path::new("/w"), "found"),
            TranscriptLookup::Found(projects.join("-long-hashed-slug/found.jsonl"))
        );
        assert_eq!(
            locate_transcript(dir.path(), Path::new("/w"), "absent"),
            TranscriptLookup::Missing
        );
        assert_eq!(
            search_projects(&projects, "absent.jsonl"),
            TranscriptLookup::Missing
        );
        for index in 0..=PROJECT_SEARCH_LIMIT {
            std::fs::create_dir(projects.join(format!("p{index}"))).unwrap();
        }
        assert_eq!(
            search_projects(&projects, "absent.jsonl"),
            TranscriptLookup::Incomplete
        );
        assert_eq!(
            locate_transcript(dir.path(), Path::new("/w"), "../x"),
            TranscriptLookup::Incomplete
        );
    }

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

    /// Generation 0 is the id slots always had, so no live or saved
    /// conversation moves when generations are introduced; every later one
    /// is distinct per slot and stable.
    #[test]
    fn generation_zero_keeps_the_original_conversation_id() {
        let path = Path::new("/Users/michael/.wt");
        // The literal pins the id existing sessions already run on.
        assert_eq!(
            claude_conversation_id(path, None, 0),
            "5101bbb6-95aa-5f57-81ee-c9897c360974"
        );
        assert_eq!(
            claude_conversation_id(path, None, 0),
            claude_session_id(path, None)
        );
        assert_eq!(
            claude_conversation_id(path, Some("review"), 0),
            claude_session_id(path, Some("review"))
        );
        let first = claude_conversation_id(path, None, 1);
        assert_ne!(first, claude_session_id(path, None));
        assert_eq!(first, claude_conversation_id(path, None, 1));
        assert_ne!(first, claude_conversation_id(path, None, 2));
        assert_ne!(first, claude_conversation_id(path, Some("review"), 1));
    }

    #[test]
    fn project_slug_collapses_all_non_ascii_alphanumeric_characters() {
        assert_eq!(
            project_dir(Path::new("/home/u"), Path::new("/a_b/c.d")),
            PathBuf::from("/home/u/.claude/projects/-a-b-c-d")
        );
    }
}
