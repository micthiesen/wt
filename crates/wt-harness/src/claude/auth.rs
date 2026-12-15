//! Launch-time account selection for one exact Claude slot.
//!
//! A configured helper prints a Claude subscription token. wt runs it only
//! when it creates the selected slot's Claude process, hands the token to
//! that pane through a one-shot private file, and exports it there as
//! `CLAUDE_CODE_OAUTH_TOKEN` immediately before `exec`ing Claude. The token
//! never enters argv, tmux's session environment, logs, or error text, and a
//! failure never falls back to the account of the normal login.

use std::{
    ffi::OsString,
    fmt, fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use thiserror::Error;
use tokio_util::sync::CancellationToken;
use wt_platform::process::{CommandSpec, ProcessError, ProcessRunner};

use super::ClaudeSessionTarget;

/// The variable Claude reads a `claude setup-token` credential from.
pub const CLAUDE_OAUTH_TOKEN_ENV: &str = "CLAUDE_CODE_OAUTH_TOKEN";
/// Environment that Claude ranks above `CLAUDE_CODE_OAUTH_TOKEN`. The
/// selected launch removes these so an inherited work credential cannot win.
pub const OVERRIDING_AUTH_ENV: &[&str] = &[
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_API_KEY",
];
/// Environment that would send the selected token somewhere other than
/// Anthropic. A work gateway configured for every session must not receive
/// the selected account's credential.
pub const REDIRECTING_ENV: &[&str] = &["ANTHROPIC_BASE_URL", "ANTHROPIC_CUSTOM_HEADERS"];
/// Prefix of Claude's provider switches, which all outrank the token.
const PROVIDER_SWITCH_PREFIX: &str = "CLAUDE_CODE_USE_";
/// Session option recording that a live slot was started with the helper.
pub const LAUNCH_AUTH_OPTION: &str = "@wt-claude-auth";
pub(super) const LAUNCH_AUTH_TOKEN_COMMAND: &str = "token-command";
pub const TOKEN_HELPER_TIMEOUT: Duration = Duration::from_secs(10);
const TOKEN_OUTPUT_LIMIT: usize = 8 * 1024;
const CONFIG_KEY: &str = "harness.wt_session_claude_token_command";
/// Exit status of the pane when its token handoff is missing.
pub(super) const MISSING_TOKEN_EXIT: u8 = 78;

/// Selects the account of one exact Claude slot, identified by its slug and
/// canonical checkout, through a token helper.
#[derive(Clone)]
pub struct ClaudeLaunchAuth {
    slug: String,
    cwd: PathBuf,
    command: Vec<String>,
    timeout: Duration,
    runner: ProcessRunner,
}

impl fmt::Debug for ClaudeLaunchAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClaudeLaunchAuth")
            .field("slug", &self.slug)
            .field("cwd", &self.cwd)
            .field("command", &self.command)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl ClaudeLaunchAuth {
    /// `command` is executed directly (no shell) with no stdin.
    pub fn token_command(
        slug: impl Into<String>,
        cwd: &Path,
        command: Vec<String>,
        runner: ProcessRunner,
    ) -> Self {
        Self {
            slug: slug.into(),
            cwd: fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_owned()),
            command,
            timeout: TOKEN_HELPER_TIMEOUT,
            runner,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// A worktree that happens to share the slug has another checkout, so
    /// both identity parts must match.
    pub fn applies_to(&self, target: &ClaudeSessionTarget) -> bool {
        target.slug == self.slug
            && fs::canonicalize(&target.cwd).unwrap_or_else(|_| target.cwd.clone()) == self.cwd
    }

    fn program(&self) -> &str {
        self.command.first().map(String::as_str).unwrap_or_default()
    }

    /// Run the helper once and validate what it printed. Helper output is
    /// never included in an error: stdout is the secret, and stderr may
    /// echo it.
    pub async fn fetch(&self, cancel: &CancellationToken) -> Result<ClaudeToken, ClaudeAuthError> {
        let program = self.program().to_owned();
        let Some((first, args)) = self.command.split_first() else {
            return Err(ClaudeAuthError::new(
                &program,
                "no helper program is configured",
            ));
        };
        let mut spec = CommandSpec::new(first).args(args);
        spec.timeout = self.timeout;
        spec.output_limit = TOKEN_OUTPUT_LIMIT;
        // The helper must not receive a token that a parent process exported.
        spec.env
            .push((OsString::from(CLAUDE_OAUTH_TOKEN_ENV), None));
        let output = self.runner.run(spec, cancel).await.map_err(|error| {
            let reason = match error {
                ProcessError::Io { source, .. } => format!("could not be run: {source}"),
                ProcessError::Cancelled { .. } => "was cancelled".to_owned(),
                ProcessError::Timeout { timeout, .. } => {
                    format!("did not finish within {}s", timeout.as_secs_f32())
                }
                ProcessError::OutputLimit { stream, limit, .. } => {
                    format!("printed more than {limit} bytes on {stream}")
                }
                ProcessError::PipeDrain { .. } => "kept its output open after exiting".to_owned(),
                ProcessError::ObserverPanicked { .. } | ProcessError::Exit { .. } => {
                    "failed".to_owned()
                }
            };
            ClaudeAuthError::new(&program, reason)
        })?;
        if !output.status.success() {
            let status = output
                .status
                .code()
                .map(|code| format!("status {code}"))
                .unwrap_or_else(|| "a signal".to_owned());
            let withheld = if output.stderr.is_empty() {
                String::new()
            } else {
                format!("; {} bytes of stderr withheld", output.stderr.len())
            };
            return Err(ClaudeAuthError::new(
                &program,
                format!("exited with {status}{withheld}"),
            ));
        }
        parse_token(output.stdout).map_err(|reason| ClaudeAuthError::new(&program, reason))
    }
}

/// A validated token. Its value is reachable only to write the handoff file.
pub struct ClaudeToken(String);

impl fmt::Debug for ClaudeToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ClaudeToken(<redacted>)")
    }
}

#[derive(Debug, Error)]
#[error("{message}")]
pub struct ClaudeAuthError {
    message: String,
}

impl ClaudeAuthError {
    fn new(program: &str, reason: impl fmt::Display) -> Self {
        Self {
            message: format!(
                "the wt session's Claude token helper ({program}) {reason}. Claude was not started, and wt did not fall back to the normal login; fix the helper named by {CONFIG_KEY} (or remove that setting) and try again"
            ),
        }
    }

    pub(super) fn handoff(error: std::io::Error) -> Self {
        Self {
            message: format!(
                "wt could not prepare the wt session's selected Claude token ({error}). Claude was not started, and wt did not fall back to the normal login"
            ),
        }
    }

    fn conflict(path: &Path, key: &str) -> Self {
        Self {
            message: format!(
                "Claude settings {} set {key}, which takes precedence over the wt session's selected token ({CONFIG_KEY}). Claude was not started; remove {key} from those settings or remove {CONFIG_KEY}",
                path.display()
            ),
        }
    }
}

/// One trailing newline (LF or CRLF) is the normal end of a line. Anything
/// else that is not visible ASCII is a malformed token.
pub(super) fn parse_token(mut stdout: Vec<u8>) -> Result<ClaudeToken, &'static str> {
    if stdout.last() == Some(&b'\n') {
        stdout.pop();
        if stdout.last() == Some(&b'\r') {
            stdout.pop();
        }
    }
    if stdout.is_empty() {
        return Err("printed no token");
    }
    if stdout.contains(&b'\n') {
        return Err("printed more than one line; it must print only the token");
    }
    if !stdout.iter().all(|byte| (0x21..=0x7e).contains(byte)) {
        return Err("printed a token containing spaces, control characters, or non-ASCII bytes");
    }
    String::from_utf8(stdout)
        .map(ClaudeToken)
        .map_err(|_| "printed a token that is not ASCII")
}

/// Settings Claude reads for this checkout. `apiKeyHelper` and an `env`
/// entry for a stronger credential (or for the token itself) would replace
/// the selected account inside Claude, after wt can clear anything.
pub fn settings_files(home: &Path, cwd: &Path, config_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut files = vec![home.join(".claude").join("settings.json")];
    if let Some(dir) = config_dir.filter(|dir| !dir.as_os_str().is_empty()) {
        files.push(dir.join("settings.json"));
    }
    files.push(cwd.join(".claude").join("settings.json"));
    files.push(cwd.join(".claude").join("settings.local.json"));
    let managed = if cfg!(target_os = "macos") {
        Path::new("/Library/Application Support/ClaudeCode")
    } else {
        Path::new("/etc/claude-code")
    };
    files.push(managed.join("managed-settings.json"));
    files.extend(json_files(&managed.join("managed-settings.d")));
    files
}

/// An auto-compact window as settings give it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Window {
    /// The window Anthropic tunes per model.
    Auto,
    Tokens(u64),
}

impl Window {
    fn of(value: &serde_json::Value) -> Option<Self> {
        if value
            .as_str()
            .is_some_and(|text| text.trim().eq_ignore_ascii_case("auto"))
        {
            return Some(Self::Auto);
        }
        token_count(value).map(Self::Tokens)
    }
}

/// One settings file's windows: per model (\`modelSettings\`, which
/// \`/autocompact\` writes) and for every model.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct FileWindows {
    per_model: Vec<(String, Window)>,
    every_model: Option<Window>,
}

/// What Claude Code's settings say about when it compacts, read the way
/// it reads them, so wt counts context against the same window and waits
/// on the same idle compaction. A window passed with \`--autocompact\` is
/// not seen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactionSettings {
    /// \`CLAUDE_CODE_AUTO_COMPACT_WINDOW\`, which beats every setting.
    env_window: Option<Window>,
    /// In precedence order, lowest first.
    files: Vec<FileWindows>,
    /// \`CLAUDE_CODE_DISABLE_1M_CONTEXT\`: every model runs at 200K.
    no_1m: bool,
    /// \`idleCompaction\`, off too under \`DISABLE_AUTO_COMPACT\`.
    pub idle_compaction: bool,
    /// \`CLAUDE_CODE_IDLE_COMPACT_MIN_TOKENS\`: the context size from which
    /// Claude Code compacts a conversation left idle.
    pub idle_min_tokens: u64,
}

/// Claude Code's least auto-compact window and idle threshold.
const LEAST_WINDOW: u64 = 100_000;
/// Claude Code's idle threshold when none is set.
const IDLE_MIN_DEFAULT: u64 = 200_000;
/// \`auto\` on a model with a native 1M window.
const AUTO_ON_1M: u64 = 400_000;

impl CompactionSettings {
    /// From \`files\` (\`settings_files\`, later beats earlier) and this
    /// process's environment, which the sessions wt starts inherit.
    pub fn read(files: &[PathBuf]) -> Self {
        Self::read_with(files, |name| std::env::var(name).ok())
    }

    pub(crate) fn read_with(
        files: &[PathBuf],
        process_env: impl Fn(&str) -> Option<String>,
    ) -> Self {
        let mut windows = Vec::new();
        let mut env = std::collections::HashMap::<&str, serde_json::Value>::new();
        let mut idle_compaction = true;
        const NAMES: [&str; 4] = [
            "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
            "CLAUDE_CODE_DISABLE_1M_CONTEXT",
            "CLAUDE_CODE_IDLE_COMPACT_MIN_TOKENS",
            "DISABLE_AUTO_COMPACT",
        ];
        for path in files {
            let Some(settings) = fs::read_to_string(path)
                .ok()
                .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            else {
                continue;
            };
            // A settings file's \`env\` is set in the session over what it
            // inherited.
            for name in NAMES {
                if let Some(value) = settings.get("env").and_then(|block| block.get(name)) {
                    env.insert(name, value.clone());
                }
            }
            if let Some(on) = settings
                .get("idleCompaction")
                .and_then(serde_json::Value::as_bool)
            {
                idle_compaction = on;
            }
            windows.push(FileWindows {
                per_model: settings
                    .get("modelSettings")
                    .and_then(serde_json::Value::as_object)
                    .into_iter()
                    .flatten()
                    .filter_map(|(model, entry)| {
                        Some((
                            model.to_ascii_lowercase(),
                            Window::of(entry.get("autoCompactWindow")?)?,
                        ))
                    })
                    .collect(),
                every_model: settings.get("autoCompactWindow").and_then(Window::of),
            });
        }
        let var = |name: &str| {
            env.get(name)
                .cloned()
                .or_else(|| process_env(name).map(serde_json::Value::String))
        };
        let set = |name: &str| {
            var(name).is_some_and(|value| match value {
                serde_json::Value::String(text) => !matches!(text.trim(), "" | "0" | "false"),
                serde_json::Value::Bool(on) => on,
                serde_json::Value::Number(number) => number.as_u64() != Some(0),
                _ => false,
            })
        };
        Self {
            env_window: var("CLAUDE_CODE_AUTO_COMPACT_WINDOW")
                .and_then(|value| token_count(&value))
                .map(Window::Tokens),
            files: windows,
            no_1m: set("CLAUDE_CODE_DISABLE_1M_CONTEXT"),
            idle_compaction: idle_compaction && !set("DISABLE_AUTO_COMPACT"),
            // A positive whole number; anything else is ignored.
            idle_min_tokens: var("CLAUDE_CODE_IDLE_COMPACT_MIN_TOKENS")
                .and_then(|value| match value {
                    serde_json::Value::Number(number) => number.as_u64(),
                    serde_json::Value::String(text) => text.trim().parse::<u64>().ok(),
                    _ => None,
                })
                .filter(|tokens| *tokens > 0)
                .map_or(IDLE_MIN_DEFAULT, |tokens| tokens.max(LEAST_WINDOW)),
        }
    }

    /// The context window of \`model\` (a transcript's model id) as Claude
    /// Code sizes it.
    pub fn model_window(&self, model: Option<&str>) -> u64 {
        if self.no_1m {
            return 200_000;
        }
        model.map_or(1_000_000, model_window)
    }

    /// The tokens at which \`model\`'s conversation compacts, which Claude
    /// Code's own status line counts context against: the environment
    /// beats a window saved for the model, which beats one for every
    /// model, and a later file beats an earlier one. \`auto\`, or nothing
    /// set, is 400K on a model with a native 1M window and the model's
    /// window otherwise. Claude Code keeps it between 100K and the model's
    /// window. (\`auto\` runs past 400K in a few cases wt does not see, such
    /// as a session resumed already past it.)
    pub fn window(&self, model: Option<&str>) -> u64 {
        let model_window = self.model_window(model);
        let model = model.map(|model| model.to_ascii_lowercase());
        let saved = self.env_window.or_else(|| {
            self.files.iter().rev().find_map(|file| {
                model
                    .as_deref()
                    .and_then(|model| {
                        file.per_model
                            .iter()
                            .find(|(key, _)| names_model(key, model))
                            .map(|(_, window)| *window)
                    })
                    .or(file.every_model)
            })
        });
        match saved {
            Some(Window::Tokens(tokens)) => tokens.clamp(LEAST_WINDOW, model_window),
            Some(Window::Auto) | None if model_window >= 1_000_000 => AUTO_ON_1M,
            Some(Window::Auto) | None => model_window,
        }
    }
}

/// Whether a \`modelSettings\` key names \`model\`: the same id, with or
/// without a \`[1m]\` suffix or a date.
fn names_model(key: &str, model: &str) -> bool {
    let bare = |id: &str| id.trim_end_matches("[1m]").to_owned();
    let (key, model) = (bare(key), bare(model));
    model == key
        || model.strip_prefix(&key).is_some_and(|rest| {
            rest.starts_with('-') && rest[1..].bytes().all(|b| b.is_ascii_digit())
        })
}

/// A model's context window from its id: 1M for the Fable models, Sonnet 5
/// and later, Haiku 5.5 and Opus 4.7 and later, or any \`[1m]\` variant;
/// 200K for earlier ones. An id of no known family is taken as a current
/// model.
fn model_window(model: &str) -> u64 {
    let model = model.to_ascii_lowercase();
    if model.ends_with("[1m]") {
        return 1_000_000;
    }
    let parts: Vec<&str> = model.split(['-', '.']).collect();
    let Some(at) = parts
        .iter()
        .position(|part| matches!(*part, "fable" | "opus" | "sonnet" | "haiku"))
    else {
        return 1_000_000;
    };
    // \`claude-opus-4-7\` names its version after the family,
    // \`claude-3-5-sonnet-20241022\` before it. A date is no version.
    let version: Vec<u32> = parts[at + 1..]
        .iter()
        .take_while(|part| part.len() < 8)
        .map_while(|part| part.parse().ok())
        .collect();
    let version = if version.is_empty() {
        parts[..at]
            .iter()
            .filter(|part| part.len() < 8)
            .filter_map(|part| part.parse().ok())
            .collect()
    } else {
        version
    };
    let at_least = |major: u32, minor: u32| {
        let (have_major, have_minor) = (
            version.first().copied().unwrap_or(0),
            version.get(1).copied().unwrap_or(0),
        );
        (have_major, have_minor) >= (major, minor)
    };
    let native = match parts[at] {
        "fable" => true,
        "sonnet" => at_least(5, 0),
        "haiku" => at_least(5, 5),
        _ => at_least(4, 7),
    };
    if native { 1_000_000 } else { 200_000 }
}

/// `250000`, `"250000"`, `"250k"` or `"1m"`.
fn token_count(value: &serde_json::Value) -> Option<u64> {
    if let Some(number) = value.as_u64() {
        return Some(number);
    }
    let text = value.as_str()?.trim().to_ascii_lowercase();
    let (digits, scale) = match text.strip_suffix('k') {
        Some(digits) => (digits, 1_000),
        None => match text.strip_suffix('m') {
            Some(digits) => (digits, 1_000_000),
            None => (text.as_str(), 1),
        },
    };
    digits.trim().parse::<u64>().ok()?.checked_mul(scale)
}

fn json_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    files.sort();
    files
}

/// Unreadable or malformed files are left to Claude, which reports them
/// itself; they cannot set a credential it would use.
pub fn check_settings(files: &[PathBuf]) -> Result<(), ClaudeAuthError> {
    for path in files {
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        let Ok(settings) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        if settings
            .get("apiKeyHelper")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|helper| !helper.trim().is_empty())
        {
            return Err(ClaudeAuthError::conflict(path, "apiKeyHelper"));
        }
        if let Some(env) = settings.get("env").and_then(serde_json::Value::as_object) {
            for (key, value) in env {
                let refused = key.starts_with(PROVIDER_SWITCH_PREFIX)
                    || OVERRIDING_AUTH_ENV
                        .iter()
                        .chain(REDIRECTING_ENV)
                        .chain(&[CLAUDE_OAUTH_TOKEN_ENV])
                        .any(|name| name == key);
                let set = match value {
                    serde_json::Value::Null => false,
                    serde_json::Value::String(value) => !value.is_empty(),
                    _ => true,
                };
                if refused && set {
                    return Err(ClaudeAuthError::conflict(path, &format!("env.{key}")));
                }
            }
        }
    }
    Ok(())
}

/// Remove handoffs older than `max_age`. Each is consumed by its pane or
/// dropped by its launch within the start timeout, so an old one is left
/// over from a process that died mid-launch.
pub(super) fn reap_stale_handoffs(dir: &Path, max_age: Duration) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let stale = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_none_or(|age| age >= max_age);
        if stale {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// The one-shot file that carries a token into one pane. The pane removes
/// it as soon as it has read it; dropping the handle removes it otherwise.
pub(super) struct TokenHandoff {
    path: PathBuf,
    left_for_pane: bool,
}

impl TokenHandoff {
    pub(super) fn write(dir: &Path, tmux_name: &str, token: &ClaudeToken) -> std::io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        // The caller holds the slot's start lock, so any earlier handoff for
        // this slot belongs to a launch that is no longer running.
        let prefix = format!("{tmux_name}.");
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with(&prefix) {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let name = format!(
            "{prefix}{}.{nanos}.{}.token",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let mut contents = Vec::with_capacity(token.0.len() + 1);
        contents.extend_from_slice(token.0.as_bytes());
        contents.push(b'\n');
        let path = crate::persist::write_private_launch_file(dir, &name, &contents)?;
        Ok(Self {
            path,
            left_for_pane: false,
        })
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Give the file to a pane that was created but has not been seen to
    /// read it. The pane removes it; `reap_stale_handoffs` removes one whose
    /// pane never ran.
    pub(super) fn leave_for_pane(mut self) {
        self.left_for_pane = true;
    }
}

impl Drop for TokenHandoff {
    fn drop(&mut self) {
        if !self.left_for_pane {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// The pane-side reader. It runs inside the pane, reads and deletes the
/// handoff, refuses to start Claude without a token, and exports the token
/// only for the `exec`ed Claude process. Provider switches added after this
/// list was written are cleared by prefix. `$1` is Claude's stderr file, `$2`
/// the handoff, and the rest Claude's argv.
pub(super) fn pane_script() -> String {
    format!(
        r#"p=$1; t=$2; shift 2
for v in $(compgen -e); do
  case $v in {PROVIDER_SWITCH_PREFIX}*) unset "$v" ;; esac
done
IFS= read -r {CLAUDE_OAUTH_TOKEN_ENV} < "$t"; s=$?
rm -f -- "$t"
if [ "$s" -ne 0 ] || [ -z "${CLAUDE_OAUTH_TOKEN_ENV}" ]; then
  echo "wt: the selected Claude account token for this session was not delivered; Claude was not started. Start the session again from wt." >&2
  exit {MISSING_TOKEN_EXIT}
fi
export {CLAUDE_OAUTH_TOKEN_ENV}
exec "$@" 2> "$p""#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_output_accepts_one_line_and_rejects_everything_else() {
        assert_eq!(
            parse_token(b"sk-ant-oat01-abc".to_vec()).unwrap().0,
            "sk-ant-oat01-abc"
        );
        assert_eq!(parse_token(b"tok\n".to_vec()).unwrap().0, "tok");
        assert_eq!(parse_token(b"tok\r\n".to_vec()).unwrap().0, "tok");
        for bad in [
            &b""[..],
            b"\n",
            b"\r\n",
            b"tok\n\n",
            b"tok\nsecond",
            b"to k",
            b" tok",
            b"tok\t",
            b"tok\r",
            b"t\x00k",
            "tök".as_bytes(),
        ] {
            assert!(parse_token(bad.to_vec()).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn redacted_debug_never_prints_the_token() {
        let token = parse_token(b"super-secret-token".to_vec()).unwrap();
        assert!(!format!("{token:?}").contains("super-secret"));
    }

    #[test]
    fn settings_that_outrank_the_token_refuse_the_launch() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        let missing = dir.path().join("missing.json");
        let check = |body: &str| {
            fs::write(&file, body).unwrap();
            check_settings(&[missing.clone(), file.clone()])
        };
        assert!(check(r#"{"env":{"FOO":"1"},"model":"opus"}"#).is_ok());
        assert!(check("not json").is_ok());
        assert!(check(r#"{"apiKeyHelper":""}"#).is_ok());
        assert!(check(r#"{"env":{"ANTHROPIC_API_KEY":""}}"#).is_ok());
        for (body, key) in [
            (r#"{"apiKeyHelper":"/bin/key"}"#, "apiKeyHelper"),
            (
                r#"{"env":{"ANTHROPIC_API_KEY":"sk-x"}}"#,
                "env.ANTHROPIC_API_KEY",
            ),
            (
                r#"{"env":{"ANTHROPIC_AUTH_TOKEN":"x"}}"#,
                "env.ANTHROPIC_AUTH_TOKEN",
            ),
            (
                r#"{"env":{"CLAUDE_CODE_USE_BEDROCK":"1"}}"#,
                "env.CLAUDE_CODE_USE_BEDROCK",
            ),
            (
                r#"{"env":{"CLAUDE_CODE_OAUTH_TOKEN":"x"}}"#,
                "env.CLAUDE_CODE_OAUTH_TOKEN",
            ),
        ] {
            let error = check(body).unwrap_err().to_string();
            assert!(error.contains(key), "{body}: {error}");
            assert!(!error.contains("sk-x"), "{error}");
        }
    }

    fn compaction(files: &[(&std::path::Path, &str)], env: &[(&str, &str)]) -> CompactionSettings {
        for (path, body) in files {
            fs::write(path, body).unwrap();
        }
        let paths: Vec<PathBuf> = files.iter().map(|(path, _)| path.to_path_buf()).collect();
        let env: Vec<(String, String)> = env
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        CompactionSettings::read_with(&paths, |name| {
            env.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
        })
    }

    #[test]
    fn models_get_the_window_claude_code_gives_them() {
        for (model, window) in [
            ("claude-opus-5-5", 1_000_000),
            ("claude-fable-5-2", 1_000_000),
            ("claude-sonnet-5-5", 1_000_000),
            ("claude-sonnet-5", 1_000_000),
            ("claude-haiku-5-5", 1_000_000),
            ("claude-opus-4-7", 1_000_000),
            ("claude-opus-4-8-20260101", 1_000_000),
            ("claude-haiku-4-5-20251001", 200_000),
            ("claude-sonnet-4-6", 200_000),
            ("claude-sonnet-4-6[1m]", 1_000_000),
            ("claude-opus-4-6", 200_000),
            ("claude-opus-4-1-20250805", 200_000),
            ("claude-3-5-sonnet-20241022", 200_000),
            ("some-gateway-alias", 1_000_000),
        ] {
            assert_eq!(model_window(model), window, "{model}");
        }
    }

    #[test]
    fn auto_is_400k_on_a_1m_model_and_the_models_window_otherwise() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.json");
        let none = compaction(&[(&user, "{}")], &[]);
        assert_eq!(none.window(Some("claude-opus-5-5")), 400_000);
        assert_eq!(none.window(Some("claude-haiku-4-5")), 200_000);
        assert_eq!(none.window(None), 400_000);
        let auto = compaction(&[(&user, r#"{"autoCompactWindow":"auto"}"#)], &[]);
        assert_eq!(auto.window(Some("claude-opus-5-5")), 400_000);
        assert_eq!(auto.window(Some("claude-sonnet-4-6")), 200_000);
        let no_1m = compaction(
            &[(
                &user,
                r#"{"env":{"CLAUDE_CODE_DISABLE_1M_CONTEXT":"1"},"autoCompactWindow":500000}"#,
            )],
            &[],
        );
        assert_eq!(
            no_1m.window(Some("claude-opus-5-5")),
            200_000,
            "capped at 200K"
        );
    }

    #[test]
    fn the_env_beats_a_window_saved_for_the_model_which_beats_one_for_every_model() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.json");
        let project = dir.path().join("project.json");
        let opus = Some("claude-opus-5-5");
        let both = r#"{"autoCompactWindow":250000,"modelSettings":{"claude-opus-5-5":{"autoCompactWindow":"600k"}}}"#;
        let read = compaction(&[(&user, both), (&project, "{}")], &[]);
        assert_eq!(read.window(opus), 600_000);
        assert_eq!(
            read.window(Some("claude-opus-5-5-20261101")),
            600_000,
            "a dated id"
        );
        assert_eq!(read.window(Some("claude-sonnet-5-5")), 250_000);
        let saved_auto = r#"{"autoCompactWindow":250000,"modelSettings":{"claude-opus-5-5":{"autoCompactWindow":"auto"}}}"#;
        assert_eq!(
            compaction(&[(&user, saved_auto)], &[]).window(opus),
            400_000
        );
        // A later file decides, whichever key it sets.
        let read = compaction(
            &[(&user, both), (&project, r#"{"autoCompactWindow":"300k"}"#)],
            &[],
        );
        assert_eq!(read.window(opus), 300_000);
        let read = compaction(
            &[
                (
                    &user,
                    r#"{"env":{"CLAUDE_CODE_AUTO_COMPACT_WINDOW":"700000"}}"#,
                ),
                (&project, both),
            ],
            &[],
        );
        assert_eq!(read.window(opus), 700_000);
        let read = compaction(
            &[(&user, both)],
            &[("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "350k")],
        );
        assert_eq!(read.window(opus), 350_000, "from the process environment");
        let read = compaction(
            &[(&user, both)],
            &[("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "50000")],
        );
        assert_eq!(read.window(opus), 100_000, "raised to the least window");
        let read = compaction(
            &[(&user, both)],
            &[("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "lots")],
        );
        assert_eq!(read.window(opus), 600_000, "an unusable value is ignored");
        let read = compaction(&[(&user, r#"{"autoCompactWindow":"2m"}"#)], &[]);
        assert_eq!(read.window(opus), 1_000_000, "capped at the model's window");
    }

    #[test]
    fn the_idle_threshold_is_claude_codes() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user.json");
        let project = dir.path().join("project.json");
        let read = compaction(&[(&user, "{}")], &[]);
        assert_eq!(
            (read.idle_compaction, read.idle_min_tokens),
            (true, 200_000)
        );
        let env = |tokens: &str| {
            format!(r#"{{"env":{{"CLAUDE_CODE_IDLE_COMPACT_MIN_TOKENS":"{tokens}"}}}}"#)
        };
        let read = compaction(&[(&user, &env("150000")), (&project, "{}")], &[]);
        assert_eq!(read.idle_min_tokens, 150_000);
        assert_eq!(
            compaction(&[(&user, &env("50000"))], &[]).idle_min_tokens,
            100_000
        );
        assert_eq!(
            compaction(&[(&user, &env("150k"))], &[]).idle_min_tokens,
            200_000
        );
        let read = compaction(
            &[(&user, "{}")],
            &[("CLAUDE_CODE_IDLE_COMPACT_MIN_TOKENS", "120000")],
        );
        assert_eq!(read.idle_min_tokens, 120_000);
        let read = compaction(
            &[(&user, &env("150000"))],
            &[("CLAUDE_CODE_IDLE_COMPACT_MIN_TOKENS", "120000")],
        );
        assert_eq!(
            read.idle_min_tokens, 150_000,
            "a settings env beats the inherited one"
        );
        let off = compaction(&[(&user, r#"{"idleCompaction":false}"#)], &[]);
        assert!(!off.idle_compaction);
        let off = compaction(&[(&user, "{}")], &[("DISABLE_AUTO_COMPACT", "1")]);
        assert!(!off.idle_compaction);
    }

    #[test]
    fn settings_files_cover_user_config_dir_project_and_managed() {
        let files = settings_files(Path::new("/h"), Path::new("/w"), Some(Path::new("/cfg")));
        assert!(files.contains(&PathBuf::from("/h/.claude/settings.json")));
        assert!(files.contains(&PathBuf::from("/cfg/settings.json")));
        assert!(files.contains(&PathBuf::from("/w/.claude/settings.json")));
        assert!(files.contains(&PathBuf::from("/w/.claude/settings.local.json")));
        assert!(
            files
                .iter()
                .any(|file| file.ends_with("managed-settings.json"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn handoff_is_private_one_shot_and_removed_on_drop() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let auth = dir.path().join("auth");
        let token = parse_token(b"tok-1".to_vec()).unwrap();
        let stale = {
            fs::create_dir_all(&auth).unwrap();
            let stale = auth.join("wt-claude.old.token");
            fs::write(&stale, "old\n").unwrap();
            stale
        };
        let handoff = TokenHandoff::write(&auth, "wt-claude", &token).unwrap();
        assert!(!stale.exists(), "an earlier handoff for the slot is reaped");
        let mode = fs::metadata(handoff.path()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(
            fs::metadata(&auth).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(fs::read_to_string(handoff.path()).unwrap(), "tok-1\n");
        let path = handoff.path().to_owned();
        drop(handoff);
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn pane_script_exports_only_a_delivered_token_and_deletes_the_handoff() {
        let dir = tempfile::tempdir().unwrap();
        let token = parse_token(b"tok-2".to_vec()).unwrap();
        let handoff = TokenHandoff::write(dir.path(), "wt-claude", &token).unwrap();
        let err = dir.path().join("claude.err");
        let run = |handoff: &Path| {
            std::process::Command::new("bash")
                .args(["-c", &pane_script(), "_"])
                .arg(&err)
                .arg(handoff)
                .args([
                    "/bin/sh",
                    "-c",
                    "printf %s \"$CLAUDE_CODE_OAUTH_TOKEN${CLAUDE_CODE_USE_FUTURE-}\"",
                ])
                .env("CLAUDE_CODE_OAUTH_TOKEN", "inherited-work-token")
                .env("CLAUDE_CODE_USE_FUTURE", "1")
                .output()
                .unwrap()
        };
        let output = run(handoff.path());
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "tok-2");
        assert!(!handoff.path().exists(), "the pane deletes the handoff");
        // A missing handoff stops the launch instead of using any other token.
        let output = run(handoff.path());
        assert_eq!(output.status.code(), Some(MISSING_TOKEN_EXIT as i32));
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("was not started"),
            "{output:?}"
        );
    }
}
