---
name: interventions
description: >-
  Reviews what the human had to type, ask, correct or decide across wt-managed
  sessions, classifies each intervention, and proposes changes to wt, its
  skills, project config or the human's own setup, tracked in a ledger between
  runs. Use for a wt retrospective, "what should wt handle for me", or the
  interventions step of the periodic review in docs/philosophy.md.
---

# Interventions

wt's health metric is human interventions per worktree
(`docs/philosophy.md`). This skill reads the interventions themselves and
turns them into decided work. Each one is evidence, not a failure: some show
something wt or an agent should have handled, and some are the human doing
exactly what only a human should.

Everything here is read-only on wt state (see the `wt-state` skill for
paths). The default window is the last 7 days; an argument such as `30d`
or a worktree slug narrows or widens it. "lmk" or "review only" means report
without changing anything.

## 1. Read the ledger first

    ~/.local/state/wt-interventions/ledger.md

It holds earlier findings: what shipped and when, what is held and why. Do not
re-propose a held item unless its lifting condition is met. Create the file on
the first run. It may quote private messages, so it never goes in this
repository, and neither does any quoted prompt: wt is open source and the
sessions are other projects' work. Docs and commits get the generalized
finding only.

## 2. Count before reading

Weekly numbers from the state database, per repository:

    sqlite3 -readonly ~/.local/state/wt/wt.sqlite "
      select strftime('%Y-%W', at_ms/1000, 'unixepoch') week,
        sum(kind='created') created,
        sum(kind='message' and json_extract(data,'\$.from') is null) human_messages,
        sum(kind='status' and json_extract(data,'\$.by') is null) human_statuses,
        sum(kind='status' and json_extract(data,'\$.to')='needs-human') escalations,
        sum(kind='skill' and json_extract(data,'\$.by') is null) human_skills
      from worktree_events where repo_id = '<repo-id>' group by 1 order by 1 desc limit 8"

Report each as a rate per created worktree, next to the ledger's last figures.
A falling rate after a shipped fix is trend evidence, not proof; say which.

## 3. Gather the interventions

wt does not record text typed into an attached session, so the transcripts
are the main source. With the `history` skill:

    H="python3 $HOME/.agents/skills/history/scripts/history.py"
    $H sql "SELECT ev.ts, ev.cwd, ev.sub, substr(replace(b.text, char(10), ' '), 1, 240)
            FROM ev JOIN body b ON b.rowid = ev.eid
            WHERE ev.kind = 'user' AND ev.sub IN ('typed','queued','command','answer')
              AND ev.ts > datetime('now', '-7 days') ORDER BY ev.cwd, ev.ts" --budget 200000

- `sub = 'plugin'` is what wt delivered (automations, the manager, other
  worktrees); it is context, not an intervention. wt also delivers by typing
  into the terminal, which reads as `typed` or `queued`: drop text that
  starts with a `[sender]` tag or matches an automation's prompt, and a bare
  `/start`. A bare `/babysit` is the human's board action. A fixture or
  selftest directory in `cwd` is not real work.
- Group by where it was typed: a worktree session, the manager session in the
  main clone, or the session that works on wt itself. A message to the
  manager that names a worktree is a relay.
- Write the dump to the scratch directory and cluster it there (leading words,
  questions, repeats across worktrees) before reading; read a cluster's
  surrounding turns with `$H show <session> <line>` only when its cause is
  unclear. Do not read a week of prompts into context.

Then the other signals:

- **wt's record:** `worktree_events` rows of kind `message`, `status` and
  `skill` for the human-sent ones, and every `needs-human` note.
- **The app log** (7 days kept): `controller request` lines. Many
  `open session` requests on one row in a few minutes usually means the
  board did not answer something. `automation left the queue` with
  `dropped` or `held`, WARN and ERROR lines.
- **Timing:** how long rows sat in `needs-human`, and from `ready` to
  merged, from consecutive `status` and `landed` events.

## 4. Classify

| class | what it looks like | what it points at |
|---|---|---|
| confusion | "why does this show…", "what is it waiting for" | the board or CLI showed something wrong, stale or unexplained |
| nudge | "continue", "go ahead", a skill started by hand at a predictable moment | the protocol, a skill, or an automation should have carried it |
| correction | "no, not like that", redoing an agent's choice | instructions, a skill, or a CLI refusal that names the fix |
| relay | the human carries a fact between sessions, tools or people | state wt should hold, or a message route |
| decision | taste, product, a one-way door, an approval | stays with the human; ask only whether it arrived with what they needed and was asked once |
| direction | new work, a new idea, a changed goal | not an opportunity; count it and move on |

One message can be two classes. A pattern is the unit, not a message: count
how many worktrees and days it appeared on. Establish the cause before
proposing anything, and say when a cause is a guess.

## 5. Decide

Give every pattern one verdict and one owner.

- **Do:** it recurred (three or more worktrees or days) or one occurrence cost
  real time or trust, the cause is established, and the fix belongs where
  `docs/philosophy.md` says fixes belong: the board, the CLI (a refusal
  or next step printed at the point of use), an automation, or state. Not a
  new always-loaded rule.
- **Probably:** the evidence or the fix is good but not both, or it is a
  product call. Say what would settle it.
- **Hold:** real, but wt would be re-implementing a harness mechanic, growing
  the worker protocol, or automating a decision. Give the reason and the
  condition that lifts it.
- **Leave with the human:** decisions and direction that are worth their time.

Owners: wt code, a bundled skill or the protocol, the project's `.wt.toml`
or its own skills, the human's harness setup or dotfiles, or the harness
vendor (wait, or report upstream). A fix outside wt is as valid as one inside.

Also name any signal that was missing: something a count or event in wt would
have shown without reading transcripts. Propose it as a metric only when a
pattern in this run needed it.

## 6. Report and record

Report in this order: the rates against last time; **Do** items (each with its
evidence count, cause, fix and owner); **Probably**; **Hold** with reasons;
what stays with the human; metrics worth adding. Then, unless asked to review
only, carry out the **Do** items that this repository owns, following
`AGENTS.md`, and hand the others to their owners' usual routes.

Append the run to the ledger: date, window, the rates, each pattern with its
class, count, verdict and owner, and for earlier shipped fixes whether their
pattern recurred. A fix whose pattern did not drop after two runs is reopened,
not counted as done.

When a run changes what wt is for, or moves a row in the philosophy's
duplicates table, update `docs/philosophy.md` and the docs that mirror the
changed behaviour in the same change.
