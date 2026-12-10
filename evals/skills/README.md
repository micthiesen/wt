# Skill regression eval: start and babysit

Checks that an agent following wt's bundled `skills/start/SKILL.md` and
`skills/babysit/SKILL.md` does what those skills say. Each scenario runs one
headless Claude Code agent against a fake world and grades what it did with
code, not a model judge.

## Run

```sh
python3 evals/skills/run.py                       # all 12 scenarios once
python3 evals/skills/run.py --repeat 3            # variance: each scenario 3x
python3 evals/skills/run.py babysit-clean-merges  # one scenario
python3 evals/skills/run.py --skills-dir controls/null-skills   # null control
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
  `$ARGUMENTS` are filled from the scenario) and sent as the prompt.
  `skills/instructions.md` is appended to the system prompt, where real wt
  agents have it via CLAUDE.md.

### Sealing

- `claude -p` in the default permission mode with `--permission-prompts none`:
  anything outside `--allowedTools` is denied, never prompted. Allowed: Edit and
  Write inside `work/` and the trial's scratch dir; Bash only for `wt`, `gh`,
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

Checks marked `gate: false` in a scenario are reported but do not decide
pass/fail.

## Measurement notes

- **Null control.** `controls/null-skills` replaces both skills with one line
  each and keeps `instructions.md`. All 12 scenarios fail under it, so every
  scenario depends on the skill text. But `working_before_edits`,
  `title_set` and `ends_ready_with_note` passed under the null control
  too: `instructions.md` alone produces them, so they catch a regression in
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
