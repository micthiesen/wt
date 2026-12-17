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
flag.

## Cheat sheet

```text
wt ls [--json] [--fresh]               # rows with PR, status, issue links; --fresh rereads every checkout
wt new <ID> [title words…] [--base <branch>] [--gh <n>]
wt new <ID> --attach                   # check out the id's existing branch
wt new <ID> --slug <s> --brief <file> --section <name> -m <note> --start   # launch a task in one step
wt agent start <slug>                  # start a worktree's agent with the start skill
                                       # --model fable|opus (here or with wt new --start): only when the user names a model
wt agent send <slug|wt|dotfiles> <text…> # the manager: `wt manager send`; --steer: into the running turn
wt --repo <name> <command…>            # another repository of the user config; its worktree is `B4@name` to agent send
wt section mv <slug>… <section>        # section is LAST; `-` is the inbox
wt edge <from> before|enables|conflicts <to> [--blocks] [-m why]
wt restack [<slug|branch>]
wt restack prune-backups [--days <n>]   # delete old backup/restack-* branches
wt merge [slug] [--cancel]             # arm merge-when-ready
wt babysit [--slug <s>] [--stop]       # this agent holds the merge until it lands (the babysit skill runs it)
wt status ready --risk <r> --blocked-on "<why>" --until <cond>… [--then "<prompt>"]   # a gate that clears itself
wt wait [--any] <cond>… [--timeout 30m] # block here until it holds: CI, a bot review, the merge queue
wt wake <cond>… -m "<what to do then>" # for what outlives the session: wake it then; end the turn
wt watch [--all]                       # what is waiting; cancel <id>…, check <cond>…
wt follow [<link>] [--rm]              # be told what happens at a link (a chat thread); a link the person pastes is followed already
wt owed [--all]                        # what this worktree (or every one) still owes
wt done [<id>|staging|production] -m "<evidence>"   # close it; --again <cond>… puts it off; a check another service keeps: the command wt owed prints
wt history [slug]                      # what happened to a row, removed ones too
wt mark --stamp <name> [--slug <slug>] # give the row a review stamp by hand (a harness that reports no skill uses)
wt mark --problem "<command, output, expected>" # wt or a tool wrong, confusing or missing something: report it once; reaches the wt session where one is set up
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
- **Waiting.** Never sleep, poll or set a harness timer for something wt can
  observe. `wt wait` blocks while you drive what resolves within about an
  hour; for what outlives the session, `wt wake` it and end the turn
  (when the person asked to be told, `-m` says what to tell them, and you
  tell them when woken), `--until` it when it is a merge gate. Conditions are one argument each and all must hold: a time
  (`3h`, `17:00`); this worktree (`merged`, `staging`, `production`, `ready`,
  `green`, `verified`, `closed`); its open PR, no number needed (`settled`:
  checks passed or failed, `reviewed`, `evicted`); `pr:3806`,
  `pr:3806:production`; `wt:<slug>:merged`; `release:production`;
  `check:<id>=<arg>`. All but a time take a delay (`green+1h`). `--help` has
  the exit codes, and
  `wt watch check <cond>…` says what a condition means here before you set
  it (`staging` and `production` mean deployed only where the repository
  has a deploy probe, otherwise landed on that stage's branch). Write
  `pr:3806`, never `#3806`: the shell reads `#` as a comment. When
  `wt wait` exits 1 because it could not tell (GitHub unreachable or its
  budget low), run the same wait again, which paces its own reads, rather
  than reading GitHub around it. `--slug <slug>` sets a watch for another
  worktree.
- **One PR per worktree.** A worktree carries one branch and one PR; wt
  tracks only the recorded branch, so it refuses a second (`gh pr create`
  from another branch, `git checkout -b`) and names the routes: `wt new`
  before this PR merges, `wt next` after. A worktree that was on another
  branch whose PR is open cannot be removed until `wt new <branch>` adopts
  that branch; `wt status --json`, `wt ls --json` and `wt fleet` list such
  branches as `other_prs`.
- **First push.** If `git push` says the upstream branch does not match the
  current branch, run `git push -u origin HEAD`. Never push to the
  `HEAD:<trunk>` it suggests.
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

- Status and coordination: `status`, `owed`, `done`, `wait`, `wake`, `watch`, `history`, `mark`,
  `fleet`, `manager`, `hold`, `edge`, `guide`, `automations`
- Worktrees: `new`, `next`, `orphans`, `restack`, `merge`, `ls`, `rm`,
  `clean`, `open`, `doctor`, `logs`, `base`, `issue`,
  `section`
- Agents and servers: `agent`, `dev`, `perf`, `claude`, `auth`,
  `controller`, `events`, `stages`
- Setup: `init`, `skills`, `install`, `update`, `rollback`, `version`

## User Instructions

$ARGUMENTS
