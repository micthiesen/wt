# Worktree checkouts

Each wt worktree is a linked Git worktree: `git worktree add` creates it
under the worktree root, `git worktree remove` removes it, and
`git worktree list --porcelain` is the inventory. Every checkout shares the
main clone's object database and refs, so a branch, stash or fetched ref is
visible from every checkout and survives the checkout's removal. Creation and
removal are implemented in `crates/wt-lifecycle`; the inventory and origin
fetch in `crates/wt-vcs`.

## Creation

Fork-base records, configured file copies, upstream wiring, locks, and
worktree status are handled by the lifecycle and VCS crates.

Configured copy globs skip directories that cannot contain a match based on the
glob's literal prefix. This avoids walking dependency trees for anchored files
such as `.codex/config.toml`, without excluding `node_modules` or other paths
when a glob explicitly matches them. Wildcards retain their existing ability to
span directories; broad patterns still require a broad scan. Copies never
overwrite files already present in the new checkout or follow directory symlinks.

Creation logs time the whole transaction, the origin fetch, the checkout,
configured copies, and foreground dependency installation separately. The
fetch and ref maintenance are one phase (`fetch-origin-including-maintenance`)
when maintenance runs before the checkout. Otherwise the fetch is
`fetch-origin`, and maintenance runs after the checkout in a detached
`wt _maintain-origin` process that logs its own duration under `wt::origin`.

The main clone's own packages are kept current by the origin fetch: after a
pull that moves the main clone's HEAD and changes a lockfile, wt runs the
install there ([architecture.md](architecture.md#external-effects-and-failures)).
With `seed_from_main_clone`, a creation copies the main clone's pnpm
`node_modules` into the new checkout before its install
([configuration.md](configuration.md)). That copy runs under the install's
lock (`main-dependency-sync` in `<git common dir>/wt-locks`), so it waits for
an install in progress and an install waits for it: a checkout never copies a
half-installed package tree.

## Removal

Every destroy path checks dirtiness and unpushed commits itself before calling
remove; keep that guard in `crates/wt-lifecycle` and the CLI cleanup planning
path. A linked worktree's branches and stashes live in the shared main-clone
database, so removing the directory loses only uncommitted files and the
branch wt deletes on purpose.

After the final revision check, removal stops the checkout's
`git fsmonitor--daemon` when one is listening. A witnessed checkout is then
renamed to a `.wt-removing-<slug>-…` sibling (inventory ignores these) and
deleted with `rm -rf` at utility QoS, at most two deletions at a time for one
lock directory. Only a pure `Directory not empty` failure, meaning something
created entries mid-deletion, is retried, a bounded number of times. If the
quarantine still cannot be deleted, the removal still succeeds and is
recorded, and a warning in the job log and attention feed names the
quarantine path to delete by hand. If the rename itself fails or the moved
directory is not the verified one, nothing is deleted.

### Completion of physical removal

Git worktree removal keeps its process and lifecycle lock until file removal
exits. The normal command timeout applies to queue admission only. After
spawn, elapsed time and caller cancellation do not stop recursive deletion
halfway. Output is still drained with bounded capture, and the worker records
the terminal result. Ordinary Git checks retain their existing timeout and
cancellation.

If Git exits unsuccessfully, wt reports that files may already be missing.
An accepted removal stays on the board, crossed out where it was drawn, if
cleanup fails. The attention panel reports the failure; any remaining checkout
can be reviewed and retried from that row.
wt does not automatically force or repeat the failed removal. A new attempt must
review current checkout identity and hazards.

## Trunk refs

A fork-base record is written for trunk forks too, storing the bare branch
name (`staging`). The stack-base resolver normalizes both spellings of the
trunk to `origin/<trunk>`: the main clone's local branch of that name is not
what the fetch moves, and measuring against it made ordinary trunk worktrees
report hundreds of commits ahead and borrow a colleague's commit subject as
their title. Anything that is not the trunk (a stacked parent, an external
base) resolves as the local branch first, then `origin/<parent>`.

## AI-session trust

Before spawning a session in a wt-owned checkout, wt marks the path trusted:
Claude in `~/.claude.json`
(`.projects["<path>"].hasTrustDialogAccepted = true`,
`crates/wt-harness/src/claude/`), Codex in `$CODEX_HOME/config.toml`
(`[projects."<path>"] trust_level = "trusted"`,
`crates/wt-harness/src/codex/`). Codex launch awaits an idempotent exact-root
trust write after resolving live inventory. The shared launch/message boundary
covers F12, picker sessions, cold message starts, automations, and configured
manager/main/source roots; a stale route cannot authorize another directory.
The writer preserves TOML settings,
comments and config symlinks, uses atomic private-file replacement, and refuses
malformed or concurrently changed config. An already-trusted root takes no
lock and writes nothing. When the OS denies the write (an agent sandbox
protecting `$CODEX_HOME`), the launch or message continues with one logged
warning, also on stderr inside the Codex sandbox; if Codex then shows its
folder-trust gate, message delivery reports it without typing into it.
It never trusts a parent or sibling
as a shortcut. Entries remain in the harness config after teardown. OpenCode
has no such gate. Pi uses its native `--approve` flag for the validated target
of that launch, without rewriting global trust or permission settings. See
[Pi sessions](pi.md) for its interactive control and managed-host behavior.

**The Claude write is verified, and repairs its siblings.** `~/.claude.json`
is one shared blob that Claude Code also read-modify-writes, and its window
between reading at startup and flushing its snapshot back is *seconds*
against the ~2.3ms wt spends, so a wt write can be complete, atomic, and
gone. The trust writer therefore reads back after the rename and re-applies
(3 attempts, 60/200ms), and reports an attention warning when it still could
not make it stick, because the next thing the user sees is the dialog. It also
re-asserts every sibling under the same worktree root that Claude already
has an entry for: a stale flush wipes a whole snapshot rather than one key, so
a per-path seed heals one worktree per spawn and leaves the rest. Repairing
siblings makes the Nth start heal the first N-1, so a batch converges. Siblings
are repaired, never introduced (entry must already exist), and the set is
derived from disk, so there is no list to maintain.
