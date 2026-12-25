//! `wt _claude-hook`: the Claude Code hook command.
//!
//! `record --dir <dir>` is the recorder wt installs, through a settings
//! file passed with `claude --settings`, for every session it launches or
//! resumes (`wt_harness::claude_hooks`). `await --dir <dir>` is the second
//! command on `PermissionRequest`: it waits beside the open prompt for the
//! person's answer from the board (`wt_harness::claude_prompts`), or, for a
//! subagent's, leaves `follow --dir <dir> --claude <pid>` behind and returns.
//! Neither takes an answer from its caller. Anything else is the no-op older
//! wt releases' hooks call, which must keep working through an update.
//!
//! The recorder runs on every hook event, before any configuration is loaded, prints
//! nothing (a `UserPromptSubmit` hook's output reaches the model) and always
//! exits 0: a failed record leaves the snapshot as it was, and wt reads the
//! registry alone then. The one exception is a `git commit` the session ran
//! in a worktree whose pull request merged: that `PostToolUse` loads the
//! configuration and returns the `wt next` hint as additional context,
//! from local state only, and still never blocks or fails. The other is a
//! prompt submitted in a worktree with notes waiting (`F` on the board):
//! that `UserPromptSubmit` returns the notes as additional context and
//! then drops them from the worktree's inbox. And a prompt a person typed
//! that carries a link a rule follows (`[automations.follow]`): the session
//! follows it from then on, and is told so the same way.

use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use clap::Args;
use serde_json::{Value, json};
use wt_app_core::{context::AppContext, database::Database};
use wt_config::{Config, LoadOptions};
use wt_harness::claude_prompts;
use wt_platform::process::ProcessRunner;
use wt_vcs::{GitRepository, RepositoryConfig};

/// How long the commit hint may take: Claude Code waits for the hook on
/// every tool call it matches.
const HINT_WAIT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Args, Default)]
pub struct ClaudeHookArgs {
    #[arg(allow_hyphen_values = true, trailing_var_arg = true)]
    pub args: Vec<String>,
}

/// The snapshot directory of a `<command> --dir <dir>` invocation.
fn dir_of<'a>(command: &str, args: &'a [String]) -> Option<&'a str> {
    match args {
        [given, flag, dir, ..] if given == command && flag == "--dir" && !dir.is_empty() => {
            Some(dir)
        }
        _ => None,
    }
}

/// Wait beside the prompt this `PermissionRequest` opened. Whatever goes
/// wrong, the hook says nothing and the prompt stays with the session.
async fn await_answer(state: &str) {
    let Some(input) = read_input(std::io::stdin().lock()) else {
        return;
    };
    let Ok(event) = serde_json::from_slice::<Value>(&input) else {
        return;
    };
    // SAFETY: getppid has no preconditions and cannot fail.
    let claude = u32::try_from(unsafe { libc::getppid() }).unwrap_or(0);
    if claude_prompts::asked_by_subagent(&event) {
        let _ = leave_follower(state, claude, &input);
        return;
    }
    if let Some(output) = follow(state, claude, claude_prompts::Answers::ByHook, &event).await {
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{output}");
        let _ = stdout.flush();
    }
}

async fn follow(
    state: &str,
    claude: u32,
    answers: claude_prompts::Answers,
    event: &Value,
) -> Option<String> {
    // A session from before wt named its pane is answered in the terminal.
    let place = std::env::var(claude_prompts::PANE_ENV).ok()?;
    let (pane, socket) = claude_prompts::pane_and_socket(&place)?;
    let follower = claude_prompts::Follower {
        prompts: claude_prompts::prompts_beside(Path::new(state))?,
        sessions: wt_harness::claude_hooks::hook_sessions_dir()?,
        pid: claude,
        pane: pane.to_owned(),
        tmux: wt_tmux::TmuxClient::new(
            ProcessRunner::new(std::num::NonZeroUsize::MIN),
            wt_tmux::TmuxServer::at(socket),
        ),
        answers,
    };
    follower.follow(event, now_ms()).await
}

/// Start `follow` for `input` in a session of its own, so that it neither
/// holds this hook's output open nor ends with it.
fn leave_follower(state: &str, claude: u32, input: &[u8]) -> std::io::Result<()> {
    use std::{os::unix::process::CommandExt, process::Stdio};
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command
        .args(["_claude-hook", "follow", "--dir", state, "--claude"])
        .arg(claude.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe and touches only the child.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    child
        .stdin
        .take()
        .map_or(Ok(()), |mut stdin| stdin.write_all(input))
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

pub async fn run(args: &ClaudeHookArgs) -> anyhow::Result<i32> {
    if let Some(state) = dir_of("await", &args.args) {
        await_answer(state).await;
        return Ok(0);
    }
    if let Some(state) = dir_of("follow", &args.args) {
        let claude = match &args.args[3..] {
            [flag, pid] if flag == "--claude" => pid.parse().ok(),
            _ => None,
        };
        if let Some(claude) = claude
            && let Some(input) = read_input(std::io::stdin().lock())
            && let Ok(event) = serde_json::from_slice(&input)
        {
            follow(state, claude, claude_prompts::Answers::ByKey, &event).await;
        }
        return Ok(0);
    }
    if let Some(dir) = dir_of("record", &args.args) {
        // The hook command execs this binary, so its parent is Claude Code.
        // SAFETY: getppid has no preconditions and cannot fail.
        let pid = u32::try_from(unsafe { libc::getppid() }).unwrap_or(0);
        let now = now_ms();
        let input = read_input(std::io::stdin().lock());
        crate::end_hook_after_deadline();
        let _ = wt_harness::claude_hooks::record(
            std::path::Path::new(dir),
            input.as_deref().unwrap_or_default(),
            pid,
            now,
        );
        if let Some(cwd) = input.as_deref().and_then(committed_in) {
            let options = LoadOptions {
                cwd,
                ..LoadOptions::default()
            };
            if let Some(output) = commit_hint(options).await {
                println!("{output}");
            }
        }
        let emit = |output: &str| {
            let mut stdout = std::io::stdout().lock();
            let _ = writeln!(stdout, "{output}");
            let _ = stdout.flush();
        };
        // A hook answers once, so what the prompt made the session follow
        // rides with its notes when it has both.
        // Both reads share one wait, which ends before the hook's deadline:
        // a follow that was recorded is always said.
        let until = tokio::time::Instant::now() + HINT_WAIT;
        let followed = match input.as_deref().and_then(|input| {
            prompt_to_follow(Path::new(dir), input, wt_app_core::follows::session_owner())
        }) {
            Some((cwd, owner, prompt)) => {
                tokio::time::timeout_at(until, follow_prompt(cwd, owner, prompt))
                    .await
                    .ok()
                    .flatten()
            }
            None => None,
        };
        let mut told = false;
        let markers = wt_harness::claude_hooks::note_markers_beside(Path::new(dir));
        if let Some(markers) = markers
            && let Some((cwd, slug)) = input
                .as_deref()
                .and_then(|input| prompt_with_notes(&markers, input))
        {
            let options = LoadOptions {
                cwd,
                ..LoadOptions::default()
            };
            let left = until.saturating_duration_since(tokio::time::Instant::now());
            hand_over_notes(
                options,
                &markers,
                &slug,
                followed.as_deref(),
                left,
                |output| {
                    told = true;
                    emit(output);
                },
            )
            .await;
        }
        if !told && let Some(followed) = followed {
            emit(&prompt_context(&followed));
        }
    }
    Ok(0)
}

/// The session's directory and its worktree's slug, when `input` is a
/// prompt submitted in a worktree listed as having notes waiting.
fn prompt_with_notes(markers: &Path, input: &[u8]) -> Option<(PathBuf, String)> {
    let name = b"UserPromptSubmit";
    if !input.windows(name.len()).any(|window| window == name) {
        return None;
    }
    let event: Value = serde_json::from_slice(input).ok()?;
    if event["hook_event_name"] != "UserPromptSubmit" {
        return None;
    }
    let cwd = event["cwd"].as_str().filter(|cwd| !cwd.is_empty())?;
    let slug = wt_harness::claude_hooks::notes_waiting_at(markers, Path::new(cwd))?;
    Some((PathBuf::from(cwd), slug))
}

fn prompt_context(context: &str) -> String {
    json!({
        "hookSpecificOutput": {
            "hookEventName": "UserPromptSubmit",
            "additionalContext": context,
        }
    })
    .to_string()
}

/// The session's directory, the owner of its follows and the prompt, when
/// `input` is a prompt a person typed, in a worktree's session or the
/// manager's, that carries a link some rule follows. A prompt wt delivered
/// (an automation's, another agent's message) follows nothing: its links
/// are not the person's.
fn prompt_to_follow(
    state: &Path,
    input: &[u8],
    owner: Option<String>,
) -> Option<(PathBuf, String, String)> {
    let name = b"UserPromptSubmit";
    if !input.windows(name.len()).any(|window| window == name) {
        return None;
    }
    let links = wt_harness::claude_hooks::follow_links_beside(state);
    if links.is_empty() {
        return None;
    }
    let event: Value = serde_json::from_slice(input).ok()?;
    if event["hook_event_name"] != "UserPromptSubmit" {
        return None;
    }
    let prompt = event["prompt"].as_str()?;
    if !links.iter().any(|link| prompt.contains(link.as_str())) {
        return None;
    }
    let owner = owner?;
    let sent = wt_harness::claude_hooks::sent_beside(state)?;
    if wt_harness::claude_hooks::was_sent(&sent, prompt) {
        return None;
    }
    let cwd = event["cwd"].as_str().filter(|cwd| !cwd.is_empty())?;
    Some((PathBuf::from(cwd), owner, prompt.to_owned()))
}

/// Follow the prompt's links for `owner`, and return what to tell the
/// session about the ones that are new.
async fn follow_prompt(cwd: PathBuf, owner: String, prompt: String) -> Option<String> {
    let options = LoadOptions {
        cwd,
        ..LoadOptions::default()
    };
    let config = tokio::task::spawn_blocking(move || Config::load(&options))
        .await
        .ok()?
        .ok()?;
    let config = Arc::new(config);
    let now = wt_app_core::feeds::epoch_ms() as i64;
    // A link to the place and not to a thing in it follows nothing: no
    // database for that.
    wt_app_core::follows::rules(&config)
        .any(|(_, shape)| {
            wt_core::follow::links_in(&prompt, &shape.link)
                .into_iter()
                .any(|link| {
                    wt_core::follow::Follow::from_link(shape.shape(), link, &owner, now).is_some()
                })
        })
        .then_some(())?;
    let database = Database::open(&config).await.ok()?;
    let followed = wt_app_core::follows::follow_links(
        &config,
        &database,
        &owner,
        &prompt,
        now,
        Default::default(),
    )
    .await;
    let _ = database.shutdown().await;
    wt_app_core::follows::context_note(&followed.ok()?)
}

/// Hand `slug`'s waiting notes to the session whose prompt this is: `emit`
/// takes the hook's reply carrying them as `additionalContext`, and only
/// then are they dropped from the inbox, by name, so a note written
/// meanwhile stays. A hook cut off between the two delivers them once
/// more with the next prompt, which is better than never. Reading is
/// bounded by `wait`; when it fails or runs out, nothing is said
/// and the notes wait for the next prompt.
async fn hand_over_notes(
    options: LoadOptions,
    markers: &Path,
    slug: &str,
    also: Option<&str>,
    wait: Duration,
    emit: impl FnOnce(&str),
) {
    let read = async {
        let config = tokio::task::spawn_blocking(move || Config::load(&options))
            .await
            .ok()?
            .ok()?;
        let database = Database::open(&Arc::new(config)).await.ok()?;
        let state = database.call(|store| Ok(store.read_wt_state()?)).await;
        Some((database, state.ok()?))
    };
    let Some((database, state)) = tokio::time::timeout(wait, read).await.ok().flatten() else {
        return;
    };
    let notes = wt_core::stored_notes(&state["slugs"][slug]);
    let mut left = 0;
    if !notes.is_empty() {
        let now = wt_app_core::feeds::epoch_ms() as i64;
        let mut context = wt_core::notes_context(&notes, now);
        if let Some(also) = also {
            context.push_str("\n\n");
            context.push_str(also);
        }
        emit(&prompt_context(&context));
        let ids: Vec<String> = notes.into_iter().map(|note| note.id).collect();
        let slug = slug.to_owned();
        left = database
            .call(move |store| Ok(store.remove_worktree_notes(&slug, &ids)?))
            .await
            // Unknown: the listing stays, and the next prompt reads again.
            .map_or(1, |(_, left)| left);
    }
    if left == 0 {
        let listing = wt_harness::claude_hooks::clear_notes_waiting(markers, slug);
        // A note saved while this ran found the listing still there and
        // wrote none: look again now that it is gone, or that note would
        // wait where no prompt looks for it.
        let entry = slug.to_owned();
        let waiting = database
            .call(move |store| Ok(store.read_wt_state()?))
            .await
            .map_or(true, |state| {
                !wt_core::stored_notes(&state["slugs"][entry.as_str()]).is_empty()
            });
        if waiting && let Some(listing) = listing {
            let _ = wt_harness::claude_hooks::relist_notes_waiting(markers, slug, &listing);
        }
    }
    let _ = database.shutdown().await;
}

/// The hook's input, or `None` past the recorder's limit, drained: Claude
/// Code waits for the hook to read all of it.
fn read_input(mut input: impl Read) -> Option<Vec<u8>> {
    let limit = wt_harness::claude_hooks::HOOK_INPUT_LIMIT;
    let mut bytes = Vec::new();
    (&mut input).take(limit + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > limit {
        let _ = std::io::copy(&mut input, &mut std::io::sink());
        return None;
    }
    Some(bytes)
}

/// The session's directory, when `input` is a `git commit` that the Bash
/// tool ran and that succeeded.
fn committed_in(input: &[u8]) -> Option<PathBuf> {
    // Most events are not this one, and a tool's output can be large: look
    // before parsing.
    let has = |needle: &[u8]| input.windows(needle.len()).any(|window| window == needle);
    if !has(b"PostToolUse") || !has(b"commit") {
        return None;
    }
    let event: Value = serde_json::from_slice(input).ok()?;
    if event["hook_event_name"] != "PostToolUse" || event["tool_name"] != "Bash" {
        return None;
    }
    if !runs_git_commit(event["tool_input"]["command"].as_str()?) {
        return None;
    }
    event["cwd"]
        .as_str()
        .filter(|cwd| !cwd.is_empty())
        .map(PathBuf::from)
}

/// Whether a shell command line runs `git commit`, in any of its commands.
fn runs_git_commit(command: &str) -> bool {
    command
        .split(['\n', ';', '&', '|', '(', ')', '{', '}'])
        .any(|part| {
            let mut words = part
                .split_whitespace()
                .skip_while(|word| word.contains('=') && !word.starts_with('-'));
            if !words
                .next()
                .is_some_and(|git| git == "git" || git.ends_with("/git"))
            {
                return false;
            }
            while let Some(word) = words.next() {
                match word {
                    "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" => {
                        words.next();
                    }
                    option if option.starts_with('-') => {}
                    subcommand => return subcommand == "commit",
                }
            }
            false
        })
}

/// The hook's reply for a commit in the worktree at `options.cwd` whose
/// pull request merged: the hint as `additionalContext`. Read from the
/// worktree's recorded history and Git only. Everything, loading the
/// configuration and opening the state database included, runs within
/// [`HINT_WAIT`]: a database lock held elsewhere must not hold up every
/// commit. Anything that fails or takes longer says nothing.
async fn commit_hint(options: LoadOptions) -> Option<String> {
    let number = tokio::time::timeout(HINT_WAIT, merged_at(options))
        .await
        .ok()
        .flatten()?;
    let hint = super::merged_hint::Merged::Pr(number).hint();
    Some(
        json!({
            "hookSpecificOutput": {
                "hookEventName": "PostToolUse",
                "additionalContext": hint,
            }
        })
        .to_string(),
    )
}

/// The merged pull request of the worktree at `options.cwd`, if any.
async fn merged_at(options: LoadOptions) -> Option<u64> {
    let (cwd, home) = (options.cwd.clone(), options.home.clone());
    let config = tokio::task::spawn_blocking(move || Config::load(&options))
        .await
        .ok()?
        .ok()?;
    let config = Arc::new(config);
    let database = Database::open(&config).await.ok()?;
    let processes = ProcessRunner::default();
    let ctx = AppContext {
        repository: Arc::new(GitRepository::new(
            RepositoryConfig {
                main_clone: config.paths.main_clone.clone(),
                worktree_root: config.paths.worktree_root.clone(),
                trunk_branch: config.branch.base.clone(),
            },
            processes.clone(),
        )),
        caches: wt_app_core::query_cache::store(&config),
        credentials: Default::default(),
        config,
        home,
        cwd: cwd.clone(),
        database: database.clone(),
        background_processes: processes.clone(),
        interactive_processes: processes.clone(),
        processes,
        cancellation: tokio_util::sync::CancellationToken::new(),
        section_writes: Default::default(),
    };
    let merged = async {
        let records = ctx.repository.inventory(&ctx.cancellation).await.ok()?;
        let row = wt_ops::commands::resolve::worktree_at_cwd(&records, &cwd)?;
        let state = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .ok()?;
        super::merged_hint::merged_pr(&ctx, row, &state).await
    }
    .await;
    let _ = database.shutdown().await;
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_legacy_register_and_unregister_arguments() {
        let command = ClaudeHookArgs::augment_args(clap::Command::new("_claude-hook"));
        assert!(
            command
                .clone()
                .try_get_matches_from(["_claude-hook", "register", "--path", "/tmp/a"])
                .is_ok()
        );
        assert!(
            command
                .try_get_matches_from(["_claude-hook", "unregister", "--slug", "x"])
                .is_ok()
        );
    }

    #[test]
    fn a_git_commit_is_found_in_any_command_of_the_line() {
        for command in [
            "git commit -m 'x'",
            "git add -A && git commit -m \"fix: y\"",
            "cd /w/one; git -C /w/one -c user.name=me commit --amend --no-edit",
            "GIT_EDITOR=true /usr/bin/git --no-pager commit",
            "(git commit -qm wip)",
        ] {
            assert!(runs_git_commit(command), "{command}");
        }
        for command in [
            "git status",
            "git log --grep commit",
            "echo git commit",
            "git -C commit status",
            "gitcommit",
            "",
        ] {
            assert!(!runs_git_commit(command), "{command}");
        }
    }

    #[test]
    fn only_a_successful_bash_commit_with_a_directory_is_read() {
        let event = |name: &str, tool: &str, command: &str, cwd: &str| {
            serde_json::to_vec(&json!({
                "hook_event_name": name, "tool_name": tool, "cwd": cwd,
                "tool_input": {"command": command}, "tool_response": {"stdout": ""}
            }))
            .unwrap()
        };
        assert_eq!(
            committed_in(&event("PostToolUse", "Bash", "git commit -m x", "/w/one")),
            Some(PathBuf::from("/w/one"))
        );
        for input in [
            event("PreToolUse", "Bash", "git commit -m x", "/w/one"),
            event("PostToolUseFailure", "Bash", "git commit -m x", "/w/one"),
            event("PostToolUse", "Agent", "git commit -m x", "/w/one"),
            event("PostToolUse", "Bash", "git push", "/w/one"),
            event("PostToolUse", "Bash", "git commit -m x", ""),
            b"{PostToolUse commit".to_vec(),
        ] {
            assert_eq!(committed_in(&input), None);
        }
        assert_eq!(read_input(&b"{}"[..]).as_deref(), Some(&b"{}"[..]));
    }

    /// The whole hook reply for a commit in worktree "one", read through
    /// the fixture's own configuration.
    async fn reply(fixture: &wt_app_core::test_support::CommandFixture) -> Option<String> {
        let home = fixture._root.path().join("home");
        commit_hint(LoadOptions::new(
            fixture.ctx.cwd.clone(),
            home,
            std::collections::BTreeMap::new(),
        ))
        .await
    }

    #[tokio::test]
    async fn a_commit_on_a_merged_branch_gets_the_next_pr_hint_as_context() {
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let ctx = &fixture.ctx;
        use wt_app_core::test_support::git;
        let anchor = git(ctx, &["rev-parse", "HEAD"]).await;
        std::fs::write(ctx.cwd.join("work.txt"), "work\n").unwrap();
        git(ctx, &["add", "work.txt"]).await;
        git(ctx, &["commit", "-qm", "work"]).await;
        let head = git(ctx, &["rev-parse", "HEAD"]).await;
        ctx.database
            .call(move |store| {
                store.set_slug_base("one", Some(("main", Some(&anchor))))?;
                store.append_worktree_event(
                    "one",
                    1,
                    &wt_core::WorktreeEventKind::Pr {
                        number: 7,
                        change: wt_core::PrChange::Opened,
                    },
                )?;
                store.append_worktree_event(
                    "one",
                    2,
                    &wt_core::WorktreeEventKind::Landed {
                        on: wt_core::LandedOn::Base,
                        head: Some(head),
                        landed_at_ms: None,
                    },
                )?;
                Ok(())
            })
            .await
            .unwrap();
        // Not merged: the hook says nothing.
        assert_eq!(reply(&fixture).await, None);
        ctx.database
            .call(|store| {
                Ok(store.append_worktree_event(
                    "one",
                    3,
                    &wt_core::WorktreeEventKind::Pr {
                        number: 7,
                        change: wt_core::PrChange::Merged,
                    },
                )?)
            })
            .await
            .unwrap();
        let reply: Value = serde_json::from_str(&reply(&fixture).await.unwrap()).unwrap();
        assert_eq!(
            reply,
            json!({"hookSpecificOutput": {
                "hookEventName": "PostToolUse",
                "additionalContext": "PR #7 merged; more work here starts the next PR: wt next --title \"<outcome>\"",
            }})
        );
        // The main clone, and a directory wt has no configuration for, say
        // nothing.
        let home = fixture._root.path().join("home");
        for cwd in [ctx.config.paths.main_clone.clone(), home.clone()] {
            let options = LoadOptions::new(cwd, home.clone(), std::collections::BTreeMap::new());
            assert_eq!(commit_hint(options).await, None);
        }
        fixture.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_prompt_in_a_worktree_with_notes_carries_them_once() {
        use wt_harness::claude_hooks::mark_notes_waiting;
        let fixture = wt_app_core::test_support::CommandFixture::new()
            .await
            .unwrap();
        let ctx = &fixture.ctx;
        let home = fixture._root.path().join("home");
        let markers = fixture._root.path().join("markers");
        let options = || {
            LoadOptions::new(
                ctx.cwd.clone(),
                home.clone(),
                std::collections::BTreeMap::new(),
            )
        };
        let event = |name: &str, cwd: &Path| {
            serde_json::to_vec(&json!({"hook_event_name": name, "cwd": cwd, "prompt": "go"}))
                .unwrap()
        };
        let prompt = event("UserPromptSubmit", &ctx.cwd.join("src"));
        // No worktree is listed: nothing is loaded for the prompt.
        assert_eq!(prompt_with_notes(&markers, &prompt), None);
        ctx.database
            .call(|store| {
                store.add_worktree_note(
                    "one",
                    "Ezequiel is reworking recaps: do not overwrite",
                    1,
                )?;
                store.add_worktree_note("one", "second\nline", 2)?;
                Ok(())
            })
            .await
            .unwrap();
        mark_notes_waiting(&markers, "one", &ctx.cwd).unwrap();
        assert_eq!(
            prompt_with_notes(&markers, &prompt),
            Some((ctx.cwd.join("src"), "one".to_owned()))
        );
        for other in [
            event("Stop", &ctx.cwd),
            event("UserPromptSubmit", &home),
            b"{UserPromptSubmit".to_vec(),
        ] {
            assert_eq!(prompt_with_notes(&markers, &other), None);
        }

        let mut said = Vec::new();
        hand_over_notes(
            options(),
            &markers,
            "one",
            Some("wt now follows a link"),
            HINT_WAIT,
            |reply: &str| said.push(reply.to_owned()),
        )
        .await;
        assert_eq!(said.len(), 1);
        let reply: Value = serde_json::from_str(&said[0]).unwrap();
        assert_eq!(
            reply["hookSpecificOutput"]["hookEventName"],
            "UserPromptSubmit"
        );
        let context = reply["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(
            context.contains("Ezequiel is reworking recaps: do not overwrite"),
            "{context}"
        );
        assert!(context.contains("second\n  line"), "{context}");
        // What the same prompt made the session follow rides along.
        assert!(context.ends_with("\n\nwt now follows a link"), "{context}");
        // Delivered: the inbox is empty and the next prompt loads nothing.
        let left = ctx
            .database
            .call(|store| Ok(store.read_wt_state()?))
            .await
            .unwrap();
        assert!(wt_core::stored_notes(&left["slugs"]["one"]).is_empty());
        assert_eq!(prompt_with_notes(&markers, &prompt), None);

        // A listing with nothing behind it says nothing and is dropped.
        mark_notes_waiting(&markers, "one", &ctx.cwd).unwrap();
        let mut said = Vec::new();
        hand_over_notes(
            options(),
            &markers,
            "one",
            None,
            HINT_WAIT,
            |reply: &str| said.push(reply.to_owned()),
        )
        .await;
        assert!(said.is_empty());
        assert_eq!(prompt_with_notes(&markers, &prompt), None);
        fixture.close().await.unwrap();
    }

    #[test]
    fn only_a_typed_prompt_with_a_followed_link_in_an_owning_session_follows() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path().join("cache");
        let state = wt_harness::claude_hooks::hook_state_dir(&cache);
        let link = "https://app.example.com/chats";
        let prompt = format!("thoughts? {link}?channel=c&thread=t1");
        let event = |name: &str, prompt: &str| {
            serde_json::to_vec(&json!({"hook_event_name": name, "cwd": "/w/one", "prompt": prompt}))
                .unwrap()
        };
        let typed = event("UserPromptSubmit", &prompt);
        let owner = || Some("one".to_owned());
        // No rule follows links: a prompt costs one missing file.
        assert_eq!(prompt_to_follow(&state, &typed, owner()), None);
        wt_harness::claude_hooks::list_follow_links(&cache, &[link.to_owned()]).unwrap();
        assert_eq!(
            prompt_to_follow(&state, &typed, owner()),
            Some((PathBuf::from("/w/one"), "one".to_owned(), prompt.clone()))
        );
        // A session that owns no follows, another event, a prompt without
        // the link.
        assert_eq!(prompt_to_follow(&state, &typed, None), None);
        assert_eq!(
            prompt_to_follow(&state, &event("Stop", &prompt), owner()),
            None
        );
        assert_eq!(
            prompt_to_follow(
                &state,
                &event("UserPromptSubmit", "UserPromptSubmit go"),
                owner()
            ),
            None
        );
        // The same text delivered by wt is not the person's.
        wt_harness::claude_hooks::mark_sent(&wt_harness::claude_hooks::sent_dir(&cache), &prompt);
        assert_eq!(prompt_to_follow(&state, &typed, owner()), None);
        let reply: Value = serde_json::from_str(&prompt_context("wt now follows x")).unwrap();
        assert_eq!(
            reply["hookSpecificOutput"]["additionalContext"],
            "wt now follows x"
        );
    }

    #[test]
    fn only_a_record_with_a_directory_records() {
        let args = |words: &[&str]| {
            words
                .iter()
                .map(|word| (*word).to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            dir_of("record", &args(&["record", "--dir", "/c/h"])),
            Some("/c/h")
        );
        assert_eq!(dir_of("record", &args(&["record"])), None);
        assert_eq!(
            dir_of("record", &args(&["register", "--path", "/tmp/a"])),
            None
        );
        assert_eq!(dir_of("record", &args(&["record", "--dir", ""])), None);
    }
}
