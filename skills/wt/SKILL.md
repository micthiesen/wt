---
name: wt
description: >-
  Drives the `wt` worktree CLI: create, list, remove and message worktrees and
  their agents, arm auto-merge, stacked PRs, restacks, sections and merge
  edges, and wait for a time, merge, deploy or release. Use when the user
  mentions wt, a worktree, stacking, restacking, auto-merge or being told or
  woken when something happens.
targets:
  - '*'
---
# wt

`wt` keeps many Git worktrees in flight, one branch and coding-agent session
each, on a TUI board (`wt` alone) and a CLI. Every subcommand runs
non-interactively outside a TTY. Check `wt <command> --help` before guessing a
flag. Invoke `wt` by name so session shims apply.

## Cheat sheet

```text
wt ls [--json] [--fresh]               # rows with PR, status, issue links; --fresh rereads every checkout
wt new <ID> [title words…] [--base <branch>] [--gh <n>]
wt new <ID> --attach                   # check out the id's existing branch
wt new <ID> --slug <s> --brief <file> --section <name> -m <note> --start   # launch a task in one step
wt agent start <slug>                  # start a worktree's agent with the start skill
                                       # --model fable|opus (here or with wt new --start): only when the user names a model
wt agent send <slug|wt|dotfiles> <text…> # the manager: `wt manager send`; --steer: into the running turn
wt section mv <slug>… <section>        # section is LAST; `-` is the inbox
wt edge <from> before|enables|conflicts <to> [--blocks] [-m why]
wt restack [<branch>]
wt restack prune-backups [--days <n>]   # delete old backup/restack-* branches
wt merge [slug] [--cancel]             # arm merge-when-ready
wt babysit [--slug <s>] [--stop]       # this agent holds the merge until it lands (the babysit skill runs it)
wt status ready --risk <r> --blocked-on "<why>" --until <cond>… [--then "<prompt>"]   # a gate that clears itself
wt wait [--any] <cond>… [--timeout 30m] # block here until it holds: CI, a bot review, the merge queue
wt wake <cond>… -m "<what to do then>" # for what outlives the session: wake it then; end the turn
wt notify <cond>… [-m "<text>"]        # tell the person then
wt watch [--all]                       # what is waiting; cancel <id>…, check <cond>…
wt owed [--all]                        # what this worktree (or every one) still owes
wt done [<id>|staging|production] -m "<evidence>"   # close it; --again <cond>… puts it off
wt history [slug]                      # what happened to a row, removed ones too
wt mark --stamp <name> [--slug <slug>] # give the row a review stamp by hand (a harness that reports no skill uses)
wt mark --problem "<command, what it did>" # report a broken tool or environment; kept for wt doctor, needs no worktree
wt next [branch] --title <outcome> [--issue <ID>|none] [--gh <n>|none]
wt orphans                             # your open PRs no worktree row tracks, with the adopting command
wt issue [slug] [--gh <n> | --clear-gh | --read]
wt title [title…] [-w slug]          # show, or set any but a person's title
wt rm [slug] [--keep-branch]           # deletes the branch by default
```

## Rules

- **Worktree IDs.** `B4` (your own is `$WT_ID`, `wt ls` lists them) names a worktree in notes and messages, and `b4` or `B4` works anywhere a slug does.
- **Naming a new worktree.** Lead with the tracker id:
  `wt new ENG-1953 --slug calendar-week-view`. Pass the id, never a URL. The
  tracker supplies the title, which the worktree's agent replaces with its
  outcome (`wt title`). Title words after the id
  (`wt new ENG-1953 Fix calendar`) set the first title; a bare id gets a
  random slug suffix (another worktree for that id). Without an id, the words
  alone make the slug and title. Write title words in sentence case.
  `wt title` shows or sets the title; nothing generates one. With `[issue_tracker] prefix` set, only
  that prefix may lead; a GitHub issue never names a worktree, so pass it as
  `--gh <n>` next to a slug.
- **Stacking.** `--base <branch>` on `wt new` stacks the new worktree on that
  branch; `wt base` shows or edits the record. After a parent lands or trunk
  moves, run `wt restack`, never a plain `git rebase`: the parent's commits
  are in trunk under new SHAs. `wt base` reading trunk after a parent lands
  does not mean the commits were replayed. On a conflict, use the `/restack`
  skill. The TUI's `S` restacks every stack no agent is working in and hands
  one it cannot finish to its agent with `/restack` (never one whose origin
  has someone else's commits). Before discarding commits by hand, prove they landed
  (`git cherry origin/<base>`; `+` lines need a subject match against the
  base's log).
- **Merging.** Use `wt merge`, never `gh pr merge --auto`: only `wt merge`
  enqueues on a merge-queue base, and gh's error there looks like a
  permission problem that isn't one.
- **Waiting.** Never sleep, poll or set a harness timer for something wt can
  observe. While you are driving something that resolves within about an
  hour (CI, a review bot round, the merge queue, a dev server), stay in the
  session and block on `wt wait <cond>…`: prefer a background command; where
  the harness caps foreground commands (Claude Code caps them at 10 minutes),
  pass `--timeout 9m` and run it again on exit 124. `--any` returns when the
  first condition holds and says which; exit 0 held, 124 timed out
  (`--timeout`, default 30m, at most 24h), 1 could not tell or can no longer hold.
  On 1, read the reason: when it could not tell (GitHub unreachable or its
  budget low), run the same wait again, which paces its own reads, rather
  than reading GitHub around it. It judges the conditions in its own process, so it works with
  no board or wt service running, and stores nothing. It wakes on changes to wt's state, the
  events snapshot and origin's refs, with timers only as a backstop. For what outlives the session (a
  deploy, a release, a time hours or days away, another worktree's merge),
  `wt wake` it and end the turn; `wt notify` it when the person asked to be
  told, `--until` it when it is a merge gate. Conditions are one
  argument each and all must hold: a time (`17:00`, `5pm`, `3h`,
  `"tomorrow 09:00"`); this worktree (`merged`, `staging`, `production`,
  `ready`, `green`, `verified`, `closed`); its open PR (`settled`: checks
  passed or failed, `reviewed`: the review bot finished the current head,
  `evicted`: the armed merge was dropped, with GitHub's reason when it gave
  one); a pull request (`pr:3806`,
  `pr:3806:production`); another worktree (`wt:<slug>:merged`,
  `wt:<slug>:gone`); the next release (`release:production`); a configured
  probe (`check:<id>=<arg>`). All but a time take a delay that must hold
  unbroken: `green+1h`, `release:production+24h`. Write `pr:3806`, never
  `#3806`: the shell reads `#` as a comment. `wt watch check <cond>…` says
  what a condition means here before you set it; `staging` and `production`
  mean deployed only where the repository has a deploy probe, otherwise
  landed on that stage's branch. `--slug <slug>` sets one for another
  worktree. wt's engine evaluates watches (`wt wake`, `wt notify`,
  `--until`): the wt service, or an open wt board when the service is off.
  None fires while neither runs; the commands say when that is. A wake delivered after the worktree's
  own work landed stays owed until `wt done <id> -m "<evidence>"` closes it.
  `wt owed` lists what a worktree owes (gate, checks per stage, steps), and
  anything but a gate keeps it from cleanup; a notification about a landed
  worktree outlives it.
- **One PR per worktree.** A worktree carries one branch and one PR. Never
  `git switch -c` or `git checkout -b` inside it to open a second PR, and
  never `gh pr create` from a branch other than its own: wt tracks only the
  recorded branch, so another PR's checks, conflicts and reviews go unseen.
  wt enforces it. `gh pr create` is refused when the current branch is not the
  recorded one or that branch already has an open or merged PR, and in the
  main checkout unless `--head` names a worktree's branch or a base branch
  (a release PR). A worktree
  that was on another branch whose PR is open, or that GitHub has not answered
  for, cannot be removed until that branch has its own worktree
  (`wt new <branch>` adopts an existing branch). `wt status --json`,
  `wt ls --json` and `wt fleet` list such branches as `other_prs`.
- **More work.** Commit it to this PR unless it must land as its own. Before
  this PR merges, its own PR is a new worktree, `wt new <slug>`, with
  `--base <this branch>` only when it needs this branch's commits (the
  `handoff` skill writes its brief and starts its agent). After the merge, run
  `wt next --title "<outcome>"` here instead of a new worktree or a hand reset,
  then push as below; a fix for a check that failed after the merge goes there
  too, the check kept owed until it passes on a deploy with the fix.
  `--issue <ID>` alone takes the tracker's title. When a new worktree must
  not merge yet, such as a removal that waits a release, gate it there:
  `wt status <state> --blocked-on "<gate>" --until <condition>`. A status
  change keeps a merge gate; `--unblock`, its `--until` watch, `verified` or
  `dropped` clears it and a new gate replaces it. A gate set on `todo` says
  why work has not started, and the status that starts the work clears it.
  A gate you inherit (from a handoff, `wt next` or another owner) is not a
  human's until shown to be: recheck whether it still holds, and if wt can
  observe its end, arm `--until <condition>` so it clears itself.
- **First push.** If `git push` says the upstream branch does not match the
  current branch, run `git push -u origin HEAD`. Never push to the
  `HEAD:<trunk>` it suggests.
- **Rift backend.** Under `[backend] kind = "rift"` each worktree is a separate
  clone with its own stale remote refs, which `wt doctor`'s sync column also
  reads. Run `git fetch` in that worktree before any ahead/behind or
  `origin/<base>` comparison.
- **Sections.** Sections are the human's grouping. Write them to record a
  grouping decision you were part of, never to tidy the board.
- **Cleanup.** The human sweeps merged worktrees. Never suggest `wt clean` or
  `wt rm` or list cleanup candidates; run them only when asked or to undo a
  worktree you created by mistake. `wt rm` refuses dirty or unpushed work,
  and a worktree whose dev `stop_command` fails. Report what would be lost
  (with a failing stop hook: whatever it cleans up) and pass `--force` only
  after the user says to discard it; a request to remove the worktree is not
  that.

## Index

- Status and coordination: `status`, `owed`, `done`, `wait`, `wake`, `notify`, `watch`, `history`, `mark`,
  `fleet`, `manager`, `hold`, `edge`, `guide`, `automations`
- Worktrees: `new`, `next`, `orphans`, `restack`, `merge`, `ls`, `rm`,
  `clean`, `open`, `doctor`, `logs`, `base`, `issue`,
  `section`
- Agents and servers: `agent`, `dev`, `perf`, `claude`, `codex`, `remote`,
  `auth`, `controller`, `events`, `stages`
- Setup: `init`, `skills`, `install`, `update`, `rollback`, `version`

## User Instructions

$ARGUMENTS
