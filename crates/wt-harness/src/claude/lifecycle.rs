use std::{
    fs,
    os::{fd::AsRawFd, unix::fs::FileTypeExt},
    path::{Path, PathBuf},
    time::Duration,
};

use thiserror::Error;
use tokio_util::sync::CancellationToken;
use wt_tmux::{CreateSession, OptionScope, PaneTarget, TmuxClient, TmuxError};

use super::{
    ClaudeHarness, ClaudePaths, RegistrySession, RegistryStatus,
    auth::{
        self, CLAUDE_OAUTH_TOKEN_ENV, ClaudeAuthError, ClaudeLaunchAuth, LAUNCH_AUTH_OPTION,
        LAUNCH_AUTH_TOKEN_COMMAND, OVERRIDING_AUTH_ENV, REDIRECTING_ENV, TokenHandoff,
    },
    claude_tmux_name,
    identity::claude_session_id,
    inspector_socket_path,
    registry::read_registry,
};
use crate::shims::{session_path, stale_harness_shims};

const START_TIMEOUT: Duration = Duration::from_secs(20);
const START_POLL: Duration = Duration::from_millis(200);
/// How long a Claude whose tmux slot is gone may stay registered before it
/// is taken for a process wt does not own.
const EXIT_GRACE: Duration = Duration::from_secs(3);
const PANE_TAIL: u32 = 8;
/// The deterministic session id of the checkout and name a Claude slot was
/// created for. tmux names are one flat space shared with every other slot
/// kind, so the name alone does not say whose session it is.
const CLAUDE_SLOT_OPTION: &str = "@wt-claude-session-id";
const HARNESS_SLOT_OPTION: &str = "@wt-harness-session-id";
/// What a full-permissions target's `claude` is started with.
pub const FULL_PERMISSIONS_ARGS: [&str; 2] = ["--permission-mode", "bypassPermissions"];
const CLAUDE_ENV_TO_CLEAR: &[&str] = &[
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_BRIDGE_SESSION_ID",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_PID",
    "CLAUDECODE",
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClaudeSessionTarget {
    pub slug: String,
    pub cwd: PathBuf,
    pub managed_name: Option<String>,
    /// The slot's stored conversation generation
    /// ([`crate::claude_conversation_id`]); 0 for a slot never refreshed.
    pub generation: u32,
    /// Start the process in `bypassPermissions` mode. A live process keeps
    /// the mode it started with.
    pub full_permissions: bool,
}

impl ClaudeSessionTarget {
    /// The conversation this target's slot holds, for `cwd` as given.
    pub fn conversation_id(&self, cwd: &Path) -> String {
        crate::claude_conversation_id(cwd, self.managed_name.as_deref(), self.generation)
    }
}

/// Extra `claude` arguments for one exact slot, appended each time a manager
/// creates its process. Live processes keep the arguments they started with.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClaudeLaunchArgs {
    slug: String,
    cwd: PathBuf,
    args: Vec<String>,
}

impl ClaudeLaunchArgs {
    pub fn new(slug: impl Into<String>, cwd: &Path, args: Vec<String>) -> Self {
        Self {
            slug: slug.into(),
            cwd: canonical(cwd),
            args,
        }
    }

    /// Both identity parts must match, as for [`ClaudeLaunchAuth`].
    pub fn applies_to(&self, target: &ClaudeSessionTarget) -> bool {
        target.slug == self.slug && canonical(&target.cwd) == self.cwd
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClaudeSessionInfo {
    pub session_id: String,
    pub cwd: PathBuf,
    pub name: Option<String>,
    pub pid: u32,
    pub status: RegistryStatus,
    pub waiting_for: Option<String>,
    pub started_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug)]
pub struct SlotConversation {
    pub session_id: String,
    /// `None` until Claude Code writes it, at the first prompt.
    pub transcript: Option<PathBuf>,
    /// `None` while the slot has no live process.
    pub process: Option<ClaudeSessionInfo>,
}

#[derive(Debug, Error)]
pub enum ClaudeSessionManagerError {
    #[error("Claude session {operation}: {detail}")]
    Operation {
        operation: &'static str,
        detail: String,
    },
    #[error(transparent)]
    Tmux(#[from] TmuxError),
    #[error("Claude session lock: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Auth(#[from] ClaudeAuthError),
}

/// Owns wt's deterministic Claude slots on one explicit tmux server.
/// Registration comes from Claude's per-process registry; tmux is only
/// consulted for exact slot existence and pane diagnostics.
#[derive(Clone)]
pub struct ClaudeSessionManager {
    harness: ClaudeHarness,
    paths: ClaudePaths,
    tmux: TmuxClient,
    start_timeout: Duration,
    close_lock_wait: Duration,
    mod_settings_wait: Duration,
    spawn_path: Option<String>,
    launch_auth: Option<ClaudeLaunchAuth>,
    launch_args: Vec<ClaudeLaunchArgs>,
    launch_env: Vec<(String, String)>,
    /// Each launch's `WT_ID`.
    ids: crate::WorktreeIds,
}

impl ClaudeSessionManager {
    pub fn new(harness: ClaudeHarness, tmux: TmuxClient) -> Self {
        let paths = harness.paths().clone();
        Self {
            harness,
            paths,
            tmux,
            start_timeout: START_TIMEOUT,
            close_lock_wait: IDLE_CLOSE_LOCK_WAIT,
            mod_settings_wait: MOD_SETTINGS_WAIT,
            spawn_path: None,
            launch_auth: None,
            launch_args: Vec::new(),
            launch_env: Vec::new(),
            ids: crate::WorktreeIds::default(),
        }
    }

    /// Export each launched session's worktree ID as `WT_ID`.
    pub fn with_worktree_ids(mut self, ids: crate::WorktreeIds) -> Self {
        self.ids = ids;
        self
    }

    pub fn with_start_timeout(mut self, timeout: Duration) -> Self {
        self.start_timeout = timeout;
        self
    }

    /// How long an idle close waits for a start or stop of the same slot
    /// before it leaves the session running.
    pub fn with_close_lock_wait(mut self, wait: Duration) -> Self {
        self.close_lock_wait = wait;
        self
    }

    pub fn with_spawn_path(mut self, path: impl Into<String>) -> Self {
        self.spawn_path = Some(path.into());
        self
    }

    /// Select the account of the slot `auth` names for each process this
    /// manager creates there. Other slots and live processes are untouched.
    pub fn with_launch_auth(mut self, auth: Option<ClaudeLaunchAuth>) -> Self {
        self.launch_auth = auth;
        self
    }

    /// Append `args` to each `claude` this manager creates in their slot.
    pub fn with_launch_args(mut self, args: Option<ClaudeLaunchArgs>) -> Self {
        self.launch_args = args.into_iter().collect();
        self
    }

    /// Also append `args` in their slot, after any already set.
    pub fn with_more_launch_args(mut self, args: ClaudeLaunchArgs) -> Self {
        self.launch_args.push(args);
        self
    }

    /// Set `env` on each `claude` this manager creates, in every slot.
    /// Configuration has already refused account-selecting names.
    pub fn with_launch_env(mut self, env: impl IntoIterator<Item = (String, String)>) -> Self {
        self.launch_env = env.into_iter().collect();
        self
    }

    /// Explain when a live slot's account differs from the configured
    /// selection. Auth is fixed when Claude starts, so the slot keeps its
    /// account until it is restarted; wt never restarts it to change that.
    pub async fn launch_auth_restart_notice(
        &self,
        target: &ClaudeSessionTarget,
        cancel: &CancellationToken,
    ) -> Result<Option<String>, ClaudeSessionManagerError> {
        let name = self.tmux_name(target);
        if !self.tmux.session_exists(&name, cancel).await? {
            return Ok(None);
        }
        let selected = self
            .launch_auth
            .as_ref()
            .is_some_and(|auth| auth.applies_to(target));
        let started = self
            .tmux
            .get_option(
                &OptionScope::Session(name.clone()),
                LAUNCH_AUTH_OPTION,
                cancel,
            )
            .await?
            .is_some_and(|value| value == LAUNCH_AUTH_TOKEN_COMMAND);
        Ok(match (selected, started) {
            (true, false) => Some(format!(
                "{name} was started before harness.wt_session_claude_token_command applied and still uses the normal Claude login; stop and restart it to use the selected account"
            )),
            (false, true) if self.launch_auth.is_none() => Some(format!(
                "{name} still uses the token from harness.wt_session_claude_token_command, which is no longer configured; stop and restart it to use the normal Claude login"
            )),
            _ => None,
        })
    }

    pub(super) fn paths(&self) -> &ClaudePaths {
        &self.paths
    }
    pub(super) fn tmux(&self) -> &TmuxClient {
        &self.tmux
    }

    pub fn list(&self) -> Vec<ClaudeSessionInfo> {
        let mut sessions: Vec<_> = read_registry(&self.paths.sessions_dir())
            .into_iter()
            .map(info_from_registry)
            .collect();
        sessions.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
        sessions
    }

    /// The conversation the slot shows: the one its live process holds, or
    /// the one its next start resumes. Blocking.
    pub fn conversation(
        &self,
        target: &ClaudeSessionTarget,
    ) -> Result<SlotConversation, ClaudeSessionManagerError> {
        let process = self.find(target)?;
        let (cwd, session_id) = match &process {
            Some(process) => (process.cwd.clone(), process.session_id.clone()),
            None => (canonical(&target.cwd), self.resumed_conversation(target)),
        };
        let lookup = super::identity::locate_transcript(&self.paths.config_dir, &cwd, &session_id);
        Ok(SlotConversation {
            session_id,
            transcript: lookup.path().map(Path::to_owned),
            process,
        })
    }

    /// The conversation the slot's next start resumes: its own, or the
    /// copy another account made of it (`identity::account_copy`).
    fn resumed_conversation(&self, target: &ClaudeSessionTarget) -> String {
        let cwd = canonical(&target.cwd);
        let own = target.conversation_id(&cwd);
        super::identity::locate_transcript(&self.paths.config_dir, &cwd, &own)
            .path()
            .and_then(super::identity::account_copy)
            .unwrap_or(own)
    }

    pub fn find(
        &self,
        target: &ClaudeSessionTarget,
    ) -> Result<Option<ClaudeSessionInfo>, ClaudeSessionManagerError> {
        let cwd = canonical(&target.cwd);
        let session_id = target.conversation_id(&cwd);
        let tmux_name = claude_tmux_name(&target.slug, target.managed_name.as_deref());
        let all = self.list();
        let exact: Vec<_> = all
            .iter()
            .filter(|s| s.session_id == session_id && s.cwd == cwd)
            .cloned()
            .collect();
        if exact.len() > 1 {
            return Err(operation(
                "find",
                format!(
                    "multiple live Claude processes share session {session_id} in {}",
                    cwd.display()
                ),
            ));
        }
        if let Some(found) = exact.into_iter().next() {
            return Ok(Some(found));
        }
        // Claude rewrites `sessionId` when the conversation in a process
        // changes (`/clear`, `/resume`) and keeps the name it was launched
        // with, so the slot's own name still identifies its live process. A
        // primary may also adopt a pre-wt process when cwd identifies it
        // unambiguously.
        let candidates: Vec<_> = all
            .into_iter()
            .filter(|s| {
                s.cwd == cwd
                    && (s.name.as_deref() == Some(&tmux_name)
                        || (target.managed_name.is_none()
                            && (s.name.is_none() || s.name.as_deref() == Some("primary"))))
            })
            .collect();
        let several = || {
            operation(
                "find",
                format!(
                    "multiple live Claude processes are associated with {}",
                    cwd.display()
                ),
            )
        };
        if candidates.len() > 1 {
            return Err(several());
        }
        if let Some(found) = candidates.into_iter().next() {
            return Ok(Some(found));
        }
        // Resumed under another account, Claude Code copies the conversation
        // and gives the copy a new id and name: the process holding a copy
        // of the slot's conversation is the slot's.
        let copies: Vec<_> = self
            .list()
            .into_iter()
            .filter(|s| {
                s.cwd == cwd
                    && super::registry::holds_account_copy(
                        &self.paths.config_dir,
                        &s.cwd,
                        &s.session_id,
                        &session_id,
                    )
            })
            .collect();
        if copies.len() > 1 {
            return Err(several());
        }
        Ok(copies.into_iter().next())
    }

    pub async fn ensure(
        &self,
        target: &ClaudeSessionTarget,
        cancel: &CancellationToken,
    ) -> Result<(ClaudeSessionInfo, bool), ClaudeSessionManagerError> {
        let _guard = SessionLock::acquire(
            &self.paths.lock_dir,
            &self.lock_key(target),
            Duration::from_secs(120),
            cancel,
        )
        .await?;
        if let Some(session) = self.find(target)? {
            return Ok((session, false));
        }
        let (session, _) = self.start_locked(target, cancel).await?;
        Ok((session, true))
    }

    /// Make the slot's tmux session exist for a person to attach to, and
    /// return whether this call created it. Registration is not awaited: the
    /// person at the pane sees Claude start and answers any startup prompt,
    /// and a later message send waits for the registry through [`Self::ensure`].
    pub async fn ensure_slot(
        &self,
        target: &ClaudeSessionTarget,
        cancel: &CancellationToken,
    ) -> Result<bool, ClaudeSessionManagerError> {
        let _guard = SessionLock::acquire(
            &self.paths.lock_dir,
            &self.lock_key(target),
            Duration::from_secs(120),
            cancel,
        )
        .await?;
        self.ensure_slot_locked(target, &[], cancel).await
    }

    /// Move a slot to another conversation of its own. Under the slot's
    /// locks: check the live process is the one the request saw (`witness`;
    /// `None` means none was live), run `validate`, end the process and wait
    /// for it to leave Claude's registry, `commit` the new generation, and
    /// start the target `commit` returns as [`Self::ensure_slot`] does. A
    /// refused witness or a failed `validate` changes nothing. The send lock
    /// is taken before the session lock, the order a delivery takes them, and
    /// both are held throughout, so a message reaches either the old process
    /// or the new one, never neither.
    pub async fn replace_conversation<V, C>(
        &self,
        current: &ClaudeSessionTarget,
        witness: Option<&crate::LiveWitness>,
        validate: V,
        commit: C,
        cancel: &CancellationToken,
    ) -> Result<crate::ReplaceOutcome, ClaudeSessionManagerError>
    where
        V: std::future::Future<Output = Result<(), String>>,
        C: std::future::Future<Output = Result<ClaudeSessionTarget, String>>,
    {
        self.replace(current, witness, validate, commit, true, cancel)
            .await
    }

    /// Restart a live slot as the target `commit` returns, on the same
    /// conversation, with [`Self::replace_conversation`]'s locks, witness
    /// and order. A slot that was not live is left as it is: `commit` runs
    /// and the next start uses what it recorded.
    pub async fn relaunch<V, C>(
        &self,
        current: &ClaudeSessionTarget,
        witness: Option<&crate::LiveWitness>,
        validate: V,
        commit: C,
        cancel: &CancellationToken,
    ) -> Result<crate::ReplaceOutcome, ClaudeSessionManagerError>
    where
        V: std::future::Future<Output = Result<(), String>>,
        C: std::future::Future<Output = Result<ClaudeSessionTarget, String>>,
    {
        self.replace(current, witness, validate, commit, false, cancel)
            .await
    }

    async fn replace<V, C>(
        &self,
        current: &ClaudeSessionTarget,
        witness: Option<&crate::LiveWitness>,
        validate: V,
        commit: C,
        start_idle: bool,
        cancel: &CancellationToken,
    ) -> Result<crate::ReplaceOutcome, ClaudeSessionManagerError>
    where
        V: std::future::Future<Output = Result<(), String>>,
        C: std::future::Future<Output = Result<ClaudeSessionTarget, String>>,
    {
        let name = self.tmux_name(current);
        let _sending = SessionLock::acquire(
            &self.paths.lock_dir,
            &crate::locks::claude_send_lock_key(&name),
            Duration::from_secs(120),
            cancel,
        )
        .await?;
        let _guard = SessionLock::acquire(
            &self.paths.lock_dir,
            &self.lock_key(current),
            Duration::from_secs(120),
            cancel,
        )
        .await?;
        let sessions = crate::slots::list_running_sessions(&self.tmux, cancel).await?;
        let live = sessions.iter().find(|session| session.name == name);
        match (live, witness) {
            (Some(live), Some(witness))
                if live.id == witness.tmux_id && live.created_at == witness.created_at => {}
            (None, None) => {}
            (Some(_), None) => {
                return Ok(crate::ReplaceOutcome::Stale(format!(
                    "{name} started since the board showed it"
                )));
            }
            (_, Some(_)) => {
                return Ok(crate::ReplaceOutcome::Stale(format!(
                    "{name} was replaced or ended since the board showed it"
                )));
            }
        }
        validate.await.map_err(|why| operation("replace", why))?;
        if live.is_none() && !start_idle {
            // A dead pane stays for its exit screen; entering it respawns
            // the pane as the committed target.
            commit.await.map_err(|why| operation("replace", why))?;
            return Ok(crate::ReplaceOutcome::Replaced);
        }
        if let Some(live) = live {
            self.refuse_foreign_slot("replace", current, cancel).await?;
            self.tmux.kill_session_id(&live.id, cancel).await?;
        } else if self.tmux.session_exists(&name, cancel).await? {
            // Every pane dead: nothing runs, but the session holds the name.
            self.refuse_foreign_slot("replace", current, cancel).await?;
            self.tmux.kill_session(&name, cancel).await?;
        }
        self.wait_for_exit("replace", current, cancel).await?;
        let next = commit.await.map_err(|why| operation("replace", why))?;
        if self.lock_key(&next) != self.lock_key(current) {
            return Err(operation(
                "replace",
                "the new conversation belongs to another slot",
            ));
        }
        self.ensure_slot_locked(&next, &[], cancel).await?;
        Ok(crate::ReplaceOutcome::Replaced)
    }

    /// Wait, at most `EXIT_GRACE`, for the slot's ended Claude to leave the
    /// registry.
    async fn wait_for_exit(
        &self,
        operation: &'static str,
        target: &ClaudeSessionTarget,
        cancel: &CancellationToken,
    ) -> Result<(), ClaudeSessionManagerError> {
        let exit_by = tokio::time::Instant::now() + EXIT_GRACE;
        while let Some(session) = self.find(target)? {
            if tokio::time::Instant::now() >= exit_by {
                return Err(self::operation(
                    operation,
                    format!(
                        "the Claude process (pid {}) of {} has not exited; its conversation was kept",
                        session.pid,
                        self.tmux_name(target)
                    ),
                ));
            }
            tokio::select! { biased; _ = cancel.cancelled() => return Err(self::operation(operation, "cancelled while the previous Claude process exits")), _ = tokio::time::sleep(START_POLL) => {} }
        }
        Ok(())
    }

    /// `carried` follows the slot's own launch arguments, so it wins over a
    /// mode or model they name.
    async fn ensure_slot_locked(
        &self,
        target: &ClaudeSessionTarget,
        carried: &[String],
        cancel: &CancellationToken,
    ) -> Result<bool, ClaudeSessionManagerError> {
        let name = self.tmux_name(target);
        let mut dead = None;
        if self.tmux.session_exists(&name, cancel).await? {
            self.refuse_foreign_slot("attach", target, cancel).await?;
            // A slot whose Claude died (`kill -9`, a crash) is started again,
            // not opened on its crash screen.
            dead = self.dead_agent_pane(target, &name, cancel).await?;
            if dead.is_none() {
                return Ok(false);
            }
        }
        // A Claude registered for this slot with no tmux session is one
        // still exiting after its slot was stopped, or one started outside
        // wt. The first is gone within moments; a second process on the
        // other's conversation is not a way in.
        let exit_by = tokio::time::Instant::now() + EXIT_GRACE;
        while let Some(session) = self.find(target)? {
            if tokio::time::Instant::now() >= exit_by {
                return Err(operation(
                    "start",
                    format!(
                        "a Claude process (pid {}) is still registered for {name} with no session in wt's tmux server: it has not finished exiting, or it was started outside wt. No second session was started. Try again in a moment, or stop that process",
                        session.pid
                    ),
                ));
            }
            tokio::select! { biased; _ = cancel.cancelled() => return Err(operation("start", "cancelled while the previous Claude process exits")), _ = tokio::time::sleep(START_POLL) => {} }
        }
        self.reap_handoffs();
        self.settle_inspector(&name).await;
        self.prepare_inspector(&name)?;
        let handoff = self.select_account(target, &name, cancel).await?;
        // The launch resumes a conversation that already has a transcript.
        let resumes = self.conversation_path(target).exists();
        let created = match &dead {
            Some(pane) => {
                self.respawn(target, &name, pane, handoff.as_ref(), carried, cancel)
                    .await?;
                true
            }
            None => match self
                .create(target, &name, handoff.as_ref(), carried, cancel)
                .await
            {
                Ok(()) => true,
                Err(error) => {
                    self.after_failed_create(target, &name, error, cancel)
                        .await?
                }
            },
        };
        // Only a pane this call created reads the handoff; otherwise it is
        // removed here with the handle.
        if created && let Some(handoff) = handoff {
            handoff.leave_for_pane();
        }
        if created && resumes {
            super::resume_prompt::watch(
                self.tmux.clone(),
                self.paths.lock_dir.clone(),
                name,
                super::resume_prompt::WATCH,
            );
        }
        Ok(created)
    }

    /// A failed create whose reply was lost may still have made the pane.
    /// The stamp is set in the same tmux command and no session had this name
    /// under the start lock, so a session stamped as this slot is this call's
    /// (`true`). One recorded as another slot's took the name meanwhile and
    /// is refused like any foreign slot; an unrecorded one is adopted as the
    /// existing-session path adopts it (`false`).
    async fn after_failed_create(
        &self,
        target: &ClaudeSessionTarget,
        name: &str,
        error: ClaudeSessionManagerError,
        cancel: &CancellationToken,
    ) -> Result<bool, ClaudeSessionManagerError> {
        if !self.tmux.session_exists(name, cancel).await? {
            return Err(error);
        }
        match self.slot_is_own(target, cancel).await? {
            Some(true) => Ok(true),
            Some(false) => Err(foreign_slot("attach", name)),
            None => Ok(false),
        }
    }

    pub async fn start(
        &self,
        target: &ClaudeSessionTarget,
        cancel: &CancellationToken,
    ) -> Result<ClaudeSessionInfo, ClaudeSessionManagerError> {
        let _guard = SessionLock::acquire(
            &self.paths.lock_dir,
            &self.lock_key(target),
            Duration::from_secs(120),
            cancel,
        )
        .await?;
        if self.find(target)?.is_some() {
            return Err(operation(
                "start",
                format!(
                    "Claude session {} is already running",
                    self.tmux_name(target)
                ),
            ));
        }
        self.start_locked(target, cancel)
            .await
            .map(|(session, _)| session)
    }

    pub async fn stop(
        &self,
        target: &ClaudeSessionTarget,
        cancel: &CancellationToken,
    ) -> Result<(), ClaudeSessionManagerError> {
        let _guard = SessionLock::acquire(
            &self.paths.lock_dir,
            &self.lock_key(target),
            Duration::from_secs(120),
            cancel,
        )
        .await?;
        let name = self.tmux_name(target);
        if self.tmux.session_exists(&name, cancel).await? {
            self.refuse_foreign_slot("stop", target, cancel).await?;
            self.tmux.kill_session(&name, cancel).await?;
        }
        Ok(())
    }

    /// Whose slot the tmux session with this target's name is. `None` is a
    /// session with no recorded identity, which is how Claude slots created
    /// before the stamp existed look.
    async fn slot_is_own(
        &self,
        target: &ClaudeSessionTarget,
        cancel: &CancellationToken,
    ) -> Result<Option<bool>, ClaudeSessionManagerError> {
        let scope = OptionScope::Session(self.tmux_name(target));
        if let Some(stamp) = self
            .tmux
            .get_option(&scope, CLAUDE_SLOT_OPTION, cancel)
            .await?
        {
            // The stamp is the slot's identity, its generation-0 id, which
            // stays the same while the slot moves between conversations.
            let expected =
                claude_session_id(&canonical(&target.cwd), target.managed_name.as_deref());
            return Ok(Some(stamp == expected));
        }
        Ok(self
            .tmux
            .get_option(&scope, HARNESS_SLOT_OPTION, cancel)
            .await?
            .map(|_| false))
    }

    /// Worktree `x-opencode` and the OpenCode slot of worktree `x` share one tmux
    /// name. Refuse to stop or type into a session recorded as another
    /// slot's, which would kill or prompt that worktree's agent.
    pub(super) async fn refuse_foreign_slot(
        &self,
        operation: &'static str,
        target: &ClaudeSessionTarget,
        cancel: &CancellationToken,
    ) -> Result<(), ClaudeSessionManagerError> {
        if self.slot_is_own(target, cancel).await? == Some(false) {
            return Err(foreign_slot(operation, &self.tmux_name(target)));
        }
        Ok(())
    }

    /// Stop only the selected deterministic Claude conversation. The UUID
    /// comparison and tmux kill share the normal per-session lock with start,
    /// so a name reused between picker preflight and confirmation is safe.
    pub async fn stop_exact(
        &self,
        target: &ClaudeSessionTarget,
        expected_session_id: &str,
        cancel: &CancellationToken,
    ) -> Result<bool, ClaudeSessionManagerError> {
        let _guard = SessionLock::acquire(
            &self.paths.lock_dir,
            &self.lock_key(target),
            Duration::from_secs(120),
            cancel,
        )
        .await?;
        let Some(session) = self.find(target)? else {
            return Ok(false);
        };
        if session.session_id != expected_session_id {
            return Err(operation(
                "stop",
                format!(
                    "Claude session {} no longer matches selected conversation {expected_session_id}",
                    self.tmux_name(target)
                ),
            ));
        }
        self.refuse_foreign_slot("stop", target, cancel).await?;
        self.tmux
            .kill_session(&self.tmux_name(target), cancel)
            .await?;
        Ok(true)
    }

    /// Close the slot's live session only on current evidence that its turn
    /// is finished with nothing pending (`SessionState::closable`): no
    /// question, approval or plan prompt, no error, no background work, no
    /// scheduled wake, nothing queued. A missing or ambiguous entry keeps
    /// the session. After `/clear` or `/resume` the process's current
    /// conversation decides, read as the board reads it.
    ///
    /// Holds the session lock that start and stop take for the whole check
    /// and kill, and keeps the session while a sender holds its send lock,
    /// so a session is never ended while it starts or while a message is
    /// typed into it.
    ///
    /// A session worth compacting first (`wt_core::compact_close::decide`,
    /// when `request.compact` asks) is not closed now: it is marked
    /// (`wt_tmux::CLOSE_AFTER_COMPACT_OPTION`) and its mod is asked to run
    /// `/compact`, and the caller closes it with `after_compaction` once
    /// `compaction_progress` sees the compaction finish. While that close
    /// is pending, no other idle close takes the session.
    pub async fn close_if_idle(
        &self,
        target: &ClaudeSessionTarget,
        witness: &crate::LiveWitness,
        request: &crate::IdleCloseRequest,
        runner: &wt_platform::process::ProcessRunner,
        cancel: &CancellationToken,
    ) -> Result<crate::IdleCloseOutcome, ClaudeSessionManagerError> {
        use crate::IdleCloseOutcome as Outcome;
        let kept = |why: &str| Ok(Outcome::Kept(why.to_owned()));
        let Some(_session) = SessionLock::acquire_within(
            &self.paths.lock_dir,
            &self.lock_key(target),
            self.close_lock_wait,
            cancel,
        )
        .await?
        else {
            return kept("it is starting or stopping");
        };
        let name = self.tmux_name(target);
        let Some(_sending) = SessionLock::acquire_within(
            &self.paths.lock_dir,
            &crate::locks::claude_send_lock_key(&name),
            Duration::ZERO,
            cancel,
        )
        .await?
        else {
            return kept("a message is being delivered");
        };
        // A slot whose every pane is dead runs nothing: gone, as the board
        // and `wt fleet` read it.
        let sessions = self.marked_sessions(cancel).await?;
        let Some(live) = sessions.iter().find(|session| session.name == name) else {
            return Ok(Outcome::Gone);
        };
        if live.id != witness.tmux_id || live.created_at != witness.created_at {
            return kept("replaced since the board showed it");
        }
        if live.attached_clients > 0 {
            return kept("a terminal is attached");
        }
        let now = super::plugin::now_ms();
        let pending = live
            .close_requested_at
            .filter(|&at| wt_core::compact_close::close_pending(at, now));
        if pending.is_some() && pending != request.after_compaction {
            return kept(wt_core::session_state::KeptReason::Closing.text());
        }
        let decided = match self
            .live_decision(
                target,
                live,
                wt_core::SessionState::close_kept,
                None,
                runner,
                cancel,
            )
            .await?
        {
            Ok(decided) => decided,
            Err(why) => return Ok(Outcome::Kept(why)),
        };
        let compaction = self.compaction_settings(target);
        let facts = decided.close_facts(request.compact.is_some(), now, &compaction);
        // A reply written after its compaction is a turn someone started
        // since: the close it waited for no longer applies.
        if request.after_compaction.is_some() && decided.compaction.replied_since_compaction() {
            return kept(AFTER_COMPACTION_TURN);
        }
        let mode = wt_core::compact_close::decide(&facts);
        let close = |how: &str| {
            tracing::info!(
                slug = %target.slug,
                decision = how,
                context_tokens = facts.context_tokens,
                cache_age_s = facts.cache_age_ms().map(|age| age / 1000),
                "idle close"
            );
        };
        if let (wt_core::compact_close::CloseMode::CompactFirst, Some(args), Some(owner)) =
            (mode, request.compact.as_deref(), request.owner.as_deref())
        {
            let scope = OptionScope::Session(name.clone());
            let stamp = crate::close_marker::marker(now, owner);
            self.tmux
                .set_option(
                    &scope,
                    wt_tmux::CLOSE_AFTER_COMPACT_OPTION,
                    Some(&stamp),
                    cancel,
                )
                .await?;
            match self
                .ask_compact(&name, decided.started_at, args, cancel)
                .await
            {
                Ok(command) => {
                    close("compact first");
                    return Ok(Outcome::Compacting {
                        requested_ms: now,
                        conversation: decided.conversation,
                        command,
                    });
                }
                Err(why) => {
                    self.tmux
                        .set_option(&scope, wt_tmux::CLOSE_AFTER_COMPACT_OPTION, None, cancel)
                        .await?;
                    close(&format!("close: compaction not taken: {why}"));
                }
            }
        } else {
            match mode {
                wt_core::compact_close::CloseMode::Plain(why) => {
                    close(&format!("close: {}", why.text()));
                }
                wt_core::compact_close::CloseMode::CompactFirst => close("close"),
            }
        }
        Ok(if self.tmux.kill_session_id(&live.id, cancel).await? {
            Outcome::Closed { asking: false }
        } else {
            Outcome::Gone
        })
    }

    /// Ask the slot's live session to compact its conversation while it sits
    /// idle (`wt_core::compact_close::idle_compact`): a large conversation
    /// nothing has compacted since it last ran, late in its warm cache. The
    /// session stays open, and may have a terminal attached. It must still
    /// be the session the caller saw and idle by `C`'s rule otherwise, read
    /// under the session and send locks as an idle close reads it. Nothing
    /// is asked where Claude Code's own idle compaction is turned off.
    pub async fn compact_if_idle(
        &self,
        target: &ClaudeSessionTarget,
        witness: &crate::LiveWitness,
        args: &str,
        runner: &wt_platform::process::ProcessRunner,
        cancel: &CancellationToken,
    ) -> Result<crate::IdleCompactOutcome, ClaudeSessionManagerError> {
        use crate::IdleCompactOutcome as Outcome;
        use wt_core::compact_close::IdleCompact;
        let kept = |why: &str| Ok(Outcome::Kept(why.to_owned()));
        let Some(_session) = SessionLock::acquire_within(
            &self.paths.lock_dir,
            &self.lock_key(target),
            self.close_lock_wait,
            cancel,
        )
        .await?
        else {
            return kept("it is starting or stopping");
        };
        let name = self.tmux_name(target);
        let Some(_sending) = SessionLock::acquire_within(
            &self.paths.lock_dir,
            &crate::locks::claude_send_lock_key(&name),
            Duration::ZERO,
            cancel,
        )
        .await?
        else {
            return kept("a message is being delivered");
        };
        let sessions = self.marked_sessions(cancel).await?;
        let Some(live) = sessions.iter().find(|session| session.name == name) else {
            return Ok(Outcome::Gone);
        };
        if live.id != witness.tmux_id || live.created_at != witness.created_at {
            return kept("replaced since the board showed it");
        }
        let now = super::plugin::now_ms();
        if live
            .close_requested_at
            .is_some_and(|at| wt_core::compact_close::close_pending(at, now))
        {
            return kept(wt_core::session_state::KeptReason::Closing.text());
        }
        let decided = match self
            .live_decision(
                target,
                live,
                wt_core::SessionState::compact_kept,
                None,
                runner,
                cancel,
            )
            .await?
        {
            Ok(decided) => decided,
            Err(why) => return Ok(Outcome::Kept(why)),
        };
        let compaction = self.compaction_settings(target);
        if !compaction.idle_compaction {
            return Ok(Outcome::Settled(
                "Claude Code's idle compaction is turned off".to_owned(),
            ));
        }
        let facts = decided.close_facts(true, now, &compaction);
        match wt_core::compact_close::idle_compact(&facts) {
            IdleCompact::Early => Ok(Outcome::Early),
            IdleCompact::No(why) => Ok(Outcome::Settled(why.text())),
            IdleCompact::Ask => {
                match self
                    .ask_compact(&name, decided.started_at, args, cancel)
                    .await
                {
                    Ok(_) => Ok(Outcome::Asked {
                        context_tokens: facts.context_tokens.unwrap_or_default(),
                        cache_age_ms: facts.cache_age_ms().unwrap_or_default(),
                    }),
                    // Its mod will not run it, and will not later either.
                    Err(why) => Ok(Outcome::Settled(why)),
                }
            }
        }
    }

    /// Ask the slot's mod to run `/compact args` in the process that
    /// registered at `started_at_ms`. `Ok` with the message's id once the mod
    /// has taken the command, or may have: a command it took is never asked
    /// again, and the compaction it runs is what `compaction_progress`
    /// watches. `Err` only when the mod will not run it.
    async fn ask_compact(
        &self,
        name: &str,
        started_at_ms: i64,
        args: &str,
        cancel: &CancellationToken,
    ) -> Result<String, String> {
        use super::plugin::{InboxLiveness, InboxMessage, InboxResult};
        let dir = super::plugin::inbox_dir(&self.paths.cache_dir, name);
        match super::plugin::inbox_liveness(&dir, started_at_ms, super::plugin::now_ms()) {
            InboxLiveness::Live => {}
            InboxLiveness::Disabled(why) | InboxLiveness::NotLoaded(why) => return Err(why),
        }
        let posted = super::plugin::post(
            &dir,
            &InboxMessage::Command {
                name: "compact".to_owned(),
                args: args.to_owned(),
            },
        )
        .map_err(|error| format!("asking wt's mod failed: {error}"))?;
        let end = tokio::time::Instant::now() + self.mod_settings_wait;
        loop {
            // The mod answers a command once it has run, which for a
            // compaction is when it ends. It takes one before it knows
            // whether it can run it, so a refusal may follow the taking:
            // `compaction_progress` reads that.
            let taken = posted.claimed();
            match posted.result() {
                Some(InboxResult::Refused(why) | InboxResult::Dropped(why)) => {
                    posted.finish();
                    return Err(why);
                }
                None if !taken => {}
                _ => return Ok(posted.id().to_owned()),
            }
            if tokio::time::Instant::now() >= end || cancel.is_cancelled() {
                return match posted.withdraw() {
                    Ok(true) => Err("wt's mod did not take the command".to_owned()),
                    Ok(false) | Err(_) => Ok(posted.id().to_owned()),
                };
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// How the compaction a close waits on (`close_if_idle`'s
    /// `Compacting`) is going: the session must still be the one the
    /// close named (`witness`), marked for that close, unattached, on
    /// `conversation`, with nothing delivered or queued to it.
    pub async fn compaction_progress(
        &self,
        target: &ClaudeSessionTarget,
        witness: &crate::LiveWitness,
        requested_ms: i64,
        conversation: &str,
        command: &str,
        cancel: &CancellationToken,
    ) -> Result<wt_core::compact_close::Seen, ClaudeSessionManagerError> {
        use wt_core::compact_close::Seen;
        use wt_core::session_state::{Activity, WorkKind};
        let name = self.tmux_name(target);
        let sessions = self.marked_sessions(cancel).await?;
        let Some(live) = sessions.iter().find(|session| session.name == name) else {
            return Ok(Seen::Gone);
        };
        if live.id != witness.tmux_id || live.created_at != witness.created_at {
            return Ok(Seen::Changed("it was replaced".to_owned()));
        }
        if live.close_requested_at != Some(requested_ms) {
            return Ok(Seen::Changed("its close was taken back".to_owned()));
        }
        if live.attached_clients > 0 {
            return Ok(Seen::Changed("a terminal attached".to_owned()));
        }
        if SessionLock::acquire_within(
            &self.paths.lock_dir,
            &crate::locks::claude_send_lock_key(&name),
            Duration::ZERO,
            cancel,
        )
        .await?
        .is_none()
        {
            return Ok(Seen::Changed("a message is being delivered".to_owned()));
        }
        let (read, entry) = match self.read_live(target).await? {
            Ok(read) => read,
            Err(_) => return Ok(Seen::Unknown),
        };
        if entry.session_id != conversation {
            return Ok(Seen::Changed("it moved to another conversation".to_owned()));
        }
        if read.state.attention.queued > 0 {
            return Ok(Seen::Changed("a message is queued".to_owned()));
        }
        let compacted = read
            .compaction
            .compacted_at
            .is_some_and(|at| at >= requested_ms);
        if compacted && read.compaction.replied_since_compaction() {
            return Ok(Seen::Changed(AFTER_COMPACTION_TURN.to_owned()));
        }
        Ok(match read.state.activity {
            Activity::Working {
                work: WorkKind::Compacting,
            } => Seen::Compacting,
            _ if compacted => Seen::Compacted {
                settled: !matches!(
                    read.state.activity,
                    Activity::Working { .. } | Activity::Starting
                ),
            },
            Activity::Finished => {
                let inbox = super::plugin::inbox_dir(&self.paths.cache_dir, &name);
                super::plugin::refusal(&inbox, command).map_or(Seen::Waiting, Seen::Refused)
            }
            Activity::Working { .. } => Seen::Changed("it started another turn".to_owned()),
            Activity::Starting | Activity::Unknown { .. } => Seen::Unknown,
            _ => Seen::Changed(
                read.state
                    .close_kept()
                    .map_or(
                        "it is no longer idle",
                        wt_core::session_state::KeptReason::text,
                    )
                    .to_owned(),
            ),
        })
    }

    /// Take back the pending close requested at `requested_ms`, when the
    /// session still carries it: it stays open and may be closed again.
    pub async fn forget_close(
        &self,
        target: &ClaudeSessionTarget,
        witness: &crate::LiveWitness,
        requested_ms: i64,
        cancel: &CancellationToken,
    ) -> Result<(), ClaudeSessionManagerError> {
        let name = self.tmux_name(target);
        let sessions = self.marked_sessions(cancel).await?;
        let ours = sessions.iter().any(|session| {
            session.name == name
                && session.id == witness.tmux_id
                && session.created_at == witness.created_at
                && session.close_requested_at == Some(requested_ms)
        });
        if ours {
            self.tmux
                .set_option(
                    &OptionScope::Session(name),
                    wt_tmux::CLOSE_AFTER_COMPACT_OPTION,
                    None,
                    cancel,
                )
                .await?;
        }
        Ok(())
    }

    /// How many live Claude slots run a process whose wt mod cannot report
    /// its settings (it started before wt's mod could), so a restart onto
    /// an update leaves them alone until they are started again.
    pub async fn sessions_predating_settings(
        &self,
        cancel: &CancellationToken,
    ) -> Result<usize, ClaudeSessionManagerError> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as i64);
        let mut count = 0;
        for session in crate::slots::list_running_sessions(&self.tmux, cancel).await? {
            let scope = OptionScope::Session(session.name.clone());
            if self
                .tmux
                .get_option(&scope, CLAUDE_SLOT_OPTION, cancel)
                .await?
                .is_none()
            {
                continue;
            }
            let dir = super::plugin::inbox_dir(&self.paths.cache_dir, &session.name);
            let capable = super::plugin::inbox_liveness(&dir, 0, now)
                == super::plugin::InboxLiveness::Live
                && super::plugin::inbox_reads_settings(&dir);
            count += usize::from(!capable);
        }
        Ok(count)
    }

    /// The Claude Code build a process this manager starts now would run
    /// (`update::installed_version`), or `None` when the install does not
    /// say.
    pub fn installed_version(&self) -> Option<String> {
        let path = self
            .spawn_path
            .clone()
            .unwrap_or_else(|| std::env::var("PATH").unwrap_or_default());
        super::update::installed_version(&path)
    }

    /// Restart the slot's live session onto `installed`, the build a new
    /// `claude` runs, when the process runs an earlier one and could be
    /// closed as idle now (`close_if_idle`'s evidence: no terminal attached,
    /// nothing being delivered, no restack or removal holding the checkout,
    /// its turn finished with nothing pending, queued or running, no unsent
    /// draft). It must still be the session the caller saw (`witness`) and
    /// hold the slot's own conversation, the one a start resumes.
    ///
    /// A restart never changes what the session may do: its mod reports the
    /// permission mode and model in force, which the new process is started
    /// with (after the slot's own launch arguments, so they win) and must
    /// report again; a session holding permissions granted for this session
    /// alone, which no flag carries over, is kept. Without a mod that
    /// answers, nothing is known and the session is kept.
    ///
    /// Under the checkout gate and the send and session locks, the session
    /// ends and the slot starts again as F12 starts it, on `--resume` of
    /// the same conversation; a delivery waiting on the send lock reaches the
    /// new process. From the kill on, every outcome but `Restarted` is
    /// `Failed`, so an ended slot is always reported.
    pub async fn restart_if_outdated(
        &self,
        target: &ClaudeSessionTarget,
        witness: &crate::LiveWitness,
        installed: &str,
        runner: &wt_platform::process::ProcessRunner,
        cancel: &CancellationToken,
    ) -> Result<crate::UpdateRestart, ClaudeSessionManagerError> {
        use crate::UpdateRestart as Outcome;
        let kept = |why: &str| Ok(Outcome::Kept(why.to_owned()));
        let settled = |why: String| Ok(Outcome::Settled(why));
        let name = self.tmux_name(target);
        let Some(_gate) = crate::locks::CheckoutGate::enter(&self.paths.lock_dir, &target.slug)?
        else {
            return kept("a restack or removal holds its checkout");
        };
        let Some(_sending) = SessionLock::acquire_within(
            &self.paths.lock_dir,
            &crate::locks::claude_send_lock_key(&name),
            Duration::ZERO,
            cancel,
        )
        .await?
        else {
            return kept("a message is being delivered");
        };
        let Some(_session) = SessionLock::acquire_within(
            &self.paths.lock_dir,
            &self.lock_key(target),
            self.close_lock_wait,
            cancel,
        )
        .await?
        else {
            return kept("it is starting or stopping");
        };
        let live = match self.unattended(&name, witness, cancel).await? {
            Ok(Some(live)) => live,
            Ok(None) => return Ok(Outcome::Gone),
            Err(why) => return Ok(Outcome::Kept(why)),
        };
        if live
            .close_requested_at
            .is_some_and(|at| wt_core::compact_close::close_pending(at, super::plugin::now_ms()))
        {
            return kept(wt_core::session_state::KeptReason::Closing.text());
        }
        if self.slot_is_own(target, cancel).await? == Some(false) {
            return settled("its tmux name belongs to another slot".to_owned());
        }
        let entry = match self.live_entry(target) {
            Ok(entry) => entry,
            Err(why) => return Ok(Outcome::Kept(why)),
        };
        let launched = self.resumed_conversation(target);
        if entry.session_id != launched {
            return settled(
                "it holds a conversation started in it with /clear or /resume".to_owned(),
            );
        }
        let Some(running) = entry.version().map(str::to_owned) else {
            return settled("Claude Code did not record its version".to_owned());
        };
        match super::update::is_newer(installed, &running) {
            Some(true) => {}
            Some(false) => return Ok(Outcome::Current),
            None => return settled(format!("cannot compare {running} with {installed}")),
        }
        if self.installed_version().as_deref() != Some(installed) {
            return kept("the installed version changed");
        }
        let settings = match self.mod_settings(&name, entry.started_at, cancel).await {
            Ok(settings) => settings,
            Err(ModRead::Unsupported(why)) => return settled(why),
            Err(ModRead::Failed(why)) => return Ok(Outcome::Kept(why)),
        };
        let decided = match self
            .live_decision(
                target,
                &live,
                wt_core::SessionState::close_kept,
                Some(settings.draft_chars > 0),
                runner,
                cancel,
            )
            .await?
        {
            Ok(decided) => decided,
            Err(why) => return Ok(Outcome::Kept(why)),
        };
        let compaction = self.compaction_settings(target);
        if compaction.idle_compaction
            && wt_core::compact_close::awaits_idle_compaction(&decided.close_facts(
                false,
                super::plugin::now_ms(),
                &compaction,
            ))
        {
            return kept("waiting for its idle compaction");
        }
        let (Some(mode), Some(model), Some(grants)) =
            (&settings.mode, &settings.model, settings.session_grants)
        else {
            return kept("its permission mode, model or session grants are not known");
        };
        if grants > 0 {
            return kept("it holds permissions granted for this session alone");
        }
        // The last look before the kill: a process that replaced it, or a
        // person who attached meanwhile, keeps it. An attach after this read
        // is caught by the kill itself (`kill_session_id_unattached`).
        let live = match self.unattended(&name, witness, cancel).await? {
            Ok(Some(live)) => live,
            Ok(None) => return Ok(Outcome::Gone),
            Err(why) => return Ok(Outcome::Kept(why)),
        };
        let carried = [
            "--permission-mode".to_owned(),
            mode.clone(),
            "--model".to_owned(),
            model.clone(),
        ];
        Ok(self
            .restart_live(target, &live, &carried, &settings, &running, installed)
            .await)
    }

    /// End `live` and start the slot again with `carried` after its own
    /// launch arguments, then wait for the new process to register on the
    /// same conversation, on `installed`, idle, and to report `before`'s
    /// mode and model. Anything else, an error included, is `Failed`: the
    /// old process may be gone.
    ///
    /// Not cancellable: once the kill is sent, wt shutting down still
    /// brings the slot back (bounded by `EXIT_GRACE` and the start
    /// timeout), as a drain preserves an accepted mutation.
    async fn restart_live(
        &self,
        target: &ClaudeSessionTarget,
        live: &wt_tmux::SessionInfo,
        carried: &[String],
        before: &super::plugin::SessionSettings,
        running: &str,
        installed: &str,
    ) -> crate::UpdateRestart {
        use crate::UpdateRestart as Outcome;
        let failed = |why: String| Outcome::Failed(why);
        let cancel = &CancellationToken::new();
        // The attach check and the kill are one tmux command: a person who
        // attaches after `unattended` looked either keeps the session or
        // finds it gone.
        match self.tmux.kill_session_id_unattached(&live.id, cancel).await {
            Ok(Some(true)) => {}
            Ok(Some(false)) => return Outcome::Kept("a terminal is attached".to_owned()),
            Ok(None) => return Outcome::Gone,
            Err(error) => return failed(format!("ending it may have failed: {error}")),
        }
        if let Err(error) = self.wait_for_exit("restart", target, cancel).await {
            return failed(format!("it was ended but not started again: {error}"));
        }
        if let Err(error) = self.ensure_slot_locked(target, carried, cancel).await {
            return failed(format!("it was ended but did not start again: {error}"));
        }
        let launched = self.resumed_conversation(target);
        let end = tokio::time::Instant::now() + self.start_timeout;
        let mut seen = format!(
            "it did not register within {}s",
            self.start_timeout.as_secs()
        );
        loop {
            if let Ok(entry) = self.live_entry(target) {
                let version = entry.version().unwrap_or("an unrecorded version");
                seen = if entry.session_id != launched {
                    format!("it came back on conversation {}", entry.session_id)
                } else if version != installed {
                    format!("it came back on {version}")
                } else if entry.status != super::RegistryStatus::Idle {
                    format!("it came back {:?}", entry.status).to_lowercase()
                } else if self.shows_resume_prompt(target, cancel).await {
                    // wt answers it beside the start (`resume_prompt::watch`).
                    "it came back on Claude Code's resume-from-summary dialog".to_owned()
                } else {
                    let name = self.tmux_name(target);
                    match self.mod_settings(&name, entry.started_at, cancel).await {
                        Ok(after) if after.mode == before.mode && after.model == before.model => {
                            return Outcome::Restarted {
                                from: running.to_owned(),
                                to: installed.to_owned(),
                            };
                        }
                        Ok(after) => format!(
                            "it came back in {} mode on {}, not {} on {}",
                            after.mode.as_deref().unwrap_or("an unknown"),
                            after.model.as_deref().unwrap_or("an unknown model"),
                            before.mode.as_deref().unwrap_or("an unknown mode"),
                            before.model.as_deref().unwrap_or("an unknown model"),
                        ),
                        Err(ModRead::Unsupported(why) | ModRead::Failed(why)) => {
                            format!("its mode and model could not be read: {why}")
                        }
                    }
                };
            }
            if tokio::time::Instant::now() >= end {
                return failed(seen);
            }
            tokio::time::sleep(START_POLL).await;
        }
    }

    /// The running slots, with each close marker nobody waits on dropped
    /// (`crate::close_marker::resolve`).
    async fn marked_sessions(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Vec<wt_tmux::SessionInfo>, ClaudeSessionManagerError> {
        let mut sessions = crate::slots::list_running_sessions(&self.tmux, cancel).await?;
        crate::close_marker::resolve(&mut sessions, &self.paths.lock_dir);
        Ok(sessions)
    }

    /// The live session `name` when it is still the one `witness` names and
    /// no terminal is attached; `Ok(None)` when none runs.
    async fn unattended(
        &self,
        name: &str,
        witness: &crate::LiveWitness,
        cancel: &CancellationToken,
    ) -> Result<Result<Option<wt_tmux::SessionInfo>, String>, ClaudeSessionManagerError> {
        let sessions = self.marked_sessions(cancel).await?;
        let Some(live) = sessions.into_iter().find(|session| session.name == name) else {
            return Ok(Ok(None));
        };
        if live.id != witness.tmux_id || live.created_at != witness.created_at {
            return Ok(Err("replaced since the board showed it".to_owned()));
        }
        if live.attached_clients > 0 {
            return Ok(Err("a terminal is attached".to_owned()));
        }
        Ok(Ok(Some(live)))
    }

    /// What the slot's mod reports about the process that registered at
    /// `started_at_ms` (`plugin::SessionSettings`).
    async fn mod_settings(
        &self,
        name: &str,
        started_at_ms: i64,
        cancel: &CancellationToken,
    ) -> Result<super::plugin::SessionSettings, ModRead> {
        use super::plugin::{InboxLiveness, InboxMessage, InboxResult};
        let dir = super::plugin::inbox_dir(&self.paths.cache_dir, name);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as i64);
        let liveness = super::plugin::inbox_liveness(&dir, started_at_ms, now);
        if let InboxLiveness::Disabled(why) = liveness {
            return Err(ModRead::Unsupported(why));
        }
        // A mod rewrites `ready` every few seconds, so one this process
        // wrote says what its mod can do; an older one, or one that never
        // wrote, cannot answer.
        if !(super::plugin::inbox_reads_settings(&dir)
            && super::plugin::ready_written_ms(&dir).is_some_and(|at| at >= started_at_ms))
        {
            return Err(ModRead::Unsupported(
                "it started before wt's mod could report a session's settings".to_owned(),
            ));
        }
        if let InboxLiveness::NotLoaded(why) = liveness {
            return Err(ModRead::Failed(why));
        }
        let posted = super::plugin::post(&dir, &InboxMessage::Settings)
            .map_err(|error| ModRead::Failed(format!("asking wt's mod failed: {error}")))?;
        let end = tokio::time::Instant::now() + self.mod_settings_wait;
        loop {
            match posted.result() {
                Some(InboxResult::Settings(settings)) => {
                    posted.finish();
                    return Ok(settings);
                }
                Some(other) => {
                    posted.finish();
                    return Err(ModRead::Failed(format!(
                        "wt's mod did not report its settings: {other:?}"
                    )));
                }
                None => {}
            }
            if tokio::time::Instant::now() >= end {
                if posted.withdraw().unwrap_or(false) {
                    return Err(ModRead::Failed(
                        "wt's mod did not take the settings read".to_owned(),
                    ));
                }
                posted.finish();
                return Err(ModRead::Failed(
                    "wt's mod did not answer the settings read".to_owned(),
                ));
            }
            tokio::select! { biased; _ = cancel.cancelled() => return Err(ModRead::Failed("cancelled".to_owned())), _ = tokio::time::sleep(Duration::from_millis(50)) => {} }
        }
    }

    /// The registry entry of the slot's live process, or why there is none
    /// to read.
    fn live_entry(&self, target: &ClaudeSessionTarget) -> Result<super::RegistrySession, String> {
        let Ok(found) = self.find(target) else {
            return Err("state unknown: more than one Claude Code process claims it".to_owned());
        };
        let unregistered = || "state unknown: Claude Code has not registered it".to_owned();
        let found = found.ok_or_else(unregistered)?;
        read_registry(&self.paths.sessions_dir())
            .into_iter()
            .find(|entry| entry.pid == found.pid && entry.session_id == found.session_id)
            .ok_or_else(unregistered)
    }

    /// The slot's live process, classified the way the board classifies
    /// it (`super::sessions::live_read`), or why it cannot be.
    async fn read_live(
        &self,
        target: &ClaudeSessionTarget,
    ) -> Result<
        Result<(super::sessions::LiveRead, super::RegistrySession), String>,
        ClaudeSessionManagerError,
    > {
        let entry = match self.live_entry(target) {
            Ok(entry) => entry,
            Err(why) => return Ok(Err(why)),
        };
        let launched = target.conversation_id(&canonical(&target.cwd));
        // The board reads the same process through the same function, so
        // `C` and `S` refuse exactly what the board shows kept, including a
        // conversation started by `/clear` or `/resume` in this process.
        let paths = self.paths.clone();
        let (read, entry) = tokio::task::spawn_blocking(move || {
            (
                super::sessions::live_read(&paths, &entry, &launched, true),
                entry,
            )
        })
        .await
        .map_err(|error| operation("classify", error.to_string()))?;
        Ok(Ok((read, entry)))
    }

    /// Whether the slot's live session `live` may be closed (`C`) or
    /// restacked under (`S`): a fresh classification of its live process
    /// (`super::state::classify`, from its registry entry, wt's hook
    /// snapshot and its live conversation) passes `decide`, nothing but its
    /// allowed helpers runs in its pane, and, for a session without wt's
    /// hooks, no background agent of it runs. Anything else is `Err(why)`.
    /// The caller holds the slot's session and send locks.
    async fn live_decision(
        &self,
        target: &ClaudeSessionTarget,
        live: &wt_tmux::SessionInfo,
        decide: fn(&wt_core::SessionState) -> Option<wt_core::session_state::KeptReason>,
        draft: Option<bool>,
        runner: &wt_platform::process::ProcessRunner,
        cancel: &CancellationToken,
    ) -> Result<Result<Decided, String>, ClaudeSessionManagerError> {
        if self.slot_is_own(target, cancel).await? == Some(false) {
            return Ok(Err("its tmux name belongs to another slot".to_owned()));
        }
        let (
            super::sessions::LiveRead {
                mut state,
                hooked,
                transcript,
                compaction,
            },
            entry,
        ) = match self.read_live(target).await? {
            Ok(read) => read,
            Err(why) => return Ok(Err(why)),
        };
        // Neither the registry nor the hooks see the prompt box: its mod
        // reads it, when the decision turns on it (`draft`, when the
        // caller has read it already). Unread is not empty.
        state.attention.draft = draft;
        if let Some(kept) = decide(&state) {
            return Ok(Err(kept.text().to_owned()));
        }
        // Backstop for work the registry and hooks do not report: a command
        // the agent left running in its pane (`wt wait` and the like).
        let panes = self.tmux.list_panes(&live.id, cancel).await?;
        let pids = panes.iter().filter_map(|pane| pane.pid).collect::<Vec<_>>();
        let Some(processes) = crate::process_tree::list_processes(runner, cancel).await else {
            return Ok(Err(
                "state unknown: the process list is unavailable".to_owned()
            ));
        };
        let mut allow = crate::process_tree::Allowlist::builtin();
        allow.servers = crate::process_tree::claude_mcp_servers(&self.paths.home, &target.cwd);
        // Rooted at the process the registry names, which must be in this
        // slot's pane: a name match could take wt's supervisor for it.
        match crate::process_tree::pane_work(
            &processes,
            &pids,
            wt_core::HarnessId::Claude,
            Some(entry.pid),
            &allow,
        ) {
            crate::process_tree::PaneWork::Idle => {}
            crate::process_tree::PaneWork::Running(command) => {
                return Ok(Err(format!("running {command}")));
            }
            crate::process_tree::PaneWork::Unknown(why) => return Ok(Err(why)),
        }
        // Builds that keep the registry `busy` while a background subagent
        // runs say so above, and so do wt's hooks. Without hooks, an older
        // build's in-process agent shows only in its transcript.
        if !hooked {
            // Under the project directory that holds the live transcript.
            let Some(project) = transcript.path().and_then(Path::parent).map(Path::to_owned) else {
                return Ok(Err(
                    "state unknown: its conversation's files were not found".to_owned(),
                ));
            };
            let conversation = entry.session_id.clone();
            let agent_running = tokio::task::spawn_blocking(move || {
                background_agent_running(&project, &conversation)
            })
            .await
            // A scan that could not finish proves nothing: keep the session.
            .unwrap_or(true);
            if agent_running {
                return Ok(Err("a background agent is running".to_owned()));
            }
        }
        // Last, as the costliest read: a draft the decision turns on and
        // the caller has not read. A process whose mod cannot report it
        // (started before wt's mod could) is judged as before wt read
        // drafts, so closing idle sessions keeps working for it; a mod
        // that can and does not answer keeps the session.
        if state.attention.draft.is_none() {
            let mut drafted = state;
            drafted.attention.draft = Some(true);
            if let Some(kept) = decide(&drafted) {
                match self
                    .mod_settings(&self.tmux_name(target), entry.started_at, cancel)
                    .await
                {
                    Ok(settings) if settings.draft_chars > 0 => {
                        return Ok(Err(kept.text().to_owned()));
                    }
                    Ok(_) | Err(ModRead::Unsupported(_)) => {}
                    Err(ModRead::Failed(why)) => {
                        return Ok(Err(format!("its prompt box could not be read: {why}")));
                    }
                }
            }
        }
        Ok(Ok(Decided {
            hooked,
            compaction,
            conversation: entry.session_id,
            started_at: entry.started_at,
        }))
    }

    /// For a restack of this slot's checkout: what its live session is
    /// doing, on the evidence closing it as idle needs (`Err(why)` when
    /// that evidence says it works or cannot tell). No live session is an
    /// idle one. The caller holds the checkout's gate, so no wt delivery
    /// starts or messages the slot meanwhile; a start or stop already under
    /// way is waited out here.
    pub async fn restack_check(
        &self,
        target: &ClaudeSessionTarget,
        runner: &wt_platform::process::ProcessRunner,
        cancel: &CancellationToken,
    ) -> Result<Result<crate::IdleCheck, String>, ClaudeSessionManagerError> {
        let Some(_session) = SessionLock::acquire_within(
            &self.paths.lock_dir,
            &self.lock_key(target),
            self.close_lock_wait,
            cancel,
        )
        .await?
        else {
            return Ok(Err("its session is starting or stopping".to_owned()));
        };
        let name = self.tmux_name(target);
        // A slot whose every pane is dead (a killed Claude) runs nothing:
        // no live session, as the board and `wt fleet` read it.
        let sessions = crate::slots::list_running_sessions(&self.tmux, cancel).await?;
        Ok(Ok(
            match sessions.iter().find(|session| session.name == name) {
                None => crate::IdleCheck::default(),
                Some(live) => match self
                    .live_decision(
                        target,
                        live,
                        wt_core::SessionState::restack_blocks,
                        None,
                        runner,
                        cancel,
                    )
                    .await?
                {
                    Ok(_) => crate::IdleCheck {
                        asking: false,
                        attached: live.attached_clients > 0,
                    },
                    Err(why) => return Ok(Err(why)),
                },
            },
        ))
    }

    pub async fn stale_shims(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Vec<String>, ClaudeSessionManagerError> {
        let _ = cancel;
        Ok(stale_harness_shims(&self.paths.cache_dir))
    }

    /// A handoff outlives its launch only if wt or tmux died before the pane
    /// read it. Registration has long finished by this age.
    fn reap_handoffs(&self) {
        auth::reap_stale_handoffs(
            &self.paths.cache_dir.join("auth"),
            self.start_timeout.max(Duration::from_secs(60)) * 2,
        );
    }

    pub fn tmux_name(&self, target: &ClaudeSessionTarget) -> String {
        claude_tmux_name(&target.slug, target.managed_name.as_deref())
    }

    async fn start_locked(
        &self,
        target: &ClaudeSessionTarget,
        cancel: &CancellationToken,
    ) -> Result<(ClaudeSessionInfo, bool), ClaudeSessionManagerError> {
        let name = self.tmux_name(target);
        // The only regular caller of the handoff reaper: every cold start of
        // any slot removes tokens left by a wt that died mid-launch.
        self.reap_handoffs();
        // Query the explicit tmux server before touching the socket path.
        // Errors propagate, preventing a duplicate cold start on uncertainty.
        let present = self.tmux.session_exists(&name, cancel).await?;
        let dead = if present {
            self.dead_agent_pane(target, &name, cancel).await?
        } else {
            None
        };
        let existed = present && dead.is_none();
        if !existed {
            self.settle_inspector(&name).await;
            self.prepare_inspector(&name)?;
        }
        // A token handoff lives until Claude registers or the start fails.
        let mut handoff = if existed {
            None
        } else {
            self.select_account(target, &name, cancel).await?
        };
        let started = if existed {
            true
        } else if let Some(pane) = &dead {
            self.respawn(target, &name, pane, handoff.as_ref(), &[], cancel)
                .await?;
            false
        } else {
            match self
                .create(target, &name, handoff.as_ref(), &[], cancel)
                .await
            {
                Ok(()) => false,
                Err(error) => {
                    if self.tmux.session_exists(&name, cancel).await? {
                        true
                    } else {
                        return Err(error);
                    }
                }
            }
        };
        if let Some(session) = self.wait_for_registry(target, cancel).await? {
            return Ok((session, started));
        }
        if started {
            // An existing session whose Claude never came up is recreated
            // once: tmux refuses a duplicate name, so every later start would
            // adopt it and time out again. One this call created is not, as a
            // second attempt would fail the same way.
            //
            // Only a session stamped at creation as this slot is known to
            // hold nothing but a Claude that never registered.
            if self.slot_is_own(target, cancel).await? != Some(true) {
                return Err(foreign_slot("start", &name));
            }
            // A person attached to the slot owns whatever startup prompt keeps
            // Claude from registering; recycling would close it under them.
            self.refuse_attended(&name, cancel).await?;
            let before = self.pane_tail(&name, cancel).await;
            // Select the account before stopping the unregistered slot, so a
            // failing helper leaves it exactly as it was.
            handoff = self.select_account(target, &name, cancel).await?;
            // The helper is an external command that can take seconds, long
            // enough for a person to attach.
            self.refuse_attended(&name, cancel).await?;
            self.tmux.kill_session(&name, cancel).await?;
            self.settle_inspector(&name).await;
            self.prepare_inspector(&name)?;
            self.create(target, &name, handoff.as_ref(), &[], cancel)
                .await?;
            if let Some(session) = self.wait_for_registry(target, cancel).await? {
                return Ok((session, false));
            }
            let after = self.pane_tail(&name, cancel).await;
            return Err(operation(
                "start",
                format!(
                    "Claude did not register within {}s after recycling the pre-existing {name} session. Before:\n{before}\nNow:\n{after}",
                    self.start_timeout.as_secs()
                ),
            ));
        }
        let pane = self.pane_tail(&name, cancel).await;
        Err(operation(
            "start",
            format!(
                "Claude started but did not register within {}s. Its pane ({name}) holds:\n{pane}",
                self.start_timeout.as_secs()
            ),
        ))
    }

    /// The slot's agent pane (`slots::agent_pane`, across every window)
    /// when its Claude is gone (`kill -9`, a crash) and only
    /// `remain-on-exit` keeps it, in a session stamped as this slot's own.
    /// It is started again in place (`respawn`): a window a person opened
    /// in the slot, and anyone attached, keep what they have.
    async fn dead_agent_pane(
        &self,
        target: &ClaudeSessionTarget,
        name: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<String>, ClaudeSessionManagerError> {
        let panes = self.tmux.list_panes(name, cancel).await?;
        let Some(pane) = crate::slots::agent_pane(&panes).filter(|pane| pane.dead) else {
            return Ok(None);
        };
        if self.slot_is_own(target, cancel).await? != Some(true) {
            return Ok(None);
        }
        Ok(Some(pane.id.clone()))
    }

    /// Wait, at most `INSPECTOR_OWNER_EXIT`, for the process recorded as the
    /// owner of the slot's Inspector socket to exit, so a socket a dying
    /// Claude still holds is judged once it is gone.
    async fn settle_inspector(&self, tmux_name: &str) {
        let socket = inspector_socket_path(&self.paths.cache_dir, tmux_name);
        let mut pid_file = socket.into_os_string();
        pid_file.push(".pid");
        let Some(pid) = fs::read_to_string(&pid_file)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
        else {
            return;
        };
        let end = tokio::time::Instant::now() + INSPECTOR_OWNER_EXIT;
        while super::registry::pid_alive(pid) && tokio::time::Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn refuse_attended(
        &self,
        name: &str,
        cancel: &CancellationToken,
    ) -> Result<(), ClaudeSessionManagerError> {
        if self.attended(name, cancel).await? {
            return Err(operation(
                "start",
                format!(
                    "Claude in {name} has not registered after {}s and a person is attached to it. The session was left running: finish its startup there, then retry",
                    self.start_timeout.as_secs()
                ),
            ));
        }
        Ok(())
    }

    async fn attended(
        &self,
        name: &str,
        cancel: &CancellationToken,
    ) -> Result<bool, ClaudeSessionManagerError> {
        Ok(self
            .tmux
            .list_sessions(cancel)
            .await?
            .iter()
            .any(|session| session.name == name && session.attached_clients > 0))
    }

    async fn wait_for_registry(
        &self,
        target: &ClaudeSessionTarget,
        cancel: &CancellationToken,
    ) -> Result<Option<ClaudeSessionInfo>, ClaudeSessionManagerError> {
        let end = tokio::time::Instant::now() + self.start_timeout;
        loop {
            if let Some(session) = self.find(target)? {
                return Ok(Some(session));
            }
            if tokio::time::Instant::now() >= end {
                return Ok(None);
            }
            tokio::select! { biased; _ = cancel.cancelled() => return Err(operation("wait", "cancelled while waiting for Claude registration")), _ = tokio::time::sleep(START_POLL) => {} }
        }
    }

    /// Run the slot's token helper, if one applies, and write the handoff
    /// before anything is created or stopped, so a failing helper leaves no
    /// session that could run with another login.
    async fn select_account(
        &self,
        target: &ClaudeSessionTarget,
        tmux_name: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<TokenHandoff>, ClaudeSessionManagerError> {
        let Some(auth) = self
            .launch_auth
            .as_ref()
            .filter(|auth| auth.applies_to(target))
        else {
            return Ok(None);
        };
        let config_dir = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from);
        auth::check_settings(&auth::settings_files(
            &self.paths.home,
            &canonical(&target.cwd),
            config_dir.as_deref(),
        ))?;
        let token = auth.fetch(cancel).await?;
        Ok(Some(
            TokenHandoff::write(&self.paths.cache_dir.join("auth"), tmux_name, &token)
                .map_err(ClaudeAuthError::handoff)?,
        ))
    }

    async fn create(
        &self,
        target: &ClaudeSessionTarget,
        tmux_name: &str,
        handoff: Option<&TokenHandoff>,
        carried: &[String],
        cancel: &CancellationToken,
    ) -> Result<(), ClaudeSessionManagerError> {
        let create = self.launch(target, tmux_name, handoff, carried)?;
        // The slot's identity (see `slot_is_own`), not its conversation.
        let slot = claude_session_id(&create.cwd, target.managed_name.as_deref());
        let mut options = vec![(CLAUDE_SLOT_OPTION, slot.as_str())];
        if handoff.is_some() {
            // Recorded for the restart notice only; Claude has its token.
            options.push((LAUNCH_AUTH_OPTION, LAUNCH_AUTH_TOKEN_COMMAND));
        }
        self.tmux
            .create_session_with_options(&create, &options, cancel)
            .await?;
        Ok(())
    }

    /// Start Claude again in the slot's dead agent pane (`pane_id`), with a
    /// launch built now, as `create` would. The session, its stamp and any
    /// window a person opened in it stay.
    async fn respawn(
        &self,
        target: &ClaudeSessionTarget,
        tmux_name: &str,
        pane_id: &str,
        handoff: Option<&TokenHandoff>,
        carried: &[String],
        cancel: &CancellationToken,
    ) -> Result<(), ClaudeSessionManagerError> {
        let launch = self.launch(target, tmux_name, handoff, carried)?;
        self.tmux
            .respawn_dead_pane(pane_id, &launch.cwd, &launch.command, cancel)
            .await?;
        Ok(())
    }

    /// Answer Claude Code's resume-from-summary dialog in every wt Claude
    /// slot whose tmux session started within the watch window, whichever
    /// process started it: the engine's pass, for a session a CLI command
    /// started and left. One step per session per call
    /// (`resume_prompt::step`).
    pub async fn answer_resume_prompts(&self, cancel: &CancellationToken) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs() as i64);
        let Ok(sessions) = crate::slots::list_running_sessions(&self.tmux, cancel).await else {
            return;
        };
        for session in sessions {
            if now.saturating_sub(session.created_at) > super::resume_prompt::WATCH.as_secs() as i64
            {
                continue;
            }
            let scope = OptionScope::Session(session.name.clone());
            if !matches!(
                self.tmux
                    .get_option(&scope, CLAUDE_SLOT_OPTION, cancel)
                    .await,
                Ok(Some(_))
            ) {
                continue;
            }
            super::resume_prompt::step(&self.tmux, &self.paths.lock_dir, &session.name, cancel)
                .await;
        }
    }

    /// Start watching session `name` for the dialog for what is left of the
    /// window after its process started at `started_at_ms`: a sender
    /// waiting on a session it may just have resumed.
    pub(super) fn watch_resume_prompt(&self, name: &str, started_at_ms: i64) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as i64);
        let left = super::resume_prompt::WATCH.saturating_sub(Duration::from_millis(
            now.saturating_sub(started_at_ms).max(0) as u64,
        ));
        if !left.is_zero() {
            super::resume_prompt::watch(
                self.tmux.clone(),
                self.paths.lock_dir.clone(),
                name.to_owned(),
                left,
            );
        }
    }

    /// Whether the slot's agent pane shows Claude Code's resume-from-summary
    /// dialog (`resume_prompt`).
    async fn shows_resume_prompt(
        &self,
        target: &ClaudeSessionTarget,
        cancel: &CancellationToken,
    ) -> bool {
        let Ok(panes) = self.tmux.list_panes(&self.tmux_name(target), cancel).await else {
            return false;
        };
        let Some(pane) = crate::slots::agent_pane(&panes) else {
            return false;
        };
        self.tmux
            .capture_pane(&PaneTarget::id(pane.id.clone()), None, cancel)
            .await
            .is_ok_and(|screen| super::resume_prompt::key_for(&screen).is_some())
    }

    /// When Claude Code compacts in the slot's checkout, by the settings
    /// its session reads.
    fn compaction_settings(&self, target: &ClaudeSessionTarget) -> auth::CompactionSettings {
        auth::CompactionSettings::read(&auth::settings_files(
            &self.paths.home,
            &canonical(&target.cwd),
            Some(&self.paths.config_dir),
        ))
    }

    /// The transcript of the conversation the slot holds; a launch resumes
    /// it when it exists.
    fn conversation_path(&self, target: &ClaudeSessionTarget) -> PathBuf {
        self.paths
            .config_dir
            .join("projects")
            .join(super::identity::project_slug(&canonical(&target.cwd)))
            .join(format!(
                "{}.jsonl",
                target.conversation_id(&canonical(&target.cwd))
            ))
    }

    /// The slot's pane command: the Inspector guard, the environment, the
    /// stderr capture and `claude` with wt's settings and launch arguments.
    fn launch(
        &self,
        target: &ClaudeSessionTarget,
        tmux_name: &str,
        handoff: Option<&TokenHandoff>,
        carried: &[String],
    ) -> Result<CreateSession, ClaudeSessionManagerError> {
        let spawn = self
            .harness
            .build_spawn_command(&crate::HarnessSpawnRequest {
                generation: target.generation,
                worktree_path: canonical(&target.cwd),
                slug: target.slug.clone(),
                managed_name: target.managed_name.clone(),
                resume_session_id: None,
                display_label: None,
                full_permissions: target.full_permissions,
            });
        let path = self
            .spawn_path
            .clone()
            .unwrap_or_else(|| std::env::var("PATH").unwrap_or_default());
        // Shims are advisory (see `session_path`): without them a child
        // Bun program may contend for the Inspector socket, but Claude starts.
        let shim_path = session_path(&self.paths.cache_dir, &path, &self.tmux);
        let socket = inspector_socket_path(&self.paths.cache_dir, tmux_name);
        fs::create_dir_all(socket.parent().unwrap_or(Path::new(".")))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(socket.parent().unwrap(), fs::Permissions::from_mode(0o700))?;
        }
        let inspector_url = socket
            .to_str()
            .filter(|s| url_path_safe(s))
            .map(|s| format!("ws+unix://{s}"));
        let inbox = super::plugin::inbox_dir(&self.paths.cache_dir, tmux_name);
        let mod_dir = self.prepare_mod(&inbox);
        let stderr_path = self
            .paths
            .cache_dir
            .join("sessions")
            .join(format!("{tmux_name}.err"));
        fs::create_dir_all(stderr_path.parent().unwrap())?;
        // The pane runs this again on every retry (tmux `respawn-pane`), with
        // no wt process to prepare it: it removes the Inspector socket a dead
        // predecessor left, judged by the pid it recorded, and records its
        // own. A socket whose recorded owner still runs is left alone. A
        // conversation the first run created is resumed, not started again.
        let conversation = self.conversation_path(target);
        let mut command = vec![
            "/bin/sh".to_owned(),
            "-c".to_owned(),
            INSPECTOR_GUARD.to_owned(),
            "sh".to_owned(),
            socket.to_string_lossy().into_owned(),
            conversation.to_string_lossy().into_owned(),
            "env".to_owned(),
        ];
        for var in [
            "TMUX",
            "TMUX_PANE",
            "WT_AGENT",
            "WT_ID",
            "BROWSER_CONTROL_SESSION",
            "NO_COLOR",
            "NO_COLOUR",
        ]
        .iter()
        .chain(CLAUDE_ENV_TO_CLEAR)
        {
            command.extend(["-u".to_owned(), (*var).to_owned()]);
        }
        // A session started without the mod has no inbox. One inherited from
        // the tmux server (started inside another wt session) is that
        // session's, not this one's.
        if mod_dir.is_none() {
            command.extend(["-u".to_owned(), super::plugin::INBOX_ENV.to_owned()]);
        }
        // Only the selected launch drops credentials Claude ranks above the
        // token; every other session keeps its environment as it was.
        if handoff.is_some() {
            for var in OVERRIDING_AUTH_ENV
                .iter()
                .chain(REDIRECTING_ENV)
                .chain(&[CLAUDE_OAUTH_TOKEN_ENV])
            {
                command.extend(["-u".to_owned(), (*var).to_owned()]);
            }
        }
        command.push(format!("PATH={shim_path}"));
        command.push(format!("HOME={}", self.paths.home.to_string_lossy()));
        command.push(format!("WT_AGENT={}", target.slug));
        let worktree_id = self.ids.label(&target.slug);
        if let Some(id) = &worktree_id {
            command.push(format!("WT_ID={id}"));
        }
        command.extend(
            self.launch_env
                .iter()
                .map(|(name, value)| format!("{name}={value}")),
        );
        if mod_dir.is_some() {
            command.push(format!(
                "{}={}",
                super::plugin::INBOX_ENV,
                inbox.to_string_lossy()
            ));
        }
        if let Some(url) = inspector_url {
            command.push(format!("BUN_INSPECT={url}"));
            // Claude's Bash children would inherit the variable, and a child
            // Bun program such as `claude --version` then dies on the bound
            // socket. The shims skip the harness CLIs, so clear it per command.
            if let Ok(env_file) = bash_env_file(&self.paths.cache_dir) {
                command.push(format!("CLAUDE_ENV_FILE={}", env_file.to_string_lossy()));
            }
        }
        match handoff {
            Some(handoff) => command.extend([
                "bash".into(),
                "-c".into(),
                auth::pane_script(),
                "_".into(),
                stderr_path.to_string_lossy().into_owned(),
                handoff.path().to_string_lossy().into_owned(),
            ]),
            None => command.extend([
                "bash".into(),
                "-c".into(),
                "p=$1; shift; exec \"$@\" 2> \"$p\"".into(),
                "_".into(),
                stderr_path.to_string_lossy().into_owned(),
            ]),
        }
        let claude_at = command.len();
        command.push(spawn.program.to_string_lossy().into_owned());
        command.extend(spawn.args);
        // Only a worktree's session owns a status and a pull request, so only
        // it gets the worker protocol. Claude Code records a conversation's
        // prompt on its first request and keeps it through a resume until the
        // conversation compacts, which rebuilds it from this flag.
        if worktree_id.is_some() {
            match crate::protocol::protocol_file(&self.paths.cache_dir) {
                Ok(path) => command.extend([
                    "--append-system-prompt-file".to_owned(),
                    path.to_string_lossy().into_owned(),
                ]),
                Err(error) => {
                    tracing::warn!(%error, "Claude session starts without wt's worker protocol")
                }
            }
        }
        // `--plugin-dir` adds to the plugins the person loads through
        // `CLAUDE_CODE_PLUGIN_DIRS`; it does not replace them.
        if let Some(dir) = &mod_dir {
            command.extend([
                "--plugin-dir".to_owned(),
                dir.to_string_lossy().into_owned(),
            ]);
        }
        // wt's hook recorder, on every launch and resume: the settings file
        // is wt's own, and `--settings` adds it above the user's and the
        // project's settings without touching either.
        if let Some(settings) = self.hook_settings() {
            command.extend([
                "--settings".to_owned(),
                settings.to_string_lossy().into_owned(),
            ]);
        }
        for extra in self
            .launch_args
            .iter()
            .filter(|extra| extra.applies_to(target))
        {
            command.extend(extra.args.iter().cloned());
        }
        // After the configured arguments, so the target's own choice wins
        // over a mode they name. Claude Code applies it on `--resume` too.
        if target.full_permissions {
            command.extend(FULL_PERMISSIONS_ARGS.map(str::to_owned));
        }
        command.extend(carried.iter().cloned());
        // Claude Code reads only the last `--settings`, so one the person
        // configured would drop wt's hooks: give it both in one file.
        let claude = command.split_off(claude_at);
        command.extend(super::hooks::one_settings_flag(
            &self.paths.cache_dir,
            claude,
        ));
        Ok(CreateSession {
            name: tmux_name.into(),
            cwd: canonical(&target.cwd),
            command,
            width: Some(200),
            height: Some(50),
        })
    }

    /// wt's Claude Code mod for a launch, with the slot's inbox ready for
    /// it. `None` starts Claude without the mod: when the inbox cannot be
    /// made, the mod cannot be written, or managed settings would make
    /// Claude Code exit on `--plugin-dir`. Sends to that session then take
    /// the next route, and the inbox records why for their diagnostics.
    fn prepare_mod(&self, inbox: &Path) -> Option<PathBuf> {
        if let Err(error) = super::plugin::prepare_inbox(inbox) {
            tracing::warn!(inbox = %inbox.display(), %error, "Claude inbox could not be prepared; starting without wt's mod");
            return None;
        }
        let config_dir = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from);
        let skipped = match super::plugin::sideload_blocked(&self.paths.home, config_dir.as_deref())
        {
            Some(reason) => format!(
                "wt started this session without its Claude Code mod because {reason}, which makes Claude Code refuse --plugin-dir"
            ),
            None => match super::plugin::ensure_mod(&self.paths.cache_dir) {
                Ok(dir) => {
                    let _ = super::plugin::record_launch(inbox, None);
                    return Some(dir);
                }
                Err(error) => {
                    format!("wt could not write its Claude Code mod ({error})")
                }
            },
        };
        tracing::info!(inbox = %inbox.display(), reason = %skipped, "Claude session starts without wt's mod");
        let _ = super::plugin::record_launch(inbox, Some(&skipped));
        None
    }

    /// The hook settings file for this manager's sessions, when there is a
    /// stable `wt` to run: the installed launcher, or a build outside a
    /// release's versions directory. Writing it is best-effort; a session
    /// without it is classified from the registry alone.
    fn hook_settings(&self) -> Option<PathBuf> {
        let launcher = crate::shims::stable_launcher(&self.tmux);
        let current = std::env::current_exe().ok();
        let wt = super::hooks::hook_executable(launcher.as_deref(), current.as_deref())?;
        super::hooks::ensure_hook_settings(&self.paths.cache_dir, &wt).ok()
    }

    fn prepare_inspector(&self, tmux_name: &str) -> Result<(), ClaudeSessionManagerError> {
        let socket = inspector_socket_path(&self.paths.cache_dir, tmux_name);
        let parent = socket.parent().expect("Inspector socket has parent");
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // The directory's mode is the only guard: Bun's inspector has no
            // authentication, and whoever opens the socket runs code in Claude.
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
        }
        if let Ok(meta) = fs::symlink_metadata(&socket)
            && meta.file_type().is_socket()
            // A process still listening there owns it; a socket no one
            // answers on is left by a process that died (`kill -9`), and a
            // new Claude Code would fail to bind it.
            && std::os::unix::net::UnixStream::connect(&socket).is_err()
        {
            fs::remove_file(&socket)?;
        }
        Ok(())
    }

    async fn pane_tail(&self, name: &str, cancel: &CancellationToken) -> String {
        match self
            .tmux
            .capture_pane(
                &PaneTarget::active_session_pane(name),
                Some(PANE_TAIL),
                cancel,
            )
            .await
        {
            Ok(text) => {
                let lines: Vec<_> = text.lines().filter(|l| !l.trim().is_empty()).collect();
                if lines.is_empty() {
                    "  (pane is empty — nothing has run in it)".into()
                } else {
                    lines
                        .iter()
                        .rev()
                        .take(8)
                        .rev()
                        .map(|l| format!("  | {}", l.trim_end()))
                        .collect::<Vec<_>>()
                        .join("\n")
                }
            }
            Err(error) => format!("  (pane could not be read: {error})"),
        }
    }

    fn lock_key(&self, target: &ClaudeSessionTarget) -> String {
        crate::locks::claude_session_lock_key(&self.tmux_name(target))
    }
}

fn info_from_registry(r: RegistrySession) -> ClaudeSessionInfo {
    ClaudeSessionInfo {
        session_id: r.session_id,
        cwd: canonical(Path::new(&r.cwd)),
        name: r.name,
        pid: r.pid,
        status: r.status,
        waiting_for: r.waiting_for,
        started_at: r.started_at,
        updated_at: r.updated_at,
    }
}

pub(super) fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_owned()
        } else {
            std::env::current_dir().unwrap_or_default().join(path)
        }
    })
}
fn foreign_slot(operation: &'static str, name: &str) -> ClaudeSessionManagerError {
    self::operation(
        operation,
        format!(
            "tmux session {name} is not recorded as this worktree's Claude session and was left running. Another worktree's agent, dev server or shell owns the name when one slug is the other plus -opencode, -dev or -shell. A Claude session started by an older wt carries no record either: stop it and retry"
        ),
    )
}
fn operation(operation: &'static str, detail: impl Into<String>) -> ClaudeSessionManagerError {
    ClaudeSessionManagerError::Operation {
        operation,
        detail: detail.into(),
    }
}

/// How long a relaunch waits for the previous owner of a slot's Inspector
/// socket to exit.
const INSPECTOR_OWNER_EXIT: Duration = Duration::from_secs(2);

/// The pane's guard for its Inspector socket (`$1`): remove one whose
/// recorded owner (`$1.pid`) is gone, record this pane's pid (kept through
/// the `exec`s that follow), and run the rest of the command. When the
/// conversation's transcript (`$2`) exists, `--session-id` becomes
/// `--resume`: Claude Code refuses to start a conversation id it already
/// has ("Session ID ... is already in use"), which a retry after a crash
/// mid-conversation would otherwise hit. It also names the pane in
/// `WT_CLAUDE_PANE` (`prompts::PANE_ENV`), since the session itself runs
/// without `TMUX`.
const INSPECTOR_GUARD: &str = r#"s=$1; t=$2; shift 2; export WT_CLAUDE_PANE="$TMUX_PANE,$TMUX"; if [ -S "$s" ] && [ -f "$s.pid" ] && ! kill -0 "$(cat "$s.pid" 2>/dev/null)" 2>/dev/null; then rm -f "$s"; fi; echo $$ > "$s.pid"; if [ -s "$t" ]; then for a do shift; if [ "$a" = --session-id ]; then set -- "$@" --resume; else set -- "$@" "$a"; fi; done; fi; exec "$@""#;

/// Claude Code sources `CLAUDE_ENV_FILE` before each Bash command. Running
/// sessions read it while another session starts, so it is replaced whole.
fn bash_env_file(cache_dir: &Path) -> std::io::Result<PathBuf> {
    const BODY: &str = "unset BUN_INSPECT WT_CLAUDE_PANE\n";
    let file = cache_dir.join("claude-bash-env.sh");
    if fs::read_to_string(&file).ok().as_deref() != Some(BODY) {
        fs::create_dir_all(cache_dir)?;
        static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let temporary = cache_dir.join(format!(
            ".claude-bash-env.{}.{sequence}.tmp",
            std::process::id()
        ));
        fs::write(&temporary, BODY)?;
        fs::rename(&temporary, &file).inspect_err(|_| {
            let _ = fs::remove_file(&temporary);
        })?;
    }
    Ok(file)
}

/// RFC 3986 unreserved characters plus `/`. `~` must pass: named sessions
/// (`manager~manager`) put it in their socket path, and a session launched
/// without `BUN_INSPECT` can only be reached by typing into its pane.
fn url_path_safe(path: &str) -> bool {
    path.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"/-_.~".contains(&b))
}

/// How recently an unfinished background agent's transcript must have been
/// written to count as running. One that stopped writing longer ago belongs
/// to a process that has since exited (Claude Code records no end for an
/// agent its process took with it).
const BACKGROUND_AGENT_RECENT: Duration = Duration::from_secs(30 * 60);

/// At most this many recently written agents' metadata is read per close;
/// more than that reads as one still running.
const BACKGROUND_AGENT_SCAN: usize = 64;

/// Whether a background agent of this conversation is still running: its
/// transcript (`<project>/<conversation>/subagents/agent-<id>.jsonl`, or its
/// meta when it has none) was written within [`BACKGROUND_AGENT_RECENT`]
/// and its `agent-<id>.meta.json`, which Claude Code marks `"finished":
/// true` when the agent ends, is not finished. File times are checked before
/// any meta is parsed. An unreadable directory is no evidence either way and
/// reads as none running. Blocking: run it off the async executor.
fn background_agent_running(project: &Path, session_id: &str) -> bool {
    let dir = project.join(session_id).join("subagents");
    let Ok(entries) = fs::read_dir(&dir) else {
        return false;
    };
    let now = std::time::SystemTime::now();
    let recent = |path: &Path| {
        fs::metadata(path)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age <= BACKGROUND_AGENT_RECENT)
    };
    let candidates = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let stem = name.to_str()?.strip_suffix(".meta.json")?.to_owned();
            let transcript = dir.join(format!("{stem}.jsonl"));
            let written = if transcript.exists() {
                recent(&transcript)
            } else {
                recent(&entry.path())
            };
            written.then(|| entry.path())
        })
        .take(BACKGROUND_AGENT_SCAN + 1)
        .collect::<Vec<_>>();
    if candidates.len() > BACKGROUND_AGENT_SCAN {
        return true;
    }
    candidates.iter().any(|meta| {
        !fs::read(meta)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .is_some_and(|meta| meta.get("finished") == Some(&serde_json::Value::Bool(true)))
    })
}

/// How long a session's mod has to answer a settings read.
const MOD_SETTINGS_WAIT: Duration = Duration::from_secs(5);

/// What `live_decision` read of a session it found idle.
struct Decided {
    hooked: bool,
    compaction: super::sessions::Compaction,
    /// The process's current conversation.
    conversation: String,
    started_at: i64,
}

impl Decided {
    /// What `wt_core::compact_close` decides on, for an idle session.
    fn close_facts(
        &self,
        enabled: bool,
        now_ms: i64,
        settings: &auth::CompactionSettings,
    ) -> wt_core::compact_close::CloseFacts {
        wt_core::compact_close::CloseFacts {
            enabled,
            harness: wt_core::HarnessId::Claude,
            hooked: self.hooked,
            idle: true,
            context_tokens: self.compaction.context_tokens,
            min_tokens: settings.idle_min_tokens,
            compacted: self.compaction.since_last_reply(),
            last_request_ms: self.compaction.last_request_ms,
            now_ms,
        }
    }
}

/// Why a session's mod did not report its settings.
enum ModRead {
    /// It never will for this process: no mod, or one too old to answer.
    Unsupported(String),
    /// It did not this time.
    Failed(String),
}

/// How long closing an idle session waits for a start or stop of the same
/// slot to finish before it leaves the session running.
const IDLE_CLOSE_LOCK_WAIT: Duration = Duration::from_secs(5);
/// Why a close that waited on a compaction is not finished: a reply newer
/// than the compaction is a turn started since.
const AFTER_COMPACTION_TURN: &str = "it ran another turn after its compaction";

pub(super) struct SessionLock {
    file: fs::File,
}
impl SessionLock {
    pub(super) async fn acquire(
        lock_dir: &Path,
        key: &str,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Self, ClaudeSessionManagerError> {
        Self::acquire_within(lock_dir, key, timeout, cancel)
            .await?
            .ok_or_else(|| operation("lock", format!("timed out waiting for {key}")))
    }

    /// `None` when another holder kept the lock for all of `timeout`.
    pub(super) async fn acquire_within(
        lock_dir: &Path,
        key: &str,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<Option<Self>, ClaudeSessionManagerError> {
        fs::create_dir_all(lock_dir)?;
        let path = lock_dir.join(format!("{key}.lock"));
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)?;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            // SAFETY: flock only uses the live descriptor and LOCK_NB never blocks.
            let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if result == 0 {
                return Ok(Some(Self { file }));
            }
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EWOULDBLOCK)
                && error.raw_os_error() != Some(libc::EAGAIN)
            {
                return Err(error.into());
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(None);
            }
            tokio::select! { biased; _ = cancel.cancelled() => return Err(operation("lock", "cancelled waiting for session lock")), _ = tokio::time::sleep(Duration::from_millis(40)) => {} }
        }
    }
}
impl Drop for SessionLock {
    fn drop(&mut self) {
        let _ = unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Claude Code writes `agent-<id>.meta.json` beside each subagent's
    /// transcript and sets `"finished": true` when the agent ends.
    #[test]
    fn an_unfinished_recent_background_agent_is_running() {
        let home = tempfile::tempdir().unwrap();
        let cwd = Path::new("/work/repo");
        let project = super::super::project_dir(home.path(), cwd);
        let dir = project.join("conversation").join("subagents");
        fs::create_dir_all(&dir).unwrap();
        let running = || background_agent_running(&project, "conversation");
        assert!(!running(), "no agents");
        fs::write(
            dir.join("agent-a1.meta.json"),
            r#"{"agentType":"x","finished":true}"#,
        )
        .unwrap();
        fs::write(dir.join("agent-a1.jsonl"), "{}\n").unwrap();
        assert!(!running(), "a finished agent");
        fs::write(dir.join("agent-a2.meta.json"), r#"{"agentType":"x"}"#).unwrap();
        fs::write(dir.join("agent-a2.jsonl"), "{}\n").unwrap();
        assert!(running(), "an unfinished agent writing now");
        // Not written for longer than the window: its process is gone.
        let old = std::time::SystemTime::now() - BACKGROUND_AGENT_RECENT - Duration::from_secs(60);
        fs::File::options()
            .write(true)
            .open(dir.join("agent-a2.jsonl"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(!running(), "an agent its exited process left unfinished");
        assert!(!background_agent_running(&project, "other"));
        // Old agents are never parsed, and many recent ones read as running.
        for index in 0..=BACKGROUND_AGENT_SCAN {
            fs::write(dir.join(format!("agent-n{index}.meta.json")), "not json").unwrap();
        }
        assert!(running(), "more recent agents than a close reads");
    }
    use std::num::NonZeroUsize;
    use tempfile::tempdir;
    use wt_platform::process::ProcessRunner;
    use wt_tmux::TmuxServer;

    use super::super::TOKEN_HELPER_TIMEOUT;

    #[test]
    fn claude_environment_url_safety_is_deterministic() {
        assert!(url_path_safe("/tmp/cache/insp/demo.sock"));
        assert!(!url_path_safe("/tmp/cache with spaces/insp/demo.sock"));
        let named = inspector_socket_path(Path::new("/tmp/cache"), "manager~manager");
        assert!(url_path_safe(named.to_str().unwrap()));
    }

    #[test]
    fn bash_children_do_not_inherit_the_inspector() {
        let cache = tempfile::tempdir().unwrap();
        let file = bash_env_file(cache.path()).unwrap();
        let output = std::process::Command::new("bash")
            .args([
                "-c",
                ". \"$1\"; echo \"${BUN_INSPECT-unset} ${WT_CLAUDE_PANE-unset}\"",
                "_",
            ])
            .arg(&file)
            .env("BUN_INSPECT", "ws+unix:///tmp/x.sock")
            .env(super::super::prompts::PANE_ENV, "%1,/tmp/wt,1,0")
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout), "unset unset\n");
        assert_eq!(bash_env_file(cache.path()).unwrap(), file);
    }

    #[tokio::test]
    async fn lock_filenames_match_the_existing_typescript_lock_contract() {
        let tmp = tempdir().unwrap();
        let cancel = CancellationToken::new();
        let lock = SessionLock::acquire(
            tmp.path(),
            "__claude_session__repo~review",
            Duration::from_millis(50),
            &cancel,
        )
        .await
        .unwrap();
        assert!(
            tmp.path()
                .join("__claude_session__repo~review.lock")
                .exists()
        );
        assert!(
            SessionLock::acquire(
                tmp.path(),
                "__claude_session__repo~review",
                Duration::from_millis(20),
                &cancel
            )
            .await
            .is_err()
        );
        drop(lock);
        assert!(
            SessionLock::acquire(
                tmp.path(),
                "__claude_session__repo~review",
                Duration::from_millis(50),
                &cancel
            )
            .await
            .is_ok()
        );
    }

    #[tokio::test]
    async fn manager_starts_and_stops_a_registered_session_on_an_isolated_server() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let bin = tmp.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(home.join(".claude/sessions")).unwrap();
        let fake = bin.join("claude");
        fs::write(&fake, r##"#!/bin/sh
id=
name=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --session-id) id="$2"; shift 2 ;;
    --name) name="$2"; shift 2 ;;
    --resume) id="$2"; shift 2 ;;
    *) shift ;;
  esac
done
mkdir -p "$HOME/.claude/sessions"
printf '{"pid":%s,"sessionId":"%s","cwd":"%s","name":"%s","status":"idle","startedAt":1,"updatedAt":2}\n' "$$" "$id" "$PWD" "$name" > "$HOME/.claude/sessions/$$.json"
exec /bin/sleep 30
"##).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
        let paths = ClaudePaths::new(home, tmp.path().join("cache"));
        let harness = ClaudeHarness::new(paths.clone());
        let tmux = TmuxClient::new(
            ProcessRunner::new(NonZeroUsize::new(4).unwrap()),
            TmuxServer::at(tmp.path().join("tmux.sock"))
                .with_cwd(tmp.path())
                .with_config_file("/dev/null"),
        );
        let manager = ClaudeSessionManager::new(harness, tmux.clone())
            .with_start_timeout(Duration::from_secs(3))
            .with_spawn_path(format!("{}:/usr/bin:/bin", bin.display()));
        let cancel = CancellationToken::new();
        let target = ClaudeSessionTarget {
            full_permissions: false,
            generation: 0,
            slug: "repo-test".into(),
            cwd: tmp.path().to_owned(),
            managed_name: Some("review".into()),
        };
        let (started, cold) = match manager.ensure(&target, &cancel).await {
            Ok(value) => value,
            Err(error) => {
                let stderr =
                    fs::read_to_string(paths.cache_dir.join("sessions/repo-test~review.err"))
                        .unwrap_or_default();
                let registry_files = fs::read_dir(paths.sessions_dir())
                    .map(|x| x.count())
                    .unwrap_or_default();
                let sessions = tmux.list_sessions(&cancel).await.unwrap_or_default();
                let _ = tmux.kill_server(&cancel).await;
                panic!(
                    "isolated Claude start failed: {error}; stderr: {stderr:?}; registry files: {registry_files}; sessions: {sessions:?}"
                );
            }
        };
        let started_id = started.session_id;
        let started_status = started.status;
        // Keep another session alive while checking exact removal. This also
        // checks that stopping the agent does not stop an unrelated session.
        tmux.create_session(
            &CreateSession {
                name: "fixture-keeper".into(),
                cwd: tmp.path().to_owned(),
                command: vec!["/bin/sleep".into(), "60".into()],
                width: None,
                height: None,
            },
            &cancel,
        )
        .await
        .unwrap();
        let exists = tmux
            .session_exists("repo-test~review", &cancel)
            .await
            .unwrap();
        assert!(
            manager
                .stop_exact(&target, "different-session", &cancel)
                .await
                .is_err()
        );
        assert!(
            tmux.session_exists("repo-test~review", &cancel)
                .await
                .unwrap()
        );
        assert!(
            manager
                .stop_exact(&target, &started_id, &cancel)
                .await
                .unwrap()
        );
        assert!(
            !tmux
                .session_exists("repo-test~review", &cancel)
                .await
                .unwrap()
        );
        let remaining = tmux.list_sessions(&cancel).await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].name, "fixture-keeper");
        tmux.kill_server(&cancel).await.unwrap();
        assert!(cold);
        assert_eq!(
            started_id,
            claude_session_id(&fs::canonicalize(tmp.path()).unwrap(), Some("review"))
        );
        assert_eq!(started_status, RegistryStatus::Idle);
        assert!(exists);
    }

    /// A fresh start moves the slot to a new conversation id and a back step
    /// returns it, each only for the live process the request saw. A message
    /// sent while the swap runs, by a sender that read the old generation,
    /// waits for the swap and reaches the new process.
    #[cfg(unix)]
    #[tokio::test]
    async fn fresh_and_back_swap_the_slot_conversation_for_the_process_seen() {
        let tmp = tempdir().unwrap();
        let bin = tmp.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(tmp.path().join("home/.claude/sessions")).unwrap();
        executable(
            &bin.join("claude"),
            r##"#!/bin/sh
id=
name=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --session-id) id="$2"; shift 2 ;;
    --name) name="$2"; shift 2 ;;
    --resume) id="$2"; shift 2 ;;
    *) shift ;;
  esac
done
printf '{"pid":%s,"sessionId":"%s","cwd":"%s","name":"%s","status":"idle","startedAt":1,"updatedAt":2}
' "$$" "$id" "$PWD" "$name" > "$HOME/.claude/sessions/$$.json"
exec /bin/sleep 30
"##,
        );
        let (manager, tmux, paths) = fixture_manager(tmp.path());
        let manager = manager
            .with_start_timeout(Duration::from_secs(3))
            .with_spawn_path(format!("{}:/usr/bin:/bin", bin.display()));
        let cancel = CancellationToken::new();
        let first = ClaudeSessionTarget {
            full_permissions: false,
            generation: 0,
            slug: "repo-test".into(),
            cwd: tmp.path().to_owned(),
            managed_name: None,
        };
        let fresh = ClaudeSessionTarget {
            generation: 1,
            ..first.clone()
        };
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        let witness = |tmux: TmuxClient| async move {
            let live = crate::slots::list_running_sessions(&tmux, &CancellationToken::new())
                .await
                .unwrap()
                .into_iter()
                .find(|session| session.name == "repo-test")
                .unwrap();
            crate::LiveWitness {
                tmux_id: live.id,
                created_at: live.created_at,
            }
        };
        let result = async {
            let (started, _) = match manager.ensure(&first, &cancel).await {
                Ok(started) => started,
                Err(error) => panic!(
                    "{error}; registry: {:?}",
                    fs::read_dir(tmp.path().join("home/.claude/sessions"))
                        .unwrap()
                        .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
                        .collect::<Vec<_>>()
                ),
            };
            assert_eq!(started.session_id, claude_session_id(&cwd, None));
            let seen = witness(tmux.clone()).await;

            // A request that saw another process changes nothing.
            let committed = std::sync::atomic::AtomicBool::new(false);
            let outcome = manager
                .replace_conversation(
                    &first,
                    Some(&crate::LiveWitness {
                        tmux_id: "$999".into(),
                        created_at: seen.created_at,
                    }),
                    async { Ok(()) },
                    async {
                        committed.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok(fresh.clone())
                    },
                    &cancel,
                )
                .await
                .unwrap();
            assert!(
                matches!(outcome, crate::ReplaceOutcome::Stale(_)),
                "{outcome:?}"
            );
            assert!(!committed.load(std::sync::atomic::Ordering::SeqCst));
            assert_eq!(witness(tmux.clone()).await, seen);

            // A swap refused before the process is ended (nothing to go back
            // to, say) leaves the slot running and records nothing.
            let refused = manager
                .replace_conversation(
                    &first,
                    Some(&seen),
                    async { Err("there is no earlier conversation to go back to".to_owned()) },
                    async {
                        committed.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok(fresh.clone())
                    },
                    &cancel,
                )
                .await;
            assert!(refused.is_err());
            assert!(!committed.load(std::sync::atomic::Ordering::SeqCst));
            assert_eq!(witness(tmux.clone()).await, seen);

            let swap = manager.replace_conversation(
                &first,
                Some(&seen),
                async { Ok(()) },
                async { Ok(fresh.clone()) },
                &cancel,
            );
            // A delivery takes the send lock, then the session lock. One that
            // holds the send lock as the swap begins must still get the
            // session lock, so the swap waits for it rather than deadlocking.
            let sending = SessionLock::acquire(
                &paths.lock_dir,
                &crate::locks::claude_send_lock_key("repo-test"),
                Duration::from_secs(1),
                &cancel,
            )
            .await
            .unwrap();
            let message = async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let session = SessionLock::acquire_within(
                    &paths.lock_dir,
                    &manager.lock_key(&first),
                    Duration::from_secs(2),
                    &cancel,
                )
                .await
                .unwrap();
                assert!(
                    session.is_some(),
                    "the swap took the session lock before the send lock"
                );
                drop(session);
                // That delivery reaches the process the swap has not ended yet.
                let (old, _) = manager.ensure(&first, &cancel).await.unwrap();
                assert_eq!(old.session_id, claude_session_id(&cwd, None));
                drop(sending);
                // A later sender that read the old generation waits for the
                // swap and reaches the new process.
                tokio::time::sleep(Duration::from_millis(50)).await;
                manager.ensure(&first, &cancel).await
            };
            let (swapped, delivered) = tokio::join!(swap, message);
            assert_eq!(swapped.unwrap(), crate::ReplaceOutcome::Replaced);
            let (delivered, _) = delivered.unwrap();
            assert_eq!(delivered.session_id, fresh.conversation_id(&cwd));
            assert_ne!(delivered.session_id, claude_session_id(&cwd, None));

            let seen = witness(tmux.clone()).await;
            let back = manager
                .replace_conversation(
                    &fresh,
                    Some(&seen),
                    async { Ok(()) },
                    async { Ok(first.clone()) },
                    &cancel,
                )
                .await
                .unwrap();
            assert_eq!(back, crate::ReplaceOutcome::Replaced);
            let (resumed, _) = manager.ensure(&first, &cancel).await.unwrap();
            assert_eq!(resumed.session_id, claude_session_id(&cwd, None));
        };
        let outcome = tokio::time::timeout(Duration::from_secs(20), result).await;
        let _ = tmux.kill_server(&cancel).await;
        outcome.unwrap();
    }

    /// A full-permissions target's `claude` starts in bypass mode after the
    /// slot's configured arguments, so its own choice wins over a mode they
    /// name; on a new conversation and a resumed one alike. Other targets
    /// never get it.
    #[test]
    fn a_full_permissions_target_starts_in_bypass_mode_new_or_resumed() {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("one");
        fs::create_dir_all(&cwd).unwrap();
        let (manager, _tmux, paths) = fixture_manager(tmp.path());
        let manager = manager.with_launch_args(Some(ClaudeLaunchArgs::new(
            "one",
            &cwd,
            vec!["--permission-mode".into(), "plan".into()],
        )));
        let target = |full_permissions| ClaudeSessionTarget {
            slug: "one".into(),
            cwd: cwd.clone(),
            managed_name: None,
            generation: 0,
            full_permissions,
        };
        let args = |full| {
            manager
                .launch(&target(full), "one", None, &[])
                .unwrap()
                .command
                .join(" ")
        };
        let bypass = FULL_PERMISSIONS_ARGS.join(" ");
        let new = args(true);
        assert!(new.contains(" --session-id "), "{new}");
        assert!(
            new.ends_with(&format!("--permission-mode plan {bypass}")),
            "{new}"
        );
        assert!(!args(false).contains("bypassPermissions"));
        let cwd = canonical(&cwd);
        let transcript = paths
            .config_dir
            .join("projects")
            .join(super::super::identity::project_slug(&cwd))
            .join(format!("{}.jsonl", target(true).conversation_id(&cwd)));
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        fs::write(&transcript, "{}\n").unwrap();
        let resumed = args(true);
        assert!(resumed.contains(" --resume "), "{resumed}");
        assert!(resumed.ends_with(&bypass), "{resumed}");
        assert!(!args(false).contains("bypassPermissions"));
    }

    /// A worktree's `claude` gets the worker protocol on a new conversation
    /// and a resumed one; a special slot, which has no worktree ID, does not.
    #[test]
    fn a_worktree_session_carries_the_worker_protocol_new_or_resumed() {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("one");
        fs::create_dir_all(&cwd).unwrap();
        let (manager, _tmux, paths) = fixture_manager(tmp.path());
        let manager = manager.with_worktree_ids(crate::WorktreeIds::new(|slug| {
            (slug == "one").then(|| "B4".to_owned())
        }));
        let target = |slug: &str| ClaudeSessionTarget {
            slug: slug.into(),
            cwd: cwd.clone(),
            managed_name: None,
            generation: 0,
            full_permissions: false,
        };
        let launch = |slug| {
            manager
                .launch(&target(slug), slug, None, &[])
                .unwrap()
                .command
        };
        let protocol = |command: &[String]| {
            command
                .windows(2)
                .find(|pair| pair[0] == "--append-system-prompt-file")
                .map(|pair| fs::read_to_string(&pair[1]).unwrap())
        };
        let new = launch("one");
        assert!(new.contains(&"--session-id".to_owned()), "{new:?}");
        assert_eq!(
            protocol(&new).as_deref(),
            Some(crate::protocol::WORKER_PROTOCOL)
        );
        assert_eq!(protocol(&launch("manager")), None);
        let cwd = canonical(&cwd);
        let transcript = paths
            .config_dir
            .join("projects")
            .join(super::super::identity::project_slug(&cwd))
            .join(format!("{}.jsonl", target("one").conversation_id(&cwd)));
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        fs::write(&transcript, "{}\n").unwrap();
        let resumed = launch("one");
        assert!(resumed.contains(&"--resume".to_owned()), "{resumed:?}");
        assert_eq!(
            protocol(&resumed).as_deref(),
            Some(crate::protocol::WORKER_PROTOCOL)
        );
    }

    /// Changing a live slot's mode ends the process the request saw and
    /// starts the committed target on the same conversation; a stale
    /// witness changes nothing; a slot that is not live is only recorded.
    #[cfg(unix)]
    #[tokio::test]
    async fn relaunch_restarts_the_seen_process_on_its_conversation_or_only_records() {
        let tmp = tempdir().unwrap();
        let bin = tmp.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(tmp.path().join("home/.claude/sessions")).unwrap();
        executable(
            &bin.join("claude"),
            r##"#!/bin/sh
printf '%s\n' "$*" >> "$HOME/launches"
id=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --session-id|--resume) id="$2"; shift 2 ;;
    *) shift ;;
  esac
done
printf '{"pid":%s,"sessionId":"%s","cwd":"%s","status":"idle","startedAt":1,"updatedAt":2}\n' "$$" "$id" "$PWD" > "$HOME/.claude/sessions/$$.json"
exec /bin/sleep 30
"##,
        );
        let (manager, tmux, paths) = fixture_manager(tmp.path());
        let manager = manager
            .with_start_timeout(Duration::from_secs(3))
            .with_spawn_path(format!("{}:/usr/bin:/bin", bin.display()))
            .with_worktree_ids(crate::WorktreeIds::new(|slug| {
                (slug == "repo-test").then(|| "B4".to_owned())
            }));
        let cancel = CancellationToken::new();
        let normal = ClaudeSessionTarget {
            slug: "repo-test".into(),
            cwd: tmp.path().to_owned(),
            managed_name: None,
            generation: 0,
            full_permissions: false,
        };
        let full = ClaudeSessionTarget {
            full_permissions: true,
            ..normal.clone()
        };
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        let launches = || {
            fs::read_to_string(paths.home.join("launches"))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let live = |tmux: TmuxClient| async move {
            crate::slots::list_running_sessions(&tmux, &CancellationToken::new())
                .await
                .unwrap()
                .into_iter()
                .find(|session| session.name == "repo-test")
                .map(|live| crate::LiveWitness {
                    tmux_id: live.id,
                    created_at: live.created_at,
                })
        };
        let result = async {
            manager.ensure(&normal, &cancel).await.unwrap();
            let seen = live(tmux.clone()).await.unwrap();
            // The conversation exists now, so a restart resumes it.
            let transcript = paths
                .config_dir
                .join("projects")
                .join(super::super::identity::project_slug(&cwd))
                .join(format!("{}.jsonl", normal.conversation_id(&cwd)));
            fs::create_dir_all(transcript.parent().unwrap()).unwrap();
            fs::write(&transcript, "{}\n").unwrap();

            let committed = std::sync::atomic::AtomicBool::new(false);
            let stale = manager
                .relaunch(
                    &normal,
                    Some(&crate::LiveWitness {
                        tmux_id: "$999".into(),
                        created_at: seen.created_at,
                    }),
                    async { Ok(()) },
                    async {
                        committed.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok(full.clone())
                    },
                    &cancel,
                )
                .await
                .unwrap();
            assert!(
                matches!(stale, crate::ReplaceOutcome::Stale(_)),
                "{stale:?}"
            );
            assert!(!committed.load(std::sync::atomic::Ordering::SeqCst));
            assert_eq!(live(tmux.clone()).await, Some(seen.clone()));
            assert_eq!(launches().len(), 1);

            let outcome = manager
                .relaunch(
                    &normal,
                    Some(&seen),
                    async { Ok(()) },
                    async { Ok(full.clone()) },
                    &cancel,
                )
                .await
                .unwrap();
            assert_eq!(outcome, crate::ReplaceOutcome::Replaced);
            // The server restarts with the slot, so a new process can reuse
            // the old id; the launch log tells the processes apart.
            let now = live(tmux.clone()).await.unwrap();
            // Starting does not wait for the new process to register.
            for _ in 0..50 {
                if launches().len() > 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let all = launches();
            assert_eq!(all.len(), 2, "{all:?}");
            assert!(!all[0].contains("bypassPermissions"), "{all:?}");
            let id = normal.conversation_id(&cwd);
            assert!(all[1].contains(&format!("--resume {id}")), "{all:?}");
            assert!(
                all[1].ends_with(&FULL_PERMISSIONS_ARGS.join(" ")),
                "{all:?}"
            );
            assert!(
                all.iter()
                    .all(|launch| launch.contains(" --append-system-prompt-file ")),
                "{all:?}"
            );

            // Not live: the commit is recorded and nothing starts.
            tmux.kill_session_id(&now.tmux_id, &cancel).await.unwrap();
            let committed = std::sync::atomic::AtomicBool::new(false);
            let idle = manager
                .relaunch(
                    &full,
                    None,
                    async { Ok(()) },
                    async {
                        committed.store(true, std::sync::atomic::Ordering::SeqCst);
                        Ok(normal.clone())
                    },
                    &cancel,
                )
                .await
                .unwrap();
            assert_eq!(idle, crate::ReplaceOutcome::Replaced);
            assert!(committed.load(std::sync::atomic::Ordering::SeqCst));
            assert_eq!(live(tmux.clone()).await, None);
            assert_eq!(launches().len(), 2);
        };
        let outcome = tokio::time::timeout(Duration::from_secs(20), result).await;
        let _ = tmux.kill_server(&cancel).await;
        outcome.unwrap();
    }

    #[cfg(unix)]
    fn executable(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[cfg(unix)]
    fn tmux_output(socket: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("tmux")
            .arg("-S")
            .arg(socket)
            .args(args)
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr)
    }

    /// Exercises the real tmux spawn boundary: only the selected slot gets
    /// the helper's token, stronger inherited credentials are cleared there
    /// alone, the token never reaches argv or tmux state, and every helper
    /// failure refuses the launch without creating a session.
    #[cfg(unix)]
    #[tokio::test]
    async fn launch_auth_selects_one_slot_account_without_exposing_the_token() {
        const TOKEN: &str = "sk-ant-oat01-fake-token-123";
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let bin = tmp.path().join("bin");
        let wt_source = tmp.path().join("wt-source");
        let other = tmp.path().join("other");
        for dir in [&bin, &wt_source, &other, &home.join(".claude/sessions")] {
            fs::create_dir_all(dir).unwrap();
        }
        executable(
            &bin.join("claude"),
            r##"#!/bin/sh
id=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --session-id|--resume) id="$2"; shift 2 ;;
    *) shift ;;
  esac
done
printf '%s|%s|%s\n' "${CLAUDE_CODE_OAUTH_TOKEN-unset}" "${ANTHROPIC_API_KEY-unset}" "${ANTHROPIC_AUTH_TOKEN-unset}" > "$HOME/auth-$WT_AGENT-${PWD##*/}"
printf '{"pid":%s,"sessionId":"%s","cwd":"%s","status":"idle","startedAt":1,"updatedAt":2}\n' "$$" "$id" "$PWD" > "$HOME/.claude/sessions/$$.json"
exec /bin/sleep 30
"##,
        );
        let runs = tmp.path().join("helper-runs");
        let helper = tmp.path().join("helper-ok");
        executable(
            &helper,
            &format!(
                "#!/bin/sh\necho run >> '{}'\necho 'debug {TOKEN}' >&2\nprintf '%s\\n' '{TOKEN}'\n",
                runs.display()
            ),
        );
        let failing = tmp.path().join("helper-fail");
        executable(
            &failing,
            &format!("#!/bin/sh\necho 'keychain said {TOKEN}' >&2\necho '{TOKEN}'\nexit 3\n"),
        );
        let slow = tmp.path().join("helper-slow");
        executable(&slow, "#!/bin/sh\nexec /bin/sleep 5\n");
        let empty = tmp.path().join("helper-empty");
        executable(&empty, "#!/bin/sh\nexit 0\n");

        let socket = tmp.path().join("tmux.sock");
        let runner = ProcessRunner::new(NonZeroUsize::new(4).unwrap());
        // Inherited work credentials reach every pane through the session
        // environment, as an exported shell variable would.
        let tmux = TmuxClient::new(
            runner.clone(),
            TmuxServer::at(&socket)
                .with_cwd(tmp.path())
                .with_config_file("/dev/null"),
        )
        .with_failure_retention()
        .with_session_environment([
            ("ANTHROPIC_API_KEY".to_owned(), "work-api-key".to_owned()),
            (
                "ANTHROPIC_AUTH_TOKEN".to_owned(),
                "work-auth-token".to_owned(),
            ),
        ]);
        let paths = ClaudePaths::new(&home, tmp.path().join("cache"));
        let manager_with = |command: &Path, timeout: Duration| {
            ClaudeSessionManager::new(ClaudeHarness::new(paths.clone()), tmux.clone())
                .with_start_timeout(Duration::from_secs(5))
                .with_spawn_path(format!("{}:/usr/bin:/bin", bin.display()))
                .with_launch_auth(Some(
                    ClaudeLaunchAuth::token_command(
                        "wt",
                        &wt_source,
                        vec![command.to_string_lossy().into_owned()],
                        runner.clone(),
                    )
                    .with_timeout(timeout),
                ))
        };
        let cancel = CancellationToken::new();
        let wt = ClaudeSessionTarget {
            full_permissions: false,
            generation: 0,
            slug: "wt".into(),
            cwd: wt_source.clone(),
            managed_name: None,
        };
        // Same slug, other checkout: an ordinary worktree, not the wt slot.
        let lookalike = ClaudeSessionTarget {
            full_permissions: false,
            generation: 0,
            slug: "wt".into(),
            cwd: other.clone(),
            managed_name: Some("review".into()),
        };
        let ordinary = ClaudeSessionTarget {
            full_permissions: false,
            generation: 0,
            slug: "repo-one".into(),
            cwd: other.clone(),
            managed_name: None,
        };

        let result: Result<(), String> = async {
            // Every failure refuses the launch, names the helper, and keeps
            // its output (including stderr that echoes the token) private.
            for (command, timeout, expected) in [
                (&failing, TOKEN_HELPER_TIMEOUT, "exited with status 3"),
                (&slow, Duration::from_millis(300), "did not finish within"),
                (&empty, TOKEN_HELPER_TIMEOUT, "printed no token"),
                (
                    &tmp.path().join("missing"),
                    TOKEN_HELPER_TIMEOUT,
                    "could not be run",
                ),
            ] {
                let error = manager_with(command, timeout)
                    .ensure(&wt, &cancel)
                    .await
                    .err()
                    .ok_or("helper failure started Claude")?
                    .to_string();
                if !error.contains(expected) || !error.contains("did not fall back") {
                    return Err(format!("{expected}: {error}"));
                }
                if error.contains(TOKEN) {
                    return Err(format!("error exposed the token: {error}"));
                }
                if tmux
                    .session_exists("wt", &cancel)
                    .await
                    .map_err(|e| e.to_string())?
                {
                    return Err(format!("{expected}: a session was created"));
                }
            }

            // Settings that outrank the token refuse before the helper runs.
            let settings = home.join(".claude/settings.json");
            fs::write(&settings, r#"{"apiKeyHelper":"/bin/work-key"}"#).unwrap();
            let manager = manager_with(&helper, TOKEN_HELPER_TIMEOUT);
            let error = manager
                .ensure(&wt, &cancel)
                .await
                .err()
                .ok_or("conflict started")?;
            if !error.to_string().contains("apiKeyHelper") || runs.exists() {
                return Err(format!("settings conflict: {error}"));
            }
            fs::remove_file(&settings).unwrap();

            let (_, cold) = manager
                .ensure(&wt, &cancel)
                .await
                .map_err(|e| e.to_string())?;
            let (_, other_cold) = manager
                .ensure(&ordinary, &cancel)
                .await
                .map_err(|e| e.to_string())?;
            let (_, lookalike_cold) = manager
                .ensure(&lookalike, &cancel)
                .await
                .map_err(|e| e.to_string())?;
            if !(cold && other_cold && lookalike_cold) {
                return Err("expected three cold starts".into());
            }
            let seen = |agent: &str| {
                fs::read_to_string(home.join(format!("auth-{agent}")))
                    .unwrap_or_default()
                    .trim()
                    .to_owned()
            };
            if seen("wt-wt-source").split('|').collect::<Vec<_>>() != [TOKEN, "unset", "unset"] {
                return Err(format!("wt slot saw {:?}", seen("wt-wt-source")));
            }
            for other in ["repo-one-other", "wt-other"] {
                if seen(other) != "unset|work-api-key|work-auth-token" {
                    return Err(format!("{other} saw {:?}", seen(other)));
                }
            }
            // Adopting a live slot never reruns the helper.
            manager
                .ensure(&wt, &cancel)
                .await
                .map_err(|e| e.to_string())?;
            if fs::read_to_string(&runs)
                .unwrap_or_default()
                .lines()
                .count()
                != 1
            {
                return Err("the helper ran more than once for one launch".into());
            }

            let auth_dir = paths.cache_dir.join("auth");
            if fs::read_dir(&auth_dir)
                .map(|d| d.count())
                .unwrap_or_default()
                != 0
            {
                return Err("the token handoff outlived the launch".into());
            }
            let tmux_state = [
                tmux_output(&socket, &["show-environment", "-t", "=wt"]),
                tmux_output(&socket, &["show-environment", "-g"]),
                tmux_output(
                    &socket,
                    &["list-panes", "-a", "-F", "#{pane_start_command}"],
                ),
            ]
            .join("\n");
            if tmux_state.contains(TOKEN) || !tmux_state.contains("auth/wt.") {
                return Err(format!("tmux state: {tmux_state}"));
            }
            let argv = std::process::Command::new("ps")
                .args(["-axww", "-o", "args="])
                .output()
                .unwrap();
            if String::from_utf8_lossy(&argv.stdout).contains(TOKEN) {
                return Err("the token appears in a process argv".into());
            }
            let stderr_log =
                fs::read_to_string(paths.cache_dir.join("sessions/wt.err")).unwrap_or_default();
            if stderr_log.contains(TOKEN) {
                return Err("the token reached Claude's stderr log".into());
            }

            // The live slot's account is reported, never changed.
            let notice = |manager: &ClaudeSessionManager, target: &ClaudeSessionTarget| {
                let manager = manager.clone();
                let target = target.clone();
                let cancel = cancel.clone();
                async move { manager.launch_auth_restart_notice(&target, &cancel).await }
            };
            if notice(&manager, &wt)
                .await
                .map_err(|e| e.to_string())?
                .is_some()
                || notice(&manager, &ordinary)
                    .await
                    .map_err(|e| e.to_string())?
                    .is_some()
            {
                return Err("matching sessions need no restart".into());
            }
            let unconfigured =
                ClaudeSessionManager::new(ClaudeHarness::new(paths.clone()), tmux.clone());
            let message = notice(&unconfigured, &wt)
                .await
                .map_err(|e| e.to_string())?
                .ok_or("removing the selector must explain the restart")?;
            if !message.contains("restart") {
                return Err(message);
            }
            let unselected = notice(&manager, &ordinary)
                .await
                .map_err(|e| e.to_string())?;
            if unselected.is_some() {
                return Err("an ordinary slot never needs an auth restart".into());
            }
            Ok(())
        }
        .await;
        let _ = tmux.kill_server(&cancel).await;
        result.unwrap();
    }

    /// A slot started before the selector was configured keeps its login;
    /// wt explains the restart instead of killing it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_live_slot_started_without_the_selector_is_kept_and_explained() {
        let tmp = tempdir().unwrap();
        let wt_source = tmp.path().join("wt-source");
        fs::create_dir_all(&wt_source).unwrap();
        let socket = tmp.path().join("tmux.sock");
        let runner = ProcessRunner::new(NonZeroUsize::new(4).unwrap());
        let tmux = TmuxClient::new(
            runner.clone(),
            TmuxServer::at(&socket)
                .with_cwd(tmp.path())
                .with_config_file("/dev/null"),
        );
        let cancel = CancellationToken::new();
        tmux.create_session_with_options(
            &CreateSession {
                name: "wt".into(),
                cwd: wt_source.clone(),
                command: vec!["/bin/sleep".into(), "30".into()],
                width: None,
                height: None,
            },
            &[(
                CLAUDE_SLOT_OPTION,
                &claude_session_id(&canonical(&wt_source), None),
            )],
            &cancel,
        )
        .await
        .unwrap();
        let manager = ClaudeSessionManager::new(
            ClaudeHarness::new(ClaudePaths::new(
                tmp.path().join("home"),
                tmp.path().join("cache"),
            )),
            tmux.clone(),
        )
        .with_start_timeout(Duration::from_millis(500))
        .with_launch_auth(Some(ClaudeLaunchAuth::token_command(
            "wt",
            &wt_source,
            vec!["/nonexistent-helper".into()],
            runner,
        )));
        let target = ClaudeSessionTarget {
            full_permissions: false,
            generation: 0,
            slug: "wt".into(),
            cwd: wt_source,
            managed_name: None,
        };
        let notice = manager.launch_auth_restart_notice(&target, &cancel).await;
        // The slot never registered, so `ensure` would recycle it. The helper
        // fails, and the slot must survive: the account is selected first.
        let recycle = manager
            .ensure(&target, &cancel)
            .await
            .err()
            .map(|e| e.to_string());
        let alive = tmux.session_exists("wt", &cancel).await;
        let _ = tmux.kill_server(&cancel).await;
        let notice = notice.unwrap().expect("restart notice");
        assert!(notice.contains("normal Claude login"), "{notice}");
        let recycle = recycle.expect("a failing helper refuses the recycle");
        assert!(recycle.contains("could not be run"), "{recycle}");
        assert!(alive.unwrap());
    }

    /// Extra arguments reach only the configured slot's new `claude`, after
    /// wt's own identity flags; other slots start exactly as before.
    #[cfg(unix)]
    #[tokio::test]
    async fn launch_args_are_appended_only_in_their_slot() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let bin = tmp.path().join("bin");
        let wt_source = tmp.path().join("wt-source");
        let other = tmp.path().join("other");
        for dir in [&bin, &wt_source, &other, &home.join(".claude/sessions")] {
            fs::create_dir_all(dir).unwrap();
        }
        executable(
            &bin.join("claude"),
            r##"#!/bin/sh
printf '%s\n' "$*" > "$HOME/args-$WT_AGENT-${PWD##*/}"
printf '%s\n' "${WT_QA_FEATURE-unset}" > "$HOME/env-$WT_AGENT-${PWD##*/}"
id=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --session-id|--resume) id="$2"; shift 2 ;;
    *) shift ;;
  esac
done
printf '{"pid":%s,"sessionId":"%s","cwd":"%s","status":"idle","startedAt":1,"updatedAt":2}\n' "$$" "$id" "$PWD" > "$HOME/.claude/sessions/$$.json"
exec /bin/sleep 30
"##,
        );
        let tmux = TmuxClient::new(
            ProcessRunner::new(NonZeroUsize::new(4).unwrap()),
            TmuxServer::at(tmp.path().join("tmux.sock"))
                .with_cwd(tmp.path())
                .with_config_file("/dev/null"),
        );
        let manager = ClaudeSessionManager::new(
            ClaudeHarness::new(ClaudePaths::new(&home, tmp.path().join("cache"))),
            tmux.clone(),
        )
        .with_start_timeout(Duration::from_secs(5))
        .with_spawn_path(format!("{}:/usr/bin:/bin", bin.display()))
        .with_launch_args(Some(ClaudeLaunchArgs::new(
            "wt",
            &wt_source,
            vec!["--permission-mode".into(), "accept edits".into()],
        )))
        .with_more_launch_args(ClaudeLaunchArgs::new(
            "repo-one",
            &other,
            vec!["--model".into(), "fable".into()],
        ))
        .with_launch_env([("WT_QA_FEATURE".to_owned(), "on and off".to_owned())]);
        let cancel = CancellationToken::new();
        let target = |slug: &str, cwd: &Path| ClaudeSessionTarget {
            full_permissions: false,
            generation: 0,
            slug: slug.into(),
            cwd: cwd.to_owned(),
            managed_name: None,
        };
        let started = async {
            manager.ensure(&target("wt", &wt_source), &cancel).await?;
            manager.ensure(&target("repo-one", &other), &cancel).await
        }
        .await;
        let _ = tmux.kill_server(&cancel).await;
        started.unwrap();
        let wt = fs::read_to_string(home.join("args-wt-wt-source")).unwrap();
        let ordinary = fs::read_to_string(home.join("args-repo-one-other")).unwrap();
        assert!(wt.starts_with("--name wt "), "{wt}");
        assert!(
            wt.trim_end().ends_with("--permission-mode accept edits"),
            "{wt}"
        );
        assert!(!ordinary.contains("--permission-mode"), "{ordinary}");
        // A second set of arguments reaches only its own slot too.
        assert!(ordinary.trim_end().ends_with("--model fable"), "{ordinary}");
        assert!(!wt.contains("--model"), "{wt}");
        // Launch environment is not slot-scoped: every Claude gets it.
        for slot in ["wt-wt-source", "repo-one-other"] {
            let env = fs::read_to_string(home.join(format!("env-{slot}"))).unwrap();
            assert_eq!(env.trim_end(), "on and off", "{slot}");
        }
    }

    #[cfg(unix)]
    fn fixture_manager(tmp: &Path) -> (ClaudeSessionManager, TmuxClient, ClaudePaths) {
        let paths = ClaudePaths::new(tmp.join("home"), tmp.join("cache"));
        let tmux = TmuxClient::new(
            ProcessRunner::new(NonZeroUsize::new(4).unwrap()),
            TmuxServer::at(tmp.join("tmux.sock"))
                .with_cwd(tmp)
                .with_config_file("/dev/null"),
        );
        let manager = ClaudeSessionManager::new(ClaudeHarness::new(paths.clone()), tmux.clone())
            .with_start_timeout(Duration::from_millis(500))
            .with_spawn_path("/usr/bin:/bin");
        (manager, tmux, paths)
    }

    #[cfg(unix)]
    async fn fixture_session(tmux: &TmuxClient, name: &str, cwd: &Path, stamp: &[(&str, &str)]) {
        tmux.create_session_with_options(
            &CreateSession {
                name: name.into(),
                cwd: cwd.to_owned(),
                command: vec!["/bin/sleep".into(), "30".into()],
                width: None,
                height: None,
            },
            stamp,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    }

    #[cfg(unix)]
    async fn tmux_session_id(tmux: &TmuxClient, name: &str) -> Option<String> {
        tmux.list_sessions(&CancellationToken::new())
            .await
            .unwrap()
            .into_iter()
            .find(|session| session.name == name)
            .map(|session| session.id)
    }

    /// `/clear` or `/resume` inside a named slot makes Claude rewrite its
    /// registry `sessionId`. The slot is still live: it is adopted, never
    /// killed and resumed on the old transcript.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_named_slot_whose_conversation_changed_is_live_not_recycled() {
        let tmp = tempdir().unwrap();
        let (manager, tmux, paths) = fixture_manager(tmp.path());
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        let cancel = CancellationToken::new();
        let own = claude_session_id(&cwd, Some("review"));
        fixture_session(&tmux, "repo~review", &cwd, &[(CLAUDE_SLOT_OPTION, &own)]).await;
        let before = tmux_session_id(&tmux, "repo~review").await;
        fs::create_dir_all(paths.sessions_dir()).unwrap();
        // This test process stands in for the live Claude.
        fs::write(
            paths
                .sessions_dir()
                .join(format!("{}.json", std::process::id())),
            serde_json::json!({"pid": std::process::id(), "sessionId": "after-clear",
                "cwd": cwd, "name": "repo~review", "status": "idle",
                "startedAt": 1, "updatedAt": 2})
            .to_string(),
        )
        .unwrap();
        let target = ClaudeSessionTarget {
            full_permissions: false,
            generation: 0,
            slug: "repo".into(),
            cwd,
            managed_name: Some("review".into()),
        };
        let ensured = manager.ensure(&target, &cancel).await;
        let after = tmux_session_id(&tmux, "repo~review").await;
        let _ = tmux.kill_server(&cancel).await;
        assert_eq!(after, before, "the live slot was recycled");
        let (session, cold) = ensured.unwrap();
        assert_eq!(session.session_id, "after-clear");
        assert!(!cold);
    }

    /// `/clear` gives the live process a new conversation. The board's
    /// discovery and the host's recheck for `C` and `S` read it alike:
    /// with wt's hooks, its first stopped turn makes it closable on both;
    /// without them, pending work is unknown on both.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_board_and_the_host_agree_after_a_clear() {
        use crate::types::DiscoveryRequest;
        for hooked in [true, false] {
            let tmp = tempdir().unwrap();
            let (manager, _tmux, paths) = fixture_manager(tmp.path());
            let worktree = tmp.path().join("repo");
            fs::create_dir_all(&worktree).unwrap();
            let cwd = fs::canonicalize(&worktree).unwrap();
            let pid = std::process::id();
            let now = i64::try_from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis(),
            )
            .unwrap();
            let transcript =
                super::super::identity::session_jsonl_path(&paths.home, &cwd, "after-clear");
            fs::create_dir_all(transcript.parent().unwrap()).unwrap();
            fs::write(
                &transcript,
                "{\"type\":\"user\"}\n{\"type\":\"assistant\",\"message\":{\"stop_reason\":\"end_turn\"}}\n",
            )
            .unwrap();
            if hooked {
                let dir = super::super::hooks::hook_state_dir(&paths.cache_dir);
                for (at, event) in [
                    serde_json::json!({"hook_event_name": "SessionStart", "source": "clear"}),
                    serde_json::json!({"hook_event_name": "UserPromptSubmit"}),
                    serde_json::json!({"hook_event_name": "Stop", "background_tasks": [],
                        "session_crons": []}),
                ]
                .into_iter()
                .enumerate()
                {
                    let mut event = event;
                    event["session_id"] = "after-clear".into();
                    event["cwd"] = serde_json::json!(cwd);
                    let at = now - 3_000 + i64::try_from(at).unwrap();
                    super::super::hooks::record(&dir, event.to_string().as_bytes(), pid, at)
                        .unwrap();
                }
            }
            fs::create_dir_all(paths.sessions_dir()).unwrap();
            fs::write(
                paths.sessions_dir().join(format!("{pid}.json")),
                serde_json::json!({"pid": pid, "sessionId": "after-clear", "cwd": cwd,
                    "name": "repo", "status": "idle", "startedAt": now - 60_000,
                    "updatedAt": now - 1_000, "statusUpdatedAt": now - 1_000})
                .to_string(),
            )
            .unwrap();
            let board = ClaudeHarness::new(paths.clone())
                .discover(
                    &DiscoveryRequest {
                        claude_generations: Default::default(),
                        slug: "repo".into(),
                        worktree_path: worktree.clone(),
                        live_session_id: None,
                    },
                    &["repo".into()],
                )
                .unwrap()
                .into_iter()
                .find(|session| session.extras.managed_name.is_none())
                .and_then(|session| session.extras.session_state)
                .unwrap();
            let target = ClaudeSessionTarget {
                full_permissions: false,
                generation: 0,
                slug: "repo".into(),
                cwd: worktree,
                managed_name: None,
            };
            let (host, _) = manager.read_live(&target).await.unwrap().unwrap();
            assert_eq!(board, host.state, "hooked: {hooked}");
            assert_eq!(host.hooked, hooked);
            if hooked {
                assert!(board.closable() && board.restackable(), "{board:?}");
            } else {
                assert!(!board.closable() && !board.restackable(), "{board:?}");
                assert!(
                    matches!(
                        board.pending,
                        wt_core::session_state::Pending::Unknown { .. }
                    ),
                    "{board:?}"
                );
            }
        }
    }

    /// A registry `procStart` that disagrees with the process, or cannot be
    /// read, never hides the live process from `ensure`: the slot is found,
    /// not waited on, killed and relaunched.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_mismatched_proc_start_never_relaunches_a_live_slot() {
        for proc_start in ["Mon Jan  1 00:00:00 2001", "not a date", "1795709105"] {
            let tmp = tempdir().unwrap();
            let (manager, tmux, paths) = fixture_manager(tmp.path());
            let cwd = fs::canonicalize(tmp.path()).unwrap();
            let cancel = CancellationToken::new();
            let own = claude_session_id(&cwd, None);
            fixture_session(&tmux, "repo", &cwd, &[(CLAUDE_SLOT_OPTION, &own)]).await;
            let before = tmux_session_id(&tmux, "repo").await;
            fs::create_dir_all(paths.sessions_dir()).unwrap();
            // This test process stands in for the live Claude.
            fs::write(
                paths
                    .sessions_dir()
                    .join(format!("{}.json", std::process::id())),
                serde_json::json!({"pid": std::process::id(), "sessionId": own,
                    "cwd": cwd, "name": "repo", "status": "idle",
                    "procStart": proc_start, "startedAt": 1, "updatedAt": 2})
                .to_string(),
            )
            .unwrap();
            let target = ClaudeSessionTarget {
                full_permissions: false,
                generation: 0,
                slug: "repo".into(),
                cwd,
                managed_name: None,
            };
            let ensured = manager.ensure(&target, &cancel).await;
            let after = tmux_session_id(&tmux, "repo").await;
            let _ = tmux.kill_server(&cancel).await;
            assert_eq!(after, before, "{proc_start}: the live slot was recycled");
            let (session, cold) = ensured.unwrap();
            assert_eq!(session.session_id, own);
            assert!(!cold, "{proc_start}");
        }
    }

    /// Worktree `x-opencode` has the tmux name of worktree `x`'s OpenCode slot. A
    /// session that is not recorded as this Claude slot is never recycled,
    /// and one recorded as another slot is never stopped.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_session_owned_by_another_slot_is_never_recycled_or_stopped() {
        let tmp = tempdir().unwrap();
        let (manager, tmux, _) = fixture_manager(tmp.path());
        let cancel = CancellationToken::new();
        fixture_session(
            &tmux,
            "x-opencode",
            tmp.path(),
            &[(HARNESS_SLOT_OPTION, "opencode-session")],
        )
        .await;
        fixture_session(&tmux, "x-dev", tmp.path(), &[]).await;
        let before = (
            tmux_session_id(&tmux, "x-opencode").await,
            tmux_session_id(&tmux, "x-dev").await,
        );
        let target = |slug: &str| ClaudeSessionTarget {
            full_permissions: false,
            generation: 0,
            slug: slug.into(),
            cwd: tmp.path().to_owned(),
            managed_name: None,
        };
        let opencode = manager.ensure(&target("x-opencode"), &cancel).await;
        let dev = manager.ensure(&target("x-dev"), &cancel).await;
        let stopped = manager.stop(&target("x-opencode"), &cancel).await;
        let after = (
            tmux_session_id(&tmux, "x-opencode").await,
            tmux_session_id(&tmux, "x-dev").await,
        );
        let _ = tmux.kill_server(&cancel).await;
        assert_eq!(after, before, "another slot's session was killed");
        for refused in [opencode.err(), dev.err(), stopped.err()] {
            let refused = refused.expect("refused").to_string();
            assert!(refused.contains("left running"), "{refused}");
        }
    }

    /// A slot whose Claude was killed (`kill -9`) keeps its dead pane under
    /// `remain-on-exit` and leaves its Inspector socket behind. Entering
    /// it starts a fresh session, not the corpse, and the new Claude finds
    /// the socket path free.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_dead_slot_starts_afresh_past_its_stale_socket() {
        let tmp = tempdir().unwrap();
        let (manager, tmux, paths) = fixture_manager(tmp.path());
        let manager = manager.with_spawn_path(unregistered_claude(tmp.path()));
        fs::create_dir_all(&paths.home).unwrap();
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        let cancel = CancellationToken::new();
        let own = claude_session_id(&cwd, None);
        fixture_session(&tmux, "repo", &cwd, &[(CLAUDE_SLOT_OPTION, &own)]).await;
        tmux.set_option(
            &OptionScope::Session("repo".into()),
            "remain-on-exit",
            Some("on"),
            &cancel,
        )
        .await
        .unwrap();
        let pid = tmux.list_panes("repo", &cancel).await.unwrap()[0]
            .pid
            .unwrap();
        std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .status()
            .unwrap();
        for _ in 0..50 {
            if tmux
                .list_panes("repo", &cancel)
                .await
                .unwrap()
                .iter()
                .all(|pane| pane.dead)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let socket = inspector_socket_path(&paths.cache_dir, "repo");
        fs::create_dir_all(socket.parent().unwrap()).unwrap();
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
        let created = manager
            .ensure_slot(
                &ClaudeSessionTarget {
                    full_permissions: false,
                    generation: 0,
                    slug: "repo".into(),
                    cwd,
                    managed_name: None,
                },
                &cancel,
            )
            .await;
        let live = tmux
            .list_panes("repo", &cancel)
            .await
            .map(|panes| panes.iter().any(|pane| !pane.dead));
        let _ = tmux.kill_server(&cancel).await;
        assert!(created.unwrap(), "the dead slot was not replaced");
        assert!(live.unwrap());
        assert!(
            fs::symlink_metadata(&socket).is_err(),
            "the stale socket was kept"
        );
    }

    /// A manager like `crash_fixture`'s whose `claude` is a native install:
    /// `bin/claude` links into `versions/`, each build a fake that records
    /// its arguments, registers idle as `registers` and stays up.
    #[cfg(unix)]
    fn update_fixture(
        tmp: &Path,
        builds: &[(&str, &str)],
    ) -> (ClaudeSessionManager, TmuxClient, ClaudePaths, PathBuf) {
        let (manager, tmux, paths, socket) = crash_fixture(tmp);
        let versions = tmp.join("versions");
        fs::create_dir_all(&versions).unwrap();
        for (build, registers) in builds {
            executable(
                &versions.join(build),
                &format!(
                    r#"#!/bin/sh
echo "$*" >> "$HOME/claude-args"
id=; prev=; for a do case "$prev" in --session-id|--resume) id=$a ;; esac; prev=$a; done
build={build}
{FAKE_MOD}
now=$(( $(date +%s) * 1000 ))
mkdir -p "$HOME/.claude/sessions"
printf '{{"pid":%s,"sessionId":"%s","cwd":"%s","status":"idle","version":"{registers}","startedAt":%s,"updatedAt":%s}}' $$ "$id" "$PWD" $now $now > "$HOME/.claude/sessions/$$.json"
case " $* " in *" --resume "*) [ -f "$HOME/resume-dialog" ] && /bin/bash "$HOME/dialog.sh" "$(cat "$HOME/resume-dialog")" ;; esac
exec /bin/sleep 30
"#
                ),
            );
        }
        fs::write(paths.home.join("dialog.sh"), FAKE_DIALOG).unwrap();
        install(tmp, builds[0].0);
        (manager, tmux, paths, socket)
    }

    /// A startup dialog as Claude Code draws it, with the cursor first on
    /// `$1`: `summary` or `full` for the resume-from-summary dialog,
    /// `other` for the trust dialog. It records the option Enter took in
    /// `$HOME/resume-choice`.
    #[cfg(unix)]
    const FAKE_DIALOG: &str = r#"cur=$1
draw() {
  clear
  if [ "$cur" = other ]; then printf ' ❯ No, exit\n   Yes, I trust this folder\n'; return; fi
  printf ' Resuming the full session uses a lot of your usage limits. Resuming from a summary uses less.\n\n'
  if [ "$cur" = summary ]; then
    printf ' ❯ 1. Resume from summary (instant, recommended)\n   2. Resume full session as-is\n'
  else
    printf '   1. Resume from summary (instant, recommended)\n ❯ 2. Resume full session as-is\n'
  fi
}
draw
while IFS= read -rsn1 k; do
  if [ "$k" = $'\e' ]; then
    IFS= read -rsn2 rest
    [ "$rest" = "[A" ] && [ "$cur" = full ] && cur=summary
    draw
    continue
  fi
  if [ -z "$k" ]; then echo "$cur" >> "$HOME/resume-choice"; clear; exit 0; fi
done
"#;

    /// What the agent pane of slot `repo` shows.
    #[cfg(unix)]
    async fn screen(tmux: &TmuxClient) -> String {
        let cancel = CancellationToken::new();
        let panes = tmux.list_panes("repo", &cancel).await.unwrap_or_default();
        let Some(pane) = crate::slots::agent_pane(&panes) else {
            return String::new();
        };
        tmux.capture_pane(&PaneTarget::id(pane.id.clone()), None, &cancel)
            .await
            .unwrap_or_default()
    }

    /// Point the fixture's `bin/claude` at `build`, as an update does.
    #[cfg(unix)]
    fn install(tmp: &Path, build: &str) {
        let link = tmp.join("bin").join("claude");
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(tmp.join("versions").join(build), &link).unwrap();
    }

    #[cfg(unix)]
    async fn witness_of(tmux: &TmuxClient, name: &str) -> crate::LiveWitness {
        let live = tmux
            .list_sessions(&CancellationToken::new())
            .await
            .unwrap()
            .into_iter()
            .find(|session| session.name == name)
            .unwrap();
        crate::LiveWitness {
            tmux_id: live.id,
            created_at: live.created_at,
        }
    }

    /// A started slot whose conversation exists, read whole with nothing
    /// scheduled, so a launch resumes it and an idle close would take it.
    #[cfg(unix)]
    async fn started_slot(
        manager: &ClaudeSessionManager,
        paths: &ClaudePaths,
        cwd: &Path,
    ) -> ClaudeSessionTarget {
        let target = ClaudeSessionTarget {
            full_permissions: false,
            generation: 0,
            slug: "repo".into(),
            cwd: cwd.to_owned(),
            managed_name: None,
        };
        let transcript = paths
            .config_dir
            .join("projects")
            .join(super::super::identity::project_slug(cwd))
            .join(format!("{}.jsonl", target.conversation_id(cwd)));
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        fs::write(&transcript, "{\"type\":\"user\"}\n").unwrap();
        assert!(
            manager
                .ensure_slot(&target, &CancellationToken::new())
                .await
                .unwrap()
        );
        until("the launch to register", async || {
            manager.live_entry(&target).is_ok()
        })
        .await;
        // The fake registers before its mod writes `ready`; a restart asked
        // for in between reads a mod that cannot answer yet. Bounded, since
        // a fixture may model a session whose mod never writes one.
        let inbox = super::super::plugin::inbox_dir(&paths.cache_dir, "repo");
        for _ in 0..300 {
            if super::super::plugin::ready_written_ms(&inbox).is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        target
    }

    /// An idle session on an earlier build than the installed one restarts
    /// once, on `--resume` of its own conversation, and is seen registered
    /// and idle on the installed build. One already on it is left alone,
    /// and a witness of the process it replaced is refused.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_idle_session_restarts_onto_the_installed_build_once() {
        let tmp = tempdir().unwrap();
        let (manager, tmux, paths, _) =
            update_fixture(tmp.path(), &[("2.1.1", "2.1.1"), ("2.1.2", "2.1.2")]);
        let manager = manager.with_worktree_ids(crate::WorktreeIds::new(|slug| {
            (slug == "repo").then(|| "B4".to_owned())
        }));
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        let cancel = CancellationToken::new();
        let runner = ProcessRunner::new(NonZeroUsize::new(4).unwrap());
        let target = started_slot(&manager, &paths, &cwd).await;
        // Keeps the server up while the slot restarts, as wt's other
        // sessions do, so the new session cannot reuse the old one's id.
        tmux.create_session(
            &CreateSession {
                name: "other".into(),
                cwd: cwd.clone(),
                command: vec!["/bin/sleep".into(), "30".into()],
                width: None,
                height: None,
            },
            &cancel,
        )
        .await
        .unwrap();
        let first = witness_of(&tmux, "repo").await;
        // Switched in the session (Shift+Tab); the launch named no mode.
        fs::write(paths.home.join("mode"), "plan").unwrap();
        assert_eq!(manager.installed_version().as_deref(), Some("2.1.1"));
        let current = manager
            .restart_if_outdated(&target, &first, "2.1.1", &runner, &cancel)
            .await;
        install(tmp.path(), "2.1.2");
        let restarted = manager
            .restart_if_outdated(&target, &first, "2.1.2", &runner, &cancel)
            .await;
        let again = manager
            .restart_if_outdated(&target, &first, "2.1.2", &runner, &cancel)
            .await;
        let second = witness_of(&tmux, "repo").await;
        let settled = manager
            .restart_if_outdated(&target, &second, "2.1.2", &runner, &cancel)
            .await;
        let entry = manager.live_entry(&target);
        let _ = tmux.kill_server(&cancel).await;
        assert_eq!(current.unwrap(), crate::UpdateRestart::Current);
        assert_eq!(
            restarted.unwrap(),
            crate::UpdateRestart::Restarted {
                from: "2.1.1".into(),
                to: "2.1.2".into()
            }
        );
        let id = target.conversation_id(&cwd);
        let launched = launches(&paths);
        assert_eq!(launched.len(), 2, "{launched:?}");
        assert!(
            launched[1].contains(&format!("--resume {id}")),
            "{launched:?}"
        );
        assert!(
            launched[1].ends_with(" --permission-mode plan --model fake-model"),
            "{launched:?}"
        );
        // The restarted process is given the worker protocol again.
        assert!(
            launched
                .iter()
                .all(|launch| launch.contains(" --append-system-prompt-file ")),
            "{launched:?}"
        );
        assert_eq!(
            again.unwrap(),
            crate::UpdateRestart::Kept("replaced since the board showed it".into())
        );
        assert_eq!(settled.unwrap(), crate::UpdateRestart::Current);
        let entry = entry.unwrap();
        assert_eq!(
            (entry.session_id.as_str(), entry.version()),
            (id.as_str(), Some("2.1.2"))
        );
    }

    /// A large conversation the harness may still compact while idle waits
    /// for that compaction: it restarts once the hour since its last reply
    /// has passed, or once something has compacted it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_restart_waits_for_the_harness_idle_compaction() {
        let tmp = tempdir().unwrap();
        let (manager, tmux, paths, _) = update_fixture(
            tmp.path(),
            &[("2.1.1", "2.1.1"), ("2.1.2", "2.1.2"), ("2.1.3", "2.1.3")],
        );
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        let cancel = CancellationToken::new();
        let runner = ProcessRunner::new(NonZeroUsize::new(4).unwrap());
        tmux.create_session(
            &CreateSession {
                name: "other".into(),
                cwd: cwd.clone(),
                command: vec!["/bin/sleep".into(), "30".into()],
                width: None,
                height: None,
            },
            &cancel,
        )
        .await
        .unwrap();
        let (target, entry) = hooked_slot(&manager, &paths, &cwd, 150_000, 10 * 60_000).await;
        let transcript = paths
            .config_dir
            .join("projects")
            .join(super::super::identity::project_slug(&cwd))
            .join(format!("{}.jsonl", entry.session_id));
        let reply = |age_ms: i64| {
            fs::write(
                &transcript,
                format!(
                    "{{\"type\":\"user\"}}\n{}",
                    reply_at(super::super::plugin::now_ms() - age_ms, 150_000)
                ),
            )
            .unwrap();
        };
        install(tmp.path(), "2.1.2");
        let first = witness_of(&tmux, "repo").await;
        let warm = manager
            .restart_if_outdated(&target, &first, "2.1.2", &runner, &cancel)
            .await;
        reply(61 * 60_000);
        let past_the_hour = manager
            .restart_if_outdated(&target, &first, "2.1.2", &runner, &cancel)
            .await;
        // The new process, on a warm conversation its harness has compacted.
        let entry = manager.live_entry(&target).unwrap();
        reply(10 * 60_000);
        write_hooks(&paths, &entry, |hooks| {
            hooks.compacted_at = Some(super::super::plugin::now_ms());
        });
        install(tmp.path(), "2.1.3");
        let second = witness_of(&tmux, "repo").await;
        let compacted = manager
            .restart_if_outdated(&target, &second, "2.1.3", &runner, &cancel)
            .await;
        let _ = tmux.kill_server(&cancel).await;
        assert_eq!(
            warm.unwrap(),
            crate::UpdateRestart::Kept("waiting for its idle compaction".into())
        );
        assert_eq!(
            past_the_hour.unwrap(),
            crate::UpdateRestart::Restarted {
                from: "2.1.1".into(),
                to: "2.1.2".into()
            }
        );
        assert_eq!(
            compacted.unwrap(),
            crate::UpdateRestart::Restarted {
                from: "2.1.2".into(),
                to: "2.1.3".into()
            }
        );
    }

    /// What keeps a session on its build: a terminal attached, a message
    /// being delivered, a turn in progress, a conversation the slot does not
    /// resume, an install that changed since the caller read it. A restart
    /// whose process comes back on the old build is `Failed`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_session_is_restarted_only_on_the_whole_evidence() {
        let tmp = tempdir().unwrap();
        let (manager, tmux, paths, socket) = update_fixture(
            tmp.path(),
            &[("2.1.1", "2.1.1"), ("2.1.2", "2.1.2"), ("2.1.3", "2.1.1")],
        );
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        let cancel = CancellationToken::new();
        let runner = ProcessRunner::new(NonZeroUsize::new(4).unwrap());
        let target = started_slot(&manager, &paths, &cwd).await;
        let witness = witness_of(&tmux, "repo").await;
        install(tmp.path(), "2.1.2");
        let restart = async |installed: &str| {
            manager
                .restart_if_outdated(&target, &witness, installed, &runner, &cancel)
                .await
                .unwrap()
        };
        let kept = |why: &str| crate::UpdateRestart::Kept(why.into());
        let mut outcomes = Vec::new();

        let mut client = std::process::Command::new("tmux")
            .args(["-S".as_ref(), socket.as_os_str()])
            .args(["-f", "/dev/null", "-C", "attach-session", "-t", "=repo"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        until("the client to attach", async || {
            tmux.list_sessions(&cancel)
                .await
                .unwrap()
                .iter()
                .any(|session| session.name == "repo" && session.attached_clients > 0)
        })
        .await;
        outcomes.push((restart("2.1.2").await, kept("a terminal is attached")));
        let _ = client.kill();
        let _ = client.wait();
        until("the client to leave", async || {
            tmux.list_sessions(&cancel)
                .await
                .unwrap()
                .iter()
                .all(|session| session.attached_clients == 0)
        })
        .await;

        let sending = SessionLock::acquire_within(
            &paths.lock_dir,
            &crate::locks::claude_send_lock_key("repo"),
            Duration::ZERO,
            &cancel,
        )
        .await
        .unwrap()
        .unwrap();
        outcomes.push((restart("2.1.2").await, kept("a message is being delivered")));
        drop(sending);

        let restacking =
            crate::locks::CheckoutGate::close(&paths.lock_dir, "repo", Duration::ZERO, &cancel)
                .await
                .unwrap()
                .unwrap();
        outcomes.push((
            restart("2.1.2").await,
            kept("a restack or removal holds its checkout"),
        ));
        drop(restacking);

        fs::write(paths.home.join("draft"), "5").unwrap();
        outcomes.push((restart("2.1.2").await, kept("has an unsent draft")));
        fs::remove_file(paths.home.join("draft")).unwrap();
        fs::write(paths.home.join("grants"), "1").unwrap();
        outcomes.push((
            restart("2.1.2").await,
            kept("it holds permissions granted for this session alone"),
        ));
        fs::remove_file(paths.home.join("grants")).unwrap();

        let entry = manager.live_entry(&target).unwrap();
        let file = paths.sessions_dir().join(format!("{}.json", entry.pid));
        let original = fs::read_to_string(&file).unwrap();
        fs::write(&file, original.replace("\"idle\"", "\"busy\"")).unwrap();
        outcomes.push((restart("2.1.2").await, kept("working")));
        fs::write(
            &file,
            original.replace(&entry.session_id, "started-by-clear"),
        )
        .unwrap();
        outcomes.push((
            restart("2.1.2").await,
            crate::UpdateRestart::Settled(
                "it holds a conversation started in it with /clear or /resume".into(),
            ),
        ));
        fs::write(&file, &original).unwrap();
        outcomes.push((
            restart("2.1.3").await,
            kept("the installed version changed"),
        ));
        let untouched = launches(&paths).len();

        install(tmp.path(), "2.1.3");
        outcomes.push((
            restart("2.1.3").await,
            crate::UpdateRestart::Failed("it came back on 2.1.1".into()),
        ));
        let launched = launches(&paths).len();
        let _ = tmux.kill_server(&cancel).await;
        for (outcome, expected) in outcomes {
            assert_eq!(outcome, expected);
        }
        assert_eq!(untouched, 1, "a kept session was restarted");
        assert_eq!(launched, 2);
    }

    /// What the fake `claude` runs before it registers: wt's mod, answering
    /// settings reads from beside the pane (an orphan, so the pane's process
    /// check does not see it) while the fake lives. It reports the mode and
    /// model its flags name, else `$HOME/mode` and `fake-model`; a `$build`
    /// listed in `$HOME/ignores-flags` reports `default` whatever it was
    /// asked. `$HOME/draft` and `$HOME/grants` hold the counts. With
    /// `$HOME/old-mod` it is a mod from before settings reads (it does not
    /// advertise them); with `$HOME/mute` it advertises them and never
    /// answers. It records a command in `$HOME/commands`, and with
    /// `$HOME/refuse-commands` refuses it, before it takes it, so whoever
    /// sees it taken finds both.
    #[cfg(unix)]
    const FAKE_MOD: &str = r#"
pid=$$; mode=; model=; prev=
for a do case "$prev" in --permission-mode) mode=$a ;; --model) model=$a ;; esac; prev=$a; done
inbox=$WT_CLAUDE_INBOX
refuse() {
  printf '{"refused":"this session has no /compact command"}' > "$inbox/cur/$1.tmp" && mv "$inbox/cur/$1.tmp" "$inbox/cur/$1.result"
}
[ -n "$inbox" ] && ( (
  while kill -0 $pid 2>/dev/null; do
    caps=',"settings":true'; [ -e "$HOME/old-mod" ] && caps=
    printf '{"protocol":1,"steer":true%s}' "$caps" > "$inbox/ready.tmp" && mv "$inbox/ready.tmp" "$inbox/ready"
    for f in "$inbox"/new/*.json; do
      [ -e "$f" ] || continue
      { [ -e "$HOME/old-mod" ] || [ -e "$HOME/mute" ]; } && continue
      b=${f##*/}; b=${b%.json}
      if grep -q '"command"' "$f"; then
        cat "$f" >> "$HOME/commands"; echo >> "$HOME/commands"
        [ -e "$HOME/refuse-commands" ] && refuse "$b"
        mv "$f" "$inbox/cur/$b.json"
        continue
      fi
      mv "$f" "$inbox/cur/$b.json" 2>/dev/null || continue
      m=${mode:-$(cat "$HOME/mode" 2>/dev/null || echo default)}
      [ -n "$build" ] && grep -qx "$build" "$HOME/ignores-flags" 2>/dev/null && m=default
      printf '{"settings":{"draftChars":%s,"mode":"%s","model":"%s","sessionGrants":%s}}' "$(cat "$HOME/draft" 2>/dev/null || echo 0)" "$m" "${model:-fake-model}" "$(cat "$HOME/grants" 2>/dev/null || echo 0)" > "$inbox/cur/$b.tmp" && mv "$inbox/cur/$b.tmp" "$inbox/cur/$b.result"
    done
    sleep 0.05
  done
) & ) >/dev/null 2>&1
"#;

    /// A started slot as `started_slot` makes it, launched with wt's hooks
    /// (nothing pending at its last stop) on a conversation of `tokens`
    /// whose last reply was `age_ms` ago.
    #[cfg(unix)]
    async fn hooked_slot(
        manager: &ClaudeSessionManager,
        paths: &ClaudePaths,
        cwd: &Path,
        tokens: u64,
        age_ms: i64,
    ) -> (ClaudeSessionTarget, super::super::RegistrySession) {
        let target = started_slot(manager, paths, cwd).await;
        let entry = manager.live_entry(&target).unwrap();
        let transcript = paths
            .config_dir
            .join("projects")
            .join(super::super::identity::project_slug(cwd))
            .join(format!("{}.jsonl", entry.session_id));
        fs::write(
            &transcript,
            format!(
                "{{\"type\":\"user\"}}\n{}",
                reply_at(super::super::plugin::now_ms() - age_ms, tokens)
            ),
        )
        .unwrap();
        write_hooks(paths, &entry, |_| {});
        (target, entry)
    }

    /// wt's hook snapshot for `entry`'s process, nothing pending, as
    /// `change` leaves it.
    #[cfg(unix)]
    fn write_hooks(
        paths: &ClaudePaths,
        entry: &super::super::RegistrySession,
        change: impl FnOnce(&mut super::super::hooks::HookSnapshot),
    ) {
        let mut snapshot = super::super::hooks::HookSnapshot {
            session_id: entry.session_id.clone(),
            pid: entry.pid,
            at: super::super::plugin::now_ms(),
            pending: Some(super::super::hooks::HookPending::default()),
            ..Default::default()
        };
        change(&mut snapshot);
        let dir = super::super::hooks::hook_state_dir(&paths.cache_dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(format!("{}.json", entry.session_id)),
            serde_json::to_vec(&snapshot).unwrap(),
        )
        .unwrap();
    }

    /// Set the fake's registry status, as Claude Code does around a turn.
    #[cfg(unix)]
    fn set_status(paths: &ClaudePaths, entry: &super::super::RegistrySession, status: &str) {
        let path = paths.sessions_dir().join(format!("{}.json", entry.pid));
        let text = fs::read_to_string(&path).unwrap();
        let text = text
            .replace("\"status\":\"idle\"", &format!("\"status\":\"{status}\""))
            .replace("\"status\":\"busy\"", &format!("\"status\":\"{status}\""));
        fs::write(&path, text).unwrap();
    }

    #[cfg(unix)]
    fn compact_first(owner: &crate::close_marker::CloseOwner) -> crate::IdleCloseRequest {
        crate::IdleCloseRequest {
            compact: Some("Today is a test.".into()),
            owner: Some(owner.id().to_owned()),
            after_compaction: None,
        }
    }

    /// The transcript line of a main-chain reply written at `at_ms` on a
    /// conversation of `tokens`.
    #[cfg(unix)]
    fn reply_at(at_ms: i64, tokens: u64) -> String {
        let at = time::OffsetDateTime::from_unix_timestamp(at_ms / 1000).unwrap();
        format!(
            "{{\"type\":\"assistant\",\"timestamp\":\"{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.000Z\",\"message\":{{\"model\":\"claude-opus\",\"usage\":{{\"input_tokens\":10,\"cache_read_input_tokens\":{tokens}}}}}}}\n",
            at.year(),
            u8::from(at.month()),
            at.day(),
            at.hour(),
            at.minute(),
            at.second()
        )
    }

    /// A session that stays open is asked to compact once its last request
    /// is forty minutes old: not earlier, and not again once it has.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_open_idle_session_is_asked_to_compact_late_in_its_warm_cache() {
        use crate::IdleCompactOutcome as Outcome;
        let tmp = tempdir().unwrap();
        let (manager, tmux, paths, _) = update_fixture(tmp.path(), &[("2.1.1", "2.1.1")]);
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        let cancel = CancellationToken::new();
        let runner = ProcessRunner::new(NonZeroUsize::new(4).unwrap());
        let (target, entry) = hooked_slot(&manager, &paths, &cwd, 150_000, 10 * 60_000).await;
        let transcript = paths
            .config_dir
            .join("projects")
            .join(super::super::identity::project_slug(&cwd))
            .join(format!("{}.jsonl", entry.session_id));
        let witness = witness_of(&tmux, "repo").await;
        let ask = async || {
            manager
                .compact_if_idle(&target, &witness, "Today is a test.", &runner, &cancel)
                .await
                .unwrap()
        };
        let early = ask().await;
        fs::write(
            &transcript,
            format!(
                "{{\"type\":\"user\"}}\n{}",
                reply_at(super::super::plugin::now_ms() - 45 * 60_000, 150_000)
            ),
        )
        .unwrap();
        let asked = ask().await;
        write_hooks(&paths, &entry, |hooks| {
            hooks.compacted_at = Some(super::super::plugin::now_ms());
        });
        let compacted = ask().await;
        let commands = fs::read_to_string(paths.home.join("commands")).unwrap_or_default();
        let still_open = tmux.list_sessions(&cancel).await.unwrap();
        let _ = tmux.kill_server(&cancel).await;
        assert_eq!(early, Outcome::Early);
        assert!(
            matches!(asked, Outcome::Asked { context_tokens, cache_age_ms } if context_tokens >= 150_000 && cache_age_ms >= 45 * 60_000),
            "{asked:?}"
        );
        assert_eq!(compacted, Outcome::Settled("already compacted".into()));
        assert!(
            commands.contains(r#""command":"compact""#) && commands.lines().count() == 1,
            "{commands}"
        );
        assert!(still_open.iter().any(|session| session.name == "repo"));
    }

    /// A large, warm, hooked idle conversation is asked to compact rather
    /// than closed; while that close waits, nothing else closes it; the
    /// wait follows the compaction through its hooks and registry; and the
    /// close it was waiting for then closes it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_large_warm_conversation_compacts_before_it_closes() {
        use wt_core::compact_close::Seen;
        let tmp = tempdir().unwrap();
        let (manager, tmux, paths, _) = update_fixture(tmp.path(), &[("2.1.1", "2.1.1")]);
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        let cancel = CancellationToken::new();
        let runner = ProcessRunner::new(NonZeroUsize::new(4).unwrap());
        let owner = crate::close_marker::CloseOwner::take(&paths.lock_dir).unwrap();
        let (target, entry) = hooked_slot(&manager, &paths, &cwd, 150_000, 5 * 60_000).await;
        let witness = witness_of(&tmux, "repo").await;
        let asked = manager
            .close_if_idle(&target, &witness, &compact_first(&owner), &runner, &cancel)
            .await;
        let marked = tmux.list_sessions(&cancel).await;
        let again = manager
            .close_if_idle(&target, &witness, &Default::default(), &runner, &cancel)
            .await;
        let restart = manager
            .restart_if_outdated(&target, &witness, "2.1.9", &runner, &cancel)
            .await;
        let (requested_ms, command) = match &asked {
            Ok(crate::IdleCloseOutcome::Compacting {
                requested_ms,
                command,
                ..
            }) => (*requested_ms, command.clone()),
            _ => (0, String::new()),
        };
        let progress = async || {
            manager
                .compaction_progress(
                    &target,
                    &witness,
                    requested_ms,
                    &entry.session_id,
                    &command,
                    &cancel,
                )
                .await
                .unwrap()
        };
        let before = progress().await;
        set_status(&paths, &entry, "busy");
        write_hooks(&paths, &entry, |hooks| hooks.compacting = true);
        let during = progress().await;
        write_hooks(&paths, &entry, |hooks| {
            hooks.compacted_at = Some(super::super::plugin::now_ms());
        });
        let catching_up = progress().await;
        set_status(&paths, &entry, "idle");
        let after = progress().await;
        let closed = manager
            .close_if_idle(
                &target,
                &witness,
                &crate::IdleCloseRequest {
                    after_compaction: Some(requested_ms),
                    ..compact_first(&owner)
                },
                &runner,
                &cancel,
            )
            .await;
        let gone = progress().await;
        let commands = fs::read_to_string(paths.home.join("commands")).unwrap_or_default();
        let _ = tmux.kill_server(&cancel).await;
        assert_eq!(
            asked.unwrap(),
            crate::IdleCloseOutcome::Compacting {
                requested_ms,
                conversation: entry.session_id.clone(),
                command,
            }
        );
        assert!(
            commands.contains(r#""command":"compact""#)
                && commands.contains("Today is a test.")
                && commands.lines().count() == 1,
            "{commands}"
        );
        let marked = marked.unwrap();
        let repo = marked
            .iter()
            .find(|session| session.name == "repo")
            .unwrap();
        assert_eq!(repo.close_requested_at, Some(requested_ms));
        assert_eq!(
            again.unwrap(),
            crate::IdleCloseOutcome::Kept("closing after compaction".into())
        );
        assert_eq!(
            restart.unwrap(),
            crate::UpdateRestart::Kept("closing after compaction".into())
        );
        assert_eq!(before, Seen::Waiting);
        assert_eq!(during, Seen::Compacting);
        assert_eq!(catching_up, Seen::Compacted { settled: false });
        assert_eq!(after, Seen::Compacted { settled: true });
        assert_eq!(
            closed.unwrap(),
            crate::IdleCloseOutcome::Closed { asking: false }
        );
        assert_eq!(gone, Seen::Gone);
    }

    /// A small or cold conversation, and one whose mod will not run
    /// `/compact`, closes at once; a close request taken back leaves the
    /// session open and closable again; anything but idleness cancels.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_close_not_worth_compacting_closes_at_once() {
        use wt_core::compact_close::Seen;
        let tmp = tempdir().unwrap();
        let (manager, tmux, paths, _) = update_fixture(tmp.path(), &[("2.1.1", "2.1.1")]);
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        let cancel = CancellationToken::new();
        let runner = ProcessRunner::new(NonZeroUsize::new(4).unwrap());
        let owner = crate::close_marker::CloseOwner::take(&paths.lock_dir).unwrap();
        let mut outcomes = Vec::new();
        for (tokens, age_ms, refuse) in [
            (50_000, 60_000, false),
            (150_000, 55 * 60_000, false),
            (150_000, 60_000, true),
        ] {
            let _ = fs::remove_file(paths.home.join("refuse-commands"));
            if refuse {
                fs::write(paths.home.join("refuse-commands"), "").unwrap();
            }
            let (target, _) = hooked_slot(&manager, &paths, &cwd, tokens, age_ms).await;
            let witness = witness_of(&tmux, "repo").await;
            outcomes.push(
                manager
                    .close_if_idle(&target, &witness, &compact_first(&owner), &runner, &cancel)
                    .await,
            );
            until("the slot to end", async || {
                !tmux.session_exists("repo", &cancel).await.unwrap_or(true)
            })
            .await;
        }
        let _ = fs::remove_file(paths.home.join("refuse-commands"));
        let (target, entry) = hooked_slot(&manager, &paths, &cwd, 150_000, 60_000).await;
        let witness = witness_of(&tmux, "repo").await;
        let asked = manager
            .close_if_idle(&target, &witness, &compact_first(&owner), &runner, &cancel)
            .await;
        let (requested_ms, command) = match &asked {
            Ok(crate::IdleCloseOutcome::Compacting {
                requested_ms,
                command,
                ..
            }) => (*requested_ms, command.clone()),
            _ => (0, String::new()),
        };
        // A new turn instead of the compaction.
        set_status(&paths, &entry, "busy");
        write_hooks(&paths, &entry, |hooks| hooks.turn_open = true);
        let turned = manager
            .compaction_progress(
                &target,
                &witness,
                requested_ms,
                &entry.session_id,
                &command,
                &cancel,
            )
            .await;
        let other = manager
            .compaction_progress(
                &target,
                &witness,
                requested_ms,
                "another",
                &command,
                &cancel,
            )
            .await;
        set_status(&paths, &entry, "idle");
        write_hooks(&paths, &entry, |_| {});
        let forgot = manager
            .forget_close(&target, &witness, requested_ms, &cancel)
            .await;
        let taken_back = manager
            .compaction_progress(
                &target,
                &witness,
                requested_ms,
                &entry.session_id,
                &command,
                &cancel,
            )
            .await;
        let commands = fs::read_to_string(paths.home.join("commands")).unwrap_or_default();
        let plain = manager
            .close_if_idle(&target, &witness, &Default::default(), &runner, &cancel)
            .await;
        let _ = tmux.kill_server(&cancel).await;
        for outcome in outcomes {
            assert_eq!(
                outcome.unwrap(),
                crate::IdleCloseOutcome::Closed { asking: false }
            );
        }
        assert_eq!(commands.lines().count(), 2, "{commands}");
        assert!(matches!(
            asked.unwrap(),
            crate::IdleCloseOutcome::Compacting { .. }
        ));
        assert_eq!(
            turned.unwrap(),
            Seen::Changed("it started another turn".into())
        );
        assert_eq!(
            other.unwrap(),
            Seen::Changed("it moved to another conversation".into())
        );
        forgot.unwrap();
        assert_eq!(
            taken_back.unwrap(),
            Seen::Changed("its close was taken back".into())
        );
        assert_eq!(
            plain.unwrap(),
            crate::IdleCloseOutcome::Closed { asking: false }
        );
    }

    /// The mod takes a command before it finds that it cannot run it. A
    /// refusal that comes after the close began to wait ends the wait, and
    /// the session closes without compacting.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_compaction_refused_after_it_was_taken_is_not_waited_for() {
        use wt_core::compact_close::Seen;
        let tmp = tempdir().unwrap();
        let (manager, tmux, paths, _) = update_fixture(tmp.path(), &[("2.1.1", "2.1.1")]);
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        let cancel = CancellationToken::new();
        let runner = ProcessRunner::new(NonZeroUsize::new(4).unwrap());
        let owner = crate::close_marker::CloseOwner::take(&paths.lock_dir).unwrap();
        let (target, _) = hooked_slot(&manager, &paths, &cwd, 150_000, 60_000).await;
        let witness = witness_of(&tmux, "repo").await;
        let asked = manager
            .close_if_idle(&target, &witness, &compact_first(&owner), &runner, &cancel)
            .await
            .unwrap();
        let crate::IdleCloseOutcome::Compacting {
            requested_ms,
            conversation,
            command,
        } = asked
        else {
            panic!("{asked:?}");
        };
        let progress = async || {
            manager
                .compaction_progress(
                    &target,
                    &witness,
                    requested_ms,
                    &conversation,
                    &command,
                    &cancel,
                )
                .await
                .unwrap()
        };
        let before = progress().await;
        let inbox = super::super::plugin::inbox_dir(&paths.cache_dir, "repo");
        fs::write(
            inbox.join("cur").join(format!("{command}.result")),
            r#"{"refused":"no /compact"}"#,
        )
        .unwrap();
        let after = progress().await;
        manager
            .forget_close(&target, &witness, requested_ms, &cancel)
            .await
            .unwrap();
        let closed = manager
            .close_if_idle(&target, &witness, &Default::default(), &runner, &cancel)
            .await;
        let _ = tmux.kill_server(&cancel).await;
        assert_eq!(before, Seen::Waiting);
        assert_eq!(after, Seen::Refused("no /compact".into()));
        assert_eq!(
            closed.unwrap(),
            crate::IdleCloseOutcome::Closed { asking: false }
        );
    }

    /// A short turn someone starts after the compaction, written before the
    /// wait sees the registry settle, cancels the close: the wait sees a
    /// reply newer than the compaction, and so does the final close.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_turn_after_the_compaction_cancels_the_close() {
        use wt_core::compact_close::Seen;
        let tmp = tempdir().unwrap();
        let (manager, tmux, paths, _) = update_fixture(tmp.path(), &[("2.1.1", "2.1.1")]);
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        let cancel = CancellationToken::new();
        let runner = ProcessRunner::new(NonZeroUsize::new(4).unwrap());
        let owner = crate::close_marker::CloseOwner::take(&paths.lock_dir).unwrap();
        let (target, entry) = hooked_slot(&manager, &paths, &cwd, 150_000, 5 * 60_000).await;
        let witness = witness_of(&tmux, "repo").await;
        let (requested_ms, command) = match manager
            .close_if_idle(&target, &witness, &compact_first(&owner), &runner, &cancel)
            .await
            .unwrap()
        {
            crate::IdleCloseOutcome::Compacting {
                requested_ms,
                command,
                ..
            } => (requested_ms, command),
            other => panic!("{other:?}"),
        };
        let progress = async || {
            manager
                .compaction_progress(
                    &target,
                    &witness,
                    requested_ms,
                    &entry.session_id,
                    &command,
                    &cancel,
                )
                .await
                .unwrap()
        };
        set_status(&paths, &entry, "busy");
        let compacted_at = super::super::plugin::now_ms();
        write_hooks(&paths, &entry, |hooks| {
            hooks.compacted_at = Some(compacted_at)
        });
        let catching_up = progress().await;
        // The compaction's boundary, then a reply to a new prompt, while
        // the registry still says busy.
        let transcript = paths
            .config_dir
            .join("projects")
            .join(super::super::identity::project_slug(&cwd))
            .join(format!("{}.jsonl", entry.session_id));
        let mut text = fs::read_to_string(&transcript).unwrap();
        text.push_str(&reply_at(compacted_at, 0).replace(
            "\"type\":\"assistant\"",
            "\"type\":\"system\",\"subtype\":\"compact_boundary\"",
        ));
        text.push_str("{\"type\":\"user\"}\n");
        text.push_str(&reply_at(compacted_at + 2_000, 20_000));
        fs::write(&transcript, text).unwrap();
        let replied = progress().await;
        set_status(&paths, &entry, "idle");
        let settled = progress().await;
        let closed = manager
            .close_if_idle(
                &target,
                &witness,
                &crate::IdleCloseRequest {
                    after_compaction: Some(requested_ms),
                    ..compact_first(&owner)
                },
                &runner,
                &cancel,
            )
            .await;
        let running = tmux.session_exists("repo", &cancel).await;
        let _ = tmux.kill_server(&cancel).await;
        assert_eq!(catching_up, Seen::Compacted { settled: false });
        let turned = Seen::Changed("it ran another turn after its compaction".into());
        assert_eq!(replied, turned);
        assert_eq!(settled, turned);
        assert_eq!(
            closed.unwrap(),
            crate::IdleCloseOutcome::Kept("it ran another turn after its compaction".into())
        );
        assert!(running.unwrap(), "a session with a new turn was closed");
    }

    /// A close marker whose owner is gone (a restarted service, a quit
    /// board) holds nothing: the session
    /// closes at once, and the board's readers see no pending close.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_close_whose_owner_is_gone_is_ignored_at_once() {
        let tmp = tempdir().unwrap();
        let (manager, tmux, paths, _) = update_fixture(tmp.path(), &[("2.1.1", "2.1.1")]);
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        let cancel = CancellationToken::new();
        let runner = ProcessRunner::new(NonZeroUsize::new(4).unwrap());
        let owner = crate::close_marker::CloseOwner::take(&paths.lock_dir).unwrap();
        let (target, _) = hooked_slot(&manager, &paths, &cwd, 150_000, 5 * 60_000).await;
        let witness = witness_of(&tmux, "repo").await;
        let asked = manager
            .close_if_idle(&target, &witness, &compact_first(&owner), &runner, &cancel)
            .await;
        drop(owner);
        let mut listed = tmux.list_sessions(&cancel).await.unwrap();
        let raw = listed
            .iter()
            .find(|session| session.name == "repo")
            .unwrap()
            .close_requested_at;
        crate::close_marker::resolve(&mut listed, &paths.lock_dir);
        let resolved = listed
            .iter()
            .find(|session| session.name == "repo")
            .unwrap()
            .close_requested_at;
        let closed = manager
            .close_if_idle(&target, &witness, &Default::default(), &runner, &cancel)
            .await;
        let _ = tmux.kill_server(&cancel).await;
        assert!(matches!(
            asked.unwrap(),
            crate::IdleCloseOutcome::Compacting { .. }
        ));
        assert!(raw.is_some());
        assert_eq!(resolved, None);
        assert_eq!(
            closed.unwrap(),
            crate::IdleCloseOutcome::Closed { asking: false }
        );
    }

    /// The restart's kill refuses, in the tmux server, a session a client
    /// attached to after wt last looked: the attach and the kill cannot
    /// interleave.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_restart_kill_refuses_an_attached_session_atomically() {
        let tmp = tempdir().unwrap();
        let (_, tmux, _, socket) = crash_fixture(tmp.path());
        let cancel = CancellationToken::new();
        for name in ["repo", "other"] {
            tmux.create_session(
                &CreateSession {
                    name: name.into(),
                    cwd: tmp.path().to_owned(),
                    command: vec!["/bin/sleep".into(), "30".into()],
                    width: None,
                    height: None,
                },
                &cancel,
            )
            .await
            .unwrap();
        }
        let id = witness_of(&tmux, "repo").await.tmux_id;
        let mut client = std::process::Command::new("tmux")
            .args(["-S".as_ref(), socket.as_os_str()])
            .args(["-f", "/dev/null", "-C", "attach-session", "-t", "=repo"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        until("the client to attach", async || {
            tmux.list_sessions(&cancel)
                .await
                .unwrap()
                .iter()
                .any(|session| session.name == "repo" && session.attached_clients > 0)
        })
        .await;
        let attached = tmux.kill_session_id_unattached(&id, &cancel).await;
        let still = tmux.session_exists("repo", &cancel).await;
        let _ = client.kill();
        let _ = client.wait();
        until("the client to leave", async || {
            tmux.list_sessions(&cancel)
                .await
                .unwrap()
                .iter()
                .all(|session| session.attached_clients == 0)
        })
        .await;
        let killed = tmux.kill_session_id_unattached(&id, &cancel).await;
        let gone = tmux.kill_session_id_unattached(&id, &cancel).await;
        let _ = tmux.kill_server(&cancel).await;
        assert_eq!(attached.unwrap(), Some(false));
        assert!(still.unwrap());
        assert_eq!(killed.unwrap(), Some(true));
        assert_eq!(gone.unwrap(), None);
    }

    /// Text typed into the prompt box and not sent keeps an idle session
    /// from being closed; the same session closes once the box is empty.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unsent_draft_keeps_an_idle_session_open() {
        let tmp = tempdir().unwrap();
        let (manager, tmux, paths, _) = update_fixture(tmp.path(), &[("2.1.1", "2.1.1")]);
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        let cancel = CancellationToken::new();
        let runner = ProcessRunner::new(NonZeroUsize::new(4).unwrap());
        let target = started_slot(&manager, &paths, &cwd).await;
        let witness = witness_of(&tmux, "repo").await;
        fs::write(paths.home.join("draft"), "12").unwrap();
        let drafted = manager
            .close_if_idle(&target, &witness, &Default::default(), &runner, &cancel)
            .await;
        fs::remove_file(paths.home.join("draft")).unwrap();
        let empty = manager
            .close_if_idle(&target, &witness, &Default::default(), &runner, &cancel)
            .await;
        let _ = tmux.kill_server(&cancel).await;
        assert_eq!(
            drafted.unwrap(),
            crate::IdleCloseOutcome::Kept("has an unsent draft".into())
        );
        assert_eq!(
            empty.unwrap(),
            crate::IdleCloseOutcome::Closed { asking: false }
        );
    }

    /// A session whose mod predates settings reads closes as it did before
    /// wt read drafts, and is left alone by the restart until a person
    /// starts it again (counted for `wt doctor`); a mod that advertises
    /// the read and does not answer keeps the session.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_older_mod_closes_as_before_and_is_never_restarted() {
        let tmp = tempdir().unwrap();
        let (manager, tmux, paths, _) =
            update_fixture(tmp.path(), &[("2.1.1", "2.1.1"), ("2.1.2", "2.1.2")]);
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        let cancel = CancellationToken::new();
        let runner = ProcessRunner::new(NonZeroUsize::new(4).unwrap());
        let target = started_slot(&manager, &paths, &cwd).await;
        tmux.create_session(
            &CreateSession {
                name: "other".into(),
                cwd: cwd.clone(),
                command: vec!["/bin/sleep".into(), "30".into()],
                width: None,
                height: None,
            },
            &cancel,
        )
        .await
        .unwrap();
        let inbox = super::super::plugin::inbox_dir(&paths.cache_dir, "repo");
        until("the mod to advertise settings reads", async || {
            super::super::plugin::inbox_reads_settings(&inbox)
        })
        .await;
        let capable = manager.sessions_predating_settings(&cancel).await;
        let witness = witness_of(&tmux, "repo").await;
        fs::write(paths.home.join("mute"), "").unwrap();
        let mut impatient = manager.clone();
        impatient.mod_settings_wait = Duration::from_millis(500);
        let muted = impatient
            .close_if_idle(&target, &witness, &Default::default(), &runner, &cancel)
            .await;
        fs::remove_file(paths.home.join("mute")).unwrap();
        fs::write(paths.home.join("old-mod"), "").unwrap();
        fs::write(paths.home.join("draft"), "5").unwrap();
        until("the mod to stop advertising them", async || {
            !super::super::plugin::inbox_reads_settings(&inbox)
        })
        .await;
        let old = manager.sessions_predating_settings(&cancel).await;
        install(tmp.path(), "2.1.2");
        let restart = manager
            .restart_if_outdated(&target, &witness, "2.1.2", &runner, &cancel)
            .await;
        let closed = manager
            .close_if_idle(&target, &witness, &Default::default(), &runner, &cancel)
            .await;
        let _ = tmux.kill_server(&cancel).await;
        assert_eq!(capable.unwrap(), 0);
        assert_eq!(
            muted.unwrap(),
            crate::IdleCloseOutcome::Kept(
                "its prompt box could not be read: wt's mod did not take the settings read".into()
            )
        );
        assert_eq!(old.unwrap(), 1);
        assert_eq!(
            restart.unwrap(),
            crate::UpdateRestart::Settled(
                "it started before wt's mod could report a session's settings".into()
            )
        );
        assert_eq!(
            closed.unwrap(),
            crate::IdleCloseOutcome::Closed { asking: false }
        );
    }

    /// A resume that lands on Claude Code's resume-from-summary dialog is
    /// answered with the summary, with a person attached too, wherever
    /// the cursor starts; another dialog is never touched.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_resume_from_summary_dialog_is_answered_and_no_other() {
        let tmp = tempdir().unwrap();
        let (manager, tmux, paths, socket) = update_fixture(tmp.path(), &[("2.1.1", "2.1.1")]);
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        let cancel = CancellationToken::new();
        let target = started_slot(&manager, &paths, &cwd).await;
        let choice = paths.home.join("resume-choice");
        let mut outcomes = Vec::new();
        for (first, attached) in [("full", true), ("summary", false), ("other", false)] {
            manager.stop(&target, &cancel).await.unwrap();
            until("the slot to end", async || {
                manager.live_entry(&target).is_err()
            })
            .await;
            let _ = fs::remove_file(&choice);
            fs::write(paths.home.join("resume-dialog"), first).unwrap();
            assert!(manager.ensure_slot(&target, &cancel).await.unwrap());
            let client = attached.then(|| {
                std::process::Command::new("tmux")
                    .args(["-S".as_ref(), socket.as_os_str()])
                    .args(["-f", "/dev/null", "-C", "attach-session", "-t", "=repo"])
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .unwrap()
            });
            if first == "other" {
                until("the other dialog to be drawn", async || {
                    screen(&tmux).await.contains("I trust this folder")
                })
                .await;
                // Looks at it here, and long enough for the start's own
                // watch, which looks once a second.
                for _ in 0..15 {
                    manager.answer_resume_prompts(&cancel).await;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            } else {
                until("the dialog to be answered", async || choice.exists()).await;
            }
            if let Some(mut client) = client {
                let _ = client.kill();
                let _ = client.wait();
            }
            outcomes.push(fs::read_to_string(&choice).ok());
        }
        let _ = tmux.kill_server(&cancel).await;
        assert_eq!(
            outcomes,
            [
                Some("summary\n".to_owned()),
                Some("summary\n".to_owned()),
                None
            ]
        );
    }

    /// A resume a CLI command started, its process gone before the dialog
    /// showed, is answered by the engine's pass; the count of keys is kept
    /// with the session, so no process presses past it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_cli_started_resume_is_answered_by_the_engine_pass() {
        let tmp = tempdir().unwrap();
        let (manager, tmux, paths, _) = update_fixture(tmp.path(), &[("2.1.1", "2.1.1")]);
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        let cancel = CancellationToken::new();
        let target = started_slot(&manager, &paths, &cwd).await;
        let choice = paths.home.join("resume-choice");
        let mut outcomes = Vec::new();
        for spent in [None, Some(3)] {
            manager.stop(&target, &cancel).await.unwrap();
            until("the slot to end", async || {
                manager.live_entry(&target).is_err()
            })
            .await;
            let _ = fs::remove_file(&choice);
            fs::write(paths.home.join("resume-dialog"), "full").unwrap();
            // The CLI: starts the slot on its own runtime and exits, which
            // ends the watch it spawned.
            let cli = manager.clone();
            let cli_target = target.clone();
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Runtime::new().unwrap();
                assert!(
                    runtime
                        .block_on(cli.ensure_slot(&cli_target, &CancellationToken::new()))
                        .unwrap()
                );
            })
            .join()
            .unwrap();
            let panes = tmux.list_panes("repo", &cancel).await.unwrap();
            let pane = crate::slots::agent_pane(&panes).unwrap().clone();
            if let Some(spent) = spent {
                tmux.set_option(
                    &OptionScope::Pane(PaneTarget::id(pane.id.clone())),
                    "@wt-resume-prompt-keys",
                    Some(&format!("{}:{spent}", pane.pid.unwrap())),
                    &cancel,
                )
                .await
                .unwrap();
            }
            // With its keys spent, looks at the drawn dialog press nothing.
            let looks = if spent.is_some() {
                until("the dialog to be drawn", async || {
                    screen(&tmux).await.contains("Resume full session as-is")
                })
                .await;
                5
            } else {
                40
            };
            for _ in 0..looks {
                manager.answer_resume_prompts(&cancel).await;
                if choice.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            outcomes.push(fs::read_to_string(&choice).ok());
        }
        let _ = tmux.kill_server(&cancel).await;
        assert_eq!(outcomes, [Some("summary\n".to_owned()), None]);
    }

    /// A restart onto an update that lands on the resume-from-summary
    /// dialog is answered and verified, not left blocked.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_restart_that_lands_on_the_resume_dialog_comes_back() {
        let tmp = tempdir().unwrap();
        let (manager, tmux, paths, _) =
            update_fixture(tmp.path(), &[("2.1.1", "2.1.1"), ("2.1.2", "2.1.2")]);
        let manager = manager.with_start_timeout(Duration::from_secs(10));
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        let cancel = CancellationToken::new();
        let runner = ProcessRunner::new(NonZeroUsize::new(4).unwrap());
        let target = started_slot(&manager, &paths, &cwd).await;
        tmux.create_session(
            &CreateSession {
                name: "other".into(),
                cwd: cwd.clone(),
                command: vec!["/bin/sleep".into(), "30".into()],
                width: None,
                height: None,
            },
            &cancel,
        )
        .await
        .unwrap();
        fs::write(paths.home.join("resume-dialog"), "summary").unwrap();
        install(tmp.path(), "2.1.2");
        let witness = witness_of(&tmux, "repo").await;
        let outcome = manager
            .restart_if_outdated(&target, &witness, "2.1.2", &runner, &cancel)
            .await;
        let choice = fs::read_to_string(paths.home.join("resume-choice"));
        let _ = tmux.kill_server(&cancel).await;
        assert_eq!(
            outcome.unwrap(),
            crate::UpdateRestart::Restarted {
                from: "2.1.1".into(),
                to: "2.1.2".into()
            }
        );
        assert_eq!(choice.unwrap(), "summary\n");
    }

    /// A restart never changes what the session may do: one whose new
    /// process does not report the mode it was in is `Failed`, reported,
    /// not `Restarted`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_restart_that_does_not_keep_the_mode_fails() {
        let tmp = tempdir().unwrap();
        let (manager, tmux, paths, _) =
            update_fixture(tmp.path(), &[("2.1.1", "2.1.1"), ("2.1.2", "2.1.2")]);
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        let cancel = CancellationToken::new();
        let runner = ProcessRunner::new(NonZeroUsize::new(4).unwrap());
        let target = started_slot(&manager, &paths, &cwd).await;
        fs::write(paths.home.join("mode"), "plan").unwrap();
        fs::write(paths.home.join("ignores-flags"), "2.1.2\n").unwrap();
        install(tmp.path(), "2.1.2");
        let witness = witness_of(&tmux, "repo").await;
        let outcome = manager
            .restart_if_outdated(&target, &witness, "2.1.2", &runner, &cancel)
            .await;
        let _ = tmux.kill_server(&cancel).await;
        assert_eq!(
            outcome.unwrap(),
            crate::UpdateRestart::Failed(
                "it came back in default mode on fake-model, not plan on fake-model".into()
            )
        );
    }

    /// A manager on a private tmux server that keeps a failed pane as wt's
    /// terminals do, with a fake `claude` that records its arguments in
    /// `$HOME/claude-args`, runs `FAKE_MOD`, registers itself idle and
    /// stays up.
    #[cfg(unix)]
    fn crash_fixture(tmp: &Path) -> (ClaudeSessionManager, TmuxClient, ClaudePaths, PathBuf) {
        let paths = ClaudePaths::new(tmp.join("home"), tmp.join("cache"));
        // The idle threshold the close and restart tests size their
        // conversations around, set where it beats the test's environment.
        fs::create_dir_all(paths.home.join(".claude")).unwrap();
        fs::write(
            paths.home.join(".claude/settings.json"),
            r#"{"env":{"CLAUDE_CODE_IDLE_COMPACT_MIN_TOKENS":"150000"}}"#,
        )
        .unwrap();
        let bin = tmp.join("bin");
        fs::create_dir_all(&bin).unwrap();
        executable(
            &bin.join("claude"),
            &(r#"#!/bin/sh
echo "$*" >> "$HOME/claude-args"
id=; prev=; for a do case "$prev" in --session-id|--resume) id=$a ;; esac; prev=$a; done
"#
            .to_owned()
                + FAKE_MOD
                + r#"
now=$(( $(date +%s) * 1000 ))
mkdir -p "$HOME/.claude/sessions"
printf '{"pid":%s,"sessionId":"%s","cwd":"%s","status":"idle","startedAt":%s,"updatedAt":%s,"statusUpdatedAt":%s}' $$ "$id" "$PWD" $now $now $now > "$HOME/.claude/sessions/$$.json"
exec /bin/sleep 30
"#),
        );
        let tmux = TmuxClient::new(
            ProcessRunner::new(NonZeroUsize::new(4).unwrap()),
            TmuxServer::at(tmp.join("tmux.sock"))
                .with_cwd(tmp)
                .with_config_file("/dev/null"),
        )
        .with_failure_retention();
        let manager = ClaudeSessionManager::new(ClaudeHarness::new(paths.clone()), tmux.clone())
            .with_start_timeout(Duration::from_millis(500))
            .with_spawn_path(format!("{}:/usr/bin:/bin", bin.display()));
        (manager, tmux, paths, tmp.join("tmux.sock"))
    }

    #[cfg(unix)]
    async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
        for _ in 0..100 {
            if done().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("timed out waiting for {what}");
    }

    #[cfg(unix)]
    fn launches(paths: &ClaudePaths) -> Vec<String> {
        fs::read_to_string(paths.home.join("claude-args"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// The fake Claude in the slot's agent pane: the pane's supervisor's
    /// child.
    #[cfg(unix)]
    async fn agent_pid(tmux: &TmuxClient, name: &str) -> u32 {
        let panes = tmux
            .list_panes(name, &CancellationToken::new())
            .await
            .unwrap();
        let pane = crate::slots::agent_pane(&panes).unwrap().pid.unwrap();
        let children = std::process::Command::new("pgrep")
            .args(["-P", &pane.to_string()])
            .output()
            .unwrap();
        String::from_utf8_lossy(&children.stdout)
            .split_whitespace()
            .next()
            .and_then(|pid| pid.parse().ok())
            .unwrap_or(pane)
    }

    #[cfg(unix)]
    async fn agent_dead(tmux: &TmuxClient, name: &str) -> bool {
        let panes = tmux
            .list_panes(name, &CancellationToken::new())
            .await
            .unwrap();
        crate::slots::agent_pane(&panes).is_some_and(|pane| pane.dead)
    }

    /// Claude killed in its slot (exit 137), before any prompt (the
    /// conversation does not exist yet) and mid-turn (it does). The dead
    /// slot is not live for the host's `S` recheck; the pane's own Enter
    /// retry and F12 (`ensure_slot`) both start Claude again in one step, past
    /// the socket the dead one left, on `--session-id` while the conversation
    /// does not exist and on `--resume` once it does.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_killed_claude_comes_back_in_one_step() {
        for prompted in [false, true] {
            let tmp = tempdir().unwrap();
            let (manager, tmux, paths, socket_path) = crash_fixture(tmp.path());
            let cwd = fs::canonicalize(tmp.path()).unwrap();
            let cancel = CancellationToken::new();
            let own = claude_session_id(&cwd, None);
            let target = ClaudeSessionTarget {
                full_permissions: false,
                generation: 0,
                slug: "repo".into(),
                cwd: cwd.clone(),
                managed_name: None,
            };
            assert!(manager.ensure_slot(&target, &cancel).await.unwrap());
            until("the first launch", async || launches(&paths).len() == 1).await;
            assert!(launches(&paths)[0].contains(&format!("--session-id {own}")));
            if prompted {
                let transcript = paths
                    .config_dir
                    .join("projects")
                    .join(super::super::identity::project_slug(&cwd))
                    .join(format!("{own}.jsonl"));
                fs::create_dir_all(transcript.parent().unwrap()).unwrap();
                fs::write(&transcript, "{\"type\":\"user\"}\n").unwrap();
            }
            let expected = if prompted {
                format!("--resume {own}")
            } else {
                format!("--session-id {own}")
            };
            let inspector = inspector_socket_path(&paths.cache_dir, "repo");
            let kill = async || {
                // The killed process leaves its Inspector socket behind.
                let _ = fs::remove_file(&inspector);
                drop(std::os::unix::net::UnixListener::bind(&inspector).unwrap());
                let pid = agent_pid(&tmux, "repo").await;
                std::process::Command::new("kill")
                    .args(["-9", &pid.to_string()])
                    .status()
                    .unwrap();
                until("the agent pane to die", async || {
                    agent_dead(&tmux, "repo").await
                })
                .await;
            };
            kill().await;
            // Not live for the host's recheck, as for the board and fleet.
            let running = crate::slots::list_running_sessions(&tmux, &cancel)
                .await
                .unwrap();
            assert!(running.iter().all(|session| session.name != "repo"));
            let runner = ProcessRunner::new(NonZeroUsize::new(4).unwrap());
            assert!(
                manager
                    .restack_check(&target, &runner, &cancel)
                    .await
                    .unwrap()
                    .is_ok(),
                "a dead slot kept the stack"
            );
            // Enter on the crash screen: tmux runs the pane's command again.
            let pane = crate::slots::agent_pane(&tmux.list_panes("repo", &cancel).await.unwrap())
                .unwrap()
                .id
                .clone();
            tmux_output(&socket_path, &["respawn-pane", "-t", &pane]);
            until("the Enter retry", async || launches(&paths).len() == 2).await;
            assert!(
                launches(&paths)[1].contains(&expected),
                "prompted {prompted}: {:?}",
                launches(&paths)
            );
            until("the stale socket to go", async || {
                fs::symlink_metadata(&inspector).is_err()
            })
            .await;
            assert!(!agent_dead(&tmux, "repo").await);
            // F12 on the dead slot starts Claude again.
            kill().await;
            assert!(manager.ensure_slot(&target, &cancel).await.unwrap());
            until("the F12 relaunch", async || launches(&paths).len() == 3).await;
            assert!(
                launches(&paths)[2].contains(&expected),
                "prompted {prompted}: {:?}",
                launches(&paths)
            );
            until("the agent to run", async || {
                !agent_dead(&tmux, "repo").await
            })
            .await;
            let _ = tmux.kill_server(&cancel).await;
        }
    }

    /// A window a person opened in the Claude slot is part of the slot:
    /// what runs there keeps the session from `C`, and a relaunch after
    /// Claude died starts only the agent pane again, leaving it running.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_window_a_person_opened_is_kept_and_survives_a_relaunch() {
        let tmp = tempdir().unwrap();
        let (manager, tmux, paths, _) = crash_fixture(tmp.path());
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        let cancel = CancellationToken::new();
        let target = ClaudeSessionTarget {
            full_permissions: false,
            generation: 0,
            slug: "repo".into(),
            cwd: cwd.clone(),
            managed_name: None,
        };
        assert!(manager.ensure_slot(&target, &cancel).await.unwrap());
        until("the launch", async || {
            manager.find(&target).unwrap().is_some()
        })
        .await;
        tmux.create_window(
            &wt_tmux::CreateWindow {
                session: "repo".into(),
                name: None,
                cwd: Some(cwd.clone()),
                command: vec!["/bin/sleep".into(), "31".into()],
            },
            &cancel,
        )
        .await
        .unwrap();
        let panes = tmux.list_panes("repo", &cancel).await.unwrap();
        assert_eq!(panes.len(), 2, "both windows' panes are the slot's");
        let other = panes
            .iter()
            .find(|pane| Some(*pane) != crate::slots::agent_pane(&panes))
            .unwrap()
            .clone();
        let live = tmux
            .list_sessions(&cancel)
            .await
            .unwrap()
            .into_iter()
            .find(|session| session.name == "repo")
            .unwrap();
        let witness = crate::LiveWitness {
            tmux_id: live.id.clone(),
            created_at: live.created_at,
        };
        let runner = ProcessRunner::new(NonZeroUsize::new(4).unwrap());
        let closed = manager
            .close_if_idle(&target, &witness, &Default::default(), &runner, &cancel)
            .await
            .unwrap();
        assert!(
            matches!(&closed, crate::IdleCloseOutcome::Kept(why) if why.contains("sleep 31")),
            "{closed:?}"
        );
        let pid = agent_pid(&tmux, "repo").await;
        std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .status()
            .unwrap();
        until("the agent pane to die", async || {
            agent_dead(&tmux, "repo").await
        })
        .await;
        assert!(manager.ensure_slot(&target, &cancel).await.unwrap());
        until("the relaunch", async || launches(&paths).len() == 2).await;
        until("the agent to run", async || {
            !agent_dead(&tmux, "repo").await
        })
        .await;
        let after = tmux.list_panes("repo", &cancel).await.unwrap();
        let _ = tmux.kill_server(&cancel).await;
        assert!(
            after
                .iter()
                .any(|pane| pane.id == other.id && pane.pid == other.pid && !pane.dead),
            "the person's window was replaced: {after:?}"
        );
    }

    /// A socket a live process listens on is never removed; only one no
    /// one answers on.
    #[cfg(unix)]
    #[test]
    fn only_a_socket_no_one_answers_on_is_removed() {
        let tmp = tempdir().unwrap();
        let (manager, _tmux, paths) = fixture_manager(tmp.path());
        let socket = inspector_socket_path(&paths.cache_dir, "live");
        fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        manager.prepare_inspector("live").unwrap();
        assert!(
            fs::symlink_metadata(&socket).is_ok(),
            "a live socket was removed"
        );
        drop(listener);
        manager.prepare_inspector("live").unwrap();
        assert!(
            fs::symlink_metadata(&socket).is_err(),
            "a stale socket was kept"
        );
    }

    /// The respawn guard (Enter on a dead pane re-runs the pane's command
    /// without wt) removes the socket of a dead owner, keeps a live one's,
    /// and records the new owner.
    #[cfg(unix)]
    #[test]
    fn the_respawn_guard_removes_only_a_dead_owners_socket() {
        let tmp = tempdir().unwrap();
        let socket = tmp.path().join("s.sock");
        let pid_file = tmp.path().join("s.sock.pid");
        let run = || {
            let mut guard = std::process::Command::new("/bin/sh")
                .args(["-c", INSPECTOR_GUARD, "sh"])
                .arg(&socket)
                .arg("/usr/bin/true")
                .spawn()
                .unwrap();
            let pid = guard.id();
            let status = guard.wait().unwrap();
            // The guard execs its command, so the owner it records is the
            // process wt started.
            assert_eq!(
                fs::read_to_string(&pid_file).unwrap().trim(),
                pid.to_string()
            );
            status
        };
        let mut dead = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let dead_pid = dead.id();
        dead.wait().unwrap();
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        fs::write(&pid_file, std::process::id().to_string()).unwrap();
        assert!(run().success());
        assert!(
            fs::symlink_metadata(&socket).is_ok(),
            "a live owner's socket was removed"
        );
        fs::write(&pid_file, dead_pid.to_string()).unwrap();
        assert!(run().success());
        assert!(
            fs::symlink_metadata(&socket).is_err(),
            "a dead owner's socket was kept"
        );
        assert_ne!(
            fs::read_to_string(&pid_file).unwrap().trim(),
            dead_pid.to_string()
        );
    }

    /// A `claude` that starts and never registers, as one stopped at a
    /// startup prompt does.
    #[cfg(unix)]
    fn unregistered_claude(tmp: &Path) -> String {
        let bin = tmp.join("bin");
        fs::create_dir_all(&bin).unwrap();
        executable(
            &bin.join("claude"),
            "#!/bin/sh\nprintf '%s' \"${CLAUDE_CODE_OAUTH_TOKEN-unset}\" > \"$HOME/token-seen\"\nexec /bin/sleep 30\n",
        );
        format!("{}:/usr/bin:/bin", bin.display())
    }

    /// Entering a session needs the tmux slot, not Claude's registration: the
    /// slot is created, stamped and handed back at once, and the pane still
    /// receives its selected account after the call returned.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_slot_is_ready_to_attach_before_claude_registers() {
        let tmp = tempdir().unwrap();
        let (manager, tmux, paths) = fixture_manager(tmp.path());
        fs::create_dir_all(&paths.home).unwrap();
        let helper = tmp.path().join("helper");
        executable(&helper, "#!/bin/sh\necho selected-token\n");
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        let manager = manager
            .with_spawn_path(unregistered_claude(tmp.path()))
            .with_launch_auth(Some(ClaudeLaunchAuth::token_command(
                "repo",
                &cwd,
                vec![helper.to_string_lossy().into_owned()],
                ProcessRunner::new(NonZeroUsize::new(4).unwrap()),
            )));
        let cancel = CancellationToken::new();
        let target = ClaudeSessionTarget {
            full_permissions: false,
            generation: 0,
            slug: "repo".into(),
            cwd: cwd.clone(),
            managed_name: None,
        };
        let created = manager.ensure_slot(&target, &cancel).await;
        let stamp = tmux
            .get_option(
                &OptionScope::Session("repo".into()),
                CLAUDE_SLOT_OPTION,
                &cancel,
            )
            .await;
        let before = tmux_session_id(&tmux, "repo").await;
        let adopted = manager.ensure_slot(&target, &cancel).await;
        let after = tmux_session_id(&tmux, "repo").await;
        let seen = paths.home.join("token-seen");
        for _ in 0..100 {
            if fs::read_to_string(&seen).is_ok_and(|token| !token.is_empty()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let token = fs::read_to_string(&seen).unwrap_or_default();
        let handoffs = fs::read_dir(paths.cache_dir.join("auth"))
            .map(|entries| entries.count())
            .unwrap_or_default();
        let _ = tmux.kill_server(&cancel).await;
        assert!(created.unwrap(), "the slot was not created");
        assert_eq!(stamp.unwrap(), Some(claude_session_id(&cwd, None)));
        assert!(!adopted.unwrap(), "a live slot was created twice");
        assert!(before.is_some());
        assert_eq!(after, before);
        assert_eq!(token, "selected-token");
        assert_eq!(handoffs, 0, "the pane left its token handoff behind");
    }

    /// A slot whose Claude has not registered is recycled by the next send,
    /// but never while a person is attached to it.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unregistered_slot_a_person_is_attached_to_is_never_recycled() {
        let tmp = tempdir().unwrap();
        let (manager, tmux, paths) = fixture_manager(tmp.path());
        fs::create_dir_all(&paths.home).unwrap();
        let manager = manager.with_spawn_path(unregistered_claude(tmp.path()));
        let cancel = CancellationToken::new();
        let target = ClaudeSessionTarget {
            full_permissions: false,
            generation: 0,
            slug: "repo".into(),
            cwd: tmp.path().to_owned(),
            managed_name: None,
        };
        // A second session keeps the server, and so its id sequence, alive
        // across the recycle.
        fixture_session(&tmux, "keeper", tmp.path(), &[]).await;
        manager.ensure_slot(&target, &cancel).await.unwrap();
        let before = tmux_session_id(&tmux, "repo").await;
        // A control-mode client counts as attached without needing a terminal.
        let mut client = std::process::Command::new("tmux")
            .arg("-S")
            .arg(tmp.path().join("tmux.sock"))
            .args(["-C", "attach-session", "-t", "=repo"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut attached = false;
        for _ in 0..100 {
            attached = manager.attended("repo", &cancel).await.unwrap();
            if attached {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let attended = manager.ensure(&target, &cancel).await;
        let kept = tmux_session_id(&tmux, "repo").await;
        let _ = client.kill();
        let _ = client.wait();
        for _ in 0..100 {
            if !manager.attended("repo", &cancel).await.unwrap() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // Unattended, the same slot is recycled as before.
        let _ = manager.ensure(&target, &cancel).await;
        let recycled = tmux_session_id(&tmux, "repo").await;
        let _ = tmux.kill_server(&cancel).await;
        assert!(attached, "the control client never attached");
        let refused = attended.expect_err("refused").to_string();
        assert!(refused.contains("a person is attached"), "{refused}");
        assert_eq!(kept, before, "an attended slot was recycled");
        assert_ne!(recycled, before, "an unattended slot was not recycled");
    }

    /// The account helper is an external command that can run for seconds.
    /// A person who attaches while it runs keeps their session.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_person_who_attaches_while_the_account_helper_runs_keeps_the_session() {
        let tmp = tempdir().unwrap();
        let (manager, tmux, paths) = fixture_manager(tmp.path());
        fs::create_dir_all(&paths.home).unwrap();
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        // The helper says it is running, then waits to be released, as a
        // keychain prompt would. A control-mode client attaches meanwhile,
        // as a person pressing F12 at that moment would.
        let (running, release) = (tmp.path().join("running"), tmp.path().join("release"));
        let helper = tmp.path().join("helper");
        executable(
            &helper,
            &format!(
                "#!/bin/sh\n: > '{}'\ni=0\nwhile [ ! -e '{}' ] && [ $i -lt 80 ]; do /bin/sleep 0.1; i=$((i+1)); done\necho selected-token\n",
                running.display(),
                release.display()
            ),
        );
        let manager = manager.with_launch_auth(Some(ClaudeLaunchAuth::token_command(
            "repo",
            &cwd,
            vec![helper.to_string_lossy().into_owned()],
            ProcessRunner::new(NonZeroUsize::new(4).unwrap()),
        )));
        let cancel = CancellationToken::new();
        let own = claude_session_id(&cwd, None);
        fixture_session(&tmux, "repo", &cwd, &[(CLAUDE_SLOT_OPTION, &own)]).await;
        let before = tmux_session_id(&tmux, "repo").await;
        let target = ClaudeSessionTarget {
            full_permissions: false,
            generation: 0,
            slug: "repo".into(),
            cwd,
            managed_name: None,
        };
        let person = async {
            for _ in 0..200 {
                if running.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let client = std::process::Command::new("tmux")
                .arg("-S")
                .arg(tmp.path().join("tmux.sock"))
                .args(["-C", "attach-session", "-t", "=repo"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let mut attached = false;
            for _ in 0..100 {
                attached = manager.attended("repo", &cancel).await.unwrap_or(false);
                if attached {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            fs::write(&release, "").unwrap();
            (client, attached)
        };
        let (recycle, (mut client, attached)) =
            tokio::join!(manager.ensure(&target, &cancel), person);
        let after = tmux_session_id(&tmux, "repo").await;
        let _ = client.kill();
        let _ = client.wait();
        let handoffs = fs::read_dir(paths.cache_dir.join("auth"))
            .map(|entries| entries.count())
            .unwrap_or_default();
        let _ = tmux.kill_server(&cancel).await;
        assert!(running.exists(), "the helper never ran");
        assert!(attached, "the client never attached");
        let refused = recycle.expect_err("refused").to_string();
        assert!(refused.contains("a person is attached"), "{refused}");
        assert!(before.is_some());
        assert_eq!(after, before, "the session was killed under its client");
        assert_eq!(handoffs, 0, "the unused token handoff was left behind");
    }

    /// A create whose reply was lost leaves a session to judge by its stamp:
    /// this slot's is this call's, another slot's is refused, and only this
    /// call's pane is left a token handoff to read.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_lost_create_reply_never_attaches_to_another_slots_session() {
        let tmp = tempdir().unwrap();
        let (manager, tmux, paths) = fixture_manager(tmp.path());
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        let cancel = CancellationToken::new();
        let target = |slug: &str| ClaudeSessionTarget {
            full_permissions: false,
            generation: 0,
            slug: slug.into(),
            cwd: cwd.clone(),
            managed_name: None,
        };
        let lost = || operation("start", "tmux reply lost");
        let own = claude_session_id(&cwd, None);
        fixture_session(&tmux, "mine", &cwd, &[(CLAUDE_SLOT_OPTION, &own)]).await;
        fixture_session(
            &tmux,
            "x-opencode",
            &cwd,
            &[(HARNESS_SLOT_OPTION, "thread")],
        )
        .await;
        fixture_session(&tmux, "legacy", &cwd, &[]).await;
        let mine = manager
            .after_failed_create(&target("mine"), "mine", lost(), &cancel)
            .await;
        let foreign = manager
            .after_failed_create(&target("x-opencode"), "x-opencode", lost(), &cancel)
            .await;
        let legacy = manager
            .after_failed_create(&target("legacy"), "legacy", lost(), &cancel)
            .await;
        let absent = manager
            .after_failed_create(&target("absent"), "absent", lost(), &cancel)
            .await;
        let _ = tmux.kill_server(&cancel).await;
        assert!(mine.unwrap());
        let foreign = foreign.expect_err("attached to another slot").to_string();
        assert!(foreign.contains("left running"), "{foreign}");
        assert!(!legacy.unwrap());
        assert!(
            absent
                .expect_err("absent")
                .to_string()
                .contains("reply lost")
        );
        // A handoff nobody was told to keep goes with its handle.
        let auth = paths.cache_dir.join("auth");
        let token = super::super::auth::parse_token(b"tok".to_vec()).unwrap();
        let kept = TokenHandoff::write(&auth, "mine", &token).unwrap();
        let dropped = TokenHandoff::write(&auth, "x-opencode", &token).unwrap();
        let (kept_path, dropped_path) = (kept.path().to_owned(), dropped.path().to_owned());
        kept.leave_for_pane();
        drop(dropped);
        assert!(kept_path.exists());
        assert!(!dropped_path.exists());
    }

    /// Right after a slot is stopped its Claude can still be registered. An
    /// entry waits that out; a process that stays is reported as what it is.
    #[cfg(unix)]
    #[tokio::test]
    async fn entering_waits_out_a_claude_that_is_still_exiting() {
        let tmp = tempdir().unwrap();
        let (manager, tmux, paths) = fixture_manager(tmp.path());
        fs::create_dir_all(&paths.home).unwrap();
        fs::create_dir_all(paths.sessions_dir()).unwrap();
        let manager = manager.with_spawn_path(unregistered_claude(tmp.path()));
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        let cancel = CancellationToken::new();
        // This test process stands in for both registered Claudes.
        let register = |file: &str, name: Option<&str>| {
            let path = paths.sessions_dir().join(file);
            fs::write(
                &path,
                serde_json::json!({"pid": std::process::id(),
                    "sessionId": claude_session_id(&cwd, name), "cwd": cwd,
                    "name": claude_tmux_name("repo", name), "status": "idle",
                    "startedAt": 1, "updatedAt": 2})
                .to_string(),
            )
            .unwrap();
            path
        };
        let target = |name: Option<&str>| ClaudeSessionTarget {
            full_permissions: false,
            generation: 0,
            slug: "repo".into(),
            cwd: cwd.clone(),
            managed_name: name.map(str::to_owned),
        };
        let exiting = register("exiting.json", None);
        let exit = async {
            tokio::time::sleep(Duration::from_millis(600)).await;
            fs::remove_file(&exiting).unwrap();
        };
        let (primary, review) = (target(None), target(Some("review")));
        let (entered, ()) = tokio::join!(manager.ensure_slot(&primary, &cancel), exit);
        register("staying.json", Some("review"));
        let refused = manager.ensure_slot(&review, &cancel).await;
        let started = tmux.session_exists("repo~review", &cancel).await;
        let _ = tmux.kill_server(&cancel).await;
        assert!(entered.unwrap(), "the slot was not created after the exit");
        let refused = refused.expect_err("refused").to_string();
        assert!(refused.contains("still registered"), "{refused}");
        assert!(
            !refused.contains("outside wt's tmux server (pid"),
            "{refused}"
        );
        assert!(!started.unwrap(), "a second Claude was started");
    }

    /// A token handoff left by a wt that died mid-launch is removed by the
    /// next cold start of any slot; a launch in progress keeps its own.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_cold_start_reaps_token_handoffs_left_by_a_dead_launch() {
        let tmp = tempdir().unwrap();
        let (manager, tmux, paths) = fixture_manager(tmp.path());
        let cancel = CancellationToken::new();
        let auth = paths.cache_dir.join("auth");
        fs::create_dir_all(&auth).unwrap();
        let (stale, fresh) = (auth.join("old~slot.1.token"), auth.join("new.1.token"));
        fs::write(&stale, "secret\n").unwrap();
        fs::write(&fresh, "secret\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(3600))
            .unwrap();
        // The start itself fails: this fixture has no `claude` to run.
        let _ = manager
            .ensure(
                &ClaudeSessionTarget {
                    full_permissions: false,
                    generation: 0,
                    slug: "repo".into(),
                    cwd: tmp.path().to_owned(),
                    managed_name: None,
                },
                &cancel,
            )
            .await;
        let _ = tmux.kill_server(&cancel).await;
        assert!(!stale.exists(), "the stale handoff survived a cold start");
        assert!(fresh.exists());
    }

    /// Every session wt starts loads wt's mod and is told its inbox, unless
    /// managed settings would make Claude Code exit on `--plugin-dir`: then
    /// it starts without both and the inbox says why.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_session_loads_wts_mod_unless_managed_settings_forbid_it() {
        let tmp = tempdir().unwrap();
        let (manager, tmux, paths, _) = crash_fixture(tmp.path());
        let bin = tmp.path().join("bin").join("claude");
        let fake = fs::read_to_string(&bin).unwrap().replacen(
            "echo \"$*\" >> \"$HOME/claude-args\"",
            "echo \"$*\" >> \"$HOME/claude-args\"\necho \"${WT_CLAUDE_INBOX-none}\" >> \"$HOME/claude-inbox\"",
            1,
        );
        executable(&bin, &fake);
        let cwd = fs::canonicalize(tmp.path()).unwrap();
        let cancel = CancellationToken::new();
        let machine_blocks = super::super::plugin::sideload_blocked(&paths.home, None).is_some();
        let target = |name: &str| ClaudeSessionTarget {
            full_permissions: false,
            generation: 0,
            slug: "repo".into(),
            cwd: cwd.clone(),
            managed_name: Some(name.into()),
        };
        let inboxes = || {
            fs::read_to_string(paths.home.join("claude-inbox"))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };

        manager.ensure_slot(&target("one"), &cancel).await.unwrap();
        until("the first launch", async || !launches(&paths).is_empty()).await;
        let inbox = super::super::plugin::inbox_dir(&paths.cache_dir, "repo~one");
        if !machine_blocks {
            let args = &launches(&paths)[0];
            let mod_dir = super::super::plugin::ensure_mod(&paths.cache_dir).unwrap();
            assert!(
                args.contains(&format!("--plugin-dir {}", mod_dir.display())),
                "{args}"
            );
            assert!(mod_dir.join("hooks/register.js").is_file());
            assert_eq!(inboxes(), vec![inbox.display().to_string()]);
            assert!(!inbox.join("disabled").exists());
        }

        fs::create_dir_all(paths.home.join(".claude")).unwrap();
        fs::write(
            paths.home.join(".claude/remote-settings.json"),
            r#"{"disableSideloadFlags": true}"#,
        )
        .unwrap();
        manager.ensure_slot(&target("two"), &cancel).await.unwrap();
        until("the second launch", async || launches(&paths).len() == 2).await;
        assert!(
            !launches(&paths)[1].contains("--plugin-dir"),
            "{:?}",
            launches(&paths)
        );
        assert_eq!(inboxes().last().map(String::as_str), Some("none"));
        let why = fs::read_to_string(
            super::super::plugin::inbox_dir(&paths.cache_dir, "repo~two").join("disabled"),
        )
        .unwrap();
        assert!(why.contains("disableSideloadFlags"), "{why}");
        let _ = tmux.kill_server(&cancel).await;
    }
}
