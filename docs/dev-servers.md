# Development servers

`wt dev` keeps one supervised development server per local worktree. The
process runs in a private tmux session named `<slug>-dev`, so it outlives the
agent terminal while remaining tied to the worktree. Each slug keeps its
allocated port in the durable state database. `{{port}}`, `{{slug}}`, and `{{path}}` are available
to configured command hooks.

Port reservations survive stopped servers. Allocation checks the entire
configured port range in bounded batches, skipping both listening ports and
other worktrees' durable reservations. Claims are atomic, so concurrent starts
cannot take each other's ports. A full server-slot count and an exhausted port
range are separate conditions.

`wt dev start [slug]` starts a server, or joins an existing startup. A server
that is already serving is restarted; a crashed server is recycled. It reports
that the process launched, not that the project is ready. Add `--wait` to wait
for a free slot, then for the port to accept connections, then until the
configured `health_command` passes. One `--timeout` budget covers all of these
waits. If the server crashes, or never becomes ready or healthy within the
budget, the command exits 1 with the last health message when there is one. A full slot cap exits with status 75. Words after `--` (`wt dev start -- --postgrest`) are
extra arguments for the command, recorded in `<slug>.args` beside the state
marker; restarts, resets and the supervisor's crash restarts reuse them until
`wt dev stop`, and a start asking for different ones while the server is up is
refused. `--rebuild` runs reset
semantics before startup. `wt dev reset [slug]` stops the server, runs
`reset_command`, and starts again. If `stop_command` fails, reset stops before
running `reset_command`, because external state may still be active.

Removing a worktree stops its dev server and runs `stop_command`, even when
the server is recorded stopped or crashed, since the hook also releases what a
crashed or interrupted server left behind. It skips the hook only when wt
knows there is nothing to release: no `<slug>-dev` session, and either wt
never started a server for the worktree or the last `stop_command` succeeded
with nothing started since (`wt dev stop` or `reset` records that). A
server started outside wt is not known to it, so its teardown is the
project's. If the hook fails, a removal without `--force` is refused
with the hook's last lines and nothing is removed; `wt clean` and the TUI
cleanup keep the row and show that reason. `wt rm <slug> --force` removes the
worktree anyway and warns that whatever the hook cleans up (containers,
databases, ports) may be left behind. A failing `[lifecycle] destroy_command`
is a warning in both cases.

`wt dev status [slug]` reports running, starting, crashed, port, URL, queue
position, restart attempts, and whether the recorded start commit is no longer
an ancestor of the worktree head. For a running server this explicit command
also runs the configured health check once. `status --all` reports all local
worktrees, the slot holders, and the queue. Background status snapshots do not
run health commands. `wt dev logs [slug]` shows the recent supervisor output,
including a bounded retained crash summary after a terminal failure.

When `[dev_server].max_concurrent` is set, capacity is derived from live
`<slug>-dev` tmux sessions rather than a separate slot ledger. `start --wait`
joins a durable queue entry carrying the waiting process id and age. Readers
discard entries whose process has exited. Only a human shell may prioritize an
existing waiter with `wt dev queue <slug> --first`; `--normal` returns it to
FIFO order. Worktree agents cannot promote themselves.

The native supervisor restarts short-lived failures with bounded exponential
backoff and parks repeated deterministic failures. Intentional stop signals do
not restart the server. Restart counts, last exit code, marker time, and the
last useful crash output remain available to status and logs. Health checks
are never polled by the background snapshot path.

The isolated end-to-end check uses a temporary Git repository, private HOME,
private tmux socket, and local HTTP server:

```sh
env -u WT_LAUNCHED_BUILD_ID WT_BUILD_ID=<full-build-id> cargo build -p wt-app -p wt-launcher --locked
python3 scripts/native-dev-check.py --binary target/debug/wt
```
