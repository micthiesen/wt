//! The credentials wt reads with (the issue tracker's commands, an MCP
//! server's `token_command`) and which of them were refused. A refused
//! credential is one fact: every reader that needs it waits for it instead
//! of failing on its own, and the attention feed carries one line per
//! credential that turns green when it works again.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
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

/// The credential an automation's action reported refused by exiting
/// [`EXIT_CODE`].
pub fn automation(rule: &str) -> String {
    format!("automation {rule}")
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
/// Each credential is its own file, so processes that refuse or accept
/// different credentials never overwrite each other's record. Display
/// data: losing a file costs one more failed read.
#[derive(Clone, Debug, Default)]
pub struct Credentials {
    dir: Option<Arc<PathBuf>>,
    refused: Arc<Mutex<BTreeMap<String, Refusal>>>,
    changes: Arc<Changes>,
}

/// Counts the moments a credential may work again (accepted, or retried
/// by hand), and wakes whoever waits for one.
#[derive(Debug, Default)]
struct Changes {
    count: AtomicU64,
    notify: tokio::sync::Notify,
}

impl Credentials {
    /// The record of `config`'s repository, keeping only credentials it
    /// still configures: a removed MCP server or rule's entry is deleted.
    pub fn open(config: &wt_config::Config) -> Self {
        Self::at(dir(config), &configured(config))
    }

    fn at(dir: PathBuf, configured: &BTreeSet<String>) -> Self {
        let mut refused = read(&dir);
        refused.retain(|name, _| {
            let keep = configured.contains(name);
            if !keep {
                let _ = std::fs::remove_file(dir.join(file_name(name)));
            }
            keep
        });
        Self {
            refused: Arc::new(Mutex::new(refused)),
            dir: Some(Arc::new(dir)),
            changes: Arc::default(),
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
            self.save(name, Some(entry));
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
                self.save(name, None);
            }
            was
        };
        if was.is_some() {
            self.changed_now();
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

    /// A person asked for a refresh: the next reader of `name` tries it at
    /// once.
    pub fn retry_now(&self, name: &str, now_ms: i64) {
        if let Some(refusal) = self.lock().get_mut(name) {
            refusal.retry_at_ms = refusal.retry_at_ms.min(now_ms);
        }
        self.changed_now();
    }

    /// A person asked to refresh everything: every reader tries at once.
    pub fn retry_all(&self, now_ms: i64) {
        for refusal in self.lock().values_mut() {
            refusal.retry_at_ms = refusal.retry_at_ms.min(now_ms);
        }
        self.changed_now();
    }

    /// How many times a credential may have started working (accepted, or
    /// retried by hand); waiters compare it with what they last saw.
    pub fn generation(&self) -> u64 {
        self.changes.count.load(Ordering::Acquire)
    }

    /// Resolves at the next accept or retry by hand.
    pub async fn changed(&self) {
        self.changes.notify.notified().await;
    }

    fn changed_now(&self) {
        self.changes.count.fetch_add(1, Ordering::AcqRel);
        self.changes.notify.notify_waiters();
    }

    fn save(&self, name: &str, refusal: Option<&Refusal>) {
        let Some(dir) = &self.dir else { return };
        let path = dir.join(file_name(name));
        let saved = match refusal {
            Some(refusal) => write(&path, name, refusal),
            None => match std::fs::remove_file(&path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            },
        };
        if let Err(error) = saved {
            tracing::debug!(%error, path = %path.display(), "could not record a refused credential");
        }
    }
}

/// The credentials `config` reads with, by the names the book keeps.
fn configured(config: &wt_config::Config) -> BTreeSet<String> {
    config
        .issue_tracker
        .iter()
        .map(|_| ISSUE_TRACKER.to_owned())
        .chain(config.mcp_servers.keys().map(|name| mcp_server(name)))
        .chain(config.automations.iter().map(|rule| automation(&rule.id)))
        .collect()
}

/// One directory per repository, as the automation queue's report is one
/// file: a setup without a repository `.wt.toml` shares its cache root.
fn dir(config: &wt_config::Config) -> PathBuf {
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
    config.paths.cache_root.join(format!("credentials.{id}"))
}

/// A name is free text; its file is named by its bytes.
fn file_name(name: &str) -> String {
    let hex: String = name.bytes().map(|byte| format!("{byte:02x}")).collect();
    format!("{hex}.json")
}

#[derive(Serialize, Deserialize)]
struct Entry {
    name: String,
    #[serde(flatten)]
    refusal: Refusal,
}

fn read(dir: &Path) -> BTreeMap<String, Refusal> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return BTreeMap::new();
    };
    entries
        .flatten()
        .filter_map(|entry| std::fs::read(entry.path()).ok())
        .filter_map(|bytes| serde_json::from_slice::<Entry>(&bytes).ok())
        .map(|entry| (entry.name, entry.refusal))
        .collect()
}

fn write(path: &Path, name: &str, refusal: &Refusal) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(
        &mut file,
        &Entry {
            name: name.to_owned(),
            refusal: refusal.clone(),
        },
    )?;
    file.persist(path).map(drop).map_err(|error| error.error)
}

/// A record no reader has renewed for this long after its retry was due
/// is left by a process that stopped trying: the longest wait anything
/// keeps is an automation's hour.
const STALE_MS: i64 = 60 * 60 * 1000;

/// `wt doctor`'s lines: one per credential still refused that `config`
/// still reads with, as the last process that tried it recorded.
pub fn doctor_lines(config: &wt_config::Config, now_ms: i64) -> Vec<String> {
    lines(&dir(config), &configured(config), now_ms)
}

fn lines(dir: &Path, configured: &BTreeSet<String>, now_ms: i64) -> Vec<String> {
    read(dir)
        .into_iter()
        .filter(|(name, refusal)| {
            configured.contains(name) && now_ms < refusal.retry_at_ms.saturating_add(STALE_MS)
        })
        .map(|(name, refusal)| {
            let since = u64::try_from(refusal.since_ms)
                .ok()
                .and_then(crate::display_time::local_time_components)
                .map(|(_, _, _, hour, minute, _)| {
                    format!(" since {}", wt_core::clock_time(hour, minute))
                })
                .unwrap_or_default();
            // A held automation backs off from RETRY_MS up to an hour.
            let again = if name.starts_with("automation ") {
                "after up to an hour".to_owned()
            } else {
                format!("every {} minutes", RETRY_MS / 60_000)
            };
            format!(
                "warning credential: {name} refused{since}: {}. wt tries it again {again}, and at once on a refresh (r)",
                refusal.detail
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
            "acme-tracker: Acme rejected the tracker login refresh (invalid_grant); run `make fix` in a terminal to sign in again"
        ));
        assert!(!refused(
            Some(1),
            "acme-tracker: Cannot reach api.acme.example: <urlopen error [Errno 8] nodename nor servname provided, or not known>"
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

    fn names(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    /// One refusal holds every reader until it is due again, is told once
    /// however often it repeats, survives a restart, and clears on the
    /// first success.
    #[test]
    fn a_refusal_holds_readers_until_a_success_or_its_retry() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("credentials");
        let configured = names(&[ISSUE_TRACKER]);
        let credentials = Credentials::at(dir.clone(), &configured);
        let now = 1_000_000;
        assert_eq!(credentials.held(ISSUE_TRACKER, now), None);
        credentials.refuse(ISSUE_TRACKER, "run `make fix`", now);
        let held = credentials.held(ISSUE_TRACKER, now + 1).unwrap();
        assert_eq!(held.since_ms, now);
        assert!(credentials.held(ISSUE_TRACKER, now + RETRY_MS).is_none());
        credentials.refuse(ISSUE_TRACKER, "run `make fix`", now + RETRY_MS);
        let again = credentials.held(ISSUE_TRACKER, now + RETRY_MS + 1).unwrap();
        assert_eq!(again.since_ms, now, "the same refusal, still");

        let restarted = Credentials::at(dir.clone(), &configured);
        assert!(restarted.held(ISSUE_TRACKER, now + RETRY_MS + 1).is_some());
        let lines = lines(&dir, &configured, now + RETRY_MS + 1);
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].starts_with("warning credential: issue tracker refused")
                && lines[0].contains("run `make fix`"),
            "{lines:?}"
        );

        let seen = restarted.generation();
        restarted.retry_now(ISSUE_TRACKER, now + RETRY_MS + 2);
        assert!(restarted.held(ISSUE_TRACKER, now + RETRY_MS + 2).is_none());
        assert!(restarted.generation() > seen, "a refresh wakes waiters");
        restarted.accept(ISSUE_TRACKER);
        assert!(super::lines(&dir, &configured, now).is_empty());
        assert!(
            Credentials::at(dir, &configured)
                .held(ISSUE_TRACKER, now)
                .is_none()
        );
    }

    /// Two processes that each know one refusal keep both; doctor lists
    /// only what is still refused and still configured, and a credential
    /// no longer configured is dropped.
    #[test]
    fn processes_keep_each_others_refusals_and_stale_or_removed_ones_go() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("credentials");
        let server = mcp_server("acme");
        let configured = names(&[ISSUE_TRACKER, &server]);
        let now = 1_000_000;
        let one = Credentials::at(dir.clone(), &configured);
        let two = Credentials::at(dir.clone(), &configured);
        one.refuse(ISSUE_TRACKER, "run `make fix`", now);
        two.refuse(&server, "answered HTTP 401", now);
        assert_eq!(lines(&dir, &configured, now).len(), 2);
        // The second process accepting its own credential keeps the first's.
        two.accept(&server);
        assert_eq!(lines(&dir, &configured, now).len(), 1);

        // No reader renewed it for an hour past its retry: not listed.
        assert!(lines(&dir, &configured, now + RETRY_MS + STALE_MS).is_empty());

        // The tracker is no longer configured: its record goes.
        let without = names(&[&server]);
        assert!(lines(&dir, &without, now).is_empty());
        Credentials::at(dir.clone(), &without);
        assert!(read(&dir).is_empty());
    }
}
