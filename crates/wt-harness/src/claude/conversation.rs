//! A Claude Code transcript as the conversation a person reads: prompts,
//! replies, tool calls, compactions, questions. Lines are fed as they are
//! appended ([`Follower`]), and every item carries the revision it last
//! changed at, so a reader asks only for what is newer than it holds.
//!
//! It also answers whether a prompt wt sent is in the conversation
//! ([`Conversation::evidence`]). Claude Code writes no id wt could give a
//! prompt, so evidence is its text at or after the time it was handed over,
//! and each record vouches for one prompt only: two identical messages need
//! two records.

use std::{
    collections::{HashMap, VecDeque},
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::Serialize;
use serde_json::Value;

use super::transcript::{parse_timestamp_ms, sanitize_line, strip_ansi};

/// The most of an existing transcript read when it is opened. Real manager
/// transcripts reach 75 MB; this holds days of one.
const OPEN_BYTES: u64 = 12 * 1024 * 1024;
/// The items kept; older ones are in the terminal.
const ITEMS_KEPT: usize = 1000;
/// Prompt records kept to match against.
const PROMPTS_KEPT: usize = 2000;
/// A text longer than this is cut: no phone reads more of one message.
const TEXT_MAX: usize = 60_000;
/// The clock of the hand-over and Claude Code's are the same machine's;
/// this only covers rounding.
const CLOCK_SLACK_MS: i64 = 50;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Item {
    /// Stable for the life of the conversation.
    pub id: String,
    /// Its place: higher is later. One reader may hold a later stretch only.
    pub n: u64,
    #[serde(skip)]
    pub rev: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<i64>,
    #[serde(flatten)]
    pub body: Body,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum From {
    /// Typed in the terminal, or sent by a person through wt.
    Person,
    /// Another session or wt, named in `label` when it says who.
    Session,
    /// The harness: a background task that ended.
    Task,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolState {
    Running,
    Done,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Question {
    pub text: String,
    /// Each choice's label and description.
    pub options: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Body {
    Prompt {
        from: From,
        #[serde(skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        text: String,
        /// Pictures sent with it; only their number is shown.
        #[serde(skip_serializing_if = "is_zero")]
        images: usize,
    },
    Reply {
        text: String,
    },
    Tool {
        name: String,
        #[serde(skip_serializing_if = "String::is_empty")]
        summary: String,
        state: ToolState,
    },
    /// Questions or a plan the session put to the person, answered in its
    /// terminal.
    Ask {
        questions: Vec<Question>,
        #[serde(skip_serializing_if = "Option::is_none")]
        plan: Option<String>,
        state: ToolState,
        #[serde(skip_serializing_if = "Option::is_none")]
        answer: Option<String>,
    },
    Command {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        output: Option<String>,
    },
    Compacted {
        /// Tokens in context before and after, when recorded.
        #[serde(skip_serializing_if = "Option::is_none")]
        before: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        after: Option<u64>,
    },
    Error {
        text: String,
    },
    Interrupted,
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

/// One prompt as the transcript records its way in.
#[derive(Clone, Debug)]
struct PromptRecord {
    text: String,
    /// The texts it vouches for: its words and, for a paste into the
    /// terminal, the words pasted. Kept so matching compares strings only.
    words: [Option<String>; 2],
    /// When it got to `stage`.
    at: i64,
    stage: Stage,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Stage {
    Queued,
    /// Taken out of the queue without entering: Esc, or edited there.
    Removed,
    /// Entered, as the item with this id.
    Entered(String),
}

/// A prompt wt handed over, to look for.
#[derive(Clone, Copy, Debug)]
pub struct SentPrompt<'a> {
    pub text: &'a str,
    /// When the hand-over began, epoch ms.
    pub since_ms: i64,
    /// When it was seen to have entered, if it was: a later record of the
    /// same words is another prompt's.
    pub until_ms: Option<i64>,
}

/// What the transcript shows of one [`SentPrompt`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptEvidence {
    /// No record of it.
    None,
    /// Waiting behind the running turn since this time.
    Queued { at: i64 },
    /// It was queued and taken out again.
    Removed { at: i64 },
    /// In the conversation, as this item.
    Entered { item: String },
}

#[derive(Debug, Default)]
pub struct Conversation {
    items: VecDeque<Arc<Item>>,
    rev: u64,
    pushed: u64,
    /// Items by tool call id, while the call has no result.
    open_tools: HashMap<String, String>,
    prompts: VecDeque<PromptRecord>,
    /// Older items exist that are not held.
    truncated: bool,
    lines: u64,
}

impl Conversation {
    pub fn items(&self) -> impl DoubleEndedIterator<Item = &Arc<Item>> + ExactSizeIterator {
        self.items.iter()
    }

    pub fn rev(&self) -> u64 {
        self.rev
    }

    pub fn truncated(&self) -> bool {
        self.truncated
    }

    /// The tool calls with no result yet, oldest first.
    pub fn running_tools(&self) -> impl Iterator<Item = &Arc<Item>> {
        self.items.iter().filter(|item| {
            matches!(
                item.body,
                Body::Tool {
                    state: ToolState::Running,
                    ..
                } | Body::Ask {
                    state: ToolState::Running,
                    ..
                }
            )
        })
    }

    fn push(&mut self, id: String, at: Option<i64>, body: Body) {
        self.rev += 1;
        self.pushed += 1;
        self.items.push_back(Arc::new(Item {
            id,
            n: self.pushed,
            rev: self.rev,
            at,
            body,
        }));
        while self.items.len() > ITEMS_KEPT {
            self.items.pop_front();
            self.truncated = true;
        }
    }

    fn change(&mut self, id: &str, change: impl FnOnce(&mut Body)) {
        let Some(item) = self.items.iter_mut().rev().find(|item| item.id == id) else {
            return;
        };
        let mut next = Item::clone(item);
        change(&mut next.body);
        if next.body != item.body {
            self.rev += 1;
            next.rev = self.rev;
            *item = Arc::new(next);
        }
    }

    /// Read one transcript line. A line that is not a record this shows is
    /// ignored.
    pub fn line(&mut self, line: &str) {
        self.lines += 1;
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            return;
        };
        if flag(&entry, "isSidechain") {
            return;
        }
        let at = str_at(&entry, "/timestamp").and_then(parse_timestamp_ms);
        // A record without an id still needs one that does not change when
        // the file is read again from the same place.
        let id = str_at(&entry, "/uuid")
            .map(str::to_owned)
            .unwrap_or_else(|| format!("line-{}", self.lines));
        match str_at(&entry, "/type") {
            Some("assistant") => self.assistant(&entry, id, at),
            Some("user") => self.user(&entry, id, at),
            Some("attachment")
                if str_at(&entry, "/attachment/type") == Some("queued_command")
                    && !flag(&entry["attachment"], "isMeta") =>
            {
                let (text, images) = content(&entry["attachment"]["prompt"]);
                self.prompt(&entry["attachment"]["origin"], text, images, id, at);
            }
            Some("system") if str_at(&entry, "/subtype") == Some("compact_boundary") => {
                // A compaction ends the turn it interrupted; no result
                // comes for calls from before it.
                self.settle_open_tools();
                let tokens = |name: &str| entry["compactMetadata"][name].as_u64();
                self.push(
                    id,
                    at,
                    Body::Compacted {
                        before: tokens("preTokens"),
                        after: tokens("postTokens"),
                    },
                );
            }
            Some("queue-operation") => self.queue(&entry, at),
            _ => {}
        }
    }

    fn assistant(&mut self, entry: &Value, id: String, at: Option<i64>) {
        let blocks = entry
            .pointer("/message/content")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let failed = flag(entry, "isApiErrorMessage");
        for (index, block) in blocks.iter().enumerate() {
            let id = if index == 0 {
                id.clone()
            } else {
                format!("{id}-{index}")
            };
            match str_at(block, "/type") {
                Some("text") => {
                    let text = str_at(block, "/text").unwrap_or_default().trim();
                    // Claude Code writes this for a turn that said nothing.
                    if text.is_empty() || text == "No response requested." {
                        continue;
                    }
                    let text = bounded(text);
                    self.push(
                        id,
                        at,
                        if failed {
                            Body::Error { text }
                        } else {
                            Body::Reply { text }
                        },
                    );
                }
                Some("tool_use") => {
                    let name = str_at(block, "/name").unwrap_or("tool");
                    let input = &block["input"];
                    if let Some(call) = str_at(block, "/id") {
                        self.open_tools.insert(call.to_owned(), id.clone());
                    }
                    self.push(id, at, tool(name, input));
                }
                _ => {}
            }
        }
    }

    fn user(&mut self, entry: &Value, id: String, at: Option<i64>) {
        let body = &entry["message"]["content"];
        if let Some(blocks) = body.as_array() {
            for block in blocks {
                if str_at(block, "/type") == Some("tool_result") {
                    self.result(entry, block);
                }
            }
        }
        if flag(entry, "isMeta")
            || flag(entry, "isCompactSummary")
            || flag(entry, "isVisibleInTranscriptOnly")
        {
            return;
        }
        let (text, images) = content(body);
        // A prompt begins a turn, and a call left open by the one before has
        // lost its process: Claude Code was killed during it and writes no
        // result. A command can run beside a turn and says nothing of it.
        let words = text.trim_start();
        let begins_turn = !words.is_empty()
            && command_text(words).is_none()
            && !words.starts_with("<local-command-");
        if begins_turn {
            let open: Vec<_> = self.open_tools.values().cloned().collect();
            self.end_unanswered(open);
        }
        self.prompt(&entry["origin"], text, images, id, at);
    }

    /// Everything Claude Code writes as the user's side: a person's prompt,
    /// one from another session, a command and its output, a notification.
    fn prompt(&mut self, origin: &Value, text: String, images: usize, id: String, at: Option<i64>) {
        let text = text.trim();
        if text.is_empty() && images == 0 {
            return;
        }
        if text.starts_with("[Request interrupted by user") {
            self.settle_open_tools();
            self.push(id, at, Body::Interrupted);
            return;
        }
        if let Some(output) = tagged(text, "local-command-stdout")
            .or_else(|| tagged(text, "local-command-stderr"))
            .or_else(|| tagged(text, "bash-stdout"))
        {
            self.command_output(output);
            return;
        }
        if let Some(command) = command_text(text) {
            self.entered(&command, &id, at);
            self.push(
                id,
                at,
                Body::Command {
                    text: bounded(&command),
                    output: None,
                },
            );
            return;
        }
        self.entered(text, &id, at);
        let (from, label, text) = source(origin, text);
        self.push(
            id,
            at,
            Body::Prompt {
                from,
                label,
                text: bounded(&text),
                images,
            },
        );
    }

    /// Put a command's output on the command it follows.
    fn command_output(&mut self, output: &str) {
        let output = bounded(strip_ansi(output).trim());
        let Some(id) = self
            .items
            .back()
            .and_then(|item| matches!(item.body, Body::Command { .. }).then(|| item.id.clone()))
        else {
            return;
        };
        if output.is_empty() {
            return;
        }
        self.change(&id, |body| {
            if let Body::Command { output: shown, .. } = body {
                *shown = Some(output);
            }
        });
    }

    fn result(&mut self, entry: &Value, block: &Value) {
        let Some(id) = str_at(block, "/tool_use_id").and_then(|call| self.open_tools.remove(call))
        else {
            return;
        };
        let ended = if flag(block, "is_error") {
            ToolState::Failed
        } else {
            ToolState::Done
        };
        let answers = entry
            .pointer("/toolUseResult/answers")
            .and_then(Value::as_object)
            .map(|answers| {
                answers
                    .values()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .filter(|answers| !answers.is_empty());
        self.change(&id, |body| match body {
            Body::Tool { state, .. } => *state = ended,
            Body::Ask { state, answer, .. } => {
                *state = ended;
                *answer = answers;
            }
            _ => {}
        });
    }

    /// Calls that will get no result (the turn was interrupted or compacted
    /// away) must not read as running.
    fn settle_open_tools(&mut self) {
        let open = std::mem::take(&mut self.open_tools);
        self.end_unanswered(open.into_values().collect());
    }

    fn end_unanswered(&mut self, items: Vec<String>) {
        for id in items {
            self.change(&id, |body| match body {
                Body::Tool { state, .. } | Body::Ask { state, .. } => *state = ToolState::Failed,
                _ => {}
            });
        }
    }

    fn queue(&mut self, entry: &Value, at: Option<i64>) {
        let Some(text) = str_at(entry, "/content").map(str::trim) else {
            return;
        };
        match str_at(entry, "/operation") {
            Some("enqueue") => self.record(text, at, Stage::Queued),
            Some("remove") => {
                // These two leave the queue by being read; the record of
                // that follows.
                let read = matches!(
                    str_at(entry, "/reason"),
                    Some("absorbed_mid_turn" | "delivered_to_agent")
                );
                if !read
                    && let Some(record) = self
                        .prompts
                        .iter_mut()
                        .find(|record| record.stage == Stage::Queued && record.text == text)
                {
                    record.stage = Stage::Removed;
                    record.at = at.unwrap_or(record.at);
                }
            }
            _ => {}
        }
    }

    fn entered(&mut self, text: &str, id: &str, at: Option<i64>) {
        let stage = Stage::Entered(id.to_owned());
        if let Some(record) = self
            .prompts
            .iter_mut()
            .find(|record| record.stage == Stage::Queued && record.text == text)
        {
            record.stage = stage;
            record.at = at.unwrap_or(record.at);
            return;
        }
        if let Some(joined) = self.joined(text) {
            for index in joined {
                let record = &mut self.prompts[index];
                record.stage = stage.clone();
                record.at = at.unwrap_or(record.at);
            }
            return;
        }
        self.record(text, at, stage);
    }

    /// The prompts from the queue `text` is made of: Claude Code can hand its whole
    /// queue to a turn as one prompt, joined by newlines (2.1.310 did, and
    /// taking the queue back into the input box still does).
    fn joined(&self, text: &str) -> Option<Vec<usize>> {
        let mut rest = text;
        let mut found = Vec::new();
        for (index, record) in self.prompts.iter().enumerate() {
            if matches!(record.stage, Stage::Entered(_)) || record.text.is_empty() {
                continue;
            }
            let Some(after) = rest.strip_prefix(record.text.as_str()) else {
                continue;
            };
            if after.is_empty() {
                found.push(index);
                return (found.len() > 1).then_some(found);
            }
            if let Some(after) = after.strip_prefix('\n') {
                found.push(index);
                rest = after.trim_start_matches('\n');
            }
        }
        None
    }

    fn record(&mut self, text: &str, at: Option<i64>, stage: Stage) {
        self.rev += 1;
        self.prompts.push_back(PromptRecord {
            text: text.to_owned(),
            words: [
                Some(words(text)),
                super::messaging::pasted(text)
                    .map(|pasted| words(pasted.split("</pasted_content").next().unwrap_or(pasted))),
            ],
            at: at.unwrap_or_default(),
            stage,
        });
        if self.prompts.len() > PROMPTS_KEPT {
            self.prompts.pop_front();
        }
    }

    /// What the transcript shows of each prompt in `sent`, which is in the
    /// order they were handed over.
    pub fn evidence(&self, sent: &[SentPrompt<'_>]) -> Vec<PromptEvidence> {
        let mut claimed = vec![false; self.prompts.len()];
        sent.iter()
            .map(|sent| {
                let mut removed = None;
                let sent_words = Some(words(sent.text)).filter(|words| !words.is_empty());
                for (index, record) in self.prompts.iter().enumerate() {
                    if claimed[index]
                        || record.at + CLOCK_SLACK_MS < sent.since_ms
                        || sent.until_ms.is_some_and(|until| record.at > until)
                        || sent_words.is_none()
                        || !record.words.contains(&sent_words)
                    {
                        continue;
                    }
                    claimed[index] = true;
                    match &record.stage {
                        Stage::Entered(item) => {
                            return PromptEvidence::Entered { item: item.clone() };
                        }
                        Stage::Queued => return PromptEvidence::Queued { at: record.at },
                        // wt's mod submits a prompt again that was taken
                        // out of the queue: a later record may follow.
                        Stage::Removed => removed = Some(record.at),
                    }
                }
                removed.map_or(PromptEvidence::None, |at| PromptEvidence::Removed { at })
            })
            .collect()
    }
}

/// A text by its words: Claude Code trims prompts, and a terminal may
/// change the spaces between lines.
fn words(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn flag(value: &Value, name: &str) -> bool {
    value.get(name).and_then(Value::as_bool) == Some(true)
}

fn str_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer).and_then(Value::as_str)
}

/// A message's text and how many pictures came with it.
fn content(value: &Value) -> (String, usize) {
    match value {
        Value::String(text) => (text.clone(), 0),
        Value::Array(blocks) => (
            blocks
                .iter()
                .filter(|block| str_at(block, "/type") == Some("text"))
                .filter_map(|block| str_at(block, "/text"))
                .collect::<Vec<_>>()
                .join("\n"),
            blocks
                .iter()
                .filter(|block| str_at(block, "/type") == Some("image"))
                .count(),
        ),
        _ => (String::new(), 0),
    }
}

fn bounded(text: &str) -> String {
    match text.char_indices().nth(TEXT_MAX) {
        Some((end, _)) => format!("{}\n\n…", &text[..end]),
        None => text.to_owned(),
    }
}

/// The inside of `<tag>…</tag>` when `text` opens with it.
fn tagged<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let inside = text
        .trim_start()
        .strip_prefix('<')?
        .strip_prefix(tag)?
        .strip_prefix('>')?;
    Some(
        inside
            .split_once(&format!("</{tag}>"))
            .map_or(inside, |(inside, _)| inside),
    )
}

/// The command a tagged user record ran, as it was typed: `/compact now`,
/// `! git status`.
fn command_text(text: &str) -> Option<String> {
    if let Some(command) = tagged(text, "bash-input") {
        return Some(format!("! {}", command.trim()));
    }
    if !text.starts_with("<command-") {
        return None;
    }
    let part = |tag: &str| {
        let start = text.find(&format!("<{tag}>"))?;
        tagged(&text[start..], tag).map(str::trim)
    };
    let name = part("command-name")?;
    Some(match part("command-args").filter(|args| !args.is_empty()) {
        Some(args) => format!("{name} {args}"),
        None => name.to_owned(),
    })
}

/// Who a prompt is from, and its text without the label that says so.
fn source(origin: &Value, text: &str) -> (From, Option<String>, String) {
    if let Some(notice) = tagged(text, "task-notification") {
        let summary = notice
            .split_once("<summary>")
            .and_then(|(_, rest)| rest.split_once("</summary>"))
            .map_or("A background task ended", |(summary, _)| summary);
        return (From::Task, None, sanitize_line(&unescaped(summary)));
    }
    let kind = str_at(origin, "/kind");
    if kind == Some("human") || kind.is_none() && !text.starts_with('[') {
        return (From::Person, None, text.to_owned());
    }
    if kind.is_some_and(|kind| kind == "task-notification") {
        return (From::Task, None, sanitize_line(text));
    }
    // `Message::render` writes `[re: B4 slug] …` and `[B4 slug] …`.
    if let Some((label, rest)) = text
        .strip_prefix('[')
        .and_then(|text| text.split_once("] "))
        .filter(|(label, _)| {
            !label.is_empty() && label.chars().count() <= 80 && !label.contains('\n')
        })
    {
        let label = label.strip_prefix("re: ").unwrap_or(label);
        return (From::Session, Some(label.to_owned()), rest.to_owned());
    }
    match kind {
        None => (From::Person, None, text.to_owned()),
        Some("peer") => (From::Session, None, text.to_owned()),
        // wt's mod: a prompt with no label is a person's, sent through wt,
        // or one of wt's own. Its sender knows which.
        Some(_) => (From::Session, Some("wt".to_owned()), text.to_owned()),
    }
}

fn unescaped(text: &str) -> String {
    text.replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn tool(name: &str, input: &Value) -> Body {
    let text = |key: &str| input.get(key).and_then(Value::as_str).unwrap_or_default();
    match name {
        "AskUserQuestion" => Body::Ask {
            questions: input["questions"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|question| Question {
                    text: bounded(str_at(question, "/question").unwrap_or_default()),
                    options: question["options"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|option| {
                            (
                                str_at(option, "/label").unwrap_or_default().to_owned(),
                                str_at(option, "/description")
                                    .unwrap_or_default()
                                    .to_owned(),
                            )
                        })
                        .collect(),
                })
                .collect(),
            plan: None,
            state: ToolState::Running,
            answer: None,
        },
        "ExitPlanMode" => Body::Ask {
            questions: Vec::new(),
            plan: Some(bounded(text("plan"))),
            state: ToolState::Running,
            answer: None,
        },
        _ => {
            // What a person would call it first, then what it acts on.
            let summary = [
                "description",
                "command",
                "file_path",
                "pattern",
                "query",
                "url",
                "skill",
                "subject",
                "prompt",
                "code",
            ]
            .into_iter()
            .map(text)
            .find(|text| !text.is_empty())
            .unwrap_or_default();
            let summary: String = sanitize_line(summary).chars().take(300).collect();
            Body::Tool {
                name: tool_label(name),
                summary,
                state: ToolState::Running,
            }
        }
    }
}

/// `mcp__github__create_issue` as `github create issue`.
fn tool_label(name: &str) -> String {
    match name.strip_prefix("mcp__") {
        Some(rest) => rest.replace("__", " ").replace('_', " "),
        None => name.to_owned(),
    }
}

/// Reads one transcript as it grows.
#[derive(Debug)]
pub struct Follower {
    path: PathBuf,
    identity: Option<(u64, u64)>,
    offset: u64,
    /// The line still being written.
    partial: Vec<u8>,
    conversation: Conversation,
}

/// What [`Follower::poll`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Polled {
    Same,
    Grew,
    /// The file is not the one read before: what a reader holds is void.
    Reset,
}

impl Follower {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            identity: None,
            offset: 0,
            partial: Vec::new(),
            conversation: Conversation::default(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn conversation(&self) -> &Conversation {
        &self.conversation
    }

    /// Read what was appended since the last call. Blocking.
    pub fn poll(&mut self) -> std::io::Result<Polled> {
        use std::os::unix::fs::MetadataExt as _;
        let mut file = match File::open(&self.path) {
            Ok(file) => file,
            // Claude Code writes the file at the first prompt.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Polled::Same),
            Err(error) => return Err(error),
        };
        let meta = file.metadata()?;
        let identity = Some((meta.dev(), meta.ino()));
        let fresh = self.identity != identity || meta.len() < self.offset;
        if !fresh && meta.len() == self.offset {
            return Ok(Polled::Same);
        }
        let replaced = fresh && self.identity.is_some();
        let mut skip_first = false;
        if fresh {
            *self = Self::new(std::mem::take(&mut self.path));
            self.identity = identity;
            self.offset = meta.len().saturating_sub(OPEN_BYTES);
            // Read from the middle of a line, which is not a record.
            skip_first = self.offset > 0;
            self.conversation.truncated = skip_first;
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut bytes = std::mem::take(&mut self.partial);
        let read = file
            .take(meta.len() - self.offset)
            .read_to_end(&mut bytes)?;
        self.offset += read as u64;
        let whole = bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |at| at + 1);
        self.partial = bytes.split_off(whole);
        for line in String::from_utf8_lossy(&bytes)
            .lines()
            .skip(usize::from(skip_first))
        {
            self.conversation.line(line);
        }
        Ok(if replaced {
            Polled::Reset
        } else {
            Polled::Grew
        })
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use serde_json::json;

    use super::*;

    const T0: &str = "2026-12-23T10:00:00.000Z";
    const T1: &str = "2026-12-23T10:00:05.000Z";
    const T2: &str = "2026-12-23T10:00:09.000Z";

    fn ms(at: &str) -> i64 {
        parse_timestamp_ms(at).unwrap()
    }

    fn read(lines: &[Value]) -> Conversation {
        let mut conversation = Conversation::default();
        for line in lines {
            conversation.line(&line.to_string());
        }
        conversation
    }

    fn user(id: &str, at: &str, text: &str, origin: Value) -> Value {
        json!({"type": "user", "uuid": id, "timestamp": at, "origin": origin,
            "message": {"role": "user", "content": text}})
    }

    fn bodies(conversation: &Conversation) -> Vec<Body> {
        conversation.items().map(|item| item.body.clone()).collect()
    }

    fn look(conversation: &Conversation, sent: &[(&str, &str)]) -> Vec<PromptEvidence> {
        let sent: Vec<_> = sent
            .iter()
            .map(|(text, at)| SentPrompt {
                text,
                since_ms: ms(at),
                until_ms: None,
            })
            .collect();
        conversation.evidence(&sent)
    }

    #[test]
    fn prompts_say_who_they_are_from() {
        let wt = json!({"kind": "plugin", "name": "wt"});
        let read = read(&[
            user(
                "1",
                T0,
                "[not a label] typed here",
                json!({"kind": "human"}),
            ),
            user("2", T0, "[re: B4 fix-login] ready to merge", wt.clone()),
            user("3", T0, "how is it going?", wt),
            user(
                "4",
                T0,
                "<task-notification>\n<task-id>x</task-id>\n<summary>Agent \"Review\" finished &amp; reported</summary>\n</task-notification>",
                json!({"kind": "task-notification"}),
            ),
        ]);
        let from = |from, label: Option<&str>, text: &str| Body::Prompt {
            from,
            label: label.map(str::to_owned),
            text: text.into(),
            images: 0,
        };
        assert_eq!(
            bodies(&read),
            [
                from(From::Person, None, "[not a label] typed here"),
                from(From::Session, Some("B4 fix-login"), "ready to merge"),
                from(From::Session, Some("wt"), "how is it going?"),
                from(From::Task, None, "Agent \"Review\" finished & reported"),
            ]
        );
    }

    #[test]
    fn a_tool_runs_until_its_result_or_an_interruption() {
        let call = |id: &str, tool: &str| {
            json!({"type": "assistant", "uuid": id, "timestamp": T0, "message": {"content": [
                {"type": "tool_use", "id": tool, "name": "Bash",
                 "input": {"command": "cargo test", "description": "Run the tests"}}]}})
        };
        let mut read = read(&[call("1", "a"), call("2", "b")]);
        assert_eq!(read.running_tools().count(), 2);
        let seen = read.rev();
        read.line(
            &json!({"type": "user", "uuid": "3", "timestamp": T1, "message": {"content": [
                {"type": "tool_result", "tool_use_id": "a", "content": "ok"}]}})
            .to_string(),
        );
        let changed: Vec<_> = read.items().filter(|item| item.rev > seen).collect();
        assert_eq!(changed.len(), 1, "only the finished call is news");
        assert_eq!(changed[0].id, "1");
        read.line(&user("4", T2, "[Request interrupted by user]", Value::Null).to_string());
        assert_eq!(read.running_tools().count(), 0);
        assert_eq!(read.items().next_back().unwrap().body, Body::Interrupted);
    }

    #[test]
    fn a_tool_whose_claude_was_killed_stops_at_the_next_prompt() {
        let mut read = read(&[
            json!({"type": "assistant", "uuid": "1", "timestamp": T0, "message": {"content": [
                {"type": "tool_use", "id": "a", "name": "Bash", "input": {"command": "cargo test"}}]}}),
            user("2", T1, "<command-name>/cost</command-name>", Value::Null),
        ]);
        assert_eq!(read.running_tools().count(), 1);
        read.line(&user("3", T1, "start again", Value::Null).to_string());
        assert_eq!(read.running_tools().count(), 0);
        // A result that comes after all is what counts.
        read.line(
            &json!({"type": "user", "uuid": "4", "timestamp": T2, "message": {"content": [
                {"type": "tool_result", "tool_use_id": "a", "content": "ok"}]}})
            .to_string(),
        );
        assert!(matches!(
            read.items().next().unwrap().body,
            Body::Tool {
                state: ToolState::Done,
                ..
            }
        ));
    }

    #[test]
    fn a_question_shows_its_choices_and_then_the_answer() {
        let mut read = read(&[
            json!({"type": "assistant", "uuid": "1", "message": {"content": [
            {"type": "tool_use", "id": "q", "name": "AskUserQuestion", "input": {"questions": [
                {"question": "Which first?", "options": [{"label": "B4", "description": "smaller"}]}]}}]}}),
        ]);
        read.line(
            &json!({"type": "user", "uuid": "2",
                "toolUseResult": {"answers": {"Which first?": "B4"}},
                "message": {"content": [{"type": "tool_result", "tool_use_id": "q", "content": "…"}]}})
            .to_string(),
        );
        assert_eq!(
            bodies(&read),
            [Body::Ask {
                questions: vec![Question {
                    text: "Which first?".into(),
                    options: vec![("B4".into(), "smaller".into())],
                }],
                plan: None,
                state: ToolState::Done,
                answer: Some("B4".into()),
            }]
        );
    }

    #[test]
    fn commands_and_compactions_read_as_themselves() {
        let read = read(&[
            json!({"type": "user", "uuid": "0", "isMeta": true, "message": {"content": "<local-command-caveat>x</local-command-caveat>"}}),
            json!({"type": "system", "subtype": "compact_boundary", "uuid": "1", "timestamp": T0,
                "compactMetadata": {"preTokens": 150_000, "postTokens": 9_000}}),
            json!({"type": "user", "uuid": "2", "isCompactSummary": true, "message": {"content": "This session is being continued"}}),
            user(
                "3",
                T1,
                "<command-name>/compact</command-name>\n  <command-message>compact</command-message>\n  <command-args>keep the plan</command-args>",
                Value::Null,
            ),
            user(
                "4",
                T1,
                "<local-command-stdout>\u{1b}[2mCompacted\u{1b}[22m</local-command-stdout>",
                Value::Null,
            ),
        ]);
        assert_eq!(
            bodies(&read),
            [
                Body::Compacted {
                    before: Some(150_000),
                    after: Some(9_000)
                },
                Body::Command {
                    text: "/compact keep the plan".into(),
                    output: Some("Compacted".into())
                },
            ]
        );
        assert_eq!(
            look(&read, &[("/compact keep the plan", T0)]),
            [PromptEvidence::Entered { item: "3".into() }]
        );
    }

    #[test]
    fn a_queue_handed_over_as_one_prompt_enters_each_of_them() {
        let queue = |text: &str| json!({"type": "queue-operation", "operation": "enqueue", "timestamp": T0, "content": text});
        let read = read(&[
            queue("one"),
            queue("not taken"),
            queue("two\nlines"),
            json!({"type": "queue-operation", "operation": "remove", "timestamp": T0, "content": "one"}),
            user("i", T1, "one\ntwo\nlines", Value::Null),
        ]);
        let entered = PromptEvidence::Entered { item: "i".into() };
        assert_eq!(
            look(&read, &[("one", T0), ("not taken", T0), ("two\nlines", T0)]),
            [
                entered.clone(),
                PromptEvidence::Queued { at: ms(T0) },
                entered
            ]
        );
    }

    #[test]
    fn a_queued_prompt_is_queued_until_the_turn_takes_it() {
        let queue = |operation: &str, reason: Option<&str>| {
            json!({"type": "queue-operation", "operation": operation, "timestamp": T1,
                "content": "check B4", "reason": reason})
        };
        let mut read = read(&[queue("enqueue", None)]);
        assert_eq!(
            look(&read, &[("check B4", T0)]),
            [PromptEvidence::Queued { at: ms(T1) }]
        );
        read.line(&queue("remove", Some("absorbed_mid_turn")).to_string());
        assert_eq!(
            look(&read, &[("check B4", T0)]),
            [PromptEvidence::Queued { at: ms(T1) }]
        );
        // A person's steered prompt is recorded as a list of blocks.
        read.line(
            &json!({"type": "attachment", "uuid": "in", "timestamp": T1, "attachment": {
                "type": "queued_command", "prompt": [{"type": "text", "text": "check B4"}],
                "origin": {"kind": "human"}}})
            .to_string(),
        );
        assert_eq!(
            look(&read, &[("check B4", T0)]),
            [PromptEvidence::Entered { item: "in".into() }]
        );
    }

    #[test]
    fn a_prompt_taken_out_of_the_queue_is_found_again_when_resubmitted() {
        let mut read = read(&[
            json!({"type": "queue-operation", "operation": "enqueue", "timestamp": T0, "content": "go"}),
            json!({"type": "queue-operation", "operation": "remove", "timestamp": T1, "content": "go"}),
        ]);
        assert_eq!(
            look(&read, &[("go", T0)]),
            [PromptEvidence::Removed { at: ms(T1) }]
        );
        read.line(&user("1", T2, "go", Value::Null).to_string());
        assert_eq!(
            look(&read, &[("go", T0)]),
            [PromptEvidence::Entered { item: "1".into() }]
        );
    }

    #[test]
    fn each_record_vouches_for_one_message() {
        let read = read(&[
            user("old", T0, "yes", Value::Null),
            user("new", T2, "yes", Value::Null),
        ]);
        assert_eq!(
            look(&read, &[("yes", T1), ("yes", T1)]),
            [
                PromptEvidence::Entered { item: "new".into() },
                PromptEvidence::None
            ]
        );
        // A message that only contains the words is not the message.
        assert_eq!(look(&read, &[("ye", T0)]), [PromptEvidence::None]);
    }

    #[test]
    fn a_message_typed_into_the_terminal_is_found_in_its_paste() {
        let read = read(&[user(
            "1",
            T1,
            "<pasted_content id=\"a42f\">\nline one\nline two\n</pasted_content>",
            Value::Null,
        )]);
        assert_eq!(
            look(&read, &[("line one\nline two", T0)]),
            [PromptEvidence::Entered { item: "1".into() }]
        );
    }

    #[test]
    fn a_follower_reads_whole_lines_and_starts_over_on_a_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let mut follower = Follower::new(&path);
        assert_eq!(follower.poll().unwrap(), Polled::Same);
        let line = user("1", T0, "héllo", Value::Null).to_string() + "\n";
        let (head, tail) = line.as_bytes().split_at(line.find('é').unwrap() + 1);
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(head).unwrap();
        follower.poll().unwrap();
        assert_eq!(follower.conversation().items().count(), 0);
        file.write_all(tail).unwrap();
        assert_eq!(follower.poll().unwrap(), Polled::Grew);
        assert_eq!(
            follower.conversation().items().next().unwrap().body,
            Body::Prompt {
                from: From::Person,
                label: None,
                text: "héllo".into(),
                images: 0
            }
        );
        assert_eq!(follower.poll().unwrap(), Polled::Same);
        std::fs::write(&path, "").unwrap();
        assert_eq!(follower.poll().unwrap(), Polled::Reset);
        assert_eq!(follower.conversation().items().count(), 0);
    }
}
