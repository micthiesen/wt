//! The credentials wt reads with (the issue tracker's commands, an MCP
//! server's `token_command`) and which of them were refused. A refused
//! credential is one fact: every reader that needs it waits for it instead
//! of failing on its own, and the attention feed carries one line per
//! credential that turns green when it works again.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

use serde::{Deserialize, Serialize};
use wt_core::feed::{CredentialHealth, FeedEvent};

/// The exit status a command uses to say its credential needs a person:
/// sysexits' `EX_NOPERM`.
pub const EXIT_CODE: i32 = 77;
/// How long readers leave a refused credential alone before trying it
/// again. A refresh (`r`) tries it at once.
pub const RETRY_MS: i64 = 5 * 60 * 1000;
/// The tracker's `status_command` and the actions that require a tracker
/// issue share this credential.
pub const ISSUE_TRACKER: &str = "issue tracker";

/// The clock the book keeps time by.
pub fn now_ms() -> i64 {
    i64::try_from(crate::feeds::epoch_ms()).unwrap_or(i64::MAX)
}

/// An MCP server's credential, by its `[mcp_servers.<name>]` table.
pub fn mcp_server(name: &str) -> String {
    format!("MCP server {name}")
}

/// A call failed because its credential was refused. Readers stop at it
/// rather than retrying with other arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialDown {
    pub detail: String,
}

impl std::fmt::Display for CredentialDown {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.detail)
    }
}

impl std::error::Error for CredentialDown {}

/// OAuth's refusal codes (RFC 6749 5.2, RFC 6750 3.1): a helper that
/// prints one has had its login refused, whatever status it exits with.
const OAUTH_REFUSALS: [&str; 4] = [
    "invalid_grant",
    "invalid_token",
    "invalid_client",
    "unauthorized_client",
];

/// Whether a failed command says its credential was refused: it exited
/// [`EXIT_CODE`], or its stderr names an OAuth refusal code.
pub fn refused(code: Option<i32>, stderr: &str) -> bool {
    code == Some(EXIT_CODE)
        || stderr
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|word| OAUTH_REFUSALS.contains(&word))
}

/// What a refusing command said last, which is where helpers put the fix
/// (`run \`make fix\` to sign in again`).
pub fn last_line(stderr: &str) -> Option<String> {
    stderr
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .map(|line| wt_core::feed::cut(line, 300))
}

/// One refused credential.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Refusal {
    pub since_ms: i64,
    /// Until when readers leave it alone.
    pub retry_at_ms: i64,
    pub detail: String,
}

/// The refused credentials, shared by every reader of one process and
/// kept in the cache root so `wt doctor` and the next process see them.
/// Display data: losing the file costs one more failed read.
#[derive(Clone, Debug, Default)]
pub struct Credentials {
    path: Option<Arc<PathBuf>>,
    refused: Arc<Mutex<BTreeMap<String, Refusal>>>,
}

impl Credentials {
    pub fn open(config: &wt_config::Config) -> Self {
        Self::at(path(config))
    }

    fn at(path: PathBuf) -> Self {
        Self {
            refused: Arc::new(Mutex::new(read(&path))),
            path: Some(Arc::new(path)),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Refusal>> {
        self.refused.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The refusal readers of `name` are waiting out, if any.
    pub fn held(&self, name: &str, now_ms: i64) -> Option<Refusal> {
        self.lock()
            .get(name)
            .filter(|refusal| now_ms < refusal.retry_at_ms)
            .cloned()
    }

    /// A call with `name` was refused. Told on the attention feed when it
    /// begins and when what refused it changes, not on every try.
    pub fn refuse(&self, name: &str, detail: &str, now_ms: i64) {
        let news = {
            let mut refused = self.lock();
            let entry = refused.entry(name.to_owned()).or_insert_with(|| Refusal {
                since_ms: now_ms,
                retry_at_ms: now_ms,
                detail: String::new(),
            });
            entry.retry_at_ms = now_ms.saturating_add(RETRY_MS);
            let news = entry.detail != detail;
            entry.detail = detail.to_owned();
            self.save(&refused);
            news
        };
        if news {
            tracing::warn!(credential = name, detail, "credential refused");
            crate::feeds::record(
                name,
                None,
                FeedEvent::Credential {
                    name: name.to_owned(),
                    health: CredentialHealth::Refused,
                    detail: Some(detail.to_owned()),
                },
            );
        }
    }

    /// A call with `name` succeeded.
    pub fn accept(&self, name: &str) {
        let was = {
            let mut refused = self.lock();
            let was = refused.remove(name);
            if was.is_some() {
                self.save(&refused);
            }
            was
        };
        if was.is_some() {
            tracing::info!(credential = name, "credential works again");
            crate::feeds::record(
                name,
                None,
                FeedEvent::Credential {
                    name: name.to_owned(),
                    health: CredentialHealth::Restored,
                    detail: None,
                },
            );
        }
    }

    /// A person asked for a refresh: the next reader tries it at once.
    pub fn retry_now(&self, name: &str, now_ms: i64) {
        if let Some(refusal) = self.lock().get_mut(name) {
            refusal.retry_at_ms = refusal.retry_at_ms.min(now_ms);
        }
    }

    fn save(&self, refused: &BTreeMap<String, Refusal>) {
        let Some(path) = &self.path else { return };
        if let Err(error) = write(path, refused) {
            tracing::debug!(%error, path = %path.display(), "could not record refused credentials");
        }
    }
}

/// One file per repository, as the automation queue's report is: a setup
/// without a repository `.wt.toml` shares its cache root with others.
fn path(config: &wt_config::Config) -> PathBuf {
    let id: String = config
        .repo_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    config
        .paths
        .cache_root
        .join(format!("credentials.{id}.json"))
}

fn read(path: &Path) -> BTreeMap<String, Refusal> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn write(path: &Path, refused: &BTreeMap<String, Refusal>) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut file, refused)?;
    file.persist(path).map(drop).map_err(|error| error.error)
}

/// `wt doctor`'s lines: one per refused credential, as the last process
/// that tried it recorded.
pub fn doctor_lines(config: &wt_config::Config) -> Vec<String> {
    lines(&path(config))
}

fn lines(path: &Path) -> Vec<String> {
    read(path)
        .into_iter()
        .map(|(name, refusal)| {
            let since = u64::try_from(refusal.since_ms)
                .ok()
                .and_then(crate::display_time::local_time_components)
                .map(|(_, _, _, hour, minute, _)| {
                    format!(" since {}", wt_core::clock_time(hour, minute))
                })
                .unwrap_or_default();
            format!(
                "warning credential: {name} refused{since}: {}. wt tries it again every {} minutes, and at once on a refresh (r)",
                refusal.detail,
                RETRY_MS / 60_000
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_auth_refusal_is_exit_77_or_an_oauth_code_and_nothing_else() {
        assert!(refused(Some(77), ""));
        assert!(refused(
            Some(1),
            "cozee-tracker: Cozee rejected the tracker login refresh (invalid_grant); run `make fix` in a terminal to sign in again"
        ));
        assert!(!refused(
            Some(1),
            "cozee-tracker: Cannot reach api.getcozee.ai: <urlopen error [Errno 8] nodename nor servname provided, or not known>"
        ));
        assert!(!refused(Some(1), "not_invalid_grant_here"));
        assert!(!refused(None, "killed"));
    }

    #[test]
    fn the_fix_is_the_last_line_said() {
        assert_eq!(
            last_line("Traceback\n  refresh failed\nrun `make fix` to sign in\n\n").as_deref(),
            Some("run `make fix` to sign in")
        );
        assert_eq!(last_line(" \n"), None);
    }

    /// One refusal holds every reader until it is due again, is told once
    /// however often it repeats, survives a restart, and clears on the
    /// first success.
    #[test]
    fn a_refusal_holds_readers_until_a_success_or_its_retry() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("credentials.json");
        let credentials = Credentials::at(file.clone());
        let now = 1_000_000;
        assert_eq!(credentials.held(ISSUE_TRACKER, now), None);
        credentials.refuse(ISSUE_TRACKER, "run `make fix`", now);
        let held = credentials.held(ISSUE_TRACKER, now + 1).unwrap();
        assert_eq!(held.since_ms, now);
        assert!(credentials.held(ISSUE_TRACKER, now + RETRY_MS).is_none());
        credentials.refuse(ISSUE_TRACKER, "run `make fix`", now + RETRY_MS);
        let again = credentials.held(ISSUE_TRACKER, now + RETRY_MS + 1).unwrap();
        assert_eq!(again.since_ms, now, "the same refusal, still");

        let restarted = Credentials::at(file.clone());
        assert!(restarted.held(ISSUE_TRACKER, now + RETRY_MS + 1).is_some());
        let lines = lines(&file);
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].starts_with("warning credential: issue tracker refused")
                && lines[0].contains("run `make fix`"),
            "{lines:?}"
        );

        restarted.retry_now(ISSUE_TRACKER, now + RETRY_MS + 2);
        assert!(restarted.held(ISSUE_TRACKER, now + RETRY_MS + 2).is_none());
        restarted.accept(ISSUE_TRACKER);
        assert!(super::lines(&file).is_empty());
        assert!(Credentials::at(file).held(ISSUE_TRACKER, now).is_none());
    }
}
