//! The live half of `scripts/native-claude-mod-smoke.py`: wt's production
//! Claude launch and messenger against a real Claude Code session on a
//! private tmux server and cache. Each subcommand is one step the script
//! drives; see the script for the cases.

use std::{env, path::PathBuf, time::Duration};

use tokio_util::sync::CancellationToken;
use wt_harness::{
    ClaudeHarness, ClaudeInjector, ClaudeLaunchArgs, ClaudeMessageOutcome, ClaudeMessenger,
    ClaudePaths, ClaudeSessionManager, ClaudeSessionTarget,
};
use wt_platform::process::ProcessRunner;
use wt_tmux::{TmuxClient, TmuxServer};

const SLUG: &str = "smoke";

struct Setup {
    paths: ClaudePaths,
    socket: PathBuf,
    cwd: PathBuf,
}

impl Setup {
    fn manager(&self) -> ClaudeSessionManager {
        let tmux = TmuxClient::new(
            ProcessRunner::default(),
            TmuxServer::at(&self.socket)
                .with_cwd(&self.cwd)
                .with_config_file("/dev/null"),
        );
        // The cheapest model, and the default permission mode whatever the
        // person's settings choose: the session only answers trivial prompts.
        // A smoke session never updates the person's install, which the
        // restart case reads from a scratch copy on PATH.
        ClaudeSessionManager::new(ClaudeHarness::new(self.paths.clone()), tmux)
            .with_launch_args(Some(ClaudeLaunchArgs::new(
                SLUG,
                &self.cwd,
                ["--model", "haiku", "--permission-mode", "default"]
                    .map(str::to_owned)
                    .to_vec(),
            )))
            // A worktree's slot, so it is given the worker protocol; the
            // person's own CLAUDE.md, which may hold the same rules, is not
            // loaded, so an answer from them comes from the protocol.
            .with_worktree_ids(wt_harness::WorktreeIds::new(|slug| {
                (slug == SLUG).then(|| "B4".to_owned())
            }))
            .with_launch_env([
                ("DISABLE_AUTOUPDATER".to_owned(), "1".to_owned()),
                ("CLAUDE_CODE_DISABLE_CLAUDE_MDS".to_owned(), "1".to_owned()),
            ])
    }

    fn target(&self) -> ClaudeSessionTarget {
        ClaudeSessionTarget {
            full_permissions: false,
            generation: 0,
            slug: SLUG.into(),
            cwd: self.cwd.clone(),
            managed_name: None,
        }
    }

    fn session_id(&self) -> String {
        wt_harness::claude_session_id(&self.cwd.canonicalize().unwrap(), None)
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = env::args().skip(1).collect();
    // wt's hook settings run this binary as the recorder, as they run `wt`.
    if args.first().map(String::as_str) == Some("_claude-hook") {
        return record_hook(&args[1..]);
    }
    let [step, home, cache, socket, cwd, rest @ ..] = args.as_slice() else {
        return Err(
            "usage: <start|stop|send|steer|restart|compact-close|hooks|transcript> HOME CACHE SOCKET CWD [TEXT]"
                .into(),
        );
    };
    let setup = Setup {
        paths: ClaudePaths::new(PathBuf::from(home), PathBuf::from(cache)),
        socket: PathBuf::from(socket),
        cwd: PathBuf::from(cwd),
    };
    let cancel = CancellationToken::new();
    match (step.as_str(), rest) {
        ("start", []) => {
            setup
                .manager()
                .ensure_slot(&setup.target(), &cancel)
                .await?;
            println!("started {}", setup.session_id());
        }
        (step @ ("send" | "steer"), [text]) => {
            let messenger =
                ClaudeMessenger::new(setup.manager(), ClaudeInjector::new(&setup.paths.cache_dir));
            let outcome = tokio::time::timeout(
                Duration::from_secs(120),
                messenger.send(&setup.target(), text, step == "steer", &cancel),
            )
            .await??;
            println!("{}", describe(&outcome));
        }
        ("stop", []) => {
            setup.manager().stop(&setup.target(), &cancel).await?;
            println!("stopped");
        }
        ("restart", []) => {
            let manager = setup.manager();
            let installed = manager
                .installed_version()
                .ok_or("the claude on PATH names no installed version")?;
            let live = TmuxClient::new(
                ProcessRunner::default(),
                TmuxServer::at(&setup.socket).with_config_file("/dev/null"),
            )
            .list_sessions(&cancel)
            .await?
            .into_iter()
            .find(|session| session.name == SLUG)
            .ok_or("no live session")?;
            let outcome = manager
                .restart_if_outdated(
                    &setup.target(),
                    &wt_harness::LiveWitness {
                        tmux_id: live.id,
                        created_at: live.created_at,
                    },
                    &installed,
                    &ProcessRunner::default(),
                    &cancel,
                )
                .await?;
            println!(
                "{}",
                serde_json::json!({"installed": installed, "outcome": format!("{outcome:?}")})
            );
        }
        ("compact-close", []) => compact_close(&setup, &cancel).await?,
        ("hooks", []) => {
            let dir = wt_harness::claude_hooks::hook_state_dir(&setup.paths.cache_dir);
            let snapshot = wt_harness::claude_hooks::read_snapshot(&dir, &setup.session_id());
            println!("{}", serde_json::to_string(&snapshot)?);
        }
        ("transcript", []) => {
            let cwd = setup.cwd.canonicalize()?;
            let path = wt_harness::session_jsonl_path(&setup.paths.home, &cwd, &setup.session_id());
            println!("{}", path.display());
        }
        _ => return Err(format!("unknown step {step} {rest:?}").into()),
    }
    Ok(())
}

/// An idle close as `C` asks for it, with the compaction it may ask for
/// first, waited on as wt's host waits (`wt_core::compact_close::PendingClose`
/// over `compaction_progress`, then the final close or a take-back). One
/// JSON line per event, flushed, so the script can act while it waits.
async fn compact_close(
    setup: &Setup,
    cancel: &CancellationToken,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::Write;
    use wt_core::compact_close::{PendingClose, Seen, Step};
    let emit = |value: serde_json::Value| {
        println!("{value}");
        let _ = std::io::stdout().flush();
    };
    let manager = setup.manager();
    let target = setup.target();
    let tmux = TmuxClient::new(
        ProcessRunner::default(),
        TmuxServer::at(&setup.socket).with_config_file("/dev/null"),
    );
    let live = tmux
        .list_sessions(cancel)
        .await?
        .into_iter()
        .find(|session| session.name == SLUG)
        .ok_or("no live session")?;
    let witness = wt_harness::LiveWitness {
        tmux_id: live.id,
        created_at: live.created_at,
    };
    let owner = wt_harness::close_marker::CloseOwner::take(&setup.paths.lock_dir)?;
    let marker = async || {
        let session = tmux
            .list_sessions(cancel)
            .await
            .ok()?
            .into_iter()
            .find(|session| session.name == SLUG)?;
        Some(serde_json::json!({
            "requested_ms": session.close_requested_at,
            "owner": session.close_owner,
            "owner_alive": session.close_owner.as_deref().is_some_and(|owner| {
                wt_harness::close_marker::owner_alive(&setup.paths.lock_dir, owner)
            }),
        }))
    };
    let runner = ProcessRunner::default();
    let asked = manager
        .close_if_idle(
            &target,
            &witness,
            &wt_harness::IdleCloseRequest {
                compact: Some("Keep only what a later turn needs.".to_owned()),
                owner: Some(owner.id().to_owned()),
                after_compaction: None,
            },
            &runner,
            cancel,
        )
        .await?;
    emit(serde_json::json!({
        "event": "asked",
        "outcome": format!("{asked:?}"),
        "owner": owner.id(),
        "marker": marker().await,
    }));
    let wt_harness::IdleCloseOutcome::Compacting {
        requested_ms,
        conversation,
        command,
    } = asked
    else {
        return Ok(());
    };
    let mut machine = PendingClose::new(requested_ms);
    let mut last = None;
    let step = loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let seen = manager
            .compaction_progress(
                &target,
                &witness,
                requested_ms,
                &conversation,
                &command,
                cancel,
            )
            .await
            .unwrap_or(Seen::Unknown);
        if last.as_ref() != Some(&seen) {
            emit(serde_json::json!({"event": "seen", "seen": format!("{seen:?}")}));
            last = Some(seen.clone());
        }
        match machine.step(seen, wt_harness_now_ms()) {
            Step::Wait => {}
            step => break step,
        }
    };
    let finished = match &step {
        Step::Close => Some(
            manager
                .close_if_idle(
                    &target,
                    &witness,
                    &wt_harness::IdleCloseRequest {
                        compact: None,
                        owner: None,
                        after_compaction: Some(requested_ms),
                    },
                    &runner,
                    cancel,
                )
                .await?,
        ),
        _ => None,
    };
    if !matches!(
        finished,
        Some(wt_harness::IdleCloseOutcome::Closed { .. } | wt_harness::IdleCloseOutcome::Gone)
    ) && step != Step::Gone
    {
        manager
            .forget_close(&target, &witness, requested_ms, cancel)
            .await?;
    }
    emit(serde_json::json!({
        "event": "end",
        "step": format!("{step:?}"),
        "close": finished.map(|outcome| format!("{outcome:?}")),
        "marker": marker().await,
    }));
    drop(owner);
    Ok(())
}

fn wt_harness_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

fn describe(outcome: &ClaudeMessageOutcome) -> serde_json::Value {
    match outcome {
        ClaudeMessageOutcome::Sent {
            transport,
            delivered,
            resent,
            fallback,
            mod_skip,
            unsteered,
            ..
        } => serde_json::json!({
            "sent": true,
            "transport": format!("{transport:?}"),
            "delivered": delivered,
            "resent": resent,
            "fallback": fallback.map(|kind| format!("{kind:?}")),
            "mod_skip": mod_skip.as_ref().map(|skip| serde_json::json!({
                "kind": format!("{:?}", skip.kind),
                "reason": skip.reason,
            })),
            "unsteered": unsteered,
        }),
        ClaudeMessageOutcome::Failed {
            reason,
            maybe_submitted,
        } => serde_json::json!({
            "sent": false,
            "reason": reason,
            "maybe_submitted": maybe_submitted,
        }),
    }
}

fn record_hook(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let [record, flag, dir, ..] = args else {
        return Ok(());
    };
    if record != "record" || flag != "--dir" {
        return Ok(());
    }
    // SAFETY: getppid has no preconditions and cannot fail.
    let pid = u32::try_from(unsafe { libc::getppid() }).unwrap_or(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis() as i64;
    let _ = wt_harness::claude_hooks::record(std::path::Path::new(dir), std::io::stdin(), pid, now);
    Ok(())
}
