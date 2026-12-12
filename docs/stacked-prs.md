# Stacked PRs

A stacked PR is just a branch based on another branch. wt keeps that
relationship as one small per-worktree record and derives everything else from
it — there is no managed stack state, no registration step, and nothing to
keep in sync.

## Stacks and sections

Sections own the vertical axis; a stack is a **relationship between rows inside one**, not a place of its own. A stack used to render as its own pseudo-section, which overrode whatever section the human had filed each member in — three stacks produced three headers all literally named `stack`, mutually indistinguishable, each displacing a real section name, and stacked worktrees could not be filed at all.

Members therefore keep their own `section` record and a stack sorts as one contiguous **unit**, slotted by its most urgent member so the status-first order can't interleave unrelated rows through a spine. `J`/`K` from any member moves the whole block: a unit is the rows of a stack drawn together in one section, and its slot is the manual order of the shallowest member filed there. A stack that crosses into a section already holding rows of the same stack is drawn as one unit with them. When the first row of a stack is removed, the rows stacked on it keep the unit's place as units of their own, in the order they were drawn; each is then drawn under its own status. A row removed from inside a stack leaves the unit in place, with the rows that were stacked on it redrawn among its siblings. Filing a member via `l` — or `wt section mv` — moves the whole stack unless `--only`.

**A landed head is detached, for display only.** A member whose own work has landed is no longer a parent on the board: it is drawn as a single row, and members based on it become roots (still shown as needing a restack onto trunk). So moving a merged head moves only that row, moving its children leaves it behind, and only the landed row goes to the derived Landed block. The TUI move and `wt section mv` agree on this, and both leave rows being removed out. Nothing stored changes: fork-base records are not rewritten (`baseSha` stays the replay anchor), and stack identity, `stack.parent_merged`, the stack pause and `wt restack` keep reading the full chain. See [owed.md](owed.md#stacks).

## The rail

The stack rail is the `tree(1)` idiom: a row hangs from its parent, one level right of it.

- **Indent = depth.** Each level is two cells. A row's connector starts in its parent's marker column, so the line a child hangs from runs down from its parent's own marker, and the child's marker, ID and title sit one level right. Siblings share a column and a chain steps right.
- **Glyph = position among siblings.** `├─` when another sibling follows, `╰─` for the last one, `│` continuing an ancestor's column past rows that belong to a deeper branch. The row that tops a spine draws no connector.
- **One dim colour.** The shape says which branch a row descends from, so the rail carries no tint and never competes with the status markers.

```
○ Chain root lays the schema          ○ Fan root extracts the client
├─○ Chain middle adds the reader      ├─○ Fan left adds the writer
│ ╰─○ Chain leaf wires the cache      ╰─○ Fan right adds the reporter
╰─○ Chain unstarted
```

Only stacked rows indent: a row outside a stack, and the top of each spine, start at the pane's edge, so one deep stack costs the rest of the board no width. A rail deeper than five levels keeps its deepest five.

There are deliberately no `01`/`02` ordinals: numbering a fork's children asserts a merge order that doesn't exist. If ordinals are ever wanted, merge **edges** are the thing that actually encodes order.

**The rail describes the sub-tree on screen, not the stack.** Glyphs are laid out per contiguous rendered group (a section in the list, the member list in a folded-section summary) and in draw order, by the TUI stack layout projection; the shared stack index supplies structure (parent, depth, lane), never glyphs. That's what makes the rail honest rather than decorative: a member whose parent is folded away or filed elsewhere tops its own spine at the pane's edge instead of floating one level in under nothing, a member with nothing else from its stack alongside it draws nothing at all, and `├` vs `╰` always agrees with what is actually above and below.

**Splitting a stack across sections is legitimate**, not a mistake to reconcile: finished parents awaiting verification and their unstarted children genuinely belong in different buckets. A member whose parent sits elsewhere draws no rail up to it and carries a dim `→ <parent's section>` reference instead, so the relationship survives the split. The reference names the SECTION, not the parent row: the parent is off-screen by definition, and if its section is folded the row isn't rendered at all — a section name is somewhere the reader can actually go (a divider on screen, or a header to unfold). Which parent stays a details-pane question. The reference shrinks into whatever width is left above a 24-cell floor for the row's own label, and is dropped below that rather than truncating two siblings of one parent to the same prefix — identity beats relationship when there isn't room for both.

## The base record

Every worktree carries a **fork base**: the branch it's based on, plus the
fork-point SHA (`baseBranch` / `baseSha` in the versioned worktree-state payload). It's written
three ways:

- `wt new` — records the parent and the fork point at creation. Written for
  **trunk** forks too, not just `--base <ref>` ones. A trunk fork is not
  stacked on anything and every reader normalizes `baseBranch == trunk` to
  "no parent", so this changes no grouping — but the SHA has a second
  consumer outside stacking: the vacuous-containment guard in
  the landed-work predicate measures "has this branch got commits of its own"
  against it, and with no record that guard fails open and calls an
  unstarted branch merged. `merged` closes GitHub issues and feeds the
  clean sweep, so an absent anchor there is not a stacking gap, it's a
  correctness one.
- `wt new <existing branch>` records the merge base of that branch with the
  configured base branch: the branch forked somewhere wt never saw, and its
  own work starts there.
- `wt base set <slug> <ref>` / the TUI's `b` picker — backfill or change it by
  hand (record only; nothing is rebased).
- `wt base clear <slug>` returns the recorded parent to trunk while retaining
  the existing `baseSha`. That anchor still marks where the branch's own
  commits begin, including after a squash merge. Setting a different explicit
  base computes a new merge-base anchor.
- restacks — a reconcile rewrites the parent when it lands; a replay advances
  the fork-point SHA.
- the catch-up before a first start (below) advances the fork-point SHA to
  the tip it fast-forwarded to.

The SHA half is the **squash-safe anchor**: the parent-tip commit this
worktree's own commits sit on. Because replays cut at the anchor
(`git rebase --onto <newParent> <anchor> <branch>`), a parent that
squash-merged is excluded by construction — its commits sit below the anchor —
with no patch-id guessing.

## Catching up before the first start

A stack is often created up front (`wt new ... --base <parent branch>` while
the parent has no commits) and its members start days apart, each when its
gate clears. Without help the child's agent would start on a checkout that
predates the parent's work. So before wt starts a worktree's first agent
session (`wt agent start`, `wt new --start`, a wake, an automation's prompt)
it fast-forwards a worktree nobody has worked in:

- **Which worktrees.** Local, with no agent session in any slot, and with its
  head still exactly the recorded fork point: no commits of its own.
- **To what.** The recorded base as it stands: a parent's local branch (its
  origin branch when there is no local one), or `origin/<trunk>` as last
  fetched for a trunk fork. wt does not fetch for this. A child whose merged
  parent was cleaned has already been reparented onto the trunk and follows
  that.
- **How.** `git merge --ff-only` in the checkout, then the fork-point SHA is
  advanced to the new tip, so the branch still has no commits of its own and
  the replay anchor stays exact. The dependency install then runs again in
  the background, as after creation, and the app log records
  "brought up to <base> (<sha>) before its agent starts".
- **What it leaves alone.** Everything else, silently, and the start goes
  ahead on the checkout as it is: a base that is not ahead, one that is not a
  fast-forward (a rewritten parent is the restack's), local changes the merge
  would overwrite (Git refuses and nothing moves; an untracked `prompt.txt`
  is not in the way), and a worktree a restack, removal or base change holds.
  It never replays anything and never touches another member, so a sibling's
  uncommitted work cannot stop it. A session a person opens in the TUI is not
  a wt start and is not caught up.

## Inferred stacks

A worktree whose recorded base names another live worktree's branch is stacked
on it. Chains of records form a stack: the TUI draws the members as one
contiguous unit inside their section (tree spine in the gutter), and each member diffs/syncs against its
parent instead of trunk. Forks are fine — two worktrees based on
the same parent render as parallel lanes.

Stack identity is the root member's branch. When the root lands and its
worktree is cleaned, the first child re-roots the stack; automation pauses
keyed to the old root start fresh.

## Restacking

`wt restack` (CLI) or `R` (TUI) realigns a whole stack after parents
move — and works identically on a standalone worktree, which resolves
as a one-member chain rebasing onto its recorded base or plain trunk
(local-only branches are rebased but never pushed). Press it anywhere;
it does the right thing for the shape under the cursor:

1. **Fetch** origin.
2. **Reconcile** records against landed PRs: a member whose parent's PR merged
   (or whose parent branch is gone everywhere) is reparented onto the nearest
   surviving ancestor, falling back to trunk — anchor preserved, so the next
   replay stays squash-safe. Restack refuses when the parent's merged PR head
   does not contain the parent's current tip (commits that never landed), and
   it fails rather than guessing when a parent's PR state cannot be read.
3. **Replay** each member onto its (possibly rewritten) parent in its own
   worktree, parents before children; force-with-lease push, refused when origin's tip was never part of the
   local branch (neither an ancestor of it nor in its reflog); retarget the PR
   base to match. A member reconcile observed **landed** (a merged parent that
   is itself still a live, uncleaned worktree) is skipped, not replayed —
   replaying it would re-apply its squash-merged commits onto trunk and
   force-push, resurrecting the landed branch. Landed members are `c`'s job, and a landed cleanup still refuses commits that are not present on the branch's origin ref.
   So pressing `R` on a surviving sibling is safe while a merged member is
   still on disk (and the `stack.parent_merged` automation's clean-then-restack
   is unaffected by the order the two land in). The same holds for a member
   with no children whose own PR merged and whose branch has nothing beyond
   the merged head. A member whose PR is **in the merge queue** is left
   exactly as it is too: GitHub rejects any push to a queued branch, and by
   then the local branch would already be rewritten. What is stacked on it
   replays onto its tip as it stands, and the restack log says
   `<branch> is in the merge queue (#N); left as it is`. Both are read before
   any rewrite (one `gh pr view` per member and one query for the queue), and
   an answer that cannot be read refuses the restack.

Cleaning a merged member (`c`, or the `wt.merged`/`stack.parent_merged`
automations) reparents its children automatically when the branch is deleted —
onto the deleted branch's own recorded base, anchors kept — so the stack heals
itself as PRs land; the replay stays an explicit `R`/`wt restack`. Removing an
unmerged parent whose branch still exists locally or on origin does not
reparent: its children stay stacked on it.

**How the parent's branch gets deleted matters for the CHILD PRs.** With the
repo's "automatically delete head branches" setting, GitHub retargets open
child PRs to the merged parent's base (they survive and stay open). Deleting
the branch by API — which is what `gh pr merge --delete-branch` does — makes
GitHub **close** the child PRs instead, and a PR closed this way is
unrecoverable: its base can't be edited and it can't reopen once the base ref
is gone. The restack still replays the child branches fine; the engine detects
the closed-by-base-deletion case during its retarget pass and raises an
attention line telling you to open a fresh PR. Prefer the repo setting (or the
web UI's post-merge "Delete branch" button, which also retargets) over
`--delete-branch`.
wt's own `builtin:delete-branch` automation therefore waits until no open PR
and no worktree is based on the branch (the restack moves them to the trunk)
before deleting it; see [automations.md](automations.md).

Restacks lock **per chain**, not globally: the engine takes every member's
per-slug flock (the same locks creates/destroys use) for the duration, so
disjoint stacks — and unrelated standalone worktrees — restack concurrently,
while two operations touching the same worktrees (a second `R`, a CLI run, a
destroy) refuse with "busy". While the locks are held every member row shows
the restack glyph (accent sync icon). Once you (or `/restack`) start the
resolving rebase in the bailed worktree, the same glyph shows in warn until
that rebase finishes or aborts — the bail itself leaves the tree clean (see
below), so right after it the row shows the red conflict triangle instead.

Conflicts are never auto-resolved by the **engine**: it aborts the rebase,
leaves a `backup/restack-*` ref at the old tip, and names the failing branch
(exit 3 at the CLI). The one exception is a resolution Git recorded itself.
When the repository has `rerere.enabled` and a rebase stops on conflicts, wt
continues it only if Git reported every conflicted path as settled from a
recorded resolution (`Resolved '<path>' using previous resolution.` or the
`Staged` form) and `git rerere remaining` lists nothing; otherwise it aborts
as above. The restack log names the paths (`<branch>: reused recorded
resolutions for <paths>`). From the TUI (`R`, or an auto-restack) the bail hands off
automatically — the bundled `/restack` skill, which knows the full recovery
loop, is sent to the failing worktree's harness session (cold-started if
needed) with the bail context. The handoff is sent once: if delivery cannot be
confirmed, the restack log says the instructions may have reached the worktree
and nothing is resent, so check that session before sending them again. A
bail is the restack ending the way a conflict is meant to, so the attention
feed and the row's details say `Action stopped on a conflict: <slug> / Restack
stack`, where a refused restack still reads `Action failed`. From the CLI, run it yourself or resolve by
hand, then re-run; the anchor logic self-heals around hand-rebases. Leftover
backups: `wt restack prune-backups --days <n>` removes recognized backups
older than the cutoff; omitting `--days` removes all recognized restack
backups. Unrecognized refs under `backup/` are kept.

### Restacking idle stacks

`S` in the TUI restacks every stack of a section (`s`) or of the whole
board (`a`) that needs one and no agent is working in. The picker and its
confirmation are built from the board. Each scope's picker row counts its
stacks (`3 to restack · 5 up to date · 2 skipped · 7 landed`), and the
confirmation lists each stack it restacks, each it skips and why, one line
for those up to date, how many landed rows it leaves out, and any finished
session a terminal is attached to. With nothing to restack it says so
instead ("Nothing to restack on the board: Every stack is up to date").
When a run ends wt rereads every row's Git state, so the counts fall as
the board catches up.

- **A stack is the unit.** A standalone row is a stack of one. Each stack
  restacks once, from its first row, through the same validation and engine
  as `R`, and only when no row of it has an agent at work: one working
  member keeps the whole stack. It reads the evidence `C` reads: only a
  turn that is over (finished, or stopped on an error) with nothing pending,
  or no session, lets a stack run. A session that works (a foreground `wt
  wait` included), asks a question or waits for an approval (its turn is
  still open, and resumes against the rewritten tree once answered), runs
  background work, has a scheduled wake or loop, may have one (launched
  without wt's hooks), has a message queued or being delivered, is starting,
  or whose state is not known blocks its stack
  (`SessionState::restack_blocks`, the rule automations' quiescence uses
  too). A terminal attached to a finished session does not block; the
  confirmation names it. OpenCode
  sessions always block (wt reads no live status for them).
- **What is left alone.** Landed rows are never restacked (counted as "N
  landed, skipped"; the engine also skips them inside a stack and `R`'s
  validation refuses a landed root), but their agents are read like the
  others', since the restack locks them too. Rows being created or removed, rows with a lock or an action running, rows whose head
  or sessions are not loaded keep their stack.
- **Up to date, from the board.** A stack needs a restack when any member
  that has not landed is behind its recorded base, or that count is not
  read yet; or is recorded on a base other than the one it should now be
  on (its parent's work landed, or its parent was removed or renamed, so it
  moves onto the next live ancestor or the trunk: a child of a squash-merged
  root shows nothing behind its old base yet needs this); or holds commits
  its origin branch lacks, which the restack's push sends. Any other stack
  is up to date: counted, not dispatched, whatever its agents do. The board
  reads no origin for this; the engine fetches first and decides for real,
  so a stack the board thought behind that turns out current is a cheap
  no-op.
- **Rechecked before it runs.** The host compares each stack's rows and
  heads with what the confirmation showed before it queues anything, then
  the worker checks again under the stack's locks: every row shown is still
  in the stack, no agent is at work in any locked checkout (a row stacked on
  since is checked too), and, last, every row is still at the head shown.
  Before reading the agents it takes each checkout's gate, which every wt delivery into that
  checkout (a wake, a nudge, `wt send`, to any slot, a cold start included)
  also takes, and so does starting an action (a headless automation run
  included) in that worktree. While a restack holds it, such a delivery or
  start is refused with "a restack is running in this worktree" and nothing
  is sent or started: a wake, an automation's prompt or action, or a due
  check's prompt is deferred and tried again on the automations' backoff
  (30 s, then 5 min) and stays owed; `wt send` and a key in the TUI report
  the refusal. The worker also refuses a stack while an action runs in any
  of its other checkouts. That gate is what keeps wt from starting a turn or
  an action mid-restack. A start without a message starts no turn, so start
  locks are only waited on during the check; a person typing into a session
  directly is not stopped.
- **What it pushes.** The same as `R`: a member whose branch is on origin
  is rebased and pushed with a lease on the tip fetched there, so commits
  that exist only in the checkout are published with it; a branch that was
  never pushed is rebased in its checkout only, and no remote branch is
  created. Each stack's confirmation line says "(will push)" or "(never
  pushed: rebased here only)".
- **Origin is checked before anything moves.** After its fetch the engine
  compares each member with origin's branch: when origin holds commits the
  checkout never had (someone else pushed), the stack is kept before any
  rebase, so no local branch is left diverged, and it is reported, never
  handed off.
- **Bounded.** Two idle restacks run at a time among every wt that shares a
  lock directory (one installation on a machine); the rest wait on their
  rows (`waiting for a restack slot`) showing the restack glyph. Rows on a
  remote host restack on that host.
- **When the engine cannot finish.** A conflict is handed to the agent as
  `R` hands it. So are the other states an agent can settle: uncommitted
  or untracked changes (every member with them is found at once, and each
  one's agent is told), a rebase left mid-way, a branch whose fork point wt
  cannot find (it may have no commits of its own), and a push origin
  refused while origin's branch provably still holds what this checkout
  last fetched (wt asks origin after the refusal; git's wording is never
  relied on). The
  agent is started or messaged with the restack skill and a note saying
  exactly what was found, ending with "never force-push over commits on
  origin that this checkout never had". A refusal that protects another
  writer is never handed off: a held lock, an agent at work, a stack that
  changed, landed work, and a push refused when origin holds commits this
  checkout never had, moved since the fetch, or could not be asked (any
  refusal wt cannot prove harmless is read this way).
  Those are reported on the row. `R` and `wt restack` still report every
  one of these states as a refusal. A stop after members were replayed, or
  on a push, is recorded in the row's history.
- **Every stop says what it was.** The root row's action reads by what
  stopped it ("stopped on uncommitted changes", "stopped on a conflict",
  "kept: origin has work this checkout lacks", "kept"), with the reason on
  the row and in the attention line, and each row it stopped at records it
  in its history (`H`, `wt history`): "restack stopped: it has uncommitted
  or untracked changes; handed to its agent".
- **A handoff is sent once.** While a row's agent has not answered a
  handoff (the row is at the head it was handed at and none of its sessions
  was active since), `S` keeps its stack ("already handed to its agent"),
  and a restack that stops there again does not send the same note again.
- **The notice** puts counts first: how many stacks are restacking, how many
  were skipped and why. Each stack's result, and any handoff, is on its row
  and in its action log.

There is no CLI form: which stacks are idle is read from the board and its
sessions, so a CLI would need a second way to tell.

The `stack.parent_merged` automation trigger paired with `builtin:restack`
makes the whole loop hands-off: when a parent merges under open members, wt
cleans the landed worktrees and restacks the survivors (see
[automations.md](automations.md)).

## GitHub stacks

wt's stacks are its own fork-base records; GitHub's stacked pull requests are a separate object that wt does not create. Merging a PR in a GitHub stack lands every unmerged PR below it on the stack's base in one operation. `wt merge` and the TUI's merge keys refuse a PR whose GitHub stack is based on a different trunk than the worktree lands on, or holds a trunk branch's PR (a `staging → main` release PR, say) below it, because that merge would carry those PRs along. See [`wt merge`](cli.md#wt-merge-slug--wt-merge---cancel-slug).
