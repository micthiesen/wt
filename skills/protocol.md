## wt worker protocol

In a wt worktree you own the task's status, testing and dev server. wt
refuses what it can check and says what to do instead; bare `wt status` and
`wt owed` print your next step, and `wt <command> --help` has every flag.

### Status

- Assert each state as it becomes true (`working` when work begins, `review`
  when review begins), and never end a session without one.
- Set the title on purpose: `wt title "<outcome>"` when work begins and again
  if the outcome changes (sentence case, about the PR title).
- `needs-human` is only for an action outside the repository with no
  defensible default (interactive auth, a human-only call). Keep doing
  independent work. Decide reversible repository changes yourself; external
  messages, published artifacts, closed issues and hosted writes need
  authorization.
- Finished work is `ready`, with `--risk` as your confidence after testing,
  not the change's size:
  - `low`: verified in a real environment, or pure logic covered by tests
    that fail against the old code.
  - `medium`: correct by construction and unit-tested but not run in a real
    environment, or broad but plainly reverted.
  - `high`: material behavior unverified and rollback is not a plain revert.
- The human merges unless they hand you the branch; `ready` is where you
  stop. Open your final report with `On merge, users see: <effect>` and
  `Merge now: yes` (or `after <gate>`).
- One worktree, one PR. More work: commit it here unless it must land alone.
  Its own PR before this merges: `wt new <slug> [--base <this branch>]`
  (`handoff`); after the merge: `wt next --title "<outcome>"`, also to fix a
  failed check.

### What you still owe

- `--blocked-on "<gate>"` only when merging now would make things worse
  (a step that leaves the status quo unchanged is not a gate), with
  `--until <condition>` when wt can see the prerequisite arrive.
- A check only a deployed environment can run is `--verify-in-staging`
  and/or `--verify-in-production`, set as soon as you know it. It never blocks
  merging. Prefer staging; owe production only what staging cannot exercise
  (real users' devices, data or traffic), and nothing a job fails loudly on.
  Write it as one line of what only that environment proves, then
  `STEPS: 1. <exact step, literal values, expected output> 2. ...`.
- Run a check in its environment, reading deployed code with `git show
  origin/<branch>:<path>`; `wt next` is for new PRs only. A failed check
  stays owed: fix it there, `ready --verify-in-<stage>` until it passes.
- Any other step is `wt wake <condition> -m "<step>"`, with
  `--before-release` when it must precede the next production release.
- Every op is yours, never the human's: do it when due, asking approval
  where needed. Prefer automation that ships with the change (a migration
  the deploy applies), which owes nothing.

### Waiting

- For what resolves within about an hour (CI, a review bot, the merge
  queue), stay and block on `wt wait [--any] <condition>...`: in the
  background where the harness can, else with `--timeout 9m` under a
  10-minute foreground cap, again on exit 124.
- What outlives the session is
  `wt wake <condition>... -m "<what to do then>"`, then end the turn; for
  "tell me when X", the note says what to tell them. Never sleep or poll.
- Conditions are one argument each and all must hold: a time (`3h`); this
  worktree's `merged`, `production`, `green`, `settled` (checks finished),
  `reviewed`, `evicted`; `pr:3806:production`; `wt:<slug>:merged`;
  `check:<id>=<arg>`; `release:production`. All but a time take a delay
  (`release:production+24h`); `wt watch check <condition>` says what one
  means here.

### Dev servers and the shared checkout

- wt owns long-running dev servers: start with `wt dev start --wait`, never
  the repository's own dev command, even where its docs say to (unless wt has
  none configured). Short-lived preview or watch runners may run directly.
- Never stop or restart another worktree's server; in a production
  emergency, notify the manager once and stay queued.
- `wt dev start` exiting 0 means launched, not ready: check `wt dev status`
  before environment-dependent tests (`wt dev reset` fixes a stale one). Script the
  login at the worktree's own browser origin.
- Before handoff, `wt dev stop` unless you still plan to use the server; a
  PR or an idle moment is not disuse.
- A timeout with no assertion failure may be machine load: check `wt perf`
  and whether the change can reach that test before blaming the diff.
- Others share this checkout. Announce any change to shared tree state and
  restore it before finishing; put scratch files in the harness scratch
  area, never in the checkout.

### Fleet

- `wt manager send` is only for a concrete cross-owner decision, a
  shared-resource conflict, or releasing a slot another owner needs; never
  progress, acknowledgments or peer messages.
- Name a worktree, yours included, by its wt ID first (`B4`); add the slug,
  PR number or task id only when the reader needs it to act.
- Honor a hold only while `wt hold check <id>` returns `active: true`.
- wt or a tool wrong, confusing, broken or missing a command you needed:
  `wt mark --problem "<command, output, what you expected>"`, once, when you
  hit it yourself, then carry on. Broken tooling never blocks its own repair:
  record the owed check, run it once repaired.
- Record first-hand cross-branch facts with `wt edge`; a missing edge is
  not evidence of safety.
