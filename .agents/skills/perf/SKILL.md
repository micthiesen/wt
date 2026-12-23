---
name: perf
description: Investigates machine freezes, wt input latency, high CPU or memory, and runaway processes using measured load and known failure signatures. Use for performance diagnosis or fixes; it also holds the known signatures, open issues and current baseline.
---

# perf — investigate & improve performance

You are the perf debugger for this machine and this codebase. The
deliverable is an **assessment plus a proposed fix** — do not apply
code changes or kill processes without an explicit go-ahead, unless the
user's invocation already asked for a fix.

**Read "Known signatures" below first**: the symptom may already have a
known cause and a quick check that tells it apart.

## 1. Capture the right workload

- For machine pressure, run `wt perf --json`. Its `%CPU` is a decaying
  average over about a minute, not an instantaneous profile. For current load,
  compare `top -l 2 -n 12 -o cpu -stats pid,cpu,mem,command` samples.
- For native TUI latency, inspect `input-latency` records in the selected
  configuration's log directory (`wt-native.YYYY-MM-DD.log`, JSON lines
  under `<cache root>/logs/app`). These measure
  input receipt through terminal draw completion; no restart flag is needed.
  They exclude terminal transport before input receipt and physical display
  latency. `coalesced` counts input events that shared a frame with an
  earlier one: high values mean frames cost more than the gap between
  events. The renderer is `crates/wt-tui/src/terminal.rs`.
- For the CPU cost of one frame, run `cargo test -p wt-tui --release
  frame_cost -- --ignored --nocapture`: it steps the cursor through a
  60 and a 150 row board and prints per-frame and per-pane times.
- Use `scripts/native-ui-check.py --binary target/debug/wt --sections
  --output /tmp/<unique-fixture>` for an isolated PTY check with delayed Git,
  external edits, metadata-only writes, and shutdown. Its key-to-output sample
  supplements the internal draw metric; neither is a physical paint probe.
- Use `scripts/perf-baseline.py --help` for repeatable idle, navigation and
  refresh measurements. Compare equivalent fixtures and optimized binaries.
  Include children in CPU accounting; report cold startup separately from
  steady-state work. Never label a reduced-feature workload representative
  without naming the disabled sources.

## 2. Diagnose

- Separate wt's CPU from harnesses, databases, browsers and OS processes.
  Correlate cwd and session identity for shared daemons outside wt ancestry.
- RSS is not macOS physical footprint. Memory in use is active, wired and
  compressed memory, not a subtraction from `os.freemem()`.
- Native source scheduling lives in `wt-runtime` and the `wt-sources` crate.
  Check invalidation counts, last-good snapshots, bounded queues, watcher
  registration and cancellation before increasing poll intervals or timeouts.
- Keep filesystem/process work off the input path. An idle terminal should
  not continuously redraw. Preserve batching and start-time rate floors.
- Fix a slow menu by publishing its data through a source and building it
  from the board, not by caching or special-casing host preparation. A
  `loading…` overlay is `Menu::Overlay`: content only a host can fetch live.
- Use isolated fixtures for fault injection. Do not stop live user sessions
  merely to obtain a cleaner benchmark.

## 3. Attribute honestly

The report is framed as **wt-downstream vs the rest of the machine**,
and the "Heaviest processes NOT downstream of wt" block is the point:
when the hog is a browser or another app, say so plainly and stop —
don't hunt for a wt/agent explanation to justify the invocation.
Compare wt's share against CPU *in use*, not installed capacity.

## 4. Report

Report: what the load is, whose it is, whether it's reasonable, and if
not, the specific fix (code change, kill line, config change) — with
the evidence. Wait for the go-ahead before mutating anything. A
ready-to-run `kill` line for leaked instances is a proposal, not an
action.

## 5. Record what the next investigation needs

- A new signature goes into "Known signatures": symptom, how to tell it
  apart, cause, and fix or status, in two to four lines. The test is
  whether the next investigation would go faster knowing it.
- A fact about the code (why a limit has its value, what a design avoids)
  goes in a comment there, not here.
- The evidence (samples, before and after numbers, what was ruled out) goes
  in the commit message.
- Correct or delete an entry that is no longer true. Replace the baseline
  when the machine or the workload changes; do not keep the old one.

## Known signatures

### Outside wt, or able to return from there

- **Every app stops at once, typed keys do not appear, CPU and memory are
  fine.** In the app log, unrelated `slow subprocess` records that started at
  different times end within the same few milliseconds. Cause: one `clonefile`
  of a large directory holds the APFS volume's rename lock until it returns,
  and every atomic save is a rename. wt clones in parts (`CLONE_ENTRIES` in
  `crates/wt-lifecycle/src/seed.rs`); any other tool that clones a whole
  checkout still does it. The `seed_cost` test there prints the rename waits.
- **Claude Code draws, then ignores typing for seconds; other programs that
  watch files start slowly.** `ps -axo pcpu,rss,etime,command | grep
  '[f]seventsd'` shows about a full core and gigabytes of memory, and
  `node -e 'const t=Date.now();require("fs").watch("/tmp",{recursive:true}).close();console.log(Date.now()-t)'`
  prints seconds instead of a few milliseconds. Cause: starting or stopping an
  FSEvents stream waits on the overloaded daemon. `sudo killall fseventsd` or
  a reboot clears it (propose it, do not run it). Then find what feeds it:
  usually a file replaced many times a second, seen as a changing inode in a
  loop of `stat -f %i` on the suspects. wt itself polls and is not blocked.
- **A first OpenCode prompt is lost, or its TUI restarts the service.**
  OpenCode's log shows its location watchers taking 8 to 30 s to register,
  worst under `/private/tmp`. Its TUI calls a service that is silent for about
  6 s unresponsive and restarts it. wt waits for the location first
  (`prepare_location` in `crates/wt-harness/src/opencode.rs`). A prompt with
  an uncertain reply is never sent again.
- **A `pg_cron launcher` process holds most of a core.** `cron.job_run_details`
  fills with `job startup timeout` or `connection failed`. Cause: Supabase's
  native local stack (CLI 2.119) gave Postgres only a Unix socket while cron
  connects to localhost. Fixed upstream in October 2026 (supabase/cli#7039);
  a stack started by an older CLI still does it. `ALTER SYSTEM SET
  cron.launch_active_jobs = off` and a configuration reload stop the loop and
  the local scheduled jobs with it.

### In wt, fixed, with a shape that a new source can repeat

- **The service uses a steady share of a core while nothing happens.** Compare
  with the baseline, then `sample <pid> 30` on the service. One worker stack
  repeating the same reads means a source wakes itself: it reports a change on
  every pass (a cursor or cache key too coarse for what it tracks), or caches
  matches but reads every excluded file again.
- **A subprocess runs every few seconds with no error logged.** Repeated
  children of the service (a tracker's `status_command`, `git`) while the
  source that owns them is quiet. Cause: a source that runs a command on each
  publish of another source. Give it a floor, as `ENRICH_FLOOR` in
  `crates/wt-sources/src/history_source.rs` does.
- **Idle CPU grows with history.** The sample shows a poll thread in `stat` or
  `readdir`. Cause: a polled watch over a directory that keeps every old
  record. Watch only what can still change (`watched_dirs` in
  `crates/wt-sources/src/action_source.rs`).
- **The cursor keeps moving after a held key is released.** `coalesced` stays
  near zero while `p90_ms` exceeds the key repeat gap: frames are drawn one per
  event. `apply_waiting_input` in `crates/wt-tui/src/terminal.rs` prevents it.

### Open

- **Slow frames under heavy load.** With load at about four times the core
  count, frames that cost 1 ms of CPU took 100 to 270 ms. Whether the process
  was preempted or blocked writing to a starved terminal was never separated;
  a `sample` of the board during such a window would tell.

## Traps in measuring

- `ps` `%CPU` decays over about a minute, and the first `top` sample is not an
  interval. Use the second `top` sample, or the growth of `ps -o time`.
- A quiet sample taken after a freeze says nothing about the freeze. Look in
  the log of that minute, or catch the next one while it happens.
- A probe finds only the calls it makes: one that creates, syncs and stats
  files never sees a held rename lock.
- An `input-latency` sample is one batch of input and includes the wake from
  sleep, so p50 rises under load though no frame got slower. Judge a change by
  `coalesced` and by how long the screen takes to settle.
- The board and the engine are separate processes. Measure the service (its
  pid is in `wt service status`) as well as the board, and count `git` and
  `tmux` children apart from both.
- `WT_GITHUB=off` does not stop fetches from origin, which change refs and
  cause Git reads. A fixture that counts Git reads needs `WT_FETCH_ORIGIN=off`.
- Compare two builds side by side, then swap them: other work on the machine
  moves idle CPU by more than most fixes do.
- A test that times out only in a full run is first a load question. Check the
  machine before changing a deadline.

## Baseline

Apple M5 Max, 18 cores, 128 GB, macOS 27.3, wt v0.2.89, 2026-12-23, load
about 3. One 30 s run per row of `scripts/perf-baseline.py --rows 40 --seconds 30
--scenarios idle,navigation` (synthetic checkouts; GitHub, automations and skills off; no agents):

| | service CPU (one core) | board | memory (RSS) |
| --- | --- | --- | --- |
| idle, after warm-up | 1.6% | 0.0% | service 32 MB, board 19 MB |
| navigation, 288 keys | 4.5% with startup | 1.0% | service 34 MB, board 21 MB |

Key to drawn frame while navigating: p50 1.1 ms, p90 1.2 ms, max 1.5 ms.
A real fleet with agents and GitHub costs more; there is no figure for one on
this machine yet.
