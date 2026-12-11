# Updates, rollback, and stored data

Installed wt releases are native binaries fetched from GitHub Releases. Updates
do not pull or modify a source checkout. The installer and updater verify the
release manifest, archive checksum, build identity, and target before activation.
The stable launcher lives under `~/.local/share/wt` by default; set
`WT_INSTALL_ROOT` to select another install root. The release manifest and
supported targets are documented in [the distribution design](rust-distribution-design.md).

There is one release line: updates follow GitHub's latest release, which is
never a draft or a prerelease, so a release withdrawn by marking it a
prerelease is never offered. `wt update --check` checks metadata without
installing. `wt update --release <tag>` selects one exact release, including a
withdrawn one. `wt update log` prints local update history. The old `--head`
source-update option is rejected. The preview channel is retired:
`--channel preview` is refused with a one-line message, and an install that
had selected it follows the latest release on its next check.

An update takes effect for new processes only, with two exceptions: the wt
service restarts in place onto the new build (below), and a board on an
install relaunches onto it. A board from before the service (0.1.x) does
neither: quit it after updating to 0.2.0 or later, or its in-process engine
keeps running beside the service and both run the automations (the service
raises one attention warning naming its pid when it sees that engine write
the automation queue report). Agent sessions wt started before the update
keep their build: wt puts the running version's own `bin` directory
(`~/.local/share/wt/versions/<version>/bin`) first on each session's `PATH`, so
the session's agents and the commands they run keep using the wt build that
started them. A long-lived session, such as the manager, keeps calling that
older wt until it is restarted. To reach the new version from such a session,
call the stable launcher by its path (`~/.local/bin/wt`).

A pinned wt that is no longer the installed build says so on stderr, naming
the installed release and the launcher path, at most once an hour per tmux
pane. The board, wt's hidden worker commands and `--json` invocations stay
silent, so no machine-read output gains a line. Only builds that carry the
notice print it: a session started by v0.1.69 or older stays quiet.

`wt install` installs a verified release and can create the `~/.local/bin/wt`
launcher link. `scripts/install.sh` is the bootstrap installer for machines
without an existing wt executable. `wt rollback [<release-or-sha>]` activates a
previously installed version; it does not replay user arguments or infer
success from an ordinary command exit code. Afterwards it moves what runs on
to the build it activated. When that build has the wt service, it runs that
build's `wt service reconcile`, as after an install (below). When it
predates the service (it refuses `wt service --help` as an unknown
command), it removes every login unit that runs this install's launcher
(unloading it first) and stops every service running from this install,
printing a line for each, since that build could neither run nor restart
them; quit open boards and start wt again, and they run the engine
in-process as before. When it cannot tell (the probe timed out or failed
otherwise), it changes nothing and says to run those commands yourself.

## Installation and boot state

Each verified build is stored in an immutable version directory. Install state
is a bounded JSON file under the install root and records the
current and last-good build identities, pending boot attempt, declined build,
daily check time, and a bounded operation history. A build identity includes
release tag, full build ID, and target architecture.

The launcher performs a config-free boot probe before dispatching user
arguments. It checks the candidate's compiled build and target. A new version
is pending until the application confirms startup using the same unique attempt
token. A process whose token is not the pending attempt, such as a worker
started by a tmux server that inherited an earlier launch's token, confirms
nothing, changes no state and runs normally. If the pending binary fails
before confirmation, the launcher selects the prior fallback on the next
launch. Once an ordinary command has started,
its exit status does not trigger rollback or argument replay. Explicit early
startup failure can restore the fallback immediately. On Unix the launcher
dispatches with `exec`, so the application keeps the launcher's PID and
receives signals sent to it (launchd's SIGTERM, terminal hangups) directly.

Update-state transitions use an OS file lock and atomic state-file replacement.
Every launcher start holds that lock for one read, so a transition waits up to
3 seconds for it rather than failing as busy; a second installer is refused by
the separate install lock.
Downloads and archive validation happen before activation. Extraction rejects
path traversal, links, unexpected files, and mismatched size or digest. The
candidate is placed in its immutable directory before state points at it, so a
crash may leave an unused version directory but cannot select incomplete files.

The native release and remote provisioning tests strip copies of debug binaries
before packaging or transferring them.
On macOS, it removes debug and local symbols so the fixture stays below the
128 MiB limit for each binary. The original build files keep their symbols.

After `wt update` or the startup offer installs a build, wt runs that build's
hidden `wt service reconcile` (90-second timeout). It runs the build directly,
not through the launcher, so the command itself does not confirm the
build's pending boot. A service it restarts does exec the launcher, and
that start confirms the boot: a service that starts on the new build counts
as a successful boot of it, and a build that cannot start fails the
launcher's boot probe and rolls back. The new build decides, because it
reads a service of any build over the control channel.
For each wt service of this user that runs from this install on another
build, it restarts the service in place: the service drains accepted work,
says goodbye to its boards, and execs the stable launcher, which runs the
new build in the same process. It prints one line per service it moved and
nothing when every service is current or none runs; a service on its way out
is left to start on the new build next time, and a development or another
install's service is named and left alone. It also retires the legacy GitHub
events launch agent when the repository's service is enabled, and moves it
onto the new build when the service is disabled
([github-events.md](github-events.md#moving-off-the-launch-agent)).
Builds before the service call `wt events reconcile` after an install, which
does the same, but only on macOS and only while the legacy
`com.wt.events.plist` launch agent is installed. Once a newer build has
retired that agent, `wt update` run from a session pinned to a pre-service
build moves no services: run `wt service restart` in each repository, or
update from a newer wt. A failure or timeout only warns and suggests `wt service
restart`; the update stays installed.

A board on an install whose service now runs the installed build (or that
finds one when it reconnects) relaunches itself: it restores the terminal
and execs the stable launcher with its original arguments, and the new board
selects the row that was selected once it is visible. It waits while any
layer is open (a menu, help, a prompt, a mouse selection) and while a session
holds the terminal, and relaunches when they close. If the exec fails, the
board comes back and says to quit and start wt again. A development binary
never relaunches.

The startup offer checks at most once per day. `[update] startup_check = false`
or `WT_UPDATE=off` disables it. A declined build remains suppressed until a
newer build appears; explicitly running `wt update` is the reapply path.

wt's engine (the wt service, or a board running it in-process) also checks
quietly, a minute after it starts and then every six hours, and boards show a dim `↑ v0.1.40 available` at the right of the
title bar when a newer release exists, or `↑ restart for v0.1.40` when it is
already installed but this process still runs the older build. This check only
reads install state: it does not stamp the daily check, download anything, or
honor a declined build, and a failed check shows nothing. `WT_UPDATE=off` and
remote workers (`[instance] role = "worker"`) disable it; a source build run
outside a native install shows nothing.

## The wt service at login

`keep_running` keeps a service a board spawned up after its boards quit,
but that service ends at logout, reboot or a crash and comes back only when
a board starts, carrying the environment of whichever terminal spawned it.
`wt service install` adds a launchd agent (macOS) or systemd user unit
(Linux) that starts the service at login with no board, so watches, wakes,
automations and the GitHub events listener run after a reboot; restarts it
after a crash (not after a clean stop); gives it the login shell's environment; and runs the
install's stable launcher, so updates move it as they move a spawned
service (`wt service reconcile` restarts it in place, in the manager's
process). See [cli.md](cli.md#login-unit) for the unit and its rules.

On macOS a service launchd starts is its own responsible process to the
privacy controls (TCC): access to protected folders (Desktop, Documents,
Downloads, iCloud Drive, removable volumes) and Automation (such as the
AppleScript dev cleanup sends to a browser) is asked for and granted to the
wt binary, not to the terminal. Releases are ad-hoc signed by the linker
(`codesign -dv` shows `flags=0x20002(adhoc,linker-signed)`, no Team ID,
and an identifier with a per-build hash); a release is neither signed
with a certificate nor notarized. macOS identifies such code by its
hash, so a grant does not survive an update, and a prompt from a process
with no window may never be seen. Keep repositories a managed service
serves outside protected folders, or leave the service spawned by boards.
Agent sessions are not affected when a board started wt's tmux server
(boards of a managed service do so when none runs): they take the
terminal's context.

## Contributor validation and release gate

The complete native end-to-end suite has one entry point shared with the Linux
CI job and `cargo xtask preflight`: `python3 scripts/native-check.py`. It runs installation,
release recovery, terminal liveness, optimistic creation and navigation,
overlapping removal menus and quit, session handoff, lifecycle, cleanup,
resource ownership, dev servers, actions, remote workers, host reconnect,
commands and stages, plus the macOS events-service check on macOS. Child output
streams directly to the terminal; a failing check stops the suite with its exit
status and name. The runner prints the retained diagnostics directory.
`--jobs N` (or `WT_NATIVE_JOBS`) runs N checks at once: each check owns its
temp home, sockets and tmux server. Each check's output is then printed whole
when it finishes, every failure is reported, and checks that measure CPU and
memory limits or terminal responsiveness run last, one at a time (see
[ci.md](ci.md#native-end-to-end-checks)). CI runs one check per runner core.

Install the pinned Rust toolchain, Python 3, tmux, SSH tools and lsof first
(Linux CI also installs openssh-server). From the repository root, set
`WT_BUILD_ID` to the full candidate commit SHA (inside a shell that wt
launched, also unset `WT_LAUNCHED_BUILD_ID`: a `WT_BUILD_ID` equal to it is
read as inherited from the running wt, and the build is stamped as a dev
build with a Cargo warning), then run:

```sh
cargo build --workspace --bins --examples --locked
python3 scripts/native-check.py --binary target/debug/wt --output /tmp/wt-native-validation
```

On Linux, the runner includes `scripts/native-workload-check.py`. CI starts
the systemd user manager before the suite. It checks a configured dev launch, child cgroup membership,
CPU throttling, hard memory-limit termination, signal propagation, and refusal
to start without resource tools. Its fixture uses a private repository, home,
tmux server and resource group.

The runner requires `WT_BUILD_ID` and existing `wt` and `wt-launcher` binaries.
It probes the candidate and refuses a build identity that differs from
`WT_BUILD_ID`, so an older local binary cannot silently pass as the candidate.
`--build` performs the same prerequisite Cargo build when needed; CI keeps its
separate cached build step. The existing bootstrap fixture also builds its
launcher. Unit tests and lint are separate gates: run the workspace nextest and
doc tests, formatting, Clippy and dependency checks as defined in Rust CI.
Running only those gates does not verify native end-to-end behavior.

## Releasing

wt publishes builds for Apple silicon macOS (`aarch64-apple-darwin`) only.
Linux is built and tested in CI on every `main` commit but not released;
on Linux or an Intel Mac, build from source (`cargo build --release --locked
-p wt-app -p wt-launcher`) or ask for release builds in an issue. The one list
of published targets is `RELEASE_TARGETS` in `scripts/package-native.py`:
a release's manifest must hold exactly those, and the installer and the
updater read the set from the manifest, so a client on any other target is
told what is published, how to build from source and where to ask, instead of
failing on a missing download.

A release is cut on an Apple silicon Mac from a clean, up-to-date `main`:

1. `cargo xtask preflight` (about 6 minutes) stamps HEAD.
2. `cargo xtask release X.Y.Z --subject "<what it is about>" --dry-run`
   (optional) runs everything below up to the push and puts the version back.
3. `cargo xtask release X.Y.Z --subject "<what it is about>"`. It refuses,
   naming each reason, unless this Mac builds every release target, the
   checkout is on `main` with no uncommitted changes and contains
   `origin/main`, HEAD carries a preflight stamp, the version is newer than
   the current one, the tag exists neither here nor on origin, GitHub has no
   release of it, and `gh` can write to the repository. Then, one line per
   step: it bumps `wt-app`'s version (`Cargo.toml`, `Cargo.lock`), commits
   `Release vX.Y.Z: <subject>` without moving `main` yet and checks that the
   commit inherits HEAD's stamp; builds `wt-app` and `wt-launcher` optimized
   with `WT_BUILD_ID` set to that commit; packages them with
   `SOURCE_DATE_EPOCH` set to its commit time, probing the binary's identity;
   writes the manifest and checksums and verifies them as GitHub will; runs
   `scripts/native-release-check.py` (install, update, rollback and launcher
   recovery through a loopback release API, in a temporary home); then tags,
   pushes `main` and the annotated tag in one atomic push (the pre-push hook
   accepts it through the inherited stamp), fast-forwards local `main`,
   uploads a draft release with the assets and dispatches the Native release
   workflow on the tag. About two minutes after a preflight when little has
   changed since the last release; the optimized link is most of it.
4. Native release, on a Linux runner, downloads the draft, verifies it with
   `package-native.py verify` (exactly the release targets, sizes and
   checksums matching the manifest, `SHA256SUMS` and `install.sh` matching
   the tag's, each archive holding exactly the three files with the right
   build info, each binary of the target's executable format and carrying the
   tag's commit and target; it cannot run them, so it does not prove they
   start), writes the notes from every commit since the previous stable tag
   ([discord.md](discord.md)), publishes the draft as an immutable release and
   dispatches the Discord post and Release check.
5. Release check installs the published release on a clean hosted Mac with
   its own installer and repeats the recovery exercise on the published
   binaries. Nothing waits on it. If the checksums, the installed build's
   identity or the exercise fail, it marks the release a prerelease and makes
   the previous stable release latest again, so `wt update` and the
   installer stop offering it; GitHub reports the failed run. An installer
   that could not reach GitHub fails the run and withdraws nothing. To put a
   wrongly withdrawn release back: `gh release edit <tag> --prerelease=false
   --latest`.

A failure before the push leaves nothing behind: the version files are put
back and the release commit is never on a branch. A failed push deletes the
local tag. Once the tag is pushed it is never deleted or moved; a failure
after that names the step and prints the commands that finish the release
(the assets stay in `target/wt-release/vX.Y.Z`). If Native release fails,
fix what it names and re-run it (`gh workflow run release.yml --ref
vX.Y.Z`); a fault in the release commit itself is fixed forward on `main`
with the next version, since a published tag is immutable.

## Durable application data

Application state and release state are separate:

- **Repository state** lives in SQLite (`~/.local/state/wt/wt.sqlite` when the
  repository has its own `.wt.toml`; otherwise it is under that process's cache
  root). Rows are scoped by a repository-derived ID. It holds user-authored
  worktree status, sections, issue overrides, fork bases, removed
  history, and related state. `wt-store` maintains SQL schema migrations and a
  separate forward-only versioned payload migration. Unknown payload fields
  are retained. See [configuration](configuration.md#repository-identity-is-a-property-of-the-repository-not-of-your-shell).
- **Update state** is under the install root and is shared by the launcher and
  installed executable. It records build transitions, not repository data.
- **Derived caches** under the repository cache root include event snapshots,
  remote presentation snapshots, and rebuildable runtime data. `Ctrl+R` clears
  the picker cache before requesting live source reads; it does not clear SQLite or accepted action and
  automation history.
- **User configuration** is hand-written TOML. wt reads and validates one
  merged configuration at process startup and never rewrites it. Configuration
  changes take effect in a new process.

Do not roll back across a release that changed durable data and assume an older
binary will merge writes made after the rollback. Older binaries may not know
about newer fields or migrations. Keep migration backups and restart long-lived
wt processes when changing versions that alter storage contracts.

## Leftovers and the daily maintenance pass

wt writes files that outlive what they were for, and one pass removes them. wt's
engine (the wt service, or a board with the service off) runs it five minutes
after it starts and then at most once a day for each repository, whichever
process gets there first
(`<cache root>/maintenance.json` records when, and a pass holds the
`__maintenance__` lock so two never run together). `wt doctor` counts what
`wt doctor --prune` would remove, and `wt doctor --prune` runs the pass now:
it takes the same lock (a pass already running makes it say so and do
nothing) and counts as the day's pass. Each pass writes one `maintenance pass
removed leftovers` line to the app log with the counts, the version
directories, slug records and Claude session lists it removed, the checks it re-dated, and the
classes it could not judge.

[`[maintenance]`](configuration.md#maintenance) switches the daily pass off
(`enabled = false`) and decides whether it may touch the repository state
(`state_records`, on by default: with it off, neither the slug records nor
the one-time check re-dating below is written). `wt doctor --prune` ignores
both: a person asked.

Every rule needs proof that nothing owns the file. A worktree is alive when
`git worktree list` names its directory, wherever it is, or the inventory
holds it. When the worktree list, the tmux sessions or the process list
cannot be read, the classes that depend on it are skipped, never guessed, and
`wt doctor` counts only what a pass would in fact remove.

| What | Removed when |
|---|---|
| Installed versions (`<install root>/versions/<key>`) | not the current or last-good build, not part of a pending boot, not named by any running process (its executable or its environment) or by the environment of any session on wt's tmux server (a session stays pinned through its `PATH` to the build that started it, even while nothing runs in it), and not one of the three most recently installed of the rest. If `ps`, the session list or any session's environment cannot be read, no version is removed that pass. Done under the install state's lock; a busy lock removes nothing. `wt rollback` reaches only versions still installed |
| Action runs (`<log dir>/actions/<run id>`) | finished, started over 30 days ago, not among the newest 500 runs, and no worker can be alive: the action worker lock of the run's worktree (`action-worker-<hash>`) is free. A run whose `meta.json` names no worktree is kept |
| Dev-server files (`<cache root>/dev/<slug>.state`, `.state.attempts`, `.crash.log`) | the slug has no worktree and the file is 7 days old |
| Inspector sockets, the owner pid files beside them, and session logs (`<cache root>/insp/<session>.sock`, `.sock.pid`, `sessions/<session>.err`) | no tmux session has that name, no worktree's slug starts it, and the file is 7 days old |
| Claude inboxes (`<cache root>/inbox/<session>/`, the folder wt's Claude Code mod reads messages from) | the same rule as an inspector socket, and nothing in the folder or directly in it (`ready`, `new`, `cur`, `tmp`) has changed for 7 days. An ended session of a live worktree keeps its inbox for its next start |
| A worktree's list of named Claude sessions (its entry in `<cache root>/claude-sessions.json`) | the slug has no worktree, no removal record names it (a restore of the branch brings the worktree back with its sessions), none of its sessions has a tmux session, and none of their inboxes changed in 7 days. Removed under the file's lock; other entries stay |
| Removed checkouts (`.wt-removing-*` in the worktree root) | a removal moved the checkout aside and its worker died before deleting it. The pass does not delete these itself: when any remains, it starts a detached `wt _delete-removed-checkouts` worker after releasing the maintenance lock. The worker skips a directory whose removal worker is alive (that worker holds a lock on it), deletes at most two at a time machine-wide at low priority, and logs what it deleted under `wt::maintenance`. Under the same `[maintenance] enabled` switch; not in the pass's or `wt doctor`'s counts |
| Slug records in the repository state | daily, and by `wt doctor --prune`; with `state_records = false` only by `wt doctor --prune`; see below |

A repository without its own `.wt.toml` shares its cache root, tmux socket
and lock directory with every other such repository. There the dev-server
files, inspector sockets, session logs, Claude inboxes and session lists are
never removed, because they are
named by slug or session alone and another repository's would look ownerless;
`wt doctor` says so. Installed versions and finished action runs are still
pruned: neither rule asks whose they are. Each repository then has its own
stamp (`maintenance.<repo id>.json`) and lock, so every one gets its daily
pass.

Lock files are never removed. A lock is its file's inode, a locker keeps the
file after release and does not look at it again once open, so unlinking one
could let two processes hold "the same" lock. They are empty files. Action
runs share fixed lock names (one worker lock per worktree, 64 state locks),
so runs add no files.

A worktree's record in the repository state outlives the worktree on purpose:
restoring its branch reads the recorded fork base, and a pause is remembered
on it. A record is dropped only when all of these hold: the slug has no
worktree in a list read immediately before the write, is not reserved
(`manager`, `wt`, `dotfiles`, and `main` from the removed slot) and is not a remote row's; no removal
record names it (so not while the Landed block, cleanup or a restore can
still read it); its status carries no check, gate or verification, no due
step names it, and no watch is on it or was set by it; its automations are
not paused; no live worktree's fork base names its branch; it has a
`createdAt` (a record being created does not yet); and the newest time
anywhere in it is over 30 days old. The decision is made on the state as it
is inside the write transaction. A record that still carries an old check
keeps the record forever: nothing proves that check moot.

The first pass that may write the state also corrects one thing, once (the state records that it
ran). A production check that was already due when wt began recording when
checks come due (v0.1.77) was dated with the time that build first started,
so its "due for" read short. Such a check (it has no `sinceMs`) is moved
back to the last time its history shows the work in production at or after
the check was last owed. Where history cannot say, the check is left as it
is: a check closed and owed again, one owed only after the work had shipped,
one no status event names, and every staging check, which with a deploy probe
came due at a deploy that history does not record. The log line and
`wt doctor --prune` name each check moved.

Every pass checkpoints the state database. Each writable connection sets
`journal_size_limit` to 1 MiB, so the write-ahead log is cut back once a
checkpoint has emptied it instead of keeping the size of its largest burst,
and the process that runs the engine checkpoints once more as it exits.

Never removed, and sized once by `wt doctor`: the dated `wt-YYYY-MM-DD.log`
files and `state.json.bak*` / `archive.json.bak*` backups from before the
native rewrite, and the migration archive under `<install root>/migrations`.

## Remote workers

The controller and worker speak a versioned native protocol. A controller
provisions the matching native runtime before sending commands. Same-platform
workers can receive the verified running binary; cross-platform workers require
an exact published release for the controller's build ID and the worker's
target. Releases publish Apple silicon macOS only, so a macOS controller cannot
provision a Linux worker (it says so, naming the published targets); a Linux
controller built from source provisions Linux workers with its own binary. The controller stores the worker executable under a content-addressed
path and validates its SHA-256, boot-probe identity, and worker handshake before
using it. Remote commands do not update, replace, or require a source checkout
on the worker.

See [configuration.md](configuration.md#remotes--optional-ssh-worktree-hosts)
for worker setup and [backends.md](backends.md) for worktree storage behavior.

A custom local build can lack a matching binary for a remote platform. If
release lookup returns GitHub 404, or the release has no required artifact,
remote session entry stops as soon as that failure is known. The board shows
“Cannot open remote session” with Dismiss (Enter or Esc) and Copy details (`c`).
The details include the local build and platform, remote platform, release,
and GitHub error. Install a published release or supply a matching worker build.
Network errors, invalid checksums, and build mismatches remain distinct errors.
