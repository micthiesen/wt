# GitHub webhooks

The optional events listener uses a repository webhook to refresh the same batched GitHub query used by wt. It does not build pull request state from webhook payloads. A signed delivery is only a signal to fetch current state through the user's existing `gh` authentication.

Without `[github.events]`, wt uses its normal GitHub refresh backstop and no listener runs. With it, the listener runs inside the wt service, or inside an open board when the service is off (see [Where the listener runs](#where-the-listener-runs)).

## Setup

Add an events section to the active wt configuration:

```toml
[github.events]
host = "127.0.0.1"
port = 8765
secret_file = "~/.config/wt/github-webhook-secret"
```

Then run:

```sh
wt events secret   # create a private secret file, if it does not exist
wt events start    # make sure the wt service, which hosts the listener, runs
wt events status
```

`wt events secret` does not replace an existing secret. If `secret_file` is not configured, it prints a new secret for you to add as `secret` under `[github.events]`. Secret files are created with owner-only permissions.

Configure a GitHub repository webhook to send `application/json` to `https://<your-domain>/webhook`, forwarding to the configured host and port. Select `pull_request`, `pull_request_review`, `pull_request_review_thread`, `issue_comment`, `check_suite`, `check_run`, `status`, `merge_group`, and `push`. A reverse proxy or tunnel can expose the HTTPS endpoint. If another machine must reach the listener, bind to a trusted LAN address; the HMAC secret is the request authentication boundary.

The daemon accepts only the configured event types, limits the request body to 5 MiB, bounds concurrent requests and queued deliveries, and rejects requests whose `X-Hub-Signature-256` does not match the raw request body. HMAC verification uses a constant-time tag check. When its bounded queue fills, it coalesces overflow into one conservative refresh signal instead of retaining more request bodies.

## Files and freshness

The daemon writes four files under `<cache_root>/events/`:

- `github.json` contains the camelCase GitHub snapshot, covered branches, Unix-millisecond `updatedAt` (when the write finished), `fetchStartedAtMs` (when the GitHub read started), the writer's `writerSha`, `schema` (the snapshot format, `wt_events::SNAPSHOT_SCHEMA`) and `schemaWriterSha` (the build that wrote `schema`; the format counts as known only while it equals `writerSha`), `repository` (the repository and configuration it was written for; a reader for anything else ignores it), `rateLimit` (the GraphQL budget after that read: `limit`, `remaining`, `cost`, `resetAtMs`; absent when GitHub reported none; when GitHub is counting the token in more than one window, the one with the least left, with all of them in `rateWindows`), and `nextFetchAtMs` (the start of the last read of every branch plus the interval its budget asks for: the daemon starts no read of every branch before then). After a [scoped read](#scoped-reads) `fetchStartedAtMs` is still the start of the last read of every branch, `sweptAtMs` is when that read finished, and `branchReads` maps each branch read again since to the start of its own read. A pull request whose latest removal from the merge queue GitHub recorded carries `queueRemoval`: `reason` (GitHub's own word, empty when it gave none), `atMs` and `beforeCommitOid`. It stays on the pull request after a later enqueue.
- `github.touch` changes after a successful snapshot so an active TUI can notice fresh data.
- `reviews.touch` changes when a delivery may have changed which pull requests ask for your review: a review requested or withdrawn, a pull request closed or reopened, or a person's (not a bot's) review submitted. The daemon reads nothing for it, since those pull requests are mostly other people's. The board's review list, which otherwise refreshes every `backstop_poll_ms`, reads again 3 seconds and 30 seconds after the change (the list is a GitHub search, whose index can trail the delivery), one search request each; deliveries that arrive during those two reads cause one more pair, not one each.
- `state.json` contains daemon PID, port, build (`writerSha`), version (`writerVersion`), start/event/fetch timestamps, accepted event count, and the most recent refresh error. The PID stays in the file after the daemon exits. On macOS wt treats it as the daemon only while that process started no later than the recorded start time, so a PID reused by an unrelated process does not read as a running daemon or block `restart`, `reconcile` and `uninstall`.

`wt events status` displays the version and build recorded by the daemon itself,
which can differ from the CLI inspecting it. Older daemons that do not record a
version show `unknown`. The version is bound to `writerVersionSha`, so a rollback
that preserves unknown fields cannot report a leftover version from another build.
When stopped, these fields describe the last recorded run.
A `budget` line shows what wt already read of the token's budget: the newest
reading of each window still open, from the daemon's snapshot, the board's
last read and the read `wt wait` and display commands share, each with the
points left, the minutes until the reset and the reading's age. `account`,
the login GitHub reports for the token that `gh` uses in the main clone, is
always printed: from `github-account.json` in the cache root while the
recorded readings are of windows GitHub showed for that login, and otherwise
by asking GitHub, which rewrites the file. When no recorded window is still
open, the command asks GitHub and `budget now` lists every budget window it
is counting that token against at that moment (see
[GraphQL budget](#graphql-budget)). That costs one REST request
for the login and six GraphQL queries for `rateLimit` alone, which cost no
points. `wt doctor` always asks, and prints the two as `github account` and
`github budget now`. Under the
`snapshot` line, `snapshot format differs; live GitHub reads will be used until
refreshed` means the file is not in this build's schema, and `snapshot from
another build; commands that print use it, the board reads GitHub itself` means
it is in this schema but another build's daemon wrote it.

These files are separate from the SQLite query cache. A successful snapshot replaces the previous snapshot atomically. A failed branch inventory or GitHub query leaves the last good snapshot in place and records the error. Cache reads are size-bounded; malformed snapshots are ignored, and malformed daemon state is reported as unreadable rather than treated as proof that no daemon exists.

Snapshots include local worktree branches, each local worktree's recorded [other branches](cli.md#one-pr-per-worktree) (the same set the TUI's GitHub read asks for, so the snapshot covers it), and configured remote worker branches. An unavailable remote inventory keeps its last known branch set and makes event relevance unknown, so a branch-scoped event is not discarded on incomplete information. A delivery causes a read when it concerns one of those branches: a pull request or review delivery whose head, or whose base when that is not the trunk, is one; a check or status delivery that names one; a push to one, or to the trunk. Merge-queue deliveries (a `merge_group`, or a pull request entering or leaving the queue), deliveries that do not name their branches, and a `status` that lists ten branches or the trunk always cause one. Anything else, such as another person's pull request, is dropped without a read, so what the board shows of it waits for the periodic refresh. A push to a kept-fresh base or the production branch that is none of the above reads nothing from GitHub and fetches origin at once, so a promotion shows within seconds. Plain issue comments are ignored; pull request comments are not.

The scheduler coalesces bursts for 1.5 seconds and enforces a 10-second minimum between fetch starts. The floor is measured from the prior fetch start, so a slow query consumes part of the interval. Continuous webhook traffic cannot postpone a pending fetch indefinitely. A `check_run` or `check_suite` delivery that only reports a run created or requested again, and a `status` delivery in state `pending`, wait behind a 45-second floor instead: they are most of a busy repository's deliveries and change nothing but an in-progress badge, which may therefore lag by up to 45 seconds. Completed checks and statuses, and every pull request, review, merge-queue and push delivery, keep the 10-second floor, and one of them arriving while a progress delivery waits is fetched on that floor. If the bounded request queue fills, one coalesced refresh, a read of every branch, preserves correctness. While GitHub reads fail, the floor doubles with each consecutive failure up to 5 minutes, so an outage's steady stream of CI deliveries does not turn into a retry loop that earns a secondary rate limit. A rate-limited GraphQL reply names its reset in its response headers (`x-ratelimit-reset` with nothing remaining, or `retry-after` for a secondary limit), which wt reads from the HTTPS reply (with `gh api --include` when it reads through `gh`), and the daemon waits until just past that; when the reply names no time, the floor moves straight to 5 minutes. The first successful read restores the normal floor. The read of pull requests that watches wait on outside the fleet uses the same spacing instead of asking again every minute. A failure that repeats is logged once, with the wait before the next read, and again only when the error changes or after a successful read; the logged and stored error keeps only a failed reply's `errors[]` messages, each once, capped at 500 characters. A failed refresh (worktree inventory, GitHub read or snapshot write) is retried on that floor without waiting for another delivery, so a daemon started before the network is up publishes its first snapshot on its own.

The TUI uses a cached snapshot only when it has the current build stamp, is no more than 90 seconds old, and covers every requested branch. Otherwise it performs its normal GitHub fetch. The periodic refresh remains the recovery path for missed webhook deliveries. A daemon snapshot counts as observed when its GitHub read *started*, so a read that began before one of your writes can never confirm that write; a snapshot without `fetchStartedAtMs` can be shown but never confirms a pending change. After an accepted GitHub write, wt reads the written pull request's branch directly: one batched request for the branches written since the last read, plus the usual review-thread follow-ups. It merges that branch's pull request and its own merge-queue entry into the shown data and stamps only that branch, and the rows showing it, as newer. Other branches' queue entries, and whether the queue was read whole, stay as the last read of every branch left them. It reads every branch instead when the shown data does not cover the current branch set or the written branch. A daemon snapshot whose read of that branch began before the branch read does not replace the branch's answer or its merge-queue entry. A branch read that the rate floor postpones does not cancel a postponed read of every branch; each runs when its own time comes. While one of its writes is unconfirmed, wt repeats the branch read every 5 seconds, within the rate floor. A daemon snapshot whose read started before the latest direct read of every branch never replaces it: when the branch set changed, only the new branches' entries come from the snapshot, and the combined data is stamped with the snapshot's older start. An accepted GitHub change normally waits 30 seconds for a read to show it; while no read that started after the write has finished (the rate floor deferred it, or it is slow), it waits up to 120 seconds.

## Scoped reads

A `check_run`, `check_suite` or `status` delivery changes only the checks of the branches it names, so the daemon reads just those branches (one request, 1 point, or 2 when a named pull request has unresolved review threads to attribute) and merges the answer into its last read of every branch. A branch the scoped read found no pull request for loses its entry; no other branch is touched. Every read returns the repository's merge queue, so the snapshot always carries the newest one.

Every other delivery reads every branch, as before: a pull request, review, push or merge queue delivery can move other pull requests, and those deliveries are also what follows this host's own writes. A scoped read is taken only when all of this holds, and otherwise the read covers every branch:

- every delivery waiting on the read is a check or status delivery whose branches are known worktree branches, at most 8 of them (one request);
- the daemon's last read of every branch covered exactly the branches it would ask about now, and started less than 45 seconds ago, so a reader's 90-second rule never ages out between two reads of every branch while deliveries keep arriving;
- the previous read did not fail. A failed scoped read merges and writes nothing, and the retry reads every branch.

A scoped write does not make the snapshot newer than its oldest part. `fetchStartedAtMs`, the stamp that decides whether a read can confirm one of your writes, stays at the start of the last read of every branch, so nothing is confirmed earlier than before. A reader ages the snapshot from `sweptAtMs`, not from the write. In the TUI, a snapshot whose read of every branch started before the latest direct read still never replaces that read, with one addition: a branch in `branchReads` whose scoped read started after the direct read takes the daemon's newer answer, and the result keeps the direct read's stamp. `wt wait`, `wt fleet` and the other snapshot readers see a scoped answer as soon as it is written.

With 48 branches a read of every branch is 6 requests plus the author read, 7 points; while check deliveries flow at the 10-second floor that was about 31 points every 45 seconds, and is now one such read and up to four scoped ones, about 11.

## GraphQL budget

GitHub charges GraphQL reads in points (5,000 an hour for a user token, shared with every other client of that token) at one point per hundred requests, counting one request per connection per parent node. The batched query asks, for each branch, the two newest pull requests with their review requests, last commit and its check contexts, review threads, comments, reviews and latest merge-queue removal: 15 requests a branch, so a chunk of 8 branches (121 requests with the merge queue) costs 1 point and 37 branches cost 5. It does not ask who opened each review thread, because one nested connection per thread (50 threads on each of 2 pull requests) was 100 of the former 113 requests a branch, 9 points a chunk and 42 for those 37 branches. When a selected pull request has unresolved threads, one follow-up query reads their first comment's author by thread ID, up to 100 threads a point, and only for those threads. A follow-up that fails, or omits a thread, fails the whole read like a missing chunk does. A thread that comes back `null` (deleted between the two requests, or unreadable) is different: the follow-up is retried like any transient chunk failure, and if the last attempt still has no thread, the read succeeds with that one thread's author unknown, so it counts as unresolved but as neither a person's nor the review bot's.

The batched query reads the first 50 review threads of a pull request and asks whether more follow. Only for a selected, open pull request that says so, a follow-up query reads the rest by cursor, 100 threads a page and up to 20 such pull requests a request, before the author read, so later threads are counted and attributed like the first 50. It stops at 300 threads a pull request. While threads are left unread (past that cap, or after a page that could not be read), a review bot that has finished with no finding among the threads read is shown as pending, not clean: a pull request with more than 300 review threads never reads as review-bot clean, so `wt wait reviewed` does not fire for it, and its row is marked as needing attention. This follow-up refines an answer the batched query already gave, so unlike a chunk or the author read it does not fail the whole read: when a page cannot be read (after the usual transient retries) or the pull request has more than 300 threads, the read succeeds and that pull request's thread counts are lower bounds, marked `unresolvedThreadsMore` in the snapshot and `unresolved_threads_more` in `wt fleet --json`. A rate limit or a cancellation still fails the read, so pacing sees it. The pages' cost is added to the read's cost like every other request.

Every such query also asks `rateLimit { cost remaining resetAt limit }`, and the read reports the points it spent over all its requests with what is left.

Reads go over one in-process HTTPS client, authenticated with the token `gh auth token` prints for the repository's host (asked again after 5 minutes). The chunks and follow-ups of one read run in parallel, up to 8 requests at once. wt reads through `gh` instead, 4 chunks at once, when it has no usable token or API host, and when the API cannot be reached over HTTPS before it has ever answered; it then stays on `gh` for 5 minutes and logs `GitHub API unreachable over HTTPS; reading through gh`. Writes always go through `gh`.

GitHub counts one token's GraphQL requests against more than one window at a time. Each has its own `resetAt` and its own count, each reply reports only the window that counted it, and requests are not spread evenly: in one measurement three quarters of the replies and five sixths of the points belonged to one window, while `gh api rate_limit` only ever showed the other. The window with the least left is the one that refuses requests first, so that is the reading wt keeps: a read reports the lowest `remaining` among the open windows its requests saw, and the daemon and the TUI remember each window's lowest reading until it resets, so a later read that happens to see only the roomier window does not hide the other. A window's count only falls until its reset, so a remembered reading is an upper bound.

wt uses the budget three ways:

- **Pacing.** After a successful read, the minimum interval before the next background read becomes the larger of its normal floor and `cost × time to reset × 2 ÷ spendable`, where spendable is what remains above a reserve of a quarter of the limit. The reserve is for agents working through the same token; the factor of 2 is because wt learns what they spent only at its next read. A full budget leaves the 10-second floor alone; as an hour gets busy the interval grows instead of the budget running out. The interval never exceeds the time to the reset or 15 minutes, whichever is sooner, so with only the reserve left background reads continue at one per 15 minutes instead of stopping until the reset. The interval is still measured from the prior fetch start. A reply without `rateLimit` (rate limiting switched off on GitHub Enterprise), a window already reset, or a reset more than 65 minutes away leaves the floor unchanged.
- **Who is paced.** The events daemon, the engine's own background reads (its backstop, and reads after the daemon's snapshot ages out), and the read `wt wait` processes share. A read the user caused is not: the one after an accepted GitHub write and a hard refresh (`Ctrl+R`) ignore the budget's interval and may start up to 10 seconds ahead of the sustained rate of one read per 10 seconds, which the reads after it give back, so at most two reads start close together. `wt doctor` and merge arming always read live. Removal reads live where a command plans it: `wt rm`, `wt clean` and the cleanup automations make their own GitHub read. In the TUI the cleanup menu is built from board data, and confirming a removal does not read pull request state again: the host plans with its confirmed GitHub data, which can be an events-daemon snapshot of any age, and a merged pull request counts only for the exact HEAD it merged, or for a HEAD that holds only copies of that head, which never un-merges. What the commit does read live is everything else: the base tip origin advertises, the checkout's hazards and removal revision (rechecked under the removal lock), and one GitHub read for the worktree's [other branches](cli.md#one-pr-per-worktree) whose recorded answer is open, unknown or over ten minutes old. When such a read in the TUI is refused for the rate limit, its background reads wait for the reset the reply names, or 5 minutes when it names none. A refusal that names its reset holds the reads the user caused too, until just past the reset, or for 5 minutes when the reset is more than 65 minutes away; a successful read ends the hold. For a fire of a rule whose GitHub evidence can lapse, the automation engine asks the board's GitHub lane, at most every 5 seconds, to keep its read of every branch under 60 seconds old, in two bounded cases: while the fire is in its settle window, for at most 10 consecutive minutes per queue episode, and for the first 3 minutes after anything else starts holding it (a busy session, an unmet requirement, a full slot, a cooldown, a backoff). A fire held for hours therefore costs about three reads; when the hold lifts it returns with the next read that happens anyway and is covered again through its settle window. The lane serves a newer daemon snapshot if there is one and otherwise reads every branch as a paced background read, which stays owed while the floor, the budget or a rate limit postpones it. A held `wt.merged` or `stack.parent_merged` fire asks for nothing, because a merge counts at any age. Without a held fire the cadence is unchanged.
- **Visibility.** The TUI header shows `gh 12% left (23m)` in the warning color once less than a quarter of the budget is left, and nothing otherwise. Each read logs one `GitHub fetch` line at `info` with `branches`, `requests`, `cost`, `remaining`, `limit`, `elapsed_ms`, `transport` (`https` or `gh`), `role` (the subcommand of the process that read: `events` for the listener, `service` for the engine in the wt service, `tui` for a board running the engine in-process, `wait`, `doctor` and so on) and `pid`, so the app log can be counted to see what spent the budget and who. The TUI also logs `slow GitHub read` with `started_at` (UTC) for a direct read that took 15 seconds or more; an ordinary read of a few dozen branches takes six to ten.

`wt fleet`, `wt ls` and the landing that `wt owed`, `wt status` and the listings print only display pull request state, so they use the daemon's snapshot when it is in this build's snapshot schema (whichever release build wrote it; a development build on either side requires the same build), names the same repository, is no more than 90 seconds old and covers every asked branch. Unlike the TUI, they also use it when it is older but the budget is holding the next read back. That is the case until 30 seconds past `nextFetchAtMs` (`GitHub reads are paced, using data N min old`), and after that while the snapshot's budget is down to the reserve in a window that has not reset (`GitHub budget low, using data N min old`). Otherwise they use a GitHub read some wt process saved within 90 seconds that covers every asked branch (the board's last read, or the shared read in `wait-github-<repo_id>.json`), and only then read GitHub. That read is saved to the shared file only when it is at least as wide as the stored read and as what waits asked about in the last five minutes, and only when the `wait-github` lock is free. The board's saved read is used only when it records when it was observed. A printed landing rereads Git only for rows with a merged pull request in GitHub's answer. `wt fleet` prints that line, or the snapshot's age in seconds, under the table and carries `pr_snapshot_age_seconds` on each live row of `--json` (`null` for a live read; a row whose branch a newer shared `wt wait` read covers carries that read's age); `wt ls` prints the line on stderr; the landing readers print nothing extra. A held snapshot is shown and never recorded: `wt fleet` does not write other-branch answers from it, and `wt done` and `wt status verified`, which close or refuse by the landing, keep the 90-second rule. `wt wait` takes a paced snapshot the way it takes its own paced answer: past 90 seconds it proves only merges, and the rest reads `unknown` until the time in `nextFetchAtMs`.

## Where the listener runs

The listener is part of the repository's engine. With the wt service enabled
([`wt service`](cli.md#wt-service-sub)) it runs as a task inside the service
whenever `[github.events]` is configured, so it is up while the service is,
with or without a board open. With the service off (`[service] enabled =
false`) the per-user launch agent
`~/Library/LaunchAgents/com.wt.events.plist`, when installed, still hosts it
as it did before the service, so webhooks keep arriving with no board open;
without one, each board that runs the engine in-process hosts it while it is
open, and a board never binds the port while the agent is loaded (it
checks again every minute). A second process that cannot bind
the port (another in-process board, or `wt events serve`) logs that once,
retries every minute, and meanwhile reads the first one's snapshot. Either
way it writes the same files under `<cache_root>/events/`, its GitHub reads
keep the log role `events`, and `state.json` records the hosting process's
pid. It stops with the engine, gracefully within 5 seconds.

`wt events status` says who hosts it: `running, hosted by the wt service
(pid N)`, `running, hosted by pid N` (an in-process board or `wt events
serve`), or why nothing does. A `listener build stale` line means the
process hosting it runs a build other than the installed one; `wt events
restart` restarts the service in place.

With the service enabled the agent commands work on the service:

| command | what it does now |
|---|---|
| `wt events install` | retires the legacy launch agent (below), creates a webhook secret when none is configured, and explains that the listener runs inside the wt service |
| `wt events uninstall` | retires the legacy launch agent |
| `wt events start` | makes sure the wt service runs (and with it the listener) |
| `wt events restart` | restarts the wt service in place, and with it the listener |
| `wt events stop` | explains that the listener stops with the service (`wt service stop`) and exits 1 |
| `wt events serve` | runs the listener in the foreground, as a diagnostic or under another service manager; it exits on SIGTERM/SIGINT |

With the service disabled they operate the launch agent as before the
service: `install` writes the plist (which runs the stable launcher with
`events serve`) and creates a secret when none is configured, `start` and
`stop` load and unload it, `restart` unloads it, rewrites the plist,
reloads it and waits for a daemon on the installed build, and `uninstall`
unloads and removes it. Each needs the ownership proof below and leaves a
foreign agent alone.

### Moving off the launch agent

Releases before the service ran the listener as a per-user launchd agent,
`~/Library/LaunchAgents/com.wt.events.plist`. Once this repository's wt
service is enabled, the engine retires it before it binds the port, and so
do `wt events install`, `wt events uninstall` and the reconcile step every
install runs (`wt service reconcile`, see [updates.md](updates.md)). With the
service disabled nothing retires it: the reconcile step instead moves an
owned agent whose daemon runs another build onto the installed build
(unload, rewrite, reload, wait for the new daemon), as the previous
release's `wt events reconcile` did. Retiring needs the same ownership proof as before:
the plist's config selectors and log paths must show that it serves the
active repository. The selectors are compared as resolved: an empty
`WT_REPO_CONFIG` (the daemon discovers its config itself) matches whenever the
global config and the events log paths do, since those paths are keyed by
repository identity. An owned agent is unloaded under the per-user events
lock, and its plist is removed only after launchd no longer lists the job and
every pid it or `state.json` recorded has exited. A failed or unconfirmed
unload leaves the plist in place and says so. A foreign or unidentifiable
agent is left alone: the engine logs it and keeps retrying the bind, and
`install`/`uninstall` exit non-zero naming the plist. A pid in `state.json`
counts as the daemon only while that process started no later than the
recorded start time, so a reused pid does not block retirement.

On a machine with the agent installed and boards of the previous release
open, an update goes like this: the new build's `wt service reconcile`
retires the agent when the service is enabled (its listener stops) and
restarts any wt service of this install in place on the new build, which
binds the port; with the service disabled it reloads the agent on the new
build instead. Boards of the
previous release, which run the engine in-process, keep working without a
listener until they are restarted; the board's normal GitHub refresh covers
the gap.

The daemon starts an origin fetch beside a GitHub query, one at a time, only when something since the last fetch could have moved origin's refs: its first refresh, a `push` or `merge_group` delivery, a `pull_request` delivery other than label, assignment, review-request, draft, lock, milestone, auto-merge or merge-queue changes, and a coalesced queue overflow. Check, status, review and comment deliveries refresh GitHub without fetching origin. A push to a `keep_fresh` or `production` branch that no worktree is on does the reverse: it fetches origin at once and causes no GitHub read (before wt 0.2.3 it was dropped, and a promotion showed only at the next periodic fetch, up to 10 minutes later). The GitHub query and the snapshot do not wait for the fetch. A ref-changing delivery that arrives during a fetch gets its own fetch when that one ends; after a failed fetch the request is kept and retried at the next refresh. The log records each origin fetch once at `info` (trigger `events daemon`) with how long it took, including any wait for a fetch already in progress; the delivery that prompted it is logged at `debug`. A failed `git fetch origin --prune` is logged and does not prevent the GitHub refresh. The fetch is the repository's shared one, so it also fast-forwards the local trunk and `keep_fresh` branches where that is safe; this is what makes a promotion's `branch.advanced` automation follow the push by seconds.
