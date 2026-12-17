# The wt service

wt runs one long-lived process per repository, the **wt service**, that does
everything except draw the board: it reads Git, GitHub and the sessions,
keeps the state database, runs the action controller, evaluates automations
and watches (`wt wake`, `--until`), runs the daily maintenance
pass and hosts the GitHub events listener. The board
(`wt` with no subcommand) is a client of it over a private Unix socket.

Why:

- **Work continues with no board open.** Wakes, watches, automations, the
  automatic close of idle Landed sessions, merge-when-ready retries and the
  GitHub events listener run whenever the service runs, and by default it
  keeps running after the last board quits.
- **Quitting the board is instant.** Accepted actions finish in the service;
  the board only hands over what it had queued.
- **Several boards share one engine.** Boards in different terminals see the
  same data, one controller serializes their writes, and nothing is read or
  evaluated twice.
- **One board, several engines.** With several repositories in the user
  config, a bare `wt` connects to the primary's service and to every other
  listed repository's, starting those that are not running, and merges what
  they publish into one board ([tui.md](tui.md#several-repositories)). The
  engines know nothing of each other: the board routes each request to the
  service that owns the row, and a service that is down costs only its own
  rows. A board that composes its own engine (`WT_SERVICE=off`) shows its
  one repository.

The board feels the same as before: what it shows and what each key does do
not depend on where the engine runs.

## Starting and stopping

You do not normally start it. A board that finds no service running for its
repository starts one (`wt service run`, detached, in its own session, from
the main clone, with the board's environment and configuration) and connects
once it answers, typically within a second. Two boards starting together
end with one service, and a board or `wt service start` that finds one
still starting, or restarting in place, waits for it (up to a minute)
instead of calling it hung. A board that waits more than 300 ms prints
`wt: starting the wt service` once. A login unit can start it instead
([below](#start-at-login)).

A spawned service takes the board's environment minus what describes one
terminal or session: `TERM*`, `TMUX*` (but not `TMUX_TMPDIR`, which says
where wt's tmux server lives), `SSH_TTY`, `SSH_CONNECTION`, `SSH_CLIENT`,
`PWD`, `OLDPWD`, `SHLVL`, `_`, `COLUMNS`, `LINES`, `WT_AGENT` and the
launcher's build variables. `SSH_AUTH_SOCK` is kept, so Git over SSH works
as it does in the shell. A wt that an agent session kept on an older build
of an install starts the installed build, through the install's stable
launcher, never its own: running `wt` or `wt doctor` from such a session
never moves the service back.

It stops when:

- `wt service stop` asks it to. It refuses new requests, lets accepted work
  finish and deliver its replies, answers a request it had queued but not
  started with `Not started: wt is shutting down`, and exits. A stop sent
  while it restarts in place waits for the new process and stops that. Boards then show `the wt service
  was stopped (wt service start)` and do not start it again on their own;
  `wt service start` or a newly started board does.
- `keep_running = false` and no board has been attached for 30 seconds with
  nothing in flight.
- Its socket or state directory is no longer its own (checked every 30
  seconds), as when a test fixture's home is deleted.
- It is sent SIGTERM, SIGINT or SIGHUP, which count as a stop.

`[service] keep_running` (default `true`) is what makes wakes and
automations fire with no board open: set it to `false` and the service
leaves 30 seconds after its last board, so they run only while a board is
open. A service started by a login unit keeps running whatever it says,
since its manager would start it again. See
[configuration.md](configuration.md#service).

A spawned service still ends at logout, reboot or a crash. A board started
after that starts it again; until then nothing is evaluated, and a watch that
came due meanwhile fires when the service starts, saying how late it is (one
attention warning lists the timed watches missed). Install the login unit to
have it start without a board.

## Commands

| Command | What it does |
|---|---|
| `wt service status [--json]` | Whether it runs: pid, version and build (and whether that is right for this caller), uptime, `keep_running`, manager, where its environment came from, the login unit, attached boards, requests in flight, whether it is starting, restarting or stopping, whether its configuration matches this shell's, and the socket and log paths. When the socket does not answer it reads `state.json` and probes the lock, and says so. |
| `wt service start` | Start it unless it runs, and return once it answers. A service on its way out is waited for first; one starting or restarting is waited for until it answers, so several starts at once all succeed. With a login unit its manager starts it. |
| `wt service stop` | Stop it as above, waiting up to a minute for accepted work to drain. With a login unit the manager stops it, and it stays stopped until the next login, `wt service start` or a board that starts. |
| `wt service restart` | Stop it, then start it from this shell, so the new service takes **this shell's environment** (use it after changing `PATH` or credentials in your shell profile). Boards say it is restarting and reconnect. With a login unit the manager restarts it, and it reads the login shell's environment again. |
| `wt service logs [-n N]` | The last lines of `service.log`, the service's own output. The engine's log is the app log, as before. |
| `wt service install [--force]` | Start the service at login and after a crash ([below](#start-at-login)). |
| `wt service uninstall` | Remove the login unit and stop the service; boards spawn it again as before. |

`wt service run` (the service itself, in the foreground) and the hidden
`wt service reconcile` (run after an update) are internal; `wt service <command> --help` has the details. `wt doctor` shows one `service` row:
running or not, its build, manager, environment, `keep_running` and boards.
`wt perf` counts the service as wt's own load, not as a leaked process.

The `wt service` commands reach a service of any build, so a newer wt can
stop or restart an older service and the reverse. A board needs a service of
exactly its own build.

## Start at login

`wt service install` writes a per-repository launchd agent
(`~/Library/LaunchAgents/com.wt.host.<digest>.plist`). It
starts the service at login with no board, restarts it after a crash (not
after a clean stop), and runs the install's stable launcher, so it follows
updates; it never runs a development binary, and it refuses when no install
exists. With several repositories in the user config it installs one for
each, and `uninstall` removes each, unless `--repo` (or a wt session's own
`WT_REPO`) names one; `wt doctor` warns when some listed repository has a
unit and another has none, since that one's engine then runs only while a
board is open. While the unit is installed nothing
spawns the service: boards, `wt service start` and `restart` ask the
manager. A service the manager starts has the manager's minimal environment,
so before it starts it reads your login shell's environment once (5-second
bound; on failure it runs with a minimal one and `status` says why).

macOS caveats:

- launchd runs the unit only in your GUI login session. A board over ssh with
  nobody logged in at the Mac cannot get the service: it exits saying so,
  and `WT_SERVICE=off` runs that board's engine in-process instead.
- A launchd-started service is its own responsible process to the macOS
  privacy controls (access to Desktop, Documents, Downloads, iCloud Drive
  and removable volumes; Automation): prompts name the wt binary, not your terminal, and a
  grant does not survive an update because releases are ad-hoc signed. To
  keep agent sessions in your terminal's context, a board of a managed
  service starts wt's private tmux server itself whenever none is running,
  on connect and on each reconnect, so sessions inherit the terminal's
  context rather than the service's. If the service still has to start the
  server (a wake with no board open and no server), it logs that once. Keep
  repositories a managed service serves outside protected folders, or skip
  the login unit and let boards spawn the service. See
  [updates.md](updates.md#the-wt-service-at-login).

The unit runs `<install root>/bin/wt service run --manager launchd` with
`RunAtLoad`, `KeepAlive` on `SuccessfulExit` false, `ProcessType`
Interactive, `LimitLoadToSessionType` Aqua, a 70-second `ExitTimeOut`
(the drain's minute plus margin), the main clone as working directory,
output to `service.log`, and `HOME`, the pinned `XDG_CONFIG_HOME`,
`WT_CONFIG`, `WT_REPO_CONFIG`, `WT_REPO` and a non-default `WT_INSTALL_ROOT` as its
environment. Install and uninstall rewrite or remove an existing unit only
when its label, launcher arguments, log path and pinned configuration show
it is this repository's; another one is named and left alone. Each
`launchctl bootout` is followed by a wait until launchd no longer lists the
job, because a `bootstrap` while it drains fails. The login shell is read
as `$SHELL -l -i -c` from a clean base; `TERM*`, `TMUX*` (but
`TMUX_TMPDIR`), `SSH_*` session variables, `PWD` and wt's per-session
variables are never imported.

## Updates

`wt update` (or the board's update offer) runs the new build's
`wt service reconcile`, which restarts each service running from this
install on another build **in place**: it drains accepted work, says goodbye
to its boards, and execs the stable launcher in the same process (same pid,
environment and session), which runs the new build. A board on the old build
then finds the installed build serving and relaunches itself onto it, keeping
the selected row, as soon as no menu, prompt or session holds the terminal;
meanwhile it shows `wt was updated; this board restarts on the new build`.
A development build never relaunches. See [updates.md](updates.md).

A board from before the service (0.1.x) neither relaunches nor gives up the
engine it runs in-process: quit it after updating, or both engines run the
automations. The service raises one attention warning naming that board's
pid when it sees another live engine write the automation queue report, and
of the two engines' records of when watches were last judged, the later one
is kept.

`wt rollback` moves services the same way when the build it activates has
the service. When that build predates the service, it removes every login
unit that runs this install's launcher and stops every service running from
this install, saying so for each; quit open boards and start wt again, and
they run the engine in-process as before
([updates.md](updates.md)).

## Configuration changes

The service loads the configuration once, when it starts. A board that
starts with a configuration whose fingerprint differs from the service's
restarts the service in place first, so "restart wt to pick up configuration"
still means quit and start `wt` again. A board that reconnects never
restarts the service. Whether boards use the service (`WT_SERVICE`) is not
part of the fingerprint; every other setting is.

## When the board loses the service

The board keeps showing its last data, with a red notice in the status line:

| Notice | Meaning |
|---|---|
| `the wt service is restarting; reconnecting` | it said goodbye to restart; the board reconnects, and starts it itself if nothing answers within 20 seconds |
| `the wt service stopped unexpectedly; reconnecting` | the connection ended without a goodbye; the board starts it again (at most every 10 seconds) |
| `the wt service was stopped (wt service start)` | someone stopped it; the board waits and reconnects once it is started |
| `the wt service runs another build; restart wt` | another build serves now; this board stays disconnected rather than fight over it |
| `wt was updated; this board restarts on the new build` | see [Updates](#updates) |

A board too large to send in one frame (the local socket allows 64 MiB)
is not sent: boards keep their last data and show the board source failed
with `the wt service cannot send its board: ...` naming the size, until a
smaller board fits.

Reconnecting retries from 100 ms, doubling to 2 seconds. While disconnected,
a new action fails at once with the notice. An action that was in flight when
the connection dropped is answered as uncertain (`...; whether it finished is
unknown`), never sent again. A session you are attached to is not
interrupted: it is yours, and returning from it shows no error.

## Files

Under `~/.local/state/wt/service/<digest of the repository identity>/`
(mode 0700):

- `service.lock`: held by the service for its whole life, and across a
  restart in place: the descriptor crosses the exec, so the lock is never
  free while it restarts. One engine per repository: a second service exits
  at once.
- `terminal.sock`: the socket (mode 0600; under `/tmp/wt-<uid>/` when the
  path is too long for a socket address). Both ends accept only this user.
- `state.json`: pid, build, version, start time, configuration fingerprint,
  `keep_running`, manager, environment and phase (`starting`, `serving`,
  `restarting`), removed on exit and kept across a restart in place.
- `service.log`: the service's own output, rotated to `service.log.1`
  past 1 MiB when a board or `wt service start` spawns it. A login unit's
  manager appends to it and never rotates it; it grows by a few lines per
  start. Tracing goes to the app log
  (`~/.cache/wt/logs/app/` by default).

## Troubleshooting

- **``the wt service (pid N) holds its lock but does not answer; run `wt service restart` ``.**
  A hung service. `wt service restart` signals it (only once its pid is
  proven to be the lock holder) and starts a new one. A board never runs a
  second engine beside it.
- **`a wt board running in-process (pid N) holds the wt service lock`.** A
  board that could not start the service runs the engine itself and holds
  the lock so no service starts beside it. Quit that board.
- **The service runs another build.** A development binary and an installed
  wt each restart a spawned service onto their own build when they start,
  and a board left on the other build stays disconnected. Run a development
  board with `WT_SERVICE=off` (or against an isolated configuration). A
  development board refuses outright to replace a service run by a login
  unit, naming its build.
- **The service could not start.** The board says why (see `wt service
  logs`), runs the engine in-process for its lifetime and says so once.
- **Run without the service for one run:** `WT_SERVICE=off wt`. The board
  runs the engine in its own process as before.

## Opting out

`WT_SERVICE=off` runs the engine inside that board. Wakes, watches and
automations are then evaluated only while such a board is open, and the
GitHub events listener runs in it
([github-events.md](github-events.md#where-the-listener-runs)). Such a board
that finds a service running for the same repository warns on the attention
feed, since two engines would each run the automations; stop it with
`wt service stop`.

## What does not change

- Agent sessions keep the wt build that started them (through their
  `PATH`); an update or a service restart does not move them.
- tmux sessions live on wt's private tmux server, which the service does not
  own: stopping or restarting the service leaves them running.
- The CLI (`wt status`, `wt wake`, `wt ls`, ...) runs in its own process
  and works whether or not the service runs. `wt wait` judges its conditions
  itself and needs no engine.
- Durable state stays in the same SQLite database and caches.
