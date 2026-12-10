# Development

## Local Rust checks

`cargo xtask gate` is the complete local gate. It reports Cargo target size,
checks formatting, runs workspace Clippy with warnings denied, enforces crate
dependency direction and workspace dependency inheritance, checks that the
reference docs mirror the code, runs tests, then runs doctests. It uses `cargo-nextest` when installed and falls back to Cargo's
test runner otherwise. `cargo xtask gate --package wt-store` runs the same
checks for one package; that result is explicitly package-scoped and does not
claim that the workspace is green. Formatting and dependency-policy checks
remain workspace-wide in both modes; the docs check runs only in the workspace
gate. Package-scoped gates skip doctests for a binary-only package and say so
explicitly.

`cargo xtask preflight` is the release gate and what to run before pushing to
`main` or a `v*` tag. It runs the workspace gate, the packaging helper tests the CI lint job
runs, a `WT_BUILD_ID`-stamped debug build, and the native end-to-end suite
(`scripts/native-check.py`, eight checks at a time; `WT_NATIVE_JOBS`
overrides). On a clean tree whose HEAD did not move during the run it writes a
stamp for that commit under the common Git directory (`wt-preflight/<sha>`),
which linked worktrees share. `cargo xtask install-hooks` points the clone at
`.githooks`, whose `pre-push` refuses a push of an unstamped commit to `main`
or a `v*` tag. A commit whose only change since a stamped ancestor is the
release version in `Cargo.toml` and `Cargo.lock` inherits that stamp, so the
release bump does not need a second run; `scripts/preflight-stamped.sh` is
that rule, shared by the hook and `cargo xtask release`.
`WT_SKIP_PREFLIGHT="<reason>"` skips the check for one push. The hooks chain
to the global `core.hooksPath` hooks, which a repository hooks path would
otherwise shadow. Preflight does not cover the optimized release build (`cargo
xtask release` builds and exercises it), the Pi integration check (it needs
the pinned Pi runtime) or the Linux-only workload check.

`cargo xtask release X.Y.Z [--subject TEXT] [--dry-run]` cuts a release from
a preflighted `main` on an Apple silicon Mac; [updates.md](updates.md#releasing)
lists what it checks and does. `--dry-run` stops before the tag and push and
puts the version back.

The history this addresses: in October most failed release runs were native
end-to-end checks or deterministic test failures that a local run reproduces
(a protocol mismatch, a binary size limit, a dev-server start, a removal
assertion), plus a cluster of terminal timing checks that only failed when CI
ran them in parallel. The rest were GitHub capacity: macOS arm64 jobs that no
runner picked up, which is why releases are now built locally.

`cargo xtask deps-check` checks that dependencies declared by the workspace are
inherited with `workspace = true`. `wt-core`, `wt-platform`, and `wt-store`
remain independent foundation crates; `wt-config` may use the pure domain
types in `wt-core`. `wt-runtime` only depends on those foundations. `wt-board`
may depend on `wt-core` and `wt-runtime`, and `wt-tui` on those and `wt-board`;
neither can import service adapters that would move I/O into rendering or input
handling. `wt-app-core`, `wt-ops` and `wt-sources` take the board model from
`wt-board` and cannot depend on `wt-tui`, so the engine compiles no renderer.

`cargo xtask docs-check` fails when `docs/cli.md`, `docs/configuration.md` or
`docs/tui.md` no longer mirrors the code. It runs the `docs_mirror_*` tests,
which live with the lists they compare: `wt-cli` walks the Clap tree (every
visible command and option must be named under a heading for its command, and
every command or flag a heading or table names must exist), `wt-config` reads
the keys `known_keys.rs` takes from the serde types each section deserializes
into, the same list behind the loader's unknown-key warnings (each key must
have a table row under its section's heading and each row a key), and
`wt-tui` reads the help key table (each key must appear in a keymap table). The failure names what to add or remove. CI runs the same tests
in its test job.

`cargo xtask hygiene` reports the combined size of the workspace `target/` and
an external `CARGO_TARGET_DIR`. The 10 GiB threshold is a soft warning. The
report does not remove anything and gate never cleans automatically. For explicit
cleanup, `cargo xtask hygiene --clean-incremental` acquires exclusive Cargo
profile locks and removes only incremental compiler state that no build has
written for two days; the report says how much that is when the target is over
the threshold. Rustc rewrites a unit's incremental directory every time it
compiles the unit, so an idle one almost always belongs to a unit hash nothing
builds any more: a focused `-p` build unifies dependency features differently
from a workspace build, and each combination keeps its own copy (`wt_core` had
28 copies written in one day of agent work in the main checkout). Removing a
live one costs one from-scratch compile of that crate. It refuses if a profile
lock is held or if the workspace `target/` is a symlink. External targets are
measured but never cleaned. Stale compiled outputs are not removed; `cargo
clean` is the Cargo-aware way to drop them. Build concurrency defaults to four jobs (`CARGO_BUILD_JOBS` overrides
it), and nextest defaults to eight test processes. Most tests wait on
subprocesses and timers, so eight use about four cores on average and take
half the wall time of four; CI keeps four (`--profile ci`) for its 3- and
4-core runners.

The workspace's development profile keeps line tables for project code and
disables dependency debug symbols to reduce disk use. It sets
`split-debuginfo = "off"`: macOS's default, `unpacked`, leaves a new set of
object files beside each binary on every incremental rebuild and Cargo never
removes them, the main way a shared `target/` reached 714 GiB. On macOS,
backtraces therefore name functions without line numbers; panic messages
still give the file and line. Linux is unchanged. Do not replace the soft size
report with an automatic `cargo clean` or a broad artifact sweep.

## CI and release checks

`rust-ci.yml` runs formatting, Clippy, dependency policy, packaging helper
tests, unit and integration tests and the native suite on Linux for every
`main` commit and pull request. It is a signal for Linux, which is built and
tested but not released; no release waits on it. Releases are built on the
release machine and published by GitHub without rebuilding them
([ci.md](ci.md#workflows)).

`scripts/fixture.sh build` creates a native 24-worktree board with sections,
stacks, statuses and cleanup hazards. Build `wt-app` first, or set `WT_NATIVE_BIN`
to the binary to exercise. `scripts/fixture.sh probe` opens it in a private tmux
session; `scripts/fixture.sh rm` removes that fixture. `scripts/tui-test.sh`
also supports explicit native binary probes; without the fixture's isolated
configuration, treat a probe as read-only.

A change to what the TUI draws is looked at in real Ghostty:
`scripts/ghostty-shot.sh <probe> <out.png> [cols] [rows]` opens a background
Ghostty window with the person's own font and theme, attached to the probe,
captures that window alone and hands focus back. A locked screen captures
nothing; `scripts/tui-test.sh snap-color` is the weaker fallback. The
fixture cannot fabricate PR, check, review or session badges, so
`WT_DENSE_DUMP=<dir> cargo test -p wt-tui dense_board_dump -- --ignored`
renders a dense synthetic list (`render/list/dense_dump.rs`) to ANSI files
to `cat` into a probe-sized pane for the same capture.

The native checks (`scripts/native-*-check.py`) take wt's wording from
`scripts/native_expect.py`: a worktree's name (`B4 slug`, read from the
fixture's `wt ls --json`), the clock pattern, toasts, confirmation titles
and CLI lines. Change a string there once when wt's wording changes, rather
than in each check.

With OpenCode 2.0.29 installed, run
`python3 scripts/native-opencode-check.py --binary target/debug/wt --output /tmp/wt-opencode-validation`
for native messaging, skill expansion, stateless generation, compaction, F12,
picker/resume identity, manager isolation, and scoped removal. It uses a private
HOME, tmux server, OpenCode service port and loopback model; it does not use
personal provider credentials or conversations.
