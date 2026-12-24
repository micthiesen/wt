//! wt's Claude Code mod and the inbox it reads.
//!
//! Each Claude session wt starts loads the mod (`--plugin-dir`) and gets
//! an inbox directory (`WT_CLAUDE_INBOX`). A send writes the message into
//! the inbox; the mod claims it and submits it with `$.prompt.submit`
//! (`asUser`) or runs it with `$.command.run`. Claude Code 2.1.339 and
//! later are compiled ahead of time and ignore `BUN_INSPECT`, so this
//! replaces the Inspector route for the sessions wt starts. Claude Code's own
//! messages between sessions are not used: they arrive marked as not typed by
//! the user, and agents then asked again for approval already given.
//!
//! The protocol rests on `rename` being atomic: wt posts `new/<id>.json`,
//! the mod claims it by renaming it into `cur/`, and wt withdraws one the
//! mod has not claimed by renaming it away. Whichever rename succeeds owns
//! the message, so a withdrawn message was provably never submitted and a
//! claimed one is never sent by another route.

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde_json::Value;
use sha2::{Digest, Sha256};

const REGISTER_JS: &str = include_str!("wt_mod.js");
/// The plugin's name, which Claude Code shows on the line it draws above a
/// prompt the mod submitted ("Prompt from the wt plugin").
const MOD_NAME: &str = "wt";
pub const INBOX_ENV: &str = "WT_CLAUDE_INBOX";
/// The mod rewrites `ready` every 5 s; one older than this is a mod that
/// stopped, or a process that exited.
const READY_FRESH: Duration = Duration::from_secs(20);

fn mod_files() -> [(&'static str, String); 3] {
    [
        (
            ".claude-plugin/plugin.json",
            serde_json::json!({
                "name": MOD_NAME,
                "version": "1.0.0",
                "description": "Delivers wt's messages to this Claude Code session",
                "author": {"name": "wt"},
            })
            .to_string(),
        ),
        (
            "hooks/hooks.json",
            serde_json::json!({"modules": ["./register.js"]}).to_string(),
        ),
        ("hooks/register.js", REGISTER_JS.to_owned()),
    ]
}

/// Write the mod under `<cache>/claude-mod/<content hash>` and return that
/// directory. A running session keeps the copy it loaded: a new wt writes
/// a new directory beside it and never changes an old one. Claude Code
/// adds type declarations inside the directory it loads, so only wt's own
/// files are compared.
pub fn ensure_mod(cache_dir: &Path) -> io::Result<PathBuf> {
    let files = mod_files();
    let mut hash = Sha256::new();
    for (name, body) in &files {
        hash.update(name.as_bytes());
        hash.update([0]);
        hash.update(body.as_bytes());
        hash.update([0]);
    }
    let digest = hash.finalize();
    let id: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    let root = cache_dir.join("claude-mod");
    let dir = root.join(id);
    let complete = |dir: &Path| {
        files
            .iter()
            .all(|(name, body)| fs::read_to_string(dir.join(name)).ok().as_deref() == Some(body))
    };
    if complete(&dir) {
        return Ok(dir);
    }
    fs::create_dir_all(&root)?;
    // A second attempt covers an incomplete directory left in the way (a
    // write cut short), which is removed first.
    for attempt in 0..2 {
        let staging = root.join(format!(".{}.{}", std::process::id(), unique()));
        for (name, body) in &files {
            let path = staging.join(name);
            fs::create_dir_all(path.parent().expect("mod file has a parent"))?;
            fs::write(path, body)?;
        }
        let renamed = fs::rename(&staging, &dir);
        if renamed.is_err() {
            let _ = fs::remove_dir_all(&staging);
        }
        // Another process may have finished the same directory first.
        if complete(&dir) {
            return Ok(dir);
        }
        if attempt == 0 {
            let _ = fs::remove_dir_all(&dir);
        } else {
            renamed?;
        }
    }
    Err(io::Error::other(format!(
        "could not write {}",
        dir.display()
    )))
}

fn unique() -> u64 {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Why managed settings would make Claude Code refuse `--plugin-dir`, if
/// they do. `disableSideloadFlags` makes Claude Code exit at startup
/// naming the flag, so wt must leave the flag out rather than pass it: the
/// session then starts as before and sends fall back. Read from the managed
/// settings files, the cached server-managed settings and the MDM profile;
/// an unreadable file is no evidence either way and reads as no block.
pub fn sideload_blocked(home: &Path, config_dir: Option<&Path>) -> Option<String> {
    let managed = if cfg!(target_os = "macos") {
        Path::new("/Library/Application Support/ClaudeCode")
    } else {
        Path::new("/etc/claude-code")
    };
    let mut files = vec![managed.join("managed-settings.json")];
    let mut dropins: Vec<_> = fs::read_dir(managed.join("managed-settings.d"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    dropins.sort();
    files.extend(dropins);
    files.push(home.join(".claude").join("remote-settings.json"));
    if let Some(dir) = config_dir.filter(|dir| !dir.as_os_str().is_empty()) {
        files.push(dir.join("remote-settings.json"));
    }
    for path in &files {
        if let Ok(text) = fs::read_to_string(path)
            && let Ok(value) = serde_json::from_str::<Value>(&text)
            && sets_sideload_block(&value)
        {
            return Some(format!("{} sets disableSideloadFlags", path.display()));
        }
    }
    if cfg!(target_os = "macos") {
        // A configuration profile is a plist, binary or XML; its key names
        // are stored as plain strings either way.
        let mut profiles = vec![PathBuf::from(
            "/Library/Managed Preferences/com.anthropic.claudecode.plist",
        )];
        if let Ok(user) = std::env::var("USER") {
            profiles.push(
                Path::new("/Library/Managed Preferences")
                    .join(user)
                    .join("com.anthropic.claudecode.plist"),
            );
        }
        for path in profiles {
            if fs::read(&path).is_ok_and(|bytes| {
                bytes
                    .windows(b"disableSideloadFlags".len())
                    .any(|window| window == b"disableSideloadFlags")
            }) {
                return Some(format!("{} names disableSideloadFlags", path.display()));
            }
        }
    }
    None
}

fn sets_sideload_block(value: &Value) -> bool {
    match value {
        Value::Object(map) => map.iter().any(|(key, value)| {
            (key == "disableSideloadFlags" && value.as_bool() == Some(true))
                || sets_sideload_block(value)
        }),
        Value::Array(items) => items.iter().any(sets_sideload_block),
        _ => false,
    }
}

/// The inbox of one tmux slot.
pub fn inbox_dir(cache_dir: &Path, tmux_name: &str) -> PathBuf {
    cache_dir.join("inbox").join(tmux_name)
}

/// Create the inbox and its parts with mode 0700, and assert that mode
/// again: `mkdir`'s mode applies only when it creates. Anyone who can
/// write here can make the session run a prompt.
pub fn prepare_inbox(dir: &Path) -> io::Result<()> {
    let root = dir.parent().expect("inbox has a parent");
    for path in [
        root,
        dir,
        &dir.join("new"),
        &dir.join("cur"),
        &dir.join("tmp"),
    ] {
        fs::create_dir_all(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        }
    }
    Ok(())
}

/// Record that this launch left the mod out, and why, for the send that
/// would otherwise report only that the mod never checked in. A launch with
/// the mod clears it.
pub fn record_launch(dir: &Path, skipped: Option<&str>) -> io::Result<()> {
    let path = dir.join("disabled");
    match skipped {
        Some(reason) => fs::write(path, reason),
        None => match fs::remove_file(path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        },
    }
}

/// Whether the mod runs in the session's current process.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InboxLiveness {
    Live,
    /// The launch left the mod out (managed settings refuse `--plugin-dir`).
    Disabled(String),
    /// No mod has checked in for this process: a session started before
    /// wt shipped the mod, Claude Code too old for mods, or mods turned
    /// off by managed settings.
    NotLoaded(String),
}

/// `started_at_ms` is when the session's process registered with Claude
/// Code. A `ready` written before then belongs to an earlier process.
pub fn inbox_liveness(dir: &Path, started_at_ms: i64, now_ms: i64) -> InboxLiveness {
    if let Ok(reason) = fs::read_to_string(dir.join("disabled")) {
        return InboxLiveness::Disabled(reason.trim().to_owned());
    }
    let Some(written) = ready_written_ms(dir) else {
        return InboxLiveness::NotLoaded(
            "wt's Claude Code mod has never checked in for this session: it was started before wt delivered through the mod, or Claude Code did not load it".into(),
        );
    };
    if written < started_at_ms {
        return InboxLiveness::NotLoaded(
            "wt's Claude Code mod has not checked in since this session's process started".into(),
        );
    }
    let age = now_ms.saturating_sub(written);
    if age > READY_FRESH.as_millis() as i64 {
        return InboxLiveness::NotLoaded(format!(
            "wt's Claude Code mod last checked in {}s ago",
            age / 1000
        ));
    }
    InboxLiveness::Live
}

/// Whether the mod that last checked in honours a steer flag. A mod from
/// before wt could steer ignores the flag and queues the message, so it is
/// not asked to.
pub fn inbox_steers(dir: &Path) -> bool {
    fs::read_to_string(dir.join("ready"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .is_some_and(|ready| ready.get("steer").and_then(Value::as_bool) == Some(true))
}

/// When the mod last checked in.
pub fn ready_written_ms(dir: &Path) -> Option<i64> {
    fs::metadata(dir.join("ready"))
        .and_then(|meta| meta.modified())
        .ok()
        .map(epoch_ms)
}

/// Whether the mod that last checked in answers `InboxMessage::Settings`.
/// An older one would take the query for a prompt, so it is never sent one.
pub fn inbox_reads_settings(dir: &Path) -> bool {
    fs::read_to_string(dir.join("ready"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .is_some_and(|ready| ready.get("settings").and_then(Value::as_bool) == Some(true))
}

/// The liveness of a slot's inbox for a check that has no registry entry
/// to compare against (`wt claude selftest`): recency alone.
pub fn inbox_liveness_now(cache_dir: &Path, tmux_name: &str) -> InboxLiveness {
    inbox_liveness(&inbox_dir(cache_dir, tmux_name), 0, now_ms())
}

/// What a message asks the mod to do.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InboxMessage {
    Prompt(String),
    /// A prompt for the running turn: Claude Code takes it in after the
    /// tool calls under way, interrupting nothing, or starts a turn with it
    /// when none is running.
    Steer(String),
    Command {
        name: String,
        args: String,
    },
    /// Report the session's settings (`SessionSettings`); submits nothing.
    Settings,
}

impl InboxMessage {
    fn to_json(&self) -> Value {
        match self {
            Self::Prompt(text) => serde_json::json!({"text": text}),
            Self::Steer(text) => serde_json::json!({"text": text, "steer": true}),
            Self::Command { name, args } => serde_json::json!({"command": name, "args": args}),
            Self::Settings => serde_json::json!({"settings": true}),
        }
    }
}

/// What the mod reported for a claimed message.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InboxResult {
    /// Submitted, or the command ran.
    Submitted,
    /// Claude Code refused or dropped it before running it (after Esc).
    Dropped(String),
    /// The mod did not submit it (no such command, unreadable message).
    Refused(String),
    /// The submit failed in a way that does not say whether it ran.
    Error(String),
    /// The answer to `InboxMessage::Settings`.
    Settings(SessionSettings),
}

/// What a restart of the session would lose or change, as its mod read it.
#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSettings {
    /// Characters typed in the prompt box and not sent.
    pub draft_chars: u64,
    /// The permission mode as settings spell it (`default`, `plan`).
    pub mode: Option<String>,
    /// The main loop's model, as `/model` shows it.
    pub model: Option<String>,
    /// Permission rules and directories granted for this session alone;
    /// `None` when the engine does not say.
    pub session_grants: Option<u64>,
}

fn parse_result(text: &str) -> InboxResult {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return InboxResult::Error(format!("unreadable result: {text}"));
    };
    let field = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    if let Some(settings) = value.get("settings") {
        return match serde_json::from_value(settings.clone()) {
            Ok(settings) => InboxResult::Settings(settings),
            Err(error) => InboxResult::Error(format!("unreadable settings: {error}")),
        };
    }
    if value.get("submitted").and_then(Value::as_bool) == Some(true) {
        InboxResult::Submitted
    } else if let Some(reason) = field("dropped") {
        InboxResult::Dropped(reason)
    } else if let Some(reason) = field("refused") {
        InboxResult::Refused(reason)
    } else {
        InboxResult::Error(field("error").unwrap_or_else(|| format!("unknown result: {text}")))
    }
}

/// A message posted to an inbox.
#[derive(Debug)]
pub struct Posted {
    dir: PathBuf,
    id: String,
}

/// Post `message`: written whole under `tmp/`, then renamed into `new/`,
/// so the mod never reads a partial file.
pub fn post(dir: &Path, message: &InboxMessage) -> io::Result<Posted> {
    post_json(dir, &message.to_json())
}

/// [`post`] for a message the mod must not submit again on its own when a
/// person takes it out of Claude Code's queue. A mod from before this flag
/// holds it as it does any other.
pub fn post_unheld(dir: &Path, message: &InboxMessage) -> io::Result<Posted> {
    let mut json = message.to_json();
    json["hold"] = false.into();
    post_json(dir, &json)
}

fn post_json(dir: &Path, message: &Value) -> io::Result<Posted> {
    let id = format!("{:013}-{}-{}", now_ms(), std::process::id(), unique());
    let staged = dir.join("tmp").join(format!("{id}.json"));
    fs::write(&staged, message.to_string())?;
    if let Err(error) = fs::rename(&staged, dir.join("new").join(format!("{id}.json"))) {
        let _ = fs::remove_file(&staged);
        return Err(error);
    }
    Ok(Posted {
        dir: dir.to_owned(),
        id,
    })
}

impl Posted {
    fn waiting(&self) -> PathBuf {
        self.dir.join("new").join(format!("{}.json", self.id))
    }

    fn result_path(&self) -> PathBuf {
        self.dir.join("cur").join(format!("{}.result", self.id))
    }

    /// Whether the mod has taken it. Advisory: only [`Posted::withdraw`]
    /// settles who owns a message that may be taken at this moment.
    pub fn claimed(&self) -> bool {
        !self.waiting().exists()
    }

    /// Take the message back. `Ok(true)`: it was never claimed and never
    /// will be. `Ok(false)`: the mod claimed it first. An error leaves it
    /// unknown: the mod may still claim it.
    pub fn withdraw(&self) -> io::Result<bool> {
        let aside = self.dir.join("tmp").join(format!("{}.withdrawn", self.id));
        match fs::rename(self.waiting(), &aside) {
            Ok(()) => {
                let _ = fs::remove_file(aside);
                Ok(true)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub fn result(&self) -> Option<InboxResult> {
        fs::read_to_string(self.result_path())
            .ok()
            .map(|text| parse_result(&text))
    }

    /// Remove the claimed copy and its result. A result the mod writes
    /// later (a submit resolves when its turn starts) stays in the inbox.
    pub fn finish(&self) {
        let _ = fs::remove_file(self.dir.join("cur").join(format!("{}.json", self.id)));
        let _ = fs::remove_file(self.result_path());
    }

    pub fn id(&self) -> &str {
        &self.id
    }
}

/// Why the mod did not run message `id`, once it has said so.
pub fn refusal(dir: &Path, id: &str) -> Option<String> {
    let posted = Posted {
        dir: dir.to_owned(),
        id: id.to_owned(),
    };
    match posted.result()? {
        InboxResult::Refused(why) | InboxResult::Dropped(why) => Some(why),
        _ => None,
    }
}

fn epoch_ms(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

pub(crate) fn now_ms() -> i64 {
    epoch_ms(SystemTime::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inbox() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = inbox_dir(tmp.path(), "manager~manager");
        prepare_inbox(&dir).unwrap();
        (tmp, dir)
    }

    /// The mod's side of a claim, as `claim` in wt_mod.js does it.
    fn mod_claims(dir: &Path, posted: &Posted) -> bool {
        fs::rename(
            dir.join("new").join(format!("{}.json", posted.id)),
            dir.join("cur").join(format!("{}.json", posted.id)),
        )
        .is_ok()
    }

    fn mod_answers(dir: &Path, posted: &Posted, result: &str) {
        fs::write(
            dir.join("cur").join(format!("{}.result", posted.id)),
            result,
        )
        .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_inbox_is_private_and_its_mode_is_asserted_again() {
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, dir) = inbox();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        prepare_inbox(&dir).unwrap();
        for path in [dir.parent().unwrap(), &dir, &dir.join("new")] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
    }

    #[test]
    fn a_posted_message_is_whole_and_waits_in_new() {
        let (_tmp, dir) = inbox();
        let posted = post(&dir, &InboxMessage::Prompt("[manager] rebase".into())).unwrap();
        let body =
            fs::read_to_string(dir.join("new").join(format!("{}.json", posted.id()))).unwrap();
        assert_eq!(body, r#"{"text":"[manager] rebase"}"#);
        assert!(!posted.claimed());
        assert_eq!(fs::read_dir(dir.join("tmp")).unwrap().count(), 0);
        let command = post(
            &dir,
            &InboxMessage::Command {
                name: "start".into(),
                args: "now".into(),
            },
        )
        .unwrap();
        let body =
            fs::read_to_string(dir.join("new").join(format!("{}.json", command.id()))).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            serde_json::json!({"command": "start", "args": "now"})
        );
        // Ids sort in posting order, which is the order the mod takes them.
        assert!(posted.id() < command.id());
        let steer = post(&dir, &InboxMessage::Steer("look at B4 first".into())).unwrap();
        let body =
            fs::read_to_string(dir.join("new").join(format!("{}.json", steer.id()))).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            serde_json::json!({"text": "look at B4 first", "steer": true})
        );
    }

    /// A session started before wt could steer runs a mod that would queue
    /// a steer message as an ordinary one; its ready says nothing of steer.
    #[test]
    fn only_a_mod_that_says_so_is_asked_to_steer() {
        let (_tmp, dir) = inbox();
        assert!(!inbox_steers(&dir));
        fs::write(dir.join("ready"), r#"{"protocol":1,"at":1}"#).unwrap();
        assert!(!inbox_steers(&dir));
        fs::write(dir.join("ready"), r#"{"protocol":1,"at":1,"steer":true}"#).unwrap();
        assert!(inbox_steers(&dir));
    }

    /// The mod's ready line and wt's reading of it agree.
    #[test]
    fn the_shipped_mod_says_it_steers() {
        assert!(REGISTER_JS.contains("steer: STEERS"));
        assert!(REGISTER_JS.contains("const STEERS = true"));
        assert!(REGISTER_JS.contains("args.wait = false"));
    }

    #[test]
    fn an_unclaimed_message_is_withdrawn_and_the_mod_can_no_longer_take_it() {
        let (_tmp, dir) = inbox();
        let posted = post(&dir, &InboxMessage::Prompt("hello".into())).unwrap();
        assert!(posted.withdraw().unwrap());
        assert!(!mod_claims(&dir, &posted));
        assert_eq!(fs::read_dir(dir.join("new")).unwrap().count(), 0);
        assert_eq!(fs::read_dir(dir.join("tmp")).unwrap().count(), 0);
    }

    #[test]
    fn a_message_the_mod_claimed_first_cannot_be_withdrawn() {
        let (_tmp, dir) = inbox();
        let posted = post(&dir, &InboxMessage::Prompt("hello".into())).unwrap();
        assert!(mod_claims(&dir, &posted));
        assert!(posted.claimed());
        // The race is settled by the rename: the loser is told, never both.
        assert!(!posted.withdraw().unwrap());
        assert_eq!(posted.result(), None, "claimed, no result yet");
    }

    #[test]
    fn results_say_whether_the_message_may_have_run() {
        let (_tmp, dir) = inbox();
        let cases = [
            (r#"{"submitted":true}"#, InboxResult::Submitted),
            (
                r#"{"dropped":"the session was stopped and nobody has sent input since"}"#,
                InboxResult::Dropped(
                    "the session was stopped and nobody has sent input since".into(),
                ),
            ),
            (
                r#"{"refused":"this session has no /nope command"}"#,
                InboxResult::Refused("this session has no /nope command".into()),
            ),
            (r#"{"error":"boom"}"#, InboxResult::Error("boom".into())),
            // Anything else may have run.
            (
                r#"{"who":"knows"}"#,
                InboxResult::Error(r#"unknown result: {"who":"knows"}"#.into()),
            ),
            (
                "not json",
                InboxResult::Error("unreadable result: not json".into()),
            ),
        ];
        for (body, expected) in cases {
            let posted = post(&dir, &InboxMessage::Prompt("x".into())).unwrap();
            assert!(mod_claims(&dir, &posted));
            mod_answers(&dir, &posted, body);
            assert_eq!(posted.result(), Some(expected));
            posted.finish();
            assert_eq!(posted.result(), None);
        }
        assert_eq!(fs::read_dir(dir.join("cur")).unwrap().count(), 0);
    }

    #[test]
    fn liveness_needs_a_fresh_ready_from_the_current_process() {
        let (_tmp, dir) = inbox();
        let now = now_ms();
        assert!(matches!(
            inbox_liveness(&dir, now - 1000, now),
            InboxLiveness::NotLoaded(_)
        ));
        fs::write(dir.join("ready"), "{}").unwrap();
        let written = epoch_ms(fs::metadata(dir.join("ready")).unwrap().modified().unwrap());
        assert_eq!(
            inbox_liveness(&dir, written - 1000, written + 1000),
            InboxLiveness::Live
        );
        // Written by the process before this one.
        assert!(matches!(
            inbox_liveness(&dir, written + 1, written + 1000),
            InboxLiveness::NotLoaded(reason) if reason.contains("since this session's process started")
        ));
        // A mod that stopped checking in.
        assert!(matches!(
            inbox_liveness(&dir, written - 1000, written + 60_000),
            InboxLiveness::NotLoaded(reason) if reason.contains("60s ago")
        ));
        record_launch(&dir, Some("managed settings set disableSideloadFlags")).unwrap();
        assert_eq!(
            inbox_liveness(&dir, written - 1000, written + 1000),
            InboxLiveness::Disabled("managed settings set disableSideloadFlags".into())
        );
        record_launch(&dir, None).unwrap();
        assert_eq!(
            inbox_liveness(&dir, written - 1000, written + 1000),
            InboxLiveness::Live
        );
    }

    #[test]
    fn the_mod_is_written_once_per_content_and_a_loaded_copy_is_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let first = ensure_mod(tmp.path()).unwrap();
        assert!(first.starts_with(tmp.path().join("claude-mod")));
        let manifest: Value = serde_json::from_str(
            &fs::read_to_string(first.join(".claude-plugin/plugin.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(manifest["name"], "wt");
        assert_eq!(
            fs::read_to_string(first.join("hooks/register.js")).unwrap(),
            REGISTER_JS
        );
        // Claude Code writes its type declarations into the directory it loads.
        fs::create_dir_all(first.join(".claude-plugin/types")).unwrap();
        fs::write(first.join(".claude-plugin/types/index.d.ts"), "x").unwrap();
        assert_eq!(ensure_mod(tmp.path()).unwrap(), first);
        // A damaged copy is replaced whole.
        fs::write(first.join("hooks/register.js"), "broken").unwrap();
        assert_eq!(ensure_mod(tmp.path()).unwrap(), first);
        assert_eq!(
            fs::read_to_string(first.join("hooks/register.js")).unwrap(),
            REGISTER_JS
        );
        let leftovers: Vec<_> = fs::read_dir(tmp.path().join("claude-mod"))
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with('.'))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn a_sideload_block_is_found_anywhere_in_a_settings_object() {
        assert!(sets_sideload_block(
            &serde_json::json!({"disableSideloadFlags": true})
        ));
        assert!(sets_sideload_block(
            &serde_json::json!({"settings": {"disableSideloadFlags": true}})
        ));
        assert!(!sets_sideload_block(
            &serde_json::json!({"disableSideloadFlags": false})
        ));
        assert!(!sets_sideload_block(&serde_json::json!({"env": {}})));
    }

    #[test]
    fn the_cached_server_settings_can_block_the_mod() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join(".claude")).unwrap();
        fs::write(
            tmp.path().join(".claude/remote-settings.json"),
            r#"{"disableSideloadFlags": true}"#,
        )
        .unwrap();
        let reason = sideload_blocked(tmp.path(), None);
        // A machine with managed settings of its own may report those first.
        assert!(reason.is_some_and(|reason| reason.contains("disableSideloadFlags")));
    }

    #[test]
    fn a_settings_answer_is_read_and_only_a_mod_that_says_so_is_asked() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(!inbox_reads_settings(tmp.path()));
        fs::write(tmp.path().join("ready"), r#"{"protocol":1,"steer":true}"#).unwrap();
        assert!(!inbox_reads_settings(tmp.path()));
        fs::write(
            tmp.path().join("ready"),
            r#"{"protocol":1,"steer":true,"settings":true}"#,
        )
        .unwrap();
        assert!(inbox_reads_settings(tmp.path()));
        assert_eq!(
            parse_result(
                r#"{"settings":{"draftChars":3,"mode":"plan","model":"haiku","sessionGrants":null}}"#
            ),
            InboxResult::Settings(SessionSettings {
                draft_chars: 3,
                mode: Some("plan".into()),
                model: Some("haiku".into()),
                session_grants: None,
            })
        );
        assert!(matches!(
            parse_result(r#"{"settings":{"mode":"plan"}}"#),
            InboxResult::Error(_)
        ));
    }
}
