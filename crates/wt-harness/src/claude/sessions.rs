use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use thiserror::Error;

use super::{
    claude_tmux_name,
    identity::{claude_conversation_id, session_jsonl_path},
    names::{NamesError, build_claude_session_entries, list_claude_names},
    registry::{live_entry_for, read_registry},
    summaries::read_session_summaries,
    transcript::{ClaudeStatus, read_session_tail},
};
use crate::{DiscoveryRequest, HarnessExtras, HarnessSession, HarnessSpawnRequest, SpawnCommand};
use tokio_util::sync::CancellationToken;
use wt_tmux::{TmuxClient, TmuxError};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClaudePaths {
    pub home: PathBuf,
    pub cache_dir: PathBuf,
    pub config_dir: PathBuf,
    pub lock_dir: PathBuf,
}

impl ClaudePaths {
    pub fn new(home: impl Into<PathBuf>, cache_dir: impl Into<PathBuf>) -> Self {
        let home = home.into();
        let cache_dir = cache_dir.into();
        Self {
            config_dir: home.join(".claude"),
            home,
            lock_dir: cache_dir.join("locks"),
            cache_dir,
        }
    }

    pub fn with_dirs(
        home: impl Into<PathBuf>,
        config_dir: impl Into<PathBuf>,
        cache_dir: impl Into<PathBuf>,
    ) -> Self {
        let cache_dir = cache_dir.into();
        Self {
            home: home.into(),
            config_dir: config_dir.into(),
            lock_dir: cache_dir.join("locks"),
            cache_dir,
        }
    }

    pub fn with_lock_dir(mut self, lock_dir: impl Into<PathBuf>) -> Self {
        self.lock_dir = lock_dir.into();
        self
    }
    pub fn sessions_dir(&self) -> PathBuf {
        self.config_dir.join("sessions")
    }
    pub fn names_file(&self) -> PathBuf {
        self.cache_dir.join("claude-sessions.json")
    }
    pub fn config_file(&self) -> PathBuf {
        self.home.join(".claude.json")
    }
    /// Claude's rate-limit windows, written by the user's own statusline
    /// script. wt only reads it; without that script there is no reading.
    pub fn usage_file(&self) -> PathBuf {
        self.home.join(".cache/claude-statusline-usage.json")
    }
}

#[derive(Debug, Error)]
pub enum ClaudeHarnessError {
    #[error(transparent)]
    Names(#[from] NamesError),
    #[error("Claude harness I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Tmux(#[from] TmuxError),
}

/// What [`ClaudeHarness::live_read`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveRead {
    pub state: wt_core::SessionState,
    /// wt's hook snapshot of this process's conversation was used.
    pub hooked: bool,
    pub transcript: super::identity::TranscriptLookup,
    pub compaction: Compaction,
}

/// What a close that may compact first reads of the live conversation
/// (`wt_core::compact_close`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Compaction {
    /// Tokens in context, from the last reply.
    pub context_tokens: Option<u64>,
    /// When the last reply was written.
    pub last_request_ms: Option<i64>,
    /// When wt's hooks saw the last compaction finish.
    pub compacted_at: Option<i64>,
    /// A compaction boundary follows the last reply in the transcript.
    pub transcript_compacted: bool,
}

impl Compaction {
    /// A reply newer than the compaction wt's hooks saw finish: a turn ran
    /// after it. A reply time not read is no evidence of one: the tail read
    /// after a compaction can hold only its summary and the files it
    /// re-attaches, reaching neither the boundary nor the reply before it.
    pub fn replied_since_compaction(&self) -> bool {
        !self.transcript_compacted
            && matches!(
                (self.compacted_at, self.last_request_ms),
                (Some(compacted), Some(reply)) if reply > compacted
            )
    }

    /// Compacted since the conversation last ran, by anyone.
    pub fn since_last_reply(&self) -> bool {
        self.transcript_compacted
            || matches!(
                (self.compacted_at, self.last_request_ms),
                (Some(compacted), Some(reply)) if compacted >= reply
            )
    }
}

#[derive(Clone, Debug)]
pub struct ClaudeHarness {
    paths: ClaudePaths,
}

impl ClaudeHarness {
    pub fn new(paths: ClaudePaths) -> Self {
        Self { paths }
    }
    pub fn paths(&self) -> &ClaudePaths {
        &self.paths
    }

    pub fn session_id(
        &self,
        worktree_path: &Path,
        managed_name: Option<&str>,
        generation: u32,
    ) -> String {
        claude_conversation_id(worktree_path, managed_name, generation)
    }

    pub fn tmux_session_name(&self, slug: &str, managed_name: Option<&str>) -> String {
        claude_tmux_name(slug, managed_name)
    }

    pub fn build_spawn_command(&self, request: &HarnessSpawnRequest) -> SpawnCommand {
        let display_name = request
            .display_label
            .as_deref()
            .map(str::to_owned)
            .unwrap_or_else(|| claude_tmux_name(&request.slug, request.managed_name.as_deref()));
        let session_id = claude_conversation_id(
            &request.worktree_path,
            request.managed_name.as_deref(),
            request.generation,
        );
        let transcript = session_jsonl_path(&self.paths.home, &request.worktree_path, &session_id);
        let mut args = vec!["--name".to_owned(), display_name];
        let transcript = transcript.is_file().then_some(transcript).or_else(|| {
            super::identity::locate_transcript(
                &self.paths.config_dir,
                &request.worktree_path,
                &session_id,
            )
            .path()
            .map(Path::to_owned)
        });
        // A conversation Claude Code already has is resumed: it refuses
        // `--session-id` for one ("Session ID ... is already in use"). One
        // that was copied to another account is resumed as its copy, under
        // the slot's name again.
        if let Some(transcript) = transcript {
            let resumed = super::identity::account_copy(&transcript).unwrap_or(session_id);
            args.extend(["--resume".to_owned(), resumed]);
        } else {
            args.extend(["--session-id".to_owned(), session_id]);
        }
        SpawnCommand {
            program: PathBuf::from("claude"),
            args,
        }
    }

    /// Discover persisted sessions for a worktree. `live_tmux_names` is a
    /// snapshot supplied by the caller so UI query caching need not depend on
    /// tmux polling. Entries always return `is_live=false`; the caller merges
    /// liveness by exact tmux name as the TypeScript adapter does.
    pub fn discover(
        &self,
        request: &DiscoveryRequest,
        live_tmux_names: &[String],
    ) -> Result<Vec<HarnessSession>, ClaudeHarnessError> {
        let names = list_claude_names(&self.paths.cache_dir, &request.slug)?;
        let live_names: Vec<Option<String>> = live_tmux_names
            .iter()
            .filter_map(|name| super::parse_claude_tmux_name(name, &request.slug))
            .collect();
        let all_names: Vec<Option<String>> = std::iter::once(None)
            .chain(names.into_iter().map(Some))
            .chain(live_names.iter().flatten().cloned().map(Some))
            .collect();
        let mut unique = Vec::new();
        for n in all_names {
            if !unique.contains(&n) {
                unique.push(n);
            }
        }
        let mut tails = HashMap::new();
        let mut status = ClaudeStatus::default();
        for name in &unique {
            let id = claude_conversation_id(
                &request.worktree_path,
                name.as_deref(),
                request.claude_generation(name.as_deref()),
            );
            let path = session_jsonl_path(&self.paths.home, &request.worktree_path, &id);
            let tail = read_session_tail(&path, name.clone());
            if tail.has_jsonl {
                status.sessions.push(tail.clone());
            }
            tails.insert(name.clone(), tail);
        }
        // Each slot's live process: by its own conversation, else, after
        // `/clear` or `/resume`, by its launch name, as
        // `ClaudeSessionManager::find` matches it.
        let entries = read_registry(&self.paths.sessions_dir());
        let cwd = super::lifecycle::canonical(&request.worktree_path);
        let live_entries: HashMap<Option<String>, Result<Option<super::RegistrySession>, ()>> =
            unique
                .iter()
                .map(|name| {
                    let id = claude_conversation_id(
                        &request.worktree_path,
                        name.as_deref(),
                        request.claude_generation(name.as_deref()),
                    );
                    let tmux_name = claude_tmux_name(&request.slug, name.as_deref());
                    let found = live_entry_for(
                        &entries,
                        &self.paths.config_dir,
                        &cwd,
                        &id,
                        &tmux_name,
                        name.is_none(),
                    )
                    .map(|entry| entry.cloned());
                    (name.clone(), found)
                })
                .collect();
        let registry_status: HashMap<_, _> = live_entries
            .iter()
            .filter_map(|(name, entry)| {
                let entry = entry.as_ref().ok()?.as_ref()?;
                Some((
                    claude_conversation_id(
                        &request.worktree_path,
                        name.as_deref(),
                        request.claude_generation(name.as_deref()),
                    ),
                    entry.status,
                ))
            })
            .collect();
        let ids: Vec<_> = unique
            .iter()
            .map(|name| {
                claude_conversation_id(
                    &request.worktree_path,
                    name.as_deref(),
                    request.claude_generation(name.as_deref()),
                )
            })
            .collect();
        let summaries: HashMap<_, _> =
            read_session_summaries(&self.paths.home, &request.worktree_path, &ids)
                .into_iter()
                .collect();
        let mut entries = build_claude_session_entries(
            &request.slug,
            &request.worktree_path,
            &|name| request.claude_generation(name),
            &unique.iter().flatten().cloned().collect::<Vec<_>>(),
            &live_names,
            &tails,
            &registry_status,
            &summaries,
        );
        // A slot whose Claude was killed before its first prompt has no
        // conversation to list, but it ran: it is shown as not running, and
        // F12 starts it again on the same id.
        for name in &unique {
            if entries.iter().any(|entry| &entry.name == name) {
                continue;
            }
            let launched = claude_conversation_id(
                &super::lifecycle::canonical(&request.worktree_path),
                name.as_deref(),
                request.claude_generation(name.as_deref()),
            );
            if self.process_gone(request, &launched, name).is_some() {
                let tail = tails
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| super::SessionTail::empty(name.clone()));
                entries.push(super::names::ClaudeSessionPickerEntry {
                    name: name.clone(),
                    session_id: claude_conversation_id(
                        &request.worktree_path,
                        name.as_deref(),
                        request.claude_generation(name.as_deref()),
                    ),
                    is_live: false,
                    state: crate::derive_session_state(&tail, false, None),
                    last_entry_ms: None,
                    queued: 0,
                    summary: None,
                    session_summary: None,
                });
            }
        }
        let compaction = super::auth::CompactionSettings::read(&super::auth::settings_files(
            &self.paths.home,
            &request.worktree_path,
            Some(&self.paths.config_dir),
        ));
        Ok(entries
            .into_iter()
            .map(|entry| {
                let usage = tails
                    .get(&entry.name)
                    .and_then(|tail| tail.context_usage.as_ref());
                let context_percent = usage.map(|usage| usage.percent(&compaction));
                let context_window = usage.map(|usage| usage.window(&compaction));
                let session_id = entry.session_id.clone();
                let state = match live_entries.get(&entry.name) {
                    Some(Err(())) => wt_core::SessionState {
                        activity: wt_core::session_state::Activity::Unknown {
                            why: wt_core::session_state::UnknownWhy::Ambiguous,
                        },
                        pending: wt_core::session_state::Pending::Unknown {
                            why: wt_core::session_state::PendingUnknown::NotRead,
                        },
                        attention: Default::default(),
                        source: wt_core::session_state::StateSource::Live,
                        as_of: None,
                    },
                    found => {
                        let live = found
                            .and_then(|found| found.as_ref().ok())
                            .and_then(Option::as_ref);
                        self.slot_state(
                            request,
                            live,
                            entry.is_live,
                            tails.get(&entry.name),
                            &entry.name,
                        )
                    }
                };
                let live = live_entries
                    .get(&entry.name)
                    .and_then(|found| found.as_ref().ok())
                    .and_then(Option::as_ref);
                let waiting_for = live.and_then(|r| {
                    matches!(
                        state.activity,
                        wt_core::session_state::Activity::AwaitingUser { .. }
                    )
                    .then(|| r.waiting_for.clone())
                    .flatten()
                });
                let live_status = state.source == wt_core::session_state::StateSource::Live;
                let status_since = state.as_of;
                HarnessSession {
                    display_name: entry.name.clone().unwrap_or_else(|| "primary".to_owned()),
                    tmux_session_name: claude_tmux_name(&request.slug, entry.name.as_deref()),
                    session_id,
                    last_active_ms: entry.last_entry_ms,
                    is_live: false,
                    extras: HarnessExtras {
                        managed_name: entry.name,
                        derived_state: Some(crate::DerivedState::of(&state)),
                        queued: state.attention.queued,
                        waiting_for,
                        status_since,
                        tail_ended_at: None,
                        session_summary: entry.session_summary,
                        context_percent,
                        context_window,
                        live_status,
                        session_state: Some(state),
                    },
                }
            })
            .collect())
    }

    /// One slot's state from its live registry entry, the hook snapshot of
    /// that entry's conversation and the live conversation's tail. A
    /// session without wt's hooks whose registry says idle gets its whole
    /// live conversation scanned for scheduling tool use.
    #[allow(clippy::too_many_arguments)]
    fn slot_state(
        &self,
        request: &DiscoveryRequest,
        live: Option<&super::RegistrySession>,
        tmux_live: bool,
        slot_tail: Option<&super::SessionTail>,
        name: &Option<String>,
    ) -> wt_core::SessionState {
        let launched = claude_conversation_id(
            &super::lifecycle::canonical(&request.worktree_path),
            name.as_deref(),
            request.claude_generation(name.as_deref()),
        );
        let slot_id = claude_conversation_id(
            &request.worktree_path,
            name.as_deref(),
            request.claude_generation(name.as_deref()),
        );
        match live {
            Some(entry) => {
                let slot_path =
                    session_jsonl_path(&self.paths.home, &request.worktree_path, &slot_id);
                let read = slot_tail.map(|tail| (slot_path.as_path(), tail));
                live_read_with(&self.paths, entry, &launched, tmux_live, read).state
            }
            None => {
                let tail = slot_tail.cloned().unwrap_or_else(|| {
                    read_session_tail(
                        &session_jsonl_path(&self.paths.home, &request.worktree_path, &slot_id),
                        name.clone(),
                    )
                });
                // The slot's tmux session may outlive its Claude (a window a
                // person opened keeps it): a process seen to be gone is not
                // running, whatever tmux still holds.
                let gone = tmux_live
                    .then(|| self.process_gone(request, &launched, name))
                    .flatten();
                let mut state =
                    super::state::classify(None, None, tmux_live && gone.is_none(), &tail);
                if let (Some(true), wt_core::session_state::Activity::Exited { mid_turn }) =
                    (gone, &mut state.activity)
                {
                    *mid_turn = true;
                }
                state
            }
        }
    }

    /// Whether the slot's Claude is known to be gone, with no live registry
    /// entry: an entry for the slot a dead process left (`kill -9`), or the
    /// slot conversation's hook snapshot naming a dead pid that never
    /// recorded its end. `Some(true)` when it died mid-turn.
    fn process_gone(
        &self,
        request: &DiscoveryRequest,
        launched: &str,
        name: &Option<String>,
    ) -> Option<bool> {
        let hook_dir = super::hooks::hook_state_dir(&self.paths.cache_dir);
        let turn_open = |session: &str| {
            super::hooks::read_snapshot(&hook_dir, session).is_some_and(|hooks| hooks.turn_open)
        };
        let dead = super::registry::read_dead_registry(&self.paths.sessions_dir());
        let cwd = super::lifecycle::canonical(&request.worktree_path);
        let tmux_name = claude_tmux_name(&request.slug, name.as_deref());
        match live_entry_for(
            &dead,
            &self.paths.config_dir,
            &cwd,
            launched,
            &tmux_name,
            name.is_none(),
        ) {
            Ok(Some(entry)) => return Some(turn_open(&entry.session_id)),
            Err(()) => return Some(false),
            Ok(None) => {}
        }
        let hooks = super::hooks::read_snapshot(&hook_dir, launched)?;
        (hooks.ended.is_none() && !super::registry::pid_alive(hooks.pid)).then_some(hooks.turn_open)
    }

    /// The state of a slot's live Claude Code process, read the one way the
    /// board's discovery and the hosts' rechecks for `C` and `S` both read
    /// it: the hook snapshot of the process's current conversation (the one
    /// its registry entry names, after any `/clear` or `/resume`), that
    /// conversation's transcript, and for a process without wt's hooks the
    /// scheduling scan (`state::hookless_scheduling`, with `launched` the
    /// conversation wt launched the slot on). The caller found `entry` for
    /// the slot (`registry::live_entry_for` or `find`), which proves the
    /// process; the snapshot counts only for that very process.
    pub fn live_read(
        &self,
        entry: &super::RegistrySession,
        launched: &str,
        tmux_live: bool,
    ) -> LiveRead {
        live_read(&self.paths, entry, launched, tmux_live)
    }

    pub async fn discover_from_tmux(
        &self,
        tmux: &TmuxClient,
        request: &DiscoveryRequest,
        cancellation: &CancellationToken,
    ) -> Result<Vec<HarnessSession>, ClaudeHarnessError> {
        let sessions = tmux.list_sessions(cancellation).await?;
        let names: Vec<_> = sessions.into_iter().map(|session| session.name).collect();
        self.discover(request, &names)
    }

    pub fn names(&self, slug: &str) -> Result<Vec<String>, ClaudeHarnessError> {
        Ok(list_claude_names(&self.paths.cache_dir, slug)?)
    }

    pub fn usage(&self) -> Option<super::usage::ClaudeUsage> {
        super::usage::read_claude_usage(&self.paths.usage_file())
    }

    pub fn status(&self, request: &DiscoveryRequest) -> Result<ClaudeStatus, ClaudeHarnessError> {
        let names = self.names(&request.slug)?;
        let mut status = ClaudeStatus::default();
        for name in std::iter::once(None).chain(names.into_iter().map(Some)) {
            let id = claude_conversation_id(
                &request.worktree_path,
                name.as_deref(),
                request.claude_generation(name.as_deref()),
            );
            let path = session_jsonl_path(&self.paths.home, &request.worktree_path, &id);
            let tail = read_session_tail(&path, name);
            if tail.has_jsonl {
                status.sessions.push(tail);
            }
        }
        Ok(status)
    }
}

/// [`ClaudeHarness::live_read`], for the hosts that hold only the paths.
pub(super) fn live_read(
    paths: &ClaudePaths,
    entry: &super::RegistrySession,
    launched: &str,
    tmux_live: bool,
) -> LiveRead {
    live_read_with(paths, entry, launched, tmux_live, None)
}

/// [`live_read`], reusing `read`, a tail the caller already read from
/// that path, when the live conversation's transcript is that file.
fn live_read_with(
    paths: &ClaudePaths,
    entry: &super::RegistrySession,
    launched: &str,
    tmux_live: bool,
    read: Option<(&Path, &super::SessionTail)>,
) -> LiveRead {
    let hook_dir = super::hooks::hook_state_dir(&paths.cache_dir);
    let hooks = super::hooks::read_snapshot(&hook_dir, &entry.session_id);
    let hooked = super::state::has_hooks(Some(entry), hooks.as_ref());
    let transcript = super::identity::locate_transcript(
        &paths.config_dir,
        Path::new(&entry.cwd),
        &entry.session_id,
    );
    let mut tail = match (transcript.path(), read) {
        (Some(path), Some((read_path, tail))) if path == read_path => tail.clone(),
        (Some(path), _) => read_session_tail(path, None),
        (None, _) => super::SessionTail::empty(None),
    };
    if !hooked && entry.status == super::RegistryStatus::Idle {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| {
                i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
            });
        tail.scheduling = Some(super::state::hookless_scheduling(
            entry,
            launched,
            &transcript,
            now,
        ));
    }
    let mut state = super::state::classify(Some(entry), hooks.as_ref(), tmux_live, &tail);
    if entry.status == super::RegistryStatus::Busy
        && super::state::switching_conversation(
            entry,
            hooks.as_ref(),
            super::hooks::ended_by_pid(&hook_dir, entry.pid).as_ref(),
        )
    {
        // Between conversations: no turn runs, and the new one's pending
        // work is not known until its first stop.
        state.activity = wt_core::session_state::Activity::Starting;
        state.pending = wt_core::session_state::Pending::Unknown {
            why: wt_core::session_state::PendingUnknown::NotObserved,
        };
    }
    let compaction = Compaction {
        context_tokens: tail.context_usage.as_ref().map(|usage| usage.tokens),
        last_request_ms: tail.context_usage.as_ref().and_then(|usage| usage.at_ms),
        compacted_at: hooks
            .as_ref()
            .filter(|_| hooked)
            .and_then(|hooks| hooks.compacted_at)
            .and_then(|at| tail.compaction_finished(at)),
        transcript_compacted: tail.compacted,
    };
    LiveRead {
        state,
        hooked,
        transcript,
        compaction,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    /// Only a reply read newer than the compaction is a turn after it. A
    /// real compaction of 160K tokens left a 64 KB tail holding only its
    /// summary and re-attached files: no reply time, which must not read as
    /// a turn and take the close back.
    #[test]
    fn only_a_reply_read_after_the_compaction_is_a_turn_since() {
        let compaction = |compacted_at, last_request_ms, transcript_compacted| Compaction {
            context_tokens: None,
            last_request_ms,
            compacted_at,
            transcript_compacted,
        };
        assert!(compaction(Some(10), Some(11), false).replied_since_compaction());
        assert!(!compaction(Some(10), None, false).replied_since_compaction());
        assert!(!compaction(Some(10), Some(9), false).replied_since_compaction());
        assert!(!compaction(Some(10), Some(11), true).replied_since_compaction());
        assert!(!compaction(None, Some(11), false).replied_since_compaction());
    }

    /// A slot whose tmux session outlives its Claude (a window a person
    /// opened keeps it) reads as not running at once: by the entry the dead
    /// process left, or without one, by its hook snapshot's dead pid, and
    /// as gone mid-turn when that snapshot had a turn open.
    #[test]
    fn a_killed_claude_in_a_live_tmux_session_is_not_running() {
        use wt_core::session_state::Activity;
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        for (left_entry, mid_turn) in [(true, false), (false, false), (false, true)] {
            let tmp = tempdir().unwrap();
            let paths = ClaudePaths::new(tmp.path().join("home"), tmp.path().join("cache"));
            let harness = ClaudeHarness::new(paths.clone());
            let worktree = tmp.path().join("repo-a");
            fs::create_dir_all(&worktree).unwrap();
            let cwd = fs::canonicalize(&worktree).unwrap();
            let own = crate::claude_session_id(&cwd, None);
            let transcript = session_jsonl_path(&paths.home, &cwd, &own);
            fs::create_dir_all(transcript.parent().unwrap()).unwrap();
            fs::write(
                &transcript,
                "{\"type\":\"assistant\",\"message\":{\"stop_reason\":\"end_turn\"}}\n",
            )
            .unwrap();
            let dir = super::super::hooks::hook_state_dir(&paths.cache_dir);
            let record = |event: serde_json::Value| {
                super::super::hooks::record(&dir, event.to_string().as_bytes(), dead, 1).unwrap();
            };
            record(
                serde_json::json!({"hook_event_name": "SessionStart", "session_id": own, "source": "startup"}),
            );
            if mid_turn {
                record(
                    serde_json::json!({"hook_event_name": "UserPromptSubmit", "session_id": own}),
                );
            }
            if left_entry {
                fs::create_dir_all(paths.sessions_dir()).unwrap();
                fs::write(
                    paths.sessions_dir().join(format!("{dead}.json")),
                    serde_json::json!({"pid": dead, "sessionId": own, "cwd": cwd,
                        "name": "repo-a", "status": "idle", "startedAt": 1, "updatedAt": 2})
                    .to_string(),
                )
                .unwrap();
            }
            let request = DiscoveryRequest {
                claude_generations: Default::default(),
                slug: "repo-a".into(),
                worktree_path: cwd.clone(),
                live_session_id: None,
            };
            let found = harness.discover(&request, &["repo-a".into()]).unwrap();
            let state = found
                .iter()
                .find(|s| s.extras.managed_name.is_none())
                .and_then(|s| s.extras.session_state.clone())
                .unwrap();
            assert_eq!(
                state.activity,
                Activity::Exited { mid_turn },
                "entry left: {left_entry}"
            );
        }
    }

    /// A slot killed before its first prompt has no transcript, and its
    /// dead tmux slot is not live: it is still listed, as not running, so
    /// the row shows it and F12 starts it again.
    #[test]
    fn a_slot_killed_before_its_first_prompt_is_listed_as_not_running() {
        use wt_core::session_state::Activity;
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let tmp = tempdir().unwrap();
        let paths = ClaudePaths::new(tmp.path().join("home"), tmp.path().join("cache"));
        let harness = ClaudeHarness::new(paths.clone());
        let worktree = tmp.path().join("repo-a");
        fs::create_dir_all(&worktree).unwrap();
        let cwd = fs::canonicalize(&worktree).unwrap();
        let request = DiscoveryRequest {
            claude_generations: Default::default(),
            slug: "repo-a".into(),
            worktree_path: cwd.clone(),
            live_session_id: None,
        };
        let primary = || {
            harness
                .discover(&request, &[])
                .unwrap()
                .into_iter()
                .find(|s| s.extras.managed_name.is_none())
        };
        assert!(primary().is_none(), "a slot that never ran is not listed");
        let own = crate::claude_session_id(&cwd, None);
        let dir = super::super::hooks::hook_state_dir(&paths.cache_dir);
        let start = serde_json::json!({"hook_event_name": "SessionStart", "session_id": own, "source": "startup"});
        super::super::hooks::record(&dir, start.to_string().as_bytes(), dead, 1).unwrap();
        let listed = primary().expect("the killed slot is listed");
        assert_eq!(listed.session_id, own);
        assert_eq!(
            listed.extras.session_state.unwrap().activity,
            Activity::Exited { mid_turn: false }
        );
    }

    /// `/clear` stamps the registry `busy` with no prompt, ends the old
    /// conversation, renames the entry and stamps `idle`. Read anywhere in
    /// that switch, the session is between conversations, never working; a
    /// prompt's own `busy` still reads as working.
    #[test]
    fn a_clear_never_reads_as_a_turn() {
        use wt_core::session_state::Activity;
        let tmp = tempdir().unwrap();
        let paths = ClaudePaths::new(tmp.path().join("home"), tmp.path().join("cache"));
        let dir = super::super::hooks::hook_state_dir(&paths.cache_dir);
        let pid = std::process::id();
        let busy_at = 1_795_927_034_733_i64;
        let record = |event: serde_json::Value, at: i64| {
            super::super::hooks::record(&dir, event.to_string().as_bytes(), pid, at).unwrap();
        };
        let read_at = |session: &str, busy_at: i64| {
            fs::create_dir_all(paths.sessions_dir()).unwrap();
            fs::write(
                paths.sessions_dir().join(format!("{pid}.json")),
                serde_json::json!({"pid": pid, "sessionId": session, "cwd": tmp.path(),
                    "status": "busy", "startedAt": 1, "updatedAt": busy_at,
                    "statusUpdatedAt": busy_at})
                .to_string(),
            )
            .unwrap();
            let entry = read_registry(&paths.sessions_dir()).pop().unwrap();
            live_read(&paths, &entry, "old", true).state.activity
        };
        let read = |session: &str| read_at(session, busy_at);
        record(
            serde_json::json!({"hook_event_name": "SessionStart", "session_id": "old", "source": "startup"}),
            busy_at - 10_000,
        );
        // A prompt: `busy` is a turn.
        record(
            serde_json::json!({"hook_event_name": "UserPromptSubmit", "session_id": "old"}),
            busy_at,
        );
        assert!(matches!(read("old"), Activity::Working { .. }));
        record(
            serde_json::json!({"hook_event_name": "Stop", "session_id": "old",
                "background_tasks": [], "session_crons": []}),
            busy_at + 1,
        );
        // `/clear`: the old conversation ends after the `busy` stamp.
        record(
            serde_json::json!({"hook_event_name": "SessionEnd", "session_id": "old", "reason": "clear"}),
            busy_at + 44,
        );
        assert_eq!(read("old"), Activity::Starting);
        // Renamed before the new conversation's first hook.
        assert_eq!(read("new"), Activity::Starting);
        // The new conversation started: still no turn.
        record(
            serde_json::json!({"hook_event_name": "SessionStart", "session_id": "new", "source": "clear"}),
            busy_at + 110,
        );
        assert_eq!(read("new"), Activity::Starting);
        // The new conversation's first prompt is a turn.
        record(
            serde_json::json!({"hook_event_name": "UserPromptSubmit", "session_id": "new"}),
            busy_at + 5_000,
        );
        assert!(matches!(
            read_at("new", busy_at + 5_000),
            Activity::Working { .. }
        ));
    }

    #[test]
    fn spawn_uses_stable_name_and_switches_to_resume_when_transcript_exists() {
        let tmp = tempdir().unwrap();
        let paths = ClaudePaths::new(tmp.path().join("home"), tmp.path().join("cache"));
        let harness = ClaudeHarness::new(paths.clone());
        let req = HarnessSpawnRequest {
            full_permissions: false,
            generation: 0,
            worktree_path: PathBuf::from("/tmp/wt/demo"),
            slug: "demo".into(),
            managed_name: Some("review".into()),
            resume_session_id: None,
            display_label: None,
        };
        let fresh = harness.build_spawn_command(&req);
        assert_eq!(fresh.args[0..2], ["--name", "demo~review"]);
        assert_eq!(fresh.args[2], "--session-id");
        let id = crate::claude_session_id(&req.worktree_path, Some("review"));
        let transcript = session_jsonl_path(&paths.home, &req.worktree_path, &id);
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        fs::write(&transcript, "{}").unwrap();
        let resumed = harness.build_spawn_command(&req);
        assert_eq!(resumed.args[2], "--resume");
        assert_eq!(resumed.args[3], id);
    }

    /// After `/clear` the registry entry carries a new conversation id under
    /// the slot's launch name. Discovery follows the live process, as the
    /// hosts' `find` does, instead of reading the old conversation.
    #[test]
    fn discovery_follows_the_live_process_after_a_clear() {
        let tmp = tempdir().unwrap();
        let paths = ClaudePaths::new(tmp.path().join("home"), tmp.path().join("cache"));
        let harness = ClaudeHarness::new(paths.clone());
        let worktree = tmp.path().join("repo-a");
        fs::create_dir_all(&worktree).unwrap();
        fs::create_dir_all(paths.sessions_dir()).unwrap();
        let cwd = fs::canonicalize(&worktree).unwrap();
        // The slot's own conversation ended its turn; the live process now
        // works in another one.
        let own = crate::claude_session_id(&cwd, None);
        let old = session_jsonl_path(&paths.home, &cwd, &own);
        fs::create_dir_all(old.parent().unwrap()).unwrap();
        fs::write(
            &old,
            "{\"type\":\"assistant\",\"message\":{\"stop_reason\":\"end_turn\"}}\n",
        )
        .unwrap();
        fs::write(
            paths.sessions_dir().join("me.json"),
            serde_json::json!({"pid": std::process::id(), "sessionId": "after-clear",
                "cwd": cwd, "name": "repo-a", "status": "busy", "startedAt": 1, "updatedAt": 2})
            .to_string(),
        )
        .unwrap();
        let request = DiscoveryRequest {
            claude_generations: Default::default(),
            slug: "repo-a".into(),
            worktree_path: worktree,
            live_session_id: None,
        };
        let found = harness.discover(&request, &["repo-a".into()]).unwrap();
        let primary = found
            .iter()
            .find(|s| s.extras.managed_name.is_none())
            .unwrap();
        assert_eq!(
            primary.extras.derived_state,
            Some(crate::DerivedState::Working)
        );
        assert!(primary.extras.live_status);
        let state = primary.extras.session_state.as_ref().unwrap();
        assert!(state.busy() && !state.closable());
    }

    /// Resumed under another account, Claude Code copies the conversation:
    /// the live process holds a new id under a new name. It is still the
    /// slot's process, and the slot's next start resumes the copy.
    #[test]
    fn a_conversation_copied_to_another_account_is_still_the_slots() {
        let tmp = tempdir().unwrap();
        let paths = ClaudePaths::new(tmp.path().join("home"), tmp.path().join("cache"));
        let harness = ClaudeHarness::new(paths.clone());
        let worktree = tmp.path().join("repo-a");
        fs::create_dir_all(&worktree).unwrap();
        fs::create_dir_all(paths.sessions_dir()).unwrap();
        let cwd = fs::canonicalize(&worktree).unwrap();
        let own = crate::claude_session_id(&cwd, Some("review"));
        let old = session_jsonl_path(&paths.home, &cwd, &own);
        fs::create_dir_all(old.parent().unwrap()).unwrap();
        fs::write(
            &old,
            "{\"type\":\"session-owner\",\"accountUuid\":\"work\"}\n{\"type\":\"assistant\",\"message\":{\"stop_reason\":\"end_turn\"}}\n",
        )
        .unwrap();
        fs::write(
            old.with_file_name("copy.jsonl"),
            format!(
                "{{\"type\":\"session-owner\",\"accountUuid\":\"home\"}}\n{{\"type\":\"assistant\",\"forkedFrom\":{{\"sessionId\":\"{own}\",\"messageUuid\":\"m\"}},\"message\":{{\"stop_reason\":\"end_turn\"}}}}\n"
            ),
        )
        .unwrap();
        fs::write(
            paths.sessions_dir().join("me.json"),
            serde_json::json!({"pid": std::process::id(), "sessionId": "copy",
                "cwd": cwd, "name": "first prompt (Branch)", "status": "busy",
                "startedAt": 1, "updatedAt": 2})
            .to_string(),
        )
        .unwrap();
        let request = DiscoveryRequest {
            claude_generations: Default::default(),
            slug: "repo-a".into(),
            worktree_path: cwd.clone(),
            live_session_id: None,
        };
        let found = harness
            .discover(&request, &["repo-a~review".into()])
            .unwrap();
        let slot = found
            .iter()
            .find(|s| s.extras.managed_name.as_deref() == Some("review"))
            .unwrap();
        assert!(slot.extras.live_status, "{slot:?}");
        assert_eq!(
            slot.extras.derived_state,
            Some(crate::DerivedState::Working)
        );
        let spawn = harness.build_spawn_command(&HarnessSpawnRequest {
            slug: "repo-a".into(),
            worktree_path: cwd,
            managed_name: Some("review".into()),
            resume_session_id: None,
            display_label: None,
            generation: 0,
            full_permissions: false,
        });
        assert_eq!(spawn.args[..2], ["--name", "repo-a~review"]);
        assert_eq!(spawn.args[2..], ["--resume", "copy"]);
    }

    /// Without hooks nothing links a process's conversations across a
    /// `/clear`, and crons created before it may survive: a process that no
    /// longer holds the conversation wt launched is not proven quiet, even
    /// when its new conversation shows no scheduling.
    #[test]
    fn a_hookless_session_after_a_clear_is_not_proven_quiet() {
        let tmp = tempdir().unwrap();
        let paths = ClaudePaths::new(tmp.path().join("home"), tmp.path().join("cache"));
        let harness = ClaudeHarness::new(paths.clone());
        let worktree = tmp.path().join("repo-a");
        fs::create_dir_all(&worktree).unwrap();
        fs::create_dir_all(paths.sessions_dir()).unwrap();
        let cwd = fs::canonicalize(&worktree).unwrap();
        let fresh = session_jsonl_path(&paths.home, &cwd, "after-clear");
        fs::create_dir_all(fresh.parent().unwrap()).unwrap();
        fs::write(&fresh, "{\"type\":\"user\"}\n").unwrap();
        fs::write(
            paths.sessions_dir().join("me.json"),
            serde_json::json!({"pid": std::process::id(), "sessionId": "after-clear",
                "cwd": cwd, "name": "repo-a", "status": "idle", "startedAt": 1, "updatedAt": 2})
            .to_string(),
        )
        .unwrap();
        let request = DiscoveryRequest {
            claude_generations: Default::default(),
            slug: "repo-a".into(),
            worktree_path: cwd.clone(),
            live_session_id: None,
        };
        let found = harness.discover(&request, &["repo-a".into()]).unwrap();
        let primary = found
            .iter()
            .find(|s| s.extras.managed_name.is_none())
            .unwrap();
        let state = primary.extras.session_state.as_ref().unwrap();
        assert_eq!(state.activity, wt_core::session_state::Activity::Finished);
        assert!(!state.closable() && !state.restackable(), "{state:?}");
    }

    #[test]
    fn discovery_isolated_by_slug_and_includes_live_unregistered_names() {
        let tmp = tempdir().unwrap();
        let paths = ClaudePaths::new(tmp.path().join("home"), tmp.path().join("cache"));
        let harness = ClaudeHarness::new(paths.clone());
        super::super::names::add_claude_name(&paths.cache_dir, "repo-a", "review").unwrap();
        super::super::names::add_claude_name(&paths.cache_dir, "repo-b", "other").unwrap();
        let request = DiscoveryRequest {
            claude_generations: Default::default(),
            slug: "repo-a".into(),
            worktree_path: PathBuf::from("/tmp/repo-a"),
            live_session_id: None,
        };
        let result = harness
            .discover(
                &request,
                &[
                    "repo-a~review".into(),
                    "repo-a~manual".into(),
                    "repo-b~other".into(),
                ],
            )
            .unwrap();
        let names: Vec<_> = result
            .iter()
            .map(|s| s.extras.managed_name.as_deref())
            .collect();
        assert!(names.contains(&Some("review")));
        assert!(names.contains(&Some("manual")));
        assert!(!names.contains(&Some("other")));
    }

    #[tokio::test]
    async fn discovers_only_matching_sessions_from_an_isolated_tmux_server() {
        use std::num::NonZeroUsize;
        use tokio_util::sync::CancellationToken;
        use wt_platform::process::ProcessRunner;
        use wt_tmux::{CreateSession, TmuxClient, TmuxServer};

        let tmp = tempdir().unwrap();
        let paths = ClaudePaths::new(tmp.path().join("home"), tmp.path().join("cache"));
        let harness = ClaudeHarness::new(paths.clone());
        super::super::names::add_claude_name(&paths.cache_dir, "repo-a", "review").unwrap();
        let tmux = TmuxClient::new(
            ProcessRunner::new(NonZeroUsize::new(4).unwrap()),
            TmuxServer::at(tmp.path().join("private-tmux.sock"))
                .with_cwd(tmp.path())
                .with_config_file("/dev/null"),
        );
        let cancellation = CancellationToken::new();
        let started = tmux
            .create_session(
                &CreateSession {
                    name: "repo-a~review".into(),
                    cwd: tmp.path().to_owned(),
                    command: vec!["/bin/sleep".into(), "30".into()],
                    width: Some(80),
                    height: Some(24),
                },
                &cancellation,
            )
            .await;
        if let Err(error) = started {
            // Some build hosts intentionally do not install tmux. This is a
            // hermetic integration check, not a requirement for pure tests.
            if error.to_string().contains("tmux is not installed") {
                return;
            }
            panic!("isolated tmux server failed to start: {error}");
        }
        let request = DiscoveryRequest {
            claude_generations: Default::default(),
            slug: "repo-a".into(),
            worktree_path: PathBuf::from("/tmp/repo-a"),
            live_session_id: None,
        };
        let result = harness
            .discover_from_tmux(&tmux, &request, &cancellation)
            .await
            .unwrap();
        assert!(
            result
                .iter()
                .any(|session| session.tmux_session_name == "repo-a~review")
        );
        tmux.kill_server(&cancellation).await.unwrap();
    }
}
