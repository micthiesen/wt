//! Prompts Claude Code sessions have open, and the person's answers to them
//! from the board.
//!
//! wt installs a second `PermissionRequest` hook (`wt _claude-hook await`,
//! [`follow`]) beside the recorder. It publishes the prompt as a record in
//! [`prompt_dir`], waits while the dialog is open, and passes on the answer
//! a person gave on the board. What this rests on, measured with Claude Code
//! 2.1.358:
//!
//! - The session's own dialog opens at once, while its hooks still run, and
//!   whichever answers first wins: Claude Code ignores a hook that returns
//!   after the dialog was answered. A hook that dies, times out or returns
//!   nothing leaves the dialog as it was.
//! - A hook is not told that the dialog was answered with a "Yes" in the
//!   terminal (Esc sends it SIGTERM), so it watches the session's registry
//!   entry, `waiting` while a dialog is open, and the pane.
//! - A subagent's dialog opens only after its hooks have returned. The hook
//!   for one therefore returns at once and a detached process follows the
//!   dialog instead ([`Answers::ByKey`]); it can answer only by pressing the
//!   choice's digit, and only in a dialog that shows the whole call.
//!
//! An answer is a file the host puts beside the record and the follower
//! claims by renaming it, as in the mod's inbox (`super::plugin`): whichever
//! rename succeeds owns it, so an answer the host took back was provably
//! never passed on, and one the follower claimed is never sent again. The
//! host does this under a lock per prompt, and the follower compares the
//! answer's witness with the prompt it shows at that moment.
//!
//! wt offers no command, automation or page that answers one of these: the
//! only caller of [`answer`] is the board's own key press.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use wt_core::prompt::{OpenPrompt, PromptAnswer, PromptSeen};
use wt_tmux::{PaneTarget, TmuxClient};

use super::prompt_screen::{Ask, Read, Route, answered_input, dialog, refusal};

/// Raised when a record's meaning changes. A record of another schema is
/// not shown, so its prompt is answered in the session.
const SCHEMA: u32 = 1;

const TICK: Duration = Duration::from_millis(100);
/// A process this one forks holds its open locks until it execs, so a lock
/// just released can read as taken for a moment.
const LOCKED_WITHIN: Duration = Duration::from_millis(300);
/// How often an open dialog is looked at again, while it is new and later.
/// An answer looks once more, and the registry says when it closes.
const LOOK: Duration = Duration::from_millis(700);
const LOOK_LATER: Duration = Duration::from_secs(5);
const NEW_FOR: Duration = Duration::from_secs(60);
/// How long after its hook started a dialog may take to open. It is up
/// before the hook starts in the main session. A build that held it back
/// until the hook returned would delay it by this much and no more.
const OPENS_WITHIN: Duration = Duration::from_millis(1_000);
/// The same for a subagent's dialog, which opens after the hook.
const AGENT_OPENS_WITHIN: Duration = Duration::from_secs(10);
/// How long a dialog that does not read as this ask's is looked at before
/// the prompt is shown as one to answer in the session.
const UNREAD_AFTER: Duration = Duration::from_millis(1_500);
/// How long a dialog has to close after its digit was pressed.
const CLOSES_WITHIN: Duration = Duration::from_secs(4);
/// How long the host waits for the follower to claim an answer.
const CLAIM_WITHIN: Duration = Duration::from_secs(3);
/// How long the host then waits for Claude Code to take it.
const TAKEN_WITHIN: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 6 });
/// When the follower puts away an answer whose host never came back for it.
const FORGOTTEN_AFTER: Duration = Duration::from_secs(10);
/// How long the files of a prompt nothing follows are kept: its host may
/// still be reading them.
const ORPHANED_AFTER: Duration = Duration::from_secs(60 * 60);

pub fn prompt_dir(cache_dir: &Path) -> PathBuf {
    super::hooks::hook_dir(cache_dir).join("prompts")
}

/// [`prompt_dir`], from the snapshot directory a hook is given.
pub fn prompts_beside(state: &Path) -> Option<PathBuf> {
    Some(state.parent()?.join("prompts"))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptRecord {
    schema: u32,
    /// The Claude Code process that asks.
    pub pid: u32,
    /// The tmux session it runs in, which names its worktree.
    pub tmux_session: String,
    /// Claude Code's registry entry for `pid`.
    registry: PathBuf,
    pub prompt: OpenPrompt,
}

/// Whether the tmux session `name` is one of the worktree or special slot
/// `slug`: its own, or a named one beside it (`slug~name`).
pub fn is_session_of(name: &str, slug: &str) -> bool {
    name == slug
        || name
            .rsplit_once('~')
            .is_some_and(|(owner, _)| owner == slug)
}

/// What became of an answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnswerOutcome {
    /// Claude Code took it.
    Taken,
    /// The prompt is not the one the answer was given for, or is gone.
    /// Nothing was passed on.
    Stale(String),
    /// It may or may not have reached Claude Code.
    Uncertain(String),
}

#[derive(Debug, Serialize, Deserialize)]
struct SentAnswer {
    seen: PromptSeen,
    answer: PromptAnswer,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum FollowerSays {
    /// Passed on to the hook's output; Claude Code reads it as the hook ends.
    Printed,
    /// Its key was pressed and the dialog closed.
    Closed,
    Stale(String),
    Uncertain(String),
}

/// The files of one prompt.
struct Files {
    dir: PathBuf,
    id: String,
}

impl Files {
    fn new(dir: &Path, id: &str) -> Option<Self> {
        super::hooks::safe_id(id).map(|id| Self {
            dir: dir.to_owned(),
            id: id.to_owned(),
        })
    }

    fn path(&self, kind: &str) -> PathBuf {
        self.dir.join(format!("{}.{kind}", self.id))
    }

    fn write(&self, kind: &str, value: &impl Serialize) -> std::io::Result<()> {
        write_private(&self.path(kind), &serde_json::to_vec(value)?)
    }

    fn read<T: serde::de::DeserializeOwned>(&self, kind: &str) -> Option<T> {
        serde_json::from_slice(&fs::read(self.path(kind)).ok()?).ok()
    }

    fn remove(&self) {
        for kind in ["json", "answer", "claimed", "result", "lock", "alive"] {
            let _ = fs::remove_file(self.path(kind));
        }
    }

    fn put_away_answer(&self) {
        let _ = fs::remove_file(self.path("result"));
        let _ = fs::remove_file(self.path("claimed"));
    }

    /// Whether the follower runs: it holds a lock for as long as it does,
    /// which the system releases however it ends.
    fn followed(&self) -> bool {
        let Ok(file) = fs::File::open(self.path("alive")) else {
            return false;
        };
        !try_lock(&file)
    }
}

/// A prompt holds commands and file contents: only this user reads it.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut staged = path.as_os_str().to_owned();
    staged.push(format!(".{}.tmp", std::process::id()));
    let staged = PathBuf::from(staged);
    let mut file = fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&staged)?;
    file.write_all(bytes)?;
    drop(file);
    fs::rename(&staged, path).inspect_err(|_| {
        let _ = fs::remove_file(&staged);
    })
}

fn try_lock(file: &fs::File) -> bool {
    use std::os::fd::AsRawFd;
    // SAFETY: the descriptor is open for the duration of the call.
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

fn open_lock(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(path)
}

/// Remove what followers and hosts that were killed left behind.
pub(super) fn prune(dir: &Path) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let Some((id, _)) = name.to_str().and_then(|name| name.split_once('.')) else {
            continue;
        };
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age > ORPHANED_AFTER);
        if old && Files::new(dir, id).is_some_and(|files| !files.followed()) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// The prompts open now, oldest first. A record whose follower is gone is
/// removed.
pub fn open_prompts(dir: &Path) -> Vec<PromptRecord> {
    let mut found: Vec<PromptRecord> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let files = Files::new(dir, name.to_str()?.strip_suffix(".json")?)?;
            if !files.followed() {
                files.remove();
                return None;
            }
            files
                .read::<PromptRecord>("json")
                .filter(|record| record.schema == SCHEMA && record.prompt.id == files.id)
        })
        .collect();
    found.sort_by(|a, b| (a.prompt.asked_at, &a.prompt.id).cmp(&(b.prompt.asked_at, &b.prompt.id)));
    // A session's own calls ask one at a time, so an older ask of its own
    // was answered, and its follower has yet to notice.
    let mut newest: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
    for record in found.iter().filter(|record| record.prompt.agent.is_none()) {
        newest.insert(record.pid, record.prompt.id.clone());
    }
    found.retain(|record| {
        record.prompt.agent.is_some() || newest.get(&record.pid) == Some(&record.prompt.id)
    });
    found
}

/// Pass the person's `answer` to the prompt they saw on the row or special
/// session `slug`.
pub async fn answer(
    dir: &Path,
    slug: &str,
    seen: &PromptSeen,
    answer: &PromptAnswer,
) -> AnswerOutcome {
    let gone = || AnswerOutcome::Stale("That prompt is no longer open".into());
    let Some(files) = Files::new(dir, &seen.id) else {
        return gone();
    };
    if !files.path("json").exists() {
        return gone();
    }
    // One answer at a time: a second board's finds the first one's traces.
    let Ok(lock) = open_lock(&files.path("lock")) else {
        return gone();
    };
    let deadline = tokio::time::Instant::now() + LOCKED_WITHIN;
    while !try_lock(&lock) {
        if tokio::time::Instant::now() >= deadline {
            return AnswerOutcome::Stale("That prompt is being answered".into());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    if files.path("claimed").exists() {
        return AnswerOutcome::Stale("That prompt is being answered".into());
    }
    let Some(record) = files
        .read::<PromptRecord>("json")
        .filter(|record| record.schema == SCHEMA && is_session_of(&record.tmux_session, slug))
        .filter(|_| files.followed())
    else {
        return gone();
    };
    if record.prompt.seen() != *seen {
        return AnswerOutcome::Stale("The prompt changed before the answer reached it".into());
    }
    if let Err(why) = record.prompt.accepts(answer) {
        return AnswerOutcome::Stale(why);
    }
    let before = Waiting::read(&record.registry);
    let sent = SentAnswer {
        seen: seen.clone(),
        answer: answer.clone(),
    };
    if files.write("answer", &sent).is_err() {
        return AnswerOutcome::Stale("wt could not pass the answer on".into());
    }
    let deadline = tokio::time::Instant::now() + CLAIM_WITHIN;
    while files.path("answer").exists() {
        if tokio::time::Instant::now() >= deadline || !files.followed() {
            // Whoever's rename succeeds has the answer.
            if fs::rename(files.path("answer"), files.path("withdrawn")).is_ok() {
                let _ = fs::remove_file(files.path("withdrawn"));
                return gone();
            }
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let unsure = || {
        AnswerOutcome::Uncertain(
            "wt cannot tell whether Claude Code took the answer; look at the session".into(),
        )
    };
    let deadline = tokio::time::Instant::now() + TAKEN_WITHIN;
    let mut printed = false;
    loop {
        if !printed {
            match files.read::<FollowerSays>("result") {
                Some(FollowerSays::Closed) => {
                    files.remove();
                    return AnswerOutcome::Taken;
                }
                Some(FollowerSays::Stale(why)) => {
                    // Nothing was passed on: it can be answered again.
                    files.put_away_answer();
                    return AnswerOutcome::Stale(why);
                }
                Some(FollowerSays::Uncertain(why)) => return AnswerOutcome::Uncertain(why),
                Some(FollowerSays::Printed) => printed = true,
                None => {}
            }
        }
        // The follower printed the answer and ended. Claude Code acts on it
        // by closing the dialog, which its registry entry shows.
        if printed && Waiting::read(&record.registry) != before {
            files.remove();
            return AnswerOutcome::Taken;
        }
        if tokio::time::Instant::now() >= deadline {
            return unsure();
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

/// What the registry says a session waits for, and since when.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Waiting {
    /// `Some` while a dialog is open: `permission prompt`, `input needed`.
    what: Option<String>,
    since: Option<i64>,
}

impl Waiting {
    fn read(registry: &Path) -> Self {
        let entry = fs::read(registry)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .unwrap_or(Value::Null);
        let text = |key: &str| entry.get(key).and_then(Value::as_str);
        Self {
            what: (text("status") == Some("waiting"))
                .then(|| text("waitingFor").unwrap_or_default().to_owned()),
            since: entry.get("statusUpdatedAt").and_then(Value::as_i64),
        }
    }
}

/// How a follower passes an answer on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answers {
    /// It is the hook: what it prints is the answer.
    ByHook,
    /// It is a process beside the session.
    ByKey,
}

/// One follower's surroundings.
pub struct Follower {
    pub prompts: PathBuf,
    /// Claude Code's `sessions` directory.
    pub sessions: PathBuf,
    /// The Claude Code process.
    pub pid: u32,
    /// The pane it runs in, by its tmux id.
    pub pane: String,
    pub tmux: TmuxClient,
    pub answers: Answers,
}

/// Where a session wt started runs: its pane id, a comma, and the `TMUX` of
/// that pane (`%1,/tmp/tmux-501/wt,123,0`). Only the hook reads it.
pub const PANE_ENV: &str = "WT_CLAUDE_PANE";

/// The pane id and tmux socket in the value of [`PANE_ENV`].
pub fn pane_and_socket(value: &str) -> Option<(&str, &str)> {
    let (pane, tmux) = value.split_once(',')?;
    // A socket's path may hold commas; the server's pid and the session's
    // number after it do not.
    let socket = tmux.rsplitn(3, ',').nth(2)?;
    (pane.starts_with('%') && socket.starts_with('/')).then_some((pane, socket))
}

/// Whether the ask of a hook event is a subagent's, whose dialog waits for
/// the hook to return.
pub fn asked_by_subagent(event: &Value) -> bool {
    event.get("agent_id").is_some_and(|id| !id.is_null())
}

impl Follower {
    fn alive(&self) -> bool {
        match self.answers {
            // SAFETY: getppid has no preconditions and cannot fail.
            Answers::ByHook => u32::try_from(unsafe { libc::getppid() }) == Ok(self.pid),
            Answers::ByKey => super::registry::pid_alive(self.pid),
        }
    }

    async fn look(&self, cancel: &CancellationToken) -> Option<super::prompt_screen::Dialog> {
        let pane = PaneTarget::id(self.pane.clone());
        dialog(&self.tmux.capture_pane(&pane, None, cancel).await.ok()?)
    }

    /// Follow the prompt a `PermissionRequest` `event` opened until it is
    /// answered. Returns the hook output that answers it, or `None` when it
    /// was answered elsewhere, or there is nothing for wt to say.
    pub async fn follow(&self, event: &Value, now: i64) -> Option<String> {
        let ask = Ask::of(event)?;
        let session = event.get("session_id").and_then(Value::as_str)?;
        let id = format!("{session}-{}-{}", std::process::id(), now);
        let files = Files::new(&self.prompts, &id)?;
        let cancel = CancellationToken::new();
        let tmux_session = self
            .tmux
            .list_all_panes(&cancel)
            .await
            .ok()?
            .into_iter()
            .find(|pane| pane.id == self.pane)?
            .session_name;
        fs::create_dir_all(&self.prompts).ok()?;
        let alive = open_lock(&files.path("alive")).ok()?;
        if !try_lock(&alive) {
            return None;
        }
        let mut state = Following {
            follower: self,
            ask,
            files,
            record: PromptRecord {
                schema: SCHEMA,
                pid: self.pid,
                tmux_session,
                registry: self.sessions.join(format!("{}.json", self.pid)),
                prompt: Ask::of(event)?.read(&id, now, None).prompt,
            },
            shown: None,
            unread: false,
        };
        let output = state.run(&cancel).await;
        // The host still reads what became of an answer it sent.
        if state.files.path("claimed").exists() {
            let _ = fs::remove_file(state.files.path("json"));
        } else {
            state.files.remove();
        }
        output
    }
}

struct Following<'a> {
    follower: &'a Follower,
    ask: Ask,
    files: Files,
    record: PromptRecord,
    /// The prompt as published, while it is.
    shown: Option<Read>,
    /// It is published without its choices, as one to answer in the session.
    unread: bool,
}

/// What a look at the session says of the prompt.
enum Look {
    Open(Box<Read>),
    /// A dialog is open that does not read as this ask's: another agent's
    /// is in front, the person is reading the transcript, or its form is
    /// not known.
    Hidden,
}

impl Following<'_> {
    async fn run(&mut self, cancel: &CancellationToken) -> Option<String> {
        let started = tokio::time::Instant::now();
        let opens_within = match self.follower.answers {
            Answers::ByHook => OPENS_WITHIN,
            Answers::ByKey => AGENT_OPENS_WITHIN,
        };
        let mut waited = started;
        let mut next_look = started;
        let mut hidden_since = None;
        let mut opened = false;
        let mut answered_at = None;
        loop {
            if !self.follower.alive() {
                return None;
            }
            let now = tokio::time::Instant::now();
            let waiting = Waiting::read(&self.record.registry).what;
            if waiting.is_none() {
                self.withdraw();
                // It was up and is not: answered. Not up yet: a subagent's
                // may be on its way.
                if opened || now.duration_since(waited) >= opens_within {
                    return None;
                }
            } else {
                waited = now;
                if now >= next_look {
                    next_look = now
                        + if now.duration_since(started) < NEW_FOR {
                            LOOK
                        } else {
                            LOOK_LATER
                        };
                    match self.look(waiting.as_deref(), cancel).await {
                        Look::Open(read) => {
                            opened = true;
                            hidden_since = None;
                            self.unread = false;
                            self.publish(*read);
                        }
                        Look::Hidden => {
                            let since = *hidden_since.get_or_insert(now);
                            // A subagent's own follower shows its dialog, and
                            // there may be several in front of this one.
                            let mine =
                                self.ask.agent.is_none() && !self.ask.is_question() && !opened;
                            if mine && now.duration_since(since) >= UNREAD_AFTER {
                                opened = true;
                                self.unread = true;
                                self.publish(self.ask.read(
                                    &self.files.id,
                                    self.record.prompt.asked_at,
                                    None,
                                ));
                            } else if !self.unread {
                                self.withdraw();
                            }
                            // Look again soon: this is how it first appears.
                            next_look = now + TICK * 2;
                        }
                    }
                }
            }
            if fs::rename(self.files.path("answer"), self.files.path("claimed")).is_ok() {
                answered_at = Some(now);
                if let Some(output) = self.pass_on(cancel).await {
                    return Some(output);
                }
            }
            if answered_at.is_some_and(|at| now.duration_since(at) >= FORGOTTEN_AFTER) {
                answered_at = None;
                self.files.put_away_answer();
            }
            tokio::time::sleep(TICK).await;
        }
    }

    async fn look(&self, waiting: Option<&str>, cancel: &CancellationToken) -> Look {
        // A question's choices are all in the hook's input, so it needs no
        // look at the pane; what the session waits for tells it from a
        // permission in front of it.
        if self.ask.is_question() && self.ask.agent.is_none() {
            return if waiting == Some("input needed") {
                Look::Open(Box::new(self.read(None)))
            } else {
                Look::Hidden
            };
        }
        match self.follower.look(cancel).await {
            Some(dialog) if self.ask.is_on(&dialog) => {
                Look::Open(Box::new(self.read(Some(&dialog))))
            }
            _ => Look::Hidden,
        }
    }

    fn read(&self, dialog: Option<&super::prompt_screen::Dialog>) -> Read {
        self.ask
            .read(&self.files.id, self.record.prompt.asked_at, dialog)
    }

    fn publish(&mut self, read: Read) {
        if self.shown.as_ref() == Some(&read) {
            return;
        }
        self.record.prompt = read.prompt.clone();
        if self.files.write("json", &self.record).is_ok() {
            self.shown = Some(read);
        }
    }

    fn withdraw(&mut self) {
        if self.shown.take().is_some() {
            let _ = fs::remove_file(self.files.path("json"));
        }
    }

    /// Pass a claimed answer on. Returns the hook output when that is how;
    /// otherwise the prompt is followed further, and leaves with the dialog.
    async fn pass_on(&mut self, cancel: &CancellationToken) -> Option<String> {
        let said = match self.decide(cancel).await {
            Ok(Passed::Print(decision)) => {
                // Said before it is printed: printing ends this process.
                if self.files.write("result", &FollowerSays::Printed).is_err() {
                    let _ = fs::remove_file(self.files.path("claimed"));
                    return None;
                }
                return Some(
                    json!({"hookSpecificOutput": {
                        "hookEventName": "PermissionRequest",
                        "decision": decision,
                    }})
                    .to_string(),
                );
            }
            Ok(Passed::Pressed(said)) => said,
            Err(why) => FollowerSays::Stale(why),
        };
        let _ = self.files.write("result", &said);
        None
    }

    async fn decide(&mut self, cancel: &CancellationToken) -> Result<Passed, String> {
        const CHANGED: &str = "The prompt changed before the answer reached it";
        let sent = self
            .files
            .read::<SentAnswer>("claimed")
            .ok_or("wt could not read the answer")?;
        let waiting = Waiting::read(&self.record.registry).what;
        let read = match self.look(waiting.as_deref(), cancel).await {
            Look::Open(read) if waiting.is_some() => read,
            _ => return Err(CHANGED.into()),
        };
        if read.prompt.seen() != sent.seen {
            return Err(CHANGED.into());
        }
        read.prompt.accepts(&sent.answer)?;
        let route = match &sent.answer {
            PromptAnswer::Questions(answers) => {
                let input = answered_input(&self.ask.input, answers)
                    .ok_or("wt could not read the question")?;
                return Ok(Passed::Print(
                    json!({"behavior": "allow", "updatedInput": input}),
                ));
            }
            PromptAnswer::Choice { index, text } => {
                let route = read.routes.get(*index).ok_or(CHANGED)?;
                match (route, text) {
                    (Route::Decide(decision), _) => Ok(decision.clone()),
                    (Route::Refuse, Some(words)) => Ok(refusal(Some(words.trim()))),
                    (Route::Press, _) => Err(*index),
                    _ => return Err("pick this one in the session".into()),
                }
            }
        };
        match route {
            Ok(decision) if self.follower.answers == Answers::ByHook => Ok(Passed::Print(decision)),
            Ok(_) => Err("pick this one in the session".into()),
            Err(index) => self.press(index, &read, cancel).await,
        }
    }

    async fn press(
        &self,
        index: usize,
        read: &Read,
        cancel: &CancellationToken,
    ) -> Result<Passed, String> {
        let number = index + 1;
        let label = &read.prompt.choices()[index].label;
        let condition = read
            .press_condition(number, label)
            .ok_or("pick this one in the session")?;
        let before = Waiting::read(&self.record.registry);
        let pane = PaneTarget::id(self.follower.pane.clone());
        let unsure = |why: &str| Ok(Passed::Pressed(FollowerSays::Uncertain(why.into())));
        match self
            .follower
            .tmux
            .press_if(&pane, &condition, &number.to_string(), cancel)
            .await
        {
            Ok(true) => {}
            Ok(false) => return Err("The prompt changed before the answer reached it".into()),
            Err(_) => return unsure("tmux did not say whether the key was pressed"),
        }
        let deadline = tokio::time::Instant::now() + CLOSES_WITHIN;
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(TICK).await;
            let closed = Waiting::read(&self.record.registry) != before
                || !matches!(
                    self.look(before.what.as_deref(), cancel).await,
                    Look::Open(now) if now.prompt == read.prompt
                );
            if closed {
                return Ok(Passed::Pressed(FollowerSays::Closed));
            }
        }
        unsure("The prompt stayed open after wt pressed its key; look at the session")
    }
}

enum Passed {
    Print(Value),
    Pressed(FollowerSays),
}

#[cfg(test)]
#[path = "prompts_tests.rs"]
mod tests;
