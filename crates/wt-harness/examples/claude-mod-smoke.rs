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
        ClaudeSessionManager::new(ClaudeHarness::new(self.paths.clone()), tmux).with_launch_args(
            Some(ClaudeLaunchArgs::new(
                SLUG,
                &self.cwd,
                ["--model", "haiku", "--permission-mode", "default"]
                    .map(str::to_owned)
                    .to_vec(),
            )),
        )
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
            "usage: <start|send|steer|hooks|transcript> HOME CACHE SOCKET CWD [TEXT]".into(),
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
