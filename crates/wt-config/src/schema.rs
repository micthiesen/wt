//! The types the TOML configuration is read into. Their doc comments, with
//! those on the types at the end of `load.rs`, are wt's configuration
//! reference: each type names the section it reads, and each field is a key
//! of that section (or the key its `serde(rename)` gives). `known_keys.rs`
//! lists every section with its type. A type here that only holds a resolved
//! section, such as `HarnessConfig` or `ActionDef`, is not in that list: the
//! keys of its section are described in `load.rs`.
//!
//! Three keys are required. Everything else has a default, or is an
//! integration that stays off until its section or key is present:
//!
//! ```toml
//! [paths]
//! main_clone = "~/Code/app"
//! worktree_root = "~/Code/app-wt"
//!
//! [branch]
//! prefix = "yourname"
//! ```
//!
//! A command given as a list is an argv, run without a shell. One given as a
//! string runs through a login shell. A duration is a whole number and a unit
//! (`30s`, `90m`, `2h`, `1d`), more than zero and at most a year.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

pub use wt_core::HarnessId;

/// The `icon` of a tracker status.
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

/// One entry of `[issue_tracker.status_styles]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssueStatusStyle {
    /// `circle`, `backlog`, `progress`, `review`, `completed`, `cancelled` or
    /// `blocked`.
    pub icon: IssueStatusIcon,
    /// `#RRGGBB`.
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

/// `[dev_server]`: one supervised dev server per worktree, run from the `a`
/// menu or `wt dev`. It lives in a tmux session, so it survives a wt restart,
/// is restarted when it crashes, and is stopped when the worktree is removed.
///
/// `stop_command`, `reset_command` and `health_command` run through
/// `$SHELL -lc` in the worktree with `{{path}}`, `{{slug}}` and `{{port}}`
/// replaced (`{{port}}` is empty when the worktree has no port yet). The first
/// two exist because ending a process does not end what it started elsewhere,
/// such as the containers of a database stack:
///
/// ```toml
/// [dev_server]
/// command = "pnpm run dev --port {{port}} --strictPort"
/// max_concurrent = 4
/// health_command = "scripts/check-migrations.sh"
/// # Keeps the volumes, so the next start is fast.
/// stop_command = """
/// docker ps -aq --filter label=project={{slug}} | xargs -r docker rm -f
/// docker network ls -q --filter label=project={{slug}} | xargs -r docker network rm
/// """
/// reset_command = """
/// docker volume ls -q --filter label=project={{slug}} | xargs -r docker volume rm
/// """
/// ```
///
/// Match such resources by a label the tool sets, not by name: Docker's
/// `name=` filter also matches every longer name that contains the slug, and
/// tools truncate long names. Prefer the tool's own stop command where it has
/// one, since it may keep state about what is running.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DevServerConfig {
    /// Required. Run through `$SHELL -lc` in the worktree. `{{port}}` is the
    /// worktree's port, also exported as `$PORT`; make the server fail rather
    /// than pick another one (`--strictPort`), or the recorded URL is wrong.
    /// `wt dev start -- <args>` go at `{{args}}`, else at the end. With pnpm
    /// leave out the `--` before the flags: it would reach the script.
    pub command: String,
    /// First port wt gives out; 8100 by default.
    pub port_base: u16,
    /// How many ports wt gives out from `port_base`; 100 by default. A worktree
    /// keeps its port until it is removed.
    pub port_range: u32,
    /// The address shown, opened and copied for a worktree;
    /// `http://localhost:{{port}}/` by default.
    pub url: String,
    /// The most dev servers running at once across all worktrees; unset is no
    /// limit. A start past it exits 75, or queues with `wt dev start --wait`.
    /// A crashed server can hold its slot until it is cleaned up.
    pub max_concurrent: Option<u32>,
    /// Run after the server's session ended: on `wt dev stop` and on removal,
    /// but not on a restart. Its failure refuses the removal unless forced.
    pub stop_command: Option<String>,
    /// Run by `wt dev reset` between stop and start, to delete the state
    /// `stop_command` keeps. Skipped when `stop_command` failed.
    pub reset_command: Option<String>,
    /// Exit 0 means the environment is usable; otherwise its first line of
    /// output says why not. Run only by `wt dev status` and, until it passes,
    /// `wt dev start --wait`, because a start alone proves only that the
    /// command was launched. Stopped after 60 seconds.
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

/// Where a review bot leaves its open findings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReviewBotMode {
    /// In review threads: each unresolved thread `login` opened is one.
    #[default]
    Threads,
    /// In a comment with a `- [ ]` list: each unticked box is one.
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

/// `[github.events]`: receive GitHub webhooks, so pull request and check
/// changes show at once instead of at the next poll. Without the table wt only
/// polls. `wt events` sets it up.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GithubEventsConfig {
    /// Port the listener binds; 8765 by default.
    pub port: u16,
    /// Address the listener binds; `127.0.0.1` by default. Change it only when a
    /// proxy on another machine must reach it: the secret is then the only
    /// protection.
    pub host: String,
    /// The webhook's HMAC secret, inline. Wins over `secret_file`, which is
    /// preferred. One of the two is needed.
    pub secret: Option<String>,
    /// File holding the secret (`~` is expanded); `wt events secret` makes one.
    pub secret_file: Option<String>,
    /// Milliseconds between the polls that still run in case a delivery is
    /// lost; 600000 (10 minutes) by default.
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

/// `[github]`: how pull requests are read.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GithubConfig {
    /// Show human reviews and fire `review.changes_requested`. Off unless the
    /// repository uses human code review; `[review_bot]` is separate.
    pub reviewers: bool,
    /// Check names left out of the checks badge: `*` globs, matched without
    /// case. The review bot's own `check_contexts` are always left out.
    pub ignored_checks: Vec<String>,
    /// Logins of bots that post from an ordinary user account, so that their
    /// comments are not taken for a person's. GitHub Apps, `[bot]` logins and
    /// the `[review_bot]` are known without it.
    pub bot_logins: Vec<String>,
    /// `[github.events]`; absent means polling only.
    pub events: Option<GithubEventsConfig>,
}

/// `[diff]`: what F11 opens.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiffConfig {
    /// Run through `/bin/sh -lc` in the worktree. `{{base}}` is the branch it
    /// merges into (`origin/<trunk>`, or the parent of a stacked worktree),
    /// shell-quoted. Default: `revdiff` from the merge base. A command that
    /// diffs against `{{base}}` itself shows commits the base gained since the
    /// fork as reversals.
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

/// `[editor]`: what `o`, `wt open` and `wt new --open` launch.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EditorConfig {
    /// Run through `$SHELL -lc`, such as `code -n`. `{{path}}` is the checkout,
    /// shell-quoted; it is appended when not named. Unset: `zed -n`.
    pub command: Option<String>,
}

/// `[guides]`: change guides, a short published walkthrough of a worktree's
/// change that its agent records with `wt guide <url>`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GuidesConfig {
    /// Let `wt guide` record guides, link them on the board (`z` opens one) and
    /// have the bundled skills ask agents for them. Off by default. How and
    /// where to publish belongs in your own agent instructions.
    pub enabled: bool,
}

/// What wt reads again once an action has run (`affects`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EffectTag {
    Git,
    Github,
    /// The worktree's dev server.
    Dev,
    /// The tracker's statuses.
    Issue,
}

/// What a worktree must have for an action to be offered (`requires`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RequireTag {
    /// A pull request, in any state.
    Pr,
    /// An open pull request that is not a draft.
    #[serde(rename = "pr.ready")]
    PrReady,
    /// A tracker issue: not a GitHub one, and with `[issue_tracker] prefix`
    /// when that is set.
    #[serde(rename = "issue.tracker")]
    IssueTracker,
}

/// Who receives a prompt action (`target`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ActionTarget {
    /// A one-off run of the primary harness (`claude -p`, `opencode run`),
    /// tracked to its end.
    #[default]
    Headless,
    /// The worktree's own session, started when needed. wt does not learn when
    /// it is done, so `affects` refreshes nothing.
    Session,
    /// The manager session, with the worktree named. Also listed in the `M`
    /// menu. Like `session`, not tracked.
    Manager,
    /// For wt's own `wt` and `dotfiles` menus; a configured action with it is
    /// listed nowhere.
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

/// When an automation fires (`on`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum AutomationTrigger {
    /// The open pull request's checks fail; once per head commit, as the
    /// two review triggers and `pr.conflict` are.
    #[serde(rename = "pr.checks.failed")]
    PrChecksFailed,
    /// The `[review_bot]` has findings open on the pull request.
    #[serde(rename = "review_bot.unresolved")]
    ReviewBotUnresolved,
    /// A person's review requests changes. Needs `[github] reviewers`.
    #[serde(rename = "review.changes_requested")]
    ReviewChangesRequested,
    /// GitHub says the pull request conflicts with its base.
    #[serde(rename = "pr.conflict")]
    PrConflict,
    /// A merge wt armed is no longer armed and the pull request is still
    /// open. Once per arming; a `--blocked-on` gate holds it back.
    #[serde(rename = "pr.merge_dropped")]
    PrMergeDropped,
    /// People commented on the open pull request, a draft included: in the
    /// conversation, in a review or on lines of code. Goes only with
    /// `run = "builtin:pr-comments"`, which sends them to the worktree's agent
    /// in one prompt once nobody has added to them for `settle_seconds`.
    ///
    /// Only people with access to the repository count: its owner, members and
    /// collaborators, and never a bot (see `[github] bot_logins`). A comment by
    /// the account wt is signed in to GitHub with never fires, because agents
    /// post as that account and would answer themselves; comment as someone
    /// else, or tell the agent. Neither do comments made before wt first saw
    /// the pull request with this rule on, edits, and comments in resolved
    /// threads. A review that requests changes is sent here, and a
    /// `review.changes_requested` rule that prompts the same session stays
    /// quiet about it. A worktree that got 12 of these prompts without an
    /// hour's pause gets one an hour until there is one.
    #[serde(rename = "pr.commented")]
    PrCommented,
    /// The branch landed and nothing holds its cleanup. For a worktree in a
    /// stack only runs that need no checkout fire: `builtin:close-issue`,
    /// `builtin:delete-branch` and an `external` shell action.
    #[serde(rename = "wt.merged")]
    WtMerged,
    /// A worktree was created, once each.
    #[serde(rename = "wt.created")]
    WtCreated,
    /// A stack has a landed member with open ones on it. One fire per stack.
    #[serde(rename = "stack.parent_merged")]
    StackParentMerged,
    /// The worktree's status is that state. Once per assertion, and never a
    /// prompt to the session that asserted it.
    #[serde(rename = "status.working")]
    StatusWorking,
    /// As `status.working`.
    #[serde(rename = "status.needs_human")]
    StatusNeedsHuman,
    /// As `status.working`.
    #[serde(rename = "status.needs_testing")]
    StatusNeedsTesting,
    /// As `status.working`, held back while the status has a `--blocked-on`
    /// gate.
    #[serde(rename = "status.ready")]
    StatusReady,
    /// As `status.working`.
    #[serde(rename = "status.verified")]
    StatusVerified,
    /// An owed `--verify-in-*` check can be done: the change is in its
    /// stage. Once per check, not per assertion of the status. A rule that
    /// prompts the worktree's own session replaces wt's own wake for it.
    #[serde(rename = "status.verification_due")]
    StatusVerificationDue,
    /// A check has been due for longer than `after_days`. Fires every day
    /// until the check is closed.
    #[serde(rename = "status.verification_overdue")]
    StatusVerificationOverdue,
    /// A check was closed, or the work verified, with evidence. Goes only with
    /// `run = "builtin:pr-verified-note"`.
    #[serde(rename = "status.verification_recorded")]
    StatusVerificationRecorded,
    /// The tip of the rule's `branch` moved. It is about no worktree: the run
    /// starts in the main clone with `{{branch}}`, `{{from}}` and `{{to}}`.
    #[serde(rename = "branch.advanced")]
    BranchAdvanced,
    /// The deploy probe of the rule's `stage` reported another commit, a
    /// rollback included. Runs as `branch.advanced` does, with `{{stage}}`.
    #[serde(rename = "stage.deployed")]
    StageDeployed,
    /// A watch's conditions hold. The trigger of wt's own implicit rule;
    /// configuration cannot name it.
    #[serde(rename = "watch.met")]
    WatchMet,
    /// An event arrived from the rule's `server`. It goes to the worktree
    /// whose guide or follow it is about, and otherwise to the manager. Its
    /// text is not trusted: the rule may only prompt a session or the manager,
    /// or run `builtin:notify`.
    #[serde(rename = "mcp.event")]
    McpEvent,
    /// The rule's `schedule` came round. Such a rule is a routine: instead of
    /// a `run`, each time starts an agent on its `prompt` in a new worktree.
    #[serde(rename = "schedule")]
    Schedule,
}

/// What a fire does while its worktree is in use (`busy`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutomationBusyPolicy {
    /// Wait until the worktree is quiet.
    #[default]
    Queue,
    /// Drop the fire.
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
    /// `mcp.event`: the rule delivers only events about links sessions
    /// follow, to the session that follows each.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub follow: Option<McpFollow>,
    /// `schedule`: what the routine does and what it may merge.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub routine: Option<RoutineDef>,
}

/// An `[[automations]]` rule with `on = "schedule"`, as its own keys say.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RoutineDef {
    /// Parses as a [`wt_core::schedule::Schedule`].
    pub schedule: String,
    pub prompt: String,
    pub model: Option<String>,
    pub max_hours: f64,
    pub auto_merge: bool,
    pub merge_paths: Vec<String>,
    pub merge_max_lines: u64,
}

impl RoutineDef {
    pub const MAX_HOURS: f64 = 3.0;
    pub const MERGE_MAX_LINES: u64 = 500;

    /// The parsed schedule; loading refused one that does not parse.
    pub fn times(&self) -> Option<wt_core::schedule::Schedule> {
        wt_core::schedule::Schedule::parse(&self.schedule).ok()
    }
}

/// `[automations.follow]`, for an `mcp.event` rule: a session that is given a
/// link to, say, a chat thread hears of each event in it until the thread goes
/// quiet (`wt follow` lists them). All of a rule's follows share its one
/// subscription. `{{name}}` stands for a query parameter of the link:
///
/// ```toml
/// [[automations]]
/// id = "chat-thread"
/// on = "mcp.event"
/// server = "chat"
/// event = "message.created"
/// run = "tell-session" # a prompt action with target = "session"
///
/// [automations.follow]
/// link = "https://chat.example.com/"
/// keys = { thread = ["thread", "message"] }
/// arguments = { channel_ids = ["{{channel}}"] }
/// where = { "thread.id" = "{{thread}}" }
/// ```
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpFollow {
    /// Required. The http(s) address followed links start with.
    pub link: String,
    /// A template name to the query parameters that may hold it, tried in
    /// order. A name not listed is the parameter of that name.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub keys: BTreeMap<String, Vec<String>>,
    /// What each follow adds to the rule's `arguments`, which must be lists
    /// there.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub arguments: BTreeMap<String, Vec<String>>,
    /// Required. A field of an event's `data` (dotted when nested) to the value
    /// the link gives it: which followed link an event is about.
    #[serde(rename = "where")]
    pub require: BTreeMap<String, String>,
    /// Days without an event or a new mention after which a follow ends. More
    /// than 0, at most 365; 3 by default.
    pub quiet_days: f64,
    /// Told to the session when it starts to follow a link.
    pub note: Option<String>,
    /// The field of an event's `data` that names what is followed, for display.
    pub label: Option<String>,
}

impl McpFollow {
    pub const QUIET_DAYS: f64 = 3.0;

    pub fn shape(&self) -> wt_core::follow::FollowShape<'_> {
        wt_core::follow::FollowShape {
            link: &self.link,
            keys: &self.keys,
            arguments: &self.arguments,
            require: &self.require,
        }
    }

    pub fn quiet_ms(&self) -> i64 {
        (self.quiet_days * 86_400_000.0) as i64
    }
}

impl Default for McpFollow {
    fn default() -> Self {
        Self {
            link: String::new(),
            keys: BTreeMap::new(),
            arguments: BTreeMap::new(),
            require: BTreeMap::new(),
            quiet_days: Self::QUIET_DAYS,
            note: None,
            label: None,
        }
    }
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
            follow: None,
            routine: None,
        }
    }
}

/// `[mcp_servers.<name>]`: a remote MCP server (Streamable HTTP) whose events
/// `mcp.event` automations receive. Nothing else uses it.
///
/// ```toml
/// [mcp_servers.chat]
/// url = "https://chat.example.com/mcp"
/// token_command = ["security", "find-generic-password", "-s", "chat-token", "-w"]
/// delivery = "auto"
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServerConfig {
    /// Required. `https://`, or `http://` to this machine only.
    pub url: String,
    /// Argv that prints the bearer token, such as a Keychain lookup; unset
    /// sends none. Run again when the server answers 401. The token is never
    /// written to configuration, logs or state. Exit 77 says the credential
    /// was refused: wt then waits instead of trying again at once.
    pub token_command: Option<Vec<String>>,
    /// How this server's `mcp.event` rules receive events; `poll` by default.
    pub delivery: McpDelivery,
    /// The most event streams open to this server at once, 1 to 50, one per
    /// rule in configuration order; the other rules poll. Keep it within the
    /// number the server allows your account. 1 by default.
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
    /// Ask on a timer.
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

/// `[branch]`: how branches are named and which ones matter.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BranchConfig {
    /// Required. New branches are `<prefix>/<slug>`.
    pub prefix: String,
    /// The trunk: what worktrees fork from, are compared with and land on, as
    /// `origin/<base>`. `main` by default.
    pub base: String,
    /// Regex, matched without case, for a slug that starts with an issue ID.
    /// The worktree of someone else's branch (`ann/eng-12-fix`) leaves out the
    /// `ann` when the rest matches. It does not decide the row's issue ID.
    pub id_pattern: String,
    /// Most characters in a worktree's directory name; longer ones are cut, at a
    /// `-` if possible. 50 by default.
    pub slug_max_len: f64,
    /// Other branches the main clone keeps up to date with origin, creating
    /// those it lacks, such as a production branch nobody forks from. Only
    /// ever fast-forwarded: one that diverged, or is checked out with local
    /// changes, is left alone with a warning.
    pub keep_fresh: Vec<String>,
    /// The branch a release is promoted to, when it is not `base`; must then be
    /// in `keep_fresh`. A merged change reads as in production once this branch
    /// contains it. Unset: landing on `base` is the release.
    pub production: Option<String>,
    /// Risks (`low`, `medium`, `high`) at which `wt status ready` tells the
    /// worktree's agent to merge its own pull request. Empty: people merge.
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

/// `[environments.staging]` and `[environments.production]`: how wt learns
/// what a stage is running. No other stage exists. Without a probe a stage is
/// taken to run what its branch holds (`base` or `production`); with one,
/// checks owed after a merge wait until the change is deployed there. When a
/// probe fails, the last commit it reported stands.
///
/// ```toml
/// [environments.staging]
/// deployed = ["curl", "-fsS", "https://staging.example.com/version"]
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EnvironmentConfig {
    /// Required. Argv, run in the main clone with no shell. The first word it
    /// prints is the deployed commit SHA. Prefer all 40 characters: wt fetches
    /// a full SHA the clone lacks, and cannot fetch a short one.
    pub deployed: Vec<String>,
    /// Seconds between runs, at least 15; 60 by default.
    pub every_seconds: u64,
    /// Seconds after which a run is stopped and has failed; 20 by default.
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

/// `[verification]`: a provider of post-merge checks. An external service
/// decides which checks a merged pull request owes and keeps their results;
/// wt asks it through this command, shows what it says in the owed list, wakes
/// the worktree's session for a check that is due, and keeps the worktree
/// until its checks are closed. wt records no result itself.
///
/// ```toml
/// [verification]
/// name = "relay"
/// run = ["./scripts/release-checks"]
/// page_url = "https://relay.example.com/page/{{pr}}"
/// ```
///
/// `run` prints one JSON object. `prs` answers for each number it was given,
/// with all of that pull request's checks (`"tracked": false` while the service
/// does not know it); the optional `open` lists every pull request with a check
/// still open, `"mine": true` marking yours:
///
/// ```json
/// {"prs": [{"pr": 412, "stage": "staging", "title": "Rotate the key", "checks": [
///   {"id": "config", "what": "Confirm the key is set", "by": "agent", "state": "open",
///    "holds": true, "pass": "relay pass 412 config", "fail": "relay fail 412 config",
///    "fix": "relay fixed-by 412 <pr>"}]}],
///  "open": []}
/// ```
///
/// `stage` is `pending`, `staging` or `production`; `by` is `agent`, `person`
/// or `automatic`; `state` is `open`, `done`, `broken` or `waived`. `pass`,
/// `fail` and `fix` are commands wt shows to agents and never runs, so
/// configure only a service you trust to instruct them. Any other exit or shape
/// fails the whole read and changes nothing; `wt_core::provided::parse_answer`
/// has every field and limit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VerificationConfig {
    /// Required. The provider's name, shown beside its checks: one word of at
    /// most 24 characters.
    pub name: String,
    /// Required. Argv, run in the main clone with no shell. wt appends the
    /// numbers of the merged pull requests it asks about, if any.
    pub run: Vec<String>,
    /// Seconds between reads, at least 30; 60 by default.
    pub every_seconds: u64,
    /// Seconds after which a read is stopped and has failed; 30 by default.
    pub timeout_seconds: u64,
    /// The line a pull request's description needs for the provider to
    /// track the worktree's own staging check, with `{{headline}}` where
    /// the check's first line goes. `wt status --verify-in-staging` prints
    /// it filled in.
    pub description_line: Option<String>,
    /// The provider's page for a merged pull request, with `{{pr}}` where
    /// its number goes. `Z` on the board opens it.
    pub page_url: Option<String>,
}

impl VerificationConfig {
    pub const MIN_EVERY_SECONDS: u64 = 30;
    pub const MAX_NAME_CHARS: usize = 24;

    /// The provider's page for pull request `pr`.
    pub fn page(&self, pr: u64) -> Option<String> {
        Some(self.page_url.as_deref()?.replace("{{pr}}", &pr.to_string()))
    }
}

impl Default for VerificationConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            run: Vec::new(),
            every_seconds: 60,
            timeout_seconds: 30,
            description_line: None,
            page_url: None,
        }
    }
}

/// `[[checks]]`: a command a watch can wait on, as `check:<id>` or
/// `check:<id>=<arg>`. It runs only while a watch waits for it.
///
/// ```toml
/// [[checks]]
/// id = "secret"
/// description = "a secret is set in production"
/// run = ["./scripts/has-secret", "production", "{{arg}}"]
/// ```
///
/// Then `wt status ready --risk low --blocked-on "needs STRIPE_KEY" --until
/// check:secret=STRIPE_KEY` waits for it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CheckConfig {
    /// Required, unique: letters, digits, `-`, `_` and `.`.
    pub id: String,
    /// What it answers, shown by `wt watch check`.
    pub description: String,
    /// Required. Argv, run in the main clone with no shell. `{{arg}}`,
    /// `{{slug}}`, `{{branch}}` and `{{main_clone}}` are replaced inside each
    /// argument but the first. Exit 0 holds, exit 1 does not yet, anything else
    /// is an error; the watch keeps waiting.
    pub run: Vec<String>,
    /// Seconds between runs, at least 30; 300 by default.
    pub every_seconds: u64,
    /// Seconds after which a run is stopped, an error; 30 by default.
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

/// `[history]`: skill uses a worktree's history records. Nothing is recorded
/// until skills are named here and Claude Code reports them, through a hook you
/// add to its settings. No other harness reports skill uses.
///
/// ```toml
/// [history]
/// skills = ["fable-review", "check"]
/// stamps = ["fable-review"]
/// ```
///
/// ```json
/// "hooks": {
///   "UserPromptSubmit": [{"hooks": [{"type": "command", "timeout": 30,
///     "command": "wt mark --claude-hook 2>/dev/null || true"}]}],
///   "PreToolUse": [{"matcher": "Skill", "hooks": [{"type": "command", "timeout": 30,
///     "command": "wt mark --claude-hook 2>/dev/null || true"}]}]
/// }
/// ```
///
/// Keep the `|| true`: Claude Code takes exit 2 from a `UserPromptSubmit` hook
/// as refusing the prompt, and a wt that lacks the flag exits 2.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HistoryConfig {
    /// Skill or slash-command names whose use is recorded; `*` is every one.
    /// Case matters. A plugin's `plugin:name` is listed whole or as `name`.
    pub skills: Vec<String>,
    /// Skills that leave a review stamp on the worktree, a star that is hollow
    /// once the branch moves on. The stamp is earned by the first status after
    /// the skill other than `working` or `review`. Recorded without being in
    /// `skills`.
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

/// `[lifecycle]`: what happens when a worktree is created and removed. These
/// commands run unasked, so do not use wt with a configuration you do not trust.
///
/// `destroy_command` is for what a removal cannot see, such as containers a
/// dev server started. Name every kind the tool creates; leftover Docker
/// networks use up its address pool. `DevServerConfig` says how to match them:
///
/// ```toml
/// [lifecycle]
/// destroy_command = """
/// docker ps -aq --filter label=project={{slug}} | xargs -r docker rm -f
/// docker network ls -q --filter label=project={{slug}} | xargs -r docker network rm
/// docker volume ls -q --filter label=project={{slug}} | xargs -r docker volume rm
/// """
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LifecycleConfig {
    /// Files copied from the main clone into a new worktree, those that exist.
    /// `[".env"]` by default.
    pub env_files_to_copy: Vec<String>,
    /// Globs of more files to copy, such as `.agents/**`: relative to the main
    /// clone, without `..`. Files the worktree already has are kept.
    pub copy_globs: Vec<String>,
    /// Installs dependencies in a new worktree, and in the main clone after it
    /// moved, through `$SHELL -lc`. It must not rewrite the lockfile, and it is
    /// logged, so keep secrets out. Unset: chosen from the lockfile, if any.
    pub install_command: Option<String>,
    /// Copy the main clone's `node_modules` into a new worktree (copy-on-write)
    /// before the install, which is then faster on a large workspace. For
    /// detected pnpm installs on macOS only. Off by default: a copy taken while
    /// someone runs an install in the main clone by hand would surface as
    /// failures inside sessions.
    pub seed_from_main_clone: bool,
    /// Run in the checkout through `$SHELL -lc` just before every removal, with
    /// `{{path}}` and `{{slug}}` replaced. It must cope with nothing to clean
    /// up. A failure, or 5 minutes, is a warning and the removal goes on;
    /// nothing runs it again. What must succeed goes in
    /// `[dev_server] stop_command`.
    pub destroy_command: Option<String>,
    /// Remove a landed worktree by itself once cleanup (`c`) would have taken
    /// it for this long without a break, such as `2h`. Whatever holds cleanup,
    /// an agent at work and paused automations hold this too. Unset: nothing
    /// is removed unasked.
    #[serde(with = "delay_text")]
    pub clean_landed_after: Option<wt_core::watch::Delay>,
}

/// A duration as its text (`30m`, `2h`, `1d`) in a table read whole.
mod delay_text {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};
    use wt_core::watch::Delay;

    pub fn serialize<S: Serializer>(value: &Option<Delay>, to: S) -> Result<S::Ok, S::Error> {
        match value {
            Some(delay) => to.serialize_some(&delay.to_string()),
            None => to.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<Option<Delay>, D::Error> {
        let Some(text) = Option::<String>::deserialize(from)? else {
            return Ok(None);
        };
        Delay::parse(text.trim()).map(Some).ok_or_else(|| {
            D::Error::custom(format!(
                "\"{text}\" is not a duration such as \"30m\", \"2h\" or \"1d\" (more than zero, at most a year)"
            ))
        })
    }
}

/// `[tmux]`: the private tmux server that hosts wt's sessions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TmuxConfig {
    /// Its socket name. Default: `wt-<repository id>`, or `wt` when only the
    /// user configuration describes the repository. `$WT_TMUX_SOCKET` wins, so
    /// a wt run inside a session stays on that session's server. Ignored where
    /// `[repos]` shares it.
    pub socket: String,
    /// tmux commands that replace wt's own terminal settings (mouse, clipboard,
    /// keys, status and titles) whole; an empty string removes them. Your
    /// `~/.tmux.conf` is read before them, and wt's colors and board keys are
    /// always added after.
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
    /// Ask a large idle Claude Code conversation to compact while its
    /// session stays open, late in its warm cache
    /// (`wt_core::compact_close::idle_compact`). On by default.
    pub compact_idle: bool,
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
            compact_idle: true,
        }
    }
}

/// Where the activity pane sits (`activity_pane`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityPane {
    /// Under the details, leaving the list the full height.
    #[default]
    Column,
    /// Across the bottom: longer lines, fewer list rows.
    FullWidth,
}

/// `[ui]`: what the board shows.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    /// Process names of terminals, such as `ghostty`, that hide when wt opens a
    /// browser or editor from them. macOS asks for Automation permission; when
    /// refused, nothing hides. Empty by default.
    pub hide_terminal_apps: Vec<String>,
    /// Groups of the `a` menu moved to its end, in this order.
    pub action_groups_last: Vec<String>,
    /// The detail pane's rows, in order: `branch`, `issue`, `dev`, `pr`,
    /// `guide`, `claude`, `git`. One left out is hidden, except that `guide`,
    /// when guides are on, then joins `pr`. Default: all but `guide`. Unknown
    /// names are ignored.
    pub rows: Vec<String>,
    /// Badges the list leaves out: `watch` (what the row owes), `action`,
    /// `dirty`, `rebase` (conflicts too), `deploy` (dev server), `session`,
    /// `review_bot`, `review`, `pr`, `checks`. An unknown name fails the load.
    pub hidden_badges: BTreeSet<String>,
    /// `column` (default) or `full_width`.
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
    /// Always write it.
    Write,
    /// Never write it, and remove a block wt wrote earlier.
    Skip,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ManagerConfig {
    /// Ask the manager to file each worktree made with the board's `n`
    /// while it is still in the Inbox.
    pub organize_new: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UpdateConfig {
    pub startup_check: bool,
}
/// `[service]`, with `enabled` read from `WT_SERVICE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServiceConfig {
    /// Boards connect to this repository's wt service, starting it when
    /// none runs, instead of running the engine in their own process.
    /// Off only for a run with `WT_SERVICE=off`.
    pub enabled: bool,
    /// The service stays up after its last board leaves, so watches and
    /// automations keep running; off, it exits once idle.
    pub keep_running: bool,
    /// While a timed watch or a routine's next run is due within this long,
    /// the process running the engine holds off the machine's idle sleep.
    /// Unset: never.
    pub keep_awake: Option<wt_core::watch::Delay>,
}
/// `[web]`: a page for the person's phone that shows the manager session's
/// conversation and sends it messages. Whoever is signed in there can make
/// an agent run anything on this machine, so it is off until `enabled` is
/// set, and shows nothing to a phone that has not signed in with a code from
/// `wt web pair`. The wt service of the primary repository serves it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct WebConfig {
    /// Serve the page. Default: false.
    pub enabled: bool,
    /// The address to listen on. Default: `0.0.0.0`, so the phone and a
    /// reverse proxy can reach it; `127.0.0.1` keeps it to this machine.
    pub host: std::net::IpAddr,
    /// The port, HTTPS only, with a certificate wt makes for itself.
    /// Default: 8790.
    pub port: u16,
    /// The only addresses that may connect, such as a reverse proxy's.
    /// This machine always may. Default: empty, which is any address.
    pub allow: Vec<std::net::IpAddr>,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: std::net::Ipv4Addr::UNSPECIFIED.into(),
            port: 8790,
            allow: Vec::new(),
        }
    }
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

/// Fully resolved, validated configuration. Optional integrations remain
/// `None` when their section is absent; generic settings always have a value.
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// Selected repository `.wt.toml`, when one was found.
    pub repository_config: Option<PathBuf>,
    /// This repository's name under `[repos]`, when the user configuration
    /// lists its repositories there.
    pub repo_name: Option<String>,
    /// Every repository `[repos]` lists, by name. Empty without `[repos]`.
    pub repos: Vec<RepoEntry>,
    pub repo_id: String,
    pub repo_path: PathBuf,
    pub paths: PathsConfig,
    pub tmux: TmuxConfig,
    pub branch: BranchConfig,
    /// Deploy probes: `[environments.staging]` and `[environments.production]`.
    pub environments: EnvironmentsConfig,
    /// `[[checks]]`: probes a watch can wait on.
    pub checks: Vec<CheckConfig>,
    /// `[verification]`: the provider of post-merge checks, when one is
    /// configured.
    pub verification: Option<VerificationConfig>,
    /// `[history]`: which skill uses a worktree's history records.
    pub history: HistoryConfig,
    pub lifecycle: LifecycleConfig,
    pub issue_tracker: Option<IssueTrackerConfig>,
    pub review_bot: ReviewBotConfig,
    pub dev_server: Option<DevServerConfig>,
    pub harness: HarnessConfig,
    pub diff: DiffConfig,
    pub editor: EditorConfig,
    pub guides: GuidesConfig,
    pub github: GithubConfig,
    pub actions: Vec<ActionDef>,
    pub automations: Vec<AutomationDef>,
    /// Routines a mistake keeps from running; also in `warnings`.
    pub skipped_routines: Vec<SkippedRoutine>,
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
    pub web: WebConfig,
    /// Problems that skip part of the configuration instead of rejecting it,
    /// such as an automation whose trigger this build does not know, or a key
    /// no section reads.
    pub warnings: Vec<String>,
}

/// One repository the user configuration lists under `[repos]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoEntry {
    pub name: String,
    pub main_clone: PathBuf,
    pub worktree_root: PathBuf,
    /// The repository a board opens on, and the one whose manager session
    /// the others report to.
    pub primary: bool,
}

/// Names the repository a child process must load: `WT_REPO`.
pub const REPO_ENV: &str = "WT_REPO";

/// An `on = "schedule"` rule that was not loaded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedRoutine {
    pub id: String,
    pub problem: String,
}

impl Config {
    /// The routines: the rules with `on = "schedule"`.
    pub fn routines(&self) -> impl Iterator<Item = (&AutomationDef, &RoutineDef)> {
        self.automations
            .iter()
            .filter_map(|rule| Some((rule, rule.routine.as_ref()?)))
    }

    /// Whether this is the repository boards open on. True for a
    /// configuration that lists no repositories.
    pub fn is_primary(&self) -> bool {
        self.repos
            .iter()
            .find(|repo| Some(&repo.name) == self.repo_name.as_ref())
            .is_none_or(|repo| repo.primary)
    }

    /// The repository boards open on, when `[repos]` lists any.
    pub fn primary_repo(&self) -> Option<&RepoEntry> {
        self.repos.iter().find(|repo| repo.primary)
    }

    /// The listed repositories other than this one, by name.
    pub fn other_repos(&self) -> impl Iterator<Item = &RepoEntry> {
        self.repos
            .iter()
            .filter(|repo| Some(&repo.name) != self.repo_name.as_ref())
    }

    /// Whether this repository has a cache directory and tmux server of its
    /// own: it has a repository file, or `[repos]` lists it.
    pub fn own_namespace(&self) -> bool {
        self.repository_config.is_some() || self.repo_name.is_some()
    }

    /// The environment that makes a child process load this repository's
    /// configuration whatever its directory. Both are always set, so a
    /// stale value a parent inherited never selects another repository.
    pub fn selectors(&self) -> [(&'static str, String); 2] {
        [
            (
                "WT_REPO_CONFIG",
                self.repository_config
                    .as_ref()
                    .map(|path| path.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            ),
            (REPO_ENV, self.repo_name.clone().unwrap_or_default()),
        ]
    }
}
