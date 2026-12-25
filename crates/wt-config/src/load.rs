//! Loading: which files are read, how they merge, and the checks on the
//! result. The types at the end are the sections users write whose raw form
//! differs from the resolved one; their comments, with those in `schema.rs`,
//! are the configuration reference.
//!
//! The user file is `$WT_CONFIG`, else `$XDG_CONFIG_HOME/wt/config.toml`,
//! else `~/.config/wt/config.toml`. A repository's `.wt.toml`
//! (`crate::discovery` finds it) is merged over it, or the repository's table
//! under `[repos]` is (`crate::repos`), which leaves every `.wt.toml` unread.
//! Either file may hold any key, so neither is needed by itself.
//!
//! A process loads its configuration once, at startup; an edit needs a
//! restart. Every problem is reported in one error. A key nothing reads, and
//! a part only a newer wt understands, is a warning instead (`wt doctor` lists
//! them), so that builds of different ages can share one file.
//!
//! A second, isolated instance over the same or another repository needs a
//! file of its own, chosen with `$WT_CONFIG`, that sets `paths.main_clone`,
//! `paths.worktree_root`, `paths.cache_db` and `tmux.socket`. Set
//! `paths.state_db` too when the repository has a `.wt.toml`, because the
//! state database is then a shared one.

use crate::discovery::{
    absolute, canonical, canonical_repository_config, env, expand_home, merge, path_namespace,
    repository_config, repository_namespace,
};
use crate::error::ConfigError;
use crate::schema::*;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

const DEFAULT_ROWS: &[&str] = &["branch", "issue", "dev", "pr", "claude", "git"];
const BADGE_SLOTS: &[&str] = &[
    "watch",
    "action",
    "dirty",
    "rebase",
    "deploy",
    "session",
    "review_bot",
    "review",
    "pr",
    "checks",
];

#[derive(Clone, Debug)]
pub struct LoadOptions {
    pub cwd: PathBuf,
    pub home: PathBuf,
    pub env: BTreeMap<String, String>,
}

impl Default for LoadOptions {
    fn default() -> Self {
        Self {
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            home: std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default(),
            env: std::env::vars().collect(),
        }
    }
}

impl LoadOptions {
    /// User configuration location without requiring a valid repository config.
    pub fn user_config_path(&self) -> PathBuf {
        user_config_path(self)
    }

    pub fn new(
        cwd: impl Into<PathBuf>,
        home: impl Into<PathBuf>,
        env: BTreeMap<String, String>,
    ) -> Self {
        Self {
            cwd: cwd.into(),
            home: home.into(),
            env,
        }
    }
}

impl Config {
    /// Resolve the user config, repository override, merged schema and defaults.
    pub fn load(options: &LoadOptions) -> Result<Self, ConfigError> {
        let config_path = user_config_path(options);
        // A repository config can supply all required paths and identity.
        // In that case the global config is genuinely optional, including
        // from linked worktrees whose ignored .wt.toml is not inherited.
        let user_raw = if config_path.is_file() {
            read_toml(&config_path)?
        } else {
            toml::Value::Table(Default::default())
        };
        if let Some(listed) = crate::repos::select(&user_raw, options, &config_path)? {
            let merged = listed.merged(&user_raw);
            return Self::from_raw_listed(merged, options, None, config_path, Some(listed));
        }
        let discovered = repository_config(&options.cwd, &options.env);

        // Discovery may have found a worktree copy. Inspect paths from both
        // layers before selecting the owning repository's canonical config.
        let mut preview = user_raw.clone();
        if let Some(path) = discovered.as_ref().filter(|path| path.is_file())
            && let Ok(repo_raw) = read_toml(path)
        {
            merge(&mut preview, &repo_raw);
        }
        let repository = select_repository_config(&preview, discovered, options);

        if repository.is_none() && !config_path.is_file() {
            return Err(ConfigError::Unconfigured {
                user_config: config_path,
            });
        }

        let mut merged = user_raw;
        let mut source_path = config_path;
        if let Some(repository_path) = repository.as_ref() {
            let repo_raw = read_toml(repository_path)?;
            merge(&mut merged, &repo_raw);
            source_path = repository_path.clone();
        }
        Self::from_raw_at(merged, options, repository, source_path)
    }

    /// Build a resolved config from an already parsed, merged TOML value.
    /// Repository discovery still runs so path-derived identity matches `load`.
    pub fn from_raw(raw: toml::Value, options: &LoadOptions) -> Result<Self, ConfigError> {
        let label = options.cwd.join("<config>");
        if let Some(listed) = crate::repos::select(&raw, options, &label)? {
            let merged = listed.merged(&raw);
            return Self::from_raw_listed(merged, options, None, label, Some(listed));
        }
        let repo =
            select_repository_config(&raw, repository_config(&options.cwd, &options.env), options);
        let label = repo.clone().unwrap_or_else(|| options.cwd.join("<config>"));
        Self::from_raw_at(raw, options, repo, label)
    }

    fn from_raw_at(
        raw: toml::Value,
        options: &LoadOptions,
        repository: Option<PathBuf>,
        source_path: PathBuf,
    ) -> Result<Self, ConfigError> {
        Self::from_raw_listed(raw, options, repository, source_path, None)
    }

    /// `listed` is this repository's entry under `[repos]`, with `raw`
    /// already its table merged over the shared settings.
    fn from_raw_listed(
        raw: toml::Value,
        options: &LoadOptions,
        repository: Option<PathBuf>,
        source_path: PathBuf,
        listed: Option<crate::repos::Listed>,
    ) -> Result<Self, ConfigError> {
        let mut errors = Vec::new();
        let mut warnings = Vec::new();
        let root = raw.as_table();
        if root.is_none() {
            errors.push("configuration root must be a table".to_owned());
        }

        let paths_raw: RawPaths = section(&raw, "paths", &mut errors);
        required(&paths_raw.main_clone, "paths.main_clone", &mut errors);
        required(&paths_raw.worktree_root, "paths.worktree_root", &mut errors);
        if repository.is_none()
            && listed.is_none()
            && (paths_raw.main_clone.is_empty() || paths_raw.worktree_root.is_empty())
        {
            errors.push(format!(
                "no .wt.toml was found from {} upward: run `wt init` inside the Git repository wt should manage, or set [paths] in this file",
                options.cwd.display()
            ));
        }
        let main_clone = expand_home(&paths_raw.main_clone, &options.home);
        let worktree_root = expand_home(&paths_raw.worktree_root, &options.home);
        let repository_dir = repository.as_ref().map(|path| {
            let real = canonical(path, &options.cwd);
            real.parent().unwrap_or(Path::new(".")).to_path_buf()
        });
        let config_is_worktree_copy = repository_dir.as_ref().is_some_and(|dir| {
            !worktree_root.as_os_str().is_empty()
                && crate::discovery::is_inside(&worktree_root, dir, &options.cwd)
        });
        let identify_by_main_clone = repository.is_none() || config_is_worktree_copy;
        let repo_path = if identify_by_main_clone {
            if main_clone.exists() {
                canonical(&main_clone, &options.cwd)
            } else {
                main_clone.clone()
            }
        } else {
            repository_dir
                .clone()
                .unwrap_or_else(|| canonical(&main_clone, &options.cwd))
        };
        let repo_id = if identify_by_main_clone {
            path_namespace(&main_clone, &options.home, &options.cwd)
        } else {
            repository_namespace(
                repository.as_ref().expect("repository exists"),
                &options.home,
                &options.cwd,
            )
        };

        // A repository listed under [repos] is identified by its main clone
        // and keeps its own cache directory and tmux server, as one with a
        // repository file does.
        let own_repository_config = !identify_by_main_clone || listed.is_some();
        let default_cache_db = if own_repository_config {
            options
                .home
                .join(".cache/wt")
                .join(&repo_id)
                .join("cache.sqlite")
        } else {
            options.home.join(".cache/wt/cache.sqlite")
        };
        let cache_db = path_value(&paths_raw.cache_db, default_cache_db, &options.home);
        let cache_root = path_parent(&cache_db);
        let default_state_db = if own_repository_config {
            options.home.join(".local/state/wt/wt.sqlite")
        } else {
            cache_root.join("wt.sqlite")
        };
        let state_db = path_value(&paths_raw.state_db, default_state_db, &options.home);
        let log_dir = path_value(&paths_raw.log_dir, cache_root.join("logs"), &options.home);
        let lock_dir = path_value(&paths_raw.lock_dir, cache_root.join("locks"), &options.home);
        let paths = PathsConfig {
            main_clone,
            worktree_root,
            app_log_dir: log_dir.join("app"),
            log_dir,
            lock_dir,
            cache_root,
            cache_db,
            state_db,
            dotfiles: path_value(
                &paths_raw.dotfiles,
                options.home.join(".dotfiles"),
                &options.home,
            ),
            wt_source: paths_raw
                .wt_source
                .as_deref()
                .filter(|value| !value.trim().is_empty())
                .map(|value| expand_home(value, &options.home)),
        };

        let harness_raw: HarnessRaw = section(&raw, "harness", &mut errors);
        let mut hidden = BTreeSet::new();
        for value in harness_raw.hidden {
            match parse_harness(&value) {
                Some(id) => { hidden.insert(id); }
                None if RETIRED_HARNESSES.contains(&value.as_str()) => warnings.push(retired_harness_warning("harness.hidden", &value)),
                None => errors.push(format!("harness.hidden: unknown harness \"{value}\" (expected one of {KNOWN_HARNESSES})")),
            }
        }
        let primary = match harness_raw.primary.as_deref().map(str::trim) {
            None | Some("") => HarnessId::default(),
            Some(value) => match parse_harness(value) {
                Some(id) => id,
                None if RETIRED_HARNESSES.contains(&value) => {
                    warnings.push(retired_harness_warning("harness.primary", value));
                    HarnessId::default()
                }
                None => {
                    errors.push(format!("harness.primary: unknown harness \"{value}\" (expected one of {KNOWN_HARNESSES})"));
                    HarnessId::default()
                }
            },
        };
        if hidden.len() == HarnessId::ALL.len() {
            errors.push("harness.hidden cannot hide every harness".into());
        }
        if hidden.contains(&primary) {
            errors.push(format!(
                "harness.primary {primary:?} cannot also appear in harness.hidden"
            ));
        }
        // A hidden harness is refused: session discovery, pickers and
        // activity polling omit hidden harnesses, so the pinned wt session
        // would run without ever appearing on the board.
        let wt_session = match harness_raw.wt_session.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(value) => match parse_harness(value) {
                Some(id) if hidden.contains(&id) => {
                    errors.push(format!("harness.wt_session \"{value}\" cannot also appear in harness.hidden: hidden harnesses are omitted from session discovery and activity polling"));
                    None
                }
                Some(id) => Some(id),
                None if RETIRED_HARNESSES.contains(&value) => {
                    warnings.push(retired_harness_warning("harness.wt_session", value));
                    None
                }
                None => {
                    errors.push(format!("harness.wt_session: unknown harness \"{value}\" (expected one of {KNOWN_HARNESSES})"));
                    None
                }
            },
        };
        // The helper is executed directly, never through a shell, so its
        // argv must name a program. An empty list is a mistake, not "off".
        let wt_session_claude_token_command = match harness_raw.wt_session_claude_token_command {
            None => None,
            Some(argv) if argv.first().is_none_or(|program| program.trim().is_empty()) => {
                errors.push("harness.wt_session_claude_token_command must be a non-empty argv list whose first entry names the helper program".into());
                None
            }
            Some(argv) if argv.iter().any(|arg| arg.contains('\0')) => {
                errors.push(
                    "harness.wt_session_claude_token_command arguments cannot contain NUL".into(),
                );
                None
            }
            Some(argv) => Some(argv),
        };
        let wt_session_claude_args = harness_raw.wt_session_claude_args;
        if wt_session_claude_args.iter().any(|arg| arg.contains('\0')) {
            errors.push("harness.wt_session_claude_args cannot contain NUL".into());
        }
        // wt owns the session's identity and keeps it interactive; `--bare`
        // would also ignore the selected account's token.
        for arg in &wt_session_claude_args {
            if let Some(flag) = RESERVED_CLAUDE_FLAGS
                .iter()
                .find(|flag| arg == *flag || arg.starts_with(&format!("{flag}=")))
            {
                errors.push(format!("harness.wt_session_claude_args cannot include {flag}: wt sets the session's name and conversation and keeps it interactive"));
            }
        }

        let claude_env = harness_raw.claude_env;
        for (name, value) in &claude_env {
            if let Some(reason) = claude_env_refusal(name, value) {
                errors.push(format!("harness.claude_env.{name}: {reason}"));
            }
        }

        let close_idle_landed_after = harness_raw.close_idle_landed_after.as_deref().and_then(|text| {
            let delay = wt_core::watch::Delay::parse(text.trim());
            if delay.is_none() {
                errors.push(format!("harness.close_idle_landed_after: \"{text}\" is not a duration such as \"30m\", \"2h\" or \"1d\" (more than zero, at most a year)"));
            }
            delay
        });

        let mut branch: BranchConfig = section(&raw, "branch", &mut errors);
        required(&branch.prefix, "branch.prefix", &mut errors);
        if branch.base.is_empty() {
            branch.base = "main".into();
        }
        if branch.id_pattern.is_empty() {
            branch.id_pattern = r"^[a-z]+-(\d+)(?:-|$)".into();
        }
        if regex::Regex::new(&branch.id_pattern).is_err() {
            errors.push("branch.id_pattern: invalid regex".into());
        }
        branch.keep_fresh.retain(|value| !value.trim().is_empty());
        for level in &branch.babysit_ready {
            if !matches!(level.as_str(), "low" | "medium" | "high") {
                errors.push(format!(
                    "branch.babysit_ready: \"{level}\" is not a risk (low, medium, high)"
                ));
            }
        }
        branch.production = branch
            .production
            .take()
            .filter(|value| !value.trim().is_empty());
        if let Some(production) = branch.production.as_ref()
            && production != &branch.base
            && !branch.keep_fresh.contains(production)
        {
            errors.push(format!(
                "branch.production \"{production}\" must be [branch] base or in [branch] keep_fresh"
            ));
        }

        let environments = parse_environments(&raw, &mut errors);
        let verification = parse_verification(&raw, &mut errors);
        let checks = parse_checks(&raw, &mut errors);
        let history = parse_history(&raw, &mut errors);

        let mut lifecycle: LifecycleConfig = section(&raw, "lifecycle", &mut errors);
        lifecycle.install_command = lifecycle.install_command.filter(|value| !value.is_empty());
        lifecycle.destroy_command = lifecycle.destroy_command.filter(|value| !value.is_empty());
        if lifecycle.env_files_to_copy.is_empty()
            && !field_present(&raw, "lifecycle", "env_files_to_copy")
        {
            lifecycle.env_files_to_copy = vec![".env".into()];
        }
        if lifecycle
            .copy_globs
            .iter()
            .any(|value| unsafe_copy_glob(value))
        {
            errors.push(
                "lifecycle.copy_globs entries must be relative paths without '..' segments".into(),
            );
        }

        let issue_tracker_raw =
            optional_section::<RawIssueTracker>(&raw, "issue_tracker", "", &mut errors);
        let issue_tracker = issue_tracker_raw.map(|tracker| {
            let mut tracker = IssueTrackerConfig {
                status_styles: tracker.status_styles,
                status_command: tracker.status_command,
                read_command: tracker.read_command,
                url_template: tracker.url_template,
                prefix: tracker.prefix,
            };
            if tracker.status_command.as_ref().is_some_and(Vec::is_empty) { tracker.status_command = None; }
            if tracker.read_command.as_ref().is_some_and(Vec::is_empty) { tracker.read_command = None; }
            tracker.url_template = tracker.url_template.filter(|value| !value.is_empty());
            tracker.prefix = tracker.prefix.filter(|value| !value.is_empty());
            if let Some(template) = tracker.url_template.as_ref()
                && !template.contains("{id}")
            {
                errors.push("issue_tracker.url_template must contain the {id} placeholder".into());
            }
            if tracker.prefix.as_ref().is_some_and(|value| !regex::Regex::new(r"^[a-z]+$").unwrap().is_match(value)) {
                errors.push("issue_tracker.prefix must be lowercase letters (e.g. \"coz\")".into());
            }
            if let Some(command) = tracker.read_command.as_mut() {
                if command.iter().any(|arg| arg.trim().is_empty() || arg.contains('\0')) {
                    errors.push("issue_tracker.read_command must be an array of nonempty strings (argv, not a shell command)".into());
                } else if !command.is_empty() {
                    if command[0].contains("{id}") || !command.iter().skip(1).any(|arg| arg.contains("{id}")) {
                        errors.push("issue_tracker.read_command must contain {id} in an argument, not the executable".into());
                    }
                    command[0] = expand_home(&command[0], &options.home).to_string_lossy().into_owned();
                }
            }
            if let Some(command) = tracker.status_command.as_mut() {
                if command.iter().any(|arg| arg.trim().is_empty() || arg.contains('\0')) {
                    errors.push("issue_tracker.status_command must be an array of nonempty strings (argv, not a shell command)".into());
                } else if !command.is_empty() {
                    let exact = command.iter().filter(|arg| arg.as_str() == "{ids}").count();
                    if command[0].contains("{ids}") || exact != 1 || command.iter().any(|arg| arg.contains("{ids}") && arg != "{ids}") {
                        errors.push("issue_tracker.status_command must contain exactly one standalone {ids} argument, not the executable".into());
                    }
                    command[0] = expand_home(&command[0], &options.home).to_string_lossy().into_owned();
                }
            }
            let color_pattern = regex::Regex::new(r"^#[0-9a-fA-F]{6}$").unwrap();
            for (label, style) in &tracker.status_styles {
                if label.trim().is_empty() || label.chars().any(|ch| ch.is_control()) || !color_pattern.is_match(&style.color) {
                    errors.push(format!("issue_tracker.status_styles.{label} needs icon (circle|backlog|progress|review|completed|cancelled|blocked) and color (#RRGGBB)"));
                }
            }
            tracker
        });
        let review_bot_raw: RawReviewBot = section(&raw, "review_bot", &mut errors);
        let summary_marker = match review_bot_raw.summary_marker.as_ref() {
            None => Vec::new(),
            Some(toml::Value::String(value)) => {
                if value.is_empty() {
                    Vec::new()
                } else {
                    vec![value.clone()]
                }
            }
            Some(toml::Value::Array(values)) => values
                .iter()
                .filter_map(toml::Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .collect(),
            Some(_) => {
                errors
                    .push("review_bot.summary_marker must be a string or array of strings".into());
                Vec::new()
            }
        };
        let mut review_bot = ReviewBotConfig {
            name: review_bot_raw.name,
            login: review_bot_raw.login,
            check_contexts: review_bot_raw.check_contexts,
            unresolved_via: review_bot_raw.unresolved_via,
            summary_marker,
            pending_marker: review_bot_raw.pending_marker,
            rerun_command: review_bot_raw.rerun_command,
            gate: review_bot_raw.gate,
        };
        if review_bot.unresolved_via == ReviewBotMode::Checklist {
            if !field_present(&raw, "review_bot", "login") {
                review_bot.login.clear();
            }
            if !field_present(&raw, "review_bot", "check_contexts") {
                review_bot.check_contexts.clear();
            }
        }
        if review_bot.name.is_empty() {
            review_bot.name = "CodeRabbit".into();
        }
        if review_bot.login.is_empty() && review_bot.unresolved_via == ReviewBotMode::Threads {
            review_bot.login = "coderabbitai".into();
        }
        if review_bot.check_contexts.is_empty()
            && review_bot.unresolved_via == ReviewBotMode::Threads
            && !field_present(&raw, "review_bot", "check_contexts")
        {
            review_bot.check_contexts = vec!["CodeRabbit".into()];
        }
        if review_bot.unresolved_via == ReviewBotMode::Checklist {
            required(&review_bot.login, "review_bot.login", &mut errors);
            if review_bot.summary_marker.is_empty() {
                errors.push(
                    "review_bot.summary_marker is required when unresolved_via = \"checklist\""
                        .into(),
                );
            }
        }
        if review_bot.gate {
            if review_bot.unresolved_via == ReviewBotMode::Checklist {
                errors.push("review_bot.gate needs unresolved_via = \"threads\"".into());
            } else if review_bot.check_contexts.is_empty() {
                errors.push("review_bot.gate needs the gating check in check_contexts".into());
            }
        }
        if review_bot.login.ends_with("[bot]") {
            review_bot.login.truncate(review_bot.login.len() - 5);
        }

        let dev_server = optional_section::<DevServerConfig>(&raw, "dev_server", "", &mut errors)
            .map(|mut dev| {
                if dev.url.is_empty() {
                    dev.url = "http://localhost:{{port}}/".into();
                }
                dev.stop_command = dev.stop_command.take().filter(|value| !value.is_empty());
                dev.reset_command = dev.reset_command.take().filter(|value| !value.is_empty());
                dev.health_command = dev.health_command.take().filter(|value| !value.is_empty());
                required(&dev.command, "dev_server.command", &mut errors);
                if dev.port_base == 0 {
                    errors.push("dev_server.port_base must be a port number (1-65535)".into());
                }
                if dev.port_range == 0
                    || u32::from(dev.port_base)
                        .checked_add(dev.port_range)
                        .is_none_or(|end| end > 65_536)
                {
                    errors.push("dev_server.port_range must keep the range within 1-65535".into());
                }
                if dev.max_concurrent == Some(0) {
                    errors.push(
                        "dev_server.max_concurrent must be a positive integer (omit it for no cap)"
                            .into(),
                    );
                }
                dev
            });

        let mut diff: DiffConfig = section(&raw, "diff", &mut errors);
        if diff.command.is_empty() {
            diff.command = DiffConfig::default().command;
        }
        let mut editor: EditorConfig = section(&raw, "editor", &mut errors);
        editor.command = editor.command.filter(|value| !value.is_empty());
        let guides: GuidesConfig = section(&raw, "guides", &mut errors);
        let mut tmux: TmuxConfig = section(&raw, "tmux", &mut errors);
        if let Some(socket) =
            env(&options.env, "WT_TMUX_SOCKET").filter(|value| !value.trim().is_empty())
        {
            tmux.socket = socket.trim().to_owned();
        } else if own_repository_config
            && (!field_present(&raw, "tmux", "socket") || tmux.socket.trim().is_empty())
        {
            tmux.socket = format!("wt-{repo_id}");
        } else if tmux.socket.trim().is_empty() {
            tmux.socket = "wt".into();
        }

        let mut ui: UiConfig = section(&raw, "ui", &mut errors);
        if ui.rows.is_empty() && !field_present(&raw, "ui", "rows") {
            ui.rows = DEFAULT_ROWS.iter().map(|s| (*s).to_owned()).collect();
        }
        for badge in &ui.hidden_badges {
            if !BADGE_SLOTS.contains(&badge.as_str()) {
                errors.push(format!(
                    "ui.hidden_badges: unknown badge \"{badge}\" (expected one of {})",
                    BADGE_SLOTS.join(", ")
                ));
            }
        }
        let mut github: GithubConfig = section(&raw, "github", &mut errors);
        if let Some(events) = github.events.as_mut() {
            if events.port == 0 {
                errors.push("github.events.port must be a port number (1-65535)".into());
            }
            if !events.backstop_poll_ms.is_finite() || events.backstop_poll_ms <= 0.0 {
                errors.push("github.events.backstop_poll_ms must be a positive number".into());
            }
            events.secret_file = events
                .secret_file
                .as_deref()
                .filter(|value| !value.is_empty())
                .map(|value| {
                    expand_home(value, &options.home)
                        .to_string_lossy()
                        .into_owned()
                });
            events.secret = events.secret.take().filter(|value| !value.is_empty());
        }

        let actions = parse_actions(&raw, &mut errors);
        let mcp_servers = parse_mcp_servers(&raw, &mut errors);
        let (automations, skipped_routines) = parse_automations(
            &raw,
            &actions,
            &branch,
            &environments,
            &mcp_servers,
            &mut errors,
            &mut warnings,
        );
        warnings.extend(action_warnings(&actions, dev_server.is_some()));
        warnings.extend(retired_key_warnings(&raw));
        warnings.extend(known_keys::unknown_key_warnings(&raw));
        let skills_raw: SkillsSection = section(&raw, "skills", &mut errors);
        let manager_raw: ManagerSection = section(&raw, "manager", &mut errors);
        let update_raw: StartupCheckSection = section(&raw, "update", &mut errors);
        let maintenance_raw: MaintenanceSection = section(&raw, "maintenance", &mut errors);
        let service_raw: ServiceSection = section(&raw, "service", &mut errors);
        let web: WebConfig = section(&raw, "web", &mut errors);
        if web.port == 0 {
            errors.push("web.port must be a port number (1-65535)".into());
        }
        let keep_awake = service_raw.keep_awake.as_deref().and_then(|text| {
            let window = wt_core::watch::Delay::parse(text.trim());
            if window.is_none() {
                errors.push(format!("service.keep_awake: \"{text}\" is not a duration such as \"30m\", \"2h\" or \"1d\" (more than zero, at most a year)"));
            }
            window
        });
        let service_enabled = match env(&options.env, "WT_SERVICE").map(str::trim) {
            None | Some("" | "on") => true,
            Some("off") => false,
            Some(other) => {
                warnings.push(format!(
                    "WT_SERVICE={other:?} is neither on nor off; boards use the wt service"
                ));
                true
            }
        };

        if !errors.is_empty() {
            return Err(ConfigError::invalid(source_path, errors));
        }
        let (repo_name, repos) = match listed {
            Some(listed) => (Some(listed.name), listed.repos),
            None => (None, Vec::new()),
        };
        Ok(Config {
            repository_config: repository,
            repo_name,
            repos,
            repo_id,
            repo_path,
            paths,
            tmux,
            branch,
            environments,
            checks,
            verification,
            history,
            lifecycle,
            issue_tracker,
            review_bot,
            dev_server,
            harness: HarnessConfig {
                primary,
                hidden,
                wt_session,
                wt_session_claude_token_command,
                wt_session_claude_args,
                dotfiles_session_full_permissions: harness_raw.dotfiles_session_full_permissions,
                claude_env,
                close_idle_landed_after,
                restart_idle_on_update: harness_raw.restart_idle_on_update,
                compact_before_close: harness_raw.compact_before_close.unwrap_or(true),
                compact_idle: harness_raw.compact_idle.unwrap_or(true),
            },
            diff,
            editor,
            guides,
            github,
            actions,
            automations,
            skipped_routines,
            mcp_servers,
            ui,
            skills: SkillsConfig {
                startup_check: skills_raw.startup_check,
                auto_update: skills_raw.auto_update,
                claude_instructions: skills_raw.claude_instructions,
            },
            manager: ManagerConfig {
                organize_new: manager_raw.organize_new,
            },
            update: UpdateConfig {
                startup_check: update_raw.startup_check,
            },
            maintenance: MaintenanceConfig {
                enabled: maintenance_raw.enabled,
                state_records: maintenance_raw.state_records,
            },
            service: ServiceConfig {
                enabled: service_enabled,
                keep_running: service_raw.keep_running,
                keep_awake,
            },
            web,
            warnings,
        })
    }
}

/// Prefer the owning repository's config over a copy found inside one of its
/// worktrees, judging by the paths the merged layers declare.
fn select_repository_config(
    preview: &toml::Value,
    discovered: Option<PathBuf>,
    options: &LoadOptions,
) -> Option<PathBuf> {
    let main_clone = table_string(preview, "paths", "main_clone")
        .map(|p| expand_home(&p, &options.home))
        .unwrap_or_default();
    let worktree_root = table_string(preview, "paths", "worktree_root")
        .map(|p| expand_home(&p, &options.home))
        .unwrap_or_default();
    canonical_repository_config(discovered, &main_clone, &worktree_root, &options.cwd)
}

fn user_config_path(options: &LoadOptions) -> PathBuf {
    if let Some(path) = env(&options.env, "WT_CONFIG").filter(|path| !path.is_empty()) {
        return absolute(&expand_home(path, &options.home), &options.cwd);
    }
    let xdg = env(&options.env, "XDG_CONFIG_HOME")
        .filter(|path| !path.is_empty())
        .map(|p| absolute(&expand_home(p, &options.home), &options.cwd))
        .unwrap_or_else(|| options.home.join(".config"));
    xdg.join("wt/config.toml")
}

fn read_toml(path: &Path) -> Result<toml::Value, ConfigError> {
    let text = fs::read_to_string(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            ConfigError::NotFound {
                path: path.to_path_buf(),
            }
        } else {
            ConfigError::Read {
                path: path.to_path_buf(),
                source: error,
            }
        }
    })?;
    toml::from_str(&text).map_err(|error| ConfigError::Parse {
        path: path.to_path_buf(),
        message: error.to_string(),
    })
}

fn section<T: DeserializeOwned + Default>(
    raw: &toml::Value,
    name: &str,
    errors: &mut Vec<String>,
) -> T {
    match raw.as_table().and_then(|table| table.get(name)) {
        None => T::default(),
        Some(value) if value.is_table() => match value.clone().try_into() {
            Ok(parsed) => parsed,
            Err(error) => {
                errors.push(format!("{name}: {error}"));
                T::default()
            }
        },
        Some(_) => {
            errors.push(format!("{name} must be a table"));
            T::default()
        }
    }
}

fn optional_section<T: DeserializeOwned>(
    raw: &toml::Value,
    parent: &str,
    child: &str,
    errors: &mut Vec<String>,
) -> Option<T> {
    let table = raw.as_table()?;
    let value = table.get(parent)?;
    let value = if child.is_empty() {
        value
    } else {
        let Some(nested) = value.as_table() else {
            errors.push(format!("{parent} must be a table"));
            return None;
        };
        nested.get(child)?
    };
    if !value.is_table() {
        errors.push(format!(
            "{parent}{dot}{child} must be a table",
            dot = if child.is_empty() { "" } else { "." }
        ));
        return None;
    }
    match value.clone().try_into() {
        Ok(parsed) => Some(parsed),
        Err(error) => {
            errors.push(format!(
                "{parent}{dot}{child}: {error}",
                dot = if child.is_empty() { "" } else { "." }
            ));
            None
        }
    }
}

fn field_present(raw: &toml::Value, section: &str, field: &str) -> bool {
    raw.get(section)
        .and_then(toml::Value::as_table)
        .is_some_and(|table| table.contains_key(field))
}
fn table_string(raw: &toml::Value, section: &str, field: &str) -> Option<String> {
    raw.get(section)?.get(field)?.as_str().map(str::to_owned)
}
fn required(value: &str, label: &str, errors: &mut Vec<String>) {
    if value.is_empty() {
        errors.push(format!("{label} is required"));
    }
}
fn path_value(value: &Option<String>, default: PathBuf, home: &Path) -> PathBuf {
    value
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(|value| expand_home(value, home))
        .unwrap_or(default)
}
fn path_parent(path: &Path) -> PathBuf {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .to_path_buf()
}
fn parse_harness(value: &str) -> Option<HarnessId> {
    HarnessId::ALL.into_iter().find(|id| id.as_str() == value)
}
const KNOWN_HARNESSES: &str = "claude, opencode";
/// Harnesses wt once supported. A configuration naming one still loads, the
/// way a retired key does, so an upgrade does not stop wt from starting.
const RETIRED_HARNESSES: [&str; 2] = ["codex", "pi"];
fn retired_harness_warning(key: &str, value: &str) -> String {
    format!(
        "{key}: \"{value}\" is ignored: wt no longer supports that harness; delete it from the configuration"
    )
}
fn unsafe_copy_glob(value: &str) -> bool {
    value.starts_with('/')
        || value.split(['/', '\\']).any(|component| component == "..")
        || (value.as_bytes().get(1) == Some(&b':')
            && value
                .as_bytes()
                .get(2)
                .is_some_and(|b| *b == b'/' || *b == b'\\'))
}

fn parse_actions(raw: &toml::Value, errors: &mut Vec<String>) -> Vec<ActionDef> {
    let Some(value) = raw.get("actions") else {
        return default_actions();
    };
    let Some(entries) = value.as_array() else {
        errors.push("actions must be a TOML array of [[actions]] tables".into());
        return Vec::new();
    };
    let mut result = Vec::new();
    let mut ids = BTreeSet::new();
    let key_re = regex::Regex::new(r"^[a-z0-9]$").expect("literal regex");
    for (index, value) in entries.iter().enumerate() {
        let tag = format!("actions[{index}]");
        if !value.is_table() {
            errors.push(format!("{tag} must be a table"));
            continue;
        }
        let parsed: RawAction = match value.clone().try_into() {
            Ok(action) => action,
            Err(error) => {
                errors.push(format!("{tag}: {error}"));
                continue;
            }
        };
        let has_prompt = parsed
            .prompt
            .as_ref()
            .is_some_and(|value| !value.is_empty());
        let has_shell = parsed.shell.as_ref().is_some_and(|value| !value.is_empty());
        if parsed.id.is_empty() {
            errors.push(format!("{tag}.id is required"));
        }
        if parsed.name.is_empty() {
            errors.push(format!("{tag}.name is required"));
        }
        if parsed.id.is_empty() || parsed.name.is_empty() {
            continue;
        }
        if !ids.insert(parsed.id.clone()) {
            errors.push(format!("{tag}.id \"{}\" is duplicated", parsed.id));
            continue;
        }
        if parsed.prompt.is_some() && !has_prompt {
            errors.push(format!("{tag}.prompt must be a non-empty string"));
            continue;
        }
        if parsed.shell.is_some() && !has_shell {
            errors.push(format!("{tag}.shell must be a non-empty string"));
            continue;
        }
        if has_prompt == has_shell {
            errors.push(if has_prompt {
                format!("{tag} must set exactly one of \"prompt\" or \"shell\", not both")
            } else {
                format!("{tag} must set one of \"prompt\" or \"shell\"")
            });
            continue;
        }
        if parsed.key.as_ref().is_some_and(|key| !key_re.is_match(key)) {
            errors.push(format!(
                "{tag}.key must be a single lowercase letter or digit (a-z, 0-9)"
            ));
            continue;
        }
        if parsed.group.as_ref().is_some_and(|group| group.is_empty()) {
            errors.push(format!("{tag}.group must be a non-empty string"));
            continue;
        }
        if parsed.issue_status.as_ref().is_some_and(|status| {
            !has_shell || status.trim().is_empty() || status.chars().any(|ch| ch.is_control())
        }) {
            errors.push(format!(
                "{tag}.issue_status must be a nonempty single-line string on a shell action"
            ));
            continue;
        }
        if parsed.issue_status.is_some()
            && !parsed
                .affects
                .as_ref()
                .is_some_and(|tags| tags.contains(&EffectTag::Issue))
        {
            errors.push(format!("{tag}.issue_status requires affects = [\"issue\"]"));
            continue;
        }
        if !has_prompt && value.get("target").is_some() {
            errors.push(format!(
                "{tag}.target is only valid on a claude (prompt) action"
            ));
            continue;
        }
        if has_prompt && parsed.retry_on_failure.is_some() {
            errors.push(format!(
                "{tag}.retry_on_failure is only valid on a shell action: a prompt may have acted before it failed"
            ));
            continue;
        }
        if parsed
            .label_extract
            .as_ref()
            .is_some_and(|pattern| regex::Regex::new(pattern).is_err())
        {
            errors.push(format!("{tag}.label_extract: invalid regex"));
            continue;
        }
        let mut action = ActionDef {
            kind: if has_prompt {
                ActionKind::Claude
            } else {
                ActionKind::Shell
            },
            id: parsed.id,
            name: parsed.name,
            prompt: parsed.prompt,
            shell: parsed.shell,
            target: parsed.target.unwrap_or_default(),
            affects: parsed.affects,
            requires: parsed.requires.unwrap_or_default(),
            issue_status: parsed.issue_status,
            key: parsed.key,
            group: parsed.group,
            external: parsed.external.unwrap_or(false),
            retry_on_failure: parsed.retry_on_failure.unwrap_or(false),
            arg_prompt: parsed
                .arg_prompt
                .filter(|value| !value.is_empty())
                .map(|label| ActionArgPrompt { label }),
            label_extract: parsed.label_extract.filter(|value| !value.is_empty()),
        };
        if action.affects.is_none() {
            action.affects = Some(if has_prompt {
                vec![EffectTag::Git, EffectTag::Github]
            } else {
                Vec::new()
            });
        }
        let mut effects = BTreeSet::new();
        action
            .affects
            .as_mut()
            .unwrap()
            .retain(|tag| effects.insert(*tag));
        let mut requirements = BTreeSet::new();
        action.requires.retain(|tag| requirements.insert(*tag));
        result.push(action);
    }
    result
}

fn default_actions() -> Vec<ActionDef> {
    vec![
        ActionDef { id: "rebase-main".into(), name: "Rebase on base".into(),
            prompt: Some("Run `wt restack` from this worktree to bring this branch up to date with {{base_branch}}. If it stops on a conflict, resolve it as the {{skill_prefix}}restack skill says, including how to push.".into()),
            affects: Some(vec![EffectTag::Git, EffectTag::Github]), ..ActionDef::default() },
        ActionDef { id: "address-review".into(), name: "Address PR review".into(),
            prompt: Some("Check the requested changes from the review on the PR for this branch and address them. Push the changes, then reply on each review thread saying what you did or why you declined, and resolve it. When done, request a re-review from the original reviewers.".into()),
            target: ActionTarget::Session, affects: Some(vec![EffectTag::Git, EffectTag::Github]),
            requires: vec![RequireTag::PrReady], ..ActionDef::default() },
    ]
}

fn parse_mcp_servers(
    raw: &toml::Value,
    errors: &mut Vec<String>,
) -> BTreeMap<String, McpServerConfig> {
    let Some(value) = raw.get("mcp_servers") else {
        return BTreeMap::new();
    };
    let Some(table) = value.as_table() else {
        errors.push("mcp_servers must be a table of [mcp_servers.<name>] tables".into());
        return BTreeMap::new();
    };
    let mut servers = BTreeMap::new();
    for (name, value) in table {
        let tag = format!("mcp_servers.{name}");
        let server: McpServerConfig = match value.clone().try_into() {
            Ok(server) => server,
            Err(error) => {
                errors.push(format!("{tag}: {error}"));
                continue;
            }
        };
        let authority = server
            .url
            .split_once("://")
            .map(|(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or_default())
            .unwrap_or_default();
        let host = authority
            .rsplit_once(':')
            .filter(|(_, port)| port.chars().all(|c| c.is_ascii_digit()))
            .map_or(authority, |(host, _)| host);
        let local = server.url.starts_with("http://")
            && ["localhost", "127.0.0.1", "[::1]"].contains(&host);
        if authority.is_empty() || authority.contains('@') {
            errors.push(format!("{tag}.url must name a host and no credentials"));
            continue;
        }
        if !server.url.starts_with("https://") && !local {
            errors.push(format!(
                "{tag}.url must be an https:// URL (plain http only for localhost)"
            ));
            continue;
        }
        if let Some(command) = &server.token_command
            && (command.is_empty()
                || command[0].is_empty()
                || command.iter().any(|arg| arg.contains('\0')))
        {
            errors.push(format!("{tag}.token_command must be a non-empty argv list whose first entry names the helper program"));
            continue;
        }
        if !(1..=McpServerConfig::MAX_STREAMS).contains(&server.max_streams) {
            errors.push(format!(
                "{tag}.max_streams must be from 1 to {}",
                McpServerConfig::MAX_STREAMS
            ));
            continue;
        }
        servers.insert(name.clone(), server);
    }
    servers
}

/// `[environments.<stage>]` deploy probes. Stages are the two an owed check
/// can name, so any other table could never be consulted.
fn parse_environments(raw: &toml::Value, errors: &mut Vec<String>) -> EnvironmentsConfig {
    let mut environments = EnvironmentsConfig::default();
    let Some(value) = raw.get("environments") else {
        return environments;
    };
    let Some(table) = value.as_table() else {
        errors.push(
            "environments must be a table of [environments.staging] and [environments.production]"
                .into(),
        );
        return environments;
    };
    for (name, value) in table {
        let tag = format!("environments.{name}");
        let Some(stage) = wt_core::VerifyStage::parse(name).filter(|stage| stage.as_str() == name)
        else {
            errors.push(format!(
                "{tag}: unknown stage (expected one of staging, production)"
            ));
            continue;
        };
        if !value.is_table() {
            errors.push(format!("{tag} must be a table"));
            continue;
        }
        let probe: EnvironmentConfig = match value.clone().try_into() {
            Ok(probe) => probe,
            Err(error) => {
                errors.push(format!("{tag}: {error}"));
                continue;
            }
        };
        if probe.deployed.is_empty() || probe.deployed.iter().any(|arg| arg.trim().is_empty()) {
            errors.push(format!("{tag}.deployed must be an array of nonempty strings (argv, not a shell command) that prints the deployed commit SHA"));
            continue;
        }
        if probe.deployed[0].contains("{{") {
            errors.push(format!(
                "{tag}.deployed[0] is the program to run and cannot be a template"
            ));
            continue;
        }
        if probe.every_seconds < EnvironmentConfig::MIN_EVERY_SECONDS {
            errors.push(format!(
                "{tag}.every_seconds must be at least {}",
                EnvironmentConfig::MIN_EVERY_SECONDS
            ));
            continue;
        }
        if probe.timeout_seconds == 0 {
            errors.push(format!("{tag}.timeout_seconds must be a positive integer"));
            continue;
        }
        match stage {
            wt_core::VerifyStage::Staging => environments.staging = Some(probe),
            wt_core::VerifyStage::Production => environments.production = Some(probe),
        }
    }
    environments
}

/// `[verification]`: the provider of post-merge checks.
fn parse_verification(raw: &toml::Value, errors: &mut Vec<String>) -> Option<VerificationConfig> {
    let value = raw.get("verification")?;
    if !value.is_table() {
        errors.push("verification must be a table".into());
        return None;
    }
    let provider: VerificationConfig = match value.clone().try_into() {
        Ok(provider) => provider,
        Err(error) => {
            errors.push(format!("verification: {error}"));
            return None;
        }
    };
    let name = provider.name.trim();
    if name.is_empty()
        || name.chars().count() > VerificationConfig::MAX_NAME_CHARS
        || name.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        errors.push(format!(
            "verification.name must be one word of at most {} characters: the provider's name, shown beside its checks",
            VerificationConfig::MAX_NAME_CHARS
        ));
        return None;
    }
    if provider.run.is_empty() || provider.run.iter().any(|arg| arg.trim().is_empty()) {
        errors.push("verification.run must be an array of nonempty strings (argv, not a shell command) that prints the checks of the pull requests it is given".into());
        return None;
    }
    if provider.run[0].contains("{{") {
        errors.push("verification.run[0] is the program to run and cannot be a template".into());
        return None;
    }
    if provider.every_seconds < VerificationConfig::MIN_EVERY_SECONDS {
        errors.push(format!(
            "verification.every_seconds must be at least {}",
            VerificationConfig::MIN_EVERY_SECONDS
        ));
        return None;
    }
    if provider.timeout_seconds == 0 {
        errors.push("verification.timeout_seconds must be a positive integer".into());
        return None;
    }
    if let Some(line) = &provider.description_line
        && (!line.contains("{{headline}}") || line.contains('\n'))
    {
        errors.push("verification.description_line must be one line with {{headline}} where the check's first line goes".into());
        return None;
    }
    if let Some(page) = &provider.page_url
        && (!(page.starts_with("https://") || page.starts_with("http://"))
            || !page.contains("{{pr}}")
            || page.chars().any(|c| c.is_control() || c.is_whitespace()))
    {
        errors.push("verification.page_url must be an http or https address with {{pr}} where the pull request's number goes".into());
        return None;
    }
    Some(VerificationConfig {
        name: name.to_owned(),
        ..provider
    })
}

/// `[[checks]]`: probes a watch names as `check:<id>`. The id is part of a
/// condition's text, so it cannot hold the characters that delimit one.
fn parse_checks(raw: &toml::Value, errors: &mut Vec<String>) -> Vec<CheckConfig> {
    let Some(value) = raw.get("checks") else {
        return Vec::new();
    };
    let Some(entries) = value.as_array() else {
        errors.push("checks must be an array of [[checks]] tables".into());
        return Vec::new();
    };
    let mut checks: Vec<CheckConfig> = Vec::new();
    for (index, value) in entries.iter().enumerate() {
        let tag = format!("checks[{index}]");
        if !value.is_table() {
            errors.push(format!("{tag} must be a table"));
            continue;
        }
        let check: CheckConfig = match value.clone().try_into() {
            Ok(check) => check,
            Err(error) => {
                errors.push(format!("{tag}: {error}"));
                continue;
            }
        };
        if check.id.is_empty()
            || !check
                .id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
        {
            errors.push(format!("{tag}.id is required and may hold only letters, digits, '-', '_' and '.' (it is written as check:<id>)"));
            continue;
        }
        if checks.iter().any(|other| other.id == check.id) {
            errors.push(format!("{tag}.id \"{}\" is duplicated", check.id));
            continue;
        }
        if check.run.is_empty() || check.run.iter().any(|arg| arg.trim().is_empty()) {
            errors.push(format!("{tag}.run must be an array of nonempty strings (argv, not a shell command) that exits 0 when the check holds and 1 when it does not yet"));
            continue;
        }
        // The argument comes from whoever sets the watch; it may fill an
        // argument, never choose the program.
        if check.run[0].contains("{{") {
            errors.push(format!("{tag}.run[0] is the program to run and cannot be a template such as {{{{arg}}}}; pass the value as a later argument"));
            continue;
        }
        if check.every_seconds < CheckConfig::MIN_EVERY_SECONDS {
            errors.push(format!(
                "{tag}.every_seconds must be at least {}",
                CheckConfig::MIN_EVERY_SECONDS
            ));
            continue;
        }
        if check.timeout_seconds == 0 {
            errors.push(format!("{tag}.timeout_seconds must be a positive integer"));
            continue;
        }
        checks.push(check);
    }
    checks
}

fn parse_history(raw: &toml::Value, errors: &mut Vec<String>) -> HistoryConfig {
    let Some(value) = raw.get("history") else {
        return HistoryConfig::default();
    };
    if !value.is_table() {
        errors.push("history must be a table".into());
        return HistoryConfig::default();
    }
    let mut history: HistoryConfig = match value.clone().try_into() {
        Ok(history) => history,
        Err(error) => {
            errors.push(format!("history: {error}"));
            return HistoryConfig::default();
        }
    };
    for name in history.skills.iter_mut().chain(&mut history.stamps) {
        if let Some(bare) = name.strip_prefix('/') {
            *name = bare.to_owned();
        }
    }
    // A stamp's name is drawn on the board, so it is held to what a skill
    // name can be.
    if history.stamps.iter().any(|name| {
        name.is_empty()
            || name.len() > 64
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '.' | '-'))
    }) {
        errors.push("history.stamps must be an array of skill or slash-command names (letters, digits, '_', ':', '.', '-')".into());
        return HistoryConfig::default();
    }
    if history
        .skills
        .iter()
        .any(|name| name.is_empty() || name.contains(char::is_whitespace))
    {
        errors.push("history.skills must be an array of skill or slash-command names with no whitespace (\"*\" records every one)".into());
        return HistoryConfig::default();
    }
    history
}

/// The letters a palette keeps for its own rows, with what each does.
/// Movement, quit and the custom prompt are every palette's.
const PALETTE_KEYS: &[(char, &str)] = &[
    ('c', "the custom prompt"),
    ('j', "moving down"),
    ('k', "moving up"),
    ('q', "closing the palette"),
];
/// The row palette's own rows.
const ROW_KEYS: &[(char, &str)] = &[
    ('a', "its opening key, which confirms"),
    ('m', "merge when ready"),
    ('l', "the dev server log"),
    ('u', "the built-in status update"),
    ('g', "the built-in continue"),
];
/// The row palette's dev-server rows, listed when `[dev_server]` is set.
const DEV_SERVER_KEYS: &[(char, &str)] = &[
    ('d', "starting the dev server"),
    ('s', "stopping the dev server"),
];
/// The manager palette's built-in rows.
const MANAGER_KEYS: &[(char, &str)] = &[
    ('d', "the fleet digest"),
    ('t', "triage"),
    ('o', "the merge order"),
    ('n', "nudging workers"),
    ('a', "the status audit"),
    ('s', "starting the next todo"),
    ('r', "asking about the row"),
    ('m', "compacting the manager"),
];

/// What a palette that lists `action` keeps `key` for, when it does. Every
/// action but a slot's is listed on the row palette (`a`); a prompt for the
/// manager is listed on the manager palette (`M`) too.
pub fn reserved_action_key(
    action: &ActionDef,
    key: char,
    dev_server: bool,
) -> Option<(&'static str, &'static str)> {
    if action.target == ActionTarget::Slot {
        return None;
    }
    let find = |keys: &'static [(char, &'static str)]| {
        keys.iter()
            .find(|(reserved, _)| *reserved == key)
            .map(|(_, what)| *what)
    };
    let row = find(PALETTE_KEYS)
        .or_else(|| find(ROW_KEYS))
        .or_else(|| dev_server.then(|| find(DEV_SERVER_KEYS)).flatten())
        .map(|what| ("a", what));
    let manager = (action.kind == ActionKind::Claude && action.target == ActionTarget::Manager)
        .then(|| find(MANAGER_KEYS))
        .flatten()
        .map(|what| ("M", what));
    row.or(manager)
}

/// Keys that used to change behaviour and are now ignored. A configuration
/// that relied on one changes meaning, so its warning says the feature was
/// removed rather than that the key is unknown.
const RETIRED_KEYS: [(&str, &str); 17] = [
    ("remote", ""),
    ("remotes", ""),
    ("managed", ""),
    ("instance", ""),
    ("issue_tracker", "linear"),
    ("deploy", "sst"),
    ("stage", ""),
    ("github", "default_reviewer"),
    ("github", "pr_target"),
    ("github", "ignored_review_repositories"),
    ("ui", "owed_sections"),
    ("ui", "sort"),
    ("manager", "wt_feedback"),
    ("service", "enabled"),
    ("resources", ""),
    ("backend", ""),
    ("notify", ""),
];

fn retired_key_set(raw: &toml::Value, section: &str, field: &str) -> bool {
    raw.get(section)
        .is_some_and(|value| field.is_empty() || value.get(field).is_some())
}

fn retired_key_warnings(raw: &toml::Value) -> Vec<String> {
    RETIRED_KEYS
        .iter()
        .filter(|(section, field)| retired_key_set(raw, section, field))
        .map(|(section, field)| {
            let key = if field.is_empty() {
                format!("[{section}]")
            } else {
                format!("{section}.{field}")
            };
            format!("{key} is ignored: the feature it configured was removed; delete it from the configuration")
        })
        .collect()
}

/// An action no menu lists, and a configured `key` the palettes cannot give
/// its action: wt keeps the letter for a row of its own, or an earlier action already has it. The
/// palette then lists the action under another letter, which the person
/// who wrote the key must be told rather than find out.
fn action_warnings(actions: &[ActionDef], dev_server: bool) -> Vec<String> {
    let mut warnings = Vec::new();
    let mut taken = BTreeMap::<char, &str>::new();
    for (index, action) in actions.iter().enumerate() {
        let id = &action.id;
        if action.target == ActionTarget::Slot {
            warnings.push(format!(
                "actions[{index}] (\"{id}\"): target = \"slot\" is for wt's own menus, so no menu lists this action. Use headless, session or manager."
            ));
            continue;
        }
        let Some(key) = action.key.as_deref().and_then(|key| key.chars().next()) else {
            continue;
        };
        if let Some((palette, what)) = reserved_action_key(action, key, dev_server) {
            warnings.push(format!(
                "actions[{index}] (\"{id}\"): key = \"{key}\" is not used. The `{palette}` palette keeps {key} for {what}, so the action is listed under another letter. Choose a free key."
            ));
        } else if let Some(earlier) = taken.get(&key) {
            warnings.push(format!(
                "actions[{index}] (\"{id}\"): key = \"{key}\" is not used. \"{earlier}\" already has it, so the action is listed under another letter. Choose a free key."
            ));
        } else {
            taken.insert(key, id);
        }
    }
    warnings
}

fn parse_automations(
    raw: &toml::Value,
    actions: &[ActionDef],
    branch: &BranchConfig,
    environments: &EnvironmentsConfig,
    mcp_servers: &BTreeMap<String, McpServerConfig>,
    errors: &mut Vec<String>,
    warnings: &mut Vec<String>,
) -> (Vec<AutomationDef>, Vec<SkippedRoutine>) {
    let Some(value) = raw.get("automations") else {
        return Default::default();
    };
    let Some(entries) = value.as_array() else {
        errors.push("automations must be a TOML array of [[automations]] tables".into());
        return Default::default();
    };
    let action_ids: BTreeSet<&str> = actions.iter().map(|action| action.id.as_str()).collect();
    // A wt older than 0.2.55 refuses the whole config for a builtin it does
    // not know on a trigger it does, and sessions keep the wt that started
    // them: while such sessions may be running, a new builtin needs a
    // trigger that is new with it, as builtin:pr-verified-note has.
    let builtins = [
        "builtin:restack",
        "builtin:clean",
        "builtin:notify",
        "builtin:close-issue",
        "builtin:delete-branch",
        "builtin:pr-verified-note",
        "builtin:pr-comments",
    ];
    let mut result: Vec<AutomationDef> = Vec::new();
    let mut skipped = Vec::new();
    let mut ids = BTreeSet::new();
    for (index, value) in entries.iter().enumerate() {
        let tag = format!("automations[{index}]");
        if !value.is_table() {
            errors.push(format!("{tag} must be a table"));
            continue;
        }
        // An older wt sharing this config (a session pinned to the build that
        // started it) must keep working when a newer one adds a trigger, so an
        // unknown trigger skips its rule instead of failing every command. It
        // is checked before the rule's other fields, which may use values only
        // that newer wt understands.
        let raw_on = value
            .get("on")
            .and_then(toml::Value::as_str)
            .unwrap_or_default();
        if raw_on == WATCH_TRIGGER {
            errors.push(format!("{tag}.on \"{WATCH_TRIGGER}\" is wt's own trigger for watches and cannot be configured: set one with `wt wake` or `wt status --blocked-on ... --until`"));
            continue;
        }
        if unknown_trigger(raw_on) {
            let id = value
                .get("id")
                .and_then(toml::Value::as_str)
                .unwrap_or_default();
            warnings.push(format!("{tag} (\"{id}\") is skipped: this wt does not know the trigger on = \"{raw_on}\". Known triggers: {KNOWN_TRIGGERS}. A newer wt may support it; a misspelling never fires."));
            continue;
        }
        // The same for a builtin a newer wt added to a trigger this one
        // knows.
        let raw_run = value
            .get("run")
            .and_then(toml::Value::as_str)
            .unwrap_or_default();
        if raw_run.starts_with("builtin:")
            && !builtins.contains(&raw_run)
            && !OWN_RUNS.contains(&raw_run)
        {
            let id = value
                .get("id")
                .and_then(toml::Value::as_str)
                .unwrap_or_default();
            warnings.push(format!("{tag} (\"{id}\") is skipped: this wt does not know run = \"{raw_run}\". Known builtins: {}. If a newer wt added it, update wt or restart this session; otherwise fix the name.", builtins.join(", ")));
            continue;
        }
        // A routine stands alone, so a mistake in one costs that routine and
        // not every wt command in the repository.
        if raw_on == SCHEDULE_TRIGGER {
            match parse_routine(value, &ids) {
                Ok(rule) => {
                    ids.insert(rule.id.clone());
                    result.push(rule);
                }
                Err(problem) => {
                    let id = value
                        .get("id")
                        .and_then(toml::Value::as_str)
                        .unwrap_or_default();
                    warnings.push(format!(
                        "{tag} (\"{id}\") is skipped, so this routine does not run: {problem}"
                    ));
                    let id = if id.is_empty() { tag.as_str() } else { id };
                    skipped.push(SkippedRoutine {
                        id: id.to_owned(),
                        problem,
                    });
                }
            }
            continue;
        }
        let input: RawAutomation = match value.clone().try_into() {
            Ok(input) => input,
            Err(error) => {
                errors.push(format!("{tag}: {error}"));
                continue;
            }
        };
        if let Some(key) = input.routine_key() {
            warnings.push(format!(
                "{tag}: {key} only applies to on = \"schedule\" (got \"{raw_on}\")"
            ));
        }
        if input.id.is_empty() {
            errors.push(format!("{tag}.id is required"));
            continue;
        }
        if RESERVED_AUTOMATION_IDS.contains(&input.id.as_str()) {
            errors.push(format!("{tag}.id \"{}\" is reserved for a rule wt runs itself (watches, due checks and filing new worktrees): choose another id", input.id));
            continue;
        }
        if !ids.insert(input.id.clone()) {
            errors.push(format!("{tag}.id \"{}\" is duplicated", input.id));
            continue;
        }
        if input.on.is_empty() {
            errors.push(format!("{tag}.on is required"));
            continue;
        }
        let Some(on) = parse_trigger(&input.on) else {
            errors.push(format!("{tag}.on must be one of: {KNOWN_TRIGGERS}"));
            continue;
        };
        if input.run.is_empty() {
            errors.push(format!("{tag}.run is required"));
            continue;
        }
        if !action_ids.contains(input.run.as_str()) && !builtins.contains(&input.run.as_str()) {
            errors.push(format!(
                "{tag}.run \"{}\" is neither an [[actions]] id nor one of: {}",
                input.run,
                builtins.join(", ")
            ));
            continue;
        }
        if input.run == "builtin:restack" && on != AutomationTrigger::StackParentMerged {
            errors.push(format!(
                "{tag}: run \"builtin:restack\" requires on = \"stack.parent_merged\""
            ));
            continue;
        }
        if input.run == "builtin:clean" && on == AutomationTrigger::StackParentMerged {
            errors.push(format!("{tag}: run \"builtin:clean\" targets one worktree; use \"builtin:restack\" for stack.parent_merged (it cleans merged members first)"));
            continue;
        }
        if input.run == "builtin:close-issue" {
            if on != AutomationTrigger::WtMerged {
                errors.push(format!(
                    "{tag}: run \"builtin:close-issue\" requires on = \"wt.merged\""
                ));
                continue;
            }
            if result.iter().any(|a| a.run == input.run) {
                errors.push(format!(
                    "{tag}: only one builtin:close-issue rule is allowed"
                ));
                continue;
            }
        }
        if input.run == "builtin:delete-branch" {
            if on != AutomationTrigger::WtMerged {
                errors.push(format!(
                    "{tag}: run \"builtin:delete-branch\" requires on = \"wt.merged\""
                ));
                continue;
            }
            if result.iter().any(|a| a.run == input.run) {
                errors.push(format!(
                    "{tag}: only one builtin:delete-branch rule is allowed"
                ));
                continue;
            }
        }
        // Each of these triggers exists for its run, and is new with it: a rule
        // on it is one an older wt skips instead of refusing its whole config.
        let pairs = [
            (
                "builtin:pr-verified-note",
                AutomationTrigger::StatusVerificationRecorded,
            ),
            ("builtin:pr-comments", AutomationTrigger::PrCommented),
        ];
        if let Some((run, trigger)) = pairs
            .into_iter()
            .find(|(run, trigger)| input.run == *run || on == *trigger)
        {
            if input.run != run || on != trigger {
                errors.push(format!(
                    "{tag}: run \"{run}\" and on = \"{}\" go together",
                    trigger_name(trigger)
                ));
                continue;
            }
            if result.iter().any(|a| a.run == run) {
                errors.push(format!("{tag}: only one {run} rule is allowed"));
                continue;
            }
        }
        if input
            .cooldown_minutes
            .is_some_and(|value| !value.is_finite() || value <= 0.0)
        {
            errors.push(format!("{tag}.cooldown_minutes must be a positive number"));
            continue;
        }
        if input
            .after_days
            .is_some_and(|value| !value.is_finite() || value < 0.0)
        {
            errors.push(format!("{tag}.after_days must be a non-negative number"));
            continue;
        }
        if input.after_days.is_some() && on != AutomationTrigger::StatusVerificationOverdue {
            errors.push(format!("{tag}.after_days only applies to on = \"status.verification_overdue\" (got \"{}\")", trigger_name(on)));
            continue;
        }
        if input
            .settle_seconds
            .is_some_and(|value| !value.is_finite() || value < 0.0)
        {
            errors.push(format!(
                "{tag}.settle_seconds must be a non-negative number"
            ));
            continue;
        }
        let branch_name = match input.branch {
            Some(value) if value.trim().is_empty() => {
                errors.push(format!("{tag}.branch must be a non-empty string"));
                continue;
            }
            Some(_) if on != AutomationTrigger::BranchAdvanced => {
                errors.push(format!(
                    "{tag}.branch only applies to on = \"branch.advanced\" (got \"{}\")",
                    trigger_name(on)
                ));
                continue;
            }
            Some(value) => Some(value.trim().to_owned()),
            None if on == AutomationTrigger::BranchAdvanced => {
                errors.push(format!(
                    "{tag}: on = \"branch.advanced\" requires branch = \"<name>\""
                ));
                continue;
            }
            None => None,
        };
        if let Some(name) = branch_name.as_ref()
            && name != &branch.base
            && !branch.keep_fresh.contains(name)
        {
            errors.push(format!("{tag}.branch \"{name}\" is neither [branch] base nor in [branch] keep_fresh — nothing would advance it, so the rule could never fire"));
            continue;
        }
        let stage = match input.stage.as_deref().map(str::trim) {
            Some(_) if on != AutomationTrigger::StageDeployed => {
                errors.push(format!(
                    "{tag}.stage only applies to on = \"stage.deployed\" (got \"{}\")",
                    trigger_name(on)
                ));
                continue;
            }
            Some(value) => match wt_core::VerifyStage::parse(value) {
                Some(stage) => Some(stage),
                None => {
                    errors.push(format!(
                        "{tag}.stage must be \"staging\" or \"production\" (got \"{value}\")"
                    ));
                    continue;
                }
            },
            None if on == AutomationTrigger::StageDeployed => {
                errors.push(format!(
                    "{tag}: on = \"stage.deployed\" requires stage = \"staging\" or \"production\""
                ));
                continue;
            }
            None => None,
        };
        if let Some(stage) = stage
            && environments.get(stage).is_none()
        {
            let name = stage.as_str();
            errors.push(format!("{tag}.stage \"{name}\" has no [environments.{name}] deploy probe, so nothing would report a deploy and the rule could never fire"));
            continue;
        }
        let mcp = on == AutomationTrigger::McpEvent;
        if !mcp && (input.server.is_some() || input.event.is_some() || input.arguments.is_some()) {
            errors.push(format!(
                "{tag}: server, event and arguments only apply to on = \"mcp.event\" (got \"{}\")",
                trigger_name(on)
            ));
            continue;
        }
        let named = format!("{tag} (\"{}\")", input.id);
        if !mcp && (input.require.is_some() || input.exclude.is_some()) {
            errors.push(format!(
                "{named}: where and exclude only apply to on = \"mcp.event\" (got \"{}\")",
                trigger_name(on)
            ));
            continue;
        }
        let filter = parse_mcp_filter(&named, input.require.as_ref(), input.exclude.as_ref());
        let filter = match filter {
            Ok(filter) => filter,
            Err(error) => {
                errors.push(error);
                continue;
            }
        };
        if mcp {
            match input.server.as_deref() {
                None => {
                    errors.push(format!(
                        "{tag}: on = \"mcp.event\" requires server = \"<[mcp_servers] name>\""
                    ));
                    continue;
                }
                Some(name) if !mcp_servers.contains_key(name) => {
                    errors.push(format!(
                        "{tag}.server \"{name}\" is not a [mcp_servers] entry"
                    ));
                    continue;
                }
                Some(_) => {}
            }
            if input
                .event
                .as_deref()
                .is_none_or(|event| event.trim().is_empty())
            {
                errors.push(format!(
                    "{tag}: on = \"mcp.event\" requires event = \"<event name>\""
                ));
                continue;
            }
            // Event payloads are untrusted text; a prompt fences them, a shell
            // command would run them.
            // A headless run approves its own tool calls, and a slot is not
            // the event's audience; only a supervised session or the manager
            // reads people's text.
            let prompt_action = actions.iter().any(|action| {
                action.id == input.run
                    && action.kind == ActionKind::Claude
                    && matches!(action.target, ActionTarget::Session | ActionTarget::Manager)
            });
            if !prompt_action && input.run != "builtin:notify" {
                errors.push(format!("{tag}: on = \"mcp.event\" runs a prompt action with target = \"session\" or \"manager\", or builtin:notify; never a shell, headless or slot action"));
                continue;
            }
        }
        let arguments = match input
            .arguments
            .map(|table| {
                serde_json::to_value(table).map(|value| match value {
                    serde_json::Value::Object(map) => map.into_iter().collect(),
                    _ => BTreeMap::new(),
                })
            })
            .transpose()
        {
            Ok(arguments) => arguments.unwrap_or_default(),
            Err(error) => {
                errors.push(format!("{tag}.arguments: {error}"));
                continue;
            }
        };
        if !mcp && input.follow.is_some() {
            errors.push(format!(
                "{named}: follow only applies to on = \"mcp.event\" (got \"{}\")",
                trigger_name(on)
            ));
            continue;
        }
        let follow = match input
            .follow
            .map(|table| parse_mcp_follow(&named, table, &arguments))
            .transpose()
        {
            Ok(follow) => follow,
            Err(error) => {
                errors.push(error);
                continue;
            }
        };
        result.push(AutomationDef {
            id: input.id,
            on,
            run: input.run,
            busy: input.busy,
            cooldown_minutes: input.cooldown_minutes,
            after_days: input.after_days.unwrap_or(2.0),
            settle_seconds: input
                .settle_seconds
                .unwrap_or_else(|| default_settle(on, environments)),
            branch: branch_name,
            stage,
            server: input.server,
            event: input.event.map(|event| event.trim().to_owned()),
            arguments,
            filter,
            follow,
            routine: None,
        });
    }
    (result, skipped)
}

/// An `on = "schedule"` rule, or what is wrong with it.
fn parse_routine(value: &toml::Value, ids: &BTreeSet<String>) -> Result<AutomationDef, String> {
    const KEYS: [&str; 9] = [
        "id",
        "on",
        "schedule",
        "prompt",
        "model",
        "max_hours",
        "auto_merge",
        "merge_paths",
        "merge_max_lines",
    ];
    if let Some(key) = value
        .as_table()
        .into_iter()
        .flat_map(toml::Table::keys)
        .find(|key| !KEYS.contains(&key.as_str()))
    {
        return Err(format!(
            "{key} does not apply to on = \"schedule\", which takes {}",
            KEYS[2..].join(", ")
        ));
    }
    let input: RawAutomation = value
        .clone()
        .try_into()
        .map_err(|error: toml::de::Error| error.message().to_owned())?;
    let RawAutomation {
        id,
        schedule,
        prompt,
        model,
        max_hours,
        auto_merge,
        merge_paths,
        merge_max_lines,
        ..
    } = input;
    // It names worktrees and branches, and is typed in `wt routines`.
    if id.is_empty()
        || id.len() > 40
        || !id.starts_with(|c: char| c.is_ascii_alphanumeric())
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err("id must be 1 to 40 letters, digits, - or _".into());
    }
    if RESERVED_AUTOMATION_IDS.contains(&id.as_str()) || ids.contains(&id) {
        return Err("another rule already has this id".into());
    }
    let schedule = schedule
        .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
        .ok_or("schedule is required, such as \"0 9 * * mon\"")?;
    wt_core::schedule::Schedule::parse(&schedule)
        .map_err(|problem| format!("schedule {problem}"))?;
    let prompt = prompt
        .map(|prompt| prompt.trim().to_owned())
        .filter(|prompt| !prompt.is_empty())
        .ok_or("prompt is required and must say what each run does")?;
    let model = model
        .map(|name| {
            wt_core::model_family(&name).ok_or_else(|| {
                format!("model \"{name}\" must be a model family name such as sonnet or opus")
            })
        })
        .transpose()?;
    let max_hours = max_hours.unwrap_or(RoutineDef::MAX_HOURS);
    if !(max_hours > 0.0 && max_hours <= 24.0) {
        return Err("max_hours must be more than 0 and at most 24".into());
    }
    if merge_max_lines == Some(0) {
        return Err("merge_max_lines must be at least 1".into());
    }
    let auto_merge = auto_merge.unwrap_or(false);
    if !auto_merge && (merge_paths.is_some() || merge_max_lines.is_some()) {
        return Err("merge_paths and merge_max_lines need auto_merge = true".into());
    }
    let merge_paths = merge_paths.unwrap_or_default();
    for pattern in &merge_paths {
        globset::Glob::new(pattern).map_err(|error| format!("merge_paths: {error}"))?;
    }
    Ok(AutomationDef {
        id,
        on: AutomationTrigger::Schedule,
        run: ROUTINE_RUN.into(),
        settle_seconds: 0.0,
        routine: Some(RoutineDef {
            schedule,
            prompt,
            model,
            max_hours,
            auto_merge,
            merge_paths,
            merge_max_lines: merge_max_lines.unwrap_or(RoutineDef::MERGE_MAX_LINES),
        }),
        ..AutomationDef::default()
    })
}

/// An `mcp.event` rule's `[automations.follow]` table.
fn parse_mcp_follow(
    named: &str,
    table: toml::Value,
    rule_arguments: &BTreeMap<String, serde_json::Value>,
) -> Result<McpFollow, String> {
    #[derive(Default, Deserialize)]
    #[serde(default, deny_unknown_fields)]
    struct Raw {
        link: String,
        keys: BTreeMap<String, toml::Value>,
        arguments: BTreeMap<String, toml::Value>,
        #[serde(rename = "where")]
        require: BTreeMap<String, toml::Value>,
        quiet_days: Option<f64>,
        note: Option<String>,
        label: Option<String>,
    }
    let raw: Raw = table
        .try_into()
        .map_err(|error: toml::de::Error| format!("{named}.follow: {}", error.message()))?;
    let link = raw.link.trim().to_owned();
    if !(link.starts_with("https://") || link.starts_with("http://"))
        || link.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(format!(
            "{named}.follow.link must be the http(s) address the followed links start with"
        ));
    }
    // One string, or a list of them.
    let strings = |key: &str, name: &str, value: toml::Value| -> Result<Vec<String>, String> {
        let items = match value {
            toml::Value::String(one) => vec![one],
            toml::Value::Array(items) => items
                .into_iter()
                .map(|item| match item {
                    toml::Value::String(item) => Some(item),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        if items.is_empty() || items.iter().any(|item| item.trim().is_empty()) {
            return Err(format!(
                "{named}.follow.{key}.{name} must be a string or a list of strings"
            ));
        }
        Ok(items)
    };
    let mut keys = BTreeMap::new();
    for (name, value) in raw.keys {
        keys.insert(name.clone(), strings("keys", &name, value)?);
    }
    let mut arguments = BTreeMap::new();
    for (name, value) in raw.arguments {
        if rule_arguments.get(&name).is_some_and(|own| !own.is_array()) {
            return Err(format!(
                "{named}.follow.arguments.{name} adds to a list, but the rule's arguments.{name} is not one"
            ));
        }
        arguments.insert(name.clone(), strings("arguments", &name, value)?);
    }
    let mut require = BTreeMap::new();
    for (field, value) in raw.require {
        let toml::Value::String(template) = value else {
            return Err(format!("{named}.follow.where.{field} must be a string"));
        };
        if wt_core::follow::template_names(&template).is_empty() {
            return Err(format!(
                "{named}.follow.where.{field} must name a part of the link, as in \"{{{{thread}}}}\""
            ));
        }
        require.insert(field, template);
    }
    if require.is_empty() {
        return Err(format!(
            "{named}.follow.where is required: the field of an event's data that says which followed link it is about"
        ));
    }
    let quiet_days = raw.quiet_days.unwrap_or(McpFollow::QUIET_DAYS);
    if !(quiet_days.is_finite() && quiet_days > 0.0 && quiet_days <= 365.0) {
        return Err(format!(
            "{named}.follow.quiet_days must be more than 0 and at most 365"
        ));
    }
    Ok(McpFollow {
        link,
        keys,
        arguments,
        require,
        quiet_days,
        note: raw
            .note
            .map(|note| note.trim().to_owned())
            .filter(|note| !note.is_empty()),
        label: raw
            .label
            .map(|label| label.trim().to_owned())
            .filter(|label| !label.is_empty()),
    })
}

/// An `mcp.event` rule's `where` and `exclude` tables. Floats, dates and
/// nested tables are refused: equality on them would not mean what a person
/// reading the rule expects.
fn parse_mcp_filter(
    named: &str,
    require: Option<&toml::Value>,
    exclude: Option<&toml::Value>,
) -> Result<McpEventFilter, String> {
    let table = |key: &str, value: Option<&toml::Value>| {
        let mut fields = BTreeMap::new();
        let Some(value) = value else {
            return Ok(fields);
        };
        let Some(table) = value.as_table() else {
            return Err(format!(
                "{named}.{key} must be a table of data fields, such as {key} = {{ senderId = \"u1\" }}"
            ));
        };
        for (field, value) in table {
            let scalars = match value {
                toml::Value::Array(items) => items.iter().collect::<Vec<_>>(),
                other => vec![other],
            };
            if scalars.is_empty() {
                return Err(format!(
                    "{named}.{key}.{field} is an empty list, which matches nothing"
                ));
            }
            let mut values = Vec::new();
            for scalar in scalars {
                values.push(match scalar {
                    toml::Value::String(text) => serde_json::Value::from(text.clone()),
                    toml::Value::Integer(number) => serde_json::Value::from(*number),
                    toml::Value::Boolean(flag) => serde_json::Value::from(*flag),
                    _ => {
                        return Err(format!(
                            "{named}.{key}.{field} must be a string, integer or boolean, or a list of them; for a nested field write its dotted path as the key, such as \"thread.id\""
                        ));
                    }
                });
            }
            fields.insert(field.clone(), values);
        }
        Ok(fields)
    };
    Ok(McpEventFilter {
        require: table("where", require)?,
        exclude: table("exclude", exclude)?,
    })
}

const KNOWN_TRIGGERS: &str = "pr.checks.failed, review_bot.unresolved, review.changes_requested, pr.conflict, pr.merge_dropped, pr.commented, wt.merged, wt.created, stack.parent_merged, status.working, status.needs_human, status.needs_testing, status.ready, status.verified, status.verification_due, status.verification_overdue, status.verification_recorded, branch.advanced, stage.deployed, mcp.event, schedule";

/// The implicit watch rule's trigger. `parse_trigger` does not know it, so
/// no `[[automations]]` rule can carry it.
const WATCH_TRIGGER: &str = "watch.met";
/// The rule wt itself runs for a met watch.
pub const WATCH_RULE_ID: &str = "wt.watch";
/// The rule wt itself runs to wake a session whose check came due.
pub const CHECK_RULE_ID: &str = "wt.check";
/// The rule wt itself runs to ask the manager to file a worktree made with
/// the board's `n` (`[manager] organize_new`).
pub const ORGANIZE_RULE_ID: &str = "wt.organize";
/// What an `on = "schedule"` rule runs.
pub const ROUTINE_RUN: &str = "builtin:routine";
const SCHEDULE_TRIGGER: &str = "schedule";
/// What wt's own rules run. No newer wt offers these to configuration, so
/// naming one is a mistake and not a rule to skip.
const OWN_RUNS: [&str; 5] = [
    ROUTINE_RUN,
    "builtin:watch",
    "builtin:check",
    "builtin:organize",
    "builtin:provided",
];
/// The rule wt itself runs to wake a session whose checks from the
/// verification provider came due.
pub const PROVIDED_RULE_ID: &str = "wt.provided";
/// Ids configuration cannot use: their fire keys and history belong to
/// wt's own rules.
const RESERVED_AUTOMATION_IDS: [&str; 4] = [
    WATCH_RULE_ID,
    CHECK_RULE_ID,
    ORGANIZE_RULE_ID,
    PROVIDED_RULE_ID,
];

/// An `on` this build does not know, whose rule is skipped whole: its other
/// fields may be ones only a newer wt reads.
fn unknown_trigger(on: &str) -> bool {
    !on.is_empty() && parse_trigger(on).is_none()
}

fn parse_trigger(value: &str) -> Option<AutomationTrigger> {
    Some(match value {
        "pr.checks.failed" => AutomationTrigger::PrChecksFailed,
        "review_bot.unresolved" => AutomationTrigger::ReviewBotUnresolved,
        "review.changes_requested" => AutomationTrigger::ReviewChangesRequested,
        "pr.conflict" => AutomationTrigger::PrConflict,
        "pr.merge_dropped" => AutomationTrigger::PrMergeDropped,
        "pr.commented" => AutomationTrigger::PrCommented,
        "wt.merged" => AutomationTrigger::WtMerged,
        "wt.created" => AutomationTrigger::WtCreated,
        "stack.parent_merged" => AutomationTrigger::StackParentMerged,
        "status.working" => AutomationTrigger::StatusWorking,
        "status.needs_human" => AutomationTrigger::StatusNeedsHuman,
        "status.needs_testing" => AutomationTrigger::StatusNeedsTesting,
        "status.ready" => AutomationTrigger::StatusReady,
        "status.verified" => AutomationTrigger::StatusVerified,
        "status.verification_due" => AutomationTrigger::StatusVerificationDue,
        "status.verification_overdue" => AutomationTrigger::StatusVerificationOverdue,
        "status.verification_recorded" => AutomationTrigger::StatusVerificationRecorded,
        "branch.advanced" => AutomationTrigger::BranchAdvanced,
        "stage.deployed" => AutomationTrigger::StageDeployed,
        "mcp.event" => AutomationTrigger::McpEvent,
        SCHEDULE_TRIGGER => AutomationTrigger::Schedule,
        _ => return None,
    })
}
fn trigger_name(value: AutomationTrigger) -> &'static str {
    match value {
        AutomationTrigger::PrChecksFailed => "pr.checks.failed",
        AutomationTrigger::ReviewBotUnresolved => "review_bot.unresolved",
        AutomationTrigger::ReviewChangesRequested => "review.changes_requested",
        AutomationTrigger::PrConflict => "pr.conflict",
        AutomationTrigger::PrMergeDropped => "pr.merge_dropped",
        AutomationTrigger::PrCommented => "pr.commented",
        AutomationTrigger::WtMerged => "wt.merged",
        AutomationTrigger::WtCreated => "wt.created",
        AutomationTrigger::StackParentMerged => "stack.parent_merged",
        AutomationTrigger::StatusWorking => "status.working",
        AutomationTrigger::StatusNeedsHuman => "status.needs_human",
        AutomationTrigger::StatusNeedsTesting => "status.needs_testing",
        AutomationTrigger::StatusReady => "status.ready",
        AutomationTrigger::StatusVerified => "status.verified",
        AutomationTrigger::StatusVerificationDue => "status.verification_due",
        AutomationTrigger::StatusVerificationOverdue => "status.verification_overdue",
        AutomationTrigger::StatusVerificationRecorded => "status.verification_recorded",
        AutomationTrigger::BranchAdvanced => "branch.advanced",
        AutomationTrigger::StageDeployed => "stage.deployed",
        AutomationTrigger::McpEvent => "mcp.event",
        AutomationTrigger::Schedule => SCHEDULE_TRIGGER,
        AutomationTrigger::WatchMet => WATCH_TRIGGER,
    }
}
/// The default settle of `status.verification_due`, which wt's own wake
/// for a due check shares. With a deploy probe for both stages the trigger
/// itself waits for the deploy and the settle only lets the new release
/// start serving. One probe is not enough even without a separate
/// production branch: a production check then comes due on the Git landing.
/// Otherwise deploys lag merges, and a run that starts once the deploy has
/// likely finished checks it once instead of polling for it.
pub fn verification_due_settle_seconds(environments: &EnvironmentsConfig) -> f64 {
    if environments.staging.is_some() && environments.production.is_some() {
        30.0
    } else {
        600.0
    }
}

fn default_settle(on: AutomationTrigger, environments: &EnvironmentsConfig) -> f64 {
    match on {
        AutomationTrigger::WtCreated
        | AutomationTrigger::StatusWorking
        | AutomationTrigger::StatusNeedsHuman
        | AutomationTrigger::StatusNeedsTesting
        | AutomationTrigger::StatusReady
        | AutomationTrigger::StatusVerified
        | AutomationTrigger::StatusVerificationOverdue
        | AutomationTrigger::StatusVerificationRecorded
        | AutomationTrigger::McpEvent
        | AutomationTrigger::Schedule
        | AutomationTrigger::WatchMet => 0.0,
        AutomationTrigger::StatusVerificationDue => verification_due_settle_seconds(environments),
        AutomationTrigger::PrCommented => 60.0,
        AutomationTrigger::WtMerged
        | AutomationTrigger::StackParentMerged
        | AutomationTrigger::BranchAdvanced
        | AutomationTrigger::StageDeployed => 10.0,
        _ => 120.0,
    }
}

/// `[paths]`: the repository, and where wt keeps its own files. `~` is
/// expanded. `<cache root>` is the directory of `cache_db`.
#[derive(Default, Deserialize)]
#[serde(default)]
struct RawPaths {
    /// Required. The repository's main clone.
    main_clone: String,
    /// Required. Worktrees are created in it, as `<worktree_root>/<slug>`.
    worktree_root: String,
    /// Logs of removals, with the application log in `app/`. Default:
    /// `<cache root>/logs`.
    log_dir: Option<String>,
    /// Locks for work on one worktree, and the limits on heavy work every wt
    /// process using this directory shares. Default: `<cache root>/locks`.
    lock_dir: Option<String>,
    /// Its directory is the cache root: registries, logs, locks and cached
    /// board data, none of it the only copy of anything lasting. Default:
    /// `~/.cache/wt/<repository id>/cache.sqlite`, or `~/.cache/wt/cache.sqlite`
    /// when only the user configuration describes the repository.
    cache_db: Option<String>,
    /// The database that holds statuses, sections and history. Repositories
    /// share one file, each with its own part, so leave this unset. Default:
    /// `~/.local/state/wt/wt.sqlite`, or `<cache root>/wt.sqlite` when only the
    /// user configuration describes the repository.
    state_db: Option<String>,
    /// The checkout the `.` session works in. Default: `~/.dotfiles`.
    dotfiles: Option<String>,
    /// A checkout of wt's own source, for the `,` session. Unset: that session
    /// is unavailable.
    wt_source: Option<String>,
}
/// `[harness]`: which coding agent wt runs, and how it treats idle sessions.
/// Harnesses are `claude` and `opencode`. Settings about starting a session
/// apply when wt starts it; a running one keeps what it started with.
///
/// "Idle" is what `C` closes on: no terminal attached, the turn finished, and
/// nothing pending, queued or typed. While automations are paused wt closes,
/// restarts and compacts nothing by itself.
#[derive(Default, Deserialize)]
#[serde(default)]
struct HarnessRaw {
    /// The harness for a worktree that has used none; `claude` by default. The
    /// choice made on the board (Shift+Tab) is stored and wins.
    primary: Option<String>,
    /// Harnesses the board, menus and messages leave out. Not the primary, and
    /// not all of them.
    hidden: Vec<String>,
    /// The harness the `wt` session (`paths.wt_source`) always uses, whatever
    /// the primary, a stored choice or a running session says. Not a hidden one.
    wt_session: Option<String>,
    /// Argv that prints a Claude token (`claude setup-token`), so that the `wt`
    /// session uses another account than the rest. Run without a shell or
    /// stdin each time wt starts Claude there; it must print one line and exit
    /// 0 within 10 seconds. When it fails, or Claude's settings hold a
    /// credential that would win over the token, the session does not start:
    /// wt never falls back to the normal login. Example: `["security",
    /// "find-generic-password", "-s", "wt-claude-token", "-w"]`.
    wt_session_claude_token_command: Option<Vec<String>>,
    /// Arguments added to `claude` in the `wt` session, one per entry, such as
    /// `["--permission-mode", "acceptEdits"]`. Flags that name, resume or
    /// print a session, and `--bare`, are refused.
    wt_session_claude_args: Vec<String>,
    /// Start the `dotfiles` session's Claude with full permissions until a
    /// person switches it off (`p` in its `>` menu). Off by default.
    dotfiles_session_full_permissions: bool,
    /// Environment for every interactive `claude` wt starts, since it runs no
    /// shell function or alias of yours; not for headless runs. Refused: names
    /// that are not upper case, those wt sets, and those that choose an account
    /// or provider.
    claude_env: BTreeMap<String, String>,
    /// Close the session of a landed worktree once idle this long, such as
    /// `65m`. One with an automation or wake coming is kept. Unset: never.
    close_idle_landed_after: Option<String>,
    /// Restart an idle Claude Code session on the same conversation once a newer
    /// Claude Code is installed, by its native installer only. Landed worktrees
    /// are left alone, and a large conversation waits until Claude Code has
    /// compacted it. Off by default.
    restart_idle_on_update: bool,
    /// Ask Claude Code to compact a large conversation before an idle close ends
    /// its session, while its prompt cache is warm, so that resuming it costs
    /// less. On by default. Large is what Claude Code compacts from when idle:
    /// 200K tokens, or `CLAUDE_CODE_IDLE_COMPACT_MIN_TOKENS`.
    compact_before_close: Option<bool>,
    /// Ask the same of an idle session that stays open, 40 minutes after its
    /// last reply; a terminal may be attached. Claude Code does this itself
    /// after about 54 minutes, but not for a session that was resumed. On by
    /// default.
    compact_idle: Option<bool>,
}

/// Why a `harness.claude_env` entry is refused. Account-selecting names would
/// override the `wt` slot's token or silently move every session to another
/// account or provider; the rest are variables wt sets on each launch.
fn claude_env_refusal(name: &str, value: &str) -> Option<&'static str> {
    const WT_OWNED: &[&str] = &[
        "PATH",
        "HOME",
        "WT_AGENT",
        "TMUX",
        "TMUX_PANE",
        "BUN_INSPECT",
        "CLAUDE_ENV_FILE",
    ];
    let valid = name
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_uppercase() || first == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    if !valid {
        Some("names are uppercase letters, digits and underscores")
    } else if value.contains('\0') {
        Some("values cannot contain NUL")
    } else if WT_OWNED.contains(&name) {
        Some("wt sets this variable itself")
    } else if name.starts_with("ANTHROPIC_")
        || name.starts_with("CLAUDE_CODE_USE_")
        || name == "CLAUDE_CODE_OAUTH_TOKEN"
        || name == "CLAUDE_CONFIG_DIR"
    {
        Some("it selects Claude's account or provider, which this setting must not change")
    } else {
        None
    }
}

/// `claude` flags wt sets itself, or that would make the slot non-interactive.
const RESERVED_CLAUDE_FLAGS: &[&str] = &[
    "--name",
    "-n",
    "--resume",
    "-r",
    "--session-id",
    "--continue",
    "-c",
    "--fork-session",
    "--print",
    "-p",
    "--bare",
];
/// `[review_bot]`: the automated reviewer whose findings the board shows and
/// `review_bot.unresolved` fires on. Without the section it is CodeRabbit.
///
/// A reviewer that posts through GitHub Actions shares its login with every
/// workflow, so it is told apart by its comment:
///
/// ```toml
/// [review_bot]
/// name = "Codex"
/// login = "github-actions"
/// check_contexts = ["Codex code review"]
/// unresolved_via = "checklist"
/// summary_marker = "<!-- codex-review-summary -->"
/// rerun_command = "/codex-review"
/// ```
#[derive(Deserialize)]
#[serde(default)]
struct RawReviewBot {
    /// Its name on the board; `CodeRabbit` by default.
    name: String,
    /// The login it comments with; a trailing `[bot]` is ignored. Required with
    /// `checklist`, else `coderabbitai`.
    login: String,
    /// Its check names, as `*` globs. They say whether it is running and whether
    /// it reviewed the head, and are left out of the checks badge, so do not
    /// list a check that is required to merge unless `gate` is set. Default:
    /// `["CodeRabbit"]`, or none with `checklist`.
    check_contexts: Vec<String>,
    /// Where its open findings are: `threads` (default), its unresolved review
    /// threads, or `checklist`, the unticked boxes of its summary comment.
    unresolved_via: ReviewBotMode,
    /// Required with `checklist`: text one of the first three lines of its
    /// summary comment starts with. A list when it keeps several checklists:
    /// the newest comment of each counts, and the counts add up.
    summary_marker: Option<toml::Value>,
    /// The same for the comment that says a review started. Until a newer
    /// summary, the review reads as pending.
    pending_marker: Option<String>,
    /// The pull request comment that asks for another review. Adds a re-run
    /// action to the `a` menu.
    rerun_command: Option<String>,
    /// Its check is required to merge and fails while a finding is open. That
    /// failure then counts as its review of the head, and a failure with no
    /// finding open counts as a failed check. `threads` only.
    gate: bool,
}
impl Default for RawReviewBot {
    fn default() -> Self {
        Self {
            name: "CodeRabbit".into(),
            login: "coderabbitai".into(),
            check_contexts: vec!["CodeRabbit".into()],
            unresolved_via: ReviewBotMode::Threads,
            summary_marker: None,
            pending_marker: None,
            rerun_command: None,
            gate: false,
        }
    }
}
/// `[issue_tracker]`: shows a worktree's issue, whose ID comes from its slug
/// (`eng-12-fix` is `ENG-12`) or from `wt issue --id`. The section alone, with
/// no key, shows the ID. An ID like `GH-12` is a GitHub issue of this
/// repository and needs no setting.
///
/// ```toml
/// [issue_tracker]
/// url_template = "https://tracker.example.com/browse/{id}"
/// read_command = ["tracker", "read", "{id}"]
/// status_command = ["tracker", "statuses", "{ids}", "--json"]
///
/// [issue_tracker.status_styles]
/// "In Review" = { icon = "review", color = "#2563EB" }
/// ```
#[derive(Default, Deserialize)]
#[serde(default)]
struct RawIssueTracker {
    /// A status, exactly as the tracker writes it, to its icon and color. Others
    /// get a hollow circle.
    status_styles: BTreeMap<String, IssueStatusStyle>,
    /// Argv, run in the main clone about every 3 minutes with no shell. The
    /// argument `{ids}` becomes one argument per issue. It prints
    /// `{"issues": [{"id": "ENG-1", "status": "Open", "title": "Fix it"}]}`,
    /// each issue once and no other field; `title` is optional and names a
    /// worktree made from the ID alone. When it fails, the last statuses stay.
    /// Exit 77 says its credential was refused. `[]` turns off a shared one.
    status_command: Option<Vec<String>>,
    /// Argv that prints one issue in full for `wt issue --read` and the start
    /// skill, with `{id}` in an argument. Run in the worktree with no shell,
    /// for up to 5 minutes. `[]` turns off a shared one.
    read_command: Option<Vec<String>>,
    /// The issue's address, with `{id}` for its ID. Without it there is no link.
    url_template: Option<String>,
    /// Lower-case letters, such as `eng`: refuse to create a worktree led by an
    /// issue ID of another tracker, GitHub's included (attach that one with
    /// `--gh`).
    prefix: Option<String>,
}
/// `[skills]`: keeping the agent skills and instructions wt installs up to
/// date. `wt skills` does the same on demand.
#[derive(Deserialize)]
#[serde(default)]
struct SkillsSection {
    /// Look for updates to them when a board starts. On by default.
    startup_check: bool,
    /// Then update a copy that wt installed and nobody changed without asking.
    /// On by default; off asks about each.
    auto_update: bool,
    /// Whether wt's instructions block goes into `~/.claude/CLAUDE.md`: `auto`
    /// (default) leaves it out when Claude Code's `agents` mod already loads
    /// `~/.codex/AGENTS.md`, which has it; `write` and `skip` decide it.
    claude_instructions: crate::schema::ClaudeInstructions,
}
impl Default for SkillsSection {
    fn default() -> Self {
        Self {
            startup_check: true,
            auto_update: true,
            claude_instructions: Default::default(),
        }
    }
}
/// `[maintenance]`: the daily removal of wt's leftovers. `wt doctor --prune`
/// does it on demand.
#[derive(Deserialize)]
#[serde(default)]
struct MaintenanceSection {
    /// Remove unused wt versions, old action runs and the files of worktrees
    /// that are gone, once a day. On by default.
    enabled: bool,
    /// Let the daily pass also drop the stored records of worktrees removed long
    /// ago. On by default.
    state_records: bool,
}
impl Default for MaintenanceSection {
    fn default() -> Self {
        Self {
            enabled: true,
            state_records: true,
        }
    }
}
/// `[service]`: the background process that keeps automations, watches and the
/// webhook listener running with no board open. Boards start it when needed;
/// `WT_SERVICE=off` runs one board without it.
#[derive(Deserialize)]
#[serde(default)]
struct ServiceSection {
    /// Stay up after the last board closes. On by default; off, it exits once
    /// idle, unless a login unit (`wt service install`) runs it.
    keep_running: bool,
    /// Hold off the machine's idle sleep while a timed wake (`wt wake 3h`) is
    /// due within this long. A closed lid or a low battery still sleeps it.
    /// Unset: never.
    keep_awake: Option<String>,
}
impl Default for ServiceSection {
    fn default() -> Self {
        Self {
            keep_running: true,
            keep_awake: None,
        }
    }
}
/// `[update]`: updates of wt itself. `wt update` works either way.
#[derive(Deserialize)]
#[serde(default)]
struct StartupCheckSection {
    /// Offer a newer release when a board starts. On by default.
    startup_check: bool,
}
impl Default for StartupCheckSection {
    fn default() -> Self {
        Self {
            startup_check: true,
        }
    }
}
/// `[manager]`: what wt asks the manager session unprompted.
#[derive(Default, Deserialize)]
#[serde(default)]
struct ManagerSection {
    /// Ask it to move each worktree made with `n` on the board from the Inbox
    /// to the section it belongs in. Off by default. Those made any other way,
    /// or already filed, are not asked about.
    organize_new: bool,
}
/// `[[actions]]`: an entry of the `a` menu, which an automation can also run.
/// It either prompts a coding agent or runs a shell command. Without any entry
/// wt offers "Rebase on base" and "Address PR review"; one entry of your own
/// replaces both.
///
/// ```toml
/// [[actions]]
/// id = "deploy"
/// name = "Deploy preview"
/// shell = "pnpm deploy:preview --branch {{branch}}"
/// requires = ["pr"]
///
/// [[actions]]
/// id = "fix-ci"
/// name = "Fix failing CI"
/// prompt = "CI fails on #{{pr}}. Fix it and push. {{arg}}"
/// target = "session"
/// arg_prompt = "extra context"
/// ```
///
/// Replaced in `prompt` and `shell`: `{{branch}}`, `{{slug}}`, `{{cwd}}` (the
/// worktree), `{{base_branch}}` (what it merges into, also `{{base}}`),
/// `{{pr}}` (its number), `{{issue_id}}`, `{{arg}}`, `{{today}}`, and
/// `{{skill_prefix}}`, which makes `{{skill_prefix}}restack` invoke a skill in
/// any harness. An unknown name is left as written.
#[derive(Default, Deserialize)]
#[serde(default)]
struct RawAction {
    /// Required, unique. What an automation names in `run`.
    id: String,
    /// Required. Its label in the menu.
    name: String,
    /// Text for a coding agent. Exactly one of `prompt` and `shell`.
    prompt: Option<String>,
    /// Command run through `$SHELL -lc` in the worktree.
    shell: Option<String>,
    /// Who gets the prompt: `headless` (default), a one-off agent run; `session`,
    /// the worktree's own session; `manager`, the manager session.
    target: Option<ActionTarget>,
    /// What to read again when the run ends: `git`, `github`, `dev`, `issue`.
    /// Default: `["git", "github"]` for a prompt, nothing for a shell command.
    affects: Option<Vec<EffectTag>>,
    /// What the worktree must have, else the entry is greyed out: `pr`,
    /// `pr.ready` (open, not a draft), `issue.tracker`.
    requires: Option<Vec<RequireTag>>,
    /// Shell only: the tracker status the command should lead to, shown at once
    /// as pending until the tracker confirms it. Needs `issue` in `affects`.
    issue_status: Option<String>,
    /// Its letter or digit in the menu (`a-z`, `0-9`); chosen when unset. The
    /// load warns about one the menu keeps for itself or another action has,
    /// and the action then gets another.
    key: Option<String>,
    /// Heading it is listed under.
    group: Option<String>,
    /// Its effect is outside the repository, such as moving a ticket. A shell
    /// action an automation runs after a merge then needs no checkout, so it
    /// also runs for stacked, kept and removed worktrees. Off by default.
    external: Option<bool>,
    /// Shell only: when an automation's run fails, run it again after 1, 5 and
    /// 30 minutes. Set it only on a command that is safe to repeat after
    /// failing part-way. Off by default.
    retry_on_failure: Option<bool>,
    /// Ask for a value under this label before each run, offering recent ones.
    /// It becomes `{{arg}}`.
    arg_prompt: Option<String>,
    /// Regex that finds a label for that value in the run's output (its first
    /// group, last matching line), shown beside it among the recent ones.
    label_extract: Option<String>,
}
/// `[[automations]]`: run an action when something happens to a worktree. None
/// exist until written. `A` on the board pauses all of them.
///
/// ```toml
/// [[automations]]
/// id = "fix-ci"
/// on = "pr.checks.failed"
/// run = "fix-ci" # an [[actions]] id
/// cooldown_minutes = 30
///
/// [[automations]]
/// id = "restack"
/// on = "stack.parent_merged"
/// run = "builtin:restack"
///
/// [[automations]]
/// id = "artifact-comments"
/// on = "mcp.event"
/// server = "chat" # an [mcp_servers] name
/// event = "message.created"
/// arguments = { channel_ids = ["ops"] }
/// where = { kind = ["message", "reply"], "thread.pinned" = true }
/// exclude = { sender_id = "bot" }
/// run = "tell-manager" # a prompt action with target = "manager"
/// ```
///
/// A rule with `on = "schedule"` is a routine: each run starts an agent in a
/// new worktree, in the board's `Routines` section. One run of a routine is
/// open at a time: while a worktree waits to be merged or dropped, the next
/// run waits too. A run that finds nothing to do, or that merged, has its
/// worktree removed. Three failed runs in a row stop the routine. An agent that
/// stops before its run ended (a restart of the Mac, a crash, `/exit`) is
/// started again; to take a run over, close its session from the board. `wt
/// routines` lists, runs and pauses them. Three to start from:
///
/// ```toml
/// [[automations]]
/// id = "flaky-tests"
/// on = "schedule"
/// schedule = "0 6 * * mon-fri"
/// prompt = """
/// Find tests that failed and then passed on the same commit in this week's CI
/// runs. Take the one that failed most often, reproduce it, and fix the cause.
/// Do not add retries, longer timeouts or a skip. Prove the fix by running the
/// test 50 times. Nothing to do when no test was flaky.
/// """
///
/// [[automations]]
/// id = "docs"
/// on = "schedule"
/// schedule = "0 7 * * fri"
/// prompt = """
/// Compare the documentation with what merged since the last run. Correct what
/// is no longer true, checking each claim against the code. Do not rewrite text
/// that is right. Nothing to do when nothing is wrong.
/// """
/// auto_merge = true
/// merge_paths = ["docs/**", "**/*.md"]
///
/// [[automations]]
/// id = "dead-code"
/// on = "schedule"
/// schedule = "0 6 * * wed"
/// model = "opus"
/// prompt = """
/// Find code nothing uses: unused exports, unreachable branches, flags that are
/// always on. Show for each that nothing refers to it, dynamic uses included.
/// Remove one coherent piece, at most 400 lines. Nothing to do when you cannot
/// prove a piece unused.
/// """
/// ```
#[derive(Default, Deserialize)]
#[serde(default)]
struct RawAutomation {
    /// Required, unique. Rename it and what already fired may fire again.
    id: String,
    /// Required. One of the names on `AutomationTrigger` in `schema.rs`, except
    /// `watch.met`. A rule with a name this wt does not know is skipped with a
    /// warning, so that an older wt can read a newer configuration.
    on: String,
    /// Required, except with `schedule`. An `[[actions]]` id, or a builtin:
    /// - `builtin:restack`: restack the stack; `stack.parent_merged` only.
    /// - `builtin:clean`: remove the worktree when cleanup allows it.
    /// - `builtin:notify`: a macOS notification.
    /// - `builtin:close-issue`: close the attached GitHub issue; `wt.merged` only.
    /// - `builtin:delete-branch`: delete the branch on origin; `wt.merged` only.
    /// - `builtin:pr-verified-note`: write the evidence of a check into the pull
    ///   request; `status.verification_recorded` only.
    /// - `builtin:pr-comments`: give the worktree's agent what people wrote on
    ///   its pull request, as their words and not yours; `pr.commented` only.
    run: String,
    /// While the worktree is in use, `queue` (default) holds the run and `skip`
    /// drops it.
    busy: AutomationBusyPolicy,
    /// Least minutes between two runs of the rule for one worktree. Unset: no
    /// limit.
    cooldown_minutes: Option<f64>,
    /// `status.verification_overdue` only: days a check may stay open before the
    /// reminders start; 2 by default. Set it to how often you deploy.
    after_days: Option<f64>,
    /// How long the condition must hold, with the worktree unedited, before the
    /// run: also your time to cancel it. Default: 0 for `wt.created`,
    /// `mcp.event` and `status.*`; 10 for merges, `branch.advanced` and
    /// `stage.deployed`; 60 for `pr.commented`, counted from the latest
    /// comment; 120 for the rest. `status.verification_due` waits 600
    /// because deploys lag merges, or 30 when both stages have a probe.
    settle_seconds: Option<f64>,
    /// `branch.advanced` only, required there: the branch to watch, `base` or
    /// one of `keep_fresh`, since wt moves no other forward.
    branch: Option<String>,
    /// `stage.deployed` only, required there: `staging` or `production`, which
    /// needs its `[environments]` probe.
    stage: Option<String>,
    /// `mcp.event` only, required there: the `[mcp_servers]` name.
    server: Option<String>,
    /// `mcp.event` only, required there: the server's name for the event.
    event: Option<String>,
    /// `mcp.event` only: arguments of the subscription, as the server describes
    /// them. Changing them subscribes anew, from now on.
    arguments: Option<toml::Table>,
    /// `mcp.event` only: keep an event only when each of these fields of its
    /// `data` equals the value, or one of a list. Values are strings, integers
    /// or booleans, compared exactly; a nested field is a quoted dotted key. An
    /// event without the field is dropped.
    #[serde(rename = "where")]
    require: Option<toml::Value>,
    /// `mcp.event` only: drop an event when any of these fields equals the
    /// value, or one of a list. A missing field never drops it.
    exclude: Option<toml::Value>,
    /// `mcp.event` only: deliver just the events about links sessions were
    /// given. Its keys are those of `McpFollow` in `schema.rs`.
    follow: Option<toml::Value>,
    /// `schedule` only, required there: five cron fields (minute, hour, day of
    /// month, month, day of week) in this machine's local time. Names such as
    /// `mon` and `jan`, lists, ranges and steps work. A run missed while the
    /// machine slept or wt was not running starts late, once, unless the next
    /// one is already nearer. Changing it starts it afresh from now.
    schedule: Option<String>,
    /// `schedule` only, required there: what each run does. The agent also gets
    /// what earlier runs did, and rules for ending a run with nothing to do.
    prompt: Option<String>,
    /// `schedule` only: start Claude Code on this model family, such as
    /// `sonnet`. Unset: what a new session starts on.
    model: Option<String>,
    /// `schedule` only: hours a run's agent may work, 3 by default and at most
    /// 24. Past it wt closes the session and marks the worktree as needing you.
    max_hours: Option<f64>,
    /// `schedule` only: let a run merge its own pull request when the agent
    /// rates it low risk and wt agrees: every check passed on the exact commit
    /// (a pull request with no checks does not merge), no open review comment,
    /// no owed check, and within the two limits below. It never merges a change
    /// to CI, to wt's configuration or to agents' instructions. Branch
    /// protection and merge queues apply as to any pull request. Off by
    /// default: every run then waits for you, whatever `[branch]
    /// babysit_ready` says.
    auto_merge: Option<bool>,
    /// `schedule` only, with `auto_merge`: merge only changes whose every file
    /// matches one of these globs. Unset: any file not ruled out above.
    merge_paths: Option<Vec<String>>,
    /// `schedule` only, with `auto_merge`: most lines added and removed
    /// together; 500 by default.
    merge_max_lines: Option<u64>,
}

impl RawAutomation {
    /// A key only a routine takes, when this rule sets one.
    fn routine_key(&self) -> Option<&'static str> {
        [
            ("schedule", self.schedule.is_some()),
            ("prompt", self.prompt.is_some()),
            ("model", self.model.is_some()),
            ("max_hours", self.max_hours.is_some()),
            ("auto_merge", self.auto_merge.is_some()),
            ("merge_paths", self.merge_paths.is_some()),
            ("merge_max_lines", self.merge_max_lines.is_some()),
        ]
        .into_iter()
        .find_map(|(key, set)| set.then_some(key))
    }
}

#[path = "known_keys.rs"]
mod known_keys;

#[cfg(test)]
#[path = "key_docs.rs"]
mod key_docs;
