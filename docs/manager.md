# The manager session

A singleton fleet-coordinator session: one persistent AI harness conversation whose job is the *fleet*, not any single worktree — triage what needs the human, nudge stalled worktree agents, plan merge order, answer fleet-level questions from workers. It complements the [work-status](cli.md#wt-status-slug-state--m-note---risk-r---blocked-on-gate---verify-in-staging-steps---verify-in-production-steps) system: statuses answer "what needs me" at a glance; the manager is for the judgment work above that.

Deliberately thin: wt ships no manager-specific engine. The manager is an ordinary session slot (like the `,` and `.` slots) named `manager`, running in the main clone, whose *role* comes from its playbook (a skill in your harness config) plus the things wt points at it.

One identity subtlety: the manager works in the main clone's directory, and Claude's primary-conversation UUID is derived from the directory — so the manager lives as a **named** claude session (`manager~manager` in tmux) with its own deterministic conversation, never the one a plain `claude` in the main clone resumes. All the entry points below carry that name automatically.

Codex tells the manager's conversations apart by a fixed opening user message saved in each new one. The manager's opening message initializes the manager skill and waits for a request. Discovery, activity, and output readers recognize that opening message before assigning a `primary` name, so `m` never selects another Codex conversation in the main clone, one from the removed main slot included. Resuming does not send the opening message again. Shell entry (`wt manager`) and detached cold starts resolve the same manager-owned primary thread.


## Scope

The manager's mandate is the target set the human assigns (worktrees, PRs, a section or wave), or the fleet when none is named. Incoming routine messages, `[re: …]` briefings and needs-human alerts about rows outside that set do not widen it: the manager records at most a silent `--examined` verdict and does not intervene in, nudge or ask about unrelated active worktrees. It acts outside the set only on a concrete conflict with it: a cross-owner decision a target waits on, a shared-resource conflict, or an assigned slot another owner needs released. Repeated unchanged alerts get the same silent verdict rather than another ask or nudge. An assigned run ends when every target PR has merged and its owed closure is done, or only a genuine human block remains; a human's merge delegation for the set replaces the default stop at `ready`. Coordination the human authorized for the set, such as serializing host-wide checks, stays valid and grants no new approvals or holds. The full contract is in [fleet.md](fleet.md#agency-levels); the playbook is the bundled `manager` skill.

## Entry points

- **`m`** in the TUI attaches it (F12 detaches back), creating it on first use with the Shift+TAB-selected primary harness.
- **`M`** opens the [command palette](#the-command-palette-m) — push a canned play (or free text) into the manager without attaching. (Auto-merge, which once lived on `M`, is now the `! m` picker row.)
- **`wt manager`** attaches from a shell; **`wt manager send <text…>`** sends a message, cold-starting the session detached if needed. It is the single outbound channel for worktree agents and scripts, and it stamps the sending worktree's ID and slug on the message automatically (`[B4 eng-12-fix] …`).
- **`[[actions]]` with `target = "manager"`** send their rendered prompt to the manager instead of the worktree's session, prefixed `[re: B4 <slug>]` (the slug alone for a worktree without an ID) so the subject is explicit. Combined with [automations](automations.md), that's how wt briefs the manager hands-free:

```toml
[[actions]]
id     = "brief-manager-needs-human"
name   = "Brief manager: needs human"
prompt = "{{slug}} asserted needs-human. Read `wt status {{slug}}`, triage: if you can unblock it yourself (gh operations, fleet knowledge), do so and set the next status on its behalf; otherwise summarize what the human must do."
target = "manager"

[[automations]]
id  = "manager-triage-needs-human"
on  = "status.needs_human"
run = "brief-manager-needs-human"
```

Manager briefings (like `builtin:notify`) bypass the automation quiescence gate — they don't touch the worktree, and the interesting fires happen exactly while the worktree's session is busy.

They also never fire on the manager's *own* status writes. Triage ends by sharpening the `needs-human` note, which re-asserts the state and would otherwise brief the manager about itself; the work-status record stamps who asserted it (`by`) precisely so the engine can tell an escalation from an echo. Details in [automations.md](automations.md#a-briefing-never-echoes-its-own-audience).

## The command palette (`M`)

`M` opens a picker of manager plays, built from the same two-screen machinery as the `!` action picker (letter quick-picks, an extras screen before launch, `M` re-press / Enter confirms the highlighted row). Its title names the manager session's harness and state (`Manager commands · Claude Code · working`). It is the same session palette as `;` and the slot palettes, so it starts with the manager session's own ops. Their letters are capitals, because the fleet plays keep the lowercase ones; nothing asks for confirmation:

| key | session op |
|---|---|
| `Enter` | Attach the manager session, or start it (the highlighted row when the palette opens) |
| `Tab` | Switch the harness the manager slot uses; the palette stays open on it |
| `N` | Fresh conversation |
| `R` | Back to the conversation before the last fresh start |
| `D` | Close the highlighted other live session gracefully, else the manager's |
| `X` | Kill the highlighted other live session, else the manager's |
| `P` | Full or normal permissions for the manager's sessions (Claude Code and Codex); restarts a live one on the same conversation ([full permissions](tui.md#full-permissions)) |

Then the plays. Builtins, in order:

| key | command | what it asks for |
|---|---|---|
| `d` | Digest: what needs me | ≤5 bullets — what needs the human now, what's mergeable in what order, what's stalled |
| `t` | Triage needs-human rows | unblock what it can itself, re-assert statuses, distill the remainder to one ask per row |
| `o` | Plan merge order | concrete order + conflict risks + forced restacks |
| `n` | Nudge stalled workers | pointed `wt agent send` to quiet working/review rows |
| `a` | Audit work statuses | cross-check every assertion against PR/CI/session reality, fix drifted records |
| `s` | Start next todo | pick the highest-value `todo` row(s) and kick their agents off |
| `r` | Ask about selected row | free text about the list-pane selection, delivered `[re: B4 <slug>]` |
| `m` | Compact manager context | native `/compact` (no extras screen); one terminal command for Codex |
| `c` | Custom message… | free text to the manager, fleet-scoped |

Codex does not accept inline `/compact` arguments: even literal typing turns
`/compact focus` into an ordinary chat turn. Manager and special-slot palettes
therefore submit bare `/compact` once through tmux, with one Enter and no
preparation message, queue round trip, or preparation-receipt wait. Codex does
not receive the palette's optional date/focus instructions; Claude and OpenCode
retain their inline instructions. The final locked readiness check verifies
thread ownership and an empty idle composer, protecting drafts and approval
prompts. A command is never automatically retried after submission.
Command submission does not prove native compaction completed.

The Codex delivery boundary applies this rule to every interactive caller,
including CLI sends and configured actions. All slash commands use literal
key input and one Enter rather than the ordinary message queue or bracketed
paste. Other commands retain their arguments. Thread-only queue APIs reject
slash commands because they lack the interactive target needed to execute one.

`python3 scripts/native-codex-compact-smoke.py` runs installed Codex in an
isolated tmux session with a loopback fake Responses provider. A Rust bridge
calls the production `CodexMessenger` fallback, including its exact-UUID and
idle-composer readiness checks. The smoke requires one persisted compaction
event and no additional user turn; it tests transport and lifecycle, not
summary quality. No live sessions or credentials are used.

`python3 scripts/native-codex-palette-smoke.py --binary target/debug/wt` runs
the native TUI in an isolated PTY, answers its bounded OSC color query with
fragmented replies and an interleaved navigation key, then verifies the saved
colors reach a private tmux session and the actual Codex composer. It uses
isolated homes and repositories, with no credentials or model requests.

Fleet-scoped commands (`d`/`t`/`o`/`n`/`a`/`s` and custom text) send with no row context and no `[re:]` prefix. The row-scoped entries (`r`, plus any of your `[[actions]]` with `target = "manager"`, which also appear in the palette) launch against the row selected when the palette opened — grayed out when there isn't one.

**Reporting back.** Every fleet builtin's prompt ends with the same contract: finish by running

```
wt manager report [--ok|--warn|--err] "<one or two lines>"
```

The report lands on the TUI's **attention feed** (source `manager`, with a toast) via a watched spool file — so the human sees the outcome of a palette command without attaching, and a missed toast is still in the pane record. Reports written while wt's engine is not running (the wt service stopped, or with the service off no board open) are not replayed when it starts (stale triage isn't news); the daily log keeps the durable copy of everything that surfaced.

**Context %.** The footer shows the manager conversation's context occupancy immediately left of `[m]` (from the session tail's per-turn usage; dim, warn ≥70%, red ≥85%). Claude auto-compacts in the low 90s, so red means "run `M m` now, on your terms". The number appears once a live manager claude session has produced a turn.

## The manager's toolbox

Everything is ordinary CLI surface, so any harness can drive it:

- `wt fleet --json` — **the primary sense**: one audit command joining each worktree's asserted status with reality — session liveness (`busy`/`last_activity`) and PR truth (number, draft, merge state, mergeability, CI rollup) — from a single batched GitHub query, recently-removed rows appended ([cli.md](cli.md#wt-fleet)). Rows also carry `section`, the human's manual TUI grouping — treat a name like "Merge after Release" as asserted merge-ordering intent, on par with a status note. `work.by` names who asserted the status: the worktree's own slug normally, `manager` when triage did, `null` for the human — which is how "already triaged" is readable at all. Note the path: nested `.work.by` here, flat `.by` on `wt status --all --json`, and a query against the wrong one answers `null` — the same `null` that means "unattributed". Rows also carry `base` — the effective merge target, never null — and `edges`, the merge edges touching that slug in either direction with `stale` computed: the stack and its ordering, in the row, so building a merge order needs no second command. A `base` naming another row's branch IS a chain. Merge fields read `"computing"` while GitHub lazily calculates; re-run, never poll.
- `wt status --all --json` — the status-only view (state, risk, note, staleness per worktree), plus recently-removed rows (≤48h) so an all-merged fleet doesn't read as an empty one. `kind` discriminates on all three appending surfaces (this one, `wt fleet --json`, `wt ls --json`) with the same values: `"live"` for worktrees that exist, `"merged"`/`"removed"` for history, and only live rows carry `state`/`risk`/`note`. Filter on the value rather than counting rows against `wt section ls` or `wt doctor` — those list live worktrees only, so they legitimately disagree, and reading that gap as a failed prune costs a cross-check every time.
- `wt status <slug> <state> …` — assert on a worktree's behalf after acting on it (`--note-only` sharpens a note without touching state or timestamp).
- `wt edge <from> <before|conflicts|enables> <to> [--blocks|--prefer] [-m why]` — record merge sequencing as structured state instead of prose ([cli.md](cli.md#wt-edge-from-kind-to)); `wt edge --json` reads it back with staleness computed, and each endpoint's `wt fleet --json` row carries the same objects inline. Edges self-expire when either branch moves — re-assert what still matters, never audit the list. Worktrees assert their own first-hand dependencies; cross-branch edges are yours to assert.
- `wt dev queue` / `wt dev queue <slug> --first` — the dev-slot wait queue, and the one lever for saying a worktree goes first. Promotion edits that waiter's own entry, so it takes effect on the waiter's next poll with no message and no cooperation; asking an agent to stand aside instead loses to a slot that frees instantly (it did, once, with three agents all cooperating correctly). Only a queued worktree can be moved (`wt dev start --wait` first), the tier lasts exactly as long as that wait, and worktrees cannot promote themselves — this is the fleet call they are told to bring here.
- `wt agent send <target> "<text>"` — nudge a worktree, branch alias, or the `wt`/`dotfiles`/`manager` special sessions. wt chooses that target's active harness, or the configured primary when none is active, and cold-starts it. When `[harness] wt_session` is set, the `wt` session always uses that harness instead (see [configuration.md](configuration.md#harness--coding-agent-default)). `wt agent start <slug>` invokes a worktree's bundled start skill with the selected harness's native prefix. For a remote worker, use `wt remote agent start <slug>`.
- `wt agent ls --json` — the matching harness-neutral address book, including special sessions, active harnesses, selected harness, and selection source (`live`, `primary`, `pinned` for a `wt_session` pin, `unavailable`, or `remote-unavailable`). An inaccessible tmux registry fails closed rather than appearing empty.
- `wt claude ls --json` / `wt claude selftest` — Claude-only diagnostics. The deprecated `wt claude send` spelling delegates to `wt agent send` and cannot force Claude.
- `wt manager report [--ok|--warn|--err|--info] "<text>"` — surface a terse result on the TUI's attention feed (the palette's report-back channel).
- `gh` — PR state, merges (only when the human asked), CI.

### wt owns session addressing and delivery

Callers address every worktree and special slot through `wt agent send`; `wt
manager send` is the convenient manager alias. They never select a harness or
use a harness-private peer name, socket path, or tmux pane.
wt maps the canonical cwd and managed name to a stable conversation identity,
discovers a live process, and cold-starts it when absent. Tmux remains the
process and interactive UI host.

**A resume that stops on the resume-from-summary dialog is answered.** Claude Code asks, when it resumes a long conversation whose prompt cache has expired, whether to resume from a summary ("Resume from summary (instant, recommended)") or the whole conversation ("Resume full session as-is", which re-reads it and uses much more of the usage limit). Until someone answers, a message wt delivers only queues behind it. For two minutes after a session starts on `--resume` (F12, a send, an automation, a restart onto an update), wt watches the session's agent pane and, when all of this dialog's text is on screen with the cursor on one of its options, moves to the summary and presses Enter, then checks the dialog closed; a person attached sees it close. The summary keeps less than the full conversation: the session goes on from a summary of the earlier turns, so their detail is what the summary kept. Claude Code has no setting, flag or mod event that answers or turns off this dialog, so the screen is the only signal. It is the one dialog wt answers (see [architecture.md](architecture.md)); every other question, approval, trust or permission dialog stays the person's. Who started the session does not matter: the process that started it watches while it runs, a send watches while it waits for delivery, and the wt service checks every wt Claude session whose tmux session is under two minutes old, so a session `wt agent send` resumed from the CLI is answered after the CLI exits. Only one wt process looks and presses at a time (a lock per session), and at most three keys go to one Claude Code process, counted on its tmux pane, so every wt process shares the count and a new process starts again from zero.

**A cold start that finds a stuck session recycles it rather than failing.** A tmux session can exist with no live Claude process in it (a harness that never came up). tmux refuses a duplicate name, so the start adopts that session, creates nothing, and waits out the registration timeout — and so does every retry, which is why the failure used to be sticky and only `wt claude stop <slug>` cleared it. Now an *adopted* session that still hasn't registered after the full timeout is killed and recreated once (only if wt stamped it as this Claude slot; any other session is left running and the start fails), since by then no conversation can be at stake and the concurrent-creator race the adoption path exists for has already lost its whole window. A session this call genuinely created is not recycled: that is the harness failing to start, and recreating it reproduces the failure. The recycle never happens while a client is attached to the slot: the start fails, says a person is attached, and leaves the session running. That check runs again after the account helper, immediately before the kill. When the create itself fails but its reply was lost, a session found under the name is judged by its stamp: this slot's stamp counts as created, another slot's is refused and never attached, and an unstamped one is adopted. Either way the error quotes the pane, which is where a refusing harness explains itself and the only place that says so — the wrapper's `.err` file is empty in every observed instance, and `wt logs` is about destroy logs.

Messages are also **signed**: a send from inside a wt harness session is prefixed with that session's ID and slug (`[B4 eng-1234-thing] …`), from the `WT_AGENT` variable wt stamps at spawn. Agents used to be told to do this by hand, which is the kind of rule that gets forgotten precisely when attribution matters. A harness command (`/…` for every harness, `$…` for Codex, `@…` for OpenCode, `/skill:…` for Pi) is never stamped, whichever harness receives it, since a prefix would stop it being a command. Neither is a message that already opens with `[`.

## How a message reaches a session

wt uses each harness's native input boundary and keeps tmux as the visible,
surviving UI host.

Pi uses an embedded extension in its interactive process. Messages enter the
native follow-up queue, `/skill:` prompts expand normally, and compaction uses
the native compaction API. Each request pins the checkout and conversation UUID;
uncertain sends are never automatically repeated. See [Pi sessions](pi.md).

For Codex, wt wakes the exact tmux slot and queues ordinary messages and
`$skill` prompts by the authoritative thread
UUID. With the app-server daemon online it opens a short-lived local Unix
WebSocket, adds the message to Codex's durable FIFO, explicitly starts it when
idle, and disconnects. It never resumes or subscribes to the thread, so the TUI
remains the only owner of questions and approvals. Busy and blocked turns keep
the prompt queued. If the daemon is offline, `codex queue` writes the same
host-local queue. Codex writes a new thread's rollout only with its first
prompt, so a slot started without `resume` is identified later: wt stamps it
with the sole terminal-TUI conversation of that checkout and slot created since
the tmux session started, and only while the slot's pane runs the one Codex TUI
in that checkout (no other Codex process outside stamped slots runs there or
names it). A stamp that names another checkout's conversation, several new
conversations, a foreign Codex process, or no conversation with history on
screen fails at once with "Nothing was sent", so a retry is safe; resume the conversation from the session palette
so wt records its UUID. Only an empty new-conversation composer
(`Ask Codex to do anything`) accepts typed input without a UUID. Exact-thread
terminal input accepts either empty composer, including Codex 0.163's
`Ask a follow-up question`. A remote send runs on the remote host over SSH rather than
forwarding a socket. An uncertain add is reconciled by its client id and is
never blindly retried. A `/command` uses guarded tmux input instead: the app
server queue accepts it as user text rather than executing Codex's TUI command.
`wt codex selftest` checks the native queue surface without sending.

If a connection fails while reconciling a lost add reply, delivery stays
ambiguous even when the new failure happened before that connection wrote
anything. Once reconciliation finds the receipt, a later start failure retains
the accepted state (`queued-or-started`) and cannot trigger a second submission.

**Sandboxed callers.** wt inherits the caller's OS sandbox; launching a subprocess does not move it
onto the host. A Codex `workspace-write` session can edit repository files
while its effective policy keeps `.git` read-only. `git fetch` still writes
`.git/FETCH_HEAD`, so that policy requires the harness's supported host-execution
approval path. An allow rule authorizes that path; it does not make the
sandboxed attempt writable. Networking and additional writable roots are
separate settings from protected Git metadata.

Manager delivery also needs host-local sockets and Codex state. If `codex queue`
exits with its explicit embedded-app-server startup permission denial, wt reports
`message not submitted` and points to the host-execution approval path. It does
not elevate itself, change permissions, or fall back to typing. Unknown failures,
timeouts, and contradictory receipts remain ambiguous: inspect delivery before
retrying, because the message may already be queued. A PATH-alias warning alone
does not prove startup or delivery failed.

A fatal local-state SQLite `unable to open database file` error also explains
the supported host-execution path for sandboxed callers. It does not establish
a permissions cause or change delivery certainty: inspect delivery before any
retry. wt preserves the original diagnostic and never repairs or changes the
Codex state directory itself.

**wt's Claude Code mod is the first route.** Every Claude session wt starts
loads a small Claude Code mod named `wt`, embedded in the wt binary and written
to `<cacheRoot>/claude-mod/<content hash>/`, through `--plugin-dir` (which adds
to any `CLAUDE_CODE_PLUGIN_DIRS` the person set). The session is also given
`WT_CLAUDE_INBOX=<cacheRoot>/inbox/<tmux name>`. The mod submits each message
wt leaves there with Claude Code's own mod API, as the person's words, so it
keeps every property in the list below: an ordinary user turn with no paste
tag, slash commands run (wt asks the mod to run a command only when the
session lists it), the draft in the input box untouched, and a busy session
queues it. This is the route that works on Claude Code 2.1.339 and later,
whose binaries ignore `BUN_INSPECT` and so have no inspector socket.

The inbox protocol rests on atomic renames, so a message has exactly one
sender:

- wt writes `tmp/<id>.json` and renames it into `new/`. The mod looks every
  250 ms, claims a message by renaming it to `cur/`, and writes
  `cur/<id>.result` (`submitted`, `dropped`, `refused` or `error`).
- wt uses the mod only when its `ready` file was written after the live
  process started and within the last 20 seconds (the mod rewrites it every 5).
  Claude Code registers a process before it loads mods, so a send to a
  process younger than 15 seconds waits until then for `ready` before it
  falls back; a new worktree's first prompt is such a send.
- A message not claimed within 3 seconds is withdrawn by renaming it out of
  `new/`. Only when that rename succeeds does the next route send it.
- A claimed message is the mod's. A `dropped` result (after Esc Claude Code
  refuses work a mod starts until the person types) or a `refused` one means
  nothing was queued, and the next route sends it. With an `error` or no
  result, wt confirms against the transcript and otherwise reports the send as
  possibly submitted; it never sends it again.
- A message queued behind a running turn is reported delivered as soon as the
  transcript records it as queued. If the person then stops that turn with
  Esc, Claude Code drops what a mod queued, and wt does not send it again.
- Text starting with `/` that does not name one of the session's commands is
  not given to the mod, whose API cannot submit it as text.
- A message sent with `--steer` is marked `steer`, and the mod submits it
  with `wait: false`: Claude Code takes it into the running turn once the
  tool calls under way finish, where the model reads it before it answers,
  and interrupts nothing. Claude Code records it as queued at once and as a
  `queued_command` attachment when the turn takes it, and confirmation
  accepts either. A mod says in `ready` that it steers; one that does not
  (a session started before wt could steer) is not asked to, and the send
  queues and says so. Without the mod nothing can steer, so those routes
  queue as always.
- A `settings` message submits nothing: the mod answers it with what a
  restart would lose or change (the length of the unsent draft in the prompt
  box, the permission mode, the model, and how many permission rules and
  directories were granted for this session alone). `C` and the restart
  onto an update read it before ending a session; a mod says in `ready`
  that it answers one. A session whose mod does not is never restarted
  onto an update, and `C` closes it without the draft check, as before.

Use `--steer` for feedback that should shape work in progress, such as a
finding for a session deep in a long turn that would otherwise read it only
after finishing the work it changes. A new task belongs in the queue.

The route order is: the mod when its inbox is live, the inspector when its
socket exists, then the terminal. A session started outside wt, before this
version, or where the mod could not load has no live inbox; that is expected,
and `wt agent send` says so at info level. Managed settings with
`disableSideloadFlags` make Claude Code exit when given `--plugin-dir`, so wt
leaves the mod out for such a machine and records why in the inbox's
`disabled` file; `wt doctor` and `wt claude selftest` report it. Other
managed blocks on mods, and Claude Code versions without them, only mean no
`ready` file, and sends fall back. `WT_INSPECT=off` skips the mod and the
inspector alike.

Through the terminal, Claude records a paste longer than 800 characters or 3
lines inside `<pasted_content>` tags and tells the model it was pasted, and a
half-typed draft can be disturbed. wt does not use Ctrl+S to stash the draft
first: `capture-pane` cannot tell a draft from placeholder or suggestion
text, the stash has one slot that would overwrite the person's own, and
Ctrl+S on an empty box restores that stash into it. The app log records each
terminal send at info level (`Claude send was typed into the terminal`).

The inbox directory is `0700`, re-asserted on every send, for the reason the
inspector socket's is (see *Security* below): whatever can write there speaks
as the person. Inboxes of sessions that no longer exist are removed when wt
reaps inspector sockets.

The inspector route that follows serves sessions on versions before 2.1.339
that did not load the mod.

For Claude, wt submits the message **at the target session's own prompt**, in
its own process. Every Claude session wt starts is launched under
Claude Code's external Bun inspector is part of the Claude harness integration;
wt itself runs as a native Rust binary. Each Claude session wt starts receives
`BUN_INSPECT=ws+unix://<cacheRoot>/insp/<tmux name>.sock`, which exposes Bun's
inspector on a private 0700 socket; delivery connects there, walks the live
Ink/React tree to the prompt component, and calls the same `onSubmit` a
keypress would. The session's Bash commands must not inherit it: a child Bun
program (`claude --version`, `opencode --version`) would try to bind the same
socket and die with `EADDRINUSE`. wt also sets `CLAUDE_ENV_FILE` to
`<cacheRoot>/claude-bash-env.sh`, which Claude Code sources before each Bash
command and which unsets `BUN_INSPECT`; the shims in `<cacheRoot>/shims/`
cover other Bun programs Claude starts directly.

That gets four things at once:

- **It arrives as an ordinary user turn** — recorded `origin: {kind:"human"}`, `promptSource: "typed"` — not as peer-framed text carrying a "not typed by your user" preamble. That framing was not cosmetic: it made receiving agents stop and re-ask the human for approval on flows the human had already approved, which is the opposite of what a fleet is for.
- **Slash commands run**, because running one is exactly "submitted at the prompt".
- **A draft in the target's input box survives** — it is read, then re-asserted after the submit clears it, caret position included.
- **A busy target queues it** in Claude and runs it when the current turn ends, exactly as typing would. If Claude is asking the human a question or showing a permission dialog, wt holds the prompt in its serialized per-session queue and submits it only after the dialog closes.

The mechanism is ported from [unseamless-coop](https://github.com/micthiesen/unseamless-coop)'s fleet scripts. Its anchors are structural React props rather than minified names, so they survive Claude Code's minifier churn — but not an arbitrary restructuring. `wt claude selftest` (and the `messaging` banner in `wt doctor`) verifies them and says so out loud.

The route to the React root is a listener's bound `this`, and wt tries two: the terminal-resize listener (the Ink instance, whose `container` is the fiber root) and the stdin reader. Claude Code 2.1.330 moved the stdin reader out of the app component into a plain class with no fiber, which made every send to a new session fall back to typing until the resize route was added. The readiness probe picks whichever route reaches the prompt, and the submit uses that same route.

**Fallback.** If the mod did not take the message and the session has no socket (started outside wt, or before this feature), the socket is stale (the session restarted), or the prompt isn't reachable, wt falls back to typing into the pane — bracketed paste plus the submit keys. `WT_INSPECT=off` forces the fallback for A/B-ing a suspected regression. When `wt agent send` reports a successful terminal fallback, it also prints advice classified by the cause; stale shims receive a warning, while expected fallbacks remain informational.

The native message result carries the fallback cause with terminal delivery, so `wt agent send` can explain why it fell back. `wt doctor` also checks the cache shim directory. Two rules hold there:

- **Expected fallback is informational.** `WT_INSPECT=off` intentionally disables the mod and prompt injection; the CLI says so at info level. A send that did not use wt's mod prints one line saying why (the session never loaded it, managed settings left it out, Esc stopped the session, a `/` text that names no command); after it, a missing inspector socket adds nothing, since Claude Code 2.1.339 and later cannot open one. None of these is called a failure. A mod that is loaded and did not take the message within 3 seconds is a warning, in the CLI and the app log. Advice names `wt claude selftest` only where its verdict decides something: an unreachable prompt, where a `✗` there means this Claude Code version needs a newer wt.
- **A machine-level cause can affect every session.** Stale shims for `claude`, `codex`, or `opencode` in `<cacheRoot>/shims/` can interfere with managed harness launches; a stale Claude shim can also strip `BUN_INSPECT` from Claude sessions. `wt doctor` warns with the names and directory and recommends removing those stale files and starting a new wt-managed session. When a Claude send falls back because its inspector socket is absent, `wt agent send` checks the same directory and gives that machine-level advice before per-session guidance. Historical incident: a `claude` shim removed from the TypeScript implementation in `4eda658` remained on disk, and its diagnostics gave advice that could not fix the failure 374 times in one day. `wt claude selftest` checks live inspector readiness.
- **Fallback advice does not change delivery certainty.** A terminal fallback can still succeed and report the message as sent. A stale-shim warning identifies a machine-level repair, while per-session advice explains when direct delivery can resume; neither changes the result or retries the message.

One case has **no** fallback, because typing would be worse than failing:

- The submit was sent and went unacknowledged: closing the socket doesn't cancel it in the target, so typing the same text could double-submit. wt confirms against the transcript instead.

A session blocked on a human (`waiting`, e.g. AskUserQuestion or a permission prompt) is queued instead. The active sender keeps the cross-process session lock and polls the native registry with an interruptible async wait; a dialog that appears during injector readiness rejoins the same wait. This prevents the submit key from answering the dialog and keeps later senders serialized behind it. Interrupting the originating CLI or TUI fiber cancels its queued send and releases the lock. How long a send waits depends on who sent it. A prompt sent from the board, and wt's own wake to the manager for removed rows, give up once a Claude session has waited on a person for 5 seconds, and queue at most 90 seconds behind another message being delivered. The 5 seconds count from when the session is up, so a cold start does not use them. Either way nothing was sent and the reply says which. A send that fails before anything can have been submitted (the send lock, a session that could not be started, a slot stamped as another's, no harness selected, a Codex preparation that was refused, either limit above) is reported as not sent, and wakes and automation prompts try it again. Only a send that may have been submitted is ambiguous, and that one is never sent again. An error from the Codex, OpenCode or Pi adapters counts as ambiguous at whatever stage it failed. A CLI send and an automation fire wait up to 24 hours.

Entering a Claude session from the board creates the slot and attaches without waiting for the harness to register; only message sends wait for registration.

**Confirmation reads back as far as the send, not a fixed number of bytes.** The match is bounded in time (nothing older than the send counts), so the read has to be too. It wasn't: it reused the 64 KiB summary tail, and on a busy session the landed record scrolled out of that almost immediately. Historical measurement: one incident lost it after **124ms** because the next record was a large tool result. wt never resends on its own, so the cost lands on the sender, who is told the message isn't in the transcript and that a resend may duplicate. It duplicates. For a message that asks for an action rather than reporting one, that is a double execution.

**A message queued behind a busy turn counts as received.** Claude Code writes a queued prompt's user turn only when a turn takes it, often long after the 8-second confirmation window. It records a `queue-operation` `enqueue` entry with the exact text at once, and confirmation accepts that entry, so a send to a busy session reports `delivered: confirmed in its transcript` instead of an ambiguous result that invited duplicate resends.

**A pasted message is confirmed inside its tag.** A terminal send is a bracketed paste, and Claude records one longer than 800 characters or 3 lines as `<pasted_content id="…">`, the text, and a closing tag, in the user turn and in the queue entry alike, after anything already typed in the input box. Confirmation compares what is inside. Before wt 0.2.1 the opening tag counted as part of the text, so a pasted message longer than about 130 characters never matched and a send to an idle session failed as "not observed in the session" although the session had it.

**A slash command is confirmed too.** Claude records one as a user turn tagged `<command-name>/start</command-name>`, not as its text, and confirmation accepts that tag, so `wt agent start` reports a confirmed delivery. A command that leaves no record within the window reads `submitted: the session has not recorded it yet`, never a failure, because not every command writes one.

**Named sessions get an inspector too.** The socket is named after the tmux session, and named sessions such as `manager~manager` contain `~`. wt used to omit `BUN_INSPECT` for any socket path outside `[A-Za-z0-9/._-]`, so the manager always fell back to typing. `~` is a URL-safe character Bun accepts; a session started before this fix keeps typing until it is restarted.

**Security.** The inspector socket is an in-process code-execution surface for anything that can open it, and its only access control is the containing directory's `0700` mode (re-asserted on every use, since `mkdir`'s mode applies only at creation). The transport it replaced also required a capability token, so this is a real reduction in defense-in-depth — accepted because bun's inspector protocol has no auth layer to hook, and because anything running as this user can already reach the agent's files and credentials directly. `wt` validates the WebSocket handshake before running anything through it, so a different process squatting the path isn't silently trusted.

## Problems with wt

The manager is not a relay for reports about wt. Every session, the manager
included, reports what it hit itself with
[`wt mark --problem`](cli.md#wt-mark---problem), which records it and, where a
wt session is configured, sends it there. The manager passes on a report only
when the person asks it to.

## Filing new worktrees (opt-in)

`[manager] organize_new = true` has wt ask the manager to file the worktrees
you make with the board's `n` or `Ctrl+N`. Those start in the Inbox. About 10
seconds after one is created, and only if it is still there, the manager gets
one prompt:

```
[wt] <slug> ("<title>") is a new worktree made from the board, and it is in the Inbox. File it: read `wt section ls`, then run `wt section mv <slug> "<section>"` with the section its work belongs in, or with a new name when none fits (name it for the work, so related worktrees can join it). ...
```

The manager moves the row with `wt section mv`, into an existing section or a
new one, and the move appears on the attention feed like any section move made
outside the TUI. The prompt is wt's own rule, `wt.organize`
([automations.md](automations.md#filing-new-worktrees)): each worktree is
asked about once, the prompt is sent like any manager prompt (one at a time,
tried again while the manager cannot be reached, held while automations are
paused), and filing the row yourself first drops it. Worktrees made with `N`,
`wt new` or a handoff are not asked about: whoever made them usually placed
them. Off by default.

## Transient maintenance holds

Use [`wt hold`](cli.md#wt-hold) for a bounded resource window owned by one agent.
`wt agent send <target> --hold <id>` (also `wt manager send --hold <id>`) checks
the existing reference and sends its original scope, owner, event time and
deadline. Sending never extends the window. The recipient must run the embedded
`wt hold check <id>` before acting: native harness queues can deliver it after
release, expiry or replacement. A successful read with `active: false`, an
unknown ID, or a failed read grants no new hold. It is not proof a tool is healthy.

Set/release write state without sending messages. Release watermarks survive
expiry and prevent an older set from resurrecting a freeze. New active holds
cannot displace another active owner or silently extend the same owner's window.
Only operations conflicting with actual maintenance pause; unrelated work and
merges continue. Recheck resource existence and active execution rather than
waiting on retained sessions. Record checks owed during broken-tool repair.

This protocol does not retract prompts already accepted by a harness, parse
free-text freezes, or mutate work-status/merge gates. Ordinary messages and
acknowledgments carry no transient-hold authority. Native queue receipts still
describe delivery, not current applicability or execution.

## Lifecycle

The session survives wt restarts by construction (it lives on the wt tmux server) and is whitelisted from the orphan reaper like the other slots. It is not auto-spawned at boot: the first `m` / `wt manager` / send creates it. Keep its context lean. The playbook should mandate terse replies and periodic `/compact`; the durable fleet state lives in wt (statuses, PRs), never in the manager's conversation.
