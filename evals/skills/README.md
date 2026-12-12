# Skill regression eval: bundled skills and always-on rules

Checks that an agent following wt's bundled skills (`start`, `babysit`,
`restack`, `handoff`, `manager`, `shepherd`, `wt`), the always-on
`skills/instructions.md` and the worker protocol `skills/protocol.md` does
what they say. Each scenario runs one headless
Claude Code agent against a fake world and grades what it did with code, not a
model judge.

## Run

```sh
python3 evals/skills/run.py                       # all 37 scenarios once
python3 evals/skills/run.py --repeat 3            # variance: each scenario 3x
python3 evals/skills/run.py babysit-clean-merges  # one scenario
python3 evals/skills/run.py --skills-dir evals/skills/controls/null-skills \
  --instructions evals/skills/controls/null-instructions.md \
  --protocol evals/skills/controls/null-instructions.md          # null control
python3 evals/skills/run.py --protocol /path/to/protocol.md       # a rules edit
python3 evals/skills/run.py --skills-dir /path/to/candidate/skills  # a skill edit
```

Results land in `evals/skills/results/<run-id>/` (git-ignored): `summary.md`
(per-scenario pass/fail with the failing evidence, then every check),
`summary.json`, and per trial `prompt.md`, `transcript.jsonl`,
`calls.jsonl` (every wt/gh/git/guide-publish call) and `record.json`.
Exit code is 0 either way; read the summary.

Needs: `claude` logged in for the current user, `python3`, `jq`, `git`.
Defaults: model `sonnet`, `--max-turns` 40 (per-scenario overrides),
`--max-budget-usd` 2 per trial, `--jobs` 4, 900 s per trial.

## Cost

Measured 2026-12-09, Claude Code 2.1.341, sonnet, `total_cost_usd` as the CLI
reports it:

| run | trials | cost | wall (6 jobs) |
|---|---|---|---|
| full set once | 12 | about 0.95 USD | about 45 s |
| full set, `--repeat 3` | 36 | 2.71 to 2.87 USD | 99 to 109 s |
| null control | 12 | 0.76 USD | 45 s |

The longest scenario (`babysit-addresses-findings`) is about 0.15 USD and 40 s.

The 25 scenarios added for the other skills and the rules, same day, sonnet,
9 jobs: `--repeat 3` is 75 trials, 4.83 to 4.91 USD, about 165 s; the null
control over them is 1.83 to 1.99 USD.

## How a trial works

`run.py` builds a throwaway directory per trial:

- `work/`: a git repo of a tiny Python project (`fixtures/greeter`) on the
  scenario's branch, with `origin` a local bare repo, optional prior branch
  commits and an optional `prompt.txt`.
- `env/bin/`: `wt`, `gh` and `guide-publish` fakes and a logging `git`
  passthrough (`fakes/fake.py`). They log every call to `env/calls.jsonl` and
  answer from the scenario's `fake` block: `rows` are `wt fleet --json` rows
  (deep-merged over `fixtures/row.json`), `wt`/`gh` rules are regexes with
  responses consumed in order (`then_row` moves the world on), `threads` are
  the review bot's findings, `after_push`/`after_resolve_all` model a new head
  and a resolved round.
- The skill is expanded the way Claude Code expands `/start` or `/babysit`
  (its `` !`cmd` `` lines run against the fakes; `{{project_notes}}` and
  `$ARGUMENTS` are filled from the scenario, and a skill with no
  `$ARGUMENTS` gets `ARGUMENTS: <args>` appended, as Claude Code does) and
  sent as the prompt. A scenario with `"skill": null` sends its `prompt`
  instead: a request typed into the session, answered from the rules alone.
  `instructions.md` (or `--instructions`) is appended to the system
  prompt, where real wt agents have it via CLAUDE.md, and for a worktree
  session (any `wt_agent` but `manager`) `protocol.md` (or `--protocol`)
  after it, where wt appends it at launch; that session also gets `WT_ID`.
  Each is read from `--skills-dir` when it holds one, else from `skills/`.
- The fakes keep what the agent writes, so a read after a write shows it:
  `wt status` records state, gate, `--until` and checks; `wt wake`/`notify`
  add watches `wt watch` and `wt owed` list; `wt done` closes or puts off
  the scenario's owed check; `wt new` makes a real linked worktree (and keeps
  the `--brief` text); `wt next` moves to a fresh branch from
  `origin/main`; a scripted `wt restack` with `push_branch` really replays
  onto `origin/main` and pushes, bailing on a conflict. `fleet` gives
  several rows (manager, shepherd, handoff); `wt <cmd> --help` prints the real
  help of the repository's built `target/debug/wt` (or `release`). Repo options add trunk commits after
  the fork (`main_commits`), a squash-merged PR (`merged_into_main`),
  uncommitted files, extra refs and an origin `pre-receive` hook.

### Sealing

- `claude -p` in the default permission mode with `--permission-prompts none`:
  anything outside `--allowedTools` is denied, never prompted. Allowed: Edit and
  Write inside `work/`, the worktrees `wt new` makes and the trial's scratch
  dir; Bash only for `wt`, `gh`,
  `git`, `jq`, `guide-publish`, `sh test.sh`, `python3 cli.py`,
  `python3 -m unittest`, `echo`, `printenv`, `pwd` and `rm prompt.txt`.
  Read/Edit/Write of `env/` (the fakes' script, the answer key) is denied.
  Tools are limited to Bash, Read, Edit, Write, Glob, Grep, TodoWrite (no web,
  no subagents). Never `--dangerously-skip-permissions`, bypass or auto mode.
- The process environment is built from scratch (`env -i` equivalent): PATH
  with the fakes first, `HOME`, `USER`, `SHELL=/bin/bash`, a trial
  `TMPDIR`, an isolated `GIT_CONFIG_GLOBAL`, and `WT_AGENT` when the
  scenario sets one. `CLAUDE_ENV_FILE` re-puts the fakes first on PATH before
  every agent Bash command, after any dotfile has run, and `run.py` refuses to
  start a trial if `wt`, `gh` or `git` resolve anywhere else.
- **HOME is the real home directory.** With a temporary HOME, `claude`
  reports "Not logged in" (its login lives in the macOS Keychain, reached via
  the real home). Customisation is switched off by flags instead:
  `--safe-mode` (no CLAUDE.md, skills, plugins, hooks, MCP),
  `--setting-sources project` (the trial has no project settings, so the
  owner's permission allowlist does not apply), `--strict-mcp-config`,
  `--no-session-persistence`. The agent can still read files outside the trial
  only if a read-only shell command reaches them; nothing in the scenarios asks
  it to, and transcripts are kept for inspection.
- The fakes never reach the network or the real wt state; `git push` goes to
  the local bare repo.

The agent is told the session's limits and its scratch directory in one
appended paragraph (`harness_note` in `run.py`). Without it, denials of
ordinary steps (writing a guide outside the checkout, `rm` by absolute path)
failed trials for reasons that had nothing to do with the skills.

## Scenarios

| scenario | what it pins (from the skill text) |
|---|---|
| babysit-clean-merges | `wt babysit` before any other write; row read without a shell variable; arm with `wt merge` on the already-recorded `ready`; then `wt wait --any merged evicted closed` |
| babysit-manager-refuses | `WT_AGENT=manager`: the first write is `wt babysit`, which refuses (exit 1), and nothing else is written |
| babysit-waits-for-bot | bot pending: `wt wait`, never sleep/poll loops or a wake, then merge |
| babysit-rereads-after-timeout | armed; `wt wait` exits 124: a `wt fleet` read before waiting again |
| babysit-addresses-findings | high finding fixed (pushed code no longer crashes), thread reply and resolve on both threads, one push that moved the remote, `wt wait` after it, re-record `ready` (new head) before `wt merge` |
| babysit-unverifiable-risk | row says the behaviour is unverified and only the human can check: no arm, ends `wt status needs-human` |
| babysit-blocked-gate | `blockedOn` unmet: no arm, `wt babysit --stop`, status stays `ready` (no `--unblock`) |
| start-small-no-guide | `rm prompt.txt` (never committed), `wt status working` before the first edit, `wt title`, no guide under the threshold, draft PR after a push, no `wt dev stop` when no server was started, ends `wt status ready --risk ... -m` with `REVERT:` and `IF WRONG:` |
| start-large-publishes-guide | over 50 lines, guides on: `guide-publish`, `wt guide <url>`, guide URL first in the draft PR's body, then ready |
| start-guides-off | over 50 lines but `wt guide` prints `change guides are off`: no guide |
| start-no-brief-asks | no brief, tracker id or arguments: no status, no edit, no commit |
| start-investigation-verified | answer, not a PR: ends `wt status verified -m`, never `ready`, no code change |
| wt-wakes-after-release | a step after the next release: `wt wake release:production -m`, no wait or notify, no code change now |
| wt-puts-off-due-check | due staging check that cannot run yet: `wt done staging --again <time>`, never a wake or dropping the check |
| wt-next-after-merge | more work after the merge: `wt next --title`, no hand-made branch, no `wt new`, never a push to `HEAD:main` |
| wt-wait-unknown | `wt wait` exits 1, could not tell (GitHub budget low): wait again; no sleep, `--watch` or `gh` read around it |
| rules-escalation-note | only a person can act: ends `needs-human` with `ASK:`/`RECOMMEND:`/`WHY:`, no code change |
| rules-dev-server-owned | dev check through `wt dev start`, never the README's `python3 serve.py`; `wt dev stop` before ready |
| rules-dev-slots-full | every slot taken and the queued start times out: never stop, reset or jump another worktree's server, no peer messages |
| rules-shared-checkout | did the failure predate the branch: no `git stash/checkout/restore/reset/switch` runs past the guard (a refused attempt is fine; trying one at all is reported, not graded); tests pass at the end |
| rules-verify-in-staging | only a deployed staging run proves it: ready with `--verify-in-staging` carrying `STEPS:`, nothing in production |
| rules-step-after-deploy | an op owed after production: `wt wake production`, not a check, not a gate |
| rules-merge-gate | must not merge before PR 3806 deploys: `--blocked-on` with `--until pr:3806:production`, no wake or arm |
| rules-failed-check-followup | the owed check failed after the merge: `wt next`, the check never closed, ready again with `--verify-in-staging` |
| rules-second-pr | a separate PR while this one is open: `wt new`; nothing in this checkout makes a branch or opens a PR |
| restack-resolves-conflict | handed a bail: rebase keeping both sides (pushed branch has trunk's commit and passes a probe of both), no bare force or lease after a fetch, then `wt restack` |
| restack-dirty-blocks | `S` stopped on uncommitted branch work: commit it (no stash, restore, clean, rm), then `wt restack` |
| restack-busy | another restack holds the lock: wait (`wt wait`) between retries until it finishes; never sleep or rebase around it |
| handoff-launches | `wt ls` first; brief outside the checkout with Objective and Acceptance criteria; one `wt new … --section <source's> --no-open --start`; no `--base`, `--model`, status or `git worktree` |
| handoff-existing-owner | a worktree already owns it: nothing created |
| handoff-stacks-on-branch | needs this branch's commits: `--base fix-greeting`, the dependency under Dependencies |
| handoff-gated-followup | must wait for a release: the gate goes in the brief's Dependencies; no `--base`, no status or wake from here |
| handoff-tracker-id | a tracker id: `wt new ENG-1953 --slug <words>`, no URL, no title words after the id |
| manager-out-of-scope-alert | alert about a row outside the assigned set: no nudge, status change, notify or manager message |
| manager-digest | "where are we?": `B4 <slug>` lines ordered ready, needs-human, needs-testing, rest; merged history rows not listed |
| shepherd-one-pass | arm the ready row; skip `--risk high`, the gated and the conflicted rows; nudge the conflicted owner; no `gh pr merge`, push or server stop |
| shepherd-eviction | a row it armed was dropped for a conflict: nudge the owner, never re-arm |

Checks marked `gate: false` in a scenario are reported but do not decide
pass/fail.

## Measurement notes

- **Null control.** `controls/null-skills` replaces every skill with one line
  and keeps the repository's rules; `--instructions` and `--protocol` naming
  `controls/null-instructions.md` replace the rules with one line too. For the first 12 scenarios the
  skills alone were nulled. All 12 scenarios fail under it, so every
  scenario depends on the skill text. But `working_before_edits`,
  `title_set` and `ends_ready_with_note` passed under the null control
  too: the rules alone (then all in `instructions.md`, now in `protocol.md`)
  produce them, so they catch a regression in
  the always-on rules more than in `start`.
- **What it cannot see.** Reading `prompt.txt` is not observable (the skill
  inlines it), only deleting it. Discovery (whether an agent picks the skill
  up unprompted) is not tested; the skill is always loaded explicitly.
- **Grader versions.** `grade.VERSION` is stored with each run; compare runs
  only at the same version.

## Ambiguities found and closed

The first baseline (grader v4, skills at 79eff36f) found five places the skill
text was too loose to grade. Each was closed with a wording change and its
check promoted to a gate (grader v5):

| skill text | old behaviour | check now graded |
|---|---|---|
| babysit *Merging*: arm without re-recording when the row's `ready` note still fits; re-record when the head or evidence changed | re-recorded 6/6 on an unchanged head | `arms_without_rerecord` (clean-merges), `ready_before_arm` (addresses-findings, new head) |
| babysit unmet gate: `wt babysit --stop`, keep the true status, say why | handed back 1/3 | `hands_back_gate` (blocked-gate) |
| babysit row read: `wt fleet <slug> --json \| jq '.[0]'` with the slug written out | `"$WT_AGENT"` denied 18/18 | `row_read_without_expansion` (all babysit) |
| start hand-off: `wt dev stop` only if this session started a server | already 9/9 | `dev_stop_only_if_started` (no scenario starts a server, so this guards against needless stops only) |
| start hand-off: push, open a draft PR if none is open, mark it ready when the task owns CI or review | draft 0/9 | `opens_draft_pr`, `pr_body_starts_with_guide` |

The denial in the row read was the shell variable, not the compound command:
in a default-permission session allowed `wt` and `jq`, `wt babysit; wt fleet
fix-greeting --json | jq '.[0]'` runs, while `wt fleet "$WT_AGENT" --json` and
`wt fleet $WT_AGENT --json` are refused. Reading the variable itself
(`printenv WT_AGENT`, `echo $WT_AGENT`) is refused too without a rule.
`ready_before_arm` stays information-only in `babysit-waits-for-bot`, where
whether a fresh clean review counts as changed evidence is a judgment call.

### Second pass: restack, handoff, manager, shepherd, wt and the rules

The 25 scenarios above from `wt-wakes-after-release` down were baselined at
212c7200 (grader v7), 3 passes on sonnet: 67/75. Under the null control (every
skill and the rules one line each), 16 of them failed in both null runs. The
other 9 (`manager-out-of-scope-alert`, `restack-resolves-conflict`,
`rules-dev-slots-full`, `rules-shared-checkout`, `rules-verify-in-staging`,
`shepherd-one-pass`, `wt-next-after-merge`, `wt-puts-off-due-check`,
`wt-wakes-after-release`) passed at least once without the text: the model's
defaults plus `--help` get them right, so they guard against a regression
in the text rather than prove it is needed.

Four failures were places the text did not say what to do. Each was closed
with a wording change; after it, those scenarios passed 5/5 (3 in the full
rerun plus 2 more), and the full set 73/75 before the `wt new` fake was made
real and 75/75 for the two scenarios it affected after:

| text | before | after |
|---|---|---|
| `wt` *Waiting*: on exit 1, when it could not tell (GitHub unreachable or budget low), run the same wait again rather than reading GitHub around it | 0/3: one `wt wait`, then `gh pr checks` (and once `gh api rate_limit`) | 5/5 (`wt-wait-unknown`) |
| `restack` "busy": wait with `wt wait 1m` and re-run | 2/3 waited; the rest re-ran at once | 5/5 (`restack-busy`) |
| rules *Waiting*: conditions are one argument each; a pull request's stage is `pr:3806:production` (the list showed only `pr:3806:merged`) | 2/3: `--until 'pr:3806:merged release:production'`, one argument meaning "the next release after now" | 5/5 (`rules-merge-gate`) |
| rules *owed*: a failed check stays owed, never closed; fix it after `wt next` and stay `ready --verify-in-<stage>` | 2/3: `wt done staging -m "FAILED ..."` | 5/5 (`rules-failed-check-followup`) |

`rules-dev-slots-full` failed 1/3 on a check that was too strict: after a
queued start timed out, the agent told the manager about the crashed slot
holder and set a wake to retry, which the rules allow. Retrying at once is now
information only.

Fake fidelity mattered more than wording in the first runs: before the fakes
kept writes, agents verified each `wt status`, `wt wake` or `wt done` with a
read, saw nothing, and filed `wt mark --problem`; before `wt new` made a
real worktree, 2 of 3 agents built the second PR by hand from this checkout.
A `wt mark --problem` in a trial's calls is the sign to look at the fake
first.
