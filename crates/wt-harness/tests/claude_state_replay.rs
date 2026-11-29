//! Replays of Claude Code 2.1.332 sessions recorded in a lab (structure
//! only: hook event names and fields, registry status changes, transcript
//! record shapes) through wt's classifier, asserting the session state at
//! each change. Each scenario names where the classification before the
//! hook recorder was wrong.

use std::{fs, io::Write, path::Path};

use serde_json::{Value, json};
use wt_core::SessionState;
use wt_core::session_state::{Activity, AskKind, ErrorKind, ListState, WorkKind};
use wt_harness::{
    RegistrySession, RegistryStatus,
    claude_hooks::{HookSnapshot, apply},
    claude_state::{classify, read_session_tail},
};

const PID: u32 = 4242;

struct Replay {
    registry: Option<RegistrySession>,
    hooks: Option<HookSnapshot>,
    ended: Option<String>,
    conversation: u32,
    transcript: Vec<Value>,
    /// The checkout keeps durable scheduled tasks a start may restore.
    tasks_restorable: bool,
    dir: tempfile::TempDir,
}

impl Replay {
    fn new(with_registry: bool) -> Self {
        Self {
            registry: with_registry.then(|| registry("s0", "idle")),
            hooks: None,
            ended: None,
            conversation: 0,
            transcript: Vec::new(),
            tasks_restorable: false,
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn session_id(&self) -> String {
        format!("s{}", self.conversation)
    }

    /// Apply one recorded step; `hooks` false replays a session launched
    /// without wt's hooks.
    fn step(&mut self, step: &Value, hooks: bool) {
        if let Some(change) = step.get("registry") {
            match change["op"].as_str() {
                Some("removed") => self.registry = None,
                _ => {
                    if change.get("newSession").is_some() {
                        self.conversation += 1;
                        self.transcript.clear();
                    }
                    let entry = self.registry.get_or_insert_with(|| registry("s0", "idle"));
                    entry.session_id = format!("s{}", self.conversation);
                    if let Some(status) = change.get("status").and_then(Value::as_str) {
                        entry.status = status_of(status);
                    }
                    // Claude Code stamps every status change.
                    entry
                        .extra
                        .insert("statusUpdatedAt".into(), step["t"].clone());
                    if let Some(waiting) = change.get("waitingFor") {
                        entry.waiting_for = waiting.as_str().map(str::to_owned);
                    }
                }
            }
        }
        if let Some(event) = step.get("hook")
            && hooks
        {
            let mut event = event.clone();
            let name = event["hook_event_name"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            // A clear or resume starts the next conversation's events.
            let id = if name == "SessionStart"
                && matches!(event["source"].as_str(), Some("clear" | "resume"))
            {
                format!("s{}", self.conversation + 1)
            } else {
                self.session_id()
            };
            event["session_id"] = json!(id);
            let mut snapshot = self
                .hooks
                .take()
                .filter(|snapshot| snapshot.session_id == id)
                .unwrap_or_else(|| HookSnapshot {
                    session_id: id.clone(),
                    pid: PID,
                    ..HookSnapshot::default()
                });
            apply(
                &mut snapshot,
                &event,
                step["t"].as_i64().unwrap_or(0),
                self.ended.as_deref(),
                self.tasks_restorable,
            );
            if name == "SessionEnd" {
                self.ended = Some(id.clone());
            }
            self.hooks = Some(snapshot);
        }
        if let Some(record) = step.get("transcript") {
            self.transcript.push(transcript_record(record));
        }
    }

    /// The classification before the hook recorder: the registry status
    /// alone, else the transcript tail, through the legacy mapping.
    fn legacy_state(&self) -> SessionState {
        let path = self.dir.path().join("legacy.jsonl");
        let mut file = fs::File::create(&path).unwrap();
        for record in &self.transcript {
            writeln!(file, "{record}").unwrap();
        }
        drop(file);
        let tail = read_session_tail(&path, None);
        let derived = wt_harness::derive_session_state(
            &tail,
            true,
            self.registry.as_ref().map(|entry| entry.status),
        );
        let mut state = derived.to_session_state(self.registry.is_some());
        state.attention.queued = tail.queued;
        state
    }

    fn state(&self, tmux_live: bool) -> SessionState {
        let path = self.dir.path().join("conversation.jsonl");
        let mut file = fs::File::create(&path).unwrap();
        for record in &self.transcript {
            writeln!(file, "{record}").unwrap();
        }
        drop(file);
        let mut tail = read_session_tail(&path, None);
        // Claude Code writes no transcript before the first prompt.
        tail.has_jsonl = !self.transcript.is_empty();
        tail.scheduling = Some(wt_harness::claude_state::scan_scheduling(&path));
        classify(
            self.registry.as_ref(),
            self.hooks.as_ref(),
            tmux_live,
            &tail,
        )
    }
}

fn registry(session_id: &str, status: &str) -> RegistrySession {
    RegistrySession {
        pid: PID,
        session_id: session_id.into(),
        cwd: "/lab".into(),
        name: Some("lab".into()),
        status: status_of(status),
        waiting_for: None,
        kind: "interactive".into(),
        entrypoint: "cli".into(),
        started_at: 1,
        updated_at: 1,
        extra: Default::default(),
    }
}

fn status_of(status: &str) -> RegistryStatus {
    match status {
        "busy" => RegistryStatus::Busy,
        "shell" => RegistryStatus::Shell,
        "idle" => RegistryStatus::Idle,
        "waiting" => RegistryStatus::Waiting,
        _ => RegistryStatus::Unknown,
    }
}

/// A transcript record with the recorded shape, and placeholder text.
fn transcript_record(shape: &Value) -> Value {
    let kind = shape["type"].as_str().unwrap_or_default();
    let blocks = shape["blocks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|block| {
            let mut parts = block.split(':');
            match parts.next() {
                Some("tool_use") => json!({"type": "tool_use", "id": "t", "name": parts.next().unwrap_or("Tool"), "input": {}}),
                Some("tool_result") => json!({"type": "tool_result", "tool_use_id": "t"}),
                Some(other) => json!({"type": other, "text": "x"}),
                None => json!({}),
            }
        })
        .collect::<Vec<_>>();
    let mut record = json!({"type": kind});
    for key in [
        "operation",
        "subtype",
        "isSidechain",
        "isMeta",
        "isApiErrorMessage",
    ] {
        if let Some(value) = shape.get(key) {
            record[key] = value.clone();
        }
    }
    if matches!(kind, "assistant" | "user") {
        record["message"] = json!({"stop_reason": shape.get("stop_reason"), "content": blocks});
    }
    record
}

fn steps(scenario: &str) -> Vec<Value> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/claude-2.1.332")
        .join(format!("{scenario}.jsonl"));
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Every distinct state the scenario passes through, in order.
fn replay(scenario: &str, with_registry: bool, hooks: bool) -> Vec<SessionState> {
    let mut replay = Replay::new(with_registry);
    let mut seen: Vec<SessionState> = vec![replay.state(true)];
    for step in steps(scenario) {
        replay.step(&step, hooks);
        let state = replay.state(true);
        if seen.last() != Some(&state) {
            seen.push(state);
        }
    }
    seen
}

fn lists(states: &[SessionState]) -> Vec<ListState> {
    let mut out: Vec<ListState> = Vec::new();
    for state in states {
        let list = state.list_state();
        if out.last() != Some(&list) {
            out.push(list);
        }
    }
    out
}

/// Before: registry `shell` read as "running a foreground command". It is
/// a background shell after the turn: pending, not closable, not quiet.
#[test]
fn a_background_command_is_pending_after_the_turn() {
    let states = replay("d_background_command", true, true);
    assert_eq!(
        lists(&states),
        [
            ListState::Finished,
            ListState::Working,
            ListState::Pending,
            ListState::Working,
            ListState::Finished
        ]
    );
    let pending = states
        .iter()
        .find(|state| state.list_state() == ListState::Pending)
        .unwrap();
    assert!(!pending.closable() && !pending.restackable() && pending.deliverable());
    assert!(states.last().unwrap().closable());
    // Without hooks the registry alone says the same.
    let hookless = replay("d_background_command", true, false);
    assert!(lists(&hookless).contains(&ListState::Pending));
}

#[test]
fn a_foreground_command_is_working_and_named() {
    let states = replay("c_foreground_command", true, true);
    assert!(states.iter().any(|state| state.activity
        == Activity::Working {
            work: WorkKind::Command {
                tool: Some("Bash".into())
            }
        }));
    assert!(states.last().unwrap().closable());
}

/// The registry stays busy while a background subagent runs after the main
/// turn stopped; then a shell it left keeps the session pending.
#[test]
fn a_background_subagent_works_then_leaves_a_shell() {
    let states = replay("e_background_subagent", true, true);
    assert!(states.iter().any(|state| state.activity
        == Activity::Working {
            work: WorkKind::Subagent
        }));
    assert!(lists(&states).contains(&ListState::Pending));
    let last = states.last().unwrap();
    // Before: the `remove` left a phantom queued message.
    assert_eq!(last.attention.queued, 0, "{last:?}");
    assert!(last.closable(), "{last:?}");
}

#[test]
fn prompts_name_what_they_wait_for() {
    for (scenario, ask) in [
        (
            "f_permission_prompt",
            AskKind::Permission {
                tool: Some("Write".into()),
            },
        ),
        ("g_ask_user_question", AskKind::Question),
        ("h_plan_approval", AskKind::Plan),
    ] {
        let states = replay(scenario, true, true);
        let awaiting = states
            .iter()
            .find(|state| matches!(state.activity, Activity::AwaitingUser { .. }))
            .unwrap_or_else(|| panic!("{scenario}: {states:?}"));
        assert_eq!(
            awaiting.activity,
            Activity::AwaitingUser { ask },
            "{scenario}"
        );
        assert!(!awaiting.closable() && !awaiting.restackable() && !awaiting.deliverable());
        // Without hooks the registry's `waitingFor` still tells a question.
        let hookless = replay(scenario, true, false);
        assert!(
            hookless
                .iter()
                .any(|state| matches!(state.activity, Activity::AwaitingUser { .. }))
        );
    }
}

/// Before: a pending `/loop`, cron or wakeup read as finished and `C`
/// closed it. Between fires it is pending (scheduled), kept by `C` and
/// `S`, and still deliverable.
#[test]
fn a_loop_or_wakeup_is_pending_between_fires() {
    for scenario in ["i_fixed_loop_cron", "i_self_paced_wakeup"] {
        let states = replay(scenario, true, true);
        let between = states
            .iter()
            .find(|state| state.list_state() == ListState::Pending)
            .unwrap_or_else(|| panic!("{scenario}: {states:?}"));
        assert!(!between.closable() && !between.restackable() && between.deliverable());
        assert!(between.busy());
        // Without hooks the transcript shows the scheduling tool: kept.
        let hookless = replay(scenario, true, false);
        let idle = hookless
            .iter()
            .rfind(|state| state.activity == Activity::Finished)
            .unwrap();
        assert!(!idle.closable(), "{scenario}: {idle:?}");
    }
    // The self-paced loop that stopped itself ends finished and closable.
    assert!(
        replay("i_self_paced_wakeup", true, true)
            .last()
            .unwrap()
            .closable()
    );
}

/// A cron deleted in a later turn: that turn's stop has no crons.
#[test]
fn a_deleted_cron_leaves_nothing_pending() {
    let states = replay("i_cron_delete", true, true);
    assert!(states.last().unwrap().closable());
}

#[test]
fn a_manual_compaction_is_working_compacting() {
    let states = replay("j_manual_compact", true, true);
    assert!(states.iter().any(|state| state.activity
        == Activity::Working {
            work: WorkKind::Compacting
        }));
}

/// Before: an API error read as finished and `C` closed it.
#[test]
fn an_api_error_is_errored_and_kept() {
    let states = replay("m_api_error", true, true);
    let last = states.last().unwrap();
    assert_eq!(
        last.activity,
        Activity::Errored {
            error: ErrorKind::ModelNotFound
        }
    );
    assert!(!last.closable());
    // Without hooks the transcript's error record says it, for display.
    let hookless = replay("m_api_error", true, false);
    assert!(matches!(
        hookless.last().unwrap().activity,
        Activity::Errored { .. }
    ));
}

/// Esc stops a turn with no `Stop` hook. The registry goes idle with the
/// snapshot's turn still open: the turn left what the last stop reported,
/// changed by what its own hooks showed. Here nothing: finished and
/// closable. Before this, it was kept until a turn stopped again.
#[test]
fn an_interrupted_turn_keeps_the_last_stops_pending_work() {
    // A turn that stopped first, so the last stop's pending is known.
    let started = steps("b_text_turn");
    let mut replay = Replay::new(true);
    for step in &started {
        replay.step(step, true);
    }
    for step in steps("l_esc_interrupt") {
        replay.step(&step, true);
    }
    assert!(replay.hooks.as_ref().unwrap().turn_open, "no Stop fired");
    let state = replay.state(true);
    assert_eq!(state.activity, Activity::Finished);
    assert!(state.closable() && state.restackable(), "{state:?}");
    // The same interrupt after the turn created a cron: a scheduled wake.
    let mut replay = Replay::new(true);
    for step in &started {
        replay.step(step, true);
    }
    for step in steps("l_esc_interrupt") {
        replay.step(&step, true);
        if step["hook"]["tool_name"] == "Bash" {
            replay.step(
                &json!({"t": 2, "hook": {"hook_event_name": "PostToolUse", "tool_name": "CronCreate",
                    "tool_response": {"id": "c9", "recurring": true, "nextFireAt": 5}}}),
                true,
            );
        }
    }
    let state = replay.state(true);
    assert_eq!(state.list_state(), ListState::Pending, "{state:?}");
    assert!(!state.closable() && !state.restackable());
    // A conversation never seen to start or stop stays unknown.
    let state = replay_from("l_esc_interrupt");
    assert!(!state.closable(), "{state:?}");
}

/// A turn that failed on an API error with no task lists in the payload
/// leaves the last stop's pending work, changed by its own hooks.
#[test]
fn a_failed_turn_derives_its_pending_work() {
    let mut replay = Replay::new(true);
    for step in [
        json!({"t": 1, "hook": {"hook_event_name": "SessionStart", "source": "startup"}}),
        json!({"t": 2, "registry": {"op": "change", "status": "busy"}}),
        json!({"t": 3, "hook": {"hook_event_name": "UserPromptSubmit"}}),
        json!({"t": 4, "hook": {"hook_event_name": "PostToolUse", "tool_name": "ScheduleWakeup",
            "tool_response": {"scheduledFor": 9}}}),
        json!({"t": 5, "hook": {"hook_event_name": "StopFailure", "error": "rate_limit"}}),
        json!({"t": 6, "registry": {"op": "change", "status": "idle"}}),
    ] {
        replay.step(&step, true);
    }
    let state = replay.state(true);
    assert_eq!(
        state.activity,
        Activity::Errored {
            error: ErrorKind::RateLimit
        }
    );
    assert!(
        !state.pending.is_known_empty() && !state.restackable(),
        "{state:?}"
    );
}

fn replay_from(scenario: &str) -> SessionState {
    let mut replay = Replay::new(true);
    for step in steps(scenario) {
        replay.step(&step, true);
    }
    replay.state(true)
}

/// Before: after `/clear` the board read the old conversation. The live
/// process carries on in a new one, linked to the old by the hooks.
#[test]
fn a_clear_follows_the_live_process_into_its_new_conversation() {
    let mut replay = Replay::new(true);
    for step in steps("n_clear_then_resume") {
        replay.step(&step, true);
    }
    assert_eq!(replay.registry.as_ref().unwrap().session_id, "s2");
    let hooks = replay.hooks.as_ref().unwrap();
    assert_eq!(hooks.session_id, "s2");
    assert_eq!(hooks.previous_session_id.as_deref(), Some("s1"));
    let state = replay.state(true);
    assert_eq!(state.activity, Activity::Finished);
    // A fresh conversation's wakes are not the old one's: not observed yet.
    assert!(!state.closable());
}

#[test]
fn starting_and_gone_are_told_from_the_process() {
    let starting = Replay::new(false).state(true);
    assert_eq!(starting.activity, Activity::Starting);
    assert!(!starting.closable() && !starting.deliverable() && starting.busy());
    let started = replay("a_started_before_prompt", false, true);
    assert_eq!(started.last().unwrap().activity, Activity::Finished);
    // `kill -9` and `tmux kill-session`: no registry entry, no tmux.
    let mut gone = Replay::new(true);
    for step in steps("z_tmux_kill_session") {
        gone.step(&step, true);
    }
    let state = gone.state(false);
    assert_eq!(state.activity, Activity::Exited { mid_turn: false });
    assert!(state.restackable() && !state.busy());
}

/// A plain text turn: working, then finished with nothing pending.
#[test]
fn a_text_turn_finishes_closable() {
    let states = replay("b_text_turn", true, true);
    assert_eq!(
        lists(&states),
        [ListState::Finished, ListState::Working, ListState::Finished]
    );
    assert!(states.last().unwrap().closable());
}

/// A fresh start has nothing pending, so a session launched and never
/// prompted closes. Not so when the checkout keeps durable scheduled tasks
/// a start may restore, or after a resume, which may bring back crons:
/// what is pending is known only at the first stop.
#[test]
fn a_fresh_start_is_quiet_and_a_resume_is_not_known() {
    let fresh = replay("a_started_before_prompt", true, true);
    assert!(fresh.last().unwrap().closable(), "{fresh:?}");
    let mut restorable = Replay::new(true);
    restorable.tasks_restorable = true;
    for step in steps("a_started_before_prompt") {
        restorable.step(&step, true);
    }
    assert!(!restorable.state(true).closable());
    let mut resumed = Replay::new(true);
    resumed.step(
        &json!({"t": 1, "hook": {"hook_event_name": "SessionStart", "source": "resume"}}),
        true,
    );
    resumed.conversation = 1;
    resumed.registry.as_mut().unwrap().session_id = "s1".into();
    assert!(!resumed.state(true).closable());
}

/// Between the prompt and the registry turning busy (50 to 100 ms in the
/// lab) a turn has just started: working, not finished or interrupted.
#[test]
fn a_turn_that_just_started_is_working() {
    let mut replay = Replay::new(true);
    for step in steps("b_text_turn") {
        let prompt = step["hook"]["hook_event_name"] == "UserPromptSubmit";
        replay.step(&step, true);
        if prompt {
            let state = replay.state(true);
            assert_eq!(state.list_state(), ListState::Working, "{state:?}");
            assert!(!state.closable());
            return;
        }
    }
    panic!("no prompt in the capture");
}

/// A rate limit auto-continues when it resets: never quiet, never
/// closable, with or without hooks.
#[test]
fn a_rate_limited_turn_may_resume_by_itself() {
    let mut replay = Replay::new(true);
    for step in steps("b_text_turn") {
        replay.step(&step, true);
    }
    for step in [
        json!({"t": 3000, "hook": {"hook_event_name": "UserPromptSubmit"}}),
        json!({"t": 3050, "registry": {"op": "change", "status": "busy"}}),
        json!({"t": 3400, "hook": {"hook_event_name": "StopFailure", "error": "rate_limit"}}),
        json!({"t": 3450, "registry": {"op": "change", "status": "idle"}}),
    ] {
        replay.step(&step, true);
    }
    let state = replay.state(true);
    assert_eq!(
        state.activity,
        Activity::Errored {
            error: ErrorKind::RateLimit
        }
    );
    assert!(
        !state.closable() && !state.restackable() && state.busy(),
        "{state:?}"
    );
    // It will run again by itself, so automations wait for it too, and
    // say so after an hour.
    assert!(
        state.automation_hold().is_some_and(|hold| hold.unresolved),
        "{state:?}"
    );
    // Without hooks the transcript's rate-limit record says the same.
    let mut hookless = Replay::new(true);
    hookless
        .transcript
        .push(json!({"type": "user", "message": {"content": [{"type": "text", "text": "x"}]}}));
    hookless.transcript.push(json!({"type": "assistant", "isApiErrorMessage": true,
        "apiErrorType": "rate_limit_error", "message": {"stop_reason": "stop_sequence", "content": []}}));
    let state = hookless.state(true);
    assert!(!state.restackable() && state.busy(), "{state:?}");
    assert!(!state.quiet_for_automations(), "{state:?}");
}

/// A recorder that stopped running leaves a snapshot that no longer says
/// what is pending: a registry change well after its last event is doubt.
#[test]
fn a_snapshot_older_than_the_registry_proves_nothing() {
    let mut replay = Replay::new(true);
    for step in steps("b_text_turn") {
        replay.step(&step, true);
    }
    assert!(replay.state(true).closable());
    // A turn ran and ended with no hook recorded.
    replay.step(
        &json!({"t": 60000, "registry": {"op": "change", "status": "busy"}}),
        true,
    );
    replay.step(
        &json!({"t": 70000, "registry": {"op": "change", "status": "idle"}}),
        true,
    );
    let state = replay.state(true);
    assert!(!state.closable() && !state.restackable(), "{state:?}");
}

/// The scenarios where the classification before the hook recorder was
/// wrong, at the point it was wrong: it closed a session with a pending
/// loop or wakeup, closed one stopped on an API error, and kept one for a
/// phantom queued message.
#[test]
fn the_old_classification_was_wrong_here() {
    let at = |scenario: &str, pick: fn(&SessionState) -> bool| {
        let mut replay = Replay::new(true);
        for step in steps(scenario) {
            replay.step(&step, true);
            let state = replay.state(true);
            if pick(&state) {
                return (state, replay.legacy_state());
            }
        }
        panic!("{scenario}: never reached")
    };
    for scenario in ["i_fixed_loop_cron", "i_self_paced_wakeup"] {
        let (now, before) = at(scenario, |state| state.list_state() == ListState::Pending);
        assert!(!now.closable());
        assert!(before.closable(), "{scenario}: {before:?}");
    }
    let (now, before) = at("m_api_error", |state| {
        matches!(state.activity, Activity::Errored { .. })
    });
    assert!(!now.closable());
    assert!(before.closable(), "{before:?}");
    // The background subagent's final turn: a `remove` left "1 queued".
    let mut replay = Replay::new(true);
    for step in steps("e_background_subagent") {
        replay.step(&step, true);
    }
    assert!(replay.state(true).closable());
    let count = |operation: &str| {
        replay
            .transcript
            .iter()
            .filter(|record| record["operation"] == operation)
            .count()
    };
    // The old count, enqueues less dequeues, ignored `remove`.
    assert_eq!(count("enqueue") - count("dequeue"), 1);
    assert_eq!(count("remove"), 1);
}
