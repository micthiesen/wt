# Checks, builds and releases

wt ships one build, `aarch64-apple-darwin`, and is checked only on the
machine that builds it. There is no CI test run: `cargo xtask preflight` on
the release machine, an Apple silicon Mac, is the gate, and GitHub only
publishes and announces what `cargo xtask release` built
([updates.md](updates.md#releasing)). Change a workflow and this file
together.

Releases used to wait on hosted macOS runners, which queue for 5 to 25
minutes per job and often never arrive (GitHub cancels a job no runner picks
up within about 15 minutes): v0.2.18 took 47 minutes from push to published,
25 of them one package job waiting for a runner. A hosted check after
publishing also withdrew a good release over a GitHub 403 that said nothing
about its assets (v0.2.20). So nothing on the release path runs on a hosted
Mac, and nothing after it can withdraw a release.

Test fixtures must not copy or rename a system tool to fake another program:
a fixture that copied `/bin/cat` under the name `codex` stopped running when
a system image shipped a multi-call coreutils that dispatches on its own
name. Link the test binary itself under that name and re-run it as an
ignored helper test, so the fixture depends on no system binary's name.

## Workflows

| Workflow | Trigger | What it does |
|---|---|---|
| `release.yml` (Native release) | dispatched on a `vX.Y.Z` tag by `cargo xtask release` | On Linux: verifies the draft release the release machine uploaded, writes the notes from every commit since the previous stable tag, publishes it, then dispatches the one below. About a minute. Never cancelled: it is a publication. |
| `discord-release.yml` | dispatched on the tag by Native release once published | Posts the stable release and its notes to #updates ([discord.md](discord.md)). |

Both run on `workflow_dispatch`, not on a tag push: the tag is pushed before
its draft's assets are uploaded, so a tag-triggered run would race the
upload. Events a run causes with its `GITHUB_TOKEN` (such as publishing a
release) start no workflows, but a dispatch it sends does, which is how
Native release starts the announcement.

## The release gate

`cargo xtask preflight` runs the workspace gate, the packaging helper tests
and the native suite, and stamps the commit; the pre-push hook refuses to push
an unstamped commit to `main` or a tag. `cargo xtask release` then builds the
optimized package with the identity rules below, runs the install, update,
rollback and launcher recovery exercise (`scripts/native-release-check.py`)
on it, and verifies the package with the check Native release repeats on the
draft. Nothing else builds or tests a release: no clean-image build, and no
check of the published asset after it is published.

The release build reuses the release machine's own `target/release`: only
what changed since the last release recompiles, and the version bump
recompiles only `wt-app` (below). `SOURCE_DATE_EPOCH` dates the archive
entries and is set only on the packaging step, never on the `cargo build`:
the `cc` crate reruns the ring and libsqlite3-sys build scripts when it
changes, and the value differs per commit, so with it every release rebuilt
those two and every crate above them (v0.1.80: 10 minutes of compiling after
an exact cache hit). Neither compiles `__DATE__` or `__TIME__`, so the
binaries do not depend on it.

## Versions

Only `wt-app`, the `wt` binary shim, carries the release version
(`version.workspace = true`). Every other crate, `wt-launcher` included, has
the fixed version `0.0.0` and `publish = false`. Cargo hashes a crate's version into its
identity, so when every crate inherited the workspace version, each release
bump recompiled all of them. Now a bump recompiles only the few lines of
`crates/wt-app/src/main.rs`, and everything else is reused from the previous build.
That shim is also the only crate compiled with `WT_BUILD_ID` and `WT_TARGET`
(through `crates/wt-app/build.rs`): it passes all three to `wt::main`, and
library code reads them at runtime from `wt::build_info`. Never read
`CARGO_PKG_VERSION`, `WT_BUILD_ID` or `WT_TARGET` with `env!` in a library
crate: it would make that crate, and everything above it, rebuild for every
release or commit, and `CARGO_PKG_VERSION` would read `0.0.0` there.
`cargo xtask deps-check`, part of the gate, fails on such a read and names the
line.

## Crate layering

The application is split into `wt-app-core`, `wt-ops`, `wt-sources`, `wt-host`
and `wt-cli` (see [architecture.md](architecture.md#application-layering)) so a
change recompiles only the layers it touches and those above. Measured
without incremental compilation, an edit to a CLI command rebuilt in 3.8
seconds against 21 for the single crate, and an edit in `wt-app-core`, which
everything depends on, in 15 against 20. The cost is a release binary about
27% larger, from per-crate copies of generic code.

## Local build profile

The dev profile (`Cargo.toml`) is tuned for a developer machine.
[development.md](development.md) explains the debug-info settings. Measured on
an M-series Mac in December 2026 with three build jobs beside a dozen other
builds (CPU seconds are the reliable figure; wall times varied with load):

- A cold workspace build took 3.2 minutes and 3.9 GB; the test executables
  added 7.5 minutes and 6.4 GB. Incremental state is two thirds of that.
- Incremental compilation stays on: an edit to `wt-tui` rebuilt in 16 CPU
  seconds with it and 80 without.
- `opt-level = 1` for dependencies quadrupled their compile time (458 to 1840
  unit-seconds) for tests that wait on subprocesses rather than the CPU.
- `split-debuginfo = "packed"` would restore macOS backtrace line numbers
  without `unpacked`'s object-file leak, but runs `dsymutil` on every link:
  27 CPU seconds, two minutes and 1.3 GB for one pass over the 46 test
  executables.
- Rebuilding `wt` after an edit to its shim, mostly the link with Apple's
  default linker, takes about 3 CPU seconds; there is little for `lld`, which
  needs unstable flags on macOS, to win.
- A focused `-p` build after a workspace build recompiles the dependencies
  whose features unify differently (61 seconds and 1 GB for
  `nextest run -p wt-tui --no-run`), and keeps both copies.
  `resolver.feature-unification` would remove that but is unstable;
  `cargo xtask hygiene --clean-incremental` reclaims the idle copies'
  incremental state.

## Native end-to-end checks

`scripts/native-claude-mod-smoke.py` is not part of the native suite: it
drives a real, logged-in Claude Code session (delivery, restarts onto an
update, the worker protocol, compacting before an idle close) and is run by
hand before a release that touches those paths. Its docstring lists the cases
and the flags that run one alone.

`scripts/native-check.py` runs the native suite; `WT_NATIVE_JOBS` sets how
many checks run at once. Each check owns its own temporary home, sockets and
tmux server, so checks can share a machine. The runner drops every `WT_*`
variable of its caller except `WT_BUILD_ID` and `WT_LOG`: a wt session pins
its configuration there, and a check that inherited it would run the candidate
with the developer's settings. Checks marked exclusive, the terminal UI and
session checks, run after the shared ones, two at a time
(`--exclusive-jobs`): they assert responsiveness deadlines (some as short as
0.5 seconds) that parallel load made flaky on a 3-core hosted runner. On the
12-core release Mac, two at a time passed three consecutive full runs with
each check as fast as alone. Do not lengthen those deadlines to make a check
pass in parallel; they are the regression signal. A new check that uses a
fixed path, port or global service must be made isolated or marked exclusive.

The longest shared check sets the length of the parallel phase, so a long one
is split: `native-service-check.py` runs as three `--part`s (`boards`,
`update`, `late-wake`), each on its own fixture, about 25, 37 and 38 seconds
where the whole took 98. The release exercise
(`scripts/native-release-check.py`) is not in the suite: `cargo xtask
release` runs it on the optimized build it publishes.

Boards default to the wt service, so the checks run in service mode. Both
modes run one engine and differ only in how the board attaches to it, so
only terminal liveness also runs as an `(in-process)` variant with
`--mode in-process`. Each check stops the services it started
(`scripts/native_service.py`) and asserts none is left; the runner also tags
each check's environment with `WT_NATIVE_CHECK` and fails a check that leaves
a `service run` process carrying its tag, so a leak is caught by the check
that caused it rather than by the service's own idle exit. The runner prints
each check's elapsed time. On the release Mac in December 2026 the suite took
251 seconds with 24 checks and the exclusive ones alone, and 89 with the 20
above.

The checks take wt's own words from `scripts/native_expect.py`: how a
worktree is named (`B4 slug`, its ID read from the fixture's `wt ls --json`,
never written down), clock times, toasts, confirmation titles and CLI lines.
A change of wording is one edit there. Fixture data, such as commit subjects
and titles a check types, stays in the check.

## The Pi runtime

The native Pi check installs `@earendil-works/pi-coding-agent` with `npm ci`
from `scripts/pi-runtime/`, whose lockfile pins every transitive package. A
plain `npm install` of the one pinned version resolved a dependency published
seconds before a run and failed it on its missing tarball. To move the runtime, change the version in `package.json` there and run
`npm install --package-lock-only --ignore-scripts` in that directory.
