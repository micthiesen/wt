# Philosophy

A single agent in a plain harness can now plan, write code, open pull requests
and run subagents. This page says how wt decides what to take on, what it adds
on top of that, where its boundary with the harness is, and how to tell
whether wt is still on the right side of it. [fleet.md](fleet.md) applies it to statuses and agency.

## How wt grows

wt started as a worktree list kept by hand. The question for each feature is
what an agent could do well there without removing what the person should be
involved in, not how to automate delivery from start to finish. A step is
automated once it has been done by hand and we know what good looks like, and
how much is automated follows what models are actually good at. Deciding what
to build, accepting production risk and answering to customers stay with the
person. A feature is added after a real annoyance and removed when it stops
earning its place: too many concepts is a bigger risk than a missing feature.

## The boundary

wt owns what is true about the work: each worktree's status, what it still
owes, its merge gate, merge edges, history, which stage a change has reached,
and the board that shows all of it. The harness owns how an agent runs:
spawning, messaging, steering, background work, context and permissions.

Where wt re-implements harness mechanics it competes with the harness vendors,
and it loses that race over time. Those parts should shrink as harnesses catch
up, and every few releases someone should check which ones can go (the
checklist below), removing the code and the instructions that explain it in
the same change.

## What wt adds

- **State outlives sessions.** Owed checks, wakes and gates are rows in wt's
  state database, not lines in a conversation. They survive compaction, a
  crashed session and a switch to another harness. The manager is one reader
  of that state, not where it lives: read from wt, not from memory.
- **It knows the pipeline.** "Owes a staging check once this deploys" or "wake
  one day after production" needs a tool that knows the project's stages,
  deploy probes and release flow. A generic harness has
  no way to say that.
- **Real isolation.** Each worker is a full session with its own checkout and
  its own dev-server slot, and the human can attach to it and take over. A
  harness subagent shares its parent's context and ends with it.
- **Harness neutrality.** Claude Code and OpenCode sessions sit on one
  board and use the same statuses, wakes and messages.
- **Visibility is a safety mechanism.** A coordinating agent once started a
  production-release worktree it had no business starting. The human caught it
  because a new row appeared on the board. With one agent behind a chat
  window, the first sign would have been a teammate asking why their release
  pull request had changed.
- **Less seeding.** Shared conventions and workflows (`wt status`, the owed
  list, the bundled skills) mean the human explains less per task.

That last point has a cost: protocol weight. Every rule agents must know is
context they carry. wt therefore prefers to put rules in the CLI, where they
cost nothing until they apply: errors that name the fix (a second-branch
`gh pr create` is refused with the two sanctioned routes), and next steps
printed at the point of use (`wt status`, `wt owed`). The worker protocol
(`skills/protocol.md`) loads only into the worktree sessions wt launches,
through each harness's own launch-time instructions, and versions with the
binary; the global instructions files carry a short pointer to it.

## What wt is not

- Not a harness. It runs no model, tool loop, permission system or context
  management, and decides no agent's question or approval. It passes on the
  answer the person gives on the board, and nothing else may give one: not a
  command, an automation, the manager or the phone page. The one dialog it
  answers itself, Claude Code's resume-from-summary prompt, is session
  lifecycle in the table below.
- Not a deploy or CI system. It reads deploy probes and check results; it
  deploys nothing and runs no pipeline.
- Not the tracker. Issues and their status stay in the team's tracker.
- Not a chat bus between agents. `wt manager send` is a narrow channel for
  cross-owner decisions, not a place for progress.
- Not the manager's memory. A fact only the manager knows is a fact wt lost.

## Where wt duplicates the harness

| mechanism | where | what would let wt drop it |
|---|---|---|
| message delivery and queueing | the mod inbox, inspector and terminal-typing routes, the per-session send lock | a supported way to queue a message into a named running session and get a receipt |
| steering (`--steer`) | the mod only (`wt agent send --help`) | supported input into a running turn |
| session lifecycle | tmux hosting, named conversation identities, cold starts, recycling stuck sessions, answering the resume-from-summary dialog, closing idle Landed sessions | addressable background sessions with stable ids that resume without a dialog |
| idle detection | reading session registries, tails and panes for busy, waiting and idle; the automation quiescence gate | turn-state events the harness publishes |
| the Claude Code mod | embedded in the binary, loaded with `--plugin-dir`, checked by `wt claude selftest` | the three rows above |
| restart onto updates | `[harness] restart_idle_on_update` | harnesses that update in place between turns |
| compacting before a close, and while idle | `[harness] compact_before_close` and `compact_idle`: wt asks Claude Code to run its own `/compact` and reads its hooks for the end; wt summarizes nothing itself. `compact_idle` exists because Claude Code's idle compaction left out 12 of 40 large idle sessions measured over six days | a harness that compacts a conversation as its session ends, or resumes a large one cheaply on its own |
| answering a prompt from the board | a second hook on Claude Code's `PermissionRequest` that waits beside the dialog and returns the person's answer; for a subagent's prompt and the choices a hook cannot express, one key pressed in the session after its screen is checked. Clearing ten sessions' prompts by entering each cost more than answering them | a supported way to list a running session's open prompt and answer it |
| the manager on a phone | `wt web`: one page that shows the manager's conversation and sends it messages through the delivery above; it answers no question or approval | the harness's own remote control, for a phone signed in to a different account than the machine |
| skills and instructions distribution | `wt skills`, rulesync and symlink awareness, the managed block, the worker protocol given at launch | one skill location and package mechanism shared by the harnesses; launch-time instructions for wt's sessions |

What stays wt's even then: which session belongs to which worktree, and the
record of what was sent to it.

## Health metric

Human interventions per worktree should fall over time while the
always-loaded protocol stays flat or shrinks. If the protocol keeps growing to
stop agents misusing wt, wt is turning into a second harness.

The worktree history already
records most interventions: a `message` with no `from` (a person sent it
through wt), a `status` with no `by` (a person asserted it), a `status`
whose `to` is `needs-human` (an agent escalated), and a `skill` with no
`by` (a person invoked a listed skill). Text typed into an attached session,
manual restarts and stale refusals are not recorded. There is no command for
the metric yet; until there is, count `created` slugs and those events per
week from the `worktree_events` table in the state database, read-only.

The count is only half of it. An intervention is evidence, and what it is
evidence of depends on its kind:

- **Confusion** (the human asks what a row means or why it shows something):
  the board or CLI was wrong, stale or unexplained. Fix what is shown.
- **A nudge or a correction** (the human tells an agent to continue, or to do
  it differently): the fix belongs in the CLI, an automation or a skill, in
  that order, before the always-loaded protocol.
- **A relay** (the human carries a fact between sessions or tools): state wt
  should hold.
- **A decision or new direction** (taste, product, a one-way door): this is
  the human's work, and wt does not try to remove it. Its job is that the
  decision arrives once, with what is needed to make it.

So the number that should fall is the first three kinds. The repository's
`interventions` skill (`.agents/skills/interventions`) reads the
interventions from wt's record and the session transcripts, classifies them,
and keeps a ledger of what was changed and whether the pattern came back.

## Review every few releases

1. Always-loaded size: lines and bytes of `skills/instructions.md` and
   `skills/protocol.md` against the last review. Their budget tests
   (`crates/wt-skills/src/bundle.rs`, `crates/wt-harness/src/protocol.rs`)
   are ceilings, not targets.
2. Bundled skill sizes: `wc -c skills/*/SKILL.md`, and which grew.
3. Interventions per worktree over the last 30 days, as above, read with the
   `interventions` skill.
4. Each row of the duplicates table: can every supported harness do it
   natively now? If so, delete wt's copy and the comments and instructions that
   explain it in one change.
5. Each rule in the worker protocol, the instructions block or a skill that
   exists to stop agents misusing wt: can the CLI refuse the misuse, or print
   the fix where it happens, instead? Move it there and delete the rule.
6. Each feature and concept: is it still used, and worth what it costs to
   learn? Remove one that has stopped earning its place, with its comments and
   instructions, in one change.
