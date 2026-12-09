---
name: wt-state
description: Read-only inspection of a local wt instance's runtime state: the daily JSON app log, action run logs, the source snapshot cache, the SQLite state database, locks, the events daemon and wt's private tmux server. Use when debugging stuck rows, stale data, "why isn't this refreshing", an automation or action that misbehaved, or to see what wt did without attaching to a session.
---

# wt-state

Everything here is read-only. Never edit, delete or "refresh" these files to
fix a problem: SQLite state is authoritative, and the rest is rebuilt by wt.

## Where state lives

Paths are per repository. `<repo-id>` is the main clone's path relative to
home, lowercased with every non-alphanumeric run replaced by `-`
(`~/Code/My.App` gives `code-my-app`). `[paths]` in the config can override
each one (`docs/configuration.md`); a setup with no repository `.wt.toml` uses
`~/.cache/wt/` itself as the cache root.

    ROOT=~/.cache/wt/<repo-id>      # cache root; `ls -dt ~/.cache/wt/*/logs/app` finds live ones

| Path | Contents |
| --- | --- |
| `$ROOT/logs/app/wt-native.YYYY-MM-DD.log` | App log: JSON lines, UTC, rotated daily at UTC midnight, 7 files kept |
| `$ROOT/logs/actions/<run-id>/` | One action run: `meta.json`, `stream.log`, `stderr.log`, `done.json` |
| `$ROOT/logs/<slug>-<time>.log` | Worktree removal logs |
| `$ROOT/logs/problems.jsonl` | Problems agents reported with `wt mark --problem`, one JSON object per line (`at_ms`, `text`, `by`, `slug`, `cwd`, `version`); `wt doctor` lists the last week |
| `$ROOT/query/*.json`, `$ROOT/remote-query/` | Last snapshot of each board source (`git`, `github`, ...); display-only cache |
| `$ROOT/events/` | Events daemon: `state.json`, `github.json`, `daemon.out.log`, `daemon.err.log` |
| `$ROOT/locks/*.lock` | Lock files: one per slug operation, numbered slot files (`__process-heavy-<n>`, `__fleet-scan-<n>`, `__dependency-install-<n>`, `__quarantine-delete-<n>`), and for action runs `action-<hash>`, `action-worker-<hash>` (one worktree's running worker) and `action-state-00` to `3f`. Files are never deleted, so a file is not a held lock. `action-run-<run id>` and `action-state-<run id>` are leftovers of older builds |
| `<git common dir>/wt-locks/` | Repository locks: the origin fetch lock, `main-dependency-sync`, its `.stamp` (the commit the main clone's packages were installed at) and `main-dependency-sync-stamp` |
| `$ROOT/automations.json` | Automation ledger (handled fires, breakers, deferrals); compact JSON |
| `$ROOT/automations-queue.<repo-id>.json` | The engine's queue as `wt automations` prints it; rewritten on change and at least once a minute |
| `$ROOT/wait-github-<repo-id>.json` | The GitHub read that `wt wait`, `wt ls`, `wt fleet` and printed landings share: written by whichever read GitHub last, reused for 90 seconds by display commands |
| `$ROOT/config-warnings-<hash>.json` | One per repository id: the config warnings already logged and sent to the attention feed, so a standing warning is reported once; `wt doctor` lists them all |
| `$ROOT/dev/`, `$ROOT/manager/`, `$ROOT/harness.json`, `$ROOT/*-sessions.json` | Dev servers, manager reports, agent session records |
| `~/.local/state/wt/wt.sqlite` | Authoritative state for all repositories, partitioned by `repo_id` |

Prefer the CLI where it answers the question: `wt ls`, `wt status`,
`wt automations`, `wt events status`, `wt dev status`, `wt doctor [<slug>]`.

## App log

Each line is `{"timestamp", "level", "fields": {"message", ...}, "target"}`.
Timestamps are UTC, so "today" may be in yesterday's or tomorrow's file.
Lines carrying `fields.event_text` are what the activity pane showed;
`fields.event_channel == "attention"` marks the attention feed. The default
level is `info`; `WT_LOG=debug` (a tracing filter) at launch records more.

    LOG=$ROOT/logs/app/wt-native.$(date -u +%F).log
    jq -c 'select(.level == "WARN" or .level == "ERROR")' "$LOG" | tail -50
    jq -r 'select(.fields.event_text) | "\(.timestamp) \(.fields.event_text)"' "$LOG" | tail -50
    jq -r '.target' "$LOG" | sort | uniq -c | sort -rn | head    # what is noisy
    grep -h '<slug>' "$ROOT"/logs/app/wt-native.*.log | jq -c '[.timestamp, .level, .fields]'
    jq -c 'select(.fields.message == "controller request") | .fields' "$LOG" | tail    # each key that reached the host: lane, queued_ms, run_ms, outcome
    jq -c 'select(.fields.message | test("^automation (queued|left the queue|engine started)")) | .fields' "$LOG" | tail -40

An automation's `queued` and `left the queue` records pair on `fire` and
`queued_at_ms`; the left record's `outcome` is `dispatched`, `held`, `dropped`
or `engine stopped`, and `waited_ms` is how long it queued. `host overlay
answered` (`load_ms`, `filled`) is a failed-check or dev-log overlay being
filled. `GitHub fetch` lines say what each read cost and which process made it.
A `controller request` that handed the terminal over also has `prepared_ms`
(accept to handoff; its `run_ms` includes the time attached), and a restack's
`lane` is `stack`. `automation backoff forgotten` (`fire`, `failed_runs`,
`why`) is a retry or deferral given up on.

Git reads have no scheduled sweep: rows nothing asked for in 60 seconds are
re-read a few at a time every 3 seconds. `Git change latency: noticed to published` (`n`, `p50_ms`, `p90_ms`, `max_ms`, `slowest`, `walk_every_ms`) is once a minute how long routed changes took from the watcher noticing them to a published Git read; the wait before the notice (up to one walk, `walk_every_ms`) is not in it. `sweep completed` (`rows`, `of`,
`duration_ms`, `cause`: `refresh`, `unrouted change` or `user action`) is a
read of every row, and `a change that cannot be routed to its checkouts reads
all of them` names the path that caused one. `walking the watched files has
become slow` and `... is quick again` mark the filesystem scanner.

## State database

    sqlite3 -readonly ~/.local/state/wt/wt.sqlite '.tables'
    sqlite3 -readonly ~/.local/state/wt/wt.sqlite 'select * from repositories'

Open it `-readonly`; a running wt holds it in WAL mode.

## Tmux

Agent, shell, diff, dev and action sessions run on a private server whose
socket is `wt-<repo-id>` (`wt` without a repository `.wt.toml`; `[tmux].socket`
or `WT_TMUX_SOCKET` overrides it):

    tmux -L wt-<repo-id> list-sessions -F '#{session_name}	#{pane_current_command}	#{pane_current_path}'

A session is named for its slug, with `-diff`, `-shell` or similar suffixes
for the other kinds. Use `capture-pane -p -t <session>` to read one; do not
`attach` or `send-keys`.
