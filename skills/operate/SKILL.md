---
name: operate
description: >-
  Runs a worktree whose deliverable is a hosted operation (a migration
  cutover, data backfill, infrastructure change or release step) rather than
  a PR: the runbook, unattended read-only prep, writes only on a quoted human
  go, timed post-event checks and the closing evidence. Use when the task is
  to carry out such an operation; not for ordinary PR work.
targets:
  - '*'
user_invocable: true
---

# Operate

The deliverable is a change to a hosted system, not a merged branch. Reads
are cheap and repeatable; writes are not. Everything below keeps the two
apart and leaves a record a person can audit afterwards.

## 1. The runbook

Before any step runs, write the operator sheet where the human reads it: a
published guide recorded with `wt guide <url>` when guides are enabled,
otherwise the tracker task. One numbered row per step:

- **kind**: `read` (inspects, changes nothing) or `write` (changes hosted
  state: data, schema, configuration, secrets, DNS, a deploy)
- **command or console action**, with literal values
- **expected result**: what you will see when it worked
- **rollback**: how to undo it, or `none: <why>` when it is one-way

Include the prerequisites a step assumes (credentials, secrets in each
environment, feature flags, a freeze, who must be reachable). A step you
cannot fill in completely is a question for the human now, not at the
moment it runs. Keep the sheet current as the run proceeds: tick each row
with the time and the observed result.

## 2. Read-only prep runs on its own

Checksums, dry runs, row counts, plan output, preflight checks and
rehearsals against a copy need no approval. Run them now, or schedule them
with `wt wake <time> -m "<read-only step>"` and end the turn. Report what
they found, including anything that changes the plan.

## 3. Writes need a quoted go

A write step runs only after an explicit approval from the human for that
step (or a named group of steps), received in this conversation or relayed
by the manager. Before running it, record the approval verbatim with when
it was given:

    wt mark "GO step 4 from <person> (<date> <time>, via manager, verbatim: 'OK go')"

- A timer is never an approval. A write scheduled for a time is held by a
  gate that survives a context reset, not by a wake alone:
  `wt status todo --blocked-on "<step>: waits for a GO"`, with
  `--until <condition>` only for a prerequisite wt can observe and
  `--then "<prompt>"` that reads the approvals (`wt history`) and asks
  for a go if none is recorded. A cleared gate means the prerequisite holds, not that the human
  said go.
- An approval covers what it names. A changed command, target, value or
  time is a new step and needs a new go.
- "hold", "pause" or "stop" from the human applies at once: finish nothing
  that is a write, record it with `wt mark` the same way, and wait.
- Never self-start a write because the schedule says it is time, the
  previous step succeeded, or the manager wrote "go ahead" in its own words.

## 4. With a manager in the loop

The manager relays; it does not approve. Act on a relayed go, hold or answer
only when it quotes the human's words with a time. Anything else (a summary,
a paraphrase, the manager's own judgment) is context: ask it for the quote.
Send results back with `wt manager send` only when they change what the
human or another owner does next.

## 5. During the run

- Before each write, re-read the gate and the recorded approvals. Then run
  the step exactly as written and compare the result with the sheet.
- A result that differs from the expected one, or a step the sheet is
  missing (a secret not set in one environment, a dependency nobody listed),
  stops the run. Do not improvise a write to fill the gap: say what you
  found, propose the step with its rollback, add it to the sheet, and wait
  for a go for it.
- Report milestones, not chatter: a status note per phase
  (`wt status working -m "cutover done 14:05; checks at +15m, +1h, +4h"`)
  and, when the human asked to be told, a `wt wake` whose note says what
  to tell them. No step-by-step narration.

## 6. Checks after the event

Time follow-up checks from when the event actually happened, not from the
plan. Once the switch is done, set each one relative to now:

    wt wake +15m -m "post-cutover check 1: <what to read, expected result>"
    wt wake +1h  -m "post-cutover check 2: ..."
    wt wake +4h  -m "post-cutover check 3: ..."

If the event slips, cancel and re-set them (`wt watch cancel <id>`), or
put a due one off with `wt done <id> --again <time>`. Close each with
`wt done <id> -m "<what you read>"`.

## 7. Steps only a person can do

When what remains is console work only the human can do (a provider
dashboard, an account setting, a credential), do not ask for it one question
at a time. Publish a numbered guide they can follow without thinking: for
each step the direct link, the exact value to paste, the expected result,
and how to undo it. Record it with `wt guide <url>` (it keeps one URL per
worktree, so link the runbook from it) or the tracker, set `wt status needs-human -m "<guide url>: steps 1-5"`, and keep
doing what does not depend on it.

## 8. Finish

Close every owed check first (`wt owed`). Then:

- nothing to merge: `wt status verified -m "<evidence>"`, the evidence
  being the observed results of the final checks and where the sheet is
- a PR also carries code (a migration file, a config change): the usual
  `wt status ready --risk <r> -m "<note>"`, with the operation's evidence in
  the note or the guide

Retire or mark the runbook as done so nobody re-runs it.
