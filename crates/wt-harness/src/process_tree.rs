//! What an agent's pane runs besides the agent: a command it started (in the
//! foreground or in the background, such as `wt wait`) is work in progress
//! even when the agent's own status says its turn is over.
//!
//! The default is that something runs. The agent has to be found in its
//! pane, by the pid its own status reports or else by its program, and a pane
//! is free of commands only when every process under the agent is on an
//! explicit allowlist: `caffeinate`, the harness's own helper programs,
//! Git's file watcher, and the MCP servers its configuration starts (matched
//! on the whole configured command line, so a subtree is allowed only when
//! its root is that server).
//! Programs are compared by name (`argv[0]`, or the script a `node`, `bun`,
//! `deno` or `python` launcher runs), never by a word found anywhere in the
//! arguments. Shells and sandbox wrappers are commands like any other, and a
//! command a shell replaced itself with is seen as itself. The one exception
//! is the shell Git's file watcher runs in ([`is_git_file_watcher`]).

use std::collections::{HashMap, HashSet};
use std::path::Path;

use tokio_util::sync::CancellationToken;
use wt_core::HarnessId;
use wt_platform::process::{CommandSpec, ProcessRunner};

/// One row of `ps`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessRow {
    pub pid: u32,
    pub ppid: u32,
    pub args: String,
}

/// What may run under an idle agent.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Allowlist {
    /// Program names (see [`program`]) of the harness's own helpers.
    pub programs: Vec<String>,
    /// The command lines of the MCP servers its configuration starts. A
    /// process whose command line is one of these is allowed with its whole
    /// subtree.
    pub servers: Vec<Vec<String>>,
}

impl Allowlist {
    /// The helpers every idle `harness` was seen to run, before its MCP
    /// servers are added: Claude Code keeps `caffeinate` alive; Codex may
    /// run its responses proxy. (Codex's npm launcher runs the native
    /// `codex`, which is the agent itself, not a helper.)
    pub fn builtin(harness: HarnessId) -> Self {
        let programs: &[&str] = match harness {
            HarnessId::Claude => &["caffeinate"],
            HarnessId::Codex => &["caffeinate", "codex-responses-api-proxy"],
            HarnessId::Pi | HarnessId::Opencode => &["caffeinate"],
        };
        Self {
            programs: programs.iter().map(|name| (*name).to_owned()).collect(),
            servers: Vec::new(),
        }
    }
}

/// What the pane of an agent whose turn is over is doing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PaneWork {
    /// Only the agent and its allowed helpers run.
    Idle,
    /// A command runs, named as a person would.
    Running(String),
    /// The pane or the agent could not be found: nothing is known.
    Unknown(String),
}

/// Every process on the machine, or `None` when `ps` cannot say.
pub async fn list_processes(
    runner: &ProcessRunner,
    cancel: &CancellationToken,
) -> Option<Vec<ProcessRow>> {
    // `-ww` keeps `args` whole when the output is not a terminal; a `ps`
    // that rejects it fails, and the session is kept.
    let mut ps = CommandSpec::new("ps").args([
        "-A", "-ww", "-o", "pid=", "-o", "ppid=", "-o", "stat=", "-o", "args=",
    ]);
    ps.timeout = std::time::Duration::from_secs(2);
    let output = runner.run(ps, cancel).await.ok()?;
    if !output.status.success() {
        return None;
    }
    Some(parse_processes(&output.stdout_text()))
}

pub fn parse_processes(listing: &str) -> Vec<ProcessRow> {
    listing
        .lines()
        .filter_map(|line| {
            let line = line.trim_start();
            let (pid, rest) = line.split_once(char::is_whitespace)?;
            let rest = rest.trim_start();
            let (ppid, rest) = rest.split_once(char::is_whitespace)?;
            let rest = rest.trim_start();
            let (stat, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            // A zombie has exited and only waits to be reaped: it runs nothing.
            if stat.starts_with('Z') || args.contains("<defunct>") {
                return None;
            }
            Some(ProcessRow {
                pid: pid.parse().ok()?,
                ppid: ppid.parse().ok()?,
                args: args.trim().to_owned(),
            })
        })
        .collect()
}

fn basename(word: &str) -> &str {
    word.rsplit('/')
        .next()
        .unwrap_or(word)
        .trim_start_matches('-')
}

fn is_launcher(name: &str) -> bool {
    matches!(name, "node" | "bun" | "deno")
        || name == "python"
        || name
            .strip_prefix("python")
            .is_some_and(|version| version.chars().all(|c| c.is_ascii_digit() || c == '.'))
}

/// The program a process is: its `argv[0]` name, or for a script launcher
/// the name of the script it runs, without its extension.
pub fn program(args: &str) -> String {
    let mut words = args.split_whitespace();
    let first = basename(words.next().unwrap_or_default());
    if is_launcher(first)
        && let Some(script) = words.find(|word| !word.starts_with('-'))
    {
        let script = basename(script);
        return script
            .split_once('.')
            .map_or(script, |(stem, _)| stem)
            .to_owned();
    }
    first.to_owned()
}

fn harness_program(harness: HarnessId) -> &'static str {
    match harness {
        HarnessId::Claude => "claude",
        HarnessId::Codex => "codex",
        HarnessId::Pi => "pi",
        HarnessId::Opencode => "opencode",
    }
}

fn is_shell_or_wrapper(row: &ProcessRow) -> bool {
    matches!(
        program(&row.args).as_str(),
        "sh" | "bash"
            | "zsh"
            | "fish"
            | "dash"
            | "ksh"
            | "sandbox-exec"
            | "codex-linux-sandbox"
            | "bwrap"
            | "env"
    )
}

/// Git's file watcher (`git … fsmonitor--daemon run`) or the shell it runs
/// under. Claude Code keeps one under the agent for as long as the session
/// lives, inside `sh -c '<stop it when stdin closes>' sh git … fsmonitor--daemon
/// run`, so the shell's command line ends the same way. It watches files
/// and does no work, and without this every such session reads as running a
/// command for ever. Matched on the subcommand where Git reads it, the last
/// words, never where it is found anywhere; the shell must also name `git`
/// in its command line, and what else a shell like that runs is judged on
/// its own.
fn is_git_file_watcher(row: &ProcessRow) -> bool {
    let mut last = row.args.split_whitespace().rev();
    if last.next() != Some("run") || last.next() != Some("fsmonitor--daemon") {
        return false;
    }
    program(&row.args) == "git"
        || (is_shell_or_wrapper(row)
            && row
                .args
                .split_whitespace()
                .any(|word| basename(word) == "git"))
}

/// Whether a process's command line is one of the configured servers.
fn is_server(row: &ProcessRow, servers: &[Vec<String>]) -> bool {
    let words = row.args.split_whitespace().collect::<Vec<_>>();
    servers.iter().any(|server| {
        let Some((command, args)) = server.split_first() else {
            return false;
        };
        let matches = |at: usize| {
            words
                .get(at)
                .is_some_and(|word| basename(word) == basename(command))
                && words.len() == at + 1 + args.len()
                && words[at + 1..]
                    .iter()
                    .zip(args)
                    .all(|(word, arg)| word == arg)
        };
        matches(0)
            || (words
                .first()
                .is_some_and(|word| is_launcher(basename(word)))
                && matches(1))
    })
}

/// `wt wait green --timeout 9m`: a process as a person would name it. A
/// long command line keeps both ends: what a command does is often its last
/// words (`git -c … -c … fetch origin`), which a cut at the end loses.
fn describe(row: &ProcessRow) -> String {
    const HEAD: usize = 34;
    const TAIL: usize = 25;
    let mut words = row.args.split_whitespace();
    let first = words.next().map(basename);
    let text = first.into_iter().chain(words).collect::<Vec<_>>().join(" ");
    let chars = text.chars().collect::<Vec<_>>();
    if chars.len() > HEAD + 1 + TAIL {
        let head = chars[..HEAD].iter().collect::<String>();
        let tail = chars[chars.len() - TAIL..].iter().collect::<String>();
        format!("{}…{}", head.trim_end(), tail.trim_start())
    } else {
        text
    }
}

/// What the panes `pane_pids` of a `harness` agent run besides the agent.
/// `agent_pid` is the pid the agent's own status reports, when it reports
/// one; it must be in a pane's tree. Without it, the topmost process in the
/// panes whose program is the harness's is the agent.
pub fn pane_work(
    processes: &[ProcessRow],
    pane_pids: &[u32],
    harness: HarnessId,
    agent_pid: Option<u32>,
    allow: &Allowlist,
) -> PaneWork {
    let by_pid: HashMap<u32, &ProcessRow> = processes.iter().map(|row| (row.pid, row)).collect();
    let mut children: HashMap<u32, Vec<&ProcessRow>> = HashMap::new();
    for row in processes {
        if row.pid != row.ppid {
            children.entry(row.ppid).or_default().push(row);
        }
    }
    // Breadth first, so a parent always comes before what it started.
    let subtree = |root: u32| {
        let mut found = Vec::new();
        let mut queue = std::collections::VecDeque::from([root]);
        while let Some(pid) = queue.pop_front() {
            for child in children.get(&pid).into_iter().flatten() {
                found.push(*child);
                queue.push_back(child.pid);
            }
        }
        found
    };
    let panes = pane_pids
        .iter()
        .filter_map(|pid| by_pid.get(pid).copied())
        .collect::<Vec<_>>();
    if panes.is_empty() {
        return PaneWork::Unknown("state unknown: its pane is not in the process list".into());
    }
    let in_panes = panes
        .iter()
        .flat_map(|pane| std::iter::once(*pane).chain(subtree(pane.pid)))
        .collect::<Vec<_>>();
    let agent = match agent_pid {
        Some(pid) => in_panes.iter().find(|row| row.pid == pid).copied(),
        None => in_panes
            .iter()
            .find(|row| program(&row.args) == harness_program(harness))
            .copied(),
    };
    let Some(mut agent) = agent else {
        return PaneWork::Unknown("state unknown: the agent is not in its pane".into());
    };
    // A script launcher (`node .../codex`) runs the native agent as its
    // child: that child is the agent, and the launcher wraps it. Any other
    // process with the harness's program under the agent is a command.
    if is_launcher(basename(
        agent.args.split_whitespace().next().unwrap_or_default(),
    )) && let Some(native) = children
        .get(&agent.pid)
        .into_iter()
        .flatten()
        .find(|child| {
            basename(child.args.split_whitespace().next().unwrap_or_default())
                == harness_program(harness)
        })
    {
        agent = native;
    }
    // What runs in the panes around the agent: the wrappers it runs under
    // (wt's terminal supervisor) and nothing else.
    let mut wrappers = HashSet::new();
    let mut at = agent.ppid;
    while let Some(row) = by_pid.get(&at) {
        if !in_panes.iter().any(|pane_row| pane_row.pid == row.pid) {
            break;
        }
        wrappers.insert(row.pid);
        at = row.ppid;
    }
    let under_agent = subtree(agent.pid);
    let ours = under_agent
        .iter()
        .map(|row| row.pid)
        .chain(wrappers.iter().copied())
        .chain([agent.pid])
        .collect::<HashSet<_>>();
    if let Some(beside) = in_panes.iter().find(|row| !ours.contains(&row.pid)) {
        return PaneWork::Running(describe(beside));
    }
    let mut allowed_subtrees = HashSet::new();
    for row in &under_agent {
        if allowed_subtrees.contains(&row.ppid) {
            allowed_subtrees.insert(row.pid);
            continue;
        }
        if is_server(row, &allow.servers) {
            allowed_subtrees.insert(row.pid);
            continue;
        }
        if allow
            .programs
            .iter()
            .any(|name| *name == program(&row.args))
            || is_git_file_watcher(row)
        {
            continue;
        }
        // Name the command itself, not the shell or sandbox around it.
        let named = if is_shell_or_wrapper(row) {
            subtree(row.pid)
                .into_iter()
                .find(|inner| !is_shell_or_wrapper(inner))
                .map_or_else(|| describe(row), describe)
        } else {
            describe(row)
        };
        return PaneWork::Running(named);
    }
    PaneWork::Idle
}

/// The stdio MCP servers Claude Code starts for `cwd`: the user's own
/// (`~/.claude.json` `mcpServers`), the project's entry there, and the
/// checkout's `.mcp.json`. Plugin-provided servers are not read, and run as
/// commands, which keeps the session.
pub fn claude_mcp_servers(home: &Path, cwd: &Path) -> Vec<Vec<String>> {
    let mut servers: Vec<Vec<String>> = Vec::new();
    let read = |path: &Path| {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
    };
    let mut add = |section: Option<&serde_json::Value>| {
        for server in section
            .and_then(serde_json::Value::as_object)
            .into_iter()
            .flat_map(|servers| servers.values())
        {
            let Some(command) = server.get("command").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let args = server
                .get("args")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned);
            let server: Vec<String> = std::iter::once(command.to_owned()).chain(args).collect();
            // A server listed in several places is one allowance.
            if !servers.contains(&server) {
                servers.push(server);
            }
        }
    };
    if let Some(user) = read(&home.join(".claude.json")) {
        add(user.get("mcpServers"));
        // The project may be recorded under the path as given or its
        // canonical form; on most Linux systems they are the same path.
        let mut keys = vec![cwd.to_string_lossy().into_owned()];
        if let Ok(canonical) = std::fs::canonicalize(cwd) {
            let canonical = canonical.to_string_lossy().into_owned();
            if !keys.contains(&canonical) {
                keys.push(canonical);
            }
        }
        for key in &keys {
            add(user
                .get("projects")
                .and_then(|projects| projects.get(key.as_str()))
                .and_then(|project| project.get("mcpServers")));
        }
    }
    if let Some(project) = read(&cwd.join(".mcp.json")) {
        add(project.get("mcpServers"));
    }
    servers
}

/// Whether the user's Codex `config.toml` trusts the project at `cwd`
/// (`[projects."<path>"] trust_level = "trusted"`), which is when Codex
/// reads the project's own `.codex/config.toml`.
pub fn codex_project_trusted(user_config: &Path, cwd: &Path) -> bool {
    let Some(document) = std::fs::read_to_string(user_config)
        .ok()
        .and_then(|text| text.parse::<toml_edit::DocumentMut>().ok())
    else {
        return false;
    };
    let canonical = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    [cwd.to_path_buf(), canonical].iter().any(|path| {
        document
            .get("projects")
            .and_then(|projects| projects.get(path.to_string_lossy().as_ref()))
            .and_then(|project| project.get("trust_level"))
            .and_then(|level| level.as_str())
            == Some("trusted")
    })
}

/// The MCP servers Codex starts: `[mcp_servers.<name>]` with `command` and
/// `args` in its `config.toml`.
pub fn codex_mcp_servers(config: &Path) -> Vec<Vec<String>> {
    let Some(document) = std::fs::read_to_string(config)
        .ok()
        .and_then(|text| text.parse::<toml_edit::DocumentMut>().ok())
    else {
        return Vec::new();
    };
    let Some(servers) = document
        .get("mcp_servers")
        .and_then(|item| item.as_table_like())
    else {
        return Vec::new();
    };
    servers
        .iter()
        .filter_map(|(_, server)| {
            let server = server.as_table_like()?;
            let command = server.get("command")?.as_str()?.to_owned();
            let args = server
                .get("args")
                .and_then(|args| args.as_array())
                .into_iter()
                .flat_map(|args| args.iter())
                .filter_map(|arg| arg.as_str().map(str::to_owned));
            Some(std::iter::once(command).chain(args).collect())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(listing: &[(u32, u32, &str)]) -> Vec<ProcessRow> {
        listing
            .iter()
            .map(|&(pid, ppid, args)| ProcessRow {
                pid,
                ppid,
                args: args.into(),
            })
            .collect()
    }

    fn github() -> Allowlist {
        let mut allow = Allowlist::builtin(HarnessId::Claude);
        allow.servers = vec![vec![
            "npx".into(),
            "-y".into(),
            "@modelcontextprotocol/server-github".into(),
        ]];
        allow
    }

    /// An idle Claude Code session as it runs here: wt's supervisor, the
    /// agent, `caffeinate` and a configured MCP server with its child.
    fn idle_claude() -> Vec<ProcessRow> {
        rows(&[
            (
                10,
                1,
                "/bin/sh -c tmux set-option -p @wt-terminal-supervisor $$; claude",
            ),
            (11, 10, "claude --name one --resume 0b5c"),
            (12, 11, "caffeinate -i -t 300"),
            (
                13,
                11,
                "node /opt/homebrew/bin/npx -y @modelcontextprotocol/server-github",
            ),
            (14, 13, "node /cache/server-github/dist/index.js"),
        ])
    }

    #[test]
    fn an_idle_agent_with_only_allowed_helpers_runs_nothing() {
        assert_eq!(
            pane_work(
                &idle_claude(),
                &[10],
                HarnessId::Claude,
                Some(11),
                &github()
            ),
            PaneWork::Idle
        );
        // The same, found by its program.
        assert_eq!(
            pane_work(&idle_claude(), &[10], HarnessId::Claude, None, &github()),
            PaneWork::Idle
        );
        // An MCP server nobody configured is a command.
        assert_eq!(
            pane_work(
                &idle_claude(),
                &[10],
                HarnessId::Claude,
                Some(11),
                &Allowlist::builtin(HarnessId::Claude)
            ),
            PaneWork::Running(
                "node /opt/homebrew/bin/npx -y @mod…extprotocol/server-github".into()
            )
        );
        let codex = rows(&[
            (20, 1, "node /opt/homebrew/bin/codex resume thread"),
            (21, 20, "/opt/homebrew/lib/codex/vendor/codex resume thread"),
            (22, 21, "codex-responses-api-proxy"),
        ]);
        // A `codex exec` the agent started (`bash -lc` exec'd it) is a
        // command, under the npm launcher and under a native install alike.
        for listing in [
            rows(&[
                (20, 1, "node /opt/homebrew/bin/codex resume thread"),
                (21, 20, "/opt/homebrew/lib/codex/vendor/codex resume thread"),
                (23, 21, "codex exec --full-auto review"),
            ]),
            rows(&[
                (21, 1, "codex resume thread"),
                (23, 21, "codex exec --full-auto review"),
            ]),
        ] {
            assert_eq!(
                pane_work(
                    &listing,
                    &[listing[0].pid],
                    HarnessId::Codex,
                    None,
                    &Allowlist::builtin(HarnessId::Codex)
                ),
                PaneWork::Running("codex exec --full-auto review".into())
            );
        }
        assert_eq!(
            pane_work(
                &codex,
                &[20],
                HarnessId::Codex,
                None,
                &Allowlist::builtin(HarnessId::Codex)
            ),
            PaneWork::Idle
        );
    }

    /// Claude Code 2.1.339 runs Git's file watcher under the agent for the
    /// whole session (the three processes below, as `ps` showed them): it is
    /// not a command, and what else such a shell runs still is.
    #[test]
    fn gits_file_watcher_under_the_agent_is_not_a_command() {
        const GIT: &str = "/opt/homebrew/bin/git -c protocol.ext.allow=never -c core.alternateRefsCommand=f() { git --git-dir=\"$1\" for-each-ref --format='%(objectname)'; }; f -c gc.auto=0 --literal-pathspecs -c core.fsmonitor= fsmonitor--daemon run";
        let shell = format!(
            "/bin/sh -c exec 3<&0; \"$@\" & watcher=$!; (read -r _ <&3; kill 0) & stopper=$!; wait $watcher; kill $stopper sh {GIT}"
        );
        let mut listing = idle_claude();
        listing.extend(rows(&[(20, 11, &shell), (21, 20, GIT), (22, 20, &shell)]));
        assert_eq!(
            pane_work(&listing, &[10], HarnessId::Claude, Some(11), &github()),
            PaneWork::Idle
        );
        // Something else under that shell is a command.
        let mut busy = listing.clone();
        busy.extend(rows(&[(23, 20, "sleep 600")]));
        assert_eq!(
            pane_work(&busy, &[10], HarnessId::Claude, Some(11), &github()),
            PaneWork::Running("sleep 600".into())
        );
        // A long Git command is named by its end as well as its start.
        let mut fetching = idle_claude();
        let fetch = GIT.replace("fsmonitor--daemon run", "fetch origin main");
        fetching.extend(rows(&[(20, 11, &fetch)]));
        assert_eq!(
            pane_work(&fetching, &[10], HarnessId::Claude, Some(11), &github()),
            PaneWork::Running(
                "git -c protocol.ext.allow=never -c…onitor= fetch origin main".into()
            )
        );
        // Another Git command is one, and so is a command that only names
        // the watcher.
        for (args, named) in [
            (
                "git -c gc.auto=0 fetch origin",
                "git -c gc.auto=0 fetch origin",
            ),
            (
                "zsh -c git fsmonitor--daemon run; pnpm test",
                "zsh -c git fsmonitor--daemon run; pnpm test",
            ),
            ("watch fsmonitor--daemon run", "watch fsmonitor--daemon run"),
        ] {
            let mut other = idle_claude();
            other.extend(rows(&[(20, 11, args)]));
            assert_eq!(
                pane_work(&other, &[10], HarnessId::Claude, Some(11), &github()),
                PaneWork::Running(named.into()),
                "{args}"
            );
        }
    }

    /// Without the pane or the agent in the listing nothing is known, and
    /// unknown keeps the session.
    #[test]
    fn an_agent_not_found_in_its_pane_is_unknown() {
        let unknown = |why: &str| PaneWork::Unknown(format!("state unknown: {why}"));
        let allow = Allowlist::builtin(HarnessId::Claude);
        let listing = idle_claude();
        assert_eq!(
            pane_work(&listing, &[], HarnessId::Claude, None, &allow),
            unknown("its pane is not in the process list")
        );
        assert_eq!(
            pane_work(&listing, &[99], HarnessId::Claude, None, &allow),
            unknown("its pane is not in the process list")
        );
        // The registry's pid is not in this pane.
        assert_eq!(
            pane_work(&listing, &[10], HarnessId::Claude, Some(77), &allow),
            unknown("the agent is not in its pane")
        );
        // Nothing in the pane is Claude Code by name.
        let other = rows(&[
            (10, 1, "/bin/sh -c supervisor"),
            (11, 10, "/x/versions/2.1.3"),
        ]);
        assert_eq!(
            pane_work(&other, &[10], HarnessId::Claude, None, &allow),
            unknown("the agent is not in its pane")
        );
    }

    /// Claude Code installed through npm runs as `node .../claude` under
    /// wt's supervisor, with a background `wt wait` under it.
    #[test]
    fn an_npm_claude_under_the_supervisor_with_a_wt_wait_is_running_it() {
        let listing = rows(&[
            (
                10,
                1,
                "/bin/sh -c tmux set-option -p @wt-terminal-supervisor $$; claude",
            ),
            (11, 10, "node /opt/homebrew/bin/claude --name one"),
            (12, 11, "caffeinate -i -t 300"),
            (
                13,
                11,
                "/bin/zsh -c source /Users/me/.claude/shell-snapshots/s.sh && eval 'wt wait green' && pwd -P >| /tmp/cwd",
            ),
            (14, 13, "/Users/me/.cache/wt/bin/wt wait green --timeout 9m"),
        ]);
        let allow = Allowlist::builtin(HarnessId::Claude);
        for agent in [Some(11), None] {
            assert_eq!(
                pane_work(&listing, &[10], HarnessId::Claude, agent, &allow),
                PaneWork::Running("wt wait green --timeout 9m".into()),
                "{agent:?}"
            );
        }
    }

    /// `bash -c "cmd"` execs a single command, so the command is the
    /// agent's own child. A word in its arguments makes it no helper.
    #[test]
    fn a_command_the_shell_replaced_itself_with_is_running() {
        let allow = Allowlist::builtin(HarnessId::Codex);
        for command in [
            "cargo test -p rmcp",
            "npx @modelcontextprotocol/inspector",
            "/usr/bin/sandbox-exec -p (allow file-write* /work/fix-mcp-config) -- /bin/zsh -lc wt wait",
            "codex-linux-sandbox --sandbox-policy x -- wt wait green",
        ] {
            let listing = rows(&[(20, 1, "codex resume thread"), (21, 20, command)]);
            assert!(
                matches!(
                    pane_work(&listing, &[20], HarnessId::Codex, None, &allow),
                    PaneWork::Running(_)
                ),
                "{command}"
            );
        }
        // Pi's own program is `pi`, not `node`: a node command is a command.
        let pi = rows(&[
            (30, 1, "node /usr/local/bin/pi --approve"),
            (
                31,
                30,
                "node /usr/local/lib/node_modules/npm/bin/npm-cli.js test",
            ),
        ]);
        assert_eq!(
            pane_work(
                &pi,
                &[30],
                HarnessId::Pi,
                None,
                &Allowlist::builtin(HarnessId::Pi)
            ),
            PaneWork::Running("node /usr/local/lib/node_modules/npm/bin/npm-cli.js test".into())
        );
    }

    #[test]
    fn a_process_beside_the_agent_in_its_pane_is_running() {
        let beside = rows(&[
            (10, 1, "/bin/sh -c supervisor"),
            (11, 10, "claude"),
            (12, 10, "tail -f log"),
        ]);
        assert_eq!(
            pane_work(
                &beside,
                &[10],
                HarnessId::Claude,
                Some(11),
                &Allowlist::default()
            ),
            PaneWork::Running("tail -f log".into())
        );
    }

    #[test]
    fn programs_are_names_not_words_in_the_arguments() {
        assert_eq!(program("/opt/homebrew/bin/claude --name x"), "claude");
        assert_eq!(program("node /opt/homebrew/bin/claude --name x"), "claude");
        assert_eq!(program("node --inspect /x/bin/codex.js"), "codex");
        assert_eq!(program("python3.12 -u /x/server.py"), "server");
        assert_eq!(program("-zsh"), "zsh");
        assert_eq!(program("cargo test -p rmcp"), "cargo");
    }

    #[test]
    fn configured_servers_are_read_from_each_harness() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("repo");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(
            dir.path().join(".claude.json"),
            serde_json::json!({
                "mcpServers": {"gh": {"command": "npx", "args": ["-y", "server-github"]}},
                "projects": {cwd.to_string_lossy(): {"mcpServers": {"db": {"command": "uvx", "args": ["db-mcp"]}}}}
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            cwd.join(".mcp.json"),
            r#"{"mcpServers":{"web":{"type":"http","url":"https://x"},"local":{"command":"./serve"}}}"#,
        )
        .unwrap();
        let servers = claude_mcp_servers(dir.path(), &cwd);
        assert!(servers.contains(&vec!["npx".into(), "-y".into(), "server-github".into()]));
        assert!(servers.contains(&vec!["uvx".into(), "db-mcp".into()]));
        assert!(servers.contains(&vec!["./serve".into()]));
        assert_eq!(servers.len(), 3, "{servers:?}");
        // A cwd that is its own canonical form, the usual case on Linux,
        // with the project recorded under it: each server once.
        let canonical = std::fs::canonicalize(&cwd).unwrap();
        std::fs::write(
            dir.path().join(".claude.json"),
            serde_json::json!({
                "mcpServers": {"gh": {"command": "npx", "args": ["-y", "server-github"]}},
                "projects": {canonical.to_string_lossy(): {"mcpServers": {
                    "db": {"command": "uvx", "args": ["db-mcp"]},
                    // The same server again under another name.
                    "gh-again": {"command": "npx", "args": ["-y", "server-github"]}
                }}}
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            claude_mcp_servers(dir.path(), &canonical),
            vec![
                vec!["npx".to_owned(), "-y".into(), "server-github".into()],
                vec!["uvx".to_owned(), "db-mcp".into()],
                vec!["./serve".to_owned()],
            ]
        );
        let config = dir.path().join("config.toml");
        std::fs::write(
            &config,
            "[mcp_servers.docs]\ncommand = \"docs-mcp\"\nargs = [\"--stdio\"]\n",
        )
        .unwrap();
        assert_eq!(
            codex_mcp_servers(&config),
            vec![vec!["docs-mcp".to_owned(), "--stdio".to_owned()]]
        );
    }

    #[test]
    fn ps_rows_parse_with_arguments_intact_and_zombies_left_out() {
        assert_eq!(
            parse_processes(
                "  41    40 S+   /bin/wt wait green --timeout 9m\n bad\n 42 40 Z (Python)\n 43 40 Z+ [sh] <defunct>\n"
            ),
            rows(&[(41, 40, "/bin/wt wait green --timeout 9m")])
        );
    }

    #[test]
    fn a_trusted_projects_codex_config_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("repo");
        std::fs::create_dir_all(&cwd).unwrap();
        let user = dir.path().join("config.toml");
        assert!(!codex_project_trusted(&user, &cwd), "no user config");
        std::fs::write(
            &user,
            format!(
                "[projects.{:?}]\ntrust_level = \"trusted\"\n",
                cwd.to_string_lossy()
            ),
        )
        .unwrap();
        assert!(codex_project_trusted(&user, &cwd));
        assert!(!codex_project_trusted(&user, &dir.path().join("other")));
    }
}
