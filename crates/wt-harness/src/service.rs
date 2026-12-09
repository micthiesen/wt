use std::path::PathBuf;

use thiserror::Error;
use tokio_util::sync::CancellationToken;
use wt_platform::process::ProcessRunner;
use wt_tmux::TmuxClient;

use crate::{
    ClaudeHarness, ClaudeHarnessError, ClaudeInjector, ClaudeLaunchArgs, ClaudeLaunchAuth,
    ClaudeMessageOutcome, ClaudeMessenger, ClaudePaths, ClaudeSessionManager,
    ClaudeSessionManagerError, ClaudeSessionTarget, CodexHarness, CodexHarnessError,
    CodexMessageOutcome, CodexMessageTarget, CodexPaths, DiscoveryRequest, HarnessId,
    HarnessSession, HarnessSpawnRequest, OpenCodeError, OpenCodeHarness, OpenCodePaths,
    OpenCodeSendOutcome, PiError, PiHarness, PiPaths, PiSendOutcome, SpawnCommand,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HarnessTarget {
    pub id: HarnessId,
    pub slug: String,
    pub cwd: PathBuf,
    pub managed_name: Option<String>,
    /// A Claude slot's stored conversation generation.
    pub generation: u32,
    pub sender: Option<String>,
    pub text: String,
    /// Codex only: deliver into a running turn instead of queueing.
    pub steer: bool,
    /// A cold start begins without permission prompts.
    pub full_permissions: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HarnessMessageOutcome {
    Claude(ClaudeMessageOutcome),
    Codex(CodexMessageOutcome),
    OpenCode(OpenCodeSendOutcome),
    Pi(PiSendOutcome),
}

#[derive(Debug, Error)]
pub enum HarnessServiceError {
    #[error("{operation} cancelled")]
    Cancelled { operation: &'static str },
    #[error("message is empty")]
    EmptyMessage,
    #[error(transparent)]
    ClaudeDiscovery(#[from] ClaudeHarnessError),
    #[error(transparent)]
    Claude(#[from] ClaudeSessionManagerError),
    #[error(transparent)]
    Codex(#[from] CodexHarnessError),
    #[error(transparent)]
    OpenCode(#[from] OpenCodeError),
    #[error(transparent)]
    Pi(#[from] PiError),
}

/// Shared adapter surface for callers that select a harness dynamically.
/// SQLite and JSONL discovery remain synchronous inside each adapter and the
/// async methods here use their own bounded blocking workers where needed.
#[derive(Clone)]
pub struct HarnessService {
    claude: ClaudeHarness,
    claude_sessions: ClaudeSessionManager,
    claude_messenger: ClaudeMessenger,
    claude_turn_limits: Option<(std::time::Duration, std::time::Duration)>,
    codex: CodexHarness,
    opencode: OpenCodeHarness,
    pi: PiHarness,
}

impl HarnessService {
    pub fn new(
        claude_paths: ClaudePaths,
        codex_paths: CodexPaths,
        opencode_paths: OpenCodePaths,
        pi_paths: PiPaths,
        runner: ProcessRunner,
        tmux: TmuxClient,
    ) -> Self {
        let claude = ClaudeHarness::new(claude_paths);
        let claude_sessions = ClaudeSessionManager::new(claude.clone(), tmux.clone());
        let claude_messenger = ClaudeMessenger::new(
            claude_sessions.clone(),
            ClaudeInjector::new(claude.paths().cache_dir.clone()),
        );
        Self {
            claude,
            claude_sessions,
            claude_messenger,
            claude_turn_limits: None,
            codex: CodexHarness::new(codex_paths, runner.clone(), tmux.clone()),
            opencode: OpenCodeHarness::new(opencode_paths, runner.clone(), tmux.clone()),
            pi: PiHarness::new(pi_paths, runner, tmux),
        }
    }

    /// Set the base PATH embedded in newly started sessions. Claude prepends
    /// the shim directory to this path; other harnesses inherit it through
    /// their tmux session environment and prepend the same directory in the
    /// pane.
    pub fn with_spawn_path(mut self, path: impl Into<String>) -> Self {
        self.claude_sessions = self.claude_sessions.with_spawn_path(path);
        self.rebuild_claude_messenger()
    }

    /// Select the account of one exact Claude slot at each cold start, both
    /// for explicit starts and for message wakes.
    pub fn with_claude_launch_auth(mut self, auth: Option<ClaudeLaunchAuth>) -> Self {
        self.claude_sessions = self.claude_sessions.with_launch_auth(auth);
        self.rebuild_claude_messenger()
    }

    /// Append extra arguments to each `claude` created in one exact slot.
    pub fn with_claude_launch_args(mut self, args: Option<ClaudeLaunchArgs>) -> Self {
        self.claude_sessions = self.claude_sessions.with_launch_args(args);
        self.rebuild_claude_messenger()
    }

    /// Set environment on each `claude` created in any slot.
    pub fn with_claude_launch_env(
        mut self,
        env: impl IntoIterator<Item = (String, String)>,
    ) -> Self {
        self.claude_sessions = self.claude_sessions.with_launch_env(env);
        self.rebuild_claude_messenger()
    }

    /// Export each launched session's worktree number as `WT_ID`, in every
    /// harness.
    pub fn with_worktree_ids(mut self, ids: crate::WorktreeIds) -> Self {
        self.claude_sessions = self.claude_sessions.with_worktree_ids(ids.clone());
        self.codex = self.codex.with_worktree_ids(ids.clone());
        self.opencode = self.opencode.with_worktree_ids(ids.clone());
        self.pi = self.pi.with_worktree_ids(ids);
        self.rebuild_claude_messenger()
    }

    /// The messenger cold-starts through its own manager copy, so it must
    /// see every launch setting applied to `claude_sessions`.
    /// Also append arguments to each `claude` created in one exact slot.
    pub fn with_more_claude_launch_args(mut self, args: ClaudeLaunchArgs) -> Self {
        self.claude_sessions = self.claude_sessions.with_more_launch_args(args);
        self.rebuild_claude_messenger()
    }

    /// Bound a Claude send: `human` is how long the session may keep waiting
    /// on a person, `queue` how long the send queues behind another one
    /// being delivered. Unset, each is a day, which suits callers with nobody
    /// watching.
    pub fn with_claude_turn_limits(
        mut self,
        human: std::time::Duration,
        queue: std::time::Duration,
    ) -> Self {
        self.claude_turn_limits = Some((human, queue));
        self.rebuild_claude_messenger()
    }

    fn rebuild_claude_messenger(mut self) -> Self {
        let messenger = ClaudeMessenger::new(
            self.claude_sessions.clone(),
            ClaudeInjector::new(self.claude.paths().cache_dir.clone()),
        );
        self.claude_messenger = match self.claude_turn_limits {
            Some((human, queue)) => messenger.with_turn_limits(human, queue),
            None => messenger,
        };
        self
    }

    pub async fn claude_launch_auth_restart_notice(
        &self,
        request: &HarnessSpawnRequest,
        cancel: &CancellationToken,
    ) -> Result<Option<String>, HarnessServiceError> {
        Ok(self
            .claude_sessions
            .launch_auth_restart_notice(
                &ClaudeSessionTarget {
                    generation: request.generation,
                    slug: request.slug.clone(),
                    cwd: request.worktree_path.clone(),
                    managed_name: request.managed_name.clone(),
                    full_permissions: request.full_permissions,
                },
                cancel,
            )
            .await?)
    }

    pub fn build_spawn_command(
        &self,
        id: HarnessId,
        request: &HarnessSpawnRequest,
    ) -> SpawnCommand {
        match id {
            HarnessId::Claude => self.claude.build_spawn_command(request),
            HarnessId::Codex => self.codex.build_spawn_command(request),
            HarnessId::Opencode => self.opencode.build_spawn_command(request),
            HarnessId::Pi => self.pi.build_spawn_command(request),
        }
    }

    pub fn claude_session_id(&self, request: &HarnessSpawnRequest) -> String {
        self.claude.session_id(
            &request.worktree_path,
            request.managed_name.as_deref(),
            request.generation,
        )
    }

    pub fn claude_tmux_session_name(&self, request: &HarnessSpawnRequest) -> String {
        self.claude
            .tmux_session_name(&request.slug, request.managed_name.as_deref())
    }

    pub async fn codex_app_server_info(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Option<crate::CodexAppServerInfo>, HarnessServiceError> {
        Ok(self.codex.app_server_info(cancel).await?)
    }

    /// Recover a live Codex UUID only when the terminal process proves it.
    /// This never resumes a thread or writes a tmux identity stamp.
    pub async fn recover_codex_live_identity(
        &self,
        tmux_name: &str,
        sessions: &[HarnessSession],
        cancel: &CancellationToken,
    ) -> Result<Option<String>, HarnessServiceError> {
        Ok(self
            .codex
            .recover_live_identity(tmux_name, sessions, cancel)
            .await?)
    }

    pub async fn discover(
        &self,
        id: HarnessId,
        request: &DiscoveryRequest,
        live_tmux_names: &[String],
        cancel: &CancellationToken,
    ) -> Result<Vec<HarnessSession>, HarnessServiceError> {
        match id {
            HarnessId::Claude => {
                let harness = self.claude.clone();
                let request = request.clone();
                let live = live_tmux_names.to_vec();
                let task = tokio::task::spawn_blocking(move || harness.discover(&request, &live));
                tokio::select! {
                    _ = cancel.cancelled() => Err(HarnessServiceError::Cancelled { operation: "Claude discovery" }),
                    result = task => Ok(result.map_err(|error| HarnessServiceError::ClaudeDiscovery(
                        ClaudeHarnessError::Io(std::io::Error::other(error.to_string()))
                    ))??),
                }
            }
            HarnessId::Codex => Ok(self
                .codex
                .discover(request, request.live_session_id.as_deref(), cancel)
                .await?),
            HarnessId::Opencode => Ok(self.opencode.discover(request, cancel).await?),
            HarnessId::Pi => Ok(self.pi.discover(request, cancel).await?),
        }
    }

    /// Ensure the selected harness has a live slot for a person to attach to.
    /// Returns true only when this call created it, false when an existing
    /// slot was adopted. Claude's registration is not awaited: attaching
    /// needs the tmux session only, and the person at the pane owns any
    /// startup prompt. Sends wait for it themselves.
    pub async fn ensure_started(
        &self,
        id: HarnessId,
        request: &HarnessSpawnRequest,
        cancel: &CancellationToken,
    ) -> Result<bool, HarnessServiceError> {
        match id {
            HarnessId::Claude => {
                let target = ClaudeSessionTarget {
                    generation: request.generation,
                    slug: request.slug.clone(),
                    cwd: request.worktree_path.clone(),
                    managed_name: request.managed_name.clone(),
                    full_permissions: request.full_permissions,
                };
                Ok(self.claude_sessions.ensure_slot(&target, cancel).await?)
            }
            HarnessId::Codex => Ok(self.codex.start(request, cancel).await?),
            HarnessId::Opencode => Ok(self.opencode.start(request, cancel).await?),
            HarnessId::Pi => Ok(self.pi.start(request, cancel).await?),
        }
    }

    pub async fn send(
        &self,
        target: &HarnessTarget,
        cancel: &CancellationToken,
    ) -> Result<HarnessMessageOutcome, HarnessServiceError> {
        if target.text.trim().is_empty() {
            return Err(HarnessServiceError::EmptyMessage);
        }
        let text = stamp_sender(&target.text, target.sender.as_deref());
        match target.id {
            HarnessId::Claude => Ok(HarnessMessageOutcome::Claude(
                self.claude_messenger
                    .send_with_sender(
                        &ClaudeSessionTarget {
                            generation: target.generation,
                            slug: target.slug.clone(),
                            cwd: target.cwd.clone(),
                            managed_name: target.managed_name.clone(),
                            full_permissions: target.full_permissions,
                        },
                        &target.text,
                        target.sender.as_deref(),
                        cancel,
                    )
                    .await?,
            )),
            HarnessId::Codex => Ok(HarnessMessageOutcome::Codex(
                self.codex
                    .send_message(
                        &CodexMessageTarget {
                            slug: target.slug.clone(),
                            cwd: target.cwd.clone(),
                            managed_name: target.managed_name.clone(),
                            text: text.clone(),
                            steer: target.steer,
                            full_permissions: target.full_permissions,
                        },
                        cancel,
                    )
                    .await?,
            )),
            HarnessId::Opencode => Ok(HarnessMessageOutcome::OpenCode(
                self.opencode
                    .send_message(&target.slug, &target.cwd, &text, cancel)
                    .await?,
            )),
            HarnessId::Pi => Ok(HarnessMessageOutcome::Pi(
                self.pi
                    .send_to(
                        &HarnessSpawnRequest {
                            generation: 0,
                            worktree_path: target.cwd.clone(),
                            slug: target.slug.clone(),
                            managed_name: target.managed_name.clone(),
                            resume_session_id: None,
                            display_label: target.managed_name.clone(),
                            full_permissions: false,
                        },
                        &text,
                        cancel,
                    )
                    .await?,
            )),
        }
    }
}

fn stamp_sender(text: &str, sender: Option<&str>) -> String {
    let Some(agent) = sender.map(str::trim).filter(|sender| !sender.is_empty()) else {
        return text.to_owned();
    };
    if text.trim_start().starts_with('[') || is_harness_command(text) {
        return text.to_owned();
    }
    format!("[{agent}] {text}")
}

fn is_harness_command(text: &str) -> bool {
    let first = text.split_whitespace().next().unwrap_or_default();
    if let Some(skill) = first.strip_prefix("/skill:") {
        return !skill.is_empty()
            && skill
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
    }
    let Some(command) = first
        .strip_prefix('/')
        .or_else(|| first.strip_prefix('$'))
        .or_else(|| first.strip_prefix('@'))
    else {
        return false;
    };
    !command.is_empty()
        && command
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase())
        && command
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sender_tagging_preserves_commands_and_existing_attribution() {
        assert!(is_harness_command("  /compact"));
        assert!(is_harness_command("$start now"));
        assert!(is_harness_command("@start now"));
        assert_eq!(stamp_sender("@start now", Some("manager")), "@start now");
        assert!(is_harness_command("/skill:start now"));
        assert_eq!(
            stamp_sender("/skill:start now", Some("manager")),
            "/skill:start now"
        );
        assert!(!is_harness_command("/skill:"));
        assert!(!is_harness_command("/Users/mike/file"));
        assert!(!is_harness_command("/$path"));
        assert_eq!(
            stamp_sender("[re: branch] hello", Some("agent")),
            "[re: branch] hello"
        );
        assert_eq!(stamp_sender("hello", None), "hello");
        assert_eq!(stamp_sender("hello", Some("agent")), "[agent] hello");
    }

    /// The messenger cold-starts through its own manager copy; it must use
    /// the launch settings applied after construction (account and PATH).
    #[cfg(unix)]
    #[tokio::test]
    async fn message_wakes_use_the_configured_launch_auth_and_spawn_path() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let wt_source = tmp.path().join("wt-source");
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&wt_source).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        // A `claude` on the spawn path that must never run.
        let started = tmp.path().join("claude-started");
        let fake = bin.join("claude");
        std::fs::write(&fake, format!("#!/bin/sh\ntouch '{}'\n", started.display())).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();
        let runner = ProcessRunner::default();
        let tmux = TmuxClient::new(
            runner.clone(),
            wt_tmux::TmuxServer::at(tmp.path().join("tmux.sock"))
                .with_cwd(tmp.path())
                .with_config_file("/dev/null"),
        );
        let home = tmp.path().join("home");
        let cache = tmp.path().join("cache");
        let service = HarnessService::new(
            ClaudePaths::new(&home, &cache),
            CodexPaths::new(&home, &cache),
            OpenCodePaths::new(&home, &cache),
            PiPaths::new(&home, &cache),
            runner.clone(),
            tmux.clone(),
        )
        .with_claude_launch_auth(Some(ClaudeLaunchAuth::token_command(
            "wt",
            &wt_source,
            vec!["/bin/false".into()],
            runner,
        )))
        .with_spawn_path(format!("{}:/usr/bin:/bin", bin.display()));
        let outcome = service
            .send(
                &HarnessTarget {
                    full_permissions: false,
                    generation: 0,
                    id: HarnessId::Claude,
                    slug: "wt".into(),
                    cwd: wt_source,
                    managed_name: None,
                    sender: None,
                    text: "hello".into(),
                    steer: false,
                },
                &CancellationToken::new(),
            )
            .await;
        let _ = tmux.kill_server(&CancellationToken::new()).await;
        // Refused before anything could be submitted, and reported so.
        let Ok(HarnessMessageOutcome::Claude(ClaudeMessageOutcome::Failed {
            reason: error,
            maybe_submitted: false,
        })) = outcome
        else {
            panic!("{outcome:?}");
        };
        assert!(error.contains("did not fall back"), "{error}");
        assert!(!started.exists());
    }

    /// While a restack holds a checkout's gate, every harness refuses a
    /// delivery into it before anything is typed or started, in a form that
    /// says nothing was sent. (`AppHarness::deliver` checks the gate first
    /// and marks the refusal `NotSent` for every harness alike.)
    #[tokio::test]
    async fn every_harness_refuses_a_delivery_while_a_restack_holds_the_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cache = dir.path().join("cache");
        let runner = ProcessRunner::default();
        let tmux = TmuxClient::new(
            runner.clone(),
            wt_tmux::TmuxServer::new(wt_tmux::TmuxSocket::Path(dir.path().join("tmux.sock"))),
        );
        let service = HarnessService::new(
            ClaudePaths::new(&home, &cache),
            CodexPaths::new(&home, &cache),
            OpenCodePaths::new(&home, &cache),
            PiPaths::new(&home, &cache),
            runner,
            tmux,
        );
        let cancel = CancellationToken::new();
        let _restack = crate::locks::CheckoutGate::close(
            &cache.join("locks"),
            "one",
            std::time::Duration::ZERO,
            &cancel,
        )
        .await
        .unwrap()
        .unwrap();
        for id in [
            HarnessId::Claude,
            HarnessId::Codex,
            HarnessId::Pi,
            HarnessId::Opencode,
        ] {
            let sent = service
                .send(
                    &HarnessTarget {
                        full_permissions: false,
                        generation: 0,
                        id,
                        slug: "one".into(),
                        cwd: dir.path().to_owned(),
                        managed_name: None,
                        sender: None,
                        text: "hello".into(),
                        steer: false,
                    },
                    &cancel,
                )
                .await;
            let reason = match sent {
                Ok(HarnessMessageOutcome::Claude(ClaudeMessageOutcome::Failed {
                    reason,
                    maybe_submitted: false,
                }))
                | Ok(HarnessMessageOutcome::Codex(CodexMessageOutcome::Failed { reason })) => {
                    reason
                }
                Err(error @ (HarnessServiceError::Pi(_) | HarnessServiceError::OpenCode(_))) => {
                    error.to_string()
                }
                other => panic!("{id:?}: {other:?}"),
            };
            assert!(
                reason.contains(crate::locks::RESTACK_RUNNING),
                "{id:?}: {reason}"
            );
        }
    }
}
