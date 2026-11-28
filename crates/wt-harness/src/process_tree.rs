//! What an agent's pane runs besides the agent: a command it started (in the
//! foreground or in the background, such as `wt wait`) is work in progress
//! even when the agent's own status says its turn is over.
//!
//! Commands are recognised by how the harnesses start them. Claude Code,
//! Codex and Pi run every command through a shell (`zsh -c`, `bash -lc`),
//! possibly inside a sandbox wrapper; MCP servers and the harness's own
//! helpers (Claude Code's `caffeinate`, a harness's copies of itself) are
//! started directly. Claude Code starts nothing else directly, so for it every
//! direct child that is not a shell is a helper. For the other harnesses only
//! the known helpers are: any other process is counted as a command, since a
//! process nobody can name is no evidence that the session is idle.

use std::collections::HashMap;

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

/// Every process on the machine, or `None` when `ps` cannot say.
pub async fn list_processes(
    runner: &ProcessRunner,
    cancel: &CancellationToken,
) -> Option<Vec<ProcessRow>> {
    let mut ps = CommandSpec::new("ps").args(["-A", "-o", "pid=", "-o", "ppid=", "-o", "args="]);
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
            let (ppid, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
            Some(ProcessRow {
                pid: pid.parse().ok()?,
                ppid: ppid.parse().ok()?,
                args: args.trim().to_owned(),
            })
        })
        .collect()
}

fn program(args: &str) -> &str {
    let first = args.split_whitespace().next().unwrap_or_default();
    first
        .rsplit('/')
        .next()
        .unwrap_or(first)
        .trim_start_matches('-')
}

fn is_shell(row: &ProcessRow) -> bool {
    matches!(
        program(&row.args),
        "sh" | "bash" | "zsh" | "fish" | "dash" | "ksh"
    )
}

fn is_harness(row: &ProcessRow, harness: HarnessId) -> bool {
    let mut words = row
        .args
        .split_whitespace()
        .map(|word| word.rsplit('/').next().unwrap_or(word));
    let first = words.next().unwrap_or_default();
    match harness {
        HarnessId::Claude => first == "claude",
        HarnessId::Codex => first == "codex",
        HarnessId::Opencode => first == "opencode",
        HarnessId::Pi => first == "pi" || (first == "node" && words.next() == Some("pi")),
    }
}

fn is_helper(child: &ProcessRow, root: &ProcessRow, harness: HarnessId) -> bool {
    if is_shell(child) {
        return false;
    }
    if harness == HarnessId::Claude {
        return true;
    }
    let name = program(&child.args);
    let own = program(&root.args);
    name == "caffeinate" || name == own || name.starts_with(&format!("{own}-")) || {
        let args = child.args.to_ascii_lowercase();
        args.contains("mcp") || args.contains("modelcontextprotocol")
    }
}

/// `wt wait green --timeout 9m`: a process as a person would name it.
fn describe(row: &ProcessRow) -> String {
    let mut words = row.args.split_whitespace();
    let first = words
        .next()
        .map(|word| word.rsplit('/').next().unwrap_or(word));
    let text = first.into_iter().chain(words).collect::<Vec<_>>().join(" ");
    if text.chars().count() > 60 {
        format!("{}…", text.chars().take(59).collect::<String>())
    } else {
        text
    }
}

/// The first command running under the agent in these panes, named as a
/// person would, or `None` when only the agent and its helpers run there.
/// The agent is the first process of `harness` in each pane's tree; a pane
/// running something else is judged from its own process.
pub fn running_command(
    processes: &[ProcessRow],
    pane_pids: &[u32],
    harness: HarnessId,
) -> Option<String> {
    let by_pid: HashMap<u32, &ProcessRow> = processes.iter().map(|row| (row.pid, row)).collect();
    let mut children: HashMap<u32, Vec<&ProcessRow>> = HashMap::new();
    for row in processes {
        if row.pid != row.ppid {
            children.entry(row.ppid).or_default().push(row);
        }
    }
    let subtree = |root: u32| {
        let mut found = Vec::new();
        let mut queue = vec![root];
        while let Some(pid) = queue.pop() {
            for child in children.get(&pid).into_iter().flatten() {
                found.push(*child);
                queue.push(child.pid);
            }
        }
        found
    };
    for &pane in pane_pids {
        let Some(pane_row) = by_pid.get(&pane) else {
            continue;
        };
        let tree = subtree(pane);
        let root = std::iter::once(*pane_row)
            .chain(tree.iter().copied())
            .find(|row| is_harness(row, harness))
            .unwrap_or(pane_row);
        // A wrapper between the pane and the agent (wt's terminal
        // supervisor) runs the agent and nothing else.
        let mut wrappers = Vec::new();
        let mut at = root.ppid;
        while at != pane && root.pid != pane {
            wrappers.push(at);
            match by_pid.get(&at) {
                Some(row) => at = row.ppid,
                None => break,
            }
        }
        for row in tree.iter().filter(|row| {
            row.pid != root.pid && row.ppid != root.pid && !wrappers.contains(&row.pid)
        }) {
            // Inside the agent's tree, judged through its direct child.
            let under_root = {
                let mut at = row.ppid;
                loop {
                    if at == root.pid {
                        break true;
                    }
                    match by_pid.get(&at) {
                        Some(parent) if parent.pid != pane => at = parent.ppid,
                        _ => break false,
                    }
                }
            };
            if !under_root {
                return Some(describe(row));
            }
        }
        for child in children.get(&root.pid).into_iter().flatten() {
            if is_helper(child, root, harness) {
                continue;
            }
            if !is_shell(child) {
                return Some(describe(child));
            }
            let inner = subtree(child.pid).into_iter().find(|row| !is_shell(row));
            return Some(inner.map_or_else(|| "a shell command".to_owned(), describe));
        }
    }
    None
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

    /// An idle Claude Code session as it runs here: wt's supervisor, the
    /// agent, `caffeinate` and an MCP server it started directly.
    fn idle_claude() -> Vec<ProcessRow> {
        rows(&[
            (
                10,
                1,
                "/Users/me/.cache/wt/bin/wt _supervise -- claude --name one",
            ),
            (11, 10, "claude --name one --resume 0b5c"),
            (12, 11, "caffeinate -i -t 300"),
            (13, 11, "node /opt/servers/github/index.js"),
            (14, 13, "node /opt/servers/github/worker.js"),
        ])
    }

    #[test]
    fn an_idle_agent_with_its_helpers_runs_nothing() {
        assert_eq!(
            running_command(&idle_claude(), &[10], HarnessId::Claude),
            None
        );
        let codex = rows(&[
            (20, 1, "codex resume thread"),
            (21, 20, "npx -y @modelcontextprotocol/server-github"),
            (22, 20, "codex-responses-api-proxy"),
        ]);
        assert_eq!(running_command(&codex, &[20], HarnessId::Codex), None);
        let pi = rows(&[
            (30, 1, "node /usr/local/bin/pi --approve"),
            (31, 30, "node worker.js"),
        ]);
        assert_eq!(running_command(&pi, &[30], HarnessId::Pi), None);
    }

    /// `wt wait` run as a background command: the turn has ended and the
    /// registry says idle, but the agent is waiting to be woken by it.
    #[test]
    fn a_background_wt_wait_is_named() {
        let mut processes = idle_claude();
        processes.extend(rows(&[
            (40, 11, "/bin/zsh -c source /Users/me/.claude/shell-snapshots/s.sh && eval 'wt wait green --timeout 9m'"),
            (41, 40, "/Users/me/.cache/wt/bin/wt wait green --timeout 9m"),
        ]));
        assert_eq!(
            running_command(&processes, &[10], HarnessId::Claude).as_deref(),
            Some("wt wait green --timeout 9m")
        );
        // A shell with nothing under it yet is still a command.
        let shell = rows(&[(20, 1, "codex"), (21, 20, "/bin/bash -lc sleep 5")]);
        assert_eq!(
            running_command(&shell, &[20], HarnessId::Codex).as_deref(),
            Some("a shell command")
        );
    }

    #[test]
    fn a_process_nobody_can_name_keeps_the_session() {
        // Codex's macOS sandbox wraps the shell it runs a command in.
        let sandboxed = rows(&[
            (20, 1, "codex"),
            (
                21,
                20,
                "/usr/bin/sandbox-exec -p (version 1) -- /bin/zsh -lc cargo test",
            ),
        ]);
        assert!(running_command(&sandboxed, &[20], HarnessId::Codex).is_some());
        // Something beside the agent in its pane, outside the agent's tree.
        let beside = rows(&[
            (10, 1, "wt _supervise"),
            (11, 10, "claude"),
            (12, 10, "tail -f log"),
        ]);
        assert_eq!(
            running_command(&beside, &[10], HarnessId::Claude).as_deref(),
            Some("tail -f log")
        );
    }

    #[test]
    fn ps_rows_parse_with_arguments_intact() {
        assert_eq!(
            parse_processes("  41    40 /bin/wt wait green --timeout 9m\n bad\n"),
            rows(&[(41, 40, "/bin/wt wait green --timeout 9m")])
        );
    }
}
