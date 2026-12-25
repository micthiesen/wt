<!--
Keep this file focused on non-obvious, load-bearing traps. Product behavior
belongs in docs/; update the relevant reference when a contract changes.
-->

# wt agent instructions

wt is a native Rust terminal application for managing Git worktrees. The
workspace is under `crates/`; the production binary is `wt-app`, a shim over
the application library crates (`wt-app-core`, `wt-ops`, `wt-sources`,
`wt-host`, `wt-cli`), and its presentation model and terminal driver live in
`wt-tui` over the board model and action protocol in `wt-board`. The engine (state database, sources, controller, automations,
maintenance, events listener) runs in one wt service process
per repository; the board is a client of it over a Unix socket, or composes
the same engine itself with `WT_SERVICE=off`.

## Working in this repository

- Follow the current task and user authorization for branches, commits,
  releases, and external writes.
- Read the `//!` header of a crate's `lib.rs` and of the module you change
  first: it holds the rules for the whole crate or module. Read
  `docs/fleet.md` before changing status, manager, or automation agency, and
  `docs/philosophy.md` before adding anything that re-implements a harness
  mechanic (delivery, session lifecycle, idle detection, skills distribution)
  or grows the always-loaded instructions block or worker protocol.
- A command's behaviour is documented in its Clap help, a key in the board's
  `?` table, and a configuration key in the doc comment on its field in
  `crates/wt-config/src/schema.rs` or at the end of `load.rs`. These are what
  users read, so change them with the behaviour.
- Bundled skills are
  brand-neutral because wt is OSS. Edit bundled sources in this repository and
  distribute them with `wt skills sync`; do not edit installed copies. Replace
  the managed `instructions.md` block instead of appending; worktree rules go
  in `skills/protocol.md`, which wt gives each worktree session at launch.
  Both keep their enforced line budgets.
- wt supports macOS only and has no CI test run: `cargo xtask preflight` is
  the gate, `cargo xtask release` builds releases on an Apple silicon Mac and
  GitHub only publishes them. Only the `wt-app`
  shim carries the release version and build identity.
  Other crates stay at `0.0.0` and read identity through `wt::build_info`
  (`cargo xtask deps-check` refuses a compile-time read).
- Claude Code keeps OAuth credentials in both `~/.claude/.credentials.json`
  and the macOS Keychain item `Claude Code-credentials`, and refreshes only
  the Keychain on macOS. Code that ever reads them must take the
  `claudeAiOauth` entry with the later `expiresAt`, never the file first.
- A change to what the TUI draws (glyphs, layout, colours, badges) is not done
  until you have looked at it: run it on `scripts/fixture.sh probe`, capture
  it in real Ghostty at the user's usual size with `scripts/ghostty-shot.sh`,
  inspect the image, and say what you saw. Never take the person's focus:
  capture only through that script (a background window in their font and
  theme, focus handed back, only its own window closed), never by raising a
  window. A tmux text capture cannot show glyph width or colour, and tests
  cannot show that something reads well; use it only when the screen is
  locked, and say so.
- Use the existing Cargo workspace boundaries. `wt-config` owns selected
  configuration, `wt-store` durable state, `wt-platform` subprocesses and OS
  resources, `wt-runtime` scheduled source lifetimes, `wt-board` the board
  snapshot and action protocol (no rendering), `wt-vcs` Git operations,
  `wt-lifecycle` worktree safety, `wt-harness` agent adapters, and the
  application layers in order `wt-app-core`, `wt-ops`, `wt-sources`, `wt-host`,
  `wt-cli` (`wt-web`, the phone page, sits beside `wt-host`): move an item
  down a layer rather than reach upward. Keep pure domain rules in `wt-core` or the owning domain crate.
- When adding a faster or alternate path for an existing action, share the
  original's validation through one helper instead of copying or dropping it,
  and keep action-specific logic in the action's owning module rather than as
  a special case in generic dispatch. Document any intended behavior gap.
- Put filesystem/process work off the terminal input path. Sources publish
  prepared snapshots through `wt-runtime`; actions go through the host service
  and tracked controller. Use scoped cancellation and preserve accepted
  mutations through shutdown drains.
- To try an optimized build locally, use `cargo build --profile fast -p wt-app
  -p wt-launcher` (in `target/fast/`): `--release` links for minutes and is only
  for published builds.
- Run focused Cargo tests for changed crates, then the relevant workspace gate
  when shared contracts are stable. Before pushing to `main` or a release tag,
  commit and run `cargo xtask preflight` (about 3 minutes; the gate, packaging
  tests and native suite), the release gate: it stamps the commit, which the
  pre-push hook and `cargo xtask release` require (a version-only release
  commit inherits its parent's). Keep fixtures isolated from live worktrees,
  accounts, and agent sessions.

## Knowledge lives in the code

There are no documents beside the code: no guides, references, plans, progress
notes, changelogs or package READMEs. They go stale while the code changes, and
agents then trust the wrong one. The gate (`cargo xtask docs-check`) refuses
every Markdown file except `README.md`, `AGENTS.md` files, skills, eval
fixtures, and two pages that no code can hold: `docs/philosophy.md` (what wt is
for and what it leaves to the harness) and `docs/fleet.md` (who may do what, and
why). Those two record decisions, not mechanics; change one only when the
decision changes. What the code cannot show goes in a comment next to it, a
repeatable procedure in a skill, history in the commit message, and a plan in
the conversation or an artifact.

### Comments

Write a comment only for what a reader cannot get from the code, its names and
its types:

- why it is this way, when another way looks better or simpler;
- a rule from outside: a protocol, a quirk of Git, GitHub, tmux, macOS or a
  harness, a limit, a stored format. Link the source when there is one;
- a promise other code relies on, or an order that matters;
- the failure it prevents, when whoever simplifies the code would not see it;
- the unit, range or origin of a number: measured, required, or a guess.

How to write it:

- Put it at the narrowest place it governs: a line, a function, or the `//!`
  header of the module or crate it holds for. State a fact once and refer to
  that item by name elsewhere.
- Be brief: usually one or two lines, in plain sentences and the present tense.
- A `pub` item's doc comment says what a caller must know that the signature
  does not. `///` on a Clap argument or command is help text for users.
- Do not restate the code, narrate a change ("now", "no longer", "moved from"),
  tell history, or leave commented-out code. Git has the history. An old format
  that stored data still has is a present fact and stays.
- If the comment explains confusing code, first try a better name or shape. If
  a type, an assertion or a test can hold the rule, prefer that.
- A comment is part of the change: read those near the code you touch and fix
  or delete what is no longer true. A wrong comment is worse than none.

## Load-bearing contracts

- A process loads one fully merged configuration at startup. Keep repository
  identity independent of the caller's current directory; linked worktrees may
  have only a `.git` pointer and `commondir`, with configuration in the main
  clone. Tests must use isolated configs with an explicit repository identity,
  not ambient user configuration. Do not switch configuration sources midway
  through a process.
- Durable SQLite state is authoritative. Cache files, source snapshots, and
  event observations may be rebuilt; never clear status, layout, issue identity,
  fork-base records, or accepted operation history as a cache-refresh shortcut.
- Stack membership is inferred from per-worktree fork-base records. Preserve
  `baseSha` when rewriting a record; it is the squash-safe replay anchor.
  `baseBranch == trunk` means no parent. A branch is landed only when it has
  commits of its own beyond its recorded base and the required Git/GitHub proof
  succeeds.
- Cleanup never forces removal. Dirty files, unpushed commits, live operation
  locks, and outstanding `verifyAfterMerge` checks remain explicit hazards.
  Removal never deletes a branch wt has no claim to (trunk, production,
  kept-fresh bases, origin's default, another worktree's), even forced.
  Unknown inventory, GitHub, or host state is not evidence that cleanup is safe.
  Carry the advertised-base witness through confirmation and queued removal;
  revalidate it under the remove lock. A planning-time `landed` boolean cannot
  authorize a later worker to discard unpushed commits.
- Batched GitHub reads fail closed as a whole. A missing chunk is not proof that
  a branch has no PR. Retry transient transport failures at the chunk boundary;
  never turn rate-limit or ambiguous mutation results into automatic retries.
  Keep fetches batched and coalesced. The lane averages at most one network
  read per minimum interval. A background read also waits that interval from
  the prior fetch start, so slow requests count toward the floor. A read the
  user caused (after an accepted write, or a hard refresh) may start one
  interval early, which the reads after it give back. A rate limit whose reply
  names a reset holds user-caused reads too.
- Merge-queue submission and classic auto-merge are separate operations.
  Select from the PR's base branch when arming, inspect the PR's actual state
  when cancelling, and retain the expected head SHA across retries. A lost or
  uncertain mutation reply is not permission to send it again.
- wt passes on the person's own answer to an agent's question, permission or
  plan, and never decides one. An answer is one key press on a board for the
  prompt drawn there (`UiAction::AnswerPrompt`). No command, automation, skill,
  manager or web page may make one, and none may be added. It carries the
  prompt's witness, which the host compares under a lock as it hands the
  answer over (`claude/prompts.rs`): a prompt that changed, closed or was
  answered in the terminal is refused with nothing written. The terminal's
  dialog works as if wt were not there, and a wt that is slow, stopped or gone
  neither delays, answers nor closes it. A dialog wt does not know opens the
  session. The one dialog wt answers itself is Claude Code's
  resume-from-summary startup dialog (`claude/resume_prompt.rs`).
- A session belongs to a host and a persisted harness identity, not merely to a
  display name or slot. Do not assign one session to multiple owners.
  Pin configuration selectors and the running wt directory in each new tmux
  session; server-global environment can belong to another configuration.
- Release updates install immutable, checksum-verified native builds and probe
  the candidate before activation. Never describe source-clone fast-forwarding as the update path.
- Creation may record a pending selection, but select the new row only after it
  appears in the prepared visible rows. A refresh completing alone is not proof
  that the UI has rendered that row.
- Board data flows only through `wt-runtime` sources. Every leaf declares its
  persistence (`Disk` or `Never` with a reason); sources that read SQLite, logs
  or live process state are `Never`. Restored cache data is display-only:
  safety decisions take `Confirmed<T>` from a leaf handle, and a fetch keyed by
  another source's data skips while that input is unconfirmed.
- The events snapshot and the query cache are read across builds by schema
  (`wt_events::SNAPSHOT_SCHEMA`, `QUERY_CACHE_SCHEMA` in `query_cache.rs`):
  bump the constant when a persisted field changes meaning. A reader that
  decides, not only displays, still requires a snapshot from this build's
  daemon.
- Optimistic display uses only `wt_runtime::Pending`. A change stays shown until
  a fetch of the rows it names that *started* at or after the host's accept
  stamp shows it (a change that names no row waits for a fetch of the whole
  domain), the write fails, or its bounded deadline expires. For GitHub that
  fetch may read the written branch alone: only that branch (key
  `//branch/<name>`, with its own merge-queue entry) and the rows showing it
  are then claimed newer than the last read of every branch. A
  resolved request, an older fetch, a restored value or another process's
  stamp never settles it; a change the previous wt service accepted is
  rebased to the start of its successor's clock, which the service lock
  orders after it. Every
  new `UiAction` declares its effect in `UiAction::effect`; toggles resolve
  against the board the user saw, and GitHub writes carry a `PrPin`.
- Menus are presentation of the board. `UiAction::menu` is the single,
  wildcard-free declaration of each menu's source; do not keep a second list.
  When a menu is slow, publish its data through a source and build it from the
  board; never add a host round trip, a host-side cache, or a special case in
  generic dispatch to open it. Content only a host can fetch live (a CI log, a
  terminal's output) is `Menu::Overlay`: its overlay opens at the keypress
  with a loading body and the reply fills it. `Menu::Host` is a read a host
  makes as a step of another request; no key opens one. Builders are pure and
  total over any `Board`: a board that cannot answer yet says so
  (`LocalMenu::NotYet`, which also asks the sources to read again) instead of
  asking a host. Configuration they need goes into `DisplayPolicy`. Picker option values identify choices, never list
  positions, because open menus rebuild on each snapshot.
- Cached data decides what a menu offers, never what a write assumes. Every
  menu commit carries a witness of what was shown (`Seen<T>`, `PrPin`,
  `LiveSessionIdentity`, removal identity, ledger timestamps). The owning host
  compares it with current state at the point of writing, under the write's own
  lock where one exists, and refuses a mismatch with `controller::stale`;
  nothing is written and nothing is retried with the newer state. Do not
  loosen a witness to silence stale replies, drop it from a commit, or treat a
  witnessless commit as a menu commit. A confirmation reopened after a stale
  refusal takes no commit while it still names what was refused; it is
  rebuilt when the board shows something newer, or released after 5 s.
  `J`/`K` carries a `ReorderStep`
  resolved against the board on screen; the controller moves exactly the units
  that step names, and the store compares the layout it lists with the
  stored one inside the write. The controller's board never picks the
  neighbour or the unit.
- Keys belong to the layer the user believes is on top, and that layer is
  always on screen: every key that opens something opens it in the same input
  call, from the board or as a loading overlay. A loading overlay takes every
  key until it fills or is closed; closing it (Esc, `q`, Ctrl+C, its own key)
  or replacing it cancels its request. Nothing typed is held for later or
  replayed, and no key waits on a host with nothing on screen. After a
  menu key answers with a notice, keys that act (quit included) are held for
  the settle window; moves and Esc pass. After a confirmation closes, only a
  second tap of Enter, `y`, `n` or `q` is absorbed. A layer opened by key
  ends the window and takes its keys by its own rules.
- The board/service boundary carries data only: every frame type
  round-trips, proven on a populated board (`terminal_protocol_tests`).
  Board connections require the exact build; control connections
  (`CONTROL_PROTOCOL`: Status, Restart, Replace, Shutdown) and the hellos
  and refusals exchanged before the build is known stay readable across
  builds (frozen in `terminal_protocol_tests`). A lost reply is never permission to send again: requests in flight
  at a dropped connection resolve as Uncertain. Nothing on the input path
  waits on the socket. A client-mode board opens no state database and
  starts no source, engine or controller.
- One engine per repository: the service lock,
  which an in-process fallback board also holds and a restart in place hands
  across its exec. Restarts the engine asks for (skew, reconcile, `wt events
  restart`) are in place (same pid, exec of the successor); `wt service
  restart` is stop then start. Only a starting board or the CLI may ask for
  a restart, never a reconnecting board. A login unit and a restart in place
  run the install's stable launcher, never a `versions/` path, so updates
  land. The config fingerprint is the whole `Config` minus whether boards
  use the service (`WT_SERVICE`): a field that varies with the caller's environment or directory
  restarts the service on every board start. The terminal runs session clients and only the terminal ends them.
- Creation, removal and the engine's backfill on a newly listed slug are the
  only writers of worktree IDs. Reads, and commands other than creation and
  removal, never issue one; a worktree without one shows none. A remote
  host's ID is a `HostedWorktreeId` and never resolves as a local one.
- A feed line is a `wt_core::feed::FeedEvent` recorded through
  `feeds::record`. Add a kind with its facts rather than a sentence the board
  parses back; lines without an event are read only through
  `FeedEvent::classify`.
- A refused credential is one fact (`wt_app_core::credentials`): readers wait
  it out instead of failing on their own, and only exit 77, an OAuth refusal
  code, or a 401 to a freshly fetched token count. A 403 is an ordinary error.
- `R` always goes to the engine, which fetches and then decides. The board
  never declares a stack current from cached data.
- Hold state is self-expiring and resource-scoped. Recheck the exact hold ID
  immediately before honoring it; an unknown or stale copy creates no freeze.
