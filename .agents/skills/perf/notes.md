# Performance notes

### Desktop freeze through a wave of creations: a directory clone holds the rename lock (2026-12-14)

Report: creating about 30 worktrees in a row made the whole desktop crawl for
15 minutes (the Dock took 10 s to show, typed keys did not appear). Memory was
fine (32 GB, 68% free), load about 13 on 12 cores, `mds` 1%, `fseventsd` 15%,
`kernel_task` 30%. The app log showed the creations running one after another,
27 to 34 s each, 23 to 29 s of it in `dependency-seed`; inside one seed window
a `git branch` (26.0 s), three `git status` (6.9 s each) and a tracker script
(9.1 s), started at different times, all ended in the same 30 ms, as the seed
did. Under `wt::process` these are `slow subprocess` lines.

Cause: `seed_from_main_clone` cloned the main clone's `node_modules/.pnpm`
(1,000,000 entries, 4.9 GB) with one `clonefile` call, and APFS holds the
volume's rename lock for the whole of a directory clone. A probe beside a
25.5 s clone (`mkdir`, `fsync`, `F_FULLFSYNC`, a SQLite commit, `stat`,
`readdir`, spawning `true` and `git status`) saw nothing slower than 34 ms
except `rename`, which waited 25,546 ms: the one rename in flight sat out the
clone. Every atomic save (preferences, editors, Git's index and refs, wt's own
JSON) is a rename, so each application stopped at its next save. Deleting the
same tree (`rm -rf`, 44 s) held no rename longer than 36 ms. Rift had the same
call over the whole repository (43 s, the October entry below), so the freeze
is older than the seed.

Fix: the seed clones in parts of at most 500 entries (`CLONE_ENTRIES` in
`crates/wt-lifecycle/src/seed.rs`). On the same tree the longest rename wait
beside a seed fell from 25,546 ms to 73 ms (p99 28 ms) and the seed took 31 s
instead of 25 to 28 s. Per-package clones were not enough: the largest package
is 140,000 entries and held renames 3.5 s. A main clone on pnpm's global
virtual store is not seeded at all.

Confirmed on the real machine with v0.2.51: a creation's seed ran 36 s and no
rename beside it waited over 53 ms. `wt new -m` (queued, not started) now
leaves its install to the background as `--start` does, so a wave returns at
about 3 s a worktree (origin probe 1.3 s, checkout 1.4 s) and its installs
follow, three at a time.

The cost that remains is the entries themselves, about 40,000 a second in the
kernel whatever makes them. The repository removes it: with
`virtualStoreType: global` (pnpm 11.25+; before it `enableGlobalVirtualStore`,
which pnpm 13 drops) a checkout's `node_modules` is 2,116 links (1.8 MB)
and a warm install into an empty checkout took 0.8 to 1.1 s on pnpm 12.29.0
and 2.4 to 3.0 s on 11.29.1, with no rename over 7 ms. pnpm 10.34.5 and
10.34.10 have the setting but import every package again for each checkout
(70 to 84 s), so it needs pnpm 11 or later.

Fast checks next time: `jq -c 'select(.fields.message == "slow subprocess")'`
on the app log, looking for unrelated commands that end together; and
`WT_SEED_COST_MAIN=<main clone> cargo test -p wt-lifecycle --release seed_cost
-- --ignored --nocapture`, which prints the seed's duration and the rename
waits beside it. A probe that only stats, creates and syncs files will not see
this stall: it has to rename.

### What the wt service costs when nobody is looking (2026-12-08)

Sealed fixtures (42 worktrees with 1,000 tracked files each, 10 tmux
sessions, 400 saved action runs, automations on, GitHub off), release builds
of v0.2.1 (`b5960249`), CPU of the service process from `ps`; git
children counted separately through a `/usr/bin/time` shim. No board: 1.5
to 2.7 s of CPU per minute (2.5 to 4.5% of a core, the spread is machine
load from parallel builds); one idle board attached: 1.8 to 2.6 s. The board
adds little: the engine does the same work either way. Git children: about
54 `git` runs a minute either way, 49 of them `status` from the rolling
backstop (every row once a minute), 0.3 to 0.5 s CPU; 28 `tmux` calls a
minute.

`sample` (30 s, no board) attributed the busy samples: the scanner thread
`wt-fs-scan` 48% (the 1 s walk 22%, the 125 ms hot-file tick 26%), the
`notify` poll threads 24% (almost all the action-run watcher, which polls
each of the up to 120 run directories the pane holds once a second, finished
or not), workers 22% (`changed_paths` diffing two walk samples 9%, git
status reads, automation passes, tmux listings), the 75 ms state-database
tick 3%. The hot tick spent more on copying the plan and looking each file up
by path in a `BTreeMap` (`compare_components`) than on its 2,700 `lstat`s a
second, and `changed_paths` built a set of every path twice a second.

Fix, same timing and output: the plan's hot files are shared, not copied;
the tick compares in place against a vector aligned with the plan, rebuilt
only when the plan changes; the walk roots are copied only when a walk is
due; `changed_paths` is one merge pass over the two sorted samples; walked
children check only their own name for generated trees. Paired runs, both
fixtures at once with the builds swapped between runs: no board 2.70 to 2.01
and 1.52 to 1.15 s/min, board attached 2.57 to 2.01 and 2.25 to 1.74 s/min,
about 25% less in both states. `changed_paths` fell from 91 to 5 samples and
the hot tick from 289 to 178.

What is left, and what cutting it would cost: the hot tick and the 75 ms
state tick are what make a commit or a status reach automations within
125 ms or 75 ms; with no board the 1 s walk would still find both, so idling
them without a board saves about a quarter but delays git- and
status-triggered automations by up to a second. The backstop's `git status`
of every row a minute finds edits deep in working trees, which only the
display shows; without a board it could pause (its cost is in the git
children, larger on big checkouts), but the engine would need to know that
no board is attached. Neither of these was changed.

The action-run watcher now follows only runs whose record still says running
or ambiguous: every write to a run's directory happens before its record
says it ended, and a pruned run shows on the runs directory. Not measured
separately; in the sample above its polling was the 24%.

### Cursor trailing a held j or k in a long list (2026-11-26)

Report: holding `j` or `k` in a list of 60+ rows, the cursor lags and keeps
moving after release. The guess was that each key blocks on the details pane.

It does not. `frame_cost` (release build, 200x60 terminal, 60 and 150 busy
rows): a whole frame costs 0.9 to 1.1 ms of CPU, of which the list is 0.22 to
0.35 ms, the activity pane 0.19 ms and the details pane 0.07 to 0.09 ms; key
handling is under 1 µs. The live log disagreed only in the tail: `input-latency`
windows on acme-app (v0.1.76 and v0.1.77) had p50 1 to 3 ms but p90 20 to 80 ms
and max 100 to 270 ms, with the daily median p90 rising from 1.7 ms to 21.7 ms
over five days. Load average was 46 to 57 on 12 cores (agent fleets and
builds); under it the same 1 ms benchmark frame spiked to 100 to 220 ms.

The cause was structural: the loop drew one frame per input event, so every
frame slower than the key-repeat gap pushed the rest of the queue back. With
an 80 ms frame forced in an isolated 46 row fixture and 44 `j` presses 40 to
60 ms apart, the screen kept moving 4.2 to 4.5 s after the last key. The loop
now applies every event that has already arrived before drawing
(`apply_waiting_input`): the same run settles 13 to 27 ms after the last key
on the same final screen, and a 600 key burst draws about 100 frames instead
of 600. Frames also go to the terminal in one write instead of 1 KiB pieces.

Reading the metric afterwards: one sample is now one batch, and each batch
starts with the thread waking from sleep, so under load p50 reads higher than
before (3 to 6 ms against 2.6 ms with 60 synthetic busy loops) although no
frame got slower. Compare `coalesced` and how long the screen takes to settle,
not p50 across the change.

Unresolved: what the slow frames wait on (preemption mid-frame or a blocked
write to a starved terminal) was not separated; both are outside the process.

### Claude Code startup freezes from an overloaded fseventsd (2026-11-20)

Report: a new F12 Claude session draws, then ignores typing for seconds at a
time before settling. Reproduced outside wt in a private tmux server with wt's
launch environment (Claude Code 2.1.329, acme-app checkout): UI at 0.8 s, then
the first keystroke echoed 4.0 s late and another 3.1 s late; Claude's own
`--debug` log recorded `[event-loop-stall] blocked for 3953ms` and `3165ms`
with 6 ms of CPU, and `[fs.watch probe] verdict: silent`. A second run never
echoed a key in 14 s. `sample` of that process showed the main thread in
`_os_unfair_lock_lock_slow` for all 1,756 samples while its CFThreadLoop
thread sat in `FSEventStreamStart -> register_with_server -> f2d_register_rpc`.
`fseventsd` (pid 394, up 34 days) was at 106 to 111% CPU with a 64 GB
footprint in `top` (2.5 GB RSS). A bare Node `fs.watch(dir, {recursive: true})`
followed by `close()` took 19.1 s, 16.3 s and 2.7 s. Load was 10 on 12 cores.

This is the October FSEvents registration signature, now hitting Claude Code
instead of wt (wt polls on macOS); any FSEvents client blocks the same way.

The load on the daemon was wt's own. The TUI (v0.1.66) replaced the 679 KB
`automations.json` about 80 times a second with identical content: the file's
inode changed on every half-second `stat`, and two copies taken 2 s apart
were equal. Each evaluation pass called `reset_breaker` for every rule and
row pair whose condition was false (13 rules, 10 rows), and
`AutomationLedger::mutate` wrote, fsynced and renamed the whole file whether
or not anything changed. The fix skips the write when the ledger is unchanged
and takes the ledger lock only for pairs that have a breaker record. No other
file under the cache root changed more than once a second
(`tmux-session.conf`, 1.7 KB, changed in 6 of 10 one-second samples).

A daemon already bloated needs a reboot or `sudo killall fseventsd` (launchd
restarts it; running watchers may need a restart). Fast checks next time:
`ps -axo pcpu,rss,etime,command | grep '[f]seventsd'`, the Node one-liner, and
a loop of `stat -f %i` on the cache root's JSON files to find a rewriter.

### Configured Linux workload budgets (2026-10-19)

The `alex/cpu-memory-limits` implementation adds optional shared and per-job
CPU/RAM limits under `resources.linux`. Defaults remain uncapped. A helper
joins its own systemd user scope, verifies the effective cgroup files, then
executes the original command. Action recorders and dev supervisors stay
outside the limits so they can record failures and manage restarts.

The final native check passed on a temporary Ubuntu 26.04 machine with
Linux `7.0.14-orbstack-00380-ga7e0a2dc9535`, capped at two CPUs and 3 GB RAM.
The configured dev job had a 25% CPU quota, a 256 MiB RAM cap, and the same
cgroup as its child. CPU throttling increased by 26 events. A separate
64 MiB job was killed when it allocated too much memory. Signal exit status,
unchanged process identity, shared limits, and refusal without control tools
also passed. Evidence: `/tmp/wt-cpu-memory-limits-validation/linux-report.json`.

The full macOS gate found Codex fixture startup failures (`slot did not
start`) and the fsmonitor removal assertion (`daemon IPC must be gone after
stop`). The same individual tests failed in the original checkout without
this feature. These are unresolved baseline failures, not passing checks.
The Linux harness fixtures also failed to start their stand-in Codex slots.
No change to the live Acme VM, installed wt build, or user resource settings
was made during implementation.

### Remote memory limits proposal (2026-10-16)

The user reports memory exhaustion during concurrent type checks on an 8 GB
Linux worker. No server measurements or OOM logs were collected in this review.
Current remote configuration has no command memory budget. Agent sessions and
tracked actions start through tmux, so limiting only the SSH worker client
would not reliably contain commands launched by an existing tmux server.

Proposed design: a shared host workload cgroup budget, separate command scopes,
and a host-wide queue for memory-heavy checks. Keep the control service outside
the workload limit. Agent-issued shell commands need an explicit execution
boundary; a cap on wt actions alone does not cover them. Go runtime memory
settings are soft tuning controls, not a replacement for cgroup limits. Choose
limits after measuring idle server use and check peak memory. No remote
configuration or process was changed.

References: https://www.kernel.org/doc/html/latest/admin-guide/cgroup-v2.html
and https://go.dev/doc/gc-guide.

### OpenCode V2 validation and watcher shutdown (2026-10-15 UTC)

The first integrated gate hit the existing notify 8.2 FSEvents signature:
freshness registration exceeded its deadline and activity/host teardown exceeded
five seconds. A simultaneous isolated OpenCode TUI smoke hit the same three
watcher drains after successful messaging, compaction, skill expansion and
resume. Evidence: `/tmp/wt-oc-gate.log`, `/tmp/wt-oc-native-4`.
The subsequent top sample showed 53.89% CPU idle, fseventsd at 107.6% CPU and
4,033 MiB, with no swap deltas. `wt perf` attributed 7.6% CPU to wt descendants
out of 391.2% in use. This is not evidence of CPU saturation; the previously
sampled native watcher RPC remains the relevant unresolved cause. No user
process was stopped and no timeout was increased.

### Removal feedback and delayed reviews (2026-10-15 UTC)

The TUI projected removal into Archived before host planning accepted it.
A hazard review then restored the row. Replies also tied removal reviews to
UI generation, so navigation could discard them. The repair keeps the row
in place during checks and queues revision-bearing reviews with their host.
Tests cover stale generations, an unrelated open menu, and confirming or
cancelling consecutive local and remote reviews. The first fresh plan now
says it needs confirmation; only a revision mismatch claims a change.


### New row placement and session readiness (2026-10-15 UTC)

The installed launcher reports v0.1.21 (`4c10db1`); Acme selects
`git-worktree`. Today's application log records `chat-bulk-chats-error`
creation at 6.126 s (origin maintenance 1.712 s, checkout 4.169 s,
configured copies 0.174 s). `attachment-failing` took 9.940 s and
`consecuitive-chats` took 13.276 s, including a 10.160 s checkout.
These are lifecycle intervals, not key-to-session measurements. Dependency
installation is a separate action; the chat task reported working before its
install action completed. No live process was stopped or checkout changed.

TypeScript `bbf1696` explicitly appended new rows with `setSection`, then
kept `createdPlacements` after inventory discovery. `useVisualItems` put
these rows at the end until work status or manual layout changed. Rust
`LifecycleChange::Create` appends only the placeholder. When inventory
supplies the row, the normal status/order/identity sort applies immediately;
`create_resolved` does not persist an appended order. This explains a
position change. The reported disappearance has not been reproduced.

Rust rejects F12 on a pending creation row and does not retain the request.
After creation succeeds, a missing inventory row is still projected as a
non-actionable placeholder. The source that supplies real rows runs full
`inventory_status`, so checkout completion alone does not make entry usable.
Proposed repair: keep one stable placement through creation and inventory
handoff, publish the completed checkout identity without waiting for fleet
status, and retain an explicit session-open request until that checkout is
ready. Dependency installation remains separate. Do not start an editing
agent in a directory while Git is still writing the tracked files.
Regression checks must cover delayed and stale inventory, status sorting,
manual navigation, creation failure, and session entry during held install.

The removal dialog for `chat-bulk-chats-error` is a fresh hazard review, not
a merge failure. Its agent recorded production bulk-preview verification
at 15:46:44Z. `Remove` returns a revision-bearing confirmation with force
set for this hazard; a second confirmation can proceed if the revision is
unchanged. No loop has been reproduced, and verification was not cleared.


### Creation latency and independent controls (2026-10-15 UTC)

Installed v0.1.20 (`7992577`) logged Rift creation at 43.34, 43.60 and
42.95 seconds; copied-index refresh added about 3.7 seconds. An isolated raw
`clonefile` of the same Acme tree took 43.174 seconds, with all 2,600 native
samples in `clonefileat`. The tree contained roughly 965,000 entries, including
943,980 in `node_modules`. This reproduces the dominant delay without Rift,
Git switching or postcreate hooks. CoW avoids copying file data, not the cost
of creating this metadata. Evidence: `/tmp/wt-rift-attribution-20261014`.
The owned scratch clone's removal took 61.71 seconds too.

`epic-test-1` finished cloning at 02:31:17Z, then its index-refresh future was
interrupted at 02:31:20Z. No creation process remained at inspection; a clean
detached clone remained. Do not describe this as a completed worktree.

Shift+Tab independently fell through the action classifier into whole-host
exclusion, conflicting with creation. The input loop itself remained fast
(logged draws below 4 ms). Replacing that fallback with exhaustive resource
classification addresses this separately from filesystem latency. Global
preference writes must be verified durably during a held creation, not merely
by an optimistic header change.

The selected remedy is Git worktrees with background dependency installation,
pruned configured-file traversal, and native safe removal of retained Rift
clones after retiring the external tool. A real Acme Git checkout, in an
isolated wt namespace, completed in 3.669 seconds: origin maintenance 1.350 s,
Git checkout 2.245 s, configured file copies 2.330 ms. Its separate offline
frozen pnpm install took 26.6 s. Dependency setup is still work, but the TUI
runs it as a background action after publishing the checkout.
The native held-creation test verified a durable primary-harness change before
releasing creation, ordinary navigation, background setup and clean shutdown.

### Shutdown test under machine pressure (2026-10-14 UTC)

The full native suite passed 997 tests but timed out draining background sources
in `worker_stream_uses_the_same_title_handler_and_publishes_the_result`.
The unchanged test passed alone in 4.09 seconds. At 20:00Z, `wt perf` reported
load 19.68 on 12 cores, with wt descendants accounting for 9% of CPU in use;
a TypeScript check and Brave dominated the decaying CPU snapshot. The second
`top` sample was 3.91% idle with no swap deltas. This supports checking resource
contention before changing shutdown deadlines, but does not prove the timeout's
cause. A second full run failed with the same three watchers; CI already uses
four test threads, so explicitly passing four did not reduce concurrency.

Native sampling then identified synchronous `FSEventsGetCurrentEventId` teardown
RPCs and a concurrent `FSEventStreamStart` registration inside notify 8.2.0
(`/tmp/wt-host-shutdown.sample`). Cancellation was awaiting native cleanup.
Upstream notify-rs/notify#795 removes the unnecessary volume-purge RPC. A later
native workspace run passed all 998 tests (one skipped) in 39.72 seconds, but
the same registration and three-owner drain failures recurred in the October
15 OpenCode gate (`/tmp/wt-oc-gate.log`). Passing a retry did not resolve it.

The initial repair trial pinned upstream notify revision
`5ebf4c0ba4e51ffae0a1d73476f9de9f505a82d8`. Published 9.0.0-rc.5 includes #795
but still loses a stop between its flag check and `CFRunLoopRun`; upstream
#1013 (October 3) fixes that race with a bounded native runloop and repeated
stop checks. The pin includes both repairs. Three batched watcher callers now
use `update_paths`; partial errors reconcile actual `watched_paths` rather
than pretending unattempted registrations succeeded. Cancellation and awaited
cleanup remain intact. No application deadlines or polling intervals changed.
Return to a published dependency when its release includes #1013.

Verification remains incomplete: partial-batch reconciliation and all five
session-activity tests passed, but host native registration and startup-drain
tests still timed out. A new four-worker rapid reconfiguration fixture also
failed, at both 20 and two lifetimes per worker within its five-second bound.
`/tmp/wt-notify9-native-stress.sample` proves the new revision was blocked in
Apple's `FSEventStreamStart` registration RPC and `FSEventStreamStop`
unregistration RPC, not the removed purge or old runloop race. `fseventsd`
showed 99.5% CPU in a subsequent host process snapshot. The failed isolated
test processes were stopped; no user sessions or system daemons were stopped.
The dependency repair does not by itself bound Apple's overloaded service.
Controlled sequential comparison of the unchanged freshness registration test
then passed on both preserved binaries: notify 8 in 1.892 s and pinned notify 9
in 1.274 s (`/tmp/wt-notify-compare/`). The old binary imports the purge/current
event-id APIs; the new binary does not. After both, fseventsd showed 125.7%
decaying CPU. This isolates an intermittent concurrency/service-pressure
failure, not a deterministic new-dependency regression; it does not turn the
failed concurrent tests into successful verification.

Rejected candidate: published `notify =9.0.0-rc.5` with `macos_kqueue` and FSEvents
disabled, bypassing the overloaded system daemon. Stable 8.2 is unsuitable:
its nonrecursive directory-write handler guesses an existing child and adds
a recursive watch, potentially entering `node_modules` from a shallow
checkout root (upstream #644, fixed in 9 rc4). A native regression verifies
generated descendants stay unwatched after root changes. Move to stable
notify 9 when published; the Git revision is no longer a dependency.

Action logs are no longer watched recursively (2026-12-08, wt 0.2.1). The
macOS poller walked every saved run each second: on Acme's month of history
(1,414 runs, 8,521 entries) that was 8% of one core in the wt service, the
largest single item in a `sample`. notify's shallow watch does not help for
the runs directory itself, because walkdir opens every child directory before
it applies its depth limit. The watcher now follows only the runs the pane
holds and the run directories whose record is not written yet, and macOS
reads the runs directory's mtime and link count once a second to notice a
new run. Sealed fixture with 1,400 saved runs, idle
service, release builds: 6.5 s CPU per minute before, 3.4 s after; a run's
end still reaches the feed 0.7 to 0.8 s after it is written.

Kqueue uses one descriptor per watched entry. Checkout roots are nonrecursive;
recursive watches cover Git refs/worktree metadata, action logs and dev state.
Current Acme counts: 83 refs entries, 44 worktree metadata entries, 97 total
log entries and 26 dev entries, plus roots, against the host limit of 8192.
No checkout contents or Git objects are recursively watched. On the published
kqueue backend, nine freshness tests passed in 2.23 s, including the unchanged
registration deadline and rapid reconfiguration; the previously failing
startup-cancellation drain passed in 0.01 s. No deadlines changed.

The release gate subsequently caught a SIGBUS in the native host removal
fixture (run 38794326380). Kqueue's directory `NOTE_LINK` handler rebuilds a
nonrecursive watch recursively, including SQLite DB/SHM files. Closing these
unrelated descriptors releases SQLite's process-wide POSIX locks. A separate
process can then obtain a writer lock while the original connection still
holds its transaction, permitting SHM truncation beneath a live mapping.
The isolated `shallow_directory_link_changes_preserve_sqlite_writer_locks`
regression fails against this backend in 0.02 seconds after three child-directory
creations. The previously passing directory-write regression did not cover
directory-link events. No release containing this backend was published.

Replace every macOS application watcher with a shared metadata-only polling
backend. File-content comparison must remain disabled: opening and closing
database files for hashing recreates the same lock hazard. Preserve shallow
checkout scopes and bounded metadata directories. This also avoids synchronous
FSEvents daemon RPCs. The regression passes with the polling backend, including
after watcher destruction. The integrated workspace gate passed 1,175 tests
(three subprocess helpers skipped), formatting, Clippy, dependency checks and
doc tests. Evidence: `/tmp/wt-oc-025-final-gate.log`. Native release verification
is a separate required gate.

Companion to `SKILL.md`. Keep the baseline and open issues current; preserve
measured evidence, and prune implementation-specific advice when it no longer
applies.

## Live machine baseline (2026-10-13 UTC)

### COZ-2919 creation report (2026-10-14 UTC)

The reported desktop freeze during `coz-2919-task-e87934a320` creation was
not sampled while active. At 16:41:40Z its tracker action completed; subsequent
TUI draw maxima were 2.48 ms and 1.51 ms, which exclude desktop input transport
and cannot disprove the freeze. At 16:45Z, the second `top` sample was 65.2%
idle with wt at 9.5% of one core, Brave at 66.8%, and no swapout increase.
`wt perf` reported wt's process tree as 20.4% of one core, 3% of CPU in use;
the decaying snapshot overlapped a Cargo build and is not a steady baseline.

Installed Rift is npm `rift-snapshot` 0.0.10. Its APFS `CopyMode::All` calls
one `clonefile(source_directory, destination, 0)`, not a userspace recursive
copy. Filtered mode instead walks entries and clones individual files. Keep
`--copy-all`; removing it changes dependencies and is not a performance repair.
Rift then writes its marker/HEAD/registry and runs optional postcreate hooks;
the inspected main clone had no `.rift.toml`. wt subsequently refreshes the
copied Git index and switches branches. No evidence yet isolates kernel clone,
Git index I/O, or filesystem watchers as the freeze cause.

New `wt::creation` stage timings distinguish these command boundaries without
logging arguments or output. Capture process stacks and machine pressure during
the next slow create before changing scheduling, cloning strategy, or Rift
versions. Source: anomalyco/rift tag v0.0.10, `crates/core/src/strategy/apfs.rs`
and `crates/core/src/lib.rs`. No production clone, process stop, or priority
change was performed for this investigation.

The final optimized `b9d8d2f` candidate used 12.78% of one core over 60 seconds
after 15 seconds warmup, with the real Acme configuration, local and managed
MaxBook sources, and no features disabled. Quit after an explicit refresh took
0.0068 seconds. This measures the UI process only, excluding subprocess CPU;
other live work was uncontrolled. Evidence:
`/tmp/wt-live-final-b9d8d2f/result.json`.

The installed v0.1.13 immutable runtime independently measured 12.80% over
60 seconds and quit after refresh in 0.0043 seconds, exit 0, under the same
full configuration (`/tmp/wt-live-installed-v013-runtime/result.json`). An
earlier sample of the stable launcher measured its waiting parent rather than
the UI child and was discarded; profile the runtime or account for descendants.

A separate final second `top` sample showed 87.66% machine idle and no swapout
increase. Brave PID 83591 still used 90.5% of one core. The two inspected local
cron launchers used 0%; their scheduled execution remains paused, not repaired.
Evidence: `/tmp/wt-final-machine-load-20261014.txt` (captured October 13 UTC).

## Overlapping removal and quit (2026-10-13 UTC)

On debug candidate `36be59a`, an isolated PTY fixture held one durable removal
inside its destroy hook. The second worktree's delete confirmation appeared in
87.8 ms, and quitting took 22.1 ms while the first hook remained blocked. After
exit, releasing the hook let the worker finish and persist success; the second
worktree stayed intact. Evidence: `/tmp/wt-held-removal-ui-36be59a-v2/result.json`.
These are single local samples with optional sources disabled and other native
checks running, not remote latency or CPU measurements. The previous multi-minute
quit was waiting for an independently owned removal; PID/start-identity proof
now permits detaching that wait without cancelling the worker. Menu preparation
has separate bounded capacity through both the controller and remote transport.

## Controlled native comparison (2026-10-10 UTC)

On the same Apple M2 Pro (12 cores, 32 GiB, macOS 26.6.2), the optimized
`4ef9878` binary improved all five 24-row, 65-second workloads against
TypeScript `bbf1696` with the minimal tmux delimiter repair. Process-tree CPU
as a percentage of one core was: idle 8.11 → 3.11, navigation 31.09 → 4.09,
refresh 71.58 → 8.66, lifecycle 14.76 → 4.56, and active Codex output
11.16 → 4.94. Peak RSS was 23–25 MiB for Rust versus 288–386 MiB for
TypeScript. CPU includes waited Git children and startup; the synthetic writer,
driver, and lifecycle CLI are accounted separately. RSS is not physical
footprint or a sum of the process tree.

A separate warm idle UI-only measurement excluded Git children: 1.54% of one
core for TypeScript versus 0.12% for Rust. It sampled cumulative `ps TIME`
over 50 seconds after five seconds warmup (0.77 versus 0.06 CPU seconds,
0.01-second reporting precision). Evidence: `/tmp/wt-idle-self-cpu-20261010.json`.

Navigation's input-receipt-to-draw p90 was 1.24 ms in the main native window
(637 samples), versus 12 ms (638 samples). The native final window contained
55 additional samples with p90 1.23 ms; these percentiles are not averaged.
Normal and SIGTERM PTY checks also proved no idle frames, metadata-only title
writes without Git rescans, accepted-write draining, and navigation during a
two-second Git stall. The first post-warmup agent-output marker appeared in
39 ms versus 590 ms; that is one sample, not a tail-latency distribution.

Optional GitHub, automation, naming, update, and skills sources were disabled.
No Cargo build or test suite overlapped the measurements. This isolates the
board, Git, lifecycle, and transcript costs; it does not prove elimination of
the unrelated desktop freezes below. Reproduction and full measurements are
in `docs/rust-rewrite.md` and `docs/rust-rewrite-performance.json`. Raw runs:
`/tmp/wt-perf-ts-final-24-20261010` and
`/tmp/wt-perf-rust-final-24-20261010`.

A lifecycle feedback fixture on the debug build showed the pending creation
row in 35.5 ms while inventory was held for two seconds. Checkout completion
was reported before an eight-second dependency install finished. A separate
PTY section check drew navigation in 1.2 ms during a two-second Git stall.
These are single local samples with optional sources disabled, not remote
latency guarantees. The native lifecycle check also verified archive rollback
when a worker refused a changed HEAD. Evidence:
`/tmp/wt-create-feedback-20261010/result.json` and
`/tmp/wt-optimistic-ui-20261010/result.json`.

## Historical machine baseline (2026-10-06)

Machine: 12 cores / 32 GB Apple Silicon. The reported desktop freeze was a few
minutes before the initial report, approximately 09:13 local (16:13Z). Historical
samples at 16:13–16:14Z showed load 17–18, Vitest at 228–260% CPU, wt at
94–129%, native pg_cron near 100%, Brave near 100%, and WindowServer near 50%.
These were decaying `ps` averages, not instantaneous measurements or proof of
which process blocked the desktop.

Later samples had 42–52% CPU idle and stable 350 MB swap use, with no
swap/pageout/compression growth over eight seconds. This quieter baseline does
not disprove the earlier freeze. Small old Supabase Docker containers used
roughly 350 MB and less than 1% CPU; the hot database was native. Brave's
background thread still consumed a core. The wt main-thread sample was mostly
idle while a worker periodically became busy. Shared Codex daemon children can
fall outside wt's process ancestry; correlate cwd, session history, and command
times before assigning processes to other apps. RSS is not macOS physical
footprint: wt measured about 209 MB footprint despite roughly 900 MB RSS.

## Open issues

- **Existing tmux session attachment waits for fleet Git status (2026-10-14).**
  Installed build `06ced1a` calls `inventory_status` in both
  `session_commands::resolve_target` and `harness::ui_session_with_harness`
  before checking the selected live tmux slot. This runs Git status for every
  checkout although attachment only needs target identity and its directory.
  Read-only tmux has-session/list-sessions/list-panes took 6.6–7.6 ms;
  `wt ls --json` took 2.245 seconds for 28 rows (22 live). The latter includes
  CLI setup and is not a measured attachment interval. Use prepared target
  identity and a narrow live-slot recheck; retain exact conversation and
  tmux slot guards. Keep fleet Git status off the attachment dependency path.
  wt PID 55019 used 4.0% CPU in the second two-second top sample, with 62.8%
  machine idle CPU. The previous two-core Codex scan was not present in this
  sample. Evidence: `/tmp/wt-session-open-sample-20261014.txt` and
  `/tmp/wt-session-open-perf-20261014.json`. No session was switched or stopped.
- **Acme creation delay with OpenCode selected (2026-10-14 UTC).** Installed
  build `ece782f` uses Rift with `--copy-all`. Recent `secrets-script` and
  `secrets-script-manager` checkouts completed at 00:11:00Z and 00:10:19Z.
  Their copied directory metadata began changing about 30 seconds earlier;
  this is filesystem evidence, not a measured request-to-completion interval.
  No Rift child, pending init lock, or new OpenCode session remained at inspection.
  Acme's persisted primary harness is OpenCode. No `.rift.toml` hook exists.
  The configured copy globs make the lifecycle walker visit every directory
  except `.git`: 427,813 files in 29,479 directories, including 411,132 files
  in `node_modules`. A read-only Python walk took 2.347 seconds; scanning only
  the specified paths took 0.0028 seconds for 77 files. These are warm scan
  comparisons, not lifecycle timings. Prune the walker by glob prefixes and
  report creation phases before changing the backend.
  wt PID 85464 used 165.4% CPU in a two-second `top` sample; the machine had
  63.8% idle CPU. A three-second stack sample shows Codex activity polls
  searching rollout directories and reading headers, despite OpenCode being
  primary. Cache resolved rollout paths and unchanged headers; preserve
  bounded rediscovery. This load is verified, but its effect on creation is
  not measured. Evidence: `/tmp/wt-create-sample-20261013.txt` and
  `/tmp/wt-create-perf-20261013.json`. No code, settings, or processes changed.


- **Live machine pressure (2026-10-13).** With builds finished, a second
  `top` sample showed 84.76% CPU busy: wt PID 32450 near 99% of one core,
  native pg_cron PIDs 4383/81482 near 80% each, and Brave PID 83591 near
  79%. The cron launchers belonged to local `r2-chat-attachments` and
  `instagram-live-qualification` stacks. Both used Unix-only PostgreSQL but
  cron targeted localhost; their latest 100 attempts were startup failures
  (one still connecting). Using the local `supabase_admin` role, reloading
  `cron.launch_active_jobs=off` reduced both launchers to 0% CPU while
  preserving each stack's 67 jobs and 23 active flags. No database or dev
  server was stopped. Local cron execution remains paused pending a verified
  startup/socket repair; this mitigation does not make scheduled jobs work.
  A later second sample was 51.60% idle, with wt still 108.3% and Brave
  79.4% of one core. No swapout growth. Evidence:
  `/tmp/wt-machine-top-after-build.txt`,
  `/tmp/wt-machine-top-cron-paused.txt`. These changing workloads are not
  a controlled before/after benchmark of wt.
  The new `new-frontend-enable` stack later developed the same failure:
  launcher PID 54920, Unix-only PostgreSQL, cron targeting localhost, and
  100 recent startup timeouts. The same reload-only pause preserved its
  67 jobs and 23 active flags; accumulated launcher CPU stayed at 36:38.45
  over 20 seconds and its database remained queryable. Final read-only checks
  confirmed the Instagram and new-frontend stacks still have cron execution
  paused, with 67 jobs and 23 active flags each. The r2 stack's former socket
  and PID are gone, so its current configuration could not be verified.
  Scheduled execution needs a socket/startup repair before resuming it.
- **Native Codex discovery CPU (2026-10-13).** The live v0.1.10 board
  PID 32450 consumed 95.8% of one core in the host's second `top` sample.
  A five-second native sample at 09:51 local put the main thread asleep for
  3,747/3,926 samples; blocking workers repeatedly scanned rollout headers,
  parsed main/manager ownership prefixes, and traversed historical directories
  for exact UUIDs. Evidence: `/tmp/wt-cpu-sample-20261013.txt` and
  `/tmp/wt-machine-top-20261013.txt`. Source repair caches both accepted and
  excluded parsed headers and ownership against size, nanosecond modification
  and change time, inode and device; entries are bounded and missing/replaced
  files invalidate them. Activity retains and revalidates exact UUID paths and
  refreshes only the changed Codex slots rather than every live harness slot.
  Optimized synthetic comparison (500 excluded 48 KiB headers, ten passes):
  uncached 217.51 ms versus warm cached 16.33 ms; initial cache population
  22.77 ms. This measures header scanning only, not whole-board CPU.
  Reproduce with `cargo test -p wt-harness rollout_discovery_cache_benchmark
  --release -- --ignored --nocapture`.
  These local optimizations did not fix sustained load: `22031c2` used 112.83%
  of one core over 240 seconds, and directory-index candidate `0cfbf8c` used
  140.64% over 180 seconds. Samples under `/tmp/wt-live-profile-22031` and
  `/tmp/wt-live-profile-0cfbf8c` showed a feedback loop: unknown tmux UUIDs made
  every historical session in the slot appear live; a cursor keyed only by
  slug alternated histories, reporting a change and requesting discovery on
  every pass. Discovery then woke activity again. A truly missing rollout
  without any readable histories merely retried at the ordinary backstop.
  Cursors now use slug, cwd and UUID; incomplete JSONL records do not report
  progress until a complete line is consumed. The regression fails against
  the original cursor implementation.
  An isolated optimized copy retaining the OLD permissive session selection
  but using the fixed cursors consumed 14.01% over 60 seconds and quit in
  0.004 seconds (`/tmp/wt-live-feedback-proof/result.json`). This validates the
  loop fix independently of the new strict identity filtering. These are
  UI-process CPU measurements, excluding subprocesses, on the real Acme
  configuration with no sources disabled; other live work was uncontrolled.
  Seven existing daemon-backed Codex panes expose no provable current UUID.
  They now remain busy/unknown rather than claiming historical threads live.
  Empty-thread preallocation was tested and rejected: Codex 0.162.1 did not
  reliably materialize a resumable rollout before a turn, so no such startup
  change ships (`/tmp/wt-empty-thread-proof.txt`). The optimized `06cb306`
  candidate with strict identity filtering measured 11.08% over 60 seconds
  and quit in 0.003 seconds after refresh (`/tmp/wt-live-final-06cb306/result.json`).
  This lower measurement includes the unknown-session limitation above; the
  separate permissive-selection comparison proves the feedback fix itself.
  The optimized `d272490` candidate measured 8.55% over 60 seconds and quit in
  0.0034 seconds after refresh (`/tmp/wt-live-final-d272490/result.json`).
  Its full local gate and 15 native checks passed, as did cross-platform CI.
  Live MaxBook testing then blocked promotion: its legitimate 9 KiB PATH was
  duplicated into a 20 KiB tmux launch request. Session creation now streams
  tmux-native escaped arguments through stdin; a real 40 KiB environment test
  covers cold/warm servers and retained retries. Repeated managed PATH setup
  also preserves first occurrence order without growth. Candidate `848a223`
  passed all 899 tests and 15 native checks, plus three 20-second managed
  Codex attach/F12 cycles without a trust prompt or early exit. Nonforce remote
  cleanup exposed a missing controller-owned stop hook. `b9d8d2f` provisions
  explicitly declared managed files, repairs drift, and exports their worker
  root. It passed 903 local tests, all 15 native checks, cross-platform release
  verification, and live MaxBook attachment plus nonforce deletion. The helper
  matched its source; the QA checkout, branch, and session were removed while
  pre-existing process identities stayed unchanged. Published v0.1.13 now runs
  locally, on MaxBook, and in the restarted events daemon, whose snapshot is
  fresh. Candidate CPU/quit evidence is recorded in the baseline above.
- **FSEvents delivery during managed-remote QA (2026-10-12).** An isolated
  Codex rollout append watcher received no callbacks within either 2 or 15
  seconds, including a fixture under the home directory. Host sampling showed
  fseventsd at 100% CPU, load 9.41, wt at 234% of 683% CPU in use (decaying
  `ps` averages). Activity now checks metadata for its latest seven logs plus
  reports every second; Codex checks exact active rollout files every 500 ms.
  Both refresh only changed files and avoid reading unchanged contents. All
  15 focused activity tests pass, including native-watcher-disabled regressions
  under their original deadlines. Git freshness now checks metadata every
  second over immediate checkout children and recursive Git metadata only,
  bounded to 8,192 entries and 200 ms per scan. Unchanged samples trigger no
  Git commands; incomplete samples retain the 60-second backstop. Native-on
  and native-disabled dirty-to-clean regressions pass with the original
  five-second deadlines. Canonical watcher
  registration fixes mixed `/var` and `/private/var` aliases but does not prove
  reliable OS delivery. notify 8.2 teardown purges device events through the
  current id; interference from other streams remains unproven. No test
  deadlines were increased to hide missing notifications.
  A later macOS CI title-only edit test observed an unexpected Git rescan;
  its exact triggering event was not logged. Local tracing reproduced only
  the metadata lane and passed. Inspection found that delayed native file
  notifications could duplicate an invalidation already issued by that lane.
  Both now share a file-identity witness; unchanged known regular files skip
  the redundant invalidation, while directory/unknown paths and OS rescan
  flags remain conservative. A deterministic delayed-event regression covers
  later edits, replacements and deletion. Subsequent CI run 38439981305
  identified the title-test failure precisely: SQLite invalidated metadata
  only, then a queued origin fetch changed `FETCH_HEAD`, objects and remote
  refs. The earlier `r` scheduled that fetch behind its ten-second floor;
  `WT_GITHUB=off` does not disable origin maintenance. Holding a real second
  fetch until the title save reproduced the failure locally (29 to 34 Git
  scans; `/tmp/wt-ui-origin-repro-20261013`). The local UI fixture now sets
  `WT_FETCH_ORIGIN=off` and asserts zero fetch attempts before evaluating
  title isolation. Sections/feeds and TERM checks pass with zero title Git
  scans and the unchanged deadlines. This fixes fixture attribution, not a
  production watcher defect; broad OS-delivery reliability remains open.
- **Creation feedback must not create inventory (2026-10-13).** Earlier
  temporary creation rows could overlap the real row during remote refresh.
  Creation progress now lives in the header/footer; only host inventory can
  produce list rows. F12 queues entry for the exact resolved host/key and
  navigation releases that intent. Ordering regressions cover inventory before
  the action reply and matching slugs on different hosts. A candidate created,
  attached/re-attached three times, and safely removed a managed MaxBook QA
  worktree. Evidence: `/tmp/wt-f12-live-qa/managed-attach-{1,2,3}.raw`.
- **Native clean/delete confirmation waits on fresh remote evidence (2026-10-10).**
  User reports a long `working` state after `c` or `d`. Source inspection:
  `controller_actions` calls `lifecycle_ops::plan` before confirmation and
  again after delete confirmation. The planner fetches GitHub, then processes
  rows serially; local landing proof can also call `git ls-remote` once per
  repository (once per clone for Rift). `fleet_cleanup::prepare` waits for all
  configured hosts. GitHub's fetch budget is 100 seconds. TypeScript's initial
  removal guards use prepared board rows. No live deletion was run and no
  measured action timing establishes which request caused this report.
  Source fix now passes each host's existing GitHub snapshot into TUI planning
  and confirmation rechecks. Cached merged PRs require an exact HEAD match;
  local hazards and Git-only published-base checks remain. Installation and
  live key-to-confirmation timing are still owed. Serial planning and waiting
  for unavailable hosts can still add delay.
- **Local Rift creation can remain hidden until WT restarts (2026-10-09).**
  `tasks-take-2` and `secrets-check` TUI logs stop at `rift create --copy-all`
  at 20:50:13Z and 21:05:08Z. Their lock metadata records `init` at the same
  phase. Rift inventory hides rows under a live init lock. After the reported
  restart, neither creator PID (20158, 4199) nor a Rift process remained,
  and agents used both directories. This does not prove the filesystem
  watcher failed: no successful creation was logged before the restart.
  Capture the live creator, Rift child, pipe state, and lock liveness during
  the next occurrence. No processes or checkout files were changed.
- **Codex updater ownership and drain exits (2026-10-07).**
  `move-files-to-r2` exited at 09:56:51 local after `turn/steer failed: Server
  is draining; retry after reconnecting`. Native logs confirm repeated
  shutdown-signal restarts, but not the signal sender. Six same-user update
  loops coexist; three independently logged scheduled updates. Dotfiles c32b1d8
  fixed daemon argv recognition only. A singleton repair preserving the current
  daemon and native TUI reconnect handling remain owed; no updaters were
  stopped. Evidence: `/tmp/wt-daemon-followup-20261007/assessment.md`.
  Feature-list responsiveness does not prove that a draining server admits new
  turns.
- **Native Supabase cron startup remains broken.** CLI 2.119.0's native
  Postgres for set-your-status exposed only a Unix socket, while cron connected
  to localhost:5432. It accumulated 18,115 failed attempts and almost 15
  CPU-hours. Reloading `cron.launch_active_jobs=off` stopped the loop without
  changing the 67 jobs or 23 active flags; CPU time and attempt count stayed
  unchanged over 61 seconds. The worktree was later removed and its original
  processes were gone. Retained stack metadata is not evidence of an orphan.
  Future/restored stacks still need a functional startup fix (upstream Supabase
  CLI issue #6977), including database-test startup. Background-worker cron
  requires a controlled restart and functional verification. No Acme source
  change was made.
- **Brave background CPU and severe desktop freezes remain unexplained.** PID
  57049 consumed about one core with its AppKit thread idle in a native sample.
  No browser state was changed. Reduced test concurrency and wt scan work
  remove demonstrated pressure; they do not prove elimination of every freeze
  or Codex's native feature-discovery timeout.

## Native runtime lessons

- **Tracker reader in a tight loop from an open removed view (2026-12-16).**
  With the `T` view left open, the history source enriched on every Git or
  state publish: the tracker's `status_command` ran about 17 times a minute
  for seven hours (one run per ~3 s Git re-read), with no log line. Signature:
  repeated `status_command` children of the service while `issue-statuses`
  itself is quiet. Fixed by a floor in `history_source.rs` (same removals
  every 3 minutes, anything else no sooner than 10 seconds) and an
  `removed-history enrichment` info line per run. A source that reacts to
  another source's publishes must not run a subprocess per publish.

- **Cached session picker and attachment checks (2026-10-14).** The installed
  `06ced1a` build waited for fleet Git status before attachment. Read-only tmux
  queries took 6.6–7.6 ms; `wt ls` took 2.245 seconds for 28 rows (22 live).
  This was not a measured attachment interval. Main `86203d4` removed the
  fleet status dependency and added reserved interactive process admission.
  This follow-up uses background conversation history for the picker and a
  fresh tmux inventory to capture live-slot witnesses. Opening queues history
  discovery without waiting. A cold cache includes current live slots;
  reopening after refresh includes saved conversations. Cached conversation
  identity cannot claim a changed live slot. Exact attachment guards remain.
  Validation: the wt-app gate passed all 395 tests. The private tmux PTY
  check passed picker attachment, input, return to the UI, exact-slot kill,
  and protection of unrelated panes and sessions. The fixture now removes
  inherited `NO_COLOR` and `NO_COLOUR`, which hid its selection marker.
  Results: `/tmp/wt-session-picker-check-20261014-colour/result.json`.
  Earlier evidence: `/tmp/wt-session-open-sample-20261014.txt` and
  `/tmp/wt-session-open-perf-20261014.json`.


- **Cache excluded discovery records as well as matches.** A live session's
  activity used to rediscover every slot, each reparsing the recent session
  archive including unrelated tool/executor rollouts. Main/manager scans also
  reread up to 2 MiB to prove slot ownership. Match-only caches miss most of
  that cost. Validate negative entries against full file identity and retain
  exact activity paths; unchanged files should cause no content reads.
- **Refresh animation should stop with its finite drain.** The restored bar
  wave uses a 10 Hz timer only while refreshing/draining and reuses the prior
  screen to repaint its header. An isolated debug PTY fixture measured 0.25%
  of one core idle and 2.50% refreshing (including normal source work), 28
  distinct header frames in four seconds, 4.8 ms navigation, and zero bytes
  during settled idle or a help overlay. Header text positions remained fixed;
  resize and overlay resume passed. Evidence: `/tmp/wt-wave-native-59044/`.
  This is not an optimized production-board benchmark. Startup checks wait
  for bounded quiescence before their strict idle assertion; continuous frame
  emission still fails the fixed deadline.
- **Batch macOS watcher registration.** notify 8.2 restarts its FSEvents stream
  on each `watch` or `unwatch`. Per-path setup exceeded the native freshness
  regression's five-second registration limit under four test processes.
  `paths_mut` applies the changed inventory in one transaction; the same
  unchanged-limit regression then passed in 2.33 seconds total and the
  191-test app/TUI/runtime run passed. Skip the transaction for unchanged paths
  and keep blocking watcher setup and teardown off the UI path.
- **Optional observers must not own shared invalidation.** Dropping the
  automation edit-timestamp handle closed its request queue and previously
  ended the host filesystem watcher. Disable only that select branch when it
  closes. The Git/state watcher remains scoped to the host, and registration
  requests a follow-up Git scan to cover edits during initial watch setup.
- **Distinguish a same-version daemon feature mismatch from source behavior.**
  On Codex 0.161.0, the shared daemon reported
  `api_key_model_discovery=false` although the CLI default was true. The
  desktop rollout gate can set that runtime value without a config-file
  change. Dotfiles adc455c explicitly enables it in shared config, which takes
  precedence over host defaults. Readback matched all four native compatibility
  features without restarting PID 41633. A fresh TUI reached
  `/status: Local background server` in 1.877s. This fixed the mismatch, not
  the separate drain exits or historical timeouts.
- **Removal and reclamation are separate phases.** In the historical Rift
  implementation, `rift remove` moved a clone to trash and `rift gc` physically
  deleted it. The 16:46Z facebook-status removal coincided with a transient
  Rift/FSEventsd CPU spike, not proof that deletion caused a desktop freeze.
  GC had separate phase timing and requested nice 10 plus macOS background
  scheduling when available; the scheduling effect remained unverified. Do
  not delete live worktrees to reproduce load. An OS priority request does not
  guarantee zero latency.
- **Verify whether a process is a TUI orphan or a launchd service.** A historical
  sweep found 33 leaked headless wt instances, but a daemon parented to launchd
  can look similar. The native `wt perf` sampler excludes pids launchd claims
  under `com.wt.*` labels. Confirm with `launchctl list <label>` and
  `ps -o ppid,command`; propose cleanup rather than killing processes without
  authorization.
- **Keep measurement overhead and sampling semantics explicit.** `ps` `%CPU`
  is a decaying average; `top -l 2`'s second sample is closer to instantaneous.
  RSS is not physical footprint. A quiet idle sample does not rule out a prior
  spike. Record process identity, sampling window, and whether the measurement
  is cold, warm, or under active output.

### Native managed-removal follow-up, 2026-10-13

- On v0.1.14 (`25119ab`), removing an owned, clean local QA checkout
  removed its directory before the CLI returned. At 3m51s the native `rift gc`
  child reported 36.8% CPU through `ps`; the Node wrapper and waiting wt
  process reported 0%. This is a decaying CPU sample, not an interval average.
  The command later completed successfully without forced termination.
- The same release's owned MaxBook TUI test quit in 262ms after durable
  removal acceptance. The worker subsequently failed safely in the Acme stop
  hook because a `--no-install` checkout lacked its pinned Supabase CLI.
  A quick terminal exit proves ownership transfer, not completed removal;
  inspect the durable job's terminal result separately.

## Historical TypeScript implementation evidence

These measurements describe the retired TypeScript/OpenTUI implementation;
they are not instructions for the native Rust runtime.

- A TypeScript-era `wt _home` process once burned 19 CPU-hours because Bun
  busy-spun on a bare pending promise. The fix was an inert interval
  (4e18459). This is historical and does not describe native worker behavior.
- OpenTUI Timeline rendering held a renderer-wide live request, with continuous
  roughly 60 fps full-tree walks and repaints, about 13% idle CPU per instance,
  and cost scaling with board size. A six-part series (f54910e through
  0094b27) reduced idle CPU to 0.1%. This behavior and its `WT_PERF` /
  `OTUI_*` probes belonged to the retired renderer.
- A TypeScript sealed-fixture sweep measured back-to-back render-thread stalls
  of 4,104 / 4,209 / 2,650 ms. The causes included O(N²) tracked-query
  combining, an unnecessarily broad refresh after removal, and synchronous
  `Bun.spawn` work. After fixes, the sweep's worst block was about 400 ms with
  input live; pressing `r` improved from 2,699 ms to 185 ms on a 22-row board.
  Do not transfer those implementation-specific causes or mitigations to Rust.
- A 2026-08-15 real-fleet TypeScript probe measured one Codex discovery scan at
  106.2 ms wall time while the main-thread 5 ms timer saw 0.8 ms maximum lag.
  Direct rollout lookup cost 25–107 ms per worktree and 355 ms over ten rows.
  Moving parsing/tailing to workers addressed that JavaScript main-thread cost.
- On 1,684 real Codex rollouts, a warm TypeScript-era scan read 1,480 excluded
  64 KiB prefixes (about 93 MB requested) in 270.78 ms. Caching complete
  exclusions against size, mtime, ctime, inode, and device reduced this to zero
  reads and 27.33 ms; cold scans were unchanged. Treat this as a historical
  measurement, not proof of current Rust scan cost.
- Deleting a 20k-file tree under macOS `fs.watch({recursive:true})` delivered
  233 events and 3.4 ms total callback time in the TypeScript implementation.
  The native watcher uses notify/FSEvents and has separate registration and
  lifecycle behavior.

### Delete menu fallback (2026-10-14)

The v0.1.19 delete key plans removal before opening its confirmation. Current
main adds a board menu for clean local rows, but still uses a host preparation
for dirty, remote, deployed, and uncertain rows. That fallback explains why the
menu can still wait. The fix opens those rows from cached facts too. It captures
path, branch, and HEAD but authorizes no force. The host keeps its current
identity checks and requests a fresh hazard confirmation before removal. Missing
HEAD opens a local information menu with no removal action. No live deletion
was used to reproduce the delay.

Validation: wt-tui gate passed 239 tests; wt-app gate passed 410 tests. The
private terminal removal fixture opened the first menu in 6.98 ms and another
in 3.66 ms during a held removal. Fresh hazards required another confirmation;
quit took 5.51 ms and the durable job completed after exit. These are isolated
fixture timings, not live-fleet bounds. Evidence:
`/tmp/wt-delete-cached-menu-20261014-review/result.json`.

### Remote rows missing after an update (2026-10-15)

At 15:03:04Z, the Acme startup log discarded `host-145e5d392704b042`
as `Mismatched`, along with local query caches. The cache scope included the
binary build and all merged settings. No remote query file remained during
inspection. Thus an update erased remembered rows and exposed SSH/worker
startup latency. The fix gives remote display snapshots a separate schema-
versioned scope bound to repository and endpoint identity. They remain restored
cache data until live worker observations arrive. A startup frame without a
board must not suppress disk restore or erase remembered rows. No live state
was cleared and no user session was stopped.

Validation: the wt-app gate passed all 412 tests. The disk-cache restart test
restores rows with no SSH connection, keeps them through empty startup frames
both before and after restore, refuses confirmed evidence until a live frame,
and accepts a real empty inventory. Scope tests retain data through local
setting and label changes but reject another repository, host, or worker config.
Already discarded snapshots cannot be recovered; the first successful remote
connection seeds the new cache.

### Git removal interrupted after 60 seconds (2026-10-15)

The Acme journal for `secrets-github-bootstrap` records failure at
04:49:41Z: `git worktree remove` timed out after 60 seconds. Three other local
removals failed at the same deadline. The checkout directory remained, and the
board showed large tracked deletions. The separate remote handshake failure
explains the host badge, not the local removal failure. No sample establishes
why physical deletion exceeded the deadline.

The removal path used the same timeout as Git reads. A dedicated process policy
now keeps bounded, cancellable admission but completes irreversible work after
spawn without the read timeout or caller cancellation. It retains process-group
ownership, bounded capture, and lifecycle locking. Retired independent-clone
deletion uses the same policy. Nonzero Git removal reports possible partial
file loss and requires review before another attempt; no automatic force retry.
The live partially removed worktrees were not deleted or changed.

Validation: the workspace gate passed 1,142 tests (one skipped), formatting,
Clippy, dependency checks, and documentation tests. The completion-policy test
keeps an isolated deletion alive beyond its 150 ms admission deadline and a
post-start cancellation, drains excess output, and checks the final file state.
Pre-start cancellation and queued admission deadlines still prevent a spawn.
A real permission-blocked Git worktree removal reports partial-loss risk and
preserves the protected fixture file.

The first workspace run also exposed a stack assertion that rejected Git's
`cannot lock ref ... but expected ... failed to update ref` wording. The push
was refused correctly. The assertion now accepts that compare-and-swap failure;
its remote-tip and replay-backup checks remain and passed. Full results:
`/tmp/wt-removal-workspace-final-gate.log`.

### OpenCode V2 cold location startup (2026-10-15)

Repeated isolated OpenCode 2.0.29 QA exposed slow native location initialization.
The first fixture spent about 29 seconds registering its `/private/tmp` entry
watcher. A second fixture under the per-user temporary directory initialized
ancestor watchers for about eight seconds. Its concurrently launched TUI judged
the service unresponsive after six seconds and restarted it, interrupting the
first prompt before admission. This is a service-startup ordering problem, not
evidence that the prompt should be resent. wt correctly reported uncertain
admission for the lost reply.

Evidence: `/tmp/wt-oc-native-025/home/.local/share/opencode/log/opencode.log`,
`/tmp/wt-oc-native-025-final.log`, and the second fixture's OpenCode log under
`/private/var/folders/zh/23fnjgyj09l877hf5vh3bfh40000gn/T/wt-oc-native-025-final`.
The contemporaneous `/tmp/wt-oc-025-perf.json` measured 331% system CPU across
12 cores, with wt descendants contributing about 8% CPU, or 3% of CPU in use.
No user service, session, or worktree was stopped. Establish native location
readiness before launching the interactive client; preserve ambiguous-write
reconciliation and never use a fixed sleep or blind prompt retry.

The adapter now waits for location-pinned `agent.list` and `skill.list` before
opening a cold slot. Live slots skip these reads. The native cold-start fixture
passed all ten interaction checks with exactly one durable initial prompt and
no unresponsive-service restart in the OpenCode log. Evidence:
`/tmp/wt-oc-readiness-native.log` and the fixture under the per-user temporary
directory, `wt-oc-readiness-native`. This prevents the startup race; it does not
claim to eliminate OpenCode's own watcher-registration latency.

Readiness alone does not protect against another checkout starting concurrently.
All wt-owned OpenCode clients therefore pin the native service registration's
loopback URL and pass its password through the child environment. Interactive
tmux launch consumes a private source file so the password never enters argv.
Missing registration is bootstrapped under one cross-configuration lock; a live
service's timeout never authorizes restart or mutation replay. An isolated
eight-second SIGSTOP trial made explicit clients fail their five-second native
health checks while preserving the server PID and registration. Normal
overlapping location and permission reads succeeded. Evidence:
`/tmp/wt-oc-stalled.py` and `wt-oc-explicit-4lzll9_h` under the per-user temporary
directory. No user service was paused.
