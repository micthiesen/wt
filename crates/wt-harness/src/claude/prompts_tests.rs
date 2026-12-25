//! The follower and the host's answer, over a private tmux server whose pane
//! draws Claude Code's dialog and a registry entry the test writes.

use std::{num::NonZeroUsize, sync::Arc};

use tokio::task::JoinHandle;
use wt_core::prompt::QuestionAnswer;
use wt_platform::process::ProcessRunner;
use wt_tmux::{CreateSession, TmuxServer};

use super::*;

struct Rig {
    root: tempfile::TempDir,
    tmux: TmuxClient,
    pane: String,
}

fn dialog_of(title: &str, command: &str) -> String {
    let (rule, dots) = ("─".repeat(60), "╌".repeat(60));
    format!(
        "{rule}\n {title}\n\n{dots}\n {command}\n{dots}\n\n Do you want to proceed?\n ❯ 1. Yes\n   \
         2. No\n\n tab to amend · esc to cancel\n"
    )
}

impl Rig {
    /// The pane shows `screen` until it gets a key, then `got <key>`.
    async fn new(screen: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("screen"), screen).unwrap();
        fs::create_dir(root.path().join("sessions")).unwrap();
        let tmux = TmuxClient::new(
            ProcessRunner::new(NonZeroUsize::new(4).unwrap()),
            TmuxServer::at(root.path().join("t.sock")).with_config_file("/dev/null"),
        );
        let cancel = CancellationToken::new();
        let script = format!(
            "cd '{}'; clear; cat screen; stty raw -echo; key=$(dd bs=1 count=1 2>/dev/null); \
             printf %s \"$key\" > key; clear; echo got; exec cat",
            root.path().display()
        );
        tmux.create_session(
            &CreateSession {
                name: "one".into(),
                cwd: root.path().to_owned(),
                command: vec!["/bin/sh".into(), "-c".into(), script],
                width: Some(100),
                height: Some(40),
            },
            &cancel,
        )
        .await
        .unwrap();
        let pane = tmux.list_all_panes(&cancel).await.unwrap()[0].id.clone();
        let rig = Self { root, tmux, pane };
        rig.registry("waiting", 1);
        rig
    }

    fn registry(&self, status: &str, at: i64) {
        self.registry_for(status, "permission prompt", at);
    }

    fn registry_for(&self, status: &str, waiting: &str, at: i64) {
        // SAFETY: getppid has no preconditions and cannot fail.
        for pid in [std::process::id(), unsafe { libc::getppid() } as u32] {
            write_private(
                &self.root.path().join(format!("sessions/{pid}.json")),
                json!({"status": status, "waitingFor": waiting, "statusUpdatedAt": at})
                    .to_string()
                    .as_bytes(),
            )
            .unwrap();
        }
    }

    fn dir(&self) -> PathBuf {
        self.root.path().join("prompts")
    }

    fn follow(&self, answers: Answers, event: Value) -> JoinHandle<Option<String>> {
        let follower = Arc::new(Follower {
            prompts: self.dir(),
            sessions: self.root.path().join("sessions"),
            pid: match answers {
                // SAFETY: getppid has no preconditions and cannot fail.
                Answers::ByHook => unsafe { libc::getppid() as u32 },
                Answers::ByKey => std::process::id(),
            },
            pane: self.pane.clone(),
            tmux: self.tmux.clone(),
            answers,
        });
        tokio::spawn(async move { follower.follow(&event, 5).await })
    }

    async fn open(&self) -> PromptRecord {
        for _ in 0..200 {
            if let Some(record) = open_prompts(&self.dir()).pop() {
                return record;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("no prompt was published");
    }

    async fn answer(&self, seen: &PromptSeen, answer: &PromptAnswer) -> AnswerOutcome {
        super::answer(&self.dir(), "one", seen, answer).await
    }

    fn key(&self) -> Option<String> {
        fs::read_to_string(self.root.path().join("key")).ok()
    }

    async fn close(self) {
        let _ = self.tmux.kill_server(&CancellationToken::new()).await;
    }
}

fn bash(command: &str, agent: bool) -> Value {
    let mut event = json!({
        "session_id": "s1",
        "tool_name": "Bash",
        "tool_input": {"command": command},
    });
    if agent {
        event["agent_id"] = "a1".into();
        event["agent_type"] = "general-purpose".into();
    }
    event
}

fn pick(index: usize) -> PromptAnswer {
    PromptAnswer::Choice { index, text: None }
}

fn is_stale(outcome: &AnswerOutcome) -> bool {
    matches!(outcome, AnswerOutcome::Stale(_))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_picked_choice_is_the_hooks_answer_and_is_sent_once() {
    let rig = Rig::new(&dialog_of("Bash command", "npm view a")).await;
    let hook = rig.follow(Answers::ByHook, bash("npm view a", false));
    let record = rig.open().await;
    assert_eq!(record.tmux_session, "one");
    let seen = record.prompt.seen();

    // Another prompt's answer, one for other content, one from a row the
    // prompt is not on, and half an answer pass nothing on.
    let other = PromptSeen {
        id: "s1-1-1".into(),
        ..seen.clone()
    };
    assert!(is_stale(&rig.answer(&other, &pick(0)).await));
    let changed = PromptSeen {
        digest: "0".into(),
        ..seen.clone()
    };
    assert!(is_stale(&rig.answer(&changed, &pick(0)).await));
    let elsewhere = answer(&rig.dir(), "two", &seen, &pick(0)).await;
    assert!(is_stale(&elsewhere));
    assert!(is_stale(&rig.answer(&seen, &pick(7)).await));
    assert!(!hook.is_finished());

    let dir = rig.dir();
    let given = seen.clone();
    let host = tokio::spawn(async move { answer(&dir, "one", &given, &pick(1)).await });
    let output: Value = serde_json::from_str(&hook.await.unwrap().unwrap()).unwrap();
    assert_eq!(
        output["hookSpecificOutput"]["decision"]["behavior"], "deny",
        "{output}"
    );
    rig.registry("busy", 2);
    assert_eq!(host.await.unwrap(), AnswerOutcome::Taken);
    // The prompt is gone, so a second press finds nothing.
    assert!(open_prompts(&rig.dir()).is_empty());
    assert!(is_stale(&rig.answer(&seen, &pick(1)).await));
    assert_eq!(rig.key(), None);
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_claude_code_does_not_act_on_is_uncertain() {
    let rig = Rig::new(&dialog_of("Bash command", "npm view a")).await;
    let hook = rig.follow(Answers::ByHook, bash("npm view a", false));
    let seen = rig.open().await.prompt.seen();
    let outcome = rig.answer(&seen, &pick(0)).await;
    assert!(
        matches!(outcome, AnswerOutcome::Uncertain(_)),
        "{outcome:?}"
    );
    assert!(hook.await.unwrap().is_some());
    assert!(is_stale(&rig.answer(&seen, &pick(0)).await));
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prompt_answered_in_the_terminal_leaves_the_board_and_says_nothing() {
    let rig = Rig::new(&dialog_of("Bash command", "npm view a")).await;
    let hook = rig.follow(Answers::ByHook, bash("npm view a", false));
    let seen = rig.open().await.prompt.seen();
    rig.registry("busy", 2);
    assert_eq!(hook.await.unwrap(), None);
    assert!(open_prompts(&rig.dir()).is_empty());
    assert!(is_stale(&rig.answer(&seen, &pick(0)).await));
    assert_eq!(fs::read_dir(rig.dir()).unwrap().count(), 0);
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dialog_that_waits_for_its_hooks_is_not_held_back() {
    let rig = Rig::new("nothing\n").await;
    rig.registry("busy", 1);
    let started = std::time::Instant::now();
    let hook = rig.follow(Answers::ByHook, bash("npm view a", false));
    assert_eq!(hook.await.unwrap(), None);
    assert!(started.elapsed() < Duration::from_secs(3));
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dialog_wt_cannot_read_is_shown_without_choices() {
    let rig = Rig::new(" Something new\n [ allow ] [ deny ]\n").await;
    let hook = rig.follow(Answers::ByHook, bash("npm view a", false));
    let record = rig.open().await;
    assert!(record.prompt.open_only.is_some());
    assert!(is_stale(&rig.answer(&record.prompt.seen(), &pick(0)).await));
    assert!(!hook.is_finished());
    hook.abort();
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_subagents_choice_is_pressed_in_its_dialog() {
    let title = "Bash command · from the general-purpose agent";
    let rig = Rig::new(&dialog_of(title, "npm view a")).await;
    let follower = rig.follow(Answers::ByKey, bash("npm view a", true));
    let seen = rig.open().await.prompt.seen();
    assert_eq!(rig.answer(&seen, &pick(1)).await, AnswerOutcome::Taken);
    assert_eq!(rig.key().as_deref(), Some("2"));
    rig.registry("idle", 2);
    assert_eq!(follower.await.unwrap(), None);
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dialog_that_changed_since_it_was_shown_gets_no_key() {
    let title = "Bash command · from the general-purpose agent";
    let rig = Rig::new(&dialog_of(title, "npm view a")).await;
    let follower = rig.follow(Answers::ByKey, bash("npm view a", true));
    let seen = rig.open().await.prompt.seen();
    // tmux checks as it presses: the condition for another call sends none.
    let pane = PaneTarget::id(rig.pane.clone());
    let sent = rig
        .tmux
        .press_if(
            &pane,
            "#{&&:#{C:1. Yes},#{C:npm view b}}",
            "1",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(!sent);
    // Someone answers in the terminal; the board's press comes just after.
    rig.tmux
        .send_keys(&pane, &["x"], &CancellationToken::new())
        .await
        .unwrap();
    for _ in 0..100 {
        if rig.key().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(is_stale(&rig.answer(&seen, &pick(0)).await));
    assert_eq!(rig.key().as_deref(), Some("x"));
    follower.abort();
    rig.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn questions_go_back_as_answers_and_need_the_question_in_front() {
    let rig = Rig::new("anything\n").await;
    let event = json!({
        "session_id": "s1",
        "tool_name": "AskUserQuestion",
        "tool_input": {"questions": [{
            "question": "Which?", "header": "Pick", "multiSelect": false,
            "options": [{"label": "A", "description": ""}, {"label": "B", "description": ""}],
        }]},
    });
    let hook = rig.follow(Answers::ByHook, event);
    tokio::time::sleep(Duration::from_millis(400)).await;
    // A subagent's permission is in front of it.
    assert!(open_prompts(&rig.dir()).is_empty());
    rig.registry_for("waiting", "input needed", 2);
    let seen = rig.open().await.prompt.seen();
    let dir = rig.dir();
    let host = tokio::spawn(async move {
        let answers = PromptAnswer::Questions(vec![QuestionAnswer {
            options: vec![1],
            own: None,
        }]);
        answer(&dir, "one", &seen, &answers).await
    });
    let output: Value = serde_json::from_str(&hook.await.unwrap().unwrap()).unwrap();
    assert_eq!(
        output["hookSpecificOutput"]["decision"]["updatedInput"]["answers"],
        json!({"Which?": "B"})
    );
    rig.registry("busy", 3);
    assert_eq!(host.await.unwrap(), AnswerOutcome::Taken);
    rig.close().await;
}

#[test]
fn a_prompt_whose_follower_died_is_not_open() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let record = |id: &str, pid: u32, asked_at: i64, agent: Option<&str>| PromptRecord {
        schema: SCHEMA,
        pid,
        tmux_session: "one".into(),
        registry: dir.join("none"),
        prompt: OpenPrompt {
            id: id.into(),
            tool: "Bash".into(),
            agent: agent.map(str::to_owned),
            asked_at,
            body: wt_core::prompt::PromptBody::Plan {
                plan: String::new(),
                choices: vec![],
            },
            open_only: None,
        },
    };
    let mut held = Vec::new();
    let mut put = |record: PromptRecord, alive: bool| {
        let files = Files::new(dir, &record.prompt.id).unwrap();
        files.write("json", &record).unwrap();
        let lock = open_lock(&files.path("alive")).unwrap();
        if alive {
            assert!(try_lock(&lock));
            held.push(lock);
        }
    };
    put(record("dead", 1, 1, None), false);
    put(record("old", 2, 2, None), true);
    put(record("new", 2, 3, None), true);
    put(record("agent", 2, 1, Some("x")), true);
    let mut later = record("later", 3, 1, None);
    later.schema = SCHEMA + 1;
    put(later, true);
    let ids: Vec<_> = open_prompts(dir)
        .into_iter()
        .map(|record| record.prompt.id)
        .collect();
    // A session's own newer ask means its older one was answered, and a
    // record of another build's form is not guessed at.
    assert_eq!(ids, ["agent", "new"]);
    assert!(!dir.join("dead.json").exists());
}

#[test]
fn a_session_names_its_pane_and_socket() {
    assert_eq!(
        pane_and_socket("%12,/tmp/a,b/wt,4021,0"),
        Some(("%12", "/tmp/a,b/wt"))
    );
    for other in ["", ",", "%1,", "%1,wt", "12,/tmp/wt,1,0"] {
        assert_eq!(pane_and_socket(other), None, "{other}");
    }
}
