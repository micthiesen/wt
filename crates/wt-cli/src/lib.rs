//! The top application layer: the CLI commands, and [`main`], which loads the
//! process's one configuration and composes a command, the engine (in the wt
//! service or in a board) or a board that is the service's client. A command
//! the host also runs lives in wt-ops.
//!
//! The `wt` binary in `crates/wt-app` is a shim that calls [`main`] with the
//! identity it was compiled as, so a release rebuilds only that shim.

mod commands;
mod stale_build;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use wt_config::{Config, LoadOptions};
use wt_platform::lock::MachineSlots;
use wt_platform::process::{ProcessBudget, ProcessClass, ProcessRunner};
use wt_runtime::TaskScope;
use wt_vcs::{GitRepository, RepositoryConfig};

#[derive(Parser)]
#[command(name = "wt", version = wt_app_core::build_info::native_version(), about = "Git worktree manager")]
struct Cli {
    #[arg(long = "_boot-probe", hide = true)]
    boot_probe: bool,
    /// Print version
    #[arg(short = 'v', action = clap::ArgAction::Version)]
    _version: Option<bool>,
    /// Act on this repository of the configuration's [repos], instead of
    /// the one the directory is in. Goes before the command:
    /// wt --repo relay ls
    // Not global: a command that passes its arguments on (the gh and git
    // guards) must keep a --repo that is theirs.
    #[arg(long, value_name = "NAME")]
    repo: Option<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

pub use wt_app_core::build_info::BuildInfo;

#[cfg(test)]
mod cli_tests {
    use super::*;

    #[test]
    fn boot_token_does_not_reach_child_processes() {
        const CHILD: &str = "WT_TEST_BOOT_TOKEN_CHILD";
        let token = wt_launcher::BOOT_ATTEMPT_TOKEN_ENV;
        if std::env::var_os(CHILD).is_some() {
            // SAFETY: this re-executed process runs only this test, and the
            // harness thread waiting on it does not read the environment.
            let options = unsafe { startup_options() };
            assert_eq!(options.env.get(token).map(String::as_str), Some("attempt"));
            let inherited = std::process::Command::new("/usr/bin/env").output().unwrap();
            assert!(
                !String::from_utf8_lossy(&inherited.stdout).contains(token),
                "a child process inherited the boot token"
            );
            return;
        }
        // The environment is process-wide, so the startup path runs in a
        // process of its own, launched the way the launcher starts wt.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "cli_tests::boot_token_does_not_reach_child_processes",
            ])
            .env(CHILD, "1")
            .env(token, "attempt")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}"
        );
    }

    #[test]
    fn error_chain_prints_an_embedded_source_once() {
        /// An error whose message already embeds its source's.
        #[derive(Debug)]
        struct Embedded(std::io::Error);
        impl std::fmt::Display for Embedded {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "trust file /h/config.toml: {}", self.0)
            }
        }
        impl std::error::Error for Embedded {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }
        let error = anyhow::Error::new(Embedded(std::io::Error::from_raw_os_error(1)))
            .context("prepare target trust");
        let text = error_chain(&error);
        assert_eq!(text.matches("os error 1").count(), 1, "{text}");
        assert!(text.starts_with("prepare target trust: trust file /h/config.toml: "));
        let plain = anyhow::anyhow!("inner").context("outer");
        assert_eq!(error_chain(&plain), "outer: inner");
    }

    #[test]
    fn every_visible_argument_and_subcommand_has_help() {
        use clap::CommandFactory;
        fn walk(command: &clap::Command, path: &str, missing: &mut Vec<String>) {
            for arg in command.get_arguments() {
                if !arg.is_hide_set() && arg.get_help().is_none() {
                    missing.push(format!("{path} <{}>", arg.get_id()));
                }
            }
            for sub in command.get_subcommands() {
                // The generated `help` subtree repeats every subcommand.
                if sub.is_hide_set() || sub.get_name() == "help" {
                    continue;
                }
                let path = format!("{path} {}", sub.get_name());
                if sub.get_about().is_none() {
                    missing.push(path.clone());
                }
                walk(sub, &path, missing);
            }
        }
        let mut command = Cli::command();
        command.build();
        let mut missing = Vec::new();
        walk(&command, "wt", &mut missing);
        // Agents are told to read `--help` before guessing a flag.
        assert!(
            missing.is_empty(),
            "no --help text for:\n{}",
            missing.join("\n")
        );
    }

    #[test]
    fn version_and_help_parse_without_repository_configuration() {
        for args in [vec!["wt"], vec!["wt", "status"], vec!["wt", "merge", "one"]] {
            assert!(Cli::try_parse_from(args).is_ok());
        }
        for args in [
            vec!["wt", "-v"],
            vec!["wt", "--version"],
            vec!["wt", "--help"],
            vec!["wt", "status", "--help"],
        ] {
            let error = Cli::try_parse_from(args)
                .err()
                .expect("help/version exit before execution");
            assert!(matches!(
                error.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ));
            if error.kind() == clap::error::ErrorKind::DisplayVersion {
                assert_eq!(
                    error.to_string().trim(),
                    format!("wt {}", wt_app_core::build_info::native_version())
                );
            }
        }
        // The repository is named before the command; after it, --repo is
        // the command's own, as gh's is behind the guard.
        let named = Cli::try_parse_from(["wt", "--repo", "relay", "ls"]).unwrap();
        assert_eq!(named.repo.as_deref(), Some("relay"));
        let guard =
            Cli::try_parse_from(["wt", "_gh-guard", "--repo", "o/r", "pr", "create"]).unwrap();
        assert_eq!(guard.repo, None);
        assert!(matches!(
            guard.command,
            Some(Command::GhGuard { args }) if args == ["--repo", "o/r", "pr", "create"]
        ));
        assert_eq!(
            Cli::try_parse_from(["wt", "invalid-command"])
                .err()
                .unwrap()
                .exit_code(),
            2
        );
    }
}

#[derive(Subcommand)]
enum Command {
    /// Run or manage this repository's wt service, the engine boards connect to.
    #[command(
        after_help = "The service is the engine in a process of its own. Boards use it unless run with WT_SERVICE=off."
    )]
    Service(commands::service::ServiceArgs),
    /// Execute one acknowledged, durable action job.
    #[command(name = "_action-worker", hide = true)]
    ActionWorker(commands::_action_worker::ActionWorkerArgs),
    #[command(name = "_restack-worker", hide = true)]
    RestackWorker(commands::_restack_worker::RestackWorkerArgs),
    /// Manage the optional GitHub webhook daemon.
    Events(commands::events::EventsArgs),
    /// Inspect or change the task attached to a worktree.
    Issue(wt_ops::commands::issue::IssueArgs),
    /// Diagnose repository and coding-agent session health.
    #[command(after_help = "Exit 1 when any check is an error.")]
    Doctor(commands::doctor::DoctorArgs),
    /// Show a compact fleet report, for every worktree or the ones named.
    #[command(after_help = "Reading --json:
  kind: branch on it (live, merged, removed); only live rows have work, session and pr.
  work is nested here (.work.by) and flat on wt status --all --json (.by); read
    work.blocked_on, verify_after_merge and verify_in in snake_case.
  null means unknown, never idle, none or zero. pr null with pr_note set: GitHub could not be asked.
  session.busy is false only when the turn ended with nothing pending; state is working,
    awaiting-user, pending, finished, errored, starting, unknown, exited or compacting. A busy or
    pending session still takes wt agent send.
  unresolved_threads counts every open thread, unresolved_human_threads leaves out bots, and
    review_bot.stale means the bot has not reviewed the current head, so its clean is not a pass.
  merge_queue (top level) and pr.auto_merge are the two ways a merge is armed; neither means not armed.
  merge_state and mergeable read \"computing\" while GitHub works it out: run again, do not poll.
  owes and owed_phase are what the row still owes, as wt owed --json prints them.")]
    Fleet(commands::fleet::FleetArgs),
    /// Inspect wt process resource usage and machine load.
    Perf(wt_ops::commands::perf::PerfArgs),
    /// Manage a worktree's supervised development server.
    Dev(commands::dev::DevArgs),
    #[command(name = "_dev-supervise", hide = true)]
    DevSupervisor(commands::dev::DevSupervisorArgs),
    #[command(name = "_dev-giveup", hide = true)]
    DevGiveup(commands::_dev_giveup::DevGiveupArgs),
    #[command(name = "_claude-hook", hide = true)]
    ClaudeHook(commands::_claude_hook::ClaudeHookArgs),
    /// Install a verified native release without a source checkout.
    Install(commands::install::InstallArgs),
    /// Replay a stack onto updated parents without replaying squash-merged work.
    #[command(
        after_help = "Exit 0 restacked; 3 stopped on a merge conflict (resolve it in the worktree named, then run it again or use the restack skill); 1 another restack, create or removal holds a lock on the stack (wait, then run the same command again), or the restack was refused; 2 usage.

Examples:
  wt restack                       restack the current worktree's stack
  wt restack feature/auth-ui       restack the stack holding that branch
  wt restack auth-ui               the same, by the worktree's slug or ID
  wt restack prune-backups --days 14"
    )]
    Restack(commands::restack::RestackArgs),
    /// Asked by wt's gh shim before `gh pr create`; ARGS are gh's own.
    #[command(name = "_gh-guard", hide = true)]
    GhGuard {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Asked by wt's git shim before a command that can discard or replace
    /// files in a checkout; ARGS are git's own.
    #[command(name = "_git-guard", hide = true)]
    GitGuard {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Install or inspect checked native releases.
    #[command(
        after_help = "Agent sessions keep the wt that started them until they are restarted. If GitHub answers with HTTP status 403, this network has spent its anonymous requests: set WT_UPDATE_GITHUB_TOKEN."
    )]
    Update(commands::update::UpdateArgs),
    /// Activate a previously installed native version.
    #[command(
        after_help = "Repository state is not rolled back: what a newer wt migrated or wrote stays as it is."
    )]
    Rollback(commands::rollback::RollbackArgs),
    /// Inspect and synchronize bundled coding-agent skills and instructions.
    Skills(commands::skills::SkillsArgs),
    /// Inspect, start and message coding-agent sessions.
    Agent(wt_ops::commands::agent::AgentArgs),
    /// Claude compatibility commands and diagnostics.
    Claude(commands::claude::ClaudeArgs),
    /// Attach the manager session (no subcommand), message it, or report to the boards.
    Manager(wt_ops::commands::manager::ManagerArgs),
    /// Set, release or check a short-lived maintenance hold on a resource.
    Hold(wt_ops::commands::hold::HoldArgs),
    /// Show whether automations are running and what is queued.
    Automations(commands::automations::AutomationsArgs),
    /// List the scheduled routines, and run, pause or resume one.
    Routines(commands::routines::RoutinesArgs),
    /// Show whether the manager's page for your phone is on; sign phones in and out.
    Web(commands::web::WebArgs),
    /// Initialize repository configuration without an existing wt installation.
    Init(commands::init::InitArgs),
    /// List your open pull requests that no worktree row tracks.
    Orphans(commands::orphans::OrphansArgs),
    /// Execute an acknowledged, durable background removal job.
    #[command(name = "_destroy", hide = true)]
    Destroy(wt_ops::commands::_destroy::DestroyWorkerArgs),
    /// Install a new worktree's dependencies as the body of its install action.
    #[command(name = "_install-dependencies", hide = true)]
    InstallDependencies(wt_ops::commands::new::InstallWorkerArgs),
    /// Run the ref maintenance a creation left for after its checkout.
    #[command(name = "_maintain-origin", hide = true)]
    MaintainOrigin,
    /// Delete removed checkouts no removal is going to delete.
    #[command(name = "_delete-removed-checkouts", hide = true)]
    DeleteRemovedCheckouts,
    /// Create a worktree from an issue, branch or slug.
    #[command(after_help = "Examples:
  wt new ENG-123 fix login redirect     new branch for tracker issue ENG-123
  wt new feature/auth-ui                check out an existing branch
  wt new ENG-124 --base feature/auth-ui --brief prompt.txt --start")]
    New(commands::new::NewCommandArgs),
    /// Keep a worktree whose PR landed and start its next PR on a fresh branch.
    #[command(after_help = "Examples:
  wt next --title \"Retry declined cards once\"
  wt next --issue ENG-124

Only for new work: it deletes the landed branch and moves the row out of Landed.
To read what was deployed for a check, use git show origin/<branch>:<path>.")]
    Next(commands::next::NextArgs),
    /// Remove a worktree after checking for work that would be lost.
    #[command(name = "rm", alias = "remove")]
    Remove(wt_ops::commands::remove::RemoveArgs),
    /// Remove worktrees whose work has landed.
    #[command(name = "clean", alias = "cleanup")]
    Cleanup(commands::cleanup::CleanupArgs),
    /// List worktrees and retained removal records.
    #[command(
        name = "ls",
        alias = "list",
        after_help = "Reading --json:
  kind: live, merged or removed; filter on the value, not on whether the field is there.
  unpushed, pushed and ahead_of_base are null when Git could not answer: null is not 0.
  verification_owed false with work_state null on a removed row means unknown, not clean.
  other_prs lists other branches the checkout was on; state unknown is never \"no PR\"."
    )]
    List(commands::list::ListArgs),
    /// Show or assert a worktree's work status.
    #[command(
        after_help = "Bare `wt status` shows the status and, inside a worktree, ends with its next step; naming a state asserts it: todo, working, review, needs-testing, needs-human, ready, verified, dropped. `ready` needs `--risk` (and `-m` above low risk); `needs-human`, `verified` and `dropped` need `-m`. The worktree's own agent writes `ready` notes with REVERT: and IF WRONG:, and `needs-human` notes with ASK:, RECOMMEND: and WHY:. Each assertion prints the expected next step.

Examples:
  wt status working
  wt status ready --risk low -m \"Checkout retries a declined card once REVERT: safe IF WRONG: shoppers see a second decline\"
  wt status needs-human -m \"ASK: may I use the vault's staging API key? RECOMMEND: yes, read-only WHY: no other key reaches staging\"
  wt status ready --risk low -m \"Drops the legacy column REVERT: no: the data is gone IF WRONG: old app builds fail to load profiles\" --blocked-on \"needs #3806 live\" --until pr:3806:production
  wt status B4 --json"
    )]
    Status(commands::status::StatusArgs),
    /// Wake this worktree's session once conditions hold.
    ///
    /// The session gets a prompt saying what held, with your note. Use it
    /// instead of sleeping or polling, for what outlives this session: a
    /// deploy, a release, a time hours away, another worktree's merge.
    #[command(after_help = "Examples:
  wt wake pr:3806:production -m \"run the smoke test\"
  wt wake 5pm -m \"check the nightly job\"
  wt wake release:production+24h -m \"compare error rates with last week\"")]
    Wake(commands::watch::WakeArgs),
    /// Block until conditions hold, then say which.
    ///
    /// For what resolves while you are still working: CI, a review bot's
    /// pass, the merge queue. Nothing is stored and it works with the TUI
    /// closed. A wait that outlives the session is `wt wake`.
    ///
    /// Exit 0 held; 124 timed out (run it again); 1 a condition can no longer
    /// hold, or wt could not tell; 2 a condition it cannot read, or one that
    /// cannot hold within the timeout; 130 interrupted.
    #[command(after_help = "Examples:
  wt wait --any settled reviewed evicted merged closed --timeout 9m
  wt wait green+5m
  wt wait 10m")]
    Wait(commands::wait::WaitArgs),
    /// List, cancel or check watches: what worktrees are waiting for.
    Watch(commands::watch::WatchArgs),
    /// Show what a worktree still owes: its merge gate, the checks owed
    /// once deployed, and the steps it comes back for.
    ///
    /// One list per worktree; `--all` groups the fleet's by what each item
    /// waits for: due, staging, production, a time, other work.
    #[command(after_help = "Examples:
  wt owed
  wt owed --all
  wt owed --slug B4 --json")]
    Owed(commands::owed::OwedArgs),
    /// Close something the worktree owes, with the evidence for it.
    ///
    /// A wake delivered after the worktree's work landed stays owed until
    /// it is closed with what you did and saw. A check is closed by its
    /// stage. Either can be put off instead with `--again`.
    #[command(after_help = "Examples:
  wt done -m \"ran the smoke test on production: 12/12 passed\"
  wt done staging -m \"signed in as a guest on staging; the join link works\"
  wt done <id> --again \"tomorrow 09:00\"")]
    Done(commands::owed::DoneArgs),
    /// Show, set or clear a recorded fork base.
    Base(commands::base::BaseArgs),
    /// Organize worktrees into named sections.
    Section(wt_ops::commands::section::SectionArgs),
    /// Record dependencies and conflicts that expire when branches move.
    #[command(after_help = "Examples:
  wt edge auth-token before auth-ui --blocks -m \"auth-ui reads the token column\"
  wt edge B4 conflicts NH -m \"both rewrite the schema\"
  wt edge                          list edges, and the worktrees that will conflict
  wt edge rm B4 NH")]
    Edge(commands::edge::EdgeArgs),
    /// Follow a link for a session: what happens there (a new reply in a
    /// chat thread, say) arrives in the session as a message, until the
    /// link has been quiet for the rule's `quiet_days`. A rule with an
    /// `[automations.follow]` table says which links can be followed. A
    /// link a person pastes into a worktree's or the manager's Claude Code
    /// session is followed without this command. A link to a place (a chat
    /// channel) and to nothing in it follows everything there, and only
    /// this command starts that: use it for a temporary watch instead of a
    /// new rule, which needs a service restart.
    #[command(after_help = "Examples:
  wt follow https://chat.example.com/chats?channel=c1&thread=t1
  wt follow                        what this session follows
  wt follow --all                  what every session follows
  wt follow --rm <link>            stop following it
  wt follow --rm                   stop following everything
  wt follow --manager <link>       the manager follows it
  wt follow https://chat.example.com/chats?channel=c1 --note \"cover QA until Sam is back; ask before filing\"
                                   everything in the channel, with why")]
    Follow(commands::follow::FollowArgs),
    /// Show or record the worktree's change guide (`[guides] enabled`).
    Guide(commands::guide::GuideArgs),
    /// Record that this worktree's agent holds the merge of its branch
    /// until it lands.
    ///
    /// The board draws a baby carriage as the row's status marker meanwhile. It ends by
    /// itself when the pull request merges or closes, the branch lands,
    /// `wt next` moves the worktree on, or the work is dropped. It is not a
    /// status and leaves the status alone. Refused in the manager session.
    #[command(after_help = "Examples:
  wt babysit
  wt babysit --stop                 hand the merge back to the person")]
    Babysit(commands::babysit::BabysitArgs),
    /// Show a worktree's recorded history: statuses, PR, checks, reviews,
    /// messages and automation fires, newest first.
    History(commands::history::HistoryArgs),
    /// Add a one-line note to a worktree's history.
    ///
    /// With `--problem` it reports a problem with the tools instead. With
    /// `--claude-hook` it reads a Claude Code hook event on stdin and records
    /// a skill or slash command that `[history] skills` lists.
    #[command(after_help = "Examples:
  wt mark \"handed to QA\"
  wt mark --problem \"wt fleet hung for 2m on a GitHub read\"")]
    Mark(commands::mark::MarkArgs),
    /// Show or set the worktree's title.
    ///
    /// Titles rank user > agent > issue > fallback; a lower source never
    /// replaces a higher one. An agent may replace any title but a person's,
    /// as often as the outcome changes; a person's rename is final.
    #[command(after_help = "Example:
  wt title \"Checkout retries a declined card once\"")]
    Title(commands::title::TitleArgs),
    /// Arm merge-when-ready or cancel the PR's actual merge state.
    ///
    /// Chooses the merge queue or classic auto-merge from the PR's base
    /// branch, so pending checks are fine. Armed is not landed: a queue can
    /// evict the PR and GitHub can drop auto-merge, so watch until the PR is
    /// merged, and re-arm only after fixing what disarmed it.
    ///
    /// Exit 0 armed (or cancelled); 75 a required check has not reported
    /// yet (wait and run it again); 2 usage; 1 anything else.
    #[command(after_help = "Examples:
  wt merge
  wt merge B4 --cancel")]
    Merge(commands::merge::MergeArgs),
    /// Open a worktree in the configured editor.
    Open(commands::open::OpenArgs),
    /// Show the latest retained destroy log, following it on a terminal.
    Logs(wt_ops::commands::logs::LogsArgs),
    /// Print the running native version.
    Version,
    /// Print the worker protocol, the rules for an agent in a wt worktree,
    /// as wt gives it to each worktree session it starts.
    Protocol,
    /// Inspect the native inventory source during conversion.
    #[command(name = "_inventory", hide = true)]
    Inventory,
}

/// The longest a Claude Code hook command runs once it has read its input.
/// Well inside the timeout wt gives its hooks (`wt_harness::claude_hooks`)
/// and the one documented for `wt mark --claude-hook`.
const HOOK_DEADLINE: Duration = Duration::from_secs(3);

/// Ends this Claude Code hook command [`HOOK_DEADLINE`] from now, exiting 0
/// so it says nothing, whatever it has not finished (a record, a hint);
/// SQLite's commit is atomic, so a write cut short is a write not made.
/// Call it only once the hook's input is read: Claude Code refuses the tool
/// call when a hook exits before Claude Code, stalled on its own work, has
/// written that input.
pub(crate) fn end_hook_after_deadline() {
    std::thread::spawn(|| {
        std::thread::sleep(HOOK_DEADLINE);
        std::process::exit(0);
    });
}

/// Run wt as the binary `info` describes, exiting the process when done.
pub fn main(info: BuildInfo) {
    wt_app_core::build_info::install(info);
    wt_github::set_user_agent_version(info.version);
    // wt runs inside the Claude sessions it starts, which carry BUN_INSPECT
    // for their own inspector socket. Every Bun program wt would run (hooks,
    // dev-server commands, actions) would otherwise try to bind that socket
    // and fail to start. wt sets it explicitly for each Claude it creates.
    // SAFETY: no other thread exists yet.
    unsafe { std::env::remove_var("BUN_INSPECT") };
    let cli = Cli::parse();
    if cli.boot_probe {
        println!(
            "wt-build-id:{}:{}",
            wt_app_core::build_info::build_id(),
            wt_app_core::build_info::target()
        );
        return;
    }
    stale_build::warn(
        &std::env::args_os().collect::<Vec<_>>(),
        wt_app_core::build_info::version(),
        wt_app_core::build_info::build_id(),
    );
    // Recovery and informational commands never load repository configuration.
    if matches!(cli.command, Some(Command::Version)) {
        println!("wt {}", wt_app_core::build_info::native_version());
        return;
    }
    if matches!(cli.command, Some(Command::Protocol)) {
        print!("{}", wt_harness::protocol::WORKER_PROTOCOL);
        return;
    }
    let hook = matches!(&cli.command, Some(Command::Mark(args)) if args.claude_hook);
    let guard = matches!(
        &cli.command,
        Some(Command::GhGuard { .. } | Command::GitGuard { .. })
    );
    match run(cli) {
        // A harness shows a hook's output to the model or the person on
        // every prompt, so a hook that cannot record says nothing.
        _ if hook => std::process::exit(0),
        // The person ran gh or git, not wt: in a repository wt does not
        // manage, or wherever else wt cannot answer, it runs with nothing
        // said.
        Err(_) if guard => std::process::exit(0),
        Ok(code) => {
            // A service that restarts in place runs its successor here,
            // once its socket, database and runtime are released; it hands
            // over its lock.
            if let Some(successor) = commands::service::take_successor() {
                let error = successor.exec();
                eprintln!("wt service: could not restart in place: {error}");
                std::process::exit(1);
            }
            std::process::exit(code)
        }
        Err(error) => {
            eprintln!("wt: {}", error_chain(&error));
            std::process::exit(1);
        }
    }
}

/// `{:#}` with each cause once. Many wt errors already embed their source in
/// their own message, so the plain chain would print it twice.
fn error_chain(error: &anyhow::Error) -> String {
    let mut text = String::new();
    for cause in error.chain() {
        let cause = cause.to_string();
        if !text.ends_with(&cause) {
            if !text.is_empty() {
                text.push_str(": ");
            }
            text.push_str(&cause);
        }
    }
    text
}

/// Snapshot the startup environment, then drop the launcher's boot token
/// from this process. The token acknowledges this one launch. A worker or
/// tmux server that inherited it would present it against a later install
/// state and be refused at startup.
///
/// # Safety
/// No other thread may exist: the process environment is not synchronized.
unsafe fn startup_options() -> LoadOptions {
    let mut options = LoadOptions::default();
    unsafe { std::env::remove_var(wt_launcher::BOOT_ATTEMPT_TOKEN_ENV) };
    // SAFETY: the caller guarantees a single thread.
    unsafe { commands::service::take_inherited_lock(&mut options.env) };
    // The row a relaunched board had selected is for this board alone, not
    // for the service, sessions or commands it starts.
    if let Some(row) = options.env.remove(commands::service::SELECT_ENV) {
        unsafe { std::env::remove_var(commands::service::SELECT_ENV) };
        let _ = BOARD_SELECT.set(row);
    }
    options
}

/// The row a board relaunched onto a new build selects once it is visible.
static BOARD_SELECT: std::sync::OnceLock<String> = std::sync::OnceLock::new();

fn board_select() -> Option<String> {
    BOARD_SELECT.get().cloned()
}

fn run(mut cli: Cli) -> Result<i32> {
    if let Some(Command::Service(commands::service::ServiceArgs {
        command: commands::service::ServiceCommand::Run { manager: Some(_) },
    })) = &cli.command
    {
        // SAFETY: the worker runtime below starts the first other thread.
        unsafe { commands::service_env::adopt_login_environment() };
    }
    // SAFETY: the worker runtime below starts the first other thread.
    let mut options = unsafe { startup_options() };
    if let Some(repo) = &cli.repo {
        options.env.insert(wt_config::REPO_ENV.into(), repo.clone());
        // SAFETY: as above. Commands this process starts inherit the choice.
        unsafe { std::env::set_var(wt_config::REPO_ENV, repo) };
    }
    let boot = if matches!(
        cli.command,
        Some(Command::Install(_) | Command::Update(_) | Command::Rollback(_))
    ) {
        None
    } else {
        wt_app_core::bootstrap::BootAttempt::from_options(&options)?
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(4)
        .thread_name("wt-worker")
        .enable_all()
        .build();
    let runtime = match runtime {
        Ok(runtime) => runtime,
        Err(error) => {
            if let Some(boot) = boot
                && let Err(recovery) = boot.failed_sync(error.to_string())
            {
                eprintln!("wt: boot recovery: {recovery:#}");
            }
            return Err(error).context("create worker runtime");
        }
    };
    let result = runtime.block_on(async move {
        let scope = Arc::new(TaskScope::new());
        let mut scope_drained = false;
        let token = scope.token();
        if let Err(error) = signals::start(&scope, token.clone()) {
            if let Some(boot) = boot
                && let Err(recovery) = boot.failed(error.to_string()).await
            {
                eprintln!("wt: boot recovery: {recovery:#}");
            }
            return Err(error);
        }
        let result = async {
            // Config and logging belong to one repository. Their failures do
            // not reject the global installation for every other repository.
            if let Some(boot) = boot {
                boot.confirm().await?;
            }
            match &cli.command {
                Some(Command::ClaudeHook(args)) => {
                    return commands::_claude_hook::run(args).await;
                }
                Some(Command::Install(args)) => {
                    return commands::install::run(&options, args, &token).await;
                }
                Some(Command::Update(args)) => {
                    return commands::update::run(&options, args, &token).await;
                }
                Some(Command::Rollback(args)) => {
                    return commands::rollback::run(&options, args).await;
                }
                // Run by a freshly installed build: services of any build
                // are its business, the database is not (an older service
                // may hold it), and outside a repository it still runs.
                Some(Command::Service(commands::service::ServiceArgs {
                    command: commands::service::ServiceCommand::Reconcile,
                })) => {
                    return commands::service::reconcile(&options).await;
                }
                _ => {}
            }
            if let Some(Command::Init(args)) = &cli.command {
                return commands::init::run(&options, args, &token).await;
            }
            let board = cli.command.is_none();
            let mut options = options;
            // A board nobody aimed at one repository shows them all.
            let every_repository = board
                && options
                    .env
                    .get(wt_config::REPO_ENV)
                    .is_none_or(|name| name.trim().is_empty());
            let config_options = options.clone();
            let config = Arc::new(
                tokio::task::spawn_blocking(move || {
                    let config = Config::load(&config_options)?;
                    // A board opens on the primary repository wherever it
                    // is started, unless a repository was named.
                    match config.primary_repo() {
                        Some(primary)
                            if board
                                && !config.is_primary()
                                && config_options
                                    .env
                                    .get(wt_config::REPO_ENV)
                                    .is_none_or(|name| name.trim().is_empty()) =>
                        {
                            let mut options = config_options.clone();
                            options
                                .env
                                .insert(wt_config::REPO_ENV.into(), primary.name.clone());
                            Config::load(&options)
                        }
                        _ => Ok(config),
                    }
                })
                .await??,
            );
            // A name inherited from a session may be one the repository had
            // before it was renamed, which the load resolves by directory.
            // A name given here must be one that is listed.
            if let (Some(asked), Some(loaded)) = (&cli.repo, &config.repo_name)
                && asked != loaded
            {
                anyhow::bail!(
                    "--repo names \"{asked}\", which [repos] does not list ({})",
                    config
                        .repos
                        .iter()
                        .map(|repo| repo.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
            // Everything this process starts is for the repository it loaded.
            if let Some(name) = &config.repo_name {
                options.env.insert(wt_config::REPO_ENV.into(), name.clone());
            }
            let _logging = wt_app_core::logging::initialize(&config.paths.app_log_dir)?;
            if cli.command.is_none() {
                wt_ops::updates::startup_check(&options, &config, &token).await?;
            }
            // The hook runs on every prompt: one that has nothing to record
            // ends before the database and the worktree inventory are opened.
            if let Some(Command::Mark(args)) = &mut cli.command
                && args.claude_hook
            {
                args.hook_use = commands::mark::read_hook(&config.history);
                if args.hook_use.is_none() {
                    return Ok(0);
                }
            }
            run_application(
                cli,
                options,
                config,
                every_repository,
                &scope,
                token,
                &mut scope_drained,
            )
            .await
        }
        .await;
        let shutdown = if scope_drained {
            Ok(())
        } else {
            scope.shutdown(Duration::from_secs(5)).await
        };
        // Preserve the actual command failure while reporting failed cleanup.
        if let Err(error) = &shutdown {
            tracing::error!(%error, "application shutdown failed");
        }
        let code = result?;
        shutdown?;
        Ok(code)
    });
    // Accepted commands, automation dispatches and database writes have their
    // own explicit drains above. Runtime destruction must not add an unbounded
    // wait for a cancelled read's non-interruptible blocking worker.
    runtime.shutdown_timeout(Duration::from_secs(1));
    result
}

/// The one subprocess budget of this process, and its share of the limits
/// every wt process using this lock directory keeps together: heavy
/// commands and whole-fleet reads. Each agent's wt command is a process with a
/// budget of its own, so only limits held across processes bound their sum.
async fn process_budget(config: &Config) -> ProcessRunner {
    wt_ops::lifecycle_ops::register_worker_executable();
    let mut processes = ProcessRunner::with_budget(ProcessBudget::application());
    let cores = std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get);
    if let Some(slots) = machine_slots(config, "process-heavy", (cores / 3).clamp(2, 4)).await {
        processes = processes.with_heavy_slots(slots);
    }
    if let Some(slots) = machine_slots(config, "fleet-scan", (cores / 4).clamp(1, 4)).await {
        processes = processes.with_fleet_scan_slots(slots);
    }
    processes
}

async fn machine_slots(config: &Config, name: &'static str, count: usize) -> Option<MachineSlots> {
    let count = std::num::NonZeroUsize::new(count)?;
    MachineSlots::open(&config.paths.lock_dir, name, count)
        .await
        .inspect_err(|error| {
            // The limit sheds load and guards no data: run without it.
            tracing::warn!(%error, limit = name, "machine-wide process limit unavailable");
        })
        .ok()
}

async fn run_application(
    cli: Cli,
    options: LoadOptions,
    config: Arc<Config>,
    every_repository: bool,
    scope: &Arc<TaskScope>,
    token: tokio_util::sync::CancellationToken,
    scope_drained: &mut bool,
) -> Result<i32> {
    let mut _fallback_lock = None;
    let mut skills_checked = false;
    if cli.command.is_none() && config.service.enabled {
        let processes = ProcessRunner::with_budget(ProcessBudget::application());
        wt_app_core::skills::startup_check_for(&config, &options.home, &processes, &token).await?;
        skills_checked = true;
        match commands::service::start_board(&options, &config, scope).await? {
            commands::service::BoardStart::Connected(connected) => {
                let connected = if every_repository {
                    join_repositories(connected, &options, &config, scope).await
                } else {
                    connected
                };
                return run_service_board(connected, options, config, scope, token, scope_drained)
                    .await;
            }
            commands::service::BoardStart::Exit(code) => return Ok(code),
            commands::service::BoardStart::InProcess(lock) => _fallback_lock = lock,
        }
    }
    if let Some(Command::Service(args)) = &cli.command {
        return match &args.command {
            commands::service::ServiceCommand::Run { manager } => {
                commands::service::run(
                    options,
                    config,
                    manager.map_or(
                        wt_app_core::terminal_protocol::ServiceManager::None,
                        Into::into,
                    ),
                    scope,
                    token,
                    scope_drained,
                )
                .await
            }
            other => commands::service::command(&options, &config, other).await,
        };
    }
    if matches!(cli.command, Some(Command::Inventory)) {
        let processes = process_budget(&config).await;
        let repository = repository(&config, processes);
        let rows = repository.inventory_status(&token).await?;
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(0);
    }
    let context = open_context(&options, config, token.clone()).await?;
    if let Some(command) = &cli.command {
        let database = context.database.clone();
        let result = dispatch_command(&context, command).await;
        // A failed drain must not replace the command's own failure.
        let shutdown = database.shutdown().await;
        if let (Err(_), Err(error)) = (&result, &shutdown) {
            tracing::error!(%error, "state database shutdown failed");
        }
        let code = result?;
        shutdown?;
        return Ok(code);
    }
    if !skills_checked {
        wt_app_core::skills::startup_check(&context).await?;
    }
    if !context.config.service.enabled {
        let paths = commands::service::ServicePaths::of(&options, &context.config);
        if commands::service::lock_held(&paths).await {
            // Two engines for one repository each run the automations and
            // watches; say so where the person looks, without refusing.
            tracing::warn!(
                event_channel = "attention",
                "a wt service is running for this repository beside this in-process board; stop it with `wt service stop`, or open the board without WT_SERVICE=off to use it"
            );
        }
    }
    let engine = start_engine(scope, &context, &options);
    let board = wt_app_core::display_time::overlay(scope, engine.board.clone());
    let terminal = engine
        .controller
        .hub()
        .attach(wt_host::terminal_hub::AttachOptions::in_process())
        .context("the action controller stopped before the board attached")?;
    // A child cancellation token does not cancel its parent. The terminal
    // token handles Ctrl+C and explicit application shutdown owns the scope.
    let result = wt_host::terminal_palette::run(
        scope,
        board,
        terminal.actions,
        token,
        wt_host::terminal_palette::PaletteTarget::of(&context),
        wt_tui::BoardOptions {
            relaunch: None,
            select: board_select(),
        },
    )
    .await;
    let drained = drain_engine(
        engine.controller,
        scope,
        context.database.clone(),
        scope_drained,
    )
    .await;
    drained.actions?;
    drained.scope?;
    result.context("terminal")?;
    drained.database?;
    Ok(0)
}

fn repository(config: &Config, processes: ProcessRunner) -> Arc<GitRepository> {
    Arc::new(GitRepository::new(
        RepositoryConfig {
            main_clone: config.paths.main_clone.clone(),
            worktree_root: config.paths.worktree_root.clone(),
            trunk_branch: config.branch.base.clone(),
        },
        processes,
    ))
}

/// What every command, the in-process board and the service run with: the
/// process budget, the repository and the state database.
pub(crate) async fn open_context(
    options: &LoadOptions,
    config: Arc<Config>,
    token: tokio_util::sync::CancellationToken,
) -> Result<wt_app_core::context::AppContext> {
    let processes = process_budget(&config).await;
    let repository = repository(&config, processes.clone());
    let database = wt_app_core::database::Database::open(&config).await?;
    let caches = wt_app_core::query_cache::store(&config);
    let credentials = wt_app_core::credentials::Credentials::open(&config);
    Ok(wt_app_core::context::AppContext {
        config,
        home: options.home.clone(),
        cwd: options.cwd.clone(),
        database,
        repository,
        background_processes: processes.clone(),
        interactive_processes: processes.with_class(ProcessClass::Interactive),
        processes,
        cancellation: token,
        section_writes: Default::default(),
        caches,
        credentials,
    })
}

/// The engine a board shows: its sources, the controller and the work that
/// runs beside them. One composition for the in-process board and the
/// service, so the two cannot drift apart.
pub(crate) struct Engine {
    pub board: wt_runtime::SourceHandle<wt_tui::Board>,
    pub controller: wt_host::controller::Controller,
}

pub(crate) fn start_engine(
    scope: &TaskScope,
    context: &wt_app_core::context::AppContext,
    options: &LoadOptions,
) -> Engine {
    let install = wt_ops::updates::install_paths(options).ok();
    scope.spawn(wt_ops::maintenance::daily(
        context.clone(),
        install,
        scope.token(),
    ));
    scope.spawn(wt_ops::events::host_listener(
        context.clone(),
        scope.token(),
    ));
    let commands = tokio_util::sync::CancellationToken::new();
    let host = Arc::new(wt_host::host_service::HostService::start(
        scope,
        context.clone(),
        commands,
    ));
    let board = host.sources.board.clone();
    scope.spawn(wt_web::run(context.clone(), board.clone(), scope.token()));
    let controller = wt_host::controller::start(scope, context.clone(), host);
    Engine { board, controller }
}

/// How each step of an engine's drain ended.
pub(crate) struct Drained {
    pub actions: Result<()>,
    pub scope: Result<()>,
    pub database: Result<()>,
}

impl Drained {
    pub fn into_result(self) -> Result<()> {
        self.actions?;
        self.scope?;
        self.database
    }
}

/// Stop the engine in its one order: cancel the scope, let the controller
/// finish what it accepted, drain the scope's tasks, then checkpoint and
/// close the database.
pub(crate) async fn drain_engine(
    controller: wt_host::controller::Controller,
    scope: &TaskScope,
    database: wt_app_core::database::Database,
    scope_drained: &mut bool,
) -> Drained {
    scope.cancel();
    let actions = controller.shutdown().await;
    let shutdown = scope.shutdown(Duration::from_secs(5)).await;
    // Even a failed drain consumed its full grace period. The outer error path
    // must report it without waiting through that same grace period again.
    *scope_drained = true;
    // Short-lived commands come and go without ever emptying the log; the
    // long-lived process does it on the way out.
    if let Err(error) = database.call(|store| Ok(store.checkpoint()?)).await {
        tracing::debug!(%error, "state database checkpoint at shutdown failed");
    }
    let database = database.shutdown().await;
    if let Err(error) = &database {
        tracing::error!(%error, "state database shutdown failed");
    }
    Drained {
        actions,
        scope: shutdown.map_err(Into::into),
        database,
    }
}

/// Show the other listed repositories on the primary's board: connect to
/// each one's service, starting it when it does not run. One that cannot be
/// reached is named on the board with the reason.
async fn join_repositories(
    primary: wt_host::terminal_client::Connected,
    options: &LoadOptions,
    config: &Config,
    scope: &Arc<TaskScope>,
) -> wt_host::terminal_client::Connected {
    use wt_host::repo_boards::{Attempt, Peer};
    let Some(name) = config.repo_name.clone() else {
        return primary;
    };
    let starts = config.other_repos().map(|repo| {
        let mut options = options.clone();
        options
            .env
            .insert(wt_config::REPO_ENV.into(), repo.name.clone());
        options.cwd = repo.main_clone.clone();
        let name = repo.name.clone();
        let scope = scope.clone();
        // The configuration is read again at each try: the reason may be
        // a mistake in it that the person has since fixed.
        let start = move || -> Attempt {
            let (options, scope) = (options.clone(), scope.clone());
            Box::pin(async move {
                let load = options.clone();
                let config = tokio::task::spawn_blocking(move || Config::load(&load)).await??;
                if !config.service.enabled {
                    anyhow::bail!("its wt service is switched off");
                }
                commands::service::join_board(&options, &config, &scope).await
            })
        };
        async move { (name, start().await, start) }
    });
    let mut others = Vec::new();
    for (name, started, start) in futures_util::future::join_all(starts).await {
        others.push(match started {
            Ok(connected) => Peer::connected(name, connected),
            Err(error) => {
                let why = format!("{error:#}");
                tracing::warn!(repository = %name, error = %why, "a listed repository is not on the board yet");
                Peer::late(scope, name, why, start)
            }
        });
    }
    wt_host::repo_boards::join(
        scope,
        wt_host::repo_boards::Repository {
            name,
            connected: primary,
        },
        others,
    )
}

/// The board as a client of the wt service: no database, sources,
/// controller or maintenance in this process. It keeps what belongs to the
/// person's terminal: the skills prompt, local display times, the palette
/// probe and the sessions it runs.
async fn run_service_board(
    connected: wt_host::terminal_client::Connected,
    options: LoadOptions,
    config: Arc<Config>,
    scope: &TaskScope,
    token: tokio_util::sync::CancellationToken,
    scope_drained: &mut bool,
) -> Result<i32> {
    let processes = ProcessRunner::with_budget(ProcessBudget::application());
    let board = wt_app_core::display_time::overlay(scope, connected.board);
    // A development binary has no launcher and never relaunches.
    let relaunch = commands::service::launcher().map(|launcher| wt_tui::Relaunch {
        wanted: connected.relaunch.clone(),
        exec: Box::new(move |row: Option<&str>| commands::service::relaunch_board(&launcher, row)),
    });
    let result = wt_host::terminal_palette::run(
        scope,
        board,
        connected.actions,
        token,
        wt_host::terminal_palette::PaletteTarget::new(&config, options.home.clone(), processes),
        wt_tui::BoardOptions {
            relaunch,
            select: board_select(),
        },
    )
    .await;
    scope.cancel();
    let shutdown = scope.shutdown(Duration::from_secs(5)).await;
    *scope_drained = true;
    shutdown?;
    result.context("terminal")?;
    Ok(0)
}

async fn dispatch_command(
    context: &wt_app_core::context::AppContext,
    command: &Command,
) -> Result<i32> {
    match command {
        Command::ActionWorker(args) => commands::_action_worker::run(context, args).await,
        Command::RestackWorker(args) => commands::_restack_worker::run(context, args).await,
        Command::Events(args) => commands::events::run(context, args).await,
        Command::Issue(args) => wt_ops::commands::issue::run(context, args).await,
        Command::Doctor(args) => commands::doctor::run(context, args).await,
        Command::Fleet(args) => commands::fleet::run(context, args).await,
        Command::Perf(args) => wt_ops::commands::perf::run(context, args).await,
        Command::Dev(args) => commands::dev::run(context, args).await,
        Command::DevSupervisor(args) => commands::dev::run_supervisor_command(context, args).await,
        Command::Service(_) => unreachable!("the service composes the application itself"),
        Command::DevGiveup(args) => commands::_dev_giveup::run(context, args).await,
        Command::ClaudeHook(args) => commands::_claude_hook::run(args).await,
        Command::Skills(args) => commands::skills::run(context, args).await,
        Command::Agent(args) => wt_ops::commands::agent::run(context, args).await,
        Command::Claude(args) => commands::claude::run(context, args).await,
        Command::Manager(args) => wt_ops::commands::manager::run(context, args).await,
        Command::Hold(args) => wt_ops::commands::hold::run(context, args).await,
        Command::Automations(args) => commands::automations::run(context, args).await,
        Command::Routines(args) => commands::routines::run(context, args).await,
        Command::Web(args) => commands::web::run(context, args).await,
        Command::Destroy(args) => wt_ops::commands::_destroy::run_worker(context, args).await,
        Command::InstallDependencies(args) => {
            wt_ops::commands::new::run_install_worker(context, args).await
        }
        Command::MaintainOrigin => wt_ops::lifecycle_ops::run_maintenance_worker(context).await,
        Command::DeleteRemovedCheckouts => {
            wt_ops::lifecycle_ops::run_quarantine_worker(context).await
        }
        Command::New(args) => commands::new::run(context, args).await,
        Command::Next(args) => commands::next::run(context, args).await,
        Command::Orphans(args) => commands::orphans::run(context, args).await,
        Command::Remove(args) => wt_ops::commands::remove::run(context, args).await,
        Command::Cleanup(args) => commands::cleanup::run(context, args).await,
        Command::List(args) => commands::list::run(context, args).await,
        Command::Status(args) => commands::status::run(context, args).await,
        Command::Wake(args) => commands::watch::run_wake(context, args).await,
        Command::Wait(args) => commands::wait::run(context, args).await,
        Command::Watch(args) => commands::watch::run_watch(context, args).await,
        Command::Owed(args) => commands::owed::run_owed(context, args).await,
        Command::Done(args) => commands::owed::run_done(context, args).await,
        Command::Base(args) => commands::base::run(context, args).await,
        Command::Section(args) => commands::section::run(context, args).await,
        Command::Edge(args) => commands::edge::run(context, args).await,
        Command::Follow(args) => commands::follow::run(context, args).await,
        Command::Guide(args) => commands::guide::run(context, args).await,
        Command::Babysit(args) => commands::babysit::run(context, args).await,
        Command::History(args) => commands::history::run(context, args).await,
        Command::Mark(args) => commands::mark::run(context, args).await,
        Command::Title(args) => commands::title::run(context, args).await,
        Command::Merge(args) => commands::merge::run(context, args).await,
        Command::Open(args) => commands::open::run(context, args).await,
        Command::Logs(args) => wt_ops::commands::logs::run(context, args).await,
        Command::Restack(args) => commands::restack::run(context, args).await,
        Command::GhGuard { args } => commands::_gh_guard::run(context, args).await,
        Command::GitGuard { args } => commands::_git_guard::run(context, args).await,
        Command::Version => {
            println!("wt {}", wt_app_core::build_info::native_version());
            Ok(0)
        }
        Command::Protocol => {
            print!("{}", wt_harness::protocol::WORKER_PROTOCOL);
            Ok(0)
        }
        Command::Inventory => {
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &context
                        .repository
                        .inventory_status(&context.cancellation)
                        .await?
                )?
            );
            Ok(0)
        }
        Command::Install(args) => {
            commands::install::run(&LoadOptions::default(), args, &context.cancellation).await
        }
        Command::Init(args) => {
            commands::init::run(&LoadOptions::default(), args, &context.cancellation).await
        }
        Command::Update(args) => {
            commands::update::run(&LoadOptions::default(), args, &context.cancellation).await
        }
        Command::Rollback(args) => commands::rollback::run(&LoadOptions::default(), args).await,
    }
}

mod signals {
    use super::*;
    use tokio_util::sync::CancellationToken;

    pub fn start(scope: &TaskScope, application: CancellationToken) -> Result<()> {
        let shutdown = scope.token();
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            // Register synchronously before any command can spawn a child. A
            // separate scope token lets normal CLI completion stop this task.
            let mut interrupt = signal(SignalKind::interrupt())?;
            let mut terminate = signal(SignalKind::terminate())?;
            let mut hangup = signal(SignalKind::hangup())?;
            scope.spawn(async move {
                tokio::select! {
                    _ = shutdown.cancelled() => {},
                    _ = interrupt.recv() => application.cancel(),
                    _ = terminate.recv() => application.cancel(),
                    _ = hangup.recv() => application.cancel(),
                }
            });
        }
        #[cfg(not(unix))]
        scope.spawn(async move {
            tokio::select! {
                _ = shutdown.cancelled() => {},
                _ = tokio::signal::ctrl_c() => application.cancel(),
            }
        });
        Ok(())
    }
}
