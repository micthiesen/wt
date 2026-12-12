# CLI reference

`wt` with no arguments launches the TUI (when stdout is a TTY; piped output falls back to `wt ls`). Everything below is the one-shot subcommand surface. `wt <cmd> --help` prints per-command usage.

Environment variables: `WT_CONFIG` selects the user config and `XDG_CONFIG_HOME` relocates its default location (see [configuration.md](configuration.md)). Configuration is resolved once per process. A wt service a board starts receives the config selection needed to load the same repository settings.

### `wt init [directory] [--primary <claude|codex|opencode|pi>] [--prefix <namespace>]`

Create `.wt.toml` at the containing Git repository root. This command does not
require an existing valid wt config. It detects the trunk branch, creates
defaults for a sibling worktree root, and assigns path-derived cache and tmux
namespaces. It refuses to overwrite an existing file.

`--prefix` sets the branch namespace (`branch.prefix`). It is required when the
user config does not already provide one, and must be a valid nonempty Git
branch namespace. It prints the file it created, the namespace, and the next step (run `wt` in the repository); outside a Git repository it exits 1 and says to run it from one or to name it.

Use `wt init --primary codex` (or `pi` / `opencode` / `claude`) to write
`[harness] primary` into the repository config. Omit the flag to inherit
the coding-agent default from your user config.

### `wt remote [--host <host>] [<command> ...]`

Before execution, wt checks the worker protocol and build identity. The worker
runs its own native wt binary; source files and dependencies are not uploaded.
See [worker setup](configuration.md#remotes--optional-ssh-worktree-hosts).

`--host` names the `[[remotes]]` entry by SSH host or label; it is required
when more than one is configured. With no arguments, allocate an SSH terminal
and enter that host's interactive `wt`. With arguments, forward the exact argv through a shell-safe
encoded transport to that installation—for example `wt remote ls --json` or
`wt remote new eng-123 --no-install`. Requires a `[[remotes]]` entry
and an independently configured `wt` on that host. Controller inventory uses
the private, versioned `_snapshot` endpoint; `ls --json` remains the public CLI
shape and is not the worker protocol.

## Worktree lifecycle

### Worktree IDs

Every worktree has a short ID of exactly two characters, written bare
(`B4`) in text. IDs use the letters A to Z without I, L and O, and the digits 2 to 9,
so nothing in one reads as anything else (961 IDs). It is an alias: the
slug stays the worktree's identity everywhere, and `--json` output keeps
`slug` as the key. Anywhere a command takes a worktree slug, `b4` and `B4`
name the live worktree with that ID, destructive commands included (a slug
prefix stays refused there, but an ID is exact). An ID no live worktree
holds is refused (`no live worktree is B5`) and never read as a slug
prefix; when slugs start with it, the refusal names them so the next try
can type more of one. A slug or branch spelled exactly as given still wins
over an ID. A prefix that several slugs share is refused naming each as
`B4 <slug>`.
Anything else, such as `wt-b4` or v0.2.8's numbers (`204`), is refused like
any unknown name. An ID is not an issue tracker id: those stay in
`issue_id`.

IDs belong to the host that issued them: an SSH remote's worktrees have
IDs from that host's own store, and a bare `B4` here never names one. The
board names a remote row by its host's ID qualified with the host's label,
`B4@cachy <slug>`, in text (confirmations, toasts). Given to a command
here, `B4@cachy` is refused with the command to run on that host
(`wt remote --host cachy <command> B4`).

A worktree gets its ID when it is created and keeps it for its life, across
`wt next`. IDs are unique among a repository's live worktrees. They are
handed out in a fixed scrambled order, so worktrees made one after another
share no character in either position (`NH` then `3Q`, not `B4` then
`B5`); IDs that read as something else (`WT`) are never issued. An ID that
is live, or that belonged to a worktree removed within the last 30 days, is
skipped; if every ID is taken, the one retired longest ago is reused (and
logged). A worktree that has no ID (one made before this build, or outside
wt) gets one from the running wt service, or an in-process board, the
first time it lists that worktree (within a refresh); an existing fleet
gets its IDs oldest creation first, in one write. Until then it shows none (`id: null` in JSON): creation and removal are the
only commands that write IDs, so `wt ls` and the like never issue one.
Only a removal gives an ID back (the 30 days run from then); a worktree a
listing misses keeps its ID, and a listing read before a removal never gives
the removed worktree one again. A slug an older build reused, or a worktree an
older build removed, gives its old ID back the same way. IDs belong to this
repository's controller: a row from a [remote host](#wt-remote) shows none,
since that host gives its own worktrees theirs, and `wt ls --all --json`
reports its rows with `id: null`. IDs live in the state database
(`worktreeIds`), not a cache. They replaced v0.2.8's numbers, whose
`worktreeNumbers` record is left untouched for that build: on its first run
this build gives every live worktree an ID, and a v0.2.8 binary opening the
same state keeps using its own numbers.

Text for people names a worktree `B4 <slug>` (status, fleet, owed,
history, watch and error lines), as the board does, and a slug is never cut
to fit. JSON rows carry `id` (`"B4"`, or `null` for a
row with none) beside `slug`; the `number` field of v0.2.8 is gone. A feed
line in the app log carries `event_id` and `event_worktree` (`B4
<slug>`), so the log greps by either, and a removal record keeps the ID it
held. Agents see their own as `$WT_ID`; a message an agent sends arrives
stamped `[B4 <slug>]`, and a manager briefing `[re: B4 <slug>]`.

Every agent session wt launches carries its worktree's ID as `WT_ID`
(`WT_ID=B4`), beside `WT_AGENT`; a slot with no worktree ID (`main`,
`manager`) has no `WT_ID`.

### `wt ls`

The table's first column, `ID`, is the row's ID (`B4`); `--json` rows
carry it as `id` (`"B4"`, or `null` for a row with none). Each column is
as wide as its widest cell, so the table fits the fleet it lists.

The table's PR column is display-only. When there is no PR data (GitHub switched off, or the read failed) each row reads `—` and one line under the table says why: `PR data unavailable: GitHub is switched off (WT_GITHUB=off)`. It comes from the events listener's snapshot while that is fresh (under 90 seconds old, in this build's snapshot schema, for this repository, and covering every live branch) or while GitHub's budget is holding the daemon's next read back, in which case a line on stderr says `GitHub reads are paced, using data N min old` or `GitHub budget low, using data N min old` ([github-events.md](github-events.md#graphql-budget)); next from a GitHub read some wt process saved within the last 90 seconds that covers every live branch (the board's last read, or the read that waits and display commands share); otherwise from one batched GitHub query. The command saves that read for the next one only when it is at least as wide as the stored read and as what waits asked about in the last five minutes, and only when the `wait-github` lock is free. The board's saved read is used only when it records when it was observed. After the worktrees are listed, the status scan and the PR read run side by side. `wt ls`, `wt fleet` and `wt doctor` read the checkouts' Git status eight at a time. `--json` reads no PR data.

**Git status from a running host.** While wt's engine (the wt service, or a board running it in-process) or `wt _host` for this repository is running, `wt ls` and `wt fleet` take each checkout's status from the host's last read of it instead of reading it again, and read directly only the checkouts the host cannot vouch for. Freshness: HEAD, the index, the branch and upstream refs and `packed-refs` are as of the command's own look at them, and an uncommitted edit is shown once the host's scanner or its rolling reread has found it, which is within about two seconds at a checkout's top level and within 90 seconds below it (the host rereads a row nothing asked about about once a minute, and a row read longer ago than 90 s is read directly); `--fresh` reads every checkout now. A row is read directly when the host's writer lock is free (no host, or it exited; a reused pid cannot hold it), its scanner has not walked within twice its own interval plus a second (at most 10 s), the record's schema differs, the host has no read of the row from since it started, the host runs another build, a time in the host's records is ahead of this command's clock, the checkout is missing or prunable, the read is older than 90 s, the scanner noticed a change to the row at or after the read began, the row's HEAD differs from the listing's, or any of those files differs from how it was when the read began. Each live `--json` row says which it was: `"facts": {"source": "host" | "direct", "age_ms": n}`, where `age_ms` is how long before the row was written out the status read began. These facts are display-only: `wt rm`, `wt clean`, landings, `wt next` and every other command read Git themselves. A remote host's `--all` rows come from `wt ls --json` on that host, which takes its own host's reads the same way (`--fresh` is passed on). Files: `<cache root>/host-facts/<repository id>/` (`live.json`, `writer.lock`, one file per checkout under `rows/`; rows of checkouts that left the listing are deleted).

`--all --json` adds confirmed inventory from every configured remote, tagging
rows with `host`. If any host is unavailable or returns invalid inventory, the
whole command fails without printing partial JSON. Use this for fleet-wide
safety checks; ordinary `wt ls` remains local.

List all non-main worktrees (slug, PR, status). Worktrees destroyed in the last 48h stay visible — a `recently merged: x, y` footer under the table, and an empty list says why it's empty (`No worktrees.` when nothing was removed recently, otherwise `No active worktrees (N recently removed).`) — so "everything landed" never reads identically to "nothing exists". Derived from the existing removed-worktrees history; the TUI's `h` view keeps the full 14-day record.

- `--json` — machine-readable array (slug, branch, path, section, base, status, `dev`, dirty, `babysat` ([`wt babysit`](#wt-babysit---slug-slug---stop)), issue_id, issue_url, work_state, …). `dev` is the same `DevServerStatus` snapshot used by local rows and lets a controller render a worker's running, starting, queued, restarting, crashed, and stale-after-rebase states without a second SSH query. `section` is the manual TUI section the human placed the row in (`null` = inbox; inferred stack groupings never appear here — they're derived, not stored). `base` is the effective merge target (recorded fork base for stacked worktrees, else `[branch] base`) — never null. Live rows carry the branch's pull request as `pr`, `pr_url` and `pr_state` (`OPEN`, `DRAFT`, `MERGED` or `CLOSED`), read the way the text table's PR column is; `pr_error` names why it could not be read (GitHub off or a failed read), so a null `pr` with `pr_error` null means the branch has no pull request, and with it set means unknown. Recently-removed rows are appended with `pr`, `pr_url`, `title`, `archived_at`, and the work status the row held when its checkout went away (`work_state`, `verify_after_merge`, `verification_owed`). Those three are flat, matching `wt status --all --json` rather than `wt fleet --json`'s nested `work`, because all three commands append this same entry. **`verification_owed: false` with `work_state: null` means UNKNOWN, not clean** — the entry predates the field (added at state v10) or the row held no status; the per-slug record is reaped with the worktree, so for older entries the answer is genuinely gone. **Every row carries `kind`** — `"live"` for the worktrees that exist, `"merged"` (PR landed) or `"removed"` for the history — so filter on the value, never on the field's absence. It is the same field with the same values on `wt fleet --json` and `wt status --all --json`; a caller that skips it counts landed branches as fleet, which is how four removed rows nearly got filed into sections. Live rows were unlabelled until 2026-08-17, so the remote-section parser keeps a row whose `kind` is absent OR `"live"` (a presence test would empty the whole host section against a newer remote).
- Worker exception: `[instance] role = "worker"` always reports `section: null`.
  Fleet layout belongs to the controller, which stores remote placement under
  a host-qualified key and ignores any legacy section value from the worker.
- Push fields: `unpushed` counts commits neither `origin/<branch>` nor origin's copy of the recorded base or of the trunk (`refs/remotes/origin/<base>`) has — true unpushed work, not divergence from the base, and the same number [`wt rm`](#wt-rm-slug) reports as lost. A stacked parent's commits that are only local still count: no remote has them. A branch rebased onto a newer base since its last push counts only its own commits, not the base commits the rebase brought in. Whether anything is unpushed is still the plain count against `origin/<branch>`: when the base cannot be read, or would explain every commit (a force-pushed base), that plain count is reported. `pushed` says whether `origin/<branch>` exists at all; when it's `false`, whether anything is unpushed is the ahead-of-base count, and the number is what no origin ref has (a never-pushed child of a local-only parent counts the parent's commits too, as `wt rm` does). `ahead_of_base` is commits ahead of wt's effective merge base (the recorded stack parent or configured trunk), regardless of which git upstream the branch tracks. All three are `null` when git couldn't answer; never read `null` as 0. The trunk side of `ahead_of_base` is resolved in the MAIN CLONE when the checkout holds that commit — under `rift` a worktree's own `origin/<trunk>` is frozen at clone time, and counting against it charged the branch for every trunk commit that landed since (see [backends.md](backends.md#stale-remote-tracking-refs)).
- `other_prs` lists the row's [other branches](#one-pr-per-worktree): each entry has `branch`, `number` (`null` when no pull request is known), `state` (`open`, `merged`, `closed`, `none`, or `unknown` when GitHub has not answered for that branch) and `draft`. It is `[]` for a worktree that stayed on its own branch. `wt status --json` and `wt fleet --json` carry the same field. `unknown` is never "no PR".

### `wt new <id [title…]|url|branch|slug>`

Create a worktree from an issue id (optionally followed by pasted title words), a tracker URL, an existing branch name, or a bare slug. Runs the full setup: fetch, checkout (`git worktree add`, or a `rift` clone — see [backends.md](backends.md)), ref maintenance, env-file and configured-glob copy, package install (detected from the lockfile, or `[lifecycle] install_command`). `git worktree add` is given 5 minutes, since several creations at once on a large repository each take minutes of disk time. A creation that fails, a timed-out add included, rolls back what it made (a partial checkout, a registration Git left locked, the branch it created), so the same command works again at once; a path that was there before the add is left alone.

The fetch reuses an origin fetch that started within the last 30 seconds. After a reused fetch, when the branch is known neither locally nor as `origin/<branch>`, one `git ls-remote` asks origin for it; a branch origin has is fetched and checked out, and a failed probe fails the creation. A review worktree and a branch `origin/<branch>` already names always fetch. Ref maintenance (syncing the local trunk and `keep_fresh` branches, freshening idle Rift clones, the main clone's dependency install when its HEAD moved) follows a fetch this creation made. It runs before the checkout under the `rift` backend and when the base is the local trunk or a `keep_fresh` branch. Otherwise it runs after the checkout in a detached `wt _maintain-origin` process that the command does not wait for.

Issue-id input resolves like this:

- `wt new ENG-1953 fix calendar rendering` — id + title words mints `yourname/eng-1953-fix-calendar-rendering`.
- `wt new ENG-1953` — bare id mints a fresh branch with a unique hex suffix (`yourname/eng-1953-task-1a2b3c4d5e`), so repeat entries just create more worktrees for the same task — that's the intended way to get a second one. With `[issue_tracker] prefix` set, a lone id pasted with decoration (`#COZ-5121`, `COZ-5121.`, quotes, a typographic hyphen such as `COZ‑5121`) is read as that bare id; elsewhere it stays a one-word slug.
- `wt new --attach ENG-1953` — attach to that id's *existing* branch instead: one match checks out, several offer a picker (interactive shells only — scripted calls error and must pass the branch explicitly), none is an error.
- Multiword input without a leading id (`wt new fix the calendar`) slugifies wholesale to `yourname/fix-the-calendar` — issue-less worktrees are first-class.
- With `[issue_tracker] prefix` set (e.g. `"eng"`), a differently-prefixed id (`wt new GH-970 …`) is rejected with guidance: a GitHub issue attaches as the secondary id via `--gh`, never as the worktree's identity.

The input also sets the title (see [Worktree titles](tui.md#worktree-titles)): title words, or multiword input without an id, become the title as typed, with source `agent` (the CLI is the agents' path; people create and rename in the TUI). A bare id is titled from the tracker's `status_command` (read while the worktree is created), else the id itself. A branch or one-word slug sets no title. An existing worktree keeps its title.

- `--slug <s>` — explicit slug when creating from an issue id (equivalent to inline title words; wins when both are given).
- `--gh <n>` — attach GitHub issue `#n` as the worktree's secondary id (see `wt issue`).
- `--attach` — attach to an existing branch for the id instead of minting a new one.
- `--base <ref>` — fork base to branch from (recorded; see `wt base`).
- `--any` — with `--attach`, match branches by any author, not just your `branch.prefix`.
- `--open` / `--no-open` — open in the configured editor after creation (default: open when interactive).
- `--no-install` — skip the package-install step. Ignored under the `rift` backend, which copies packages via its clone.

Launch options turn creation into a complete task launch. They apply only to a worktree this call created, in this order, so the agent starts last and finds everything in place:

- `--brief <file|->` — write the file (or stdin) as the new worktree's `prompt.txt`. It is read before anything is created; a missing or empty brief creates nothing.
- `--section <name>` — put the new worktree, and only it, in this section (created if new; `-` is the inbox).
- `-m, --note <note>` — queue it as `todo` with this note.
- `--start` — start its agent, as `wt agent start <slug>` does. With `--start` the package install does not hold up the launch: the worktree is created without it, the brief, section and note are applied, and the install then runs as a background action (the same one a TUI creation starts, so the row shows the hourglass and `installing dependencies` until it ends) while the agent starts. The command prints the install's log path to follow with `tail -f`. If the install cannot be started, the command says so and still starts the agent.
- `--model <name>` — with `--start`, start the Claude Code session on that model family (`fable`, `opus`), as `wt agent start <slug> --model <name>` does. A bad name is refused before the worktree is created. Only for when a specific model was asked for.
- `--wait-install` — with `--start`, run the package install to completion before the launch steps, as a `wt new` without `--start` always does (scripts can rely on dependencies being present when it returns).

If a step fails, the worktree stays, the command exits 1 and prints the commands that finish the launch. If the worktree already existed, nothing is applied and the command exits 1 rather than overwrite a brief or start a second turn. Launches of different worktrees are safe to run in parallel (each creation holds only its own slug's lock; the shared fetch is serialized, and a creation that waited through a fetch begun after its own request reuses it instead of fetching again), which is the way to start a wave: run one `wt new … --start` per task concurrently.

If the branch already has a worktree, prints its path instead of erroring. A dirty main clone never blocks creation: the `rift` backend's CoW clone copies the main clone's uncommitted changes, and the post-clone branch switch discards them in the copy (`--discard-changes` — the main clone itself is never touched). Like `git worktree add --no-track`, the switch creates the branch with no upstream, so a first `git push` cannot target the trunk. Any create failure surfaces its reason on the CLI and the TUI attention feed instead of a row silently vanishing.

Creation also sets `branch.<name>.gh-merge-base` to the branch's real merge target (its fork base; the trunk for plain worktrees, the parent for stacked ones). `gh pr create` consults that config **before** the repository's default branch, so a bare `gh pr create` opens against the right base even in repos whose GitHub default branch isn't the integration branch — without it, agents were opening PRs against the default (the harness's own context hints them there), burning CI and review passes on a 100-file diff of other people's code. `wt doctor` checks the config against the recorded base to catch worktrees created before this or left stale by a reparent.

### `wt rm [<slug>]`

Remove a worktree (with dirty/unpushed guards, optional branch delete). No slug ⇒ interactive picker. A named worktree must be its exact slug, branch or ID: a unique prefix is refused with a "did you mean" hint, so a mistyped name never removes a longer one. A planned removal of a linked worktree moves the checkout aside, reports the removal, and then deletes the files; that last step is safe to interrupt, and a later removal sweeps what an interrupted one left. While a removal runs, in the foreground or as a background job, its row shows as removing: `status` `busy`, `status_label` `removing` and `status_op` `remove` in `wt ls --json` (`removing` in the text table), `removing` in the WORK column and `removing: true` in [`wt fleet`](#wt-fleet), and the TUI's removing mark (a landed row stays in Landed, crossed out). A removal refused before anything is torn down, by its plan or under its lock (unpushed commits, a failing `stop_command`, a checkout that changed, a stale review), leaves the row exactly as it was, from the CLI or the TUI. One that fails after teardown began keeps its record with the error, and the next removal retries it. Both listings also carry `removal` (`removing`, `failed` or `null`); a removal whose process is proven gone (a killed `wt rm`) reads `failed` there before anything has reconciled it. A removal that failed after Git let go of the checkout (its directory could not be deleted, say) is listed from its record as a row of `kind: "removal"` (`slug`, `branch`, `path`, `exists`, `removal`, `removal_error`), `removal failed` in the text tables. `wt rm <slug>` on it finishes the job, and so does the TUI's `d`: an empty leftover directory is deleted and the record cleared; a directory with files in it is kept, and the command says so and exits 1, so check and delete it, then run it again; the branch is never deleted there (its unpushed check needs the checkout), and the command names it when it is still in Git. On a hazard review, a configured dev `stop_command` gets a line saying its failure will be ignored, since confirming removes as `--force` does.

"Unpushed" is measured against `origin/<branch>`, never against the branch's configured upstream, and leaves out commits origin's copy of the recorded base or of the trunk (`refs/remotes/origin/<base>`) already has: a branch rebased since its push reports the commits removal would lose (`1 unpushed commit` for one commit of its own), not the base commits the rebase brought in. A base commit origin does not have yet still counts. The base only narrows the number: whether the guard holds is the plain count against `origin/<branch>`, and where a cached base ref would explain every commit (a force-pushed base) the plain count is reported, because a cached ref is no proof origin still has a commit. [`wt ls --json`](#wt-ls) reports the same number as `unpushed`. Proven landing can waive this guard because squash merges leave the original commits outside the base history. Proof requires a merged pull request at the exact head, a checkout that holds only copies of the head its pull request merged from (below), or containment by the base tip currently advertised by origin. A cached ref or local base branch alone is insufficient. Background removal retains the advertised-base proof and checks it again under the removal lock before teardown and deletion; a changed or unavailable base requires a new review. The CLI, TUI and cleanup automations share these checks.

A checkout that holds only copies of the head its pull request merged from is landed: one rebased onto a newer base, or with the base merged in, after the push and never pushed again. Git must have the merged head locally. Every commit the checkout has beyond that head and the base must be a patch copy of one of the head's commits (`git cherry`), or a merge Git reproduces from its two parents (`git merge-tree --write-tree` gives the merge's own tree; at most 8 such merges). Where there are copies, merging the merged head into the base commit the checkout sits on must also give exactly the checkout's tree (`git merge-tree --write-tree <merge base of HEAD and the base> <merged head>`), so a whitespace-only amend or a partial copy is not a copy. This holds for a squash merge and whatever the base did afterwards, a revert included. The board, `wt owed`, cleanup and `wt next` share the proof. The pull request's merge commit then stands for the work when wt asks whether it reached production or a deployed stage. When removal counts unpushed commits on a landed row, copies of the pushed branch (`origin/<branch>`) count as nothing; that check reads Git itself and takes no claim from the caller.

Where that proof does not hold (the merged head is not in the local store, for example), an older one applies. A branch rebased after its pull request merged is also landed: the pull request merged from an earlier head, and every commit the branch has beyond the base tip origin advertises is one whose patch that base already holds (`git cherry` prints only `-` lines, and at least one). Matching patches are not enough on their own: `git cherry` skips merge commits, and it matches a patch the base applied and later reverted. So the range must also hold no merge commit, and merging the branch into that base tip must change nothing (`git merge-tree --write-tree <base tip> HEAD` succeeds without conflicts and writes the base tip's own tree; Git 2.38 or newer). Such a removal carries the same advertised-base proof, and under it the unpushed guard counts nothing when all three hold, and only the `+` commits when some patch is unmatched; a merge commit in the range, a merge that would change the base, a conflict, a base tip that is not fetched, or a failed read keeps the plain count and the refusal. A squash merge gets nothing from this, because a squashed patch matches none of the branch's commits; its proof stays the merged pull request at the exact head. A worktree adopted from an existing branch records the merge base with the configured base as its fork point; one adopted before that existed has no fork point and lands only by a pull request merged at its head or a head the base holds off its own first-parent line.

A worktree's [other branches](#one-pr-per-worktree) hold it too, landed or not: one with an open pull request (`holds open PR #N on <branch>: give it its own worktree with wt new <branch>`), one origin has that GitHub has not answered for within the last ten minutes (`could not tell whether <branch> ... has an open PR`), and commits such a branch has on no remote (`N unpushed commits on branch <branch>`). When the branch is gone both here and on the local copy of origin, the open-PR line says so instead of offering `wt new`: `holds open PR #N on <branch>, a branch that is gone here: merge or close the PR, or retry once GitHub answers`. `wt rm` and `wt clean` ask GitHub once for those branches: every one with no answer, with an open answer, or with an answer over ten minutes old whose branch still exists, so a pull request merged or closed by hand stops holding and a second pull request on an already merged branch is seen. The `c` review does the same; cleanup automations ask nothing and keep the worktree. An open answer whose branch exists neither here nor on origin (origin is asked with `git ls-remote`) is forgotten and holds nothing. A merged pull request holds nothing.

A clone-backed (Rift) worktree owns its refs, so removal also checks its other local branches and its stashes: any whose commits neither origin nor the main clone still holds is a hazard needing `--force`, and proven landing does not waive it. Restack backups of the worktree's own branch are exempt. See [backends](backends.md).

After removing a checkout, wt confirms that Git no longer registers it and runs `git worktree prune` if it still does, so a removed row cannot stay on the board as live. A row whose checkout is already gone (Git lists it as `prunable`) can still be removed (an owed post-merge check is a hazard there too and needs `--force`): wt stops its sessions and dev server, prunes the registration and records the removal, skipping the destroy command because it runs inside the checkout. Its branch cannot be checked for unpushed commits without a checkout, so this needs `--keep-branch`, or `--force` to delete the branch unchecked.

Removal deletes the branch the checkout is on only when wt has a claim to it, and says so when it keeps one (`✓ kept branch main: it is the repository's default branch (origin/HEAD)`). It never deletes, `--force` or not, the configured trunk (`[branch] base`, any spelling), the production branch (`[branch] production`), a `[branch] keep_fresh` base, origin's default branch (`refs/remotes/origin/HEAD`, read locally), or a branch another worktree has checked out. A checkout that left the branch wt recorded for it (`gh pr close --delete-branch` switches it to the default branch) keeps the branch it is on unless forced (`kept branch side: the checkout is on side, not <recorded>, ...`); the TUI's confirm and hazard review show the same line. The CLI, the TUI, cleanup and background jobs share this check.

- `--yes` / `-y` — skip confirmations.
- `--force` — remove despite uncommitted / unpushed work, a stopped rebase, merge or cherry-pick, a failing dev [`stop_command`](dev-servers.md), or anything the worktree [still owes](owed.md): a check in a stage, a pending wake-up, a step that came due. The hook runs only when a server may have left something behind: not for a worktree whose server never ran or was already released by a successful `stop_command` ([dev-servers.md](dev-servers.md)). Without `--force` a failing `stop_command` refuses the removal with the hook's last lines and the `wt rm <slug> --force` hint; `wt clean` and the `c` cleanup keep the row and show that reason. With `--force` the worktree is removed with a warning that names the failure and says that whatever the hook cleans up (containers, databases, ports) may be left behind. A failing `[lifecycle] destroy_command` is a warning either way. A stopped rebase is a hazard on its own because the commits it already replayed exist only on its detached HEAD; while one is in progress the row is also never shown or treated as landed, since a rebase starts by checking out its target and that transient HEAD is often the base tip.
- `--keep-branch` — keep the branch. Deleting it is the default, so `--delete-branch` is accepted but changes nothing; the two conflict.
- `--background` / `-b` — dispatch as a background job (watch with `wt logs <slug>`).

Removal also closes the browser tabs the worktree's agents opened, two ways. It deletes the worktree's `browser-control` session (`wt-<slug>`, the `BROWSER_CONTROL_SESSION` every harness session inherits — see [fleet.md](fleet.md#the-design-responses)), which closes that session's page while the relay still holds a live target for it; and it closes every browser tab parked on the worktree's dev port, by driving the running Chromium browsers over AppleScript. That pass runs only from the GUI login session (`launchctl managername` prints `Aqua`): from a tmux pane or an ssh login, which is where agents run `wt rm` and `wt dev stop`, AppleScript cannot see the running browser and reopens it, and a Chromium browser answers a reopen by coming to the front over whatever you are typing in. There the pass is skipped and such a tab stays open. The second pass exists because the first silently stops closing anything once the debugger detaches from the tab (DevTools opened on it, "Cancel" on the debugging banner, a browser restart) — `session delete` still succeeds and still reports the id, but the tab lives on. Best-effort and silent: no `browser-control`, no relay, no browsing, or no Chromium browser open all mean nothing happens.

Tabs the human attached by hand are released rather than closed — except on the dev port, which is wt's own allocation and whose server is going away regardless, so everything on it goes. A detached tab that is NOT on the dev port (a staging URL, a PR page) has no handle left and survives; `browser-control` offers no way to reach a tab it isn't attached to, and wt won't close one by guessing at its URL.

And it reaps hand-started servers: any process holding a **listening TCP socket** whose cwd is inside the worktree (an agent's backgrounded `pnpm preview`, a stray vite) is SIGTERM'd — SIGKILL'd if it lingers — before the checkout is removed, with a `reaped …` line in the destroy log per kill. The listening-socket filter is the safety boundary: an editor or shell sitting in the directory holds no socket and is never touched. This is the cleanup half of the process contract — the managed half (`wt dev`) covers the one process meant to *outlive* an agent's session; everything else may run unmanaged precisely because destroy guarantees it can't outlive the worktree. Best-effort and silent when nothing is listening, which is the common case.

### `wt next [branch] --title <title> [--slug <slug>] [--issue <ID>|none] [--gh <n>|none]`

Keep a worktree whose PR landed and start its next PR there. An opt-in step for
continuing in the same checkout; worktrees that are never reused are unaffected.

wt points at it where an agent would otherwise keep working on the merged
branch, with one line and never a refusal: `PR #<n> merged; more work here
starts the next PR: wt next --title "<outcome>"`. [`wt status`](#wt-status-slug-state--m-note---risk-r---blocked-on-gate---verify-in-staging-steps---verify-in-production-steps)
prints it on stderr, and wt's [Claude Code hook](#wt-_claude-hook-record---dir-dir-internal)
returns it to the session after a `git commit`. Both read it from local
state alone, never GitHub: the worktree's recorded history says its newest
pull request event is that PR's merge and records the head it landed at, HEAD
holds that head (commits made on top of it still count), and the recorded
fork base does not (after `wt next` the base is a trunk tip that already
holds it). Without that record (the history, a fork base, or a Git answer)
nothing is printed.

It refuses, changing nothing, while a PR from the current branch is open,
while tracked files have changes, and unless the branch's work is proven
landed: origin's trunk (freshly fetched) contains its head, a merged PR from
it has exactly that head (the squash-merge case), or the checkout holds only
[copies of the head](#wt-rm-slug) a PR merged into trunk from (`<branch> landed
(#<n> merged into <trunk> at this head; this checkout holds only copies of
it)`). Then it switches the checkout
to a fresh branch at the trunk tip, records that tip as the fork base, and
deletes the landed local branch. The branch name is the argument (a name
without `/` gets the `[branch] prefix`), or `<prefix>/<slug>-<n>` with the
first `n` from 2 that is unused locally and on origin and has never had a
pull request from this repository: a merged branch is usually deleted, but
GitHub refuses a second pull request from its name. A named branch that has
had one is refused the same way.

Commits made on the branch after its PR merged are carried, not refused,
when they sit on top of the head the merge landed at as the worktree's
history records it (the record the [hint above](#wt-next-branch---title-title---slug-slug---issue-idnone---gh-nnone)
reads), and that head is itself proven landed the same way. It says
`<branch> landed at <sha> (<proof>); the <n> commit(s) on top of it go to the
next branch`, starts the new branch at the old head and rebases exactly
those commits onto the trunk tip (`git rebase --onto`, with hooks switched off
through `core.hooksPath=/dev/null` and no autostash, autosquash or ref
updates, within 5 minutes; commit signing still applies as configured), then reports `carried <k> of the <n>
commit(s) made after the merge`, adding `; origin/<trunk> already held the other <m>` for any it dropped because trunk already holds them.
All the other checks above, the fork-base witness and the refusal when the
branch moved while it ran still apply. It never carries a merge commit: a rebase lays merges flat and would drop what
the merge itself changed, so when any of those commits is a merge it refuses,
changing nothing, and names it (`<branch> has merge commit <sha> after the
merged head <sha>; wt next carries only plain commits, ...`). When the replay
fails (a conflict, untracked files in the way, its time limit, Ctrl+C) the rebase is aborted, the old branch is checked
out again at its head and the new branch deleted, the fork base is restored,
and it exits 1 naming the commit: `commit <sha> <subject> conflicts with
origin/<trunk>; nothing was switched: <branch> and its checkout are as they
were`, or which rollback step did not succeed and how to finish it, followed
by how to carry them by hand (`git branch <branch>-carry &&
git reset --hard <merged>`, then `wt next`, then `git cherry-pick
<merged>..<branch>-carry`). Commits that are not on top of a recorded merged
head are refused as before.

The old title names work that landed, so the next PR must bring its own:
`--title` sets it (source `agent`), and `--issue <ID>` alone takes the
tracker's title, or the bare id if the tracker has none. With neither it exits
2 and changes nothing. This is the one write that replaces a person's title.

The slug, directory, sessions, section, status history and any owed
`--verify-in-*` steps stay with the worktree; only the branch changes. A
review stamp, earned or pending, is cleared (`cleared the <skill> stamp`): it
vouched for the landed work.
Each check still owed, and not already marked by an earlier `wt next`, is
marked as the landed work's and listed (`still owed for #<n>, the <stage>
check: ...`), so the next PR's check
[cannot replace it unseen](owed.md#items). The work is the PR merged into
trunk at exactly the branch's head. Where there is none (a local merge, a PR
merged at another head, no PR) it is the head itself, shown by its short id,
which trunk contains; an older PR of the branch is never named in its place.
If the mark cannot be written the command says so as a `warning:` and the
checks can still be replaced.
Because PRs are matched by branch, the new branch has none: the board,
automations and [`wt fleet`](#wt-fleet) stop treating the merged PR as this
worktree's, and the PR opened from the new branch becomes its PR. With no
commits of its own yet, the worktree is neither landed nor a cleanup
candidate. `--issue` and `--gh` set the same records as
[`wt issue`](#wt-issue-slug----id-id----no-id----clear-id----gh-n----clear-gh)
(`none` asserts no tracker issue, or clears the GitHub link); without them the
links carry over. It holds the worktree's operation lock and refuses rather
than waiting when another operation holds it.

### One PR per worktree

A worktree records the branch it was created for (`wt next` moves the record to its new branch). Any other branch its checkout has been on is an **other branch**: wt reads them from the checkout's own HEAD reflog (`checkout: moving from A to B`), keeps the names a local branch or one of origin's has (the reflog names commits and tags the same way, and a branch may be named like either), leaves out branches another worktree has checked out and the base branches, and records them in the worktree's state, so they outlive the reflog and the worktree. A pull request on one has no row, which is why it is surfaced (`other_prs`, a warn line in the details pane, `+N PRs` in the `wt fleet` table) and holds the worktree against removal. The board's batched GitHub read and the events listener's snapshot ask about each row's recorded other branches along with its own (a recorded merge is left out of these background reads; a removal asks about it again once the answer is over ten minutes old), and each answer is written to the record with the time GitHub was read, not the time it was recorded, so an other branch stops reading `unknown` without anyone asking for a removal. A branch a read did not cover keeps its recorded answer, and an answer read earlier than the recorded one never replaces it. A recorded other branch that gets a worktree of its own (`wt new <branch>`) is dropped from the first worktree's record on the next pass, because its pull request now has a row: only when one inventory listing shows both worktrees, and the adopter is still there when asked again right before the record goes. One pass reads the inventory once and the rows eight at a time.

Two routes lead to a second pull request. After this one merges, `wt next` keeps the worktree on a fresh branch. A follow-up that must wait or stack gets its own worktree, `wt new <slug> --base <this branch>`, gated there with `wt status --blocked-on <gate> --until <condition>` when it must wait for a later release. An existing branch is adopted with `wt new <branch>` once no worktree has it checked out.

In every harness session wt starts (Claude Code, Codex and Pi, the manager and other special sessions included) wt puts a `gh` and a `git` shim first on `PATH`; a shell or diff session does not get them. OpenCode is not covered: see the end of this section. The `gh` shim refuses `gh pr merge --auto` (exit 1, one line: arm the merge with `wt merge`, which enqueues on a merge-queue base, where `--auto` fails with an error that reads like a missing permission, and arms auto-merge elsewhere); `--disable-auto` and every other `gh pr merge` pass. It passes everything else through untouched except `gh pr create`, which is refused (exit 1, two lines naming the routes above) when the pull request would come from a branch other than the worktree's recorded one, or that branch already has an open or merged pull request. In the main checkout, where the main and manager sessions run, it is refused unless the pull request comes from a branch some worktree records (`--head <branch>` opens one on that worktree's behalf, and its row shows it) or from a base no worktree is for, the branches removal never deletes: the trunk, `[branch] production`, a `[branch] keep_fresh` base or origin's default branch, so a release pull request such as `--head staging --base main` opens as usual. The main checkout has no row, so a pull request from any other branch there would be one nobody sees. A pull request for another repository is not checked: one whose `--repo`, `-R` or `GH_REPO` names a repository that is none of the checkout's Git remotes (compared as `owner/name`, whatever the host, URL form or letter case). Naming the worktree's own repository changes nothing, and when the remotes cannot be read `gh` runs unchecked with a log line. Outside a wt worktree, or in a repository wt does not manage, `gh` runs as usual with nothing said. `gh` replaces the shim, so stdin (`--body-file -`) and signals reach it directly. `wt _gh-guard`, which the shim asks, exits `83` for a refusal, a code no other wt command uses. A session whose checkout leaves its recorded branch is told the two routes once per branch, whatever its harness, when that session runs on this machine.

The shim asks the installed launcher (`<install root>/bin/wt`, from the session's pinned `WT_INSTALL_ROOT`), which runs the current release, and only without one the `wt` on `PATH`: a session keeps the build that started it on its `PATH`, and that build may predate the guard. Whatever cannot be checked lets `gh` run. When no `wt` is found, wt fails, or GitHub does not list the branch's pull requests within about 3 seconds, `gh` runs after a one-line warning; a wt too old to know `_gh-guard` (exit 2) lets it run with nothing said. Each refusal and each run the guard could not check is one `warn` line in the application log (`gh pr create refused` or `gh pr create ran unchecked`, with `slug`, `branch` and `reason`). A fail-open the guard never saw (no `wt`, a crashed or too-old `wt`) or that happened before the worktree was known leaves no line.

The `git` shim passes every call straight to git except `stash`, `checkout`, `switch`, `restore` and `reset`, found past git's own options (`-C`, `-c`, `--no-pager`, ...), for which it asks `wt _git-guard`. Every checkout wt manages is shared, the main clone and each worktree alike: the session's own subagents, other sessions, the person and a hot-reloading dev server use it, and wt cannot see them come and go. So the guard refuses, in a checkout `git worktree list` shows and wt lists (the directory's top level must be exactly that checkout, so a copy nested inside one is not it), the forms that discard or replace its files: `stash` except `list`, `show`, `create` and `store` (the stash list is also shared by every worktree, so a pop can take another's entry); `checkout` and `switch` with any argument except `--ours`/`--theirs` (picking a side in a conflict) and `-h`/`--help`, so `checkout -b` too (a second branch is `wt new`, or `wt next` after the merge); `restore` except `--staged` without `--worktree`; and `reset --hard`, `--merge` or `--keep` (`--soft` and a mixed reset keep the files). A refusal is exit 1 with two lines: the command, the checkout (`the main checkout` or `B4 <slug>`), then what to do instead (commit work in progress, read an old version with `git show <ref>:<path>`, or check it out in a copy with `git worktree add <scratch dir> <ref>`) and the override for a step the person asked for: `WT_GIT_GUARD=off git ...`. `wt _git-guard` exits `84` for a refusal, a code no other wt command uses, and logs `git command refused` (`slug`, `command`) at `warn`. Not asked about: wt's own Git calls, which carry `WT_GIT_GUARD=off` (so `wt next` and a restack work behind the shim), a call from inside a Git hook (`GIT_DIR` or `GIT_INDEX_FILE` set, as lint-staged's backup stash runs), `--git-dir`/`--work-tree`, a directory outside every checkout wt lists, and a repository wt does not manage. Like the `gh` guard it asks the installed launcher first and fails open: no `wt`, a failing one or one too old to know `_git-guard` lets git run with nothing said. A Git alias (`git co`) is not recognised.

The `gh` shim does two more things on every `gh` call, and neither can stop the call. `gh pr checks --watch` with no `--interval` or `-i` gets `--interval 30` instead of gh's 10 second poll. And each call appends one line to `<cache root>/logs/gh-calls.log`: the UTC time, the session (`WT_AGENT`, which every session wt launches carries, else the working directory of a call from outside one) and the subcommand words (`pr checks`, `api`), tab-separated. Arguments are never written: a word that is not all lowercase letters and hyphens is left out, and `gh api` is logged alone. Past 512 KiB the file is renamed to `gh-calls.log.1`, replacing the previous one; calls that find it over the cap together rotate it once, behind a `gh-calls.log.lock` file (a directory from an older shim) that is taken away if the log reaches twice the cap with it still there. The guard's own `gh pr list` is not logged.

A remote worktree's session is started by the wt on its own host, so the shim, the guard, both logs and the worktree's recorded branch are that host's; nothing is installed over SSH. A host with no `gh` on the session's `PATH` gets no shim. Inside a harness sandbox that denies writes outside the checkout (such as Codex's workspace-write mode), the call log is skipped and a guard that cannot open wt's state lets `gh` run.

OpenCode's tool shells are not behind the shim. wt starts only OpenCode's terminal client, which gets the shim directory and `WT_AGENT`, but OpenCode runs shell commands in its per-home background service (checked on OpenCode 2.2.2: a shell made through the service's API is a child of the server process and has the server's `PATH`). That service outlives sessions, is shared by every repository, is often started by something other than wt, and wt never restarts it, so no `PATH` wt sets reaches it reliably. In an OpenCode session `gh pr create` is unguarded, `gh pr checks --watch` keeps gh's interval and calls are not logged. The off-branch notice and the removal hold on a worktree with a second branch's pull request still apply.

### `wt orphans [--json]`

Lists your open pull requests in this repository whose head branch is no worktree's recorded branch, each with the command that gives it a row: `wt new <branch>`, preceded by switching the holding worktree back when the branch is checked out there. It makes one GitHub read (`gh pr list --author @me`) and runs only when asked. `--json` prints `number`, `branch`, `title`, `draft`, `url`, `held_by` (the worktree whose checkout was on the branch, or `null`) and `adopt`.

### `wt automations [--json]`

Report whether automations are running for this repository and what is
queued. The engine runs in the wt service, or in an in-process board while one is open, and rewrites
`<cache_root>/automations-queue.<repo_id>.json` when its queue changes and at least once
a minute. This command reads that file: it says automations are not running
when the writer has exited or the report is more than three minutes old, and
otherwise lists each queued fire with what it is waiting for (the target's
session to go idle, recent edits to settle, a cooldown, an action's
requirements, another automation on the same worktree, a free slot of its
class: `2 agent or stack automations already running` or `4 shell or built-in
automations already running`). After the queue, each `mcp.event` rule gets one
`mcp <server> rule <id>` line with its delivery, as `wt doctor` prints it, and
each one with a
[`where` or `exclude` filter](automations.md#filtering-events) gets one
`mcp rule <id>` line: the filter and how many events it dropped today and in
the last 7 days. `--json` prints the report as written; each
queued fire carries its identity as `id`. The app log records when each fire queues and when it
leaves the queue. The TUI title bar shows the same count as `auto N queued`,
or a paused chip while automations are paused.

Watch actions (`wt wake`, `wt notify`, `wt status --until`) queue here too, under the rule name `watch` with what held and the action as the detail. The engine runs for them even with no `[[automations]]` configured, so the command reports the engine's state whenever it has run.

### `wt clean`

Remove every worktree that is merged or whose remote branch is gone. "Gone" is only auto-cleaned when a merged PR confirms the content actually landed; anything riskier is left for an explicit `wt rm`.

**Never forces, and has no `--force`.** Each kept row is one line, `Keeping <slug>: <reason>, <reason>`, most blocking first, in the words the TUI's `c` review uses (one set of phrase rules, `wt_core::cleanup_review::phrase`). A row that [still owes](owed.md) anything gets one phrase per item, in the order `wt owed --slug <slug>` lists them, due first: a [check](#the-check-that-can-only-run-once-it-ships) in a stage, due or not, a pending wake-up (`wt wake`, or a gate's `--then`), or a step that came due and was not closed. A phrase says what the item is and what it waits for: `staging check due`, `production check overdue`, `production check after deploy`, `staging check at 10:32PM`, `step after production deploy`, `step waiting on other work`, and `wake waiting` for a gate's `--then` wake. So a landed row reads `Keeping payments: staging check due, production check after deploy`; `wt owed --slug payments` has each item in full. Other hazards keep removal's own words (`uncommitted changes`, `2 unpushed commits`, `holds open PR #N on <branch>: ...`). When the row's items cannot be read, the removal hazard's `still owes: <headline> (<when>)` line stands instead. Every candidate here has landed by construction, which is exactly when a check comes due, and sweeping the row deletes the obligation along with the checkout; a wake is the agent's promise to come back, and it would die with the worktree. A merge gate alone holds nothing, and neither does a notification. Only rows a person could be surprised to see kept are reported, as in the TUI's `c` review: a row whose work landed or ended with nothing to land, whose status is `dropped`, or whose PR merged or closed. A branch that will never land is still not removed here, because its commits exist nowhere else, and its line says how to remove it deliberately: `Keeping <slug>: dropped (not on <base>), remove with wt rm <slug>`, or `Keeping <slug>: PR #N closed unmerged, remove with wt rm <slug>`. A row whose PR merged but whose landing wt cannot prove reads `landing not proven`. Work that is simply unfinished or not started is kept without a line. With no candidates the command prints `Nothing is ready to clean.` Otherwise it lists them under `Cleanup candidates:` as `<slug>  <why it is safe>  <branch>`, where the reason is `PR #N merged` or `landed on <base>`. Work that [ended with nothing to land](owed.md#the-landed-block) (asserted `verified` or `dropped` with no commits beyond its recorded base and no open pull request, as a task that needed no code) is a candidate too, listed as `nothing to land`. Its removal keeps every hazard an unlanded removal has, so a commit made since, or one origin lacks, keeps it. A candidate holding uncommitted changes is reported as `Keeping <slug>: <hazards>` and kept, however thoroughly its branch landed: "merged" is a claim about the branch, and the working tree answers a different question — a merged worktree collects new edits the moment anyone reopens a session in it. Discarding work stays deliberate and one worktree at a time (`wt rm <slug> --force`). This guard lives here rather than in the backend because no backend supplies it: `rift remove` trashes a dirty checkout, and a rift worktree is an independent clone, so its objects, branch and reflog go with the directory (see [backends.md](backends.md)).

A candidate whose agent is not idle or closed is kept too, as `Keeping <slug>: its agent is not idle (<slot>: ...)`, `a terminal is attached to <slot>` or `an action is running in it` ([owed.md](owed.md#what-holds-cleanup)). Each removal checks that again under its lock and refuses with the reason when an agent started work since.

- `--yes` / `-y` — skip confirmation (required non-interactively).
- `--foreground` — run removals synchronously (background dispatch is the default here, unlike `rm`).
- `--background` — spell out the default background dispatch; conflicts with `--foreground`.

### `wt merge [<slug>]` / `wt merge --cancel [<slug>]`

Arm GitHub's **"merge when ready"** on the worktree's PR — the same action as the button on the PR page, and the same dispatch the TUI's `m` picker row uses. Never merges on the spot: GitHub holds the PR until its requirements are met and merges it then. `--cancel` disarms.

Armed is not landed. A merge queue evicts a PR whose queue run fails or that conflicts with an entry ahead of it, and GitHub turns classic auto-merge off on a conflict or a push it does not trust. Neither tells the arming agent. So whoever arms watches the PR until `state` is `MERGED`: on [`wt fleet --json`](#wt-fleet), an armed PR has a `merge_queue` entry or `pr.auto_merge: true`; an open, non-draft PR with neither (or a queue entry in state `UNMERGEABLE`) has been disarmed. Find and fix the cause, then run `wt merge` again. Re-arming a PR that is still queued or armed is not needed.

wt remembers each merge it arms (the PR, the head it was armed at, when, and whether it was a queue submission or classic auto-merge), from `wt merge`, the TUI's arm and ship, and the background retry alike. `wt merge --cancel` and the TUI's disarm forget it, and so do the landing, the PR closing and the worktree's removal. The [`pr.merge_dropped`](automations.md#triggers) trigger fires when GitHub no longer holds a merge wt still remembers, so a rule can tell the session or the person instead of leaving it to be noticed.

Queue bases use GitHub's [asynchronous merge API](https://docs.github.com/en/rest/pulls/pulls#merge-a-pull-request-asynchronously) with explicit `merge_action=merge_queue`, the displayed head SHA, and rule bypass disabled. wt polls the returned request UUID until GitHub confirms enqueueing or reports failure. An accepted background request is not yet a queue entry. A timeout or unreadable result reports the request's lookup command without automatically submitting another request or falling back to classic auto-merge.

Branches without a queue still use classic `enablePullRequestAutoMerge`, which requires the repository's "Allow auto-merge" setting. The async API's default action can merge directly, so it is deliberately not used for this arm-only command. A definitive queue refusal caused by unmet checks may still arm classic auto-merge, or return exit 75 for pending checks when classic arming is unavailable. Custom actions that call `wt merge {{slug}}` inherit this behavior.

Before arming, wt reads the PR's GitHub stack (the pull request API's `stack` field and the stack's member list). Merging any PR in a GitHub stack merges every unmerged PR below it onto the stack's base at once, so wt refuses, with nothing written, when the stack's base is not the trunk this worktree lands on (`[branch].base`, or the base its fork-base chain ends at; a chain ending at a parent wt no longer has counts as `[branch].base`), or when a PR below it has a trunk branch as its head, such as a `staging → main` release PR. The refusal lists the PRs below and names the one at fault. Fix the stack on GitHub (take those PRs out, or dissolve it) and run `wt merge` again. A stack wt cannot read also refuses; a transient GitHub failure stays retryable. A clean stack on the right trunk arms as usual, and when GitHub refuses merge-when-ready for a stacked PR, wt lists what merging it any other way would land. The TUI's merge and ship keys use the same check.

`--cancel` inspects the PR's actual state and dequeues a queue entry or disarms classic auto-merge. It does not cancel an async request that is still being processed; use the reported lookup command to resolve that request first. GitHub-native stacked PR requests include their open downstack PRs; this does not convert wt's local branch stacks into GitHub-native stacks.

The merge METHOD is likewise not the caller's to choose on a queue base — the queue's own configuration sets it, so there is no `--squash` here.

Exit codes: `0` armed, `2` usage, `75` **temporary** — a required check has not reported for this commit yet, which is a clock rather than a verdict, so the caller should wait and re-run rather than escalate. `1` for everything else. `<slug>` defaults to `$WT_AGENT`, then to the worktree containing the current directory (longest matching path, since one slug is routinely a strict prefix of another).

### `wt doctor [<slug>] [--all] [--json] [--prune]`

Per-worktree health report. Each worktree gets a block of checks: `working tree`, `sync` vs trunk (the commits only the checkout has and the commits only `origin/<base>` has, as `N ahead, M behind`; a warning while the work is still to merge, `info` once its pull request has merged at the commit the checkout is on; a branch with commits after its merge still warns), `dependencies` (a `node_modules` presence check when the checkout has a `package.json`), `operation lock` (`none`, or `info` with the process that holds it, as `held by pid N (<command>)`: a held lock is an operation running now, such as `wt new`, not a fault), `gh merge base` (the `branch.<name>.gh-merge-base` config against the recorded base), `PR / CI`, and `merged` (landed status). A worktree also gets one `automation` warning for each automation fire whose shell run ended with [an exit nobody could recover](automations.md#failure-handling-and-the-breaker) (`<rule>: outcome unknown, not run again: <why>`), for as long as the ledger keeps the fire (30 days). Select one worktree, default to the worktree containing cwd, or use `--all`. Exit code is 1 when any check is an error.

The text report also says, once and before the rows, which problems were reported with [`wt mark --problem`](#wt-mark---problem) in the last 7 days (`info problems: 3 reported in the last 7 days (<file>)`, then the five newest as `  2h ago, <slug>: <text>`; nothing when there are none), each [refused credential](automations.md#refused-credentials) still refused (`warning credential: issue tracker refused since 02:29PM: <what it said>. wt tries it again every 5 minutes, and at once on a refresh (r)`), what GitHub budget is left and what wt has left behind: `info leftovers: 61 installed versions (2.2 GB), 340 action runs, ... can go` counts exactly what `wt doctor --prune` would remove now (the [maintenance pass](updates.md#leftovers-and-the-daily-maintenance-pass), slug records included, which the daily pass skips only with `[maintenance] state_records = false`), `info leftover sessions: main, main-codex ran the removed main slot, ...` names the tmux sessions that slot left on wt's server (wt neither lists, opens nor closes them; the line gives the `tmux kill-session` command), and `info N file(s) from before the native rewrite (75 MB)` sizes the old logs, state backups and migration archive that wt keeps. These, like the budget probe, are read while the rows are, so they add no time. `wt doctor --prune` runs that pass now under the pass's own lock, prints `removed <counts>` or `nothing to remove` (or that another pass is running, and then does nothing), names any check it re-dated, and exits 0; it takes no target, `--all` or `--json`. `--json` prints none of these lines.

The worktrees are read eight at a time. In the text report PR data is display-only and follows the rule of [`wt ls`](#wt-ls): the events listener's snapshot while it is fresh and covers the reported branches or while GitHub's budget holds the daemon's next read back (a line on stderr then says so), then a read wt saved within 90 seconds, else one batched GitHub read, which overlaps the local reads. `--json` always makes that GitHub read itself, as `wt ls --json` always reads Git: its `PR / CI` status sets the exit code and it has nowhere to say its data was a held snapshot. The text report says once, on a closing `info pnpm tree (N worktree(s))` line, that install presence is all it checks of a pnpm tree; `--json` keeps that check on each row. Inside a wt session the first line is ``info `wt` on PATH is the build this session started with (<version>), pinned by design``: the session's pin ([updates.md](updates.md)), not a broken PATH.

Unless `--json` is given, it first prints machine-level banners, only when something is wrong: the main clone is detached or off the configured trunk, stale `claude`/`codex`/`opencode` shims in `<cache root>/shims` (`Claude messaging`; run `wt claude selftest` after removing them), managed Claude Code settings with `disableSideloadFlags`, which keep wt's mod out of the sessions it starts (`Claude messaging`, info), and `wt` missing from or resolving differently on `PATH`. After them it prints `github account`, when GitHub reports a login for the token, and `github budget now`: what is left in every budget window GitHub counts that token in, or `unavailable: <why>` when it could not be asked. A token with no window open gets no budget line. Both are asked live at no GraphQL cost (see [github-events.md](github-events.md#graphql-budget)). With `mcp.event` rules it then prints one `mcp <server> rule <id>` line per rule, grouped by server: its delivery (`stream`, `stream down for <age>, reconnecting (<when>)`, or `poll (<why>)`, such as `poll (past max_streams = 1: rule qa holds chat's stream)`), how long since the server was last heard from for it and since its last event, and its last error, read from the engine's delivery report; one `not delivering` line per server when no running engine wrote one (see [automations.md](automations.md#mcp-events)), then the same `mcp rule <id>` filter lines as `wt automations`. It does not check bundled skill updates (see `wt skills status`) or Codex message transport (see `wt codex selftest`), and it prints no summary table. With `WT_GITHUB=off` the pull-request read and the budget probe are skipped: each row reads `PR / CI: not read: GitHub is switched off (WT_GITHUB=off)` and the banner reads `github budget now switched off (WT_GITHUB=off)`.

- `--all` / `-a` — report every non-main worktree (also the default outside a worktree); cannot be combined with a target. `<slug>` accepts a slug, branch, ID, or unique slug prefix.
- `--json` — machine-readable.

Conditional checks:

- **Dependency directory** reports whether `node_modules` exists when the checkout has a `package.json`. It does not inspect package-manager internals or establish that installed dependencies match the lockfile.

### `wt open [<slug-or-query>]`

Open a worktree in your editor (`[editor] command`; the default is Zed, with focus-if-already-open). Exact slug, worktree ID, or case-insensitive substring; no query ⇒ interactive picker.

## Inspection & maintenance

A failing command prints its operation context and cause, then exits non-zero. Unexpected panics are logged by the application.

### `wt dev <start|reset|stop|status|queue|logs> [<slug>]`

Manage the worktree's `[dev_server]` (see [configuration.md](configuration.md#dev_server--optional-per-worktree-dev-server)). `start` is also restart; `stop` keeps the slug's port reserved; `logs` prints the supervisor pane's recent output. The slug defaults to the worktree containing the current directory.

`stop` also closes the browser tabs that were on the server, matched by the dev port (not by session name, so the login-script sessions actually holding the app open are covered) — both the `browser-control` sessions sitting on that port and, over AppleScript, the browser's own tabs on it (the AppleScript pass only from the GUI login session, as for removal above, so it never brings the browser to the front). Stopping the server strands those tabs on a refused port, so they go with it. The worktree's other browser sessions are deliberately untouched: an agent's reference tabs are not the dev server's. And it runs `[dev_server] stop_command` if the project set one, which is the only thing that releases what the dev command created *outside* its own process tree (docker containers above all).

If `stop_command` fails, `stop` exits 1 instead of claiming the entire environment stopped. `reset` also exits 1 without running the destructive `reset_command`. Both show the stop-hook errors: the wt supervisor has stopped, but external resources may be partly removed or still running. An exited database alone does not prove the rest of a container stack is gone; inspect the reported teardown failure before retrying reset.

Flags:

- `start --rebuild` — reset the project state (as `reset` does) and then start, instead of a plain start.
- `start -- <args>...`, `reset -- <args>...` — extra arguments for this worktree's server, e.g. `wt dev start --wait -- --postgrest`. Each word reaches the `[dev_server] command` as one shell-quoted argument (at `{{args}}`, else at the end), so nothing in them is read as shell syntax. They are recorded with the server: `status` (text and `--json` `args`) shows them; later `start` and `reset` without `--`, the board's `!` picker and crash restarts reuse them; `stop` forgets them. `start` with different arguments, none included, while the server is up or starting exits 1 and leaves it running, naming what it runs with: `wt dev stop` first, or `reset -- <args>`, which stops anyway.
- `logs --lines <n>` (also `-n`, `--tail`) — number of lines to print (default 200, clamped to 1-5000).
- `start --wait [--timeout <secs>]` — when `[dev_server] max_concurrent` is set and the fleet is full, queue until a slot opens instead of refusing. Default timeout 1800s; on expiry it exits `75` like a plain refusal. While queued the slug shows in `wt dev status --all` and on its own board row, so a waiting agent doesn't read as a stalled one.
- `status --all` — the fleet view: slots in use against the cap, every dev server and whether it's up or crashed, the queue with ages and tiers, and the machine's **1-minute load against its core count**. Works from anywhere; it needs no subject worktree. The load line is there because slots ration *stacks*, not load: a test run, a build or a type-check is neither queued nor counted, so every slot can read healthy on a box that is far past capacity (observed: 3 of 4 slots in use at load 84.9 on 12 cores). Past 2× cores it says so, and points at `wt perf` — a test timing out on a saturated box is measuring the box.
- `queue` — print the wait queue. `queue <slug> --first` moves a waiter ahead of every ordinary one; `queue <slug> --normal` gives its place back. See below.
- `status --json` — machine-readable form of either view.

**`start` JOINS a launch already in flight instead of restarting it.** `start` is also `restart`, and killing a *running* server to bring it back on new config is the point of that — but a supervisor still in its startup phase is a different thing, and killing one is destructive in a way nothing downstream can see. The sequence that found it was wt's own advice: `wt dev reset` ends by launching and returns 0, and the banner used to say "run `wt dev start --wait` to wait for it", which killed the launch it had just made, mid-boot, against an environment whose state the reset had just dropped. Two worktrees hit it independently. The crash has two faces (a database connection error while the baseline migration applies; "did not return the local URL and service-role key" with every service stopped), and the residue is worse than the crash: a half-initialised volume survives, so the next start finds an existing environment, takes its reuse path, and never re-provisions what only a fresh initialisation creates — a storage catalog reading 0 of 22 buckets while the migration ledger reports fully migrated. That also explains the intermittency: only a kill *during* initialisation leaves the broken volume. The banner now names the `--wait` on the command you actually ran.

**Exit `75` from `start` means the concurrency cap is full, not that anything is broken.** It's sysexits' `EX_TEMPFAIL`; retry later, or use `--wait` and let wt do the retrying. The refusal names who holds the slots, and names crashed holders specifically — a parked supervisor still holds its slot (its containers are still up) and is the cheapest one to reclaim. Semantics: [configuration.md](configuration.md#max_concurrent--the-load-governor).

**`wt dev queue <slug> --first` is how one worktree goes first, and it exists because asking nicely loses a race it cannot win.** Getting an urgent worktree (a coded fix for a live data-loss bug) to the front of a full queue used to take four messages: ask a holder to release, ask the queue leader to step aside, watch the freed slot go to that leader anyway because a promotion is instant and a message to an agent is not, then ask for it back. Three agents cooperated correctly and the ordering still came out wrong, because nothing was written down when the slot opened.

Promotion edits the waiter's own queue entry, so it needs nothing from the promoted agent — its next poll re-reads the queue and finds itself at the front. There is no window to lose. It is a **tier, not an index**: `--first` sorts ahead of every ordinary waiter with arrival order preserved inside each tier, so nothing has to be renumbered when a waiter joins, leaves, or is pruned for having died. And it inherits the waiting room's self-expiry — the priority lives in the waiter's file and is gone with that pid, so a promotion covers the current wait and no more. Re-queueing later starts ordinary again, deliberately: if it still matters, whoever has the fleet context says so again.

Two rules follow from where the knowledge lives. Only an already-queued worktree can be moved (`wt dev start --wait` first), because a priority with no waiter attached has nothing to expire it. And **a worktree cannot promote itself** — relative urgency across a fleet is not knowable from inside one of them, every task looks urgent to the agent doing it, and a tier anyone can claim is a tier everyone claims; the refusal points at `wt manager send`. A human's shell carries no `WT_AGENT` and is never caught by this.

A plain `wt dev start` normally takes any free slot without consulting the queue — an ordinary waiter loses at most one poll interval, and being told "full" while a slot is visibly free would be the worse lie. It does **not** barge past a promoted waiter: that is a deliberate decision rather than a default, and the refusal says so specifically ("a slot is free but held for X") rather than reporting a capacity problem that would send the reader hunting the wrong worktree.

`logs` falls back to a saved copy of the scrollback when the session is gone: a parked supervisor's pane is captured to disk before anything reclaims its slot, so the crash report outlives the pane that held it.

### `wt logs [<slug>]`

Print the last 200 lines of a destroy log and, on a terminal, keep following it (`tail -F`). The worktree is named by slug or ID, a removed one by the ID it held last. No slug ⇒ the most recently modified log. When stdout is not a terminal, or with `--no-follow`, it prints those lines and exits 0, so a script or an agent's tool call never blocks on it. With no log to show it says so on stderr and exits 1.

### `wt perf [--json]`

One-shot perf snapshot framed as **wt-downstream vs the rest of the machine** — the headless form of the TUI's [`P` overlay](tui.md#perf-overlay-p): verdict numbers, per-category and per-worktree-session breakdowns, the heaviest processes on both sides, and any leaked headless wt instances. The default output is the same plain-text report the overlay's `i` key sends, written for handing to an agent ("is this load reasonable, and if not, whose is it?"); `--json` emits the raw `PerfSnapshot` instead, including `cores` (the CPU ceiling is `cores × 100%`) and the one-line `verdict`. On macOS, `ps` `%CPU` is a decaying average over up to one minute, not an instantaneous profile. Agent sandboxes such as Codex's deny process inspection. When `ps` cannot be spawned, `wt perf` still exits 0 with the machine line (cores, memory, load average, read through system calls rather than `sysctl`) and says the process list is unavailable; `--json` then emits `process_probe_available: false` with an `unavailable_reason` instead of a `PerfSnapshot`. Rerun with escalation for the process breakdown.

Both the CLI and the TUI's `P` overlay root the tree at every live wt instance in the process table, so a running TUI counts as "us" rather than showing up as an outsider.

On macOS `wt perf` (not the overlay) also compares `kern.maxvnodes` with the files the fleet tracks, the entry counts in the index headers of every checkout Git lists, main clone included. When the fleet tracks more files than the kernel caches vnodes for, every Git status sweep (`wt ls`, `wt fleet`, the board) evicts what the last one read and starts cold, and the report ends with one line: `vnode cache too small for the fleet: kern.maxvnodes is 263168, the 39 checkouts track 624039 files, ...` with the command to raise it, `sudo sysctl kern.maxvnodes=<n>`. `<n>` is 1.5 times the fleet's files rounded up to a multiple of 65536 (983040 for that fleet); the line also states the kernel memory that many vnodes take at least (504 bytes each, the vnode, name cache, UBC and pager zones as `zprint` sizes them; APFS keeps more per file that `zprint` does not name, so no cap is derived). wt never changes the setting, and a `sysctl` change lasts until reboot. `--json` carries the same as `vnode_shortfall` (`max_vnodes`, `tracked_files`, `checkouts`, `suggested`, `suggested_bytes_at_least`), or `null` when the cache holds the fleet, on other platforms, or when a read failed.

Downstream means process ancestry, not task ownership. An agent's tools can be
launched by an external daemon and appear outside wt. Only the six outsiders
with the highest sampled CPU are retained, including in JSON; a slow check
with low CPU can be absent. Recheck PID, working directory, command, elapsed
time, and accumulated CPU time before claiming that checks still overlap.
Process memory is RSS, which omits compressed and swapped pages; it is not
the process's physical footprint. Neither the aggregate memory number nor
cumulative swap counters establish current thrashing. Use interval samples
and keep observations separate from explanations.

When checks overlap, confirm which owned runs are still active before starting
a replacement. For suspected contention, compare a single owned run on unchanged
inputs, recording wall time, CPU time, diagnostics, and host load. Investigate a
timeout without a source diagnostic before attributing it to a code regression.
If the compiler offers concurrency or memory controls, compare a command-scoped trial on the same
inputs before recommending limits; one slow run does not justify fleet-wide
defaults or stopping another task.

### `wt base <slug>` / `wt base set <slug> <ref>` / `wt base clear <slug>`

An unknown or ambiguous slug exits 1 with the reason.

Show or change a worktree's fork base. `clear` returns its parent to trunk while retaining the saved commit anchor, so a later restack can still distinguish the parent's work after a squash merge. Explicit `set` records a merge base and rejects stack cycles. This record is the stack primitive (see [stacked-prs.md](stacked-prs.md)): the TUI's base row, stack grouping, sync counts, and diff all resolve against it, and `wt restack` replays onto it.

### `wt status [<slug>] [<state>] [-m <note>] [--risk <r>] [--blocked-on <gate>] [--verify-in-staging <steps>] [--verify-in-production <steps>]`

Show or assert a worktree's **work status** — the agent-declared lifecycle state (`todo`, `working`, `review`, `needs-testing`, `needs-human`, `ready`, `verified`, `dropped`), rendered as the list pane's leftmost colored dot and used for the section-internal auto-sort. The primary caller is a coding agent inside the worktree (cwd resolves the target; a slug/branch arg overrides), and the output deliberately teaches: every transition prints a short guidance footer with the expected next step, bare `wt status` prints the vocabulary (after the status inside a worktree; alone, with exit 0 and without reading any state, outside the worktree root instead of erroring), and errors restate the rules. `WT_NO_HINTS=1` silences the footers.

Inside a worktree, bare `wt status` (naming no worktree) ends with one `next:` line for that worktree, derived from what wt already holds, and with nothing when there is nothing to say: something due (`due now: <item>; do it, then wt done <id|stage> -m "<evidence>"`, or how many are due and the first), else a gate nothing watches (`wt status --unblock` once it holds, or `--until <condition>`), else the state's own step: no status yet (`wt status working once work begins`), `todo`, `working` and `review` (test it, then `ready`), `needs-testing` (`the verification is yours, not the human's`), and `ready` with commits since it was asserted (assert it again for the new head) or, with `[guides] enabled`, no guide that describes the head (below). `needs-human`, `verified` and `dropped` add nothing, nor does a worktree whose PR merged, whose `wt next` hint is the step. The owed list, and with it the row's landing, is read only for a row that owes something. `--json` is unchanged, and `WT_NO_HINTS=1` drops the line.

With `[guides] enabled`, `wt status ready` and bare `wt status` on a `ready` row say when no recorded guide describes the head: `no change guide recorded (<n> lines changed): publish one and record it with wt guide <url>, unless your instructions exempt this change`, or `the change guide describes an older head (<n> lines changed): ...`. The count is `git diff --shortstat` from the recorded base on origin (the local base when origin has none), so the agent can apply its own size threshold; a branch with no changes gets no line.

Inside a worktree whose PR merged, bare `wt status` and an assertion of any state but `verified` or `dropped` end with the [`wt next` hint](#wt-next-branch---title-title---slug-slug---issue-idnone---gh-nnone) on stderr. An assertion that reads the owed list also takes its landing: a branch that list shows landed with no PR on record gets `<branch> landed; more work here starts the next PR: wt next --title "<outcome>"`. The hint costs no GitHub read and is not one of the footers `WT_NO_HINTS` silences.

`wt status [<slug>] --json` shows one worktree as a single object with the shape of one `--all --json` entry; with no slug outside a worktree it exits 1, and `--json` on a write is refused. A value flag (`-m`, `--note-only`, `--blocked-on`, `--verify-in-staging`, `--verify-in-production`, `--examined`, `--then`) whose value is exactly another flag of this command is refused with exit 2, naming the flag that lost its value: `--verify-in-staging -m "note"` would otherwise take `-m` as the steps. An unknown state is named in its error. A status change keeps an existing gate and its `--until` watch, and says `still blocked on: <gate> (a status change keeps the gate; wt status --unblock clears it)`. `verified` and `dropped` clear the gate, and the output then says `gate cleared (was: <gate>)`. Starting work that a gate asserted on `todo` held back clears that gate and says `start gate cleared (was: <gate>)` (below).

The rules that make statuses trustworthy are enforced here (the TUI's `u` picker is deliberately lenient for the human):

- `needs-human` requires `-m` naming exactly what's needed AND what was already tried ("blocked on X; tried Y, Z") — it's the only state that means "the human must act". Asserted by the worktree's own agent (`WT_AGENT` is the row's slug), the note must carry `ASK:`, `RECOMMEND:` and `WHY:`, in any letter case; a note without them is refused with exit 2, naming the labels missing and the command to run instead: `wt status needs-human -m "ASK: <the question, one sentence> RECOMMEND: <the default action, one sentence> WHY: <the fact that decides it>"`. The manager writing another row's status, and a person (no `WT_AGENT`), are not held to it.
- `dropped` requires `-m` saying why the branch will never land (superseded, duplicate tracker id, deliberately not pursued) and takes no `--risk` — risk is a merge concept and nothing is being merged. It is the OTHER terminal state: where `ready` asks for merge attention, `dropped` asks to stop being looked at, so the row sinks below `todo` in the sort (a dim circle-slash dot) instead of wearing a fake `ready` whose note says "nothing to merge" — which would defeat the risk field's whole triage-without-reading-notes purpose. Merged/gone stays derived and is not this: `dropped` is the assertion the machine cannot make (a closed PR isn't proof — branches are dropped pre-PR, and closed PRs reopen).
- `verified` requires `-m` saying what was checked and where, and takes no `--risk` — the merge already happened. It means *merged AND confirmed in the environment the change actually deploys to*. On a row that owes checks it closes them with that evidence: every check that is due, or, when none is due, the earliest-stage one still open (the agent may have confirmed the deploy itself). **The state becomes `verified` only when no check remains.** Otherwise the state, note and timestamp stay as they were and the reply says `still owes the check in <stage>: the status stays <state> until it is closed`. [`wt done <stage> -m`](#wt-done-idstagingproduction--m-evidence---again-condition---slug-slug) closes one check by name the same way. A bare `verified` would be the same unevidenced claim the obligation exists to replace. It is also how work whose deliverable is not a PR ends (a plan, an investigation, an ops run): with no commits or changes of its own, the row has [ended with nothing to land](owed.md#the-landed-block), so the board shows it under Landed and cleanup removes it.
- `ready` requires `--risk low|medium|high`, and medium/high additionally require `-m`. Asserted by the worktree's own agent, it requires `-m` at every risk, in the handoff shape: a first stretch saying what changes, then `REVERT:` and `IF WRONG:` (`UNTESTED:` is optional), checked on the note as it will be stored, so an `--append` counts what it adds to. A note without them is refused with exit 2 and nothing is written: `ready needs its note in the handoff shape; missing <labels>. Assert it as:` followed by the command with the given risk filled in. Length is never refused (below). The manager and a person are not held to the shape. **Risk means the asserter's residual uncertainty after testing, not the change's blast radius** — blast radius is already on the PR; confidence is the one thing only whoever did the work knows, and it's what the human sorts by when merging without reading the code. `low` = verified in a real environment, or pure logic with tests that fail against the old code; `medium` = correct by construction and unit-tested but never exercised for real, or plainly revertable but broad; `high` = something material is unverified AND backing it out isn't a plain revert. So a migration verified end to end on dev is genuinely `low`, and an untested one-line frontend change is not. Read as blast radius the field collapses (every migration `medium`, every tweak `low`) and carries no signal at all. A `ready` on a branch with no commits or changes of its own and no merged PR prints a line pointing at `verified`: nothing there will ever be merged, so the row would wait under its section indefinitely.

**`--blocked-on "<gate>"` decorates a `ready` that must not be merged yet.** It is not a seventh state, because "the work is finished" and "it cannot land yet" are two facts and a state can only carry one of them — which is exactly how this went wrong. A worktree whose migration would have broken guest join on every shipped mobile build asserted `ready --risk low` while writing `BLOCKED ON A MOBILE RELEASE` into its own note, one field to the left; the fleet manager read the state, put the branch in a merge order, and told the human it was mergeable, twice. Prose beside a field loses to the field, so the gate is a field and the *rendering* changes with it: the row drops out of the merge band in the sort, its dot becomes a warn-colored circle-slash instead of ready's green, the details banner reads `blocked · ready` with the gate on its own full-width line, `wt fleet` shows `blocked/ready`, and a `status.ready` automation does not fire (a "this is yours to merge" banner is the same misread, amplified).

**The state supplies the verb.** `ready` + gate means *do not merge yet*; `todo` + gate means *deliberately not started yet*, which is the more common one in practice. A fleet coordinator holding fourteen worktrees on an unlanded credentials file had nowhere to say so, so the policy lived in section names it had invented ("Held: prompt written, deliberately not started") plus its own memory of which gate applied where and what would clear it — none of which survives a compaction. A gated `todo` reads as held rather than merely untouched, and sorts below the todos someone could actually pick up. A gate asserted while the status is `todo` is a **start gate**: it says why the work has not started, so the next status that is not `todo` clears it, prints `start gate cleared (was: <gate>)` and cancels its `--until` watch, which the command names like any cancelled watch. Asserting `todo` again keeps it, and a `--blocked-on` on the new status sets that gate instead. What decides is the state the gate was asserted in, stored on the record as `blockedOnState`, not the state it sits on: a gate asserted on `ready` and carried through `todo` is still a merge gate and is kept when work starts again, and a gate amended in place with `wt status --blocked-on` takes the state it is amended on. A record written before that state was stored is read by the state its gate is found on. A gate is set on no other state: the in-flight states describe work in motion, where "blocked" already has a word (`needs-human`), and `dropped` waits on nothing.

For the `ready` form, scope is exactly *do not merge yet*, and the test is whether **merging makes something worse than not merging**. A revocation landing before the mobile build that tolerates it breaks every shipped client the moment it merges: gate. A migration someone applies by hand, or functions to redeploy: not a gate — merging causes nothing until someone follows through, and forgetting leaves the status quo intact.

That second case is the boundary that will erode the field if it is let in, because the two feel alike. A policy tightening whose migration is manual is **safe to merge and dangerous to forget**: unapplied, the bucket stays exactly as open as it is today, and the only new harm is a PR that reads as shipped. That hazard is real and it is what a step in the [owed list](owed.md) is for (a `wt wake` for after the merge, or a `--verify-in-*` check) — tracked until it is closed, and not a reason to hold the merge. "Merging has a consequence somebody must follow through on" is not "merging is unsafe"; admit the first and the field comes to mean "read the note", which is what it replaced. The flag is refused on any state but `ready` or `todo` (still working on it is `working`; blocked on the human to make progress at all is `needs-human`).

A gate set without `--until` never expires, so it clears when someone says so: `wt status --unblock` amends in place, keeping the state, risk, note and timestamp. Because the timestamp is kept, the `status.ready` fire suppressed while the gate stood is still unconsumed and lands when it clears. A gate left set after it cleared parks a mergeable branch, which is the safe direction to be wrong in; the record's age is what flags one worth re-checking. A status change, from the CLI or the `u` picker, keeps a merge gate and its `--until` watch. A gate is set only on `ready` or `todo`, so a merge gate carried by a later status change can sit on any state but `verified` and `dropped`, and the row reads `blocked/<state>` in `wt fleet`. `--unblock` takes no state (`--unblock clears the gate on its own, and a status change keeps it: run wt status --unblock, then assert the state`, exit 2).

**`--until <condition>` makes the gate clear itself.** Most gates wait on something wt can observe: another PR reaching production, the next release, a secret being set, a time. `wt status ready --risk low --blocked-on "needs #3806 live" --until pr:3806:production` records the gate and a [watch](#wt-wake-condition--m-prompt---before-release---slug-slug) that clears it when the condition holds; the command prints what will clear it. `--until` repeats (all conditions must hold) and takes the same condition grammar as `wt wake`. It needs a gate: `--blocked-on` in the same command, a gate the status change carries, or with no state the gate already on the record. With `verified` or `dropped` it is refused (exit 2), since those states hold no gate. `--then "<prompt>"` also wakes the worktree's session with that prompt once the gate has cleared. Running `--until` again on the same gate replaces the watch that clears it; without `--then` the new watch keeps the wake the old one had, and the command says so (to drop the wake, cancel the watch and set `--until` again). The same command twice sets nothing new. Whether it rewrites the gate's text or sets `--until` again on the same gate, a command whose `--until` leaves out something the watch it replaces waits for is refused with exit 2 and nothing written: a condition it does not name, a delay cut short (`merged+14d`, which reads `14d after merged` or, for a condition that can stop holding, `for 14d`, replaced by `merged`), or an earlier time. The refusal names what would go and shows the old and new conditions side by side; repeat what should still hold, or pass `--replace-until` to clear the gate on the new conditions alone. A condition that already holds for good (a time gone by, a stage reached and latched) is not counted as left out; neither is the row's own stage spelled as `wt:<own slug>:<state>`, nor the landing commit wt wrote in place of a pull request's or removed row's stage once it knew it, which any condition reaching the same stage repeats. Adding a condition, waiting longer or later, or a new gate with no `--until` (which cancels the watch and names it, leaving a gate that only `--unblock` clears) needs no flag. A line starting `hint:` says what a condition means in this repository (for example that `production` means merged where there is no production branch or probe); it is not the status note. A condition that cannot be read is refused before anything is written, and so is a bare `--until`: that is what the shell leaves of `--until #3806`, because an unquoted `#` starts a comment. The clearing is the same write `--unblock` makes (state, risk, note, author and timestamp kept, so a held-back `status.ready` rule fires), it happens only while the gate still reads the text the watch was set for, and it does not wait for the session to be idle. `--unblock`, `verified` or `dropped`, a new gate text and `--clear` all cancel the watch with the gate, whether or not its conditions had already held, and its `--then` wake goes with it: the gate that wake was to follow is gone. The command names each watch it cancelled and the wake it would have sent. If the gate was cleared or rewritten by a build older than v0.1.73 (which cancels no watches), wt finds the gate changed when it comes to clear it, drops the watch whole and records why in the history.

**The `ready` note has a shape and a budget** (both taught in the command's own output): ~400 characters of fragments — one line of what changes in user terms, then `REVERT:` ("safe", or "no:" and the shortest true reason), `IF WRONG:` (who sees it, where it shows + the symptom), and `UNTESTED:` omitted entirely when nothing is. Detail belongs in the PR body; the note may point at it. The fields are the questions someone merging unread code actually has — `REVERT` is the one nobody volunteers unprompted and the one that decides whether a bad merge costs thirty seconds or an afternoon, and `UNTESTED` is the honest twin of the risk level (omitting the line is what makes its presence a signal). The budget is load-bearing rather than style advice: each agent judges its own note in isolation and never sees the wall the human reads at once, so "concise" loses to "thorough" every time it's left to judgment. A `ready` note more than 25% over budget gets a hint naming its length; nothing is ever refused for being long. What is still owed is not part of the note (below).

A gate clears on exactly the conditions `--until` names, whatever else its text says. When they are a time alone, or the text names more than they cover (another pull request, or a second thing joined with "and", "then", "+" or ";"), the assertion prints one note and still sets the gate: `this gate clears <when>; anything else it names is not checked`.

**What is owed is tracked, not written in the note, and it is the agent's.** A ready note used to carry phased lines (`OPS BEFORE MERGE:`, `OPS AFTER MERGE:`, `OPS BEFORE RELEASE:`, `OPS AFTER RELEASE:`), and prose beside a tracked field drifts from it: notes promised steps nothing came back for. The [owed list](owed.md) is the record instead. `wt status` refuses a note containing any of those four labels, once, with where each kind goes: a gate before merging is `--blocked-on "<why>" [--until <condition>]`; a check once deployed is `--verify-in-staging "<steps>"` / `--verify-in-production "<steps>"`; any other step to come back for is `wt wake <condition> -m "<what to do>"`; a step before the next production release is `wt wake staging --before-release -m "<what to do>"`. A note may say `OPS: none`, and only while the list is empty: a note supplied with `OPS: none` while the worktree owes something is refused (`drop "OPS: none" from the note, or close what is owed first`). Both rules look only at the text this command supplies (`-m`, `--note-only`), never at a carried or appended older note; a carried `OPS: none` is instead taken out when the worktree comes to owe something, and `wt wake` says so (`the status note no longer says "OPS: none": this worktree owes something now`). A `ready` with an empty list and no `OPS: none` gets a one-line hint, not a refusal. The agent that owes a step performs it, asking approval where the action needs it; there is deliberately no field that assigns a step to the human, because such a field becomes where agents put work they would rather not do. Automation that ships with the change (a checked-in migration the normal deploy applies) beats a manual step, and a step the normal merge and deploy flow already performs is not owed and is not recorded.

**`-m` replaces the note, and the replaced text is echoed back.** Notes are durable, cross-session, human-facing state, so a one-clause `-m` on a routine transition used to silently destroy whatever was there (observed: a redeploy list, a schema-version warning, and which functions had been verified, all lost to `review -m "addressing review findings"` — with nothing in the output to suggest it). Now any note that stops being the record's note is printed back under `previous note (now gone)`, which puts it in the scrollback of the process that caused the loss at the moment it happens — recovery is a copy-paste, and after a compaction that matters, because the agent can't retype what it no longer remembers. `--append` adds to the existing note instead of replacing it (works with `-m` and `--note-only`). A fresh assertion still starts a clean note when none is given — a `needs-human` note riding forward into `ready` would be worse than losing it — but that drop is now reported the same way.

States accept unique prefixes plus `nh`/`nt` aliases. `--clear` drops the record, `--all [--json]` prints the fleet overview (the manager session's eyes) — the JSON form carries each row's manual `section` (the human's grouping intent) and appends the same recently-removed rows as `wt ls --json` (`kind: "merged"|"removed"`, `pr`, `archived_at`, `work_state`, `verify_after_merge`, `verify_in`, `verification_owed`, `owes`, `owed_phase`), so an all-merged fleet is distinguishable from an empty one. **Branch on `kind` before reading anything else**: live rows are `kind: "live"` and are the only ones carrying `state`/`risk`/`note`/`at`/`by`/`stale`, and in a fleet where most worktrees have landed the removed rows are the majority, so iterating and reading `.state` throws on the first one. Two in-place amendments edit an existing record without faking a fresh assertion (both keep the state, `at` timestamp and sha, and both error when no status is asserted): `--note-only "..."` rewrites the note alone, and `--risk <r>` **with no state** re-judges the risk alone (optionally with `-m` to replace the note too). Re-judging is expected — risk is a confidence call that moves as testing lands — and having to restate a whole assertion to move it is what drives agents to append to notes instead of fixing them. Each record stamps the assert time and HEAD sha, so both the CLI and the details-pane `status` row can flag a status that predates newer commits. It also stamps **who asserted it** (`by`, from the `WT_AGENT` identity wt puts on every session it launches: a worktree slug, or `manager`; absent for the human's `u` picker and for a plain shell — and flat as `.by` on this surface, against `.work.by` on `wt fleet --json`). Statuses are routinely asserted on a worktree's behalf — the manager sharpens a `needs-human` note once it has triaged — and without the stamp the record can't say whether the claim comes from the worker that hit the blocker or from the coordinator that confirmed it. The CLI prints `via <who>` only when it wasn't the worktree's own agent, and [automations.md](automations.md#a-briefing-never-echoes-its-own-audience) covers the other thing it buys. Re-asserting an identical status (same state, note, risk, and HEAD) is a no-op that keeps the original timestamp — agents and hooks can assert freely without re-narrating (and re-toasting) the same news in every watching TUI. Statuses also ride `wt ls --json` (`work_state`/`work_note`/`work_risk`/`work_blocked_on`/`work_verify_after_merge`/`work_verify_in`/`work_at`), which carries them across SSH for remote worktrees.

**The merge gate is on every status-carrying surface, and it overrides `state` on all of them.** `blocked_on` here (flat, like `.by`), `.work.blocked_on` on [`wt fleet --json`](#wt-fleet) (nested, like `.work.by`), `work_blocked_on` on `wt ls --json`. Non-null means **do not merge**, whatever `state` says — a consumer that reads `state == "ready"` alone repeats the failure the field exists for. `--unblock` and a met `--until` watch are the only things that clear it, besides `verified`, `dropped`, `--clear` and, for a start gate, the status that starts the work; a new `--blocked-on` replaces it.

**So is the post-merge verification, and it reads the opposite way.** `verify_after_merge` and `verify_in` here (flat), `.work.verify_after_merge` and `.work.verify_in` on `wt fleet --json` (nested), `work_verify_after_merge` and `work_verify_in` on `wt ls --json`. `verify_in` is `staging` or `production`; a record written before the stage existed has no `verifyIn` and reads as `staging`, which is when it used to come due. These keys are the legacy single-check view: they carry the first open check, staging before production, so a row owing both stages shows only staging here. Non-null means the branch **should** be merged; on a row that already has, it means the check has not happened and the worktree is deliberately being kept alive for it. `wt fleet`'s work column renders a landed row that still owes something as `due/<state>` or `waiting/<state>`, from the same `owed_phase` the JSON carries (a landed row that owes nothing shows its plain state, and `blocked/<state>` is only for a row whose work has not landed) — and it resolves "landed" from the local merged/gone signals as well as the PR, because a squash merge the PR fetch missed would otherwise read as a plain `ready` on the exact row this is for.

**Read `owes` and `owed_phase` for what a row still owes.** Every row of `wt status --json`, `wt status --all --json`, `wt ls --json` and `wt fleet --json`, live or removed, carries `owes`: the array of items [`wt owed --json`](#wt-owed---all---json---slug-slug) prints under the same key (`id`, `kind`, `state`, `stage`, `when`, `what`, `before_release`, `overdue`, `due_at`), top level on the row like `watches`. `owed_phase` is `due`, `waiting` or `done` once the row's own work has landed and `null` before, or when the landing could not be read (`landing`, beside it on every row, says which: `landed`, `not_landed` or `unknown`). A landed row whose `owed_phase` is `done` owes nothing; anything else is being kept for what `owes` lists. A live row also carries `stamp`: `null`, or the review stamp its status holds as `{"skill", "sha", "at", "current"}`, where `current` is whether HEAD is still the stamped commit.

#### The check that can only run once it ships

`--verify-in-staging "<steps>"` and `--verify-in-production "<steps>"` record it. A worktree owes at most one check per stage and may owe both: the flags can be given together, each sets its own stage's check and leaves the other alone. Other steps for a stage replace its check, except a check an earlier PR of the worktree left owed (`wt next` marks them): that one stays owed as a wake step for `pr:<n>:<stage>` (`commit:<oid>:<stage>` where the work had no PR), set in the same write, and the command prints `the <stage> check of #<n> is still owed, now as step <id> (...)` with how to close or cancel it. The step is due since the check was. When the worktree has no room for the wakes this needs, the command fails and writes nothing. The same steps given again take that check up for the current PR instead. `--no-verify-in-staging` / `--no-verify-in-production` stop owing one without running it (`✓ <slug> no longer owes the check in <stage>: <first line>`), under the same authority as any amendment. There is no stage-less form: the old `--verify-after-merge` is refused with a pointer to these two, because when the check can run is half of what the asserter knows and the half the next agent cannot reconstruct.

- **Staging** comes due when the branch lands on `[branch] base`, the environment that branch deploys to.
- **Production** comes due when the landing reaches [`[branch] production`](configuration.md#branch) (the exact merge commit, as the list's release glyph proves it). With no separate production branch configured, landing on base is the release, so both stages come due at the merge.

With an [`[environments]` deploy probe](configuration.md#environmentsstaging-and-environmentsproduction-optional-deploy-probes) for the stage, the check comes due only once that stage is running the landing; until then the banner reads `awaiting staging deploy` or `awaiting production deploy`.

Until a production check is due the row stays as asserted (`awaiting production · ready` in the details banner) and needs no one; the worktree is still kept from cleanup from the merge on, because the obligation exists from then. When a check comes due wt wakes the worktree's session with its steps (the built-in [`wt.check`](automations.md#the-built-in-check-wake)); a configured [`status.verification_due`](automations.md) rule that prompts that session takes its place.

Some claims can only be proved by the deployed environment: an OAuth consent screen against the real provider, a live third-party callback, an SDK with no local double. The work finishes, tests as far as local allows, goes `ready`, merges — and the actual verification never happens, because by then the row has sunk to the bottom of its section, the worktree is a `wt clean` candidate, and the context is gone. The workaround people invent is to remember not to delete the worktree, which works exactly as long as they remember.

The test for asserting it: **is there a claim in this branch that only the deployed environment can prove?** If so, name the exact STEPS in the field, not in the note. The agent that eventually runs them is not the one that wrote it, and may be reading it after a compaction.

**It has a shape, and no length budget** — an opening line that works as a headline on its own, optionally why a local run cannot prove the claim, then `STEPS: 1. … 2. …` numbered from 1. Line breaks are kept: the details pane, the prompt that brings the check due and the `what` of `wt owed --json` show the lines as written, and one-line surfaces (`wt owed`, `wt status`, history) show the first line or the text joined with spaces:

```
Only a real Twilio callback can prove this. Local dev holds TEST credentials
that cannot reach the Video API (error 20008).
STEPS: 1. Confirm the deploy landed BEFORE believing any negative. 2. Create a
guest-only meeting and open its guest link. 3. Assert the ParticipantIdentity
is guest_<name>_<epochms>-<16 hex>.
```

Write the steps in full: this is the one field deliberately allowed to be verbose, because the literal strings *are* the payload (the exact identity format, the exact log line, the error code) and a tidier summary of them is a lossy rewrite of a spec. Nothing in wt ever summarizes it. The shape is instead what lets the surfaces stay readable **without touching the text**: the details pane collapses it to its opening lines until the branch lands (`V` expands, see [tui.md](tui.md)), while the attention feed and the owed list (`check: <first line>`) carry the opening line. Every one of those recovers the full field from the record — `wt status <slug>`, `--json`, and the log file always print it whole. Which is also why the opening line has to stand alone, and the steps have to be numbered: an unnumbered wall cannot be counted, previewed, or resumed halfway.

**It is the opposite of `--blocked-on`, and confusing the two would destroy it.** A gate holds a row OUT of the merge band; this changes nothing before the merge. The row sorts and renders exactly as `ready`, because merging is not what it gates — merging is the *prerequisite*. If it ever sinks a mergeable row it has become a second `--blocked-on`, which is the failure it exists to avoid.

What it does instead is survive the merge, and that is the whole job:

- Once due, the row stops sinking to the landed rank and sorts as `needs-testing` — which is precisely what it now is (built, manual verification pending, and the **agent** owns that testing). No new mid-state was needed.
- Its list marker keeps the merge glyph (or the production glyph once released) and takes its colour from what the row owes: yellow while the check is due, blue while it waits for its stage, red when it is overdue or the row asks for a person, green only once it owes nothing ([tui.md](tui.md#layout)). "Merged" in green reads as finished, and a finished-looking row is how the check stops happening.
- It becomes a **destroy hazard**: the `c` sweep and `wt clean` keep the worktree and say why, and `d` / `wt rm` refuse without `--force`. Nothing in the checkout is unrecoverable — the *obligation* is, and sweeping the row deletes the only record that anything was owed.
- Past `after_days` (default 2) the marker goes red, the item reads `overdue in <stage>`, and a [`status.verification_overdue`](automations.md) automation can fire daily. A post-merge test nobody runs is worse than not tracking it at all, because the row reads as covered. Only a due check can be overdue, so a production check never goes red while it waits for promotion. The clock still runs from the assertion, so a promotion that comes later than `after_days` makes it overdue the moment it comes due.

**Deploys lag merges**, and the guidance footer says so at every step: confirm the deploy carrying the change actually landed before believing a negative result. An instrument that cannot yet produce the positive is not evidence of the negative.

Unlike a gate it is dormant until the branch lands, so there is nothing to protect by restricting which state may carry it — record it the moment it is known. The two refusals are contradictions rather than policy: `verified` *is* the discharge, and a `dropped` branch has nothing deployed to check. A fresh assertion **carries** it rather than drops it, as it carries the gate: `note` and `risk` are claims made by one assertion, while this is a standing obligation about the branch, and a routine `wt status working` silently releasing the merged worktree back to the sweep is a failure with no output at all. `verified` closes the checks that are due (see the rule above), `dropped` drops them all, and `--no-verify-in-<stage>` drops one; `--clear` drops the whole record. With no state argument, `--verify-in-staging "..."` or `--verify-in-production "..."` amends in place (obligations are usually learned late — while writing the PR body, or when a reviewer names the thing only the real provider can prove).

**A removed row can still discharge its check.** When the checkout is already gone, `wt status <slug> verified -m "<evidence>"` (or `dropped`) records the outcome on the retained removal record. Nothing can be read of a removed row's deploys, so `verified` closes its earliest check and the record reads `verified` once none remains (`dropped` drops them all); `wt done staging --slug <slug> -m "<evidence>"` closes one by stage, and a due step kept on the record by its id. `verification_owed` then reads false in `--json` and `owes` is empty. Only those two states are accepted, only by exact slug, and only while the record still owes a check; any other state, or a record that owes nothing, is refused and nothing is written.

**`--examined "<verdict>"` records that somebody with fleet context LOOKED and what they concluded**, stamped with the row's current HEAD. It is not a status: the row's own lifecycle state is untouched, because this is a claim by an observer rather than by the owner. It exists for the sweep case — a coordinator re-deriving the same verdict every few minutes. One ran the same two-call review query against the same two PRs on four consecutive passes and got the same empty answer each time, because the rows kept *looking* interesting (a review job reports failed while its review is still running) and nothing recorded that the question had already been asked and answered.

It is a **skip hint, never authority**. Absent, stale, or unrecognised all mean "look properly", so the failure direction is wasted work rather than a missed row. And it is write-once and self-expiring, which is the only reason it is safe to store at all.

**It is anchored on two SHAs — the row's HEAD and its base's — and `examined_current` requires both.** The base half is what keeps the safety property true. A pull request goes from behind to conflicted because the BASE moved, which leaves the row's own head untouched; anchoring on the row alone would keep a verdict valid across exactly the transition that voids it, and a sweep would skip the row that most needs attention. That inverts the failure direction from wasted work to a missed row, which is the one thing this field must never do. Historical incident caught before it bit: a coordinator was about to stamp "behind only, no action" across 28 pull requests at the start of a merge batch. Invalidating on base movement costs re-examination while the trunk is moving and nothing while it is quiet — the right way round twice, since a settled fleet is when skipping pays and a moving trunk is when every mergeability verdict is suspect. The base tip is resolved in the **main clone** (`base_tip_sha` in `commands/status.rs`), not in the worktree, and both the write and the read use that one helper. Under the `rift` backend a worktree is an independent clone whose `origin/<trunk>` is only as fresh as its own last fetch — historically measured at 10 distinct answers across 28 rows, one of them 9 merges behind — so anchoring on the worktree's view would pin the verdict to a SHA that trunk moving never changes, which is the missed-row failure all over again. A record written before the base anchor existed cannot prove the base held still, so it reads as not-current rather than current. `wt status --all --json` carries `examined` plus `examined_current` (the boolean a sweep keys its early-out on).

### `wt wait <condition>... [--any] [--timeout <duration>] [--slug <slug>] [--json]`

Block until conditions hold, then say which. It is for what resolves while a session is still working: a CI run, a review bot's pass, the merge queue, a dev server. `wt wait --any reviewed settled`, `wt wait --any merged evicted closed --timeout 30m`, `wt wait green+5m`, `wt wait 10m`.

The conditions are `wt wake`'s, read by the same code, so a word means the same in both and an unreadable one is refused the same way. The difference is who judges them and what is kept:

- **`wt wait` judges them itself**, in its own process, so it works with no board or wt service running. Each pass reads the worktrees and wt's state, and GitHub only where a condition asks about a pull request: once, batched, for exactly the worktrees named, from the events listener's snapshot while that is fresh and otherwise from GitHub at most once a minute, backing off the way every wt GitHub reader does when a read fails or the rate limit is spent. That minute and that backoff are shared by every `wt wait` of the repository through `wait-github-<repo_id>.json` in the cache root, written under the `wait-github` lock (the file names its repository, and one naming another is ignored): a wait uses an answer younger than a minute whoever fetched it, holds off while a stored backoff runs, and otherwise fetches once for its own branches and the ones other waits asked about in the last five minutes. So ten waiting agents ask GitHub as often as one, and an answer another process fetched may be what makes a wait return. `wt ls`, `wt fleet` and the commands that print a landing save their own live reads to the same file when those are wide enough, so a wait may be answered by one of them. When GitHub's budget is low the shared read is paced like every other background read, down to one read per 15 minutes once only the reserve is left ([github-events.md](github-events.md#graphql-budget)); a daemon snapshot older than 90 seconds whose next read the budget is holding is treated the same way instead of being read around. A wait does not sit silently on the old answer meanwhile: past its minute that answer proves only merges, which are final, every other pull-request condition reads `unknown` with the reason `GitHub budget low, next read at 02:29PM` (local time), and conditions that need no GitHub (`ready`, `verified`, a time, a landing Git itself proves) resolve as usual. Commits, releases and `[[checks]]` are read by the engine's own readers at the engine's intervals. A pull request named by number (`pr:<n>`) that belongs to a live worktree is answered from the events listener's snapshot while that is usable; other numbers are asked of GitHub once a minute. A wait with an `evicted` condition always reads GitHub for its branch.
- **A wait wakes on changes, not only on a timer.** Every 100 ms it stats the state database and its WAL, the events listener's snapshot, and in the main clone's `.git` directory origin's base and production refs and `packed-refs`. A change to the fields a pass reads of a named worktree's state, to what the snapshot says of the pull requests the conditions ask about, or to those refs when a condition asks about a landing starts a pass at once, at most one a second. A snapshot rewritten with the same answer for those pull requests, or changed only for another worktree's, starts none. It also watches `<main clone>/.git/worktrees` and the worktree root, so a worktree being added or removed starts a pass for any condition that names a worktree. The 15-second row read and the 60-second pull-request read remain as backstops.
- **Nothing is stored** about the wait. No watch, nothing owed, no history line, nothing on the row; the shared GitHub read above is a cache. The wait ends with the process, and SIGINT or SIGTERM ends it at once (exit 130).

All conditions must hold. `--any` returns when the first one holds. A condition that already holds returns at once, so name what has not happened yet. `--timeout` is `45s`, `20m`, `2h` and so on: 30 minutes by default, 24 hours at most. A duration condition (`3s`, `+90m`) is waited to the millisecond, not to the next whole second. A wait whose required condition can no longer hold (a worktree removed without merging, for example) ends at once with exit 1 and the reason on that condition; with `--any` it goes on while another condition still can. A time condition later than the timeout, or a `+<duration>` longer than it, is refused with the `wt wake` to set instead: a wait that outlives the session belongs to a wake. With `--any` it is refused only when none of the conditions can hold within the timeout. The timeout ends the wait at its instant, judged on what was last read; a read in progress at that moment is abandoned, except the first pass, which always completes. `--slug` names the worktree the conditions are about; outside a worktree, conditions that name their own subject (a time, `pr:3806:merged`, `wt:<slug>:merged`) need none.

It prints a headline and one line per condition, as `wt watch check` words them, each with its state and the reason when there is one:

```
held after 4m12s: reviewed
  reviewed: bot review of the current head done: holds
  settled: PR checks settled: not yet
```

A condition whose reading is the word it was given is printed once (`  merged: not yet`). A worktree's own `merged` reads `unknown` while GitHub cannot be read and Git shows no landing: a squash merge leaves no ancestry, so Git alone can prove a landing but never its absence. An `evicted` condition that holds says why GitHub removed the pull request from the merge queue, when the removal came after the arming and nothing holds the merge (the same rule as `queue_removal` on [`wt fleet --json`](#wt-fleet)): `  evicted: merge dropped: holds (removed from the merge queue: <reason>)`, with GitHub's own word for the reason, or `removed from the merge queue` alone when it gave none.

`--json` prints one object instead: `result` (`held`, `timed_out`, `unknown`, `cannot_hold`, `interrupted`), `any`, `held` (the arguments that hold), `waited_seconds`, `conditions` (`arg`, `description`, `state` of `holds` / `not_yet` / `unknown`, `reason`, which for an `evicted` condition that holds is the removal reason above).

| exit | meaning |
|---|---|
| 0 | the wait was satisfied |
| 124 | timed out; the lines say what still does not hold |
| 1 | a required condition can no longer hold (`cannot_hold`), or it could not tell: the worktrees or the state could not be read, or the timeout passed with every unmet condition still unknown (GitHub unreachable or switched off, GitHub's budget too low to read before the timeout, a failing check); the reason is printed |
| 2 | no condition, one that cannot be read or can never hold, a bad `--timeout`, or a condition that cannot hold within it |
| 130 | interrupted |

**Which to use.** While a session is actively driving something that resolves within about an hour, it stays and blocks on `wt wait`, preferably as a background command (the harness returns the agent when the command exits). Where the harness caps foreground commands (Claude Code caps them at 10 minutes), pass `--timeout 9m` and run it again on exit 124. `wt wake` and ending the turn are for what outlives the session: a deploy, a release, a time hours or days away, another worktree's merge. Neither is a sleep or a hand-written poll loop.

### `wt wake <condition>... -m <prompt> [--before-release] [--slug <slug>]`

Wake a worktree's session once conditions hold, instead of sleeping, polling or forgetting. The session receives one prompt saying what held (for a wake-up set for a time: `[wt] It is 05:00PM: the wake-up you set.`), then the note. `wt wake pr:3806:production -m "run the checkout smoke test against production"`, `wt wake 17:00 -m "check whether the nightly import finished"`, `wt wake release:production+24h -m "compare error rates with last week"`.

**Delivery is not completion.** A wake delivered while the worktree's own work has not landed closes on delivery: it is coordination (rebase when a parent merges, test at 05:00PM). One delivered after the work landed, or when wt cannot tell (a PR exists, GitHub data is stale and nothing local proves the landing), becomes a **due step** in the [owed list](owed.md): the prompt ends with `To close it: wt done <id> -m "<what you did and what you saw>"`, and the worktree keeps owing it until [`wt done`](#wt-done-idstagingproduction--m-evidence---again-condition---slug-slug) closes it or sets it again. `--before-release` marks the step as one that must happen before the next production release: `wt owed` lists it by what it waits for, like any step, and its line ends `· before release`. It changes nothing about when the wake fires.

A wake is not how a due check is put off: that is `wt done <stage> --again <time>`. When the wake waits for a stage the worktree already owes a check in, or its prompt reads like that check, the command still sets it and prints a `warning:` line naming that form and how to cancel the wake.

Each argument is one condition and all must hold:

| form | holds when |
|---|---|
| `17:00`, `5pm`, `5:30pm`, `05:30PM`, `"2:29 pm"`, `3h`, `90m`, `2d` (also `+3h`), `"tomorrow 09:00"`, `2030-01-15T09:00`, `"2030-01-15 09:00"`, and any but a duration with a zone: `17:00Z`, `"17:00 UTC"`, `"tomorrow 09:00 UTC"`, `11:00+02:00`, `2030-01-15T09:00Z`, `2030-01-15T09:00-07:00` | that time has come, in local time unless a zone follows it (`Z` or `UTC` for UTC, or an offset from `-14:00` to `+14:00`). A clock time is its next occurrence in its zone; a duration counts from now; `tomorrow` and `today` take a clock time, are one quoted argument, and name the days of the zone written after it; a time already past is refused. An offset is never read as a delay: `merged+02:00` is refused. Anything that looks like a time but is not one of these (`in 3 hours`, `5 o'clock`) is refused with these forms |
| `merged`, `staging`, `production`, `ready`, `green`, `verified`, `closed` | this worktree is in that state: landed on `[branch] base`; on staging; in production; work status `ready` with no gate; an open PR whose checks pass; work status `verified`; PR closed unmerged |
| `settled`, `reviewed`, `evicted` | this worktree's open PR: its checks finished on the current head, passed or failed (`green` is only passed; a PR with no checks, with only skipped ones such as a draft's runs before the real ones register, or with some still running, has not settled); the [review bot](configuration.md#review_bot--the-bot-review-track) finished reviewing the current head, clean or with findings (a verdict on an older head does not count); the merge wt armed is gone, the PR being neither queued nor set to auto-merge, or its queue entry `UNMERGEABLE` (what [`pr.merge_dropped`](automations.md) fires on, and unknown until GitHub has been seen holding the merge, for 90 seconds after arming, and from a read that held only part of the queue). The TUI's engine records that sighting on the arm record. `wt wait` cannot rely on one being there: no engine may be running, and an earlier wait that saw the merge held has exited. So for a `wt wait`, an arm record with no sighting also counts as evicted once two separate GitHub fetches, both begun more than 90 seconds after the arming, show the PR open, not queued and not set to auto-merge. The first of those fetches is remembered in `wait-github-<repo_id>.json`, so the second may belong to a later `wt wait`. All three stop holding when a push starts the round again |
| `pr:3806`, `pr:3806:merged`, `pr:3806:staging`, `pr:3806:production`, `pr:3806:closed` | that pull request, in the fleet or not. `'#3806:production'` reads the same but needs the quotes: an unquoted `#` starts a shell comment and the rest of the line is lost, so wt prints and teaches `pr:` |
| `wt:<slug>:<state>`, `wt:<slug>:gone` | another worktree is in that state, or has been removed. `<slug>:<state>` reads the same, except for a slug that is a word of this grammar (`release`, `check`, `commit`, `pr`, `wt`, `at`, or one that reads as a time or duration): that is refused with the `wt:` spelling to use. wt stores and prints the `wt:` form; where wt describes the condition in words (`wt wake`, `wt notify`, `wt wait`, `wt watch`, the owed list) it names the worktree after its ID when one is known (`B4 <slug> merged`). A slug with no live worktree and no removal record is accepted with a warning: the watch waits until one exists and reaches the state (`gone` then holds already). A removed worktree is judged by its removal record, and the command says how: `merged` holds if its work landed (`<slug> was removed after its work merged, so this holds already`); `staging` and `production` hold if the record says so (`<slug> was removed after its work reached <stage>, so this holds already`), and otherwise follow the commit that landed it (`this follows the commit that landed it to <stage>`), or cannot be told when the record names no landing commit; a worktree removed before its work merged (`<slug> was removed before its work merged; to wait for its pull request use pr:<n>:merged` when the record names a pull request, else `<slug> was removed without merging, so this cannot hold unless a worktree named <slug> is created again and merges`), or asked for a state only a live worktree has (`<slug> was removed and can no longer become ready`), can no longer hold, and `wt watch` shows that reason on the watch. A live worktree with the same slug always answers first |
| `release:staging`, `release:production` | the next deployment of that stage after the watch was set |
| `check:<id>`, `check:<id>=<arg>` | a [`[[checks]]`](configuration.md#checks-probes-a-watch-can-wait-on) probe exits 0. An argument that starts with `-` or holds a control character is refused: it becomes one argument of the check's command |

Anything but a time may end in `+<duration>` (`green+1h`, `pr:3823:production+1h`): it must have held that long without a break, counted from when wt first saw it hold (for a probed stage, once the probe reported a commit containing the change, never from the merge). `staging` and `production` mean deployed there where the stage has an [`[environments]` probe](configuration.md#environmentsstaging-and-environmentsproduction-optional-deploy-probes), and otherwise landed on that stage's branch; the command says so when the word means less than it suggests. Unknown (stale GitHub data, a failing probe) is never "holds".

The command prints the watch's id, what it waits for with times written out (`✓ watch k3m9xa: wakes payments at 01:01AM tomorrow (09:01AM UTC)` for a time, `... wakes payments when #3806 in production` for anything else), how to cancel it, and then the worktree's owed list, which now holds the wake as a waiting step. With no condition at all it refuses and says why that usually happens: a pull request written as `#3806` was taken by the shell as a comment, together with everything after it (`-m` included). It refuses outside a worktree unless `--slug` names one, refuses an unknown check id naming the configured ones, and a worktree holds at most 20 watches. Setting a watch its setter already has pending on the worktree (the same conditions, actions and text) sets nothing: the command prints `already set: watch <id>` and exits 0, so a retried command is harmless. A wake on the worktree's own removal (`<own slug>:gone`) is refused, because there is no session left to wake; `wt notify` can wait for it. A multi-line `-m` keeps its line breaks in the prompt; listings show its first line that says anything. Lines after the first one starting `warning:` or `hint:` say what a condition means here that its words do not (a worktree that does not exist yet, a stage with no deploy probe). A time more than 30 minutes ahead, with no `[service] keep_awake` set, adds a `hint:` that a machine asleep then delivers it when it wakes, marked late. When nothing is evaluating watches the command says so and where they are judged. The prompt is delivered like any automation prompt: it waits for the session to be idle, resumes a stopped session, and is never sent twice. A session that cannot be reached is retried after 30 seconds, then every 5 minutes. A prompt that was sent without proof it arrived (the session was showing a dialog, a reply was lost) is not sent again: history records `wake sent, delivery not confirmed` and one attention-feed line names the worktree and the note so you can check the session. A watch belongs to the worktree it was set on. **A pending wake keeps its worktree from cleanup**, and so does a step that came due: `wt clean`, `builtin:clean` and the `c` sweep keep the worktree and say `still owes: <note> (<when>)`, so a wake set for after the production release outlives the merge. An explicit `wt rm --force` still removes it: a pending wake is then dropped with a history line saying why, a due step moves to the removal record (`wt done <id> --slug <slug>` closes it there), and a later worktree with the same slug inherits nothing.

Watches are evaluated by the repository's engine, like automations. The engine runs in the wt service ([`wt service`](#wt-service-sub)), which keeps running with no board by default; with `[service] enabled = false` it runs in an open board instead, and only while one is open. While nothing runs it (the service stopped, no board open with the service off, or the machine asleep) nothing is checked or delivered, and the commands say so (they decide from the service's lock and the engine's queue report). A watch met meanwhile fires when the engine runs again.

**Late and missed wake-ups.** A watch set for a time and nothing else that is delivered more than 2 minutes after it was due says so. The prompt reads `[wt] It is 09:12AM: the wake-up you set, due Nov 24 09:00AM (05:00PM UTC), arrives 2d late.`, then `Check that the step still makes sense now before you act on it.`, then the note; the due time is written as the `wt watch` listing writes it, local with UTC beside it. Within the 2 minutes (the engine's pass, a free slot, a session finishing its turn) the text is the usual one. A `wt notify` body gains `Due <time>; this arrives <how late> late.` the same way. Watches on anything but a time are never late. When the engine starts, or resumes after the machine slept, and more than 5 minutes passed since an engine last judged watches (read from the queue report an earlier engine left, so a restart counts; a first run reports nothing), it raises one attention-feed warning for that gap listing the timed watches that came due in it and fire now (none held by a pause or owned by a removed worktree, and none while automations are paused), each labelled `wake-up`, `notification` or `gate clear`, with its worktree, due time and how late, and sends the same text through the [`[notify]` command](configuration.md#notify-an-extra-notification-command) when one is configured: `2 timed watches came due while nothing was evaluating watches (no wt service or board was running, or the machine was asleep) and fire late now: wake-up for fix-login, due 01:00PM (12:00PM UTC), 2h late; ...`. When an engine ran but could not judge watches, the warning says `came due while wt could not judge watches (its engine ran without the facts watches need, for some or all of that time)` instead. One warning per gap across every engine (the first to claim it in the state database raises it), not one per watch, and none on a start that follows an engine closely. [`[service] keep_awake`](configuration.md#service) holds off the machine's idle sleep while a timed watch is due within its window; nothing keeps a closed lid or a flat battery awake.

[`wt wait`](#wt-wait-condition---any---timeout-duration---slug-slug---json) is the exception: it stores no watch and judges its conditions in its own process.

### `wt notify <condition>... [-m <text>] [--slug <slug>]`

Tell the person when conditions hold: a desktop banner titled `wt · <slug>`, plus the [`[notify]` command](configuration.md#notify-an-extra-notification-command) when one is configured. The body is `-m`, or what held. Same conditions as `wt wake`. Unlike a wake-up, a notify-only watch outlives a worktree that landed: its `merged` condition stays held and `staging` / `production` follow the landing commit, so "tell me when this is in production" survives `wt clean`. If nobody could be told (the banner and the command both failed) it is tried again later instead of being dropped. It fires while the engine runs, like a wake, and one for a time delivered late says when it was due ([late and missed wake-ups](#wt-wake-condition--m-prompt---before-release---slug-slug)).

### `wt watch [--all] [--json] [--slug <slug>]`

List the pending watches of this worktree (`--all`: every worktree; outside a worktree it lists all), each with its conditions and what follows:

```
k3m9xa  payments  set by payments, 2h ago
  holds    #3806 in production
  not yet  05:00PM (01:00AM UTC)
  then: wake the session: run the checkout smoke test
```

Each condition reads from what the engine last recorded, never from a guess: `holds` (it recorded since when), `unknown` with the reason (a watch's recorded problem, such as a failing check or a PR closed without merging, shown on the condition it is about, or as a `problem:` line when no condition carries it), `not yet` only once an engine has judged the watch since it was set, and otherwise `not evaluated yet (the wt engine evaluates watches)`. The engine records that it judged a watch the first time it does and about hourly after that, not on every pass. While no engine runs, every condition but a time reads `unknown` and the listing says nothing is evaluating, where watches are judged (the wt service, or an open board when `[service] enabled = false`), and that a watch coming due meanwhile fires once that runs, saying how late it is. `--json` prints an array: `id`, `slug`, `by`, `created_at`, `when` (`arg`, `description`, `state` of `holds` / `not_yet` / `unknown` / `not_evaluated_yet`, `reason`), `then`, `met_at`, `last_error`, `evaluated_at` (when an engine last recorded judging the watch, to the minute: the first time, then about hourly; null until one has), `owner_gone`, `evaluating`. A condition's `arg` is what `wt wake` reads back, with a pull request as `pr:<number>:<goal>`.

- `wt watch cancel <id>...` cancels by id, **whoever set the watch**: an id is enough, so a manager or the person can cancel an agent's watch and the other way round. To move a wake to a later time instead, keeping its note and setter, use [`wt done <id> --again <time>`](#wt-done-idstagingproduction--m-evidence---again-condition---slug-slug). An id that is not pending is reported and exits 1. `wt watch cancel --mine [--slug <slug>]` cancels only the watches the caller (`WT_AGENT`, or the person) set on the worktree. Cancelling the watch that clears a gate leaves the gate itself set, and the command says so with the `wt status <slug> --unblock` that clears it. Cancelling a wake or a gate's watch changes what its worktree owes, so the command ends with that worktree's owed list.
- `wt watch check <condition>...` reads conditions without setting anything: what each means in words, the local time for a time, whether its stage has a deploy probe, whether its check id is configured, and a warning when it names a worktree that does not exist right now. Exit 2 when one cannot be read or can never hold.

Times in what wt writes about a watch (its history, the lines above, a wake prompt) are on the zero-padded 12-hour clock with no space before the meridiem, carry no seconds and are relative to the day: `05:00PM`, `09:00AM tomorrow`, otherwise `Nov 26 05:00PM`. A lone time reads `at 05:00PM` and anything else `when merged`. Lines printed for a reader now (the confirmation of `wt wake`, `wt notify`, `wt watch cancel` and `wt done --again`, the `wt watch` listing, `wt watch check` and `wt wait`) add the time in UTC, `09:00AM tomorrow (05:00PM UTC)`, unless local time is UTC; `--json` descriptions, the TUI and the `wt owed` list do not. Kept text such as history and a wake prompt has no UTC and reads in the setter's local time: from the day the watch was set where it says what was set, and from the day it was met where it says what wt did. A condition's `arg` in `--json` keeps the whole instant, in 24-hour `YYYY-MM-DD HH:MM`, so it can be typed back.

Durations read one way each everywhere wt prints them, compact and rounded down: an age is its one coarsest unit (`42s`, `5m`, `3h`, `2d`, then weeks from 14 days, `6w`), with `ago` where the sentence needs it; a countdown is its two coarsest units down to minutes, as Claude Code's status line prints resets (`5m`, `2h5m`, `1d13h`, and `<1m` under a minute); a running or finished duration is its two coarsest units down to seconds (`350ms`, `42s`, `12m30s`, `2h5m`, `1d3h`). The rule lives in `wt_core::{age, countdown, elapsed}`.

### `wt owed [--all] [--json] [--slug <slug>]`

Show what a worktree still owes: its merge gate (until its own work lands; a landed row has no gate left to wait for), the check owed in each stage, and the steps it comes back for. [owed.md](owed.md) is the model. Watches that only tell the person are not owed and stay under `wt watch`; when the worktree has any, a last line counts them.

```
This worktree owes:
  due      confirm the logs (due since 11:36AM)
           wt done 93co6q -m "<evidence>"
  waiting  check: Refresh errors stay flat in production (in production)
```

Before its work lands a row's gate is listed too, as `gate     mobile release (until a person clears it)`. Each line is the state (`due`, `overdue`, `gate`, `waiting`), the item's first line (a check reads `check: <first line of its steps>`), and in parentheses what it waits for or since when it is due. Tails follow where they apply: `· before release` (set with `wt wake --before-release`), `· wake sent, delivery not confirmed`, `· by <who>` when someone other than the worktree's own agent set it. Under a due item, on a line of its own aligned with its text, is `wt done <id or stage> -m "<evidence>"`, the command that closes it, complete but for the evidence (with `--slug <slug>` when read from elsewhere), so the list reads at 80 columns. A worktree that owes nothing prints `This worktree owes nothing.` When GitHub could not be read in time and nothing local proves whether the work merged, the list is derived as not landed and a line under the heading says so (`landing unknown: GitHub could not be read, so whether this work has merged is not known and what waits for a stage may already be due`); with `--all` that line comes last and names the worktrees. While the landing is unknown nothing is called due, `owed_phase` is `null`, and `wt status verified` closes no more than it would before landing. **How a command decides landing:** Git ancestry first, which proves an ordinary merge. A command that only prints the landing proves it against the base as origin was last fetched, with no round trip to origin, and reads the worktrees eight at a time; `wt done` and `wt status verified` ask origin for the tip it advertises now. A squash merge leaves no ancestry, so for rows still open wt looks for the pull request merged at the worktree's HEAD, or from a head the checkout holds only [copies of](#wt-rm-slug), where it is cheapest: the board's saved GitHub data (a saved merge is final), then the events listener's snapshot (for a command that only prints the landing, also one GitHub's budget is holding back; `wt done` and `wt status verified` take it only under 90 seconds old), then one batched GitHub read bounded at 8 seconds. Only rows whose list depends on the answer (they owe a check or hold a gate) are asked about, and no Git runs for the others, except where a command reports every row's phase (`--json` does). `WT_GITHUB=off` skips the read and lets Git's answer stand. Named by `--slug` or read from elsewhere, the list is headed by the slug instead of `This worktree` and each closing command carries `--slug <slug>`, so it runs as printed from where you are, and a removed worktree's slug or the ID it held last (`B4 <slug> (removed)`) shows what its removal record still owes. Run in the main clone with no slug it lists every worktree, as `--all` does; the main clone named by `--slug` exits 1, since it is not a worktree and owes nothing.

`--all` (also the default outside a worktree) groups every worktree's items, removed rows included, under a heading per stage, by [the rule that labels a row in the board's Landed block](owed.md#the-landed-block) applied to each item: `Due`, `Waiting for staging`, `Waiting for production`, `Scheduled` and `Waiting on other work` (a step set with `--before-release` is listed by what it waits for and says `· before release` on its line); empty groups are left out, each line starts with the slug, a removed row's line says `· removed row` before its closing command, and the closing command carries `--slug <slug>`. With nothing owed anywhere it prints `no worktree owes anything`.

`--json` prints the worktree as one object: `slug`, `id` (for a removed row, the one it held last), `kind` (`live` or `removed`), `landing` (`landed`, `not_landed` or `unknown`), `owed_phase` and `owes`, the array of its items. A squash merge leaves no Git ancestry, so `landed` normally needs the merged pull request from GitHub; when GitHub returns no pull request for the branch, a row whose own [history](worktree-history.md) records the pull request merged and the work landed at the checkout's current HEAD still reads `landed`. A pull request GitHub returns open or closed overrides that, and removal never uses it. Each item has `id` (a step's id, the watch's id for a gate a watch clears, null for a check or a gate only a person clears), `kind` (`gate`, `check`, `step`), `state` (`waiting`, `due`), `stage` (`staging`, `production` or null), `when` (the words in parentheses above), `what`, `before_release`, `overdue`, `due_at` (RFC 3339 or null: when a step came due, or when a due check was first seen due). With `--all` it is an array of those same objects, one per worktree. `owed_phase` is `null` when the landing is unknown as well as when the work has not landed, so read `landing` to tell them apart.

**Every command that changes the list prints it**, in the form above: `wt status` when it sets, clears or changes a gate or a check (and every `ready` assertion that owes something; a `working`, `review`, `needs-testing`, `needs-human` or `todo` assertion that changes neither reads no landing), `wt wake`, `wt done`, and `wt watch cancel` for a wake or a gate's watch. `wt notify` does not, since a notification is not owed.

### `wt done [<id>|staging|production]... -m <evidence> [--again <condition>...] [--slug <slug>]`

Close something the worktree owes, with the evidence for it. A due step is named by its id and a check by its stage, as `wt owed` lists both; several may be given. With no target it closes the one item that is due; when nothing or more than one thing is due it prints the list, says to name what to close, and exits 1. `-m` is required and is what the history keeps: what you did and what you saw.

- A step prints `✓ <slug> closed <id>: <evidence>`.
- A check goes through the same path as `wt status verified`: `✓ <slug> closed the check in <stage>: <first line>`, then `✓ <slug> verified` when no check remains, or `still owes the check in <stage>: the status stays <state> until it is closed`. Unlike a step, a check can be closed by its stage before wt reads it as due, because the agent may have confirmed the deploy itself.
- A stage that owes no check, an unknown id, and an id whose watch is still waiting (`<id> is still waiting for its conditions, so there is nothing to close yet (to move it: wt done <id> --again <time>; to drop it: wt watch cancel <id>)`) each say so and make the exit code 1.

`--again <condition>...` puts the item off instead of closing it, takes no `-m`, and is given last. A step becomes a wake again with the same note and those conditions, read as `wt wake` reads them (`✓ <slug> set <id> again: wakes <slug> <when> (watch <new id>)`). A check already waits for its stage, so it takes exactly one time (`3h`, `17:00`, `"tomorrow 09:00"`): it stays owed and is not due before then (`✓ <slug> still owes the check in <stage>, not before <time>`). This, not a separate `wt wake`, is how a due check that cannot be run yet is put off; a due check in the list has a second command line under it, `not yet: wt done <stage> --again <time>`.

A wake that is still waiting for its conditions is moved the same way, with exactly one time: the time takes the place of the times it waits for, or is added to its other conditions when it has none, so it fires no sooner than that time and only once the rest hold as before (`pr:3806:production` moved to `2026-12-14T12:00` waits for both). Moving it earlier is allowed. It keeps its id, note, `--before-release`, the other conditions and what wt has seen of them, and who set it, so `wt watch`, `wt owed` and the board read as before but for the time; its history gains `again <when>: <note>` with who moved it (`✓ <slug> moved <id>: wakes <slug> <when>`). From the manager or anywhere else, `--slug` names the worktree, as for a due step. A wake whose conditions have held (its prompt is being delivered), a notification, and the watch that clears a gate (`wt status --until` sets what clears it) are refused with exit 1, and so is `--again` with anything but one time (`wt watch cancel`, then `wt wake`, waits for something else).

`--slug` names another worktree, or a removed one, whose checks and due steps live on its removal record: those can be closed, and a check put off, but a removed row's step cannot be set again because no session is left to wake. The command ends by printing the list.

### `wt babysit [--slug <slug>] [--stop]`

Record that this worktree's agent holds the merge of its branch: it will drive the pull request through CI, review findings and the merge queue until it lands. The bundled `babysit` skill runs it first, so typing `/babysit`, the action that sends the skill and an agent that loads it all record it. With no `--slug` it names the worktree of the current directory, then `WT_AGENT`. It stores the time, the branch and, when GitHub shows one, the pull request's number, and prints one line naming the row it marked (`✓ B4 <slug> babysat: the merge of #42 is yours until it lands`), which is how the skill's agent learns its slug without reading `WT_AGENT`; running it again keeps the first time. In the manager session (`WT_AGENT=manager`) it refuses with exit 1 and records or clears nothing, `--stop` included, naming the `shepherd` skill as the fleet-wide one. A pull request that already merged or closed is refused with exit 1 and nothing recorded. It is not a status and leaves the status alone. The record belongs to the branch and ends by itself: when the board's host reads the branch's pull request as merged or closed, or the branch as landed (a read that failed or did not cover the branch ends nothing), when `wt next` moves the worktree to another branch, and when the status becomes `dropped`. `--stop` clears it by hand and names what it released (`✓ B4 <slug> babysit stopped: the merge of #42 is the person's again`). While it is set the board draws a baby carriage as the row's status marker, in the status colour (see [tui.md](tui.md)), and `wt ls --json` carries `babysat: true`.

### `wt guide [<slug>] [<url>] [--clear] [--json]`

Record or show the worktree's change guide; requires `[guides] enabled` (see [configuration.md](configuration.md#guides--change-guides)). A lone URL argument records it for the current worktree, stamped with its HEAD, so the details pane can say whether the guide still describes the branch. Only one `http(s)` URL is accepted. Bare `wt guide` prints the guide and `current` or `outdated`; `--json` prints `{enabled, slug, head, guide: {url, sha, at}, current}`. `--clear` forgets it. With guides off, recording or clearing exits 2 and writes nothing, so an agent that runs it in a repo without guides changes nothing.

### `wt history [<slug>] [--json] [--limit <n>]`

Print a worktree's recorded history: status changes, pull request state, checks, reviews, merge queue, conflicts, landings, messages sent to its agent, automation fires, restacks, recorded skill uses (`ran /fable-review`, or `ran /check src/foo (by <slug>)` when the agent invoked it) and `wt mark` notes. With no slug it reads the worktree of the current directory, then `WT_AGENT`. The text form is newest first, one event per line, with the local time and a plain-words summary; a watch is two lines, when it was set (`will wake the session at 11:08PM`) and what wt did (`woke the session at 11:08PM`, `cleared the gate: check flag=go held`, `wake sent, delivery not confirmed at 11:08PM`). What the worktree owes reads `due: <what> (wt done <id>)`, `done: <what>: <evidence>`, `again <when>: <what>` and `dropped: <what>`, a check as `<stage> check: <first line>`. `--json` prints an array of `{at_ms, event}`, oldest first, where `event` is tagged by `kind`; a kind written by a newer build reads as `{"kind": "unknown"}`. `--limit` keeps the newest N events (default 100, at most 500). The command only reads. A name that matches no live worktree is taken as the slug of a removed one (or the ID it held last), whose last history is kept for 90 days, so this is how to answer "why is this row still here" or "what happened to that branch". [worktree-history.md](worktree-history.md) lists the events and what records each.

### `wt mark <text>... [--slug <slug>]` / `wt mark --claude-hook`

<a id="wt-mark---problem"></a>

`wt mark --stamp <name> [--slug <slug>]` gives the worktree a review stamp by hand, for harnesses that report no skill uses: the stamp [`[history] stamps`](configuration.md#history-which-skill-uses-a-worktrees-history-records) leaves after a round of that skill. It stamps at the current HEAD, replaces any stamp the worktree has, records `stamped <name>` in the history and prints `✦ stamped <slug>: <name> at <sha>`. A worktree with no status has nothing to carry a stamp, so the stamp is left pending and the next `wt status <state>` that is not `working` or `review` earns it. The name is a skill name (letters, digits, `_`, `:`, `.`, `-`); anything else exits 2.

Add a one-line note to a worktree's history: `wt mark "handed to QA"`. The text is kept as its first line, cut to 160 characters, and `WT_AGENT` is recorded as who added it when set. With no `--slug` it marks the worktree of the current directory, then `WT_AGENT`. The main clone has no history: there, or outside every worktree, the command exits 1 and writes nothing. It prints `✓ marked <slug>: <text>`; the note shows in `wt history` and in the TUI's `H` timeline.

`wt mark --problem <text>...` reports a problem with wt, the tools or the environment rather than a note about the work: a command that fails for no reason, wt doing the wrong or a confusing thing, a command that is missing, a credential that does not work, a tool that hangs. Report it once, when it happens, with the command, its output and what was expected, then carry on with the task. The report is kept as one line (line breaks become spaces, cut to 2,000 characters) in `problems.jsonl` under the repository's log directory, with the time, `WT_AGENT`, the worktree, the directory and the wt version. It needs no worktree: from the main clone, the manager or anywhere else it is recorded without one, and from a worktree it also adds `problem: <text>` to that worktree's history. A `--slug` that names no worktree exits 1 and records nothing; empty text exits 2. It prints `✓ problem reported from <slug>: <text>` (or `✓ problem reported: <text>`). [`wt doctor`](#wt-doctor-slug---all---json---prune) lists the last week's reports., each cut to 200 characters.

Where `paths.wt_source` names a wt checkout, the report is also sent to the wt session (as `wt agent send wt` would, queued behind its turn), with the reporter, the wt version and the directory: `[wt problem] from B4 fix-login (wt 0.2.35, in <dir>): <text>`. That session fixes or declines it, and replies only when the reporter is blocked or has to undo a workaround or retest. Three reports are recorded and not sent: one from the wt session or from inside its checkout, the same text as a report of the last hour, and any report where no wt session is configured. A report that could not be delivered prints `note: recorded, but not sent to the wt session: <why>` and still exits 0.

`wt mark --claude-hook` is for a Claude Code hook, not for typing. It reads one hook event as JSON on stdin and records a skill use in the history of the worktree that contains the event's `cwd` (the current directory when the event names none), when [`[history] skills`](configuration.md#history-which-skill-uses-a-worktrees-history-records) or `stamps` lists that skill. A skill listed in `stamps` also leaves a pending review stamp, which the next `wt status <state>` that is not `working` or `review` earns (`  ✦ stamped <name>` under the status line), so a round that is interrupted never stamps:

- a `UserPromptSubmit` event whose prompt starts with `/<name>` is a command the person typed. The name is letters, digits, `_`, `:`, `.` and `-`; the rest of that line is kept as its arguments.
- a `PreToolUse` event for the `Skill` tool is a skill the agent invoked itself, recorded as run by `WT_AGENT`, or by the worktree's own slug when that is unset.

It always exits 0 and prints nothing, whatever happens: Claude Code adds a `UserPromptSubmit` hook's output to the model's context. Unreadable input, a skill that is not listed, the main clone, a directory outside every worktree and a configuration that does not load all record nothing. With no skill listed it does not read stdin. `--claude-hook` takes no text and no `--slug`.

wt does not install the hook. Add it to the Claude Code settings the sessions read (`~/.claude/settings.json`, or the repository's `.claude/settings.json`):

```json
"hooks": {
  "UserPromptSubmit": [{ "hooks": [{ "type": "command", "command": "wt mark --claude-hook 2>/dev/null || true", "timeout": 5 }] }],
  "PreToolUse": [{ "matcher": "Skill", "hooks": [{ "type": "command", "command": "wt mark --claude-hook 2>/dev/null || true", "timeout": 5 }] }]
}
```

Keep the `|| true`: a session still running a wt from before this command exits 2 on it, and Claude Code treats exit 2 from a `UserPromptSubmit` hook as a refusal of the prompt.


### `wt _claude-hook record --dir <dir>` (internal)

The hook recorder wt installs for every Claude Code session it launches or resumes. wt writes its own settings file, `<cache>/claude-hooks/settings.json`, whole, and passes it with `claude --settings`; no user or project settings file is touched. The file runs the installed launcher (`$WT_INSTALL_ROOT/bin/wt`), or a development build outside a release's `versions/` directory, so an update never leaves a hook pointing at a removed build; with neither, the session is launched without hooks. Through the launcher a hook neither waits for the install lock nor probes the build, and any failure exits 0 at once, so `wt update` never stalls an agent's tool calls (about 9 ms per hook on an Apple M-series Mac). wt's `--settings` adds its hooks to those in the user's, project and local settings files, which keep running. Claude Code keeps only the last `--settings` it is given, and wt's comes before the configured launch arguments, so a `--settings` among those replaces wt's: that session is classified without hooks. The hooks are `SessionStart`, `SessionEnd`, `UserPromptSubmit`, `PreToolUse`/`PostToolUse`/`PostToolUseFailure` (for `Bash`, `Agent`, `Task`, `CronCreate`, `CronDelete`, `ScheduleWakeup`, `ExitPlanMode`, `AskUserQuestion`), `PermissionRequest`, `Stop`, `StopFailure`, `SubagentStart`, `SubagentStop`, `PreCompact`, `PostCompact` and `Notification`, each with a 5 s timeout.

Each event updates one snapshot per conversation, `<dir>/<session_id>.json`, written atomically under a per-conversation lock: the Claude Code pid and its registry `procStart`, an event count, whether a turn is open, the foreground tool, a compaction, the tool a permission request is for, what the last stopped turn left pending (running background tasks and scheduled crons, from `Stop`, `SubagentStop` and `StopFailure`), the `StopFailure` error, and on a `/clear` or `/resume` the conversation it replaced. wt classifies a session from this snapshot and the registry (see [tui.md](tui.md#closing-idle-sessions)). The command loads no configuration, opens no network, reads at most 16 MiB of input, prints nothing and always exits 0. The one exception is a `PostToolUse` for a `Bash` command that runs `git commit` (in any of the line's commands, after git's own options): it then loads the configuration for the event's `cwd` and, when that worktree's PR merged, prints the [`wt next` hint](#wt-next-branch---title-title---slug-slug---issue-idnone---gh-nnone) as `{"hookSpecificOutput":{"hookEventName":"PostToolUse","additionalContext":"…"}}`, which Claude Code shows the model beside the tool result. It never blocks the commit and reads only the state database and Git. The whole check, loading the configuration and opening the state database included, gives up after 2 s (a database lock held elsewhere costs at most that), and it prints nothing on any failure. A hook that runs while the launcher's build is being replaced (an update installing) may exit without recording; for that short window the snapshot misses events, and what a turn left pending is derived again at its next `Stop`. Any other `wt _claude-hook` arguments, as older releases' hooks pass them, do nothing and exit 0.

### `wt title [<title…>] [-w <slug>]`

Show or set the worktree's title (default: the current worktree). Bare `wt title` prints the title and its source. Setting one records source `agent`; people rename with the TUI's `t`. A lower source never replaces a higher one, so an agent can retitle as often as the outcome changes but never over a person's title; a refused write exits 1 and names the title it kept. See [Worktree titles](tui.md#worktree-titles).

### `wt edge [<from> <kind> <to>]`

Merge edges: **pairwise, self-expiring** ordering hints between worktrees — the structured form of "merge A before B" that used to live only in manager prose ([fleet.md](fleet.md#the-design-responses) has the design rationale). `wt edge <from> before <to> [--blocks|--prefer] [-m why]` asserts (kinds: `before`, `enables` — orders the same, names a truth dependency; `conflicts` — same-files sequencing, direction irrelevant, no ordering effect; unique prefixes accepted). `--blocks`, `--prefer` and `-m` belong to the assertion alone; `rm` and `prune` refuse them. Bare `wt edge` lists (`--json` for machines, with computed `stale`), `wt edge rm <from> <to>` drops, and `wt edge prune` drops every edge whose endpoint is no longer a live worktree — that otherwise only happens at the startup reap, so edges pointing at branches that merged hours ago keep listing. `rm` resolves an endpoint through the removed-worktree history as well as live worktrees (a merged branch no longer resolves by name, which is exactly when you're cleaning up), and when the pair doesn't match it prints the edges touching either endpoint rather than a bare refusal — the two causes are direction (edges are ordered pairs) and a name that isn't the stored slug, and neither is visible otherwise. Endpoints accept slugs or branches; `by` records the asserting worktree (cwd) or `fleet`. Edges also ride each endpoint's row on [`wt fleet --json`](#wt-fleet) (`edges`, staleness computed) and are listed under the human table there, so merge planning reads them from the surface it already reads.

Every edge anchors both endpoints' HEAD SHAs at assert time and **expires when either branch moves** — stale edges grey in listings and are ignored for ordering until re-asserted (the CLI refuses an edge whose anchors can't be resolved: an edge that can't self-expire is worse than none). Edges with a merged/destroyed endpoint are dropped at reap. The board does not reorder rows by edges: they are read where the merge order is planned (this command, `wt fleet` and its JSON). `--blocks` vs `--prefer` (the default) tells the human which edges are safe to deliberately violate — nothing ever gates a merge.

### `wt section` / `wt section mv <slug>… <section>` / `wt section rename <old> <new>` / `wt section rm <section>`

Read and write the fleet's **sections** — the human's batching of worktrees ("To Merge", "On Hold", "Investigations"), rendered as the list pane's groups. Bare `wt section` (or `ls`) lists the sections in board order, each with the live rows filed in it, marking folded ones. Rows are in stored manual order (never-ordered rows last, by slug), not the order the board draws: status sort, stack grouping, creation positions and the Landed block are not applied (a folded section hides its rows, which reads exactly like a row that moved); `--json` gives `[{name, folded, slugs, shown}]` with the inbox last as `name: null`; `shown` is whether the board draws the section, that is whether one of its worktrees is drawn outside the Landed block (a landing that cannot be read counts as not landed). The text form lists the shown sections, then one `Remembered, …` line naming the rest. `mv` moves a worktree's whole **stack** by default (a stack is one merge unit) and reports `moved N (stack)`; `--only` moves just the named ones. A member whose own work has landed is a unit of its own, so moving a merged head moves only that row and moving its children leaves it where it is; rows being removed are never taken along. The TUI's move follows the same rule. Moving a landed row also prints where the board draws it (`<slug> has landed: the board shows it under Landed, whatever section it is filed in`; `<slug> ended with nothing to land: …` for a row whose work [ended with nothing to land](owed.md#the-landed-block)). Splitting a stack across sections is legitimate rather than a mistake — finished parents awaiting verification and their unstarted children genuinely belong in different buckets — so wt never auto-reconciles a split, and a row already in the target section is left alone rather than re-placed at the bottom. `mv` takes the section as the LAST positional so several rows land in one call, creating the section if it's new and matching an existing one case-insensitively (`mv x "to merge"` finds "To Merge" rather than forking a near-duplicate); `-` as the section means the inbox. **A batch moves what it can and names what it could not** (exit 1 when anything was skipped, so a script still sees the shortfall; re-running is idempotent). The case that shapes it is not a typo but a race a fleet manager hits routinely: read `wt section`, build an `mv` from it, and one of those rows is removed on merge in between. Bailing on the first bad name moved *nothing* while printing *one* slug, which read as "that one failed" and left the reader checking rows they believed had moved. `rename` onto an existing name **merges** into it, keeping fold state and relative order. `rm` drops the section; its rows fall back to the inbox and no worktree is touched. A section needs no removing: the board hides one with no row drawn in it, and it stays remembered, listed with `shown: false`, keeping its place and fold for the next row filed in it. A remembered section with no worktree filed in it is forgotten 30 days after a row was last moved or created into it, or sooner when more than 32 such names pile up. Stack groupings never appear here — those are derived from base records, so naming one would be writing down something wt recomputes.

Sections stay **asserted, never derived** (nothing in wt infers one; the derived Landed block changes only where the board draws a landed row, never the section stored and listed here), but they are no longer human-only: an agent that helped decide a merge batch can now record it instead of describing it and leaving the human to replay the conversation into the TUI by hand. Moves made from outside the TUI land on the **attention feed** — a grouping change the human didn't make is exactly the kind of thing that must not be discovered later, while their own `l`-picker moves stay on the firehose.

Sections are controller-owned. In `[instance] role = "worker"`, this command
refuses to run; remote rows are arranged from the controller TUI and the
worker's checkout/state is untouched.

### `wt fleet`

`wt fleet [<slug>…] [--json] [--fresh]`. Git status comes from a running host's reads where it can vouch for them, as for [`wt ls`](#wt-ls) (`facts` on each live `--json` row; `--fresh` reads every checkout). With no argument it reports every worktree. Named worktrees (slug or branch) are selected before anything else is read, so Git status, the batched GitHub query, dev-server status and operation locks cover only those rows, and the removed-history rows are left out. An unknown name exits 1 and names it. The output keeps its shape: a table, or with `--json` an array, even for one row. The table's PR column shows the row's own pull request, followed by `+1 PR` or `+N PRs` when that many of its [other branches](#one-pr-per-worktree) hold a pull request that is open or that GitHub has not answered for (`other_prs` in the JSON names them). An agent watching its own row runs `wt fleet "$WT_AGENT" --json` instead of filtering the whole fleet through `jq`. In both modes the GitHub, tmux, registry, dev-server and lock reads run concurrently, and GitHub is still one batched query that fails as a whole. PR data is display-only here, so while the events listener's snapshot is fresh and covers the reported branches it is used instead of a GitHub read: the table then ends with `PR data from the events daemon snapshot, Ns old`, and each live `--json` row carries `pr_snapshot_age_seconds` (`null` when GitHub was read live). Without a usable snapshot, a GitHub read some wt process saved within 90 seconds that covers the reported branches is used the same way (`PR data from wt's last GitHub read, Ns old`, and that age in `pr_snapshot_age_seconds`); a live read the command makes itself is saved for the next command or wait under the rule [`wt ls`](#wt-ls) follows. The status scan, the PR read and the Git half of the landings run side by side. The age is per row: a branch that a newer shared [`wt wait`](#wt-wait-condition---any---timeout-duration---slug-slug---json) read covers takes that read's answer and its age. An older snapshot is still used while GitHub's budget holds the daemon's next read back, and the closing line is then `GitHub reads are paced, using data N min old` or `GitHub budget low, using data N min old`; nothing is recorded from such a snapshot. See [github-events.md](github-events.md#graphql-budget).

**Watches ride each live row.** `watches` is an array, empty when the worktree waits for nothing, on `wt status --json`, `wt status --all --json` and `wt fleet --json` alike (top level on the row, not inside `work`). Each entry: `id`, `by` (who set it), `when` (one object per condition: `arg`, the text `wt wake` reads back, and `description`, the same in words), `then` (an object with a key per action still owed: `unblock` holds the gate text, `notify` the text for the person, `wake` the prompt) and `met_at` (RFC 3339, `null` until every condition has held). Keys are snake_case. Per-condition truth is on [`wt watch --json`](#wt-watch---all---json---slug-slug), not here. `owes` and `owed_phase` ride the same rows, live and removed: what the row still owes as [`wt owed --json`](#wt-owed---all---json---slug-slug) prints it, and `due`, `waiting`, `done` or `null` (not landed).

**Key spelling in `work`.** Read `work.blocked_on`, `work.verify_after_merge` and `work.verify_in`: snake_case, the spelling `wt status --all --json` uses for the same fields. The stored camelCase keys (`blockedOn`, `verifyAfterMerge`, `verifyIn`) stay in the block for existing readers, but a key read in the wrong spelling is `null`, which means "no gate", so new readers use snake_case. Those three keys are always present, `null` when unset, and `verify_in` reads `staging` for a check recorded before stages existed. A gated record's `work` block on `wt fleet --json` also carries `blockedOnState`, an object `{state, gate}`: the state the gate was asserted in (`todo` for a start gate) and the gate text it was recorded for. It counts only while `gate` equals the current `blockedOn`. `wt status --json` does not carry it. The two verify keys show only the first open check; a row can owe one per stage, and `owes` lists them all.

Session `alive` includes live Claude primary, Codex, OpenCode, and Pi tmux slots. A slot whose every pane is dead (its process exited or was killed and tmux kept the pane) is not alive, here, in `wt agent ls` and on the board alike.
`busy`, `state` and `pending` come from Claude discovery's typed state for the
live Claude primary, the same state the board and automations read. `busy` is
true unless its turn is over on its own live status with nothing pending, or
its process is gone: working, waiting on a question, approval or plan,
starting, background commands or subagents, a scheduled wake or loop, an
unknown state, a transcript-only reading, and a session launched without
wt's hooks that may have a wake are all busy. `state` is one of `working`,
`awaiting-user`, `pending` (turn over, background or scheduled work),
`finished`, `errored`, `starting`, `unknown`, `exited` or `compacting`
(compacting its conversation, or waiting to be closed after compacting,
which can come with `busy` false). `pending` is
`{"state":"known","shells","agents","monitors","wakes":[{"nextAt","recurring"}],"resumeAt"}`
or `{"state":"unknown","why":"no-hooks"|"not-observed"|"not-read"|"unsupported"}`.
`last_activity` comes from the primary's registry entry. All four are `null`
when that detail is unavailable, including Codex and OpenCode. `null` means
unknown, not idle. `busy` is not "a message cannot reach it": Claude Code
queues a prompt behind a turn, a loop and background work, so a row whose
`state` is `pending` (an agent waiting on its own background `wt wait`, say)
still takes `wt agent send` and wakes. Automations read the same state per
fire kind ([automations.md](automations.md#dispatch-pipeline)).

The [manager session](manager.md)'s single audit surface: one row per live worktree joining the **asserted** work status (state, note, risk, `at`, staleness vs HEAD) with observable **reality** — the active harness session's liveness (`alive`/`busy`/`last_activity`, using the same discovery behind `wt agent ls --json`) and the PR (number, title, draft, merge state, mergeability, CI rollup), all from the same single batched GraphQL round trip the TUI uses (never per-row `gh` calls). Each row also carries the human's manual TUI **section** — a second channel of asserted intent alongside the work status (a name like "Merge after Release" is a merge-ordering hint the manager should weigh; `null`/`—` = inbox, and inferred stack groupings never appear — those are derivable from base records and PRs). Rows follow inventory order, and the recently-removed rows ride along like on every fleet surface. The text table leads with an `ID` column (`B4`), JSON rows carry `id`, and names select by slug, branch or ID. The text table's `WORK` column shows `blocked/<state>` when a gate is set on a row whose work has not landed (a gated `ready` never reads as mergeable), and `due/<state>` or `waiting/<state>` for a landed row that still owes something, from the row's `owed_phase`; a landed row that owes nothing shows its plain state.

- `--json` — the contract. Live rows carry `section` plus nested `work`, `session`, and `pr` objects. **The `work` block is nested here and flat in `wt status --all --json`** (this surface joins three domains and has to namespace them; that one is status-only). So the asserter is `.work.by` here and `.by` there, and getting it backwards returns `null` rather than an error — indistinguishable from the `null` that legitimately means "unattributed", which reads as "the field isn't populated" instead of "I asked for the wrong path". Review state is **three separate numbers**, because collapsing them made the field lie: `unresolved_threads` is every open review thread (what GitHub's PR page shows), `unresolved_human_threads` excludes bot-opened ones, `unresolved_threads_more` is `true` when both are lower bounds because GitHub holds more threads than wt read (over 300 on the pull request, or a follow-up page failed; see [github-events.md](github-events.md)), and `review_bot` is the bot's own rollup — in `checklist` mode the unticked-box count from its summary comment, which thread resolution does **not** affect. `review_bot.stale` is the half that decides what `state` is worth: it means the bot has not reviewed the CURRENT head, so `clean` there says "found nothing in an older commit", not "passed". The TUI already refuses to paint that green, and this surface used to omit the flag entirely, handing every JSON reader exactly the reading the badge withholds. It matters most to whoever acts on it rather than displays it: an agent working through a bot's follow-up reviews (`/babysit`) stops at the first stale clean, believing the commit it just pushed came back empty. Checklist mode only; `false` otherwise, which is what every reader already inferred from the absent field. On a repo where all review is done by a bot, the human count is permanently 0, so reporting only it reads as "nothing to chase" while the bot sits on unaddressed findings; when GitHub is unreachable (no `gh`, not authenticated, fetch failure) rows still emit with `pr: null` plus a `pr_note` saying why — so "no PR" (`pr` and `pr_note` both null) stays distinguishable from "couldn't ask". With `WT_GITHUB=off` nothing is read from GitHub, the events listener's snapshot included, and `pr_note` reads `GitHub is switched off (WT_GITHUB=off)`. Removed rows are the same `kind: "merged"|"removed"` entries as `wt ls --json`, and live rows are `kind: "live"` — branch on the value before reading `work`, which only live rows have. **The stack and its ordering ride the row too**: `base` is the effective merge target (the recorded fork base, else `[branch] base`; never null, same derivation and value as `wt ls --json`) and `edges` are the merge edges touching that slug, the same objects `wt edge --json` prints plus `stale`. An edge rides **both** of its endpoint rows, so dedupe on `from`/`to`, and ignore stale ones for ordering as every other consumer does. Neither field existed here until 2026-08-31, which cost exactly what a missing field on a primary sense costs: a real four-deep stack carrying three `blocks` edges read as four independent branches with no constraints, and the manager reported to the human that no ordering existed — twice. `wt edge --help` had promised this surface read edges the whole time, and the omission was undetectable from the output, because absence of an edge is *defined* to mean "no known constraint".

Merge arming rides the row as two fields, because GitHub has two mechanisms: `merge_queue` (top level, null when the branch is not in its base's queue; otherwise `position`, `state`, `enqueuedAt`) and `pr.auto_merge` (classic auto-merge armed). A PR with neither is not armed, whatever an earlier `wt merge` returned. A live row also carries `queue_removal`: `null`, or `reason` and `at` (RFC 3339 or null) when the PR is open, not set to auto-merge, absent from a merge-queue read that was complete, and GitHub removed it from the queue after wt armed it. That queue read is this command's own GitHub read, or a complete [`wt wait`](#wt-wait-condition---any---timeout-duration---slug-slug---json) read that covers the branch; a row shown only from the events listener's snapshot carries `null`, since the snapshot alone never proves a pull request is not queued. The table's PR column then reads `#7 removed from the merge queue: <reason>`.

A PR's `draft` and `merge_state` are also emitted under their older names `isDraft` and `mergeStateStatus`. Merge fields (`merge_state` from GitHub's `mergeStateStatus`, `mergeable`) are lowercased GitHub enums with one twist: GitHub computes mergeability **lazily**, so its `UNKNOWN` is reported as `"computing"` and wt never polls — re-run after a few seconds if you need the answer (the query itself is what triggers the computation). On terminal (merged/closed) PRs the merge fields are null rather than eternally "computing".

### `wt manager` / `wt manager send <text…>` / `wt manager report [--ok|--warn|--err|--info] <text…>`

Attach the singleton [manager session](manager.md), or send a new actionable
cross-owner fact or question. Routine progress, acknowledgments and papercuts
require no reply or onward message. `wt manager send` cold-starts the session
detached when absent; nothing comes back. It is the TUI's `m` session. Codex
resumes its manager-owned primary conversation, separate from the `.` slot.
`wt manager send --hold <id> [text...]` shares a checked hold reference; the text may be omitted when a hold is given.
`wt manager send --steer <text...>` delivers into the manager's running turn
instead of after it, as [`wt agent send --steer`](#wt-agent-sub) does: for a
finding that should change what the manager is doing now.

`wt manager report` is the reverse channel: it appends a short result line to a spool that wt's engine (the wt service, or a board with the service off) watches and surfaces on every board's **attention feed** (with a toast). It's how [`M` palette](manager.md#the-command-palette-m) commands hand their outcome back without the human attaching; the level flag (`--ok`, `--warn`, `--err`, or `--info`; default `info`) picks the line's color/loudness. Reports while no engine runs aren't replayed later — it's a live-delivery channel, not a log (the daily log records whatever surfaced).

### `wt issue [<slug>]` / `--id <ID>` / `--no-id` / `--clear-id` / `--gh <n>` / `--clear-gh`

`wt issue [<slug>] --read` fetches the full primary tracker task with the configured
`[issue_tracker] read_command`. Omit the slug to resolve the worktree containing
cwd, including subdirectories. Uses the same attachment override/no-id semantics
as identity lookup. No attached tracker task skips explicitly (exit 0); no reader
configured exits 3. Failed readers preserve their output and exit code (child
exit 3 becomes 1, keeping the unconfigured result distinct), with an
incomplete-context warning; timeout exits 124. No provider-specific API or login
is built into wt. Read-only identity lookup remains offline.

Show or edit a worktree's issue links. The **primary** tracker id is normally parsed from the slug (`eng-1935-…` → `ENG-1935`); `--id COZ-2185` stores an override for a worktree whose slug carries none (or the wrong one), and `--clear-id` drops it back to the parse.

The override has **three** states, because two could not say everything. Absent means "use the slug", a value means "use this", and `--no-id` asserts **this worktree has no tracker issue** — stored as an empty override, which is why issue resolution distinguishes absent from empty and why the stored override deliberately round-trips `""`. Only on a slug that carries an id does the difference show, and that is exactly the population that needs it: `--clear-id` on `coz-2101-connector-research` fell straight back to `COZ-2101`, so before `--no-id` there was no way to say the work is not that ticket. An asserted none renders nothing in the issue row, makes `{{issue_id}}` empty, and fails `requires = ["issue.tracker"]`, so the tracker automation stays put rather than moving somebody else's ticket. Reversible: `--clear-id` restores the derived answer. The TUI equivalent is `#` with an empty line. Readers resolve override-first, so the override is what the issue row links, what `{{issue_id}}` renders, and what `requires = ["issue.tracker"]` tests — the TUI equivalent is `#`. Neither form touches the branch.

The **secondary** GitHub issue is a separate per-slug record attached with `--gh <n>` (typically after a spec/breakout issue is created mid-work) and detached with `--clear-gh`. The TUI's `i` key and `y i` yank prefer the primary tracker URL and fall back to the attached GitHub issue when no primary URL is available; `I` / `y I` always target only the primary. `<slug>` also accepts a branch name.

Bare `wt issue <slug>` prints both, and marks the primary `(set)` or `(from slug)` — the only question the command exists to answer is whether clearing the override would change anything. Both ids appear in `wt ls --json` (`issue_id`/`issue_url` — resolved, not slug-parsed — and `gh_issue`/`gh_issue_url`).

## Stacked PRs

### `wt restack [<branch>] [--onto <ref>]`

Rebase the stack containing `<branch>` (default: the current worktree's branch) onto its updated parents — see [stacked-prs.md](stacked-prs.md). Fetches, reconciles each member's fork-base record against landed PRs (a merged parent reparents its children, anchors preserved), then squash-safe-replays every member onto its parent, force-pushes (skipped for branches with no origin counterpart), and retargets PR bases. A standalone worktree is just a one-member chain: it rebases onto its recorded base, or plain trunk when there's no record — so this (and the TUI's `R`) works on every worktree, not only stacks. `--onto <ref>` overrides the trunk the roots land on.

While another restack, create or removal holds a lock on one of the stack's worktrees it exits 1 having changed nothing, and says to wait (`wt wait 1m`) and run the same `wt restack` again.

On a merge conflict it exits 3 and names the failing branch + backup branch — `wt` never auto-resolves conflicts; the `/restack` skill (or you) does. The one exception is a resolution Git itself recorded: with `rerere.enabled` set, a stop whose every conflicted path Git settled from a recording is continued ([stacked-prs.md](stacked-prs.md#restacking)).

### `wt restack prune-backups [--days <n>]`

Delete the engine's `backup/restack-*` branches older than `--days` (default all).

### `wt skills [status|sync|diff|reset]`

Keep wt's bundled agent skills (`wt`, `restack`, `manager`, `shepherd`, `babysit`, `start`, `handoff`, `triage`) and the short managed instructions block installed and current across every harness on the machine — following symlinks, deduping shared directories, and writing through rulesync pipelines (durable source + regenerate) where one manages the target. See [skills.md](skills.md) for the full model.

- `wt skills` / `status` — freshness of every unit at every target, marking declined updates.
- `sync [<name>...]` — interactive install/update; the same flow the TUI runs at startup. An instructions block it replaces is named with how its length changes. `--yes` accepts all missing/outdated units without prompting (never touches modified copies); `--force` additionally allows overwriting modified copies. Naming a unit explicitly overrides a remembered decline. `install` is a legacy alias.
- `diff <name>` — what a sync would write for each target: the installed body prefixed `-`, the bundled body prefixed `+`. It is a whole-body comparison, not a unified diff with hunks.
- `reset [--answers|--declines]` — forget remembered template answers and/or declined updates.

`wt remote agent start <slug>` uses `skills sync --yes` as worker provisioning
before forwarding the start. That installs missing/updates managed bundled
skills plus instructions without overwriting modified copies; `agent start`
then refuses to submit the harness-native command if the selected harness still
cannot resolve `start`.

### `wt update [log] [--check] [--release TAG]`

Update to the latest verified native release; this does not modify a source checkout. `--release` selects an exact published tag instead, including a withdrawn one. The preview channel is retired: `--channel preview` is refused. Candidate binaries are checked before activation and boot-probed; a failed probe returns to the last good version. See [updates.md](updates.md).

- `log` — print the update and rollback journal, current and last-good builds, and any declined build.
- `--check` — only report whether an update is available; don't apply.
- `--head` — legacy source-updater option; rejected because native updates require a published release.

The TUI can offer the same update at startup. `[update] startup_check = false` disables the offer; `WT_UPDATE=off` disables update checks and activation for that run. `WT_UPDATE_GITHUB_TOKEN` is sent to `api.github.com` (and nowhere else) with release lookups, for a network whose shared address has spent GitHub's unauthenticated allowance (`GitHub returned HTTP status 403`). Update state is kept under the native install root.

### `wt install [--release TAG] [--path]`

Install a verified native release without requiring an existing wt binary. The
optional `--path` flag ensures `~/.local/bin/wt` points to the stable launcher.
For an initial install from a shell, the release also publishes `install.sh`.

### `wt rollback [<release-or-sha>]`

Activate a previously installed native version, defaulting to the last known good build. This changes the launcher pointer and records the transition; it does not rewrite durable application data. See [updates.md](updates.md).

### `wt version`

Print the native version and build identity. Also available as `wt --version` / `-v`.

### `wt protocol`

Print the worker protocol, the rules for an agent working in a wt worktree, exactly as wt gives it to each worktree session it starts (see [skills.md](skills.md#the-worker-protocol)). It is for a session wt did not start: a harness run by hand in a worktree, a subagent, or OpenCode. It reads no configuration and runs anywhere.

## Integrations

### `wt auth codex <changed|status|relogin>`

Coordinate Codex account switches on managed workers; see [remote.md](remote.md). `changed` records a successful local switch for every managed worker using this `CODEX_HOME`. `status` prints the controller's requested generation without contacting hosts. `relogin [--pending] [--host <host-or-label>]` signs in on each managed host from an interactive terminal; without `--pending` it requests a new switch first, and `--host` restricts the visit to one configured host. `changed` and `status` need no repository config.

### `wt controller <sub>`

Runs named controller-side services for managed remote tools. Configure the
allowlist in `[managed.services]`; see [configuration](configuration.md#managed--settings-for-every-managed-remote).

| Command | Behavior |
|---|---|
| `serve` | Run the repository's private controller daemon and supervise managed-host SSH forwards. Intended for the host service manager, independently of a TUI. |
| `status` | Probe the local socket and verify the daemon loaded the currently selected configuration and native build. This does not assert remote tunnel health. |
| `exec <service>` | Read JSON from stdin, invoke the named controller service through `WT_CONTROLLER_SOCKET`, and return its stdout, stderr, and exit code. A service whose program cannot be started is reported as not executed with exit 75. Falls back to `$WT_MANAGED_ROOT/controller-endpoint` for existing sessions without the socket variable. Configuration-free so provisioned wrappers can call it from any directory. |

The caller cannot supply an executable, extra argv, cwd, or environment.
Admission failures report that nothing was executed. Transport errors after a
request write report an uncertain outcome and are never retried automatically.
Input is bounded at 2 MiB, each output stream at 2 MiB, and execution at 120
seconds. Four requests can run concurrently; shutdown drains accepted requests.

### `wt service <sub>`

The wt service is this repository's engine (sources, action controller,
automations, watches, maintenance, the GitHub events listener) in a process
of its own, serving boards over a private Unix socket; [service.md](service.md)
is the overview. By default (`[service] enabled = true`,
[configuration](configuration.md#service)) `wt` connects to it, starting it
when nothing runs, and opens no database and starts no sources or controller
of its own. With `enabled = false` or `WT_SERVICE=off` the board runs the
engine in-process; such a board that finds a service running for the same
repository says so on the attention feed, naming `wt service stop`.

- `wt service status [--json]`: running or not, pid, version and build,
  start time,
  uptime, `keep_running`, manager, environment (`login shell`,
  `minimal (capture failed: <why>)` or `inherited from whoever started
  it`), the installed login unit, attached boards, requests in flight,
  whether it is starting, restarting in place or stopping (`starting`,
  `restarting` and `stopping` in `--json`),
  whether its configuration fingerprint matches this invocation's, and the
  socket and log paths. Its build line says what is true for this caller:
  `this build`; the installed build when this wt is an older build an agent
  session kept, which is then correct; or what `wt service restart` would
  move it to. It asks the service over its socket; when nothing
  answers it reads `state.json` and probes the lock, and says which
  (`source` is `socket` or `state file` in `--json`).
- `wt service start`: start it in the background unless it runs, and
  return once it answers. With a login unit installed its manager starts
  it (`launchctl kickstart`, or `bootstrap` when it was stopped;
  `systemctl --user start`). A service that is stopping is waited for first,
  and one restarting in place is waited for until its successor answers.
  When another start already holds the lock and the holder records that it
  is starting (or restarting), it waits for it to answer, up to a minute,
  and prints `wt service running`: several starts at once all succeed with
  one service. A lock holder that does not answer and is not coming up (a
  hung service, or a board running in-process) is named, and nothing is
  started.
- `wt service stop`: ask it to stop, then wait (up to a minute) for its lock
  to be released. It refuses new requests, lets accepted work finish and
  deliver its replies, and says goodbye. Boards then show `the wt service
  was stopped (wt service start)` and come back when it is started again;
  no board starts it on its own. A stop that arrives while a restart is
  draining wins: the service drains and exits instead of running again,
  and a later restart request is answered with that stop. A stop that
  finds the service restarting in place or starting waits for it to answer
  and asks it then, so a stop sent right after a restart ends with no
  service rather than reporting it not running. A request still queued and
  not started when the drain ends is answered `Not started: wt is shutting
  down`. A service that holds the lock but does not
  answer (and is not coming up) is sent SIGTERM, but only once its pid is proven: the lock is held
  and that process began no later than the start time it recorded. With a
  login unit installed the manager stops it (`launchctl bootout`, then
  waiting until launchd no longer lists the job, which it does until the
  drain ends; `systemctl --user stop`); it stays stopped until the next
  login, `wt service start`, or a board that starts.
- `wt service restart`: stop it the same way and start it again from this
  shell, so the new service takes this shell's environment; attached boards
  are told it is restarting (`Control::Replace`, which an older service
  that does not know it takes as a stop) and reconnect to the new one. With a login unit installed the manager
  restarts it (`launchctl bootout`, a wait until the drained job is gone,
  then `bootstrap`;
  `systemctl --user restart`) and the new process reads the login shell's
  environment again.
- `wt service install [--force]`: start this repository's service at login
  and after a crash (below). A current unit is left alone unless `--force`.
  It refuses while the configured `[service] enabled` is false, saying to
  set it to true; `WT_SERVICE` does not change that.
- `wt service uninstall`: stop the service and remove the unit; `wt` or
  `wt service start` starts it again, spawned as without a unit.
- `wt service logs [-n N]`: the last lines of `service.log`, the spawned
  service's own output (the engine logs to the app log as always).
- `wt service run [--manager launchd|systemd]`: run it in the foreground
  until SIGTERM, Ctrl+C or `wt service stop`. A login unit passes
  `--manager`.
- `wt service reconcile` (hidden): what a newly installed build runs after
  an install; asks every service of this install on another build to
  restart in place, then waits for all of them together (up to a minute each), and
  retires the legacy GitHub events launch agent (see
  [updates.md](updates.md)). `wt rollback` runs it too when the build it
  activates has the service. `wt events reconcile` is the same command, for
  builds before the service.

The `wt service` commands reach a service of any build over a control
connection: a `Control` hello followed by one request (`Status`, `Restart`,
`Replace` or `Shutdown`), decoded tolerantly, so a newer build can stop or restart an
older service and the reverse. Boards still need the exact build.

A board starting the service spawns `wt service run` from its own
executable (or, when it is an older build of an install that an agent
session kept, from the install's stable launcher, so the service runs the
installed build and is never moved back) in a new session, through a short-lived intermediate process
so the service is never the board's child (a board that re-execs itself
would otherwise leave it an unreaped zombie once it exits), with the main
clone as its working directory,
its stdio appended to `service.log` (rotated to `service.log.1` past 1 MiB
when a board or `wt service start` spawns it; a login unit's manager appends
to it and never rotates it), and the board's environment, without what
describes one terminal or session (`TERM*`, `TMUX*` except
`TMUX_TMPDIR`, `SSH_TTY`, `SSH_CONNECTION`, `SSH_CLIENT`, `PWD`,
`OLDPWD`, `SHLVL`, `_`, `COLUMNS`, `LINES`, `WT_AGENT` and the
launcher's build variables; `SSH_AUTH_SOCK` and `TMUX_TMPDIR` stay) and
with the configuration selectors pinned as wt pins them for tmux sessions,
so the service loads the configuration the board resolved. The board waits
up to 10 seconds for it to answer, printing `wt: starting the wt service`
once if that takes more than 300 ms; a service another board or command is
already starting (its `state.json` says `starting` or `restarting`) is
waited for up to a minute rather than called hung. If it cannot be spawned, or exits as it starts, or never answers and
nothing holds its lock, the board stops the process it spawned, takes the
service lock for its own lifetime and runs in-process, saying so once (on
stderr and the attention feed); while it runs, no service starts beside its
engine. A service draining accepted work is waited for, with `waiting for N
accepted action(s) to finish`. If a process holds the lock and its status
does not answer, `wt` exits non-zero naming its pid and `wt service
restart` (or, for an in-process board, saying to quit it): it never runs a
second engine beside a hung one. One whose status answers but which does
not take the board's hello (a build whose hello this one cannot read) is
named the same way, with its build, rather than waited on. Two boards starting together
end with one service; the other spawned process finds the lock taken and
exits quietly.

At hello a starting board whose configuration fingerprint differs from the
service's restarts the service in place (so "restart wt to pick up
configuration" keeps its meaning): the service drains, says goodbye, and
execs its successor (the stable launcher when it runs from an install, else
its own executable) with the same arguments and environment, keeping its
pid. A starting board of another build that is the build `wt` launches now
(the install's current build, or a development binary's own) restarts it
too; a development board does so by stopping it and starting its own. A
board that is not that build (`wt update` ran since it started) relaunches
onto the installed build, or, when it cannot, exits with code 75 and asks
to be started again. A board whose
connection is lost keeps its last board under a one-line notice, fails new
actions at once, answers requests still owed as uncertain (a session it
runs is left alone and ends quietly), and reconnects with backoff from
100 ms to 2 s: after a crash it starts the service again itself; after a
restart it waits up to 20 seconds (longer than the launcher's 15-second boot
probe of a freshly installed build) for whoever restarted it before starting it
itself; after a stop it only waits. A reconnecting board that finds another
build serving stays disconnected with `the wt service runs another build;
restart wt`, unless that build is the installed one and it is not: then it
relaunches onto it (see [updates.md](updates.md)).

With `keep_running = true` (the default) the service stays up with no board,
so watches and automations keep running; with `false` it exits once no board
has been attached for 30 seconds and no request is in flight. Every 30
seconds it checks that its socket path is still the socket it bound and its
state directory still exists, and stops gracefully when not (a deleted
fixture or state directory never leaves an engine running).

One service per repository: it holds a lock in
`~/.local/state/wt/service/<digest of repo_id>/` (mode 0700) for its whole
life, including across a restart in place (the lock's descriptor crosses
the exec), binds `terminal.sock` there (mode 0600; under `/tmp/wt-<uid>/`
when that path would not fit a socket address), and writes `state.json`
(pid, build, version, start time, configuration fingerprint,
`keep_running`, manager, environment, and its phase: `starting`,
`serving` or `restarting`), removed on exit and kept across a restart in
place. Boards and the `wt service`
commands trust the socket only when its directory is private to this user
and the peer runs as this user.

#### Login unit

`wt service install` writes a unit that runs the install's stable launcher
(`<install root>/bin/wt service run --manager <kind>`), never a development
binary or a `versions/` path, so the service follows updates; it refuses
when no install exists. The unit is named by the service directory's digest:

- macOS: `~/Library/LaunchAgents/com.wt.host.<digest>.plist`, loaded with
  `launchctl bootstrap gui/<uid>`: `RunAtLoad` true, `KeepAlive` with
  `SuccessfulExit` false (restarted after a crash, not after a clean exit),
  `ProcessType` Interactive, `LimitLoadToSessionType` Aqua, `ExitTimeOut`
  70 s (the drain's minute plus margin), the main clone as working
  directory, stdout and stderr to `service.log`, and `EnvironmentVariables`
  holding `HOME`, the pinned `XDG_CONFIG_HOME`, `WT_CONFIG` and
  `WT_REPO_CONFIG`, and `WT_INSTALL_ROOT` when the install is not the
  default one.
- Linux: `~/.config/systemd/user/wt-host-<digest>.service` (under
  `$XDG_CONFIG_HOME` when set), `Restart=on-failure`, `RestartSec=2`,
  `TimeoutStopSec=70`, `KillMode=process` (a stop signals only the
  service, so wt's tmux server and its agent sessions survive a restart
  when the service started that server), output
  appended to `service.log`, the same environment (`$` is doubled only in
  `ExecStart`, where systemd expands it), `WantedBy=default.target`; installed with `systemctl --user
  daemon-reload` and `enable --now`.

Install and uninstall hold a per-user lock (`~/.cache/wt/service-units`).
An existing unit file is rewritten or removed only when it provably runs
this repository's service: its label or name, the launcher arguments, the
log path and the pinned `WT_CONFIG`/`WT_REPO_CONFIG` must match. A unit of
another configuration, or one that cannot be read, is named and left
alone. A changed unit is unloaded, rewritten atomically and loaded again;
a service a board spawned is stopped first, so the manager's takes the lock.
Every `launchctl bootout` (stop, restart, a reinstall, uninstall) is
followed by a wait, up to the 70 s exit timeout plus 10 s, until launchd no
longer lists the job: bootout returns while the job still drains, and a
`bootstrap` meanwhile fails. Install returns once the service answers.

A service that exits cleanly (a stop, or its socket or state directory gone)
is not started again by the manager; one that crashes or is killed is.

While a unit is installed nothing spawns the service: a starting board asks
the manager to start it (at most every 5 seconds) and waits 15 seconds,
then exits naming the manager, `service.log` and `WT_SERVICE=off` rather
than running in-process. A board asks only under the unit lock, after
checking the unit is still installed, so a board racing `wt service
uninstall` spawns the service instead of asking a manager that no longer
has it. On macOS, a board with no GUI login session (over ssh, no one logged
in at the Mac) exits at once saying launchd runs the unit only in that
session and that `WT_SERVICE=off` runs the engine in-process. A
reconnecting board after a crash asks the manager too. A manager's SIGTERM is a stop: boards show the stop notice
and reconnect when the manager starts it again. A restart in place still
execs the launcher in the same process, which the manager keeps as its job.
A development board that finds the managed service on another build
refuses to replace it, naming its build, the manager and `WT_SERVICE=off`.
A managed service ignores `keep_running = false`, since its manager would
start it straight back.

A service started with `--manager` reads the login shell's environment
before it starts any thread: from a clean base (`HOME`, `USER`, `LOGNAME`,
`SHELL`, a system `PATH`, `TERM=dumb`) it runs `$SHELL -l -i -c` (the
account's shell when `SHELL` is unset) printing the environment
NUL-separated between markers, so rc output does not confuse it, and gives
it 5 seconds. It keeps the manager's `SSH_AUTH_SOCK`, `TMPDIR`, `XPC_*` and
the unit's pinned selectors, and never imports `TERM*`, `TMUX` and other
`TMUX*` but `TMUX_TMPDIR` (which places wt's tmux server), `SSH_TTY`,
`SSH_CONNECTION`, `SSH_CLIENT`, `PWD`, `OLDPWD`, `SHLVL`, `_`,
`COLUMNS`, `LINES`, or wt's per-session variables. When the shell fails,
exits early or takes longer, the shell is killed with its process group and
the service runs with the manager's environment and the launcher's
directory first on `PATH`. `service.log` gets one line naming the outcome
and `PATH`; a restart in place keeps the environment it captured. A
service a board spawned keeps the board's environment, as before.

A board of a managed service starts wt's private tmux server itself when
none answers, on connect and on each reconnect, off the input path
(`start-server` with wt's tmux configuration and `exit-empty off`, so the
server stays up with no session until it is killed), so sessions take the
terminal's context rather than the service's. If the
service still has to start the server, it logs that once at info.

### `wt events <sub>`

The GitHub webhook listener runs inside the wt service, or, when the
service is off, in the legacy launch agent when one is installed and
otherwise inside an open board; see
[github-events.md](github-events.md#where-the-listener-runs). The table
describes the commands with the service enabled; with it disabled,
`install`, `uninstall`, `start`, `stop` and `restart` operate the launch
agent as before the service.

| sub | what it does |
|---|---|
| `install` | retire the legacy macOS launch agent, generate the HMAC secret when none is configured, and say where the listener runs |
| `start` | make sure the wt service (which hosts the listener) runs |
| `stop` | explain that the listener stops with the service (`wt service stop`); exits 1 |
| `restart` | restart the wt service in place, and with it the listener |
| `status` | who hosts the listener (the service with its pid, another pid, or why nothing does), bind address, pid, delivery count, last fetch/error, snapshot age, a `budget` line from readings wt already has (the listener's snapshot, the board's last read and the read waits share): the newest reading of each window still open, with its age, as `4613 of 5000 left (resets in 22m), read 40s ago`. The `account` GitHub reports for the token is always printed, from `github-account.json` in the cache root while the recorded readings belong to that login. Only when no recorded window is still open, and `[github.events]` is configured, GitHub is asked for the `budget now` of every window it has open, or `unavailable: <why>` (at no GraphQL cost; see [github-events.md](github-events.md#graphql-budget)). `listener build stale` when the hosting process runs a build other than the installed one |
| `secret` | ensure a webhook secret exists and print setup guidance; a newly generated inline secret is printed for configuration |
| `uninstall` | retire the legacy macOS launch agent: unload and remove it when it provably belongs to this configuration, leave it alone otherwise |
| `serve` | run the listener in the foreground, as a diagnostic; graceful shutdown on SIGTERM is bounded to 5s |

### `wt agent <sub>`

Message wt-owned coding-agent targets from scripts or another session.

`send` addresses worktree slugs, branch names, and the special `wt`,
`dotfiles` and `manager` sessions (`main`, a removed slot, is refused with
that said). A worktree target resolves as an exact
slug, then an exact branch, then the last path segment of the requested name
(so `prefix/slug` finds `slug`). It selects a LIVE harness at that target and
falls back to the `Shift+Tab` primary only when nothing is running there. If
several are live, the primary wins. Messaging has no harness override; stale
`--harness` callers fail instead of forcing the wrong session.

That routing rule is the whole point of the command. The primary is one
repository-level setting (`<cacheRoot>/harness.json` — "what F12 would spawn
next", falling back to `[harness].primary`), not a per-worktree one, and routing
by it alone sent three fleet messages to a Claude
session that `send` cold-started for the occasion while the Codex session wt had
itself launched in that worktree got none of them. Because `send` cold-starts,
the failure *creates* a plausible-looking session instead of erroring, so every
send reported success. Hence every send now prints which harness it chose and
why, and a tmux probe that cannot be answered says so out loud rather than
quietly reading as "nothing is live".

| sub | what it does |
|---|---|
| `send <target> [text...]` | ensure the target's selected harness session exists, then submit text; reads stdin when no text args |
| `send <target> --hold <id> [text...]` | validate an existing resource-hold reference and send its immutable metadata plus recipient check; never renews it |
| `send <target> --steer [text...]` | deliver into the agent's running turn rather than queueing behind it (below); for feedback that should shape work in progress, not a new task |
| `start <slug>` | ensure that session exists and invoke the bundled `start` skill using that harness's native prefix (`/start` for Claude, `$start` for Codex/OpenCode, `/skill:start` for Pi) |
| `start <slug> --model <name>` | as `start`, with the Claude Code session started on that model family (`fable`, `opus`; its latest version). Claude Code only, family names only (a version or full model id is refused), and refused when the worktree's Claude session is already running, because a running session keeps the model it started with. For when a specific model was asked for; otherwise leave it out |
| `ls [--json]` | list the complete address book with target kind, cwd, live harnesses, selected harness, and why it was selected: `pinned`, `live`, `last-used` (the harness last attached to or started there, with none live), or the `primary` fallback |

Both commands are fire-and-forget with respect to the receiving agent's work,
but fail when delivery is known not to have reached the conversation or its
durable harness queue. Codex output distinguishes started, queued, and the
race-safe queued-or-started receipt. Use
`wt claude` below only for Claude-specific session inspection and control.

For Claude Code, a message sent while a turn runs waits for that turn to end
and then runs as a turn of its own. `--steer` hands it to the running turn
instead: wt's mod submits it with Claude Code's `wait: false`, so the model
reads it once the tool calls under way finish, and nothing is interrupted
(an idle session starts a turn with it, as without `--steer`). It reports
`as a steering message`; a steered message waiting on a long tool call
reads `submitted: the session has not recorded it yet` and is never sent
again. Only wt's mod can steer: a session without it, one whose mod predates
steering, or a slash command gets an ordinary queued send and one
`note: not steered` line saying why. OpenCode and Pi have no steering, and
`--steer` there sends as usual with a note. Automations and wakes always
queue.

For Claude Code, a session waiting on a person (an approval, a question or
a plan prompt) is never typed into: `send` waits for the prompt to be
answered or dismissed, then delivers, for up to 24 hours, polling every
quarter second. That holds for `--steer` too. A second send to the same session waits behind it. Ctrl+C
(or ending the calling process) cancels the wait with nothing sent, and
the command says so. Sends from the board and from automations wait 5
seconds instead and then report that the session is waiting on a human,
with nothing sent.

For Codex, `send` wakes the tmux session first and addresses its exact UUID
through Codex's durable queue. A busy session or one showing an approval or
question keeps the message queued until it is ready: Codex starts a queued
message only when the running turn ends, which can be never for an agent that
is waiting on the message itself. `--steer` instead delivers into the running
turn (`turn/steer`, pinned to that turn's id) and reports `steered`; with no
running turn, or when the turn ended first and Codex refused the steer, it
queues as usual. A lost steer reply is reconciled against recent thread items
and never re-sent. The direct Unix socket is
local to the target host. `wt agent send` refuses a remote row rather than deliver locally; message a worker by running the command on it
with `wt remote agent send ...`. If the
user-managed daemon is offline, wt uses `codex queue` against the same local
store. It never retries an ambiguous queue write.
If a live Codex tmux slot has no recoverable UUID, `send` falls back to typing
into that exact slot and reports that terminal transport was used. Codex slash
commands such as `/compact` also use guarded terminal input because its socket
queue treats them as ordinary text; `$skill` prompts continue through the
durable queue. Slash commands are typed once with one Enter, after checking
the exact thread and empty composer. `/compact` drops inline focus instructions
because Codex otherwise treats it as chat; other commands keep their arguments.
Multiline commands and control characters are rejected before terminal input.

### `wt hold`

Record a transient resource window without messaging agents or changing fleet
gates. These commands need no running manager, browser, tmux or Codex daemon.

```sh
wt hold set browser:19989 --scope 'browser execution during restart' \
  --at 2026-10-02T18:40:00Z --until 2026-10-02T19:00:00Z \
  --owner repair-owner 'Release once the restart finishes'
wt agent send affected-worker --hold <returned-id>
wt hold check <returned-id>
wt hold release browser:19989 --at 2026-10-02T18:41:00Z \
  --owner repair-owner 'Restart finished'
wt hold status browser:19989
```

Use current dates when running this example. `--at` is the original event time,
never queue/delivery time; future events are rejected. Owner defaults to
`WT_AGENT`, and is required explicitly outside an agent. Name the affected
operations in `--scope` and the release condition in the reason. The window must
be at most one hour. Release promptly when mutation ends. A different active
owner cannot replace/release a hold; the same owner cannot silently extend it.

Set returns JSON including a stable ID; exact replay preserves its deadline.
Check/status return `{active,reason,hold}`; exit 0 means the query completed,
and only `active:true` authorizes the named hold. Receivers must check at the
point of use because a native queue may deliver an already-released reference.
Inactive/unknown/error results grant no new freeze, without proving tool health.

Only the latest event per resource is stored; release watermarks prevent a late
older set from reviving a hold. Ordinary messages, acknowledgments, sends and
checks never create or renew holds. The host-local file beside `paths.state_db`
is shared only by callers using that state directory. A reference from another
host/store is unknown, not an instruction to pause work. Durable statuses,
merge dependencies and verification obligations do not expire with holds.

### `wt codex selftest`

Read-only diagnosis of Codex messaging. Checks the CLI version, the durable
`codex queue` fallback, and the app-server control socket when it is online.
The daemon is optional and user-managed; wt neither starts nor restarts it.

### `wt claude <sub>`

Inspect and control Claude Code sessions. New callers use `wt agent` for
messaging; the old `send` spelling is a compatibility alias and cannot force
Claude.

| sub | what it does |
|---|---|
| `send <target> [text...]` | deprecated alias for `wt agent send`; resolves the target's active harness and does not force Claude |
| `ls [--json]` | list slugs with a live Claude tmux session. `--json` adds `session_id`, `pid`, `cwd`, `socket_path`, `transport`, `tmux_session`, `status` (the legacy word), `state` and `pending` (the typed state, as on [`wt fleet`](#wt-fleet)), `waiting_for`, `busy`, and `last_activity` |
| `selftest [<slug>]` | check message delivery against live sessions, one line each: `✓` wt's mod has checked in for the session within the last 20 seconds, or the inspector probe a send runs next reaches the prompt (and says whether a typed draft survives); `–` neither route can reach the session (no mod and no socket, which is every session on Claude Code 2.1.339 and later that wt did not start with its mod, or a dead socket; the line says why the mod is missing and which), `✗` inspector delivery is broken, which is what a Claude Code update that moved the injector's anchors looks like. Messages to `–` and `✗` sessions still arrive by terminal typing. Exits nonzero only for `✗`, or for `–` on a session you named |
| `stop <slug>` | stop the target Claude session without typing into its pane (`kill` remains an alias) |

---

There are also internal entrypoints, not for direct use: `wt _destroy`, which `rm --background` / `clean` spawn for background removals; `wt _install-dependencies <path>`, the command of the background install action; `wt _maintain-origin`, the detached ref maintenance a creation starts; and `wt _delete-removed-checkouts`, the detached worker the maintenance pass starts to delete checkouts a removal moved aside and never deleted.
