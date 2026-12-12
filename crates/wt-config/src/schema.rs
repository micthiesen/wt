use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackendKind {
    #[default]
    GitWorktree,
    Rift,
}

pub use wt_core::HarnessId;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstanceRole {
    #[default]
    Controller,
    Worker,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InstanceConfig {
    pub role: InstanceRole,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IssueStatusIcon {
    Circle,
    Backlog,
    Progress,
    Review,
    Completed,
    Cancelled,
    Blocked,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueStatusStyle {
    pub icon: IssueStatusIcon,
    pub color: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IssueTrackerConfig {
    pub status_styles: BTreeMap<String, IssueStatusStyle>,
    pub status_command: Option<Vec<String>>,
    pub read_command: Option<Vec<String>>,
    pub url_template: Option<String>,
    pub prefix: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DevServerConfig {
    pub command: String,
    pub port_base: u16,
    pub port_range: u32,
    pub url: String,
    pub max_concurrent: Option<u32>,
    pub stop_command: Option<String>,
    pub reset_command: Option<String>,
    pub health_command: Option<String>,
}

impl Default for DevServerConfig {
    fn default() -> Self {
        Self {
            command: String::new(),
            port_base: 8100,
            port_range: 100,
            url: "http://localhost:{{port}}/".into(),
            max_concurrent: None,
            stop_command: None,
            reset_command: None,
            health_command: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReviewBotMode {
    #[default]
    Threads,
    Checklist,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReviewBotConfig {
    pub name: String,
    pub login: String,
    pub check_contexts: Vec<String>,
    pub unresolved_via: ReviewBotMode,
    /// Input accepts either a string or a string array; normalized to a list.
    pub summary_marker: Vec<String>,
    pub pending_marker: Option<String>,
    pub rerun_command: Option<String>,
    /// The bot's check is a required check that fails while one of its
    /// findings is open.
    pub gate: bool,
}

impl Default for ReviewBotConfig {
    fn default() -> Self {
        Self {
            name: "CodeRabbit".into(),
            login: "coderabbitai".into(),
            check_contexts: vec!["CodeRabbit".into()],
            unresolved_via: ReviewBotMode::Threads,
            summary_marker: Vec::new(),
            pending_marker: None,
            rerun_command: None,
            gate: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RemoteConfig {
    pub host: String,
    pub label: String,
    pub wt_path: String,
    /// Select exactly one worker configuration through WT_CONFIG. Relative
    /// paths are not accepted; `~/` is expanded on the worker, not here.
    pub config: Option<String>,
    /// The controller provisions this worker: it generates the worker config,
    /// clones the repository, and supplies credentials on every connection.
    pub managed: bool,
    /// Complete selected resource policy for a managed worker, when overridden.
    pub resources: Option<crate::ResourcesConfig>,
    /// Home-relative directory that holds everything a managed worker owns.
    /// Derived from the controller repository identity; never configured.
    #[serde(skip)]
    pub managed_root: Option<String>,
}

impl RemoteConfig {
    /// The POSIX environment file a managed worker sources before every
    /// command, so sessions, actions and git see the managed credentials.
    pub fn env_file(&self) -> Option<String> {
        self.managed_root
            .as_ref()
            .map(|root| format!("~/{root}/env.sh"))
    }

    pub fn key(&self) -> String {
        match &self.config {
            Some(config) => format!("{} [config: {config}]", self.host),
            None => self.host.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GithubEventsConfig {
    pub port: u16,
    pub host: String,
    pub secret: Option<String>,
    pub secret_file: Option<String>,
    pub backstop_poll_ms: f64,
}

impl Default for GithubEventsConfig {
    fn default() -> Self {
        Self {
            port: 8765,
            host: "127.0.0.1".into(),
            secret: None,
            secret_file: None,
            backstop_poll_ms: 600_000.0,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GithubConfig {
    /// Off unless the repository uses human code review.
    pub reviewers: bool,
    pub ignored_review_repositories: Vec<String>,
    pub ignored_checks: Vec<String>,
    pub events: Option<GithubEventsConfig>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiffConfig {
    pub command: String,
}

impl Default for DiffConfig {
    fn default() -> Self {
        Self {
            // From the merge base, so commits trunk gained since the branch
            // forked do not show as reversals.
            command: r#"revdiff --vim-motion --compact "$(git merge-base {{base}} HEAD || echo {{base}})""#.into(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EditorConfig {
    pub command: Option<String>,
}

/// Change guides: a short published walkthrough of a worktree's change that
/// its agent records with `wt guide <url>`. Off by default.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GuidesConfig {
    pub enabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EffectTag {
    Git,
    Github,
    Dev,
    Issue,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RequireTag {
    Pr,
    #[serde(rename = "pr.ready")]
    PrReady,
    #[serde(rename = "issue.tracker")]
    IssueTracker,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ActionTarget {
    #[default]
    Headless,
    Session,
    Manager,
    Slot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionKind {
    Claude,
    Shell,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionArgPrompt {
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionDef {
    pub kind: ActionKind,
    pub id: String,
    pub name: String,
    pub prompt: Option<String>,
    pub shell: Option<String>,
    pub target: ActionTarget,
    pub affects: Option<Vec<EffectTag>>,
    pub requires: Vec<RequireTag>,
    pub issue_status: Option<String>,
    pub key: Option<String>,
    pub group: Option<String>,
    pub external: bool,
    /// Shell only: an automation run that exits non-zero is run again.
    pub retry_on_failure: bool,
    pub arg_prompt: Option<ActionArgPrompt>,
    pub label_extract: Option<String>,
}

impl Default for ActionDef {
    fn default() -> Self {
        Self {
            kind: ActionKind::Claude,
            id: String::new(),
            name: String::new(),
            prompt: None,
            shell: None,
            target: ActionTarget::Headless,
            affects: None,
            requires: Vec::new(),
            issue_status: None,
            key: None,
            group: None,
            external: false,
            retry_on_failure: false,
            arg_prompt: None,
            label_extract: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum AutomationTrigger {
    #[serde(rename = "pr.checks.failed")]
    PrChecksFailed,
    #[serde(rename = "review_bot.unresolved")]
    ReviewBotUnresolved,
    #[serde(rename = "review.changes_requested")]
    ReviewChangesRequested,
    #[serde(rename = "pr.conflict")]
    PrConflict,
    /// A merge wt armed is no longer armed and the pull request is still
    /// open.
    #[serde(rename = "pr.merge_dropped")]
    PrMergeDropped,
    #[serde(rename = "wt.merged")]
    WtMerged,
    #[serde(rename = "wt.created")]
    WtCreated,
    #[serde(rename = "stack.parent_merged")]
    StackParentMerged,
    #[serde(rename = "status.working")]
    StatusWorking,
    #[serde(rename = "status.needs_human")]
    StatusNeedsHuman,
    #[serde(rename = "status.needs_testing")]
    StatusNeedsTesting,
    #[serde(rename = "status.ready")]
    StatusReady,
    #[serde(rename = "status.verified")]
    StatusVerified,
    #[serde(rename = "status.verification_due")]
    StatusVerificationDue,
    #[serde(rename = "status.verification_overdue")]
    StatusVerificationOverdue,
    #[serde(rename = "branch.advanced")]
    BranchAdvanced,
    #[serde(rename = "stage.deployed")]
    StageDeployed,
    /// A watch's conditions hold. The trigger of wt's own implicit rule;
    /// configuration cannot name it.
    #[serde(rename = "watch.met")]
    WatchMet,
    #[serde(rename = "mcp.event")]
    McpEvent,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutomationBusyPolicy {
    #[default]
    Queue,
    Skip,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AutomationDef {
    pub id: String,
    pub on: AutomationTrigger,
    pub run: String,
    pub busy: AutomationBusyPolicy,
    pub cooldown_minutes: Option<f64>,
    pub after_days: f64,
    pub settle_seconds: f64,
    pub branch: Option<String>,
    /// `stage.deployed`: the stage whose deploys fire the rule.
    pub stage: Option<wt_core::VerifyStage>,
    /// `mcp.event`: the `[mcp_servers]` entry to poll.
    pub server: Option<String>,
    /// `mcp.event`: the event type name, such as `comment.created`.
    pub event: Option<String>,
    /// `mcp.event`: the subscription's `arguments`, as the server's
    /// `inputSchema` describes them.
    pub arguments: BTreeMap<String, serde_json::Value>,
    /// `mcp.event`: which events the rule keeps, judged on each event's
    /// `data` before it is recorded.
    #[serde(skip_serializing_if = "McpEventFilter::is_empty")]
    pub filter: McpEventFilter,
}

/// An `mcp.event` rule's `where` and `exclude` tables: a dotted path into
/// the event's `data` to the scalars it may (`where`) or must not
/// (`exclude`) equal. Each list holds at least one string, integer or
/// boolean.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpEventFilter {
    #[serde(rename = "where", skip_serializing_if = "BTreeMap::is_empty")]
    pub require: BTreeMap<String, Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub exclude: BTreeMap<String, Vec<serde_json::Value>>,
}

impl McpEventFilter {
    pub fn is_empty(&self) -> bool {
        self.require.is_empty() && self.exclude.is_empty()
    }
}

impl Default for AutomationDef {
    fn default() -> Self {
        Self {
            id: String::new(),
            on: AutomationTrigger::PrChecksFailed,
            run: String::new(),
            busy: AutomationBusyPolicy::Queue,
            cooldown_minutes: None,
            after_days: 2.0,
            settle_seconds: 120.0,
            branch: None,
            stage: None,
            server: None,
            event: None,
            arguments: BTreeMap::new(),
            filter: McpEventFilter::default(),
        }
    }
}

/// A remote MCP server (Streamable HTTP) that wt polls for MCP Events.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServerConfig {
    pub url: String,
    /// Argv whose stdout is the bearer token, such as a Keychain lookup.
    /// The token is never written to configuration, logs or state.
    pub token_command: Option<Vec<String>>,
    /// How this server's `mcp.event` rules receive events.
    pub delivery: McpDelivery,
    /// The most `events/stream` requests wt holds open to this server at
    /// once, one per rule in configuration order; the rest poll. Servers cap
    /// the streams a user holds, so this stays at or under that cap.
    pub max_streams: u32,
}

impl McpServerConfig {
    pub const MAX_STREAMS: u32 = 50;
}

impl Default for McpServerConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            token_command: None,
            delivery: McpDelivery::default(),
            max_streams: 1,
        }
    }
}

/// `events/poll` on a timer, or one long-lived `events/stream` request the
/// client opens, which needs no address the server can reach.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpDelivery {
    #[default]
    Poll,
    /// Stream, and say so when the server does not offer it (wt polls then).
    Stream,
    /// Stream when the server offers it for the rule's event, else poll.
    Auto,
}

impl McpDelivery {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Poll => "poll",
            Self::Stream => "stream",
            Self::Auto => "auto",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PathsConfig {
    pub main_clone: PathBuf,
    pub worktree_root: PathBuf,
    pub log_dir: PathBuf,
    pub app_log_dir: PathBuf,
    pub lock_dir: PathBuf,
    pub cache_db: PathBuf,
    pub state_db: PathBuf,
    pub cache_root: PathBuf,
    pub dotfiles: PathBuf,
    /// Optional source checkout behind the developer's `wt` session slot.
    pub wt_source: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BranchConfig {
    pub prefix: String,
    pub base: String,
    pub id_pattern: String,
    pub slug_max_len: f64,
    pub keep_fresh: Vec<String>,
    pub production: Option<String>,
    /// Risk levels at which a worktree's agent merges its own `ready`.
    pub babysit_ready: Vec<String>,
}

impl BranchConfig {
    /// A promotion branch other than base. Without one, landing on base is
    /// the release.
    pub fn separate_production(&self) -> bool {
        self.production
            .as_ref()
            .is_some_and(|production| production != &self.base)
    }
}

impl Default for BranchConfig {
    fn default() -> Self {
        Self {
            prefix: String::new(),
            base: "main".into(),
            id_pattern: r"^[a-z]+-(\d+)(?:-|$)".into(),
            slug_max_len: 50.0,
            keep_fresh: Vec::new(),
            production: None,
            babysit_ready: Vec::new(),
        }
    }
}

/// How wt learns what one stage is running: a command that prints the
/// deployed commit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EnvironmentConfig {
    /// Argv, run in the main clone with no shell. The first
    /// whitespace-delimited token of its stdout is the deployed commit SHA.
    pub deployed: Vec<String>,
    pub every_seconds: u64,
    pub timeout_seconds: u64,
}

impl EnvironmentConfig {
    pub const MIN_EVERY_SECONDS: u64 = 15;
}

impl Default for EnvironmentConfig {
    fn default() -> Self {
        Self {
            deployed: Vec::new(),
            every_seconds: 60,
            timeout_seconds: 20,
        }
    }
}

/// A probe a watch can wait on as `check:<id>` or `check:<id>=<arg>`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CheckConfig {
    pub id: String,
    pub description: String,
    /// Argv, run in the main clone with no shell. `{{arg}}`, `{{slug}}`,
    /// `{{branch}}` and `{{main_clone}}` are replaced inside each argument.
    /// Exit 0 holds, exit 1 does not yet, anything else is an error.
    pub run: Vec<String>,
    pub every_seconds: u64,
    pub timeout_seconds: u64,
}

impl CheckConfig {
    pub const MIN_EVERY_SECONDS: u64 = 30;
}

impl Default for CheckConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            description: String::new(),
            run: Vec::new(),
            every_seconds: 300,
            timeout_seconds: 30,
        }
    }
}

/// How a watch tells the person, besides the desktop banner.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotifyConfig {
    /// Argv, run in the main clone with no shell. `{{title}}` and
    /// `{{body}}` are replaced inside each argument.
    pub command: Option<Vec<String>>,
}

/// What a worktree's history records beyond wt's own events.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HistoryConfig {
    /// Skill or slash-command names, without the leading slash, whose use
    /// in a worktree's session is recorded. `*` records every one.
    pub skills: Vec<String>,
    /// Skills whose round leaves a review stamp on the worktree. A stamping
    /// skill is recorded whether or not `skills` lists it.
    pub stamps: Vec<String>,
}

impl HistoryConfig {
    /// Whether a use of `name` is recorded. A plugin's `plugin:name` is
    /// listed whole or by the part after the plugin.
    pub fn records_skill(&self, name: &str) -> bool {
        let name = name.strip_prefix('/').unwrap_or(name);
        let short = name.rsplit_once(':').map(|(_, short)| short);
        self.stamp_for(name).is_some()
            || self
                .skills
                .iter()
                .any(|listed| listed == "*" || listed == name || Some(listed.as_str()) == short)
    }

    /// The stamp a use of `name` leaves, as `stamps` lists it.
    pub fn stamp_for(&self, name: &str) -> Option<&str> {
        let name = name.strip_prefix('/').unwrap_or(name);
        let short = name.rsplit_once(':').map(|(_, short)| short);
        self.stamps
            .iter()
            .find(|listed| *listed == name || Some(listed.as_str()) == short)
            .map(String::as_str)
    }

    /// Whether nothing is recorded, so a hook event need not be read.
    pub fn is_empty(&self) -> bool {
        self.skills.is_empty() && self.stamps.is_empty()
    }
}

/// Deploy probes by stage. A stage without one is taken to run whatever its
/// branch holds.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EnvironmentsConfig {
    pub staging: Option<EnvironmentConfig>,
    pub production: Option<EnvironmentConfig>,
}

impl EnvironmentsConfig {
    pub fn get(&self, stage: wt_core::VerifyStage) -> Option<&EnvironmentConfig> {
        match stage {
            wt_core::VerifyStage::Staging => self.staging.as_ref(),
            wt_core::VerifyStage::Production => self.production.as_ref(),
        }
    }

    pub fn probed(&self) -> impl Iterator<Item = (wt_core::VerifyStage, &EnvironmentConfig)> {
        [
            wt_core::VerifyStage::Staging,
            wt_core::VerifyStage::Production,
        ]
        .into_iter()
        .filter_map(|stage| self.get(stage).map(|probe| (stage, probe)))
    }

    pub fn is_empty(&self) -> bool {
        self.staging.is_none() && self.production.is_none()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LifecycleConfig {
    pub env_files_to_copy: Vec<String>,
    pub copy_globs: Vec<String>,
    pub install_command: Option<String>,
    /// Seed a new checkout's pnpm packages from the main clone's before the
    /// install. Off by default: a copy taken while someone runs an install
    /// in the main clone by hand would surface as failures inside sessions.
    pub seed_from_main_clone: bool,
    pub destroy_command: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TmuxConfig {
    pub socket: String,
    pub terminal_config: Option<String>,
}
impl Default for TmuxConfig {
    fn default() -> Self {
        Self {
            socket: "wt".into(),
            terminal_config: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HarnessConfig {
    pub primary: HarnessId,
    pub hidden: BTreeSet<HarnessId>,
    /// Opt-in harness for the `wt` special session (the `paths.wt_source`
    /// checkout). When set it replaces the primary and any persisted Tab
    /// selection for that one slot; `None` keeps the ordinary selection.
    pub wt_session: Option<HarnessId>,
    /// Optional argv run each time wt creates a Claude process for the `wt`
    /// special session. Its stdout becomes that one launch's
    /// `CLAUDE_CODE_OAUTH_TOKEN`; other sessions keep their normal login.
    pub wt_session_claude_token_command: Option<Vec<String>>,
    /// Extra arguments appended to each `claude` wt creates for the `wt`
    /// special session, such as `--permission-mode`. Empty by default.
    pub wt_session_claude_args: Vec<String>,
    /// Start the `dotfiles` special session's agents in full permissions
    /// until a person switches that slot off (`p` in its palette).
    pub dotfiles_session_full_permissions: bool,
    /// Environment set on every interactive `claude` wt starts, in any
    /// slot, such as Claude Code feature switches. Names that select an
    /// account or that wt sets itself are refused at load.
    pub claude_env: BTreeMap<String, String>,
    /// How long a Landed row's agent session must stay idle before wt
    /// closes it on its own. `None` (the default) never closes one.
    pub close_idle_landed_after: Option<wt_core::watch::Delay>,
    /// Restart an idle Claude Code session that runs an earlier build than
    /// the installed one, on the same conversation. Off by default.
    pub restart_idle_on_update: bool,
    /// Ask a large, warm, idle Claude Code conversation to compact before
    /// an idle close ends its session (`wt_core::compact_close`). On by
    /// default.
    pub compact_before_close: bool,
}
impl Default for HarnessConfig {
    fn default() -> Self {
        Self {
            primary: HarnessId::Claude,
            hidden: BTreeSet::new(),
            wt_session: None,
            wt_session_claude_token_command: None,
            wt_session_claude_args: Vec::new(),
            dotfiles_session_full_permissions: false,
            claude_env: BTreeMap::new(),
            close_idle_landed_after: None,
            restart_idle_on_update: false,
            compact_before_close: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityPane {
    #[default]
    Column,
    FullWidth,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    pub hide_terminal_apps: Vec<String>,
    pub action_groups_last: Vec<String>,
    pub rows: Vec<String>,
    pub hidden_badges: BTreeSet<String>,
    pub activity_pane: ActivityPane,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkillsConfig {
    pub startup_check: bool,
    /// The startup check applies an update to an intact wt-installed copy
    /// without asking.
    pub auto_update: bool,
    pub claude_instructions: ClaudeInstructions,
}
/// Whether `wt skills` writes its block into `~/.claude/CLAUDE.md`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClaudeInstructions {
    /// Skip when Claude Code's `agents` mod already loads `~/.codex/AGENTS.md`.
    #[default]
    Auto,
    Write,
    Skip,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ManagerConfig {
    pub wt_feedback: bool,
    /// Ask the manager to file each worktree made with the board's `n`
    /// while it is still in the Inbox.
    pub organize_new: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UpdateConfig {
    pub startup_check: bool,
}
/// `[service]`. `enabled` is already resolved against `WT_SERVICE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServiceConfig {
    /// Boards connect to this repository's wt service, starting it when
    /// none runs, instead of running the engine in their own process.
    pub enabled: bool,
    /// `[service] enabled` as configured, before `WT_SERVICE`: what every
    /// board run without the variable does, which a login service must
    /// agree with.
    pub configured_enabled: bool,
    /// The service stays up after its last board leaves, so watches and
    /// automations keep running; off, it exits once idle.
    pub keep_running: bool,
    /// While a timed watch is due within this long, the process running the
    /// engine holds off the machine's idle sleep. Unset: never.
    pub keep_awake: Option<wt_core::watch::Delay>,
}
/// What the pass that removes leftover files may do unasked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaintenanceConfig {
    /// Whether a running wt makes the pass once a day.
    pub enabled: bool,
    /// Whether that daily pass also drops slug records of long-removed
    /// worktrees from the repository state.
    pub state_records: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackendConfig {
    pub kind: BackendKind,
}

/// Settings shared by every managed remote. `env` maps a variable name to a
/// shell command run on the controller; its output becomes that variable on
/// each managed worker.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ManagedConfig {
    pub env: BTreeMap<String, String>,
    /// Controller-only, explicitly exposed service names and executable argv.
    pub services: BTreeMap<String, Vec<String>>,
    /// Worker files-root relative destination to resolved controller source.
    pub files: BTreeMap<String, PathBuf>,
}

/// Fully resolved, validated configuration. Optional integrations remain
/// `None` when their section is absent; generic settings always have a value.
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// Selected repository `.wt.toml`, when one was found.
    pub repository_config: Option<PathBuf>,
    pub instance: InstanceConfig,
    pub repo_id: String,
    pub repo_path: PathBuf,
    pub paths: PathsConfig,
    pub tmux: TmuxConfig,
    pub resources: crate::ResourcesConfig,
    pub branch: BranchConfig,
    /// Deploy probes: `[environments.staging]` and `[environments.production]`.
    pub environments: EnvironmentsConfig,
    /// `[[checks]]`: probes a watch can wait on.
    pub checks: Vec<CheckConfig>,
    /// `[notify]`: an extra command for watch notifications.
    pub notify: NotifyConfig,
    /// `[history]`: which skill uses a worktree's history records.
    pub history: HistoryConfig,
    pub lifecycle: LifecycleConfig,
    pub backend: BackendConfig,
    pub issue_tracker: Option<IssueTrackerConfig>,
    pub review_bot: ReviewBotConfig,
    pub dev_server: Option<DevServerConfig>,
    /// All SSH hosts, from `[[remotes]]`.
    pub remotes: Vec<RemoteConfig>,
    pub managed: ManagedConfig,
    pub harness: HarnessConfig,
    pub diff: DiffConfig,
    pub editor: EditorConfig,
    pub guides: GuidesConfig,
    pub github: GithubConfig,
    pub actions: Vec<ActionDef>,
    pub automations: Vec<AutomationDef>,
    /// Remote MCP servers that `mcp.event` automations poll, by name.
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    pub ui: UiConfig,
    pub skills: SkillsConfig,
    pub manager: ManagerConfig,
    pub update: UpdateConfig,
    pub maintenance: MaintenanceConfig,
    /// `[service]`: whether boards run the engine in the wt service, and
    /// whether that service outlives its last board.
    pub service: ServiceConfig,
    /// Problems that skip part of the configuration instead of rejecting it,
    /// such as an automation whose trigger this build does not know, or a key
    /// no section reads.
    pub warnings: Vec<String>,
}
