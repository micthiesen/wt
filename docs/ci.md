# CI, build caching and releases

How wt's GitHub Actions and its release are arranged to stay fast, and the
invariants that keep them fast. Most of these were learned by measuring a
regression; each one names what breaks if it is undone. Change a workflow and
this file together.

Releases are built on the release machine, an Apple silicon Mac, by
`cargo xtask release`; GitHub only checks, publishes and announces them
([updates.md](updates.md#releasing)). Before, every release waited on hosted
macOS runners, which queue for 5 to 25 minutes per job: v0.2.18 took 47
minutes from push to published (main's checks 11, the release cache build on
`main` 19, which a tag had to wait for, and the tag run 27, of which 25 were
one macOS package job waiting for a runner and 54 seconds running it). Linux
hosted runners arrive in seconds, so CI now runs only on them.

The repository is public, so GitHub-hosted runners are free. Linux runners
(`ubuntu-latest`) have 4 cores; the one macOS job left, the post-release
check, runs on `macos-15` (3 cores).

Test fixtures must not copy or rename a system tool to fake another program.
When `ubuntu-latest` moved to 26.04 (2026-11), thirteen Codex messaging tests
failed with "slot did not start": their fixture copied `/bin/cat` under the
name `codex`, and it did not run there (most likely a multi-call coreutils that
dispatches on its own name). The fixture now links the test binary itself under
that name and re-runs it as an ignored helper test, so it depends on no system
binary's name. `rust-ci.yml` was pinned to `ubuntu-24.04` in between; if a
runner image breaks tests again, pin `test` and `native` but leave
`lint` on `ubuntu-latest`, because its cache key does not include the runner
label and a pin would restore artifacts built on the newer image.

## Workflows

| Workflow | Trigger | What it does |
|---|---|---|
| `rust-ci.yml` (Rust CI) | push to `main`, pull requests, manual dispatch | `lint`, `test` and `native` on Linux, then `prune` on `main`. Linux is built and tested here on every `main` commit but not released, and no release waits on it. |
| `release.yml` (Native release) | dispatched on a `vX.Y.Z` tag by `cargo xtask release` | On Linux: verifies the draft release the release machine uploaded, writes the notes from every commit since the previous stable tag, publishes it, then dispatches the two below. About a minute. |
| `discord-release.yml` | dispatched on the tag by Native release once published | Posts the stable release and its notes to #updates ([discord.md](discord.md)). |
| `release-check.yml` (Release check) | dispatched on the tag by Native release once published | On a clean hosted Mac: installs the published release from GitHub with its own installer and runs the install, update, rollback and launcher recovery exercise on the published binaries. When the checksums, the installed build's identity or the exercise fail, it marks the release a prerelease and makes the previous stable release latest again; an installer that could not reach GitHub fails the run without withdrawing anything. It passes `WT_UPDATE_GITHUB_TOKEN`, because hosted runners share addresses whose unauthenticated API allowance is usually spent (v0.2.20 was withdrawn over such a 403). Nothing waits on it. |
| `ci-rerun.yml` | completion of Release check | Reruns an attempt whose only failures are jobs no runner picked up (see [Runners that never arrive](#runners-that-never-arrive)). CI failures are not posted to Discord. |

The release workflows run on `workflow_dispatch`, not on a tag push: the tag
is pushed before its draft's assets are uploaded, so a tag-triggered run would
race the upload. Events a run causes with its `GITHUB_TOKEN` (such as publishing a release)
start no workflows, but a dispatch it sends does, which is how Native release
starts the announcement and the check.

## The local release and what it replaced

`cargo xtask preflight` is the release gate: it runs on the release machine
everything CI ran on macOS (the gate, the packaging tests, the native suite)
and stamps the commit, and the pre-push hook refuses to push an unstamped
commit to `main` or a tag. `cargo xtask release` then builds the optimized
package with the identity rules below, runs the same install, update,
rollback and launcher recovery exercise the macOS package job ran, and
verifies the package with the check Native release repeats on the draft.

What no longer runs before a release is published, compared with the hosted
flow: a build and test on a clean macOS image (the release machine's
toolchain, Homebrew tmux and environment stand in for it; Release check
installs the published asset on a clean Mac afterwards, and withdraws it from
stable when that fails); the Pi integration check on macOS (preflight skips
it without the pinned runtime; Linux CI still runs it); and any Linux build of
the release commit before it is tagged (Linux CI runs on the pushed `main`).

## Caching

Every Rust job restores and saves its build through
`.github/actions/cargo-cache` (`actions/cache` restore and save), caching the
Cargo registry and the whole `target/` directory under a build-flavor name.
Together these rules let a job restore `main`'s compiled output and recompile
only what changed:

1. **Only `main` saves caches.** GitHub scopes a cache to the ref that saved
   it: a branch run can restore caches saved by its own ref or by the default
   branch, nothing else. A save from a pull request or a feature branch can
   never be reused, and before this rule such saves filled most of the 10 GB
   repository quota with duplicate keys.
2. **Every commit has its own key, and restores fall back to the newest.** The
   key is `cargo-<name>-<os>-<arch>-<toolchain hash>-<sha>`; a restore takes
   the exact commit when it exists, else the newest entry with the same prefix.
   This replaced `Swatinem/rust-cache`, which could not express it: it
   normalizes workspace crate versions to `0.0.0` before hashing the
   manifests, skips saving on an exact hit, and puts any added key material in
   its fallback prefix too. Its `main` caches froze at their first commit: from
   v0.1.46 to v0.1.50 every release restored v0.1.46's build and recompiled
   every workspace crate changed since, about 8.5 minutes on macOS.
3. **Files are dated by their last commit** (`scripts/restore-mtimes.py` after
   a `fetch-depth: 0` checkout). Cargo treats a workspace crate as stale when a
   source file is newer than its cached output, and a checkout stamps every
   file with the current time. Without this step every cached workspace crate
   rebuilds. The script fails rather than guess when history is shallow.
4. **`test` and `native` share one debug cache** (`debug-ubuntu-latest`), and
   only `test` saves it. Both build with the dev profile and the same feature
   set (examples and tests both enable the dev-only `testing` features), so
   their dependency output is identical; two keys only doubled the cache size.
   `test` builds the test executables and `native`'s binaries and examples,
   then saves before running the tests. When both saved, `native` always won
   (its build ends minutes earlier) and `test` found the key taken, so the
   cache never held a test executable and every test job recompiled all of
   them: 2.5 minutes on macOS and 1 on Linux even on an exact hit.
5. **Superseded entries are pruned.** `rust-ci.yml`'s `prune` job keeps only
   the newest `main` entry of each cache it saves, so per-commit keys stay
   within the quota, and deletes every Cargo cache no job saves any more.

The release build reuses the release machine's own `target/release` the
same way: only what changed since the last release recompiles, and the
version bump recompiles only `wt-app` (below). `SOURCE_DATE_EPOCH` dates the
archive entries and is set only on the packaging step, never on the `cargo
build`: the `cc` crate reruns the ring and libsqlite3-sys build scripts when
it changes, and the value differs per commit, so with it every release rebuilt
those two and every crate above them (v0.1.80: 10 minutes of compiling on
macOS after an exact cache hit). Neither compiles `__DATE__` or `__TIME__`, so
the binaries do not depend on it.

## Versions

Only `wt-app`, the `wt` binary shim, carries the release version
(`version.workspace = true`). Every other crate, `wt-launcher` included, has
the fixed version `0.0.0` and `publish = false`. Cargo hashes a crate's version into its
identity, so when every crate inherited the workspace version, each release
bump recompiled all of them. Now a bump recompiles only the few lines of
`crates/wt-app/src/main.rs`, and everything else comes from `main`'s cache.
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
change recompiles only the layers it touches and those above. With caching, a
pull request that edits a CLI command restores every other crate from `main`.
Measured without incremental compilation (as CI builds), an edit to a CLI
command rebuilt in 3.8 seconds against 21 for the single crate, and an edit in
`wt-app-core`, which everything depends on, in 15 against 20. The cost is a
release binary about 27% larger, from per-crate copies of generic code.

## Local build profile

The dev profile (`Cargo.toml`) is tuned for a developer machine; CI builds it
with `CARGO_INCREMENTAL=0`, so none of this changes a CI cache key.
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

`scripts/native-claude-mod-smoke.py` is not part of CI or the native suite:
it drives a real, logged-in Claude Code session (delivery, restarts onto an
update, the worker protocol, compacting before an idle close) and is run by
hand before a release that touches those paths. Its docstring lists the cases
and the flags that run one alone.

`scripts/native-check.py` runs the native suite. CI sets `WT_NATIVE_JOBS` to
one check per runner core. Each check owns its own temporary home, sockets and
tmux server, so checks can share a machine. The runner drops every `WT_*`
variable of its caller except `WT_BUILD_ID` and `WT_LOG`: a wt session pins
its configuration there, and a check that inherited it would run the candidate
with the developer's settings. Checks marked exclusive run after
the shared ones, one at a time: the Linux workload check, which measures CPU and
memory limits, and the terminal UI and session checks, which assert
responsiveness deadlines (some as short as 0.5 seconds) that parallel load made
flaky on the 3-core macOS runner. Do not lengthen those deadlines to make a
check pass in parallel; they are the regression signal. A new check that uses a
fixed path, port or global service must be made isolated or marked exclusive.

Boards default to the wt service, so the checks run in service mode. A check
whose subject differs between modes (terminal liveness, session handoff,
creation and navigation, removal menus and quit, remote host reconnect) also
runs as a `(in-process)` variant with `--mode in-process`, with the same
exclusivity as its service twin. Each check stops the services it started
(`scripts/native_service.py`) and asserts none is left; the runner also tags
each check's environment with `WT_NATIVE_CHECK` and fails a check that leaves
a `service run` process carrying its tag, so a leak is caught by the check
that caused it rather than by the service's own idle exit. The runner prints
each check's elapsed time.

The checks take wt's own words from `scripts/native_expect.py`: how a
worktree is named (`B4 slug`, its ID read from the fixture's `wt ls --json`,
never written down), clock times, toasts, confirmation titles and CLI lines.
A change of wording is one edit there. Fixture data, such as commit subjects
and titles a check types, stays in the check.

## The Pi runtime

The native Pi check installs `@earendil-works/pi-coding-agent` with `npm ci`
from `scripts/pi-runtime/`, whose lockfile pins every transitive package. A
plain `npm install` of the one pinned version resolved a dependency published
seconds before the job and failed a release build on its missing tarball. To
move the runtime, change the version in `package.json` there and run
`npm install --package-lock-only --ignore-scripts` in that directory.

## Runners that never arrive

GitHub cancels a job its hosted runners do not pick up within about 15
minutes ("The job was not acquired by Runner of type hosted even after
multiple attempts"), with no runner and no steps. macOS arm64 capacity does
this often: from 2026-11-09 to 2026-12-09, 45 attempts of the release
workflows failed only this way, and one `main` run took five attempts. That
is why nothing on the release path runs on macOS any more. The one macOS job
left, Release check, can still be stranded: `ci-rerun.yml` reruns such an
attempt (`.github/scripts/ci-rerun.py`) when every job that did not pass or
skip was cancelled without a runner, up to the fifth attempt. A job that ran
and failed, or was cancelled while running (a timeout), stops it: that is for
a person to read. A stranded check never withdraws a release, because the
step that does runs only after a check step failed.

## Concurrency

`rust-ci.yml` cancels a superseded run on the same branch. Native release is
never cancelled: it is a publication.

## Measured baseline

Release v0.1.34, before the release cache: macOS package 8.6 minutes (7 of
them compiling `wt-app`), macOS native checks 5.9, macOS unit tests 4.1, three
full runs per release (verification branch, `main` and tag). Release v0.2.18,
the last hosted one: 47 minutes from push to published, almost all of it
waiting for macOS runners.
