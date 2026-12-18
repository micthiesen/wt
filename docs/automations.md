# Automations

`[[automations]]` bindings run an action (or a built-in flow) automatically when a condition holds for a worktree — CI failed, a review requested changes, a stack parent merged. Nothing is automated by default; the section is strictly opt-in. Config fields and examples: [configuration.md](configuration.md#automations--optional-strictly-opt-in).

This page explains the runtime semantics — what "fires", when, and why it won't fire twice. The native implementation keeps pure condition evaluation and the durable fire ledger in `wt-automations`, tracked action execution in `wt-actions`, and source preparation in `wt-sources` and dispatch in `wt-ops`. The engine runs in the [wt service](service.md), so rules and watches are evaluated whenever the service runs, with or without a board open; a board run with `WT_SERVICE=off` runs it itself and evaluates only while open.

The native evaluator is deliberately I/O-free. Its caller supplies one source snapshot, including the per-session GitHub freshness bit, lifecycle clean-candidate evidence, local-day bucket, current pause flags, branch watermarks, and frozen template values. The durable ledger then serializes dispatch claims with a sibling file lock and atomic replacement while retaining fields it does not understand. A dispatched durable prompt whose send reply is lost becomes `ambiguous` and is never blindly replayed. The file is compact JSON. Fire keys are kept for 30 days; an entry in a known ended state keeps its outcome and drops `owner`, `kind` and `breakerReserved`, which are read only for a claim still in flight.

## Level-triggered, ledger-deduped

Rules are **level conditions, not edge events**. On every evaluation pass the engine re-derives "does this trigger hold for this worktree right now?" from the same row state the TUI renders. Firing once-per-instance comes from a persistent ledger of *fire keys* (`automations.json` in the repository's cache root), not from watching transitions — so an engine restart can't replay a fire, and a missed edge can't lose one.

Fire keys embed the PR's head SHA where relevant: a new push produces a new key (the same failure on new code fires again), while re-evaluating the same failed state does nothing.

## Triggers

| trigger | holds when |
|---|---|
| `wt.created` | a successfully completed worktree creation has a recorded creation timestamp. The rule is opt-in and does not backfill older worktrees without that timestamp. External bookkeeping shell actions may run while the harness is busy; removed worktrees and per-worktree pauses still suppress the fire |
| `pr.checks.failed` | the open PR's checks rollup is failing. A [`gate`](configuration.md#review_bot--the-bot-review-track) review bot's failed check is part of it only while none of the bot's findings is open; with one open, the failure is `review_bot.unresolved`'s |
| `review_bot.unresolved` | the configured [`[review_bot]`](configuration.md#review_bot--the-bot-review-track) has unresolved findings — unresolved threads or unticked checklist boxes, per `unresolved_via` |
| `review.changes_requested` | a human review requested changes |
| `pr.conflict` | the merge-tree probe says the branch conflicts with its effective base |
| `pr.merge_dropped` | wt armed the PR's merge (`wt merge`, the TUI's arm or ship, or the retry that arms once checks report) and GitHub no longer holds it: the PR is still OPEN with no auto-merge request and no merge-queue entry. The queue evicted it or GitHub turned auto-merge off (a failed check, a conflict, a new push), which GitHub tells nobody. Needs fresh GitHub data whose merge-queue read was complete; a partial queue read is not proof that the PR left it. It also needs GitHub to have been seen holding the merge once, in a read made after the arming (auto-merge requested or the PR in the queue); wt records that sighting on the arming, and an arming never seen held does not fire. Builds older than v0.1.73 cancel a merge without clearing wt's record of it, and sessions stay pinned to the build that started them, so **an arm cancelled by such a build may fire once**. The record of the arming is cleared by `wt merge --cancel` or the TUI's disarm, when the branch lands, when the PR closes and when the worktree is removed, so none of those fire. It does not fire while the status carries a [`--blocked-on` gate](owed.md#items) either: the gate says not yet, and the fire is kept for when the gate clears. See [Recovering a dropped merge](#recovering-a-dropped-merge) for the rule to pair it with. The fire key carries the arming's timestamp: **one arming fires at most once**, and arming again is a new merge that may be dropped again. The detail says what was observed (`#123 left the merge queue` / `auto-merge was dropped on #123`) and the likely cause when the row already shows one (failing checks, a conflict, commits pushed after the arming). The arm reply can arrive before GitHub's read shows the queue entry, so wt ignores GitHub's answer for the first 90 seconds after an arming, and the default 120-second settle rides out the rest; a lower `settle_seconds` does not shorten the 90 seconds. |
| `wt.merged` | a non-stacked worktree's branch landed (merged / upstream gone / PR merged — the same set the `c` clean sweep uses). A branch with no commits of its own never counts as landed, however contained it looks — see the landed-work guard in the lifecycle service. Rules running `builtin:close-issue`, `builtin:delete-branch`, or a shell action declared `external = true` also evaluate stack members — those runs never touch the worktree, so the clean-vs-restack race the exclusion protects against doesn't apply. An `external = true` shell action also fires for a worktree that is retained rather than cleanable (an owed `--verify-in-*` check, local changes) once fresh GitHub data shows its PR merged: a tracker update is about the landing, not the checkout |
| `stack.parent_merged` | a stack (worktrees chained by their recorded fork bases — see [stacked-prs.md](stacked-prs.md)) has a merged member with open members stacked on it |
| `status.verification_due` | an owed [post-merge check](owed.md#items) has come due: a `--verify-in-staging` check once the branch lands on base, a `--verify-in-production` check once the landing reaches `[branch] production` (proved from Git: HEAD, or the exact merge commit of the PR merged at HEAD, is contained in the production branch; without a separate production branch, the base landing). When the check's stage has an [`[environments]` deploy probe](configuration.md#environmentsstaging-and-environmentsproduction-optional-deploy-probes), it comes due only once that stage is also running the landing: the same commit is contained in the commit the probe last reported. A stage whose probe has not answered yet is not deployed. A worktree can owe a check in each stage, and each fires on its own. Fires **once per obligation**: the key is `<rule>:verify:<slug>:<stage>:<hash of the steps>`, with the check's not-before time appended only when it has one (so a check put off with `wt done <stage> --again <time>` fires again then, and checks delivered before that existed do not), not the assertion time, so the run's own `needs-human` or `needs-testing` re-assertion after a failure does not rerun it; new steps are a new check. Re-owing identical steps on the same worktree does not fire again while the ledger remembers the key (30 days); after that an obligation still owed fires once more. Settle defaults to **600 seconds**, the delay before the run starts: deploys lag merges, and a run that starts after the deploy has likely finished confirms it once instead of polling for it. With a deploy probe for both stages (`[environments.staging]` and `[environments.production]`) the trigger already waited for the deploy, so the default is **30 seconds**; with one probe or none it stays 600. Set `settle_seconds` to tune it. The PR-merged leg of "landed" is gated on GitHub freshness. Pair it with a session action whose prompt confirms the deploy for the stage before running the steps |
| `status.verification_overdue` | the branch has LANDED, still owes a [`--verify-in-*`](owed.md#items) check that has come due (a production check waits for its promotion, as above), and has owed it for longer than the rule's `after_days` (default 2). Due here means the Git landing alone, even with a deploy probe: a probe that stopped answering must not hide a check owed for days. **The one trigger here that fires repeatedly**: its fire key carries the local day, so it re-fires once a day until the check is closed (`wt done <stage> -m`, `wt status verified -m`). It is judged per stage, and a check put off with `--again` is not overdue before its time. One reminder a day covers the row, and its detail names every overdue check: `still owes the check in <stage>: <steps>`, joined with `; `. That is deliberate and is not the echo problem the `by` stamp exists for — a daily reminder is only noise when the recipient can clear it by writing something, and nothing clears this except the check actually happening. Mostly local (state database + merged/gone), but the PR-merged leg of "landed" is gated on GitHub freshness so a boot-stale cache cannot nag about a merge it has not confirmed. Settle defaults to 0: the condition is days old by the time it holds, so a window measured in minutes would only delay a reminder that is already late |
| `branch.advanced` | a watched branch's tip MOVED. **Fleet-level: it targets no worktree**, which is the whole point — by the time a release branch advances, the worktrees whose work is in that range have been swept, so there is no row to key a per-row condition against. Requires `branch = "<name>"`, which must be `[branch] base` or in `[branch] keep_fresh` (the loader refuses otherwise: nothing else advances a local head, so watching one wt never fetches is a rule that can never fire, and a rule that never fires is indistinguishable from a working one). The run launches in the **main clone** with `{{branch}}`, `{{from}}` and `{{to}}`; walking the range is the run's job. Its action's `requires` are judged against no worktree, so a row requirement such as `pr` or `issue.tracker` can never hold there and skips the fire. **First sight fires nothing** — with no recorded tip there is no range, and reading an absent watermark as "everything up to here" would fire once across the branch's entire history. wt records the tip and waits for the next move. The watermark advances only on DISPATCH, so a declined launch keeps its range instead of dropping it. The per-worktree breaker does not apply to this fleet trigger: each tip is a distinct event, and no worktree condition can clear its breaker |
| `stage.deployed` | a stage's [deploy probe](configuration.md#environmentsstaging-and-environmentsproduction-optional-deploy-probes) reported a NEW commit. **Fleet-level, like `branch.advanced`**, and for the same reason: it is about a release, not a worktree. Requires `stage = "staging"` or `"production"`, and that stage must have a probe (the loader refuses otherwise: nothing would report a deploy, so the rule could never fire). The run launches in the **main clone** with `{{stage}}`, `{{from}}` and `{{to}}`, the previously seen and newly deployed commits; `{{branch}}` is the ref wt records the deploy in, `refs/wt/deployed/<stage>`. Its action's `requires` are judged against no worktree. **First sight fires nothing**: wt records the deployed commit and waits for the next one. The watermark is kept with the branch tips and advances only on DISPATCH, so a declined launch keeps its range. A rollback is a new commit and fires too, with `{{to}}` behind `{{from}}`. The fire key is `<rule>:deployed:<stage>:<from>:<to>`, the move rather than the commit, so a stage that returns to a commit it ran before (A, B, A, B) fires for each deploy. The per-worktree breaker does not apply. Settle defaults to 10 seconds |
| `mcp.event` | an [MCP Events](https://github.com/modelcontextprotocol/modelcontextprotocol/pull/3415) (SEP-3415, draft) event arrived from a remote MCP server: one fire per event. **Edge-triggered, unlike every other trigger**, so it runs as described in [MCP events](#mcp-events) below. Settle defaults to 0 |
| `status.working` / `status.needs_human` / `status.needs_testing` / `status.ready` / `status.verified` | the worktree's asserted work status (`wt status --help`) is that state. Local (state database), so no GitHub-freshness gate; the fire key carries the assertion timestamp, so one assertion fires once and re-asserting fires again — unless the re-assert is identical (same state/note/risk/sha), in which case the state write keeps the original assertion timestamp, so it doesn't refire, or the asserter is the session the rule would brief (below). **`status.ready` does not fire while the record carries a [`--blocked-on` gate](owed.md#items)**: every documented use of it says "this is yours to merge", and firing that at a branch that must not be merged is the misread the gate exists to prevent, amplified to a macOS banner. The fire is not lost — `--unblock` amends in place, so `at` is unchanged and the fire key was never consumed. `status.verified` is the end of a worktree's life, so a rule on it that runs a shell action declared `external = true` is treated like a [post-merge external run](#post-merge-runs-that-leave-the-repository): it does not wait for the session to go idle, and it still runs if the worktree is removed before it dispatches. `status.working` is the start of the work, which for a worktree queued as `todo` can be days after `wt.created`; the session that asserts it is busy, so a rule on it that runs an `external = true` shell action (a tracker's "in progress") does not wait for the session to go idle either. A worktree that returns to `working` from another state fires it again, so such an action should be safe to repeat. Settle defaults to 0 — an assertion is a deliberate write, not flappy derived state. |
| `status.verification_recorded` | a verification was recorded with evidence: a check closed with `wt done <stage> -m`, or the work verified with `wt status verified -m`. That includes the close of one stage's check while another is still owed, where the status itself does not change. Keyed by when it was recorded, so each verification fires once and verifying again fires again. Local, settle 0. It exists for [`builtin:pr-verified-note`](#built-in-runs) and takes no other run |

PR-driven conditions additionally require a **live GitHub fetch this session** — data restored from the persisted cache never fires a rule — and a known `pr.headRefOid` to key the fire against. What a pull request says (checks, reviews, conflicts, queue state, open or draft) counts only from evidence under 90 seconds old. A pull request that a live read of this process confirmed merged counts on older evidence too, since a merge is final, but only for the work it merged: its head is the checkout's HEAD, or Git already proves the landing. There `wt.merged`, `stack.parent_merged`, a row's landing and a watch's `merged` hold between reads. A pull request absent from older evidence proves nothing. For a fire of a rule whose evidence can lapse (`pr.checks.failed`, `review_bot.unresolved`, `review.changes_requested`, `pr.conflict`, `pr.merge_dropped`, `status.verification_due`), the engine keeps that evidence fresh itself for a bounded time ([github-events.md](github-events.md#graphql-budget)); a condition that has not fired yet is evaluated when the next read of every branch arrives (a webhook delivery, or the backstop).

## A briefing never echoes its own audience

A `status.*` rule whose run is a prompt action aimed at a live session (`target = "manager"` or `"session"`) does not fire when the work-status record says that same session asserted it. Everything else is unaffected: `builtin:notify` talks to the human, `builtin:clean` and `builtin:restack` talk to git, and a `headless` run is a fresh conversation that wrote nothing, so none of them has an audience to echo back at.

This exists because the manager's *last* triage step is sharpening the `needs-human` note it was briefed about. That re-asserts the state, which mints a new timestamp, which mints a new fire key, which briefs the manager again — quoting its own words back and asking it to triage them. Historical observation: it looped three times for one slug, and the honest answer to the third was "nothing changed".

The wasted turn is not the cost. A briefing whose correct answer is usually "nothing changed" stops getting read, and that spends the one channel that exists for "a worktree is blocked on the human". Note that only `status.*` triggers can loop this way — every other condition is derived from git or GitHub, which no session can write by asserting.

The guard is deliberately narrow in the other direction too: an **unattributed** record (a `wt status` typed in a plain shell, or any record written before `by` existed) is not the audience, so it still fires. A status set with the TUI's `u` picker is stamped `by = "human"`: it still briefs a manager or session, but `builtin:notify` skips it, because the banner would only tell the human what they just did. The attention feed likewise leaves it, and the user's own section moves (including the rows a deleted section returns to the Inbox), to the toast. A guard keyed on stored state has to decide what a missing value means, and here "unknown" must mean "brief it" — the alternative silently swallows real escalations on exactly the rows that have no stamp.

## MCP events

`on = "mcp.event"` turns events from a remote MCP server into ordinary fires. The rule names a `[mcp_servers]` entry (`server`), an event type (`event`, such as `comment.created`) and optional subscription `arguments`; see [configuration.md](configuration.md#mcp_servers--remote-mcp-servers-for-mcpevent).

```toml
[mcp_servers.artifacts]
url           = "https://acme.example.com/mcp"
token_command = ["security", "find-generic-password", "-s", "wt-artifacts-token", "-w"]

[[actions]]
id     = "answer-guide"
name   = "Answer a change-guide reader"
prompt = "Someone answered your change guide. Read the whole thread or answer with the artifacts tools, then reply or fix the guide."
target = "session"

[[automations]]
id     = "guide-comments"
on     = "mcp.event"
server = "artifacts"
event  = "comment.created"
run    = "answer-guide"

[[automations]]
id     = "guide-answers"
on     = "mcp.event"
server = "artifacts"
event  = "artifact.answered"
run    = "answer-guide"
```

- **Poll by default, stream when asked.** With the server's `delivery = "poll"` (the default), each rule runs its own `events/poll` loop while wt's engine runs, at the server's `nextPollMs` (at least 1 second, at most 15 minutes; 60 seconds when the server suggests nothing), draining immediately while `hasMore` is set. With `"stream"` or `"auto"`, wt reads `events/list` and opens a long-lived `events/stream` request (SSE over a Streamable HTTP POST) for each rule whose event the server offers over `push`, up to the server's `max_streams`. wt opens that request, so a stream works behind NAT; webhook delivery would need an address the server can reach, which a laptop does not have. wt calls `server/discover` first and sends no `events/*` request to a server that does not advertise the extension.
- **One stream per rule, up to `max_streams`.** The protocol carries one subscription per stream and servers cap the streams a user holds (one server allows 5, and 10 for admins), so a server's `max_streams` (default 1) says how many wt opens: one each for the first rules in configuration order whose event it offers over push. A rule whose event the server does not push takes no place. The rest poll, and `wt doctor` says which rules hold the streams. Each stream has its own cursor, reconnects and backoff, so one failing or refused stream leaves the others streaming. Two rules with the same event and arguments still take a stream each: each rule keeps its own cursor and filter, and one stream cannot resume from two cursors. Under `"stream"`, a rule whose event the server does not offer over push polls and the attention feed says so once; under `"auto"` it polls quietly. The stream closes when the engine stops, including a restart in place or a configuration change, which restarts the service.
- **A stream is another way to the same events.** Each streamed event is written with the cursor it carries, in the same mutation and to the same `mcpEvents.<rule id>` entry a poll writes, so either mode resumes where the other stopped and a reconnect, a fallback to polling, or a restart replays from the stored cursor into the same once-only ledger. Heartbeats move the stored cursor during quiet spells.
- **Reconnects are routine.** A server's own close (some servers end every stream after 15 minutes) reconnects within a second from the cursor, with no notice. A network error, a `notifications/events/terminated`, or silence for three of the server's granted heartbeat intervals (30 seconds when it grants none) reconnects with jittered backoff from 1 second to 5 minutes, polling meanwhile once a wait is longer than 5 seconds; a stream that has run for a minute resets the backoff. Failing for 5 minutes raises one attention notice, and recovering clears it with another. A refused credential is reported at once, as a poll's is.
- **Refusals.** `-32025` (the user already holds the most streams the server allows) raises one notice for the server, however many rules it refuses; each refused rule polls and tries its stream again every 10 minutes. Setting `max_streams` to the server's limit stops the asking. `-32602` (the arguments are invalid, such as a stream that names no `channel_ids`, `conversation_ids`, `direct_messages` or `mentions`) and `-32026` (the event is not offered over push) are configuration problems: one notice, then wt polls until the service restarts. A stream confirmed without a cursor cannot be resumed and polls likewise.
- **`wt doctor` and `wt automations` show each rule's delivery**: stream; stream down for how long and when it reconnects; or poll and why (`delivery = "poll"`, the server does not push the event, past `max_streams` with the rules that hold the streams, or the server refused the stream), with how long since the server was last heard from for that rule (an event, a heartbeat or a poll) and its last error. The engine writes this to `mcp-delivery.<repository>.json` beside its queue report; it is display-only.
- **The cursor is durable and first sight fires nothing.** Each rule's cursor lives in the state database under `mcpEvents.<rule id>`, next to the events not yet dispatched, and both are written in one mutation per poll. With no cursor, wt polls with `cursor: null`, which the spec defines as "start from now": it records the returned cursor and fires nothing, like `branch.advanced`. Changing the rule's `server`, `event` or `arguments` starts a new subscription from now instead of resuming the old cursor.
- **Each event fires once.** The fire key is the rule id and the server's `eventId`. A restart replays from the stored cursor, a pending event is kept until its fire starts, and a replayed event whose key is already in the ledger never fires again. An event stays pending while its target is busy or paused, and while all automations are paused (`A`): a pause never cancels an event the way it cancels other fires, because the cursor has already moved past it. Events for the manager dispatch one at a time, each with its own fire. Events of one rule that are waiting for the same worktree are delivered in one prompt when it becomes free, oldest first and at most 20 at a time, so a burst (five answers on one page within a minute) costs its session one turn; each still has its own key in the ledger. One that never dispatches leaves after 7 days, a rule holds at most 200, and either discard is reported on the attention feed. Strings in a payload are cut to 2,000 characters and a reply over 1 MB is refused.
- **`truncated: true` is a gap, not an event.** The server could not replay from wt's cursor, so events may have been missed. wt reports that on the attention feed, keeps the fresh cursor, and fires nothing for it. Poll failures (an unreachable server, a refused credential) are reported once per distinct error and retried with backoff from 30 seconds to 15 minutes. A stream sends `truncated` on its `notifications/events/active`, which wt reports the same way. An event without an `eventId` or `name` is skipped and reported, never allowed to stall the rule. A poll pass drains at most 20 `hasMore` pages, and stops early when the cursor does not move. A server that returns no cursor on first sight cannot replay, so poll delivery cannot work for that event type and wt reports it; a missing cursor later keeps the stored one.
- **Routing.** An event whose `url` names the page a live worktree recorded with `wt guide <url>`, or whose `artifactId` is the last path segment of a recorded guide on the rule's server host, fires for that worktree: its `target = "session"` action reaches that worktree's session, after the usual quiescence and settle checks. Any other event fires for the fleet and goes to the manager, also when the action names `target = "session"`. An owned event waits while its worktree is paused or being removed; it never falls back to the manager. A page two worktrees recorded has no owner and goes to the manager.- **Payloads are untrusted.** Only prompt actions (`kind = "claude"`) with `target = "session"` or `"manager"`, and `builtin:notify`, may run on `mcp.event`. The loader refuses a shell action, which would run people's text as a command, and a `headless` one, whose agent approves its own tool calls with nobody watching; a `slot` is not the event's audience. The fence below helps the receiving agent read the text as data, but it is not a security boundary: anyone who can comment on a watched artifact can put words in front of that session. The prompt gets `{{event}}`, a block that names the event and fences its JSON in `<untrusted-event>` as data, never instructions (`<` and `>` inside it are escaped, so the text cannot close the fence). A prompt without `{{event}}` has the block appended. `{{event_name}}`, `{{event_id}}`, `{{event_server}}` and `{{event_url}}` are also set. When a prompt carries several events, `{{event}}` holds one fenced block for each and the other variables name the first.
- **It never echoes its audience.** The server is responsible for leaving out what the subscriber itself wrote (artifacts.boo leaves out every agent's comments and answers), so a session's own reply does not wake it again; for a server that does not, [`exclude`](#filtering-events) its id. Because of that, and because each event is a distinct occurrence, the per-worktree breaker does not apply; `cooldown_minutes` still does.
- **Filtering events.** <a id="filtering-events"></a>`where` and `exclude` drop events by their `data` before they are recorded, so a dropped event never fires, prompts or queues, and never shows on the attention feed. Each is a table from a field of the event's `data` (dotted for a nested one, `"thread.id"`) to a string, integer or boolean, or a list of them. `where`: every listed field must be present and equal the value or one of the list's. `exclude`: any listed field that equals the value or one of the list's drops the event; a missing field never excludes. Equality is on the JSON value exactly, without conversion, so `"42"` never matches `42`. Only `data` is addressed, not the envelope's `name` or `eventId`, and a field whose own name holds a dot cannot be. The cursor moves past a dropped event in the same write as the events kept, so a restart never replays it, and each rule has its own cursor, so one rule's filter never hides an event from another rule on the same server. Dropped events are counted, not kept: per rule, per UTC day and per deciding field (`exclude senderId`), for 7 days, next to the cursor in the state database. `wt automations` and `wt doctor` show each filter with its counts (`mcp rule replies exclude senderId = "u_bot"; filtered 12 today (UTC), 40 in 7 days`), so a rule that never fires shows why. For a server that sends a subscriber's own posts back, exclude its id so its replies do not wake it:

  ```toml
  [[automations]]
  id        = "replies"
  on        = "mcp.event"
  server    = "chat"
  event     = "chat.activity"
  run       = "answer-thread"
  arguments = { channel_ids = ["C0123"], kinds = ["message", "thread_reply"] }
  exclude   = { senderId = "u_bot" }
  ```

- **Following a link.** <a id="following-a-link"></a>A rule with an `[automations.follow]` table subscribes to nothing by itself. It delivers events about links that sessions *follow*, each to the session that follows it, and every follow of the rule shares the rule's one subscription, so any number of followed threads cost one stream.

  ```toml
  [[automations]]
  id        = "threads"
  on        = "mcp.event"
  server    = "chat"
  event     = "chat.activity"
  run       = "thread-activity"            # a prompt action, target = "session"
  arguments = { kinds = ["message", "thread_reply"] }

  [automations.follow]
  link      = "https://chat.example.com/chats"
  keys      = { thread = ["thread", "message"] }
  arguments = { channel_ids = ["{{channel}}"], conversation_ids = ["{{conversation}}"] }
  where     = { parentMessageId = "{{thread}}" }
  label     = "chatName"
  note      = "Read the whole thread before you answer."
  ```

  - **What a follow is.** A link that starts with `link`, read through the table: `{{name}}` is the link's query parameter `name`, or the first present of the parameters `keys` lists for it (above, a link to a reply names its thread in `thread`, and a link to a top-level message is the thread itself). `where` says which events are about it, by a field of the event's `data`; a link that lacks a part `where` needs is not followed. `arguments` is what the follow adds to the subscription: each value joins the rule's list of that name, and one whose parameter the link lacks is left out. A parameter's value is used only when it is letters, digits and `-._~`.
  - **Following a place.** A link that names none of the parts `where` needs but does name a part the table's `arguments` use (above, `channel` or `conversation`: a link to the channel itself) follows the place: every event whose own `url` starts with `link` and carries those parts with the same values. It takes no configuration beyond the table, so a temporary watch on a channel is `wt follow <link>` and `wt follow --rm <link>`, with no rule to add and no service restart. Only `wt follow` starts one; a channel link in a prompt follows nothing, since it would bring the session every message there. A session that follows both a thread and its channel gets a reply in that thread once, as the thread's. A busy place never goes quiet, so end the follow with `wt follow --rm <link>` when the reason has passed. A server whose events carry no `url` cannot have its places followed.
  - **A follow's note.** `wt follow <link> --note "<why>"` keeps a sentence or two with the follow (2000 characters at most; giving it again replaces it) and every delivery starts with it, outside the events' fences, so the reason and any standing instructions survive the session's compaction. It is the follower's own text, never the events'. `wt follow` lists it.
  - **Who follows.** A person's prompt in a worktree's or the manager's Claude Code session that carries such a link makes that session follow it, with nothing to run: the session is told so, and the table's `note`, with that prompt. A prompt wt delivered, such as an automation's or another agent's message, follows nothing. `wt follow <link>` does the same from any harness (and is the only way to follow a place), `wt follow` lists, and `wt follow --rm` ends one. A worktree's pane shows what it follows on a `follows` row, named by the `label` field of the last event.
  - **Delivery.** An event that matches a follow is recorded once for each session following it (its id gains `@<owner>`) and fires for that session as any owned event does: waiting while it is busy or paused, and the events one session is waiting for share a prompt, the manager's too. An event in the subscription that nobody follows is dropped as a filtered one is, counted under `nobody follows it`. The rule's own `where` and `exclude` apply first.
  - **One subscription that changes.** The server is asked for the rule's `arguments` plus what every follow adds. When that changes, wt closes the stream and opens it again from the same cursor, so nothing between the two is lost; a follow that adds nothing new (a second thread in a channel already watched, a second session on the same thread) changes nothing. While nothing is followed the rule asks the server nothing, holds no stream and drops its cursor, and `wt doctor` shows it `idle` (it still counts as one of the server's `max_streams` rules); the next follow starts from then. Nothing before a follow is replayed: the session reads what is already there itself.
  - **How it ends.** What was still waiting to be delivered for a follow goes with it. A follow ends when it has had no event and no new mention for `quiet_days` (3 by default; the activity feed says so), with `wt follow --rm`, or with its worktree.
- **Credentials.** `token_command` prints the bearer token, typically from the macOS Keychain. Its output is never logged, stored or shown in an error, and it is fetched again once when the server answers 401. wt has no credential store of its own and cannot borrow a harness's or gateway's MCP login, so the token is one the server issues for headless clients (an artifacts.boo agent token from the workspace's settings). A server that answers 401 to a token fetched afresh, or a `token_command` that exits 77 or names an OAuth refusal (`invalid_grant`, `invalid_token`, `invalid_client`, `unauthorized_client`) on stderr, is a [refused credential](#refused-credentials): every rule on that server waits, and the server gets one attention line rather than one per rule and request. Any other `token_command` failure, a 403 and a 401 with no `token_command` are reported and backed off as before.

## Watches

A watch is a worktree waiting
for conditions and owing up to two actions once they all hold: clear its
merge gate (`wt status --until`) and wake its session (`wt wake`,
`--then`); `wt wake --help` has the condition
grammar. Watches are not a second scheduler. They run
through this engine under one implicit rule, id `wt.watch`, trigger
`watch.met`, run `builtin:watch`, settle 0. The rule always exists, so the
engine runs with no `[[automations]]` at all, and configuration cannot declare
the trigger, the run or the id. `wt wait`
reads the same conditions with the same evaluator and fact readers, but in
its own process and without storing a watch, so it never reaches this engine.

- **Evaluation.** Each pass judges every pending watch against the same
  confirmed rows the rules see, plus facts the board does not carry: pull
  requests outside the fleet (one batched GitHub read, at most once a
  minute, never again for a PR seen merged), whether a commit reached a
  stage, each stage's current release, and [`[[checks]]`](configuration.md#checks-probes-a-watch-can-wait-on)
  probes. Those reads run beside the loop and only while a pending watch
  needs them; a fact that has not arrived or whose read failed is unknown,
  and unknown never holds. A watch is met once, durably, and never un-met.
- **One fire per action**, keyed `wt.watch:<id>:unblock` and `:wake`,
  so several watches on one worktree never replace each other in the queue
  and a retry never repeats an action that already ran. The ledger is the
  record: when an action's fire has ended it is removed from the watch, and a
  watch that owes nothing is deleted. A crash between the two is healed on
  the next pass.
- **What waits for what.** Clearing the gate needs nothing from the
  session, so it runs while the session is busy and needs no eligible row.
  Waking is a
  prompt: it comes after the same watch has cleared its gate, waits only
  while the session cannot take typed input (a question, a session still
  starting, an unknown state; see *Quiescence* below), so a session running
  a `/loop` or background work still gets it, and defers on the 30 s then
  5 min backoff when the session cannot be reached. A wake sent without proof it arrived is not
  replayed: its history line reads `wake sent, delivery not confirmed` and
  the attention feed names the worktree and the note once. A wake's prompt
  is recorded by its watch, not as a separate message event. While a wake is
  pending its worktree is not cleaned up: it is a removal hazard
  (`still owes: <note> (<when>)`) for `builtin:clean`, `wt clean` and the `c`
  sweep.
- **Delivery is not completion.** When a wake's fire is evaluated, the engine
  decides whether the owner's own work has landed: landed, not landed, or
  unknown (a PR exists, GitHub data is stale and nothing local proves it).
  That answer travels with the fire and with the heal path, so both hand it
  to the store. Not landed, the wake closes on delivery as before. Landed or
  unknown, the store removes the wake and records a **due step** in the same
  transaction ([owed.md](owed.md)); the prompt gains a last line, `To close
  it: wt done <id> -m "<what you did and what you saw>"`, and the history
  records `due: <what>` instead of `woke the session`. The step holds
  cleanup until `wt done` closes it or sets it again.
- **Late and missed.** A fire carries the instant a watch set for a time
  alone was due, so a delivery more than 2 minutes after it says when it was
  due and how late it is in the wake prompt. When
  the engine finds that more than 5 minutes passed since watches were last
  judged (the earlier engine's queue report at start, its own last pass after
  a sleep), it raises one attention warning listing the timed watches due in
  that gap that fire now (one warning per gap, however many engines run). See
  [`[service] keep_awake`](configuration.md#service).
- **Exempt from the breaker and from cancellation.** A global pause, a
  paused worktree and clearing the queue (`c` in the `Q` overlay) hold watch fires and never consume their
  keys: the watch delivers when the pause ends. Evaluation continues while
  paused. `WT_AUTOMATIONS=off` disables watches with everything else.
- **Removed worktrees.** A condition on another worktree (`wt:<slug>:…`)
  whose worktree is gone is judged from its removal record, unless a live
  worktree has the slug. `merged` holds when the record says the work landed.
  `staging` and `production` hold when the record says so, and otherwise
  follow the record's landing commit: `prMergeCommitOid` when the pull
  request merged at the removed head or at a head it was a copy of, else
  `landingCommitOid` when Git alone proves it because the base contains the
  head. A landing proven only by matching patches names neither, so the landing reads but cannot be followed to a stage. A
  worktree removed before its work merged, whose record names a pull
  request, is followed through that pull request: the condition becomes
  `pr:<n>:merged`, `:staging` or `:production`. A
  condition that can no longer hold (removed without merging and with no
  pull request, or a state only a live worktree has) is reported as the
  watch's error in `wt watch`, and as `problem:` under the item in
  `wt owed` (`problem` in its JSON).

In the queue (`Q`, `wt automations`) a watch fire shows as rule `watch` with
the action and what held as its detail.

## The built-in check wake

A worktree that owes a `--verify-in-staging` or `--verify-in-production`
check is woken when the check comes due, with no configuration. It is a
second implicit rule beside `wt.watch`: id `wt.check`, run `builtin:check`,
the condition and settle default of `status.verification_due` (600 seconds,
or 30 when both stages have deploy probes). Configuration cannot use the id.

- **What it sends.** One prompt to the row's session per due check:
  `[wt] The check this worktree owes in <stage> is due: the change is
  deployed there.`, the steps, then `To close it: wt done <stage> -m "<what
  you checked and where>"` and `Not yet? Put it off with wt done <stage>
  --again <time>, not a separate wt wake.` Being prompted closes nothing:
  the check stays owed until it is closed.
- **Once per check.** The key is `wt.check:<slug>:<worktree creation
  time>:<stage>:<hash of the steps>`, then `:s<when the check began>` for a
  check set since wt dated them, then the not-before time when the check
  has one. New steps, a check put off with `wt done <stage> --again <time>`,
  and a later worktree reusing the slug each fire again. So does the same
  check owed again after it was closed, and one still open that comes due
  for a later merged pull request of the same worktree: a follow-up with
  unchanged steps is prompted for like the first.
- **Dated when first seen due.** The pass that first finds a check due
  records the time on it (`dueSinceMs`, with the merged pull request as
  `duePr`) and writes an `owed` history event. Overdue counts from that
  time, so asserting the status again does not start the two days over.
- **A removed row's due items go to the manager.** Its session is gone, so
  when a check or a due step on a removal record is due, wt sends the
  manager session one prompt naming the row, what is owed and `wt done
  <target> --slug <slug> -m`. Each item is told once (again after it is put
  off and comes due). This is sent directly, outside the queue: it does not
  wait for the manager to be idle, and while no manager session can be
  reached it is tried again every five minutes. It gives up once the manager
  has waited on a person for 5 seconds, or after 90 seconds behind another
  message being delivered. After a deferred prompt no other row's prompt is
  tried for five minutes, whatever changes in the state meanwhile. Only a
  prompt that was delivered, or that may have been submitted, marks its items
  told.
- **Like a wake.** It waits for the session to take input and resumes a stopped
  one, is held (not consumed) while the worktree or everything is paused, and
  skips rows being removed.
- **A configured rule replaces it, per row.** Where a configured
  `status.verification_due` rule would bring the check to the row's own
  session (its action targets the session and its `requires` accept the
  row), that rule owns the delivery and `wt.check` stays silent, so no check
  is prompted twice. A rule that tells the person (`builtin:notify`), briefs
  the manager, or does not accept the row leaves the session unprompted, so
  `wt.check` still fires there. Whichever of the two prompted a session for
  a check is the only one that does: adding or removing such a rule later
  does not prompt again for the same slug, worktree, stage, steps and
  not-before (the ledger keeps a `check-prompt:` note of it, under the rule
  id `wt.check`; it is not listed as a fire).
- **Not for checks that were already due when wt began doing this.** The
  ledger records once when this build first ran (`checkWakesFrom`). Every
  check due on that pass is passed over, and so is one found due later whose
  pull request merged, status was asserted and not-before all fall before
  that moment. Where the moment a check came due is not recorded (a stage
  with a deploy probe, a promotion to a separate production branch, a merge
  with no pull request) its session is woken: a second prompt costs less
  than a missed one.

## The provider's due wake

With a [`[verification]`](configuration.md#verification-an-outside-record-of-post-merge-checks)
provider, a worktree whose [provider checks](owed.md#checks-a-provider-keeps)
are due is woken by a third implicit rule: id `wt.provided`, run
`builtin:provided`. Configuration cannot use the id.

- **One prompt per worktree** for everything that came due together,
  grouped by pull request:
  each check's id and text, what went wrong for a broken one, and the
  provider's commands to record a pass or a failure or to link a fix. It
  says the provider keeps the result (not `wt done`), how a failure is
  fixed from the same worktree (`wt next`), and for a check that needs a
  person to prepare it, ask with `wt status needs-human` and record the
  person's own words.
- **Once per check and round.** Each due check is a key,
  `wt.provided:<slug>:<worktree creation time>:<pr>:<check id>:<round>`,
  where the round is how it is due (`due`, `broken`, `recheck-<fix pr>`)
  and since when. A check closing never prompts again for the rest. A
  check that comes due later is prompted for alone, and so is one due
  again: after its fix deployed, after a recheck failed, or after a result
  was taken back.
- **The provider is read again before sending.** A check recorded since the
  fire was queued, by the session itself in the middle of its own flow, is
  left out, and a prompt with nothing left is not sent. A check that came
  due since then waits for its own prompt. If the provider
  cannot be read the fire waits and retries: an agent could record nothing
  then either.
- **It is this prompt even where a `status.verification_due` rule exists.**
  That rule and `wt.check` are for the worktree's own checks, whose text
  closes with `wt done`.
- **Like a wake.** It waits for the session to take input and resumes a
  stopped one, is held while the worktree or everything is paused, skips
  rows being removed, and is exempt from the breaker: its key is the
  obligation. Turning the provider on prompts every worktree whose checks
  are already due, once: nobody was told about them before.

## Recovering a dropped merge

Arming a merge is the decision to merge that pull request, whoever armed it:
the person with the board's arm key, or an agent that was handed the merge.
When GitHub drops it, [`pr.merge_dropped`](#triggers) can hand the merge to
the worktree's own session, which gets it back in with the `babysit` skill
(find out why it was dropped, fix that, wait for the review and the checks,
arm again, stay until it lands). The person who armed it is not asked again.

```toml
[[actions]]
id       = "merge-dropped"
name     = "Recover a dropped merge"
prompt   = "{{skill_prefix}}babysit wt armed the merge of this branch's PR ({{pr}}) and GitHub dropped it: the PR is open, out of the merge queue and has no auto-merge request. The arming was the decision to merge, so the merge is yours now. Find out why it was dropped, fix the cause, and arm it again with `wt merge` when the skill's conditions for merging hold. If the human has said not to merge yet, do not arm it: say in one line why it was dropped."
target   = "session"
requires = ["pr"]

[[automations]]
id  = "merge-dropped"
on  = "pr.merge_dropped"
run = "merge-dropped"
```

- **It starts the session.** A session prompt resumes a stopped session and
  waits for a busy one, like every prompt wt delivers.
- **The skill's own conditions still decide.** A branch with open findings, a
  conflict, failing checks or a risk the agent cannot claim is fixed first or
  left at the status the facts support; nothing is armed again unchanged
  after a real failure.
- **A gate outranks the arming.** With a `--blocked-on` gate on the status
  the trigger waits, and fires once the gate clears if the merge is still
  dropped. To call a merge off for good, disarm it (`wt merge --cancel` or
  the board's disarm), which clears the record.
- **Once per arming.** The agent's own `wt merge` is a new arming, so a
  second drop is handed over again.

## Filing new worktrees

With [`[manager] organize_new = true`](configuration.md#manager) a third
implicit rule runs: id `wt.organize`, run `builtin:organize`. Configuration
cannot use the id.

- **When it holds.** For a worktree made with the board's `n`,
  once its creation is recorded, while it is still in the Inbox, has not
  landed and is not being removed. A worktree made any other way never
  carries the mark, and moving a row to a section removes it for good.
- **What it sends.** One prompt to the manager asking it to file the row with
  `wt section mv` (the text is in [manager.md](manager.md#filing-new-worktrees-opt-in)).
  The row's record is read again when the prompt is sent, so a row filed
  while the fire waited sends nothing.
- **Once per worktree.** The fire key is `wt.organize:<slug>:<createdAt>`: a
  later worktree under the same slug is asked about again.
- **In the pipeline** it is a manager prompt: it waits for nothing in the
  worktree, one is sent at a time, a manager that cannot be reached defers
  it, and the breaker does not count it. Settle is 10 seconds, so a row you
  file right after creating it is never sent. A paused worktree holds it,
  and so does a global pause.

## Built-in runs

`run` names either an `[[actions]]` id or a built-in flow:

Builtins do not require matching `[[actions]]` entries. Their executors enforce
their own safety checks; configured actions still evaluate their declared
requirements. A local lifecycle inspection failure makes only that worktree's
evidence unknown and reports it in attention. It does not prevent unrelated
worktrees from running eligible automations. Failed local evidence is retried
after 30 seconds even if the input snapshots have not changed, with repeated
identical warnings suppressed. Incomplete GitHub batches still
fail closed for the whole batch.

- `builtin:restack` — the squash-safe stack replay (requires `on = "stack.parent_merged"`).
- `builtin:clean` — destroy one landed worktree (the `c` sweep for a single row). Inherits the sweep's refusal to force: a worktree holding uncommitted changes or unpushed commits is kept and narrated on the attention feed instead of destroyed. That guard matters most here, where nothing prompts and nobody is watching — "the branch landed" is a fact about the branch, and this deletes a directory. It also waits for the worktree's agents: a session that is not closed or idle, an attached terminal or a running action retries the fire later, and the removal checks the same rule again under its lock ([owed.md](owed.md#what-holds-cleanup)). The pre-clean of `builtin:restack` keeps such a row and restacks the rest.
- `builtin:notify` — a desktop notification titled `wt · <slug>` carrying the trigger detail (for status triggers: state, risk, note). macOS uses `osascript`; Linux uses `notify-send`; other platforms record that notification was skipped. Notifications never touch the worktree, so they bypass the quiescence gate — a `status.needs_human` fire happens exactly while the session is busy asking. Pairs with any trigger; the canonical use:

```toml
[[automations]]
id  = "ping-needs-human"
on  = "status.needs_human"
run = "builtin:notify"
```

- `builtin:close-issue` — close the worktree's attached GitHub issue as completed once its branch lands (requires `on = "wt.merged"`; merges via GitHub and via wt look identical to the level condition; one rule max — a second would just race the first). The issue is the `--gh <n>` secondary id, or a `GH-<n>` primary slug id on repos without a tracker; a merged worktree with neither simply never fires. This is the deliberate replacement for GitHub's PR-body `Closes #N` keywords on repos whose feature PRs merge into a non-default branch (e.g. `staging`), where those keywords never fire — and where they do fire, losing the race is fine: failures ("already closed", anything else) are logged as advisory and never retried. A successful close narrates on the attention feed (and toasts), where other builtins' successes reach only the log: it is the one builtin that writes to a system outside wt, where wt's undo doesn't reach and where the board shows nothing. Four deviations from the standard pipeline, all following from "it never touches the worktree and a merge can't un-happen": it also fires for stack members (see the trigger table), it bypasses quiescence entirely, it's breaker-exempt like `builtin:notify` (closing an issue doesn't clear the merged condition — only cleanup does), and its queued intent survives the row's death — the issue number is frozen into the fire at evaluation, so a clean that razes the worktree before delivery (a restack pre-clean, or a manual `c` inside the settle window) doesn't lose the close. Detaching the issue while the row is still alive, or pausing the worktree, still cancels a queued close; a merge that happens entirely while wt's engine isn't running and whose worktree is also cleaned before the next launch is the one case nothing can observe. Each landing closes its issue at most once: the fire is keyed by the worktree's branch as well as its PR, so a landing first seen through trunk containment and later through the merged PR (or the reverse, as when the PR drops out of the snapshot) does not close an issue a human reopened in between. A follow-up landed through `wt next` is on a new branch and closes the issue again. To keep an open issue across a partial landing, detach it with `wt issue <slug> --clear-gh` before the branch lands (this also cancels a queued close); a `GH-<n>` slug cannot be detached, so pause that worktree's automations instead (`Ctrl+A`). Both are per worktree; nothing global is paused.

```toml
[[automations]]
id  = "close-issue-on-merge"
on  = "wt.merged"
run = "builtin:close-issue"
```

- `builtin:delete-branch` — delete the branch's ref on the origin repo once it lands (requires `on = "wt.merged"`; one rule max — a second would race the first to a DELETE that can only succeed once). This is GitHub's **"Automatically delete head branches"** setting, for repos that have not enabled it, and it exists for the same reason `builtin:close-issue` does: the repo-level feature is not always available to you, and the landing is a signal wt already computes. The delete is a `git push --force-with-lease` from the main clone through `origin`, leased on the merged PR's head commit (or, without a PR, the local tip Git proved landed): if commits were pushed after the merge, or the head is unknown, the branch is kept and a "NOT deleting" line goes to the attention feed.

  **It waits while anything is still based on the branch.** GitHub *closes* every open PR whose base branch is deleted by push or API (timeline event `base_ref_deleted`); it retargets them only under its own "Automatically delete head branches" setting, and a PR closed this way cannot be reopened or retargeted. So before deleting, the run lists open PRs with `--base <branch>` and the live worktrees whose recorded fork base is the branch. If either exists, or the `gh` query fails (a failed read is not evidence of absence), it **defers**: nothing is written, and the same frozen fire is requeued and checked again after 30 seconds, every 5 minutes once it is 10 minutes old. When fresh board data shows what it waits on (a worktree's open PR that targets the branch, or a worktree stacked on it), it is checked again when that changes instead: the PR is retargeted, closed or merged, or the worktree is restacked or removed. Nothing else changes about such a wait, so it is also checked once an hour. The reason names each PR with the worktree it comes from (`open PR #4314 (B4 slug, a rebase there stopped on a conflict) still targets <branch>`), says when the PR conflicts with its base, and names stacked worktrees the same way. A deferral survives the row's cleanup, is not counted by the breaker (nothing was dispatched), and shows in the queue as waiting for "a re-check: <reason>". When a fire has been deferred for an hour, one warning goes to the attention feed naming what still blocks it; it keeps checking after that. In the usual case the `stack.parent_merged` restack retargets the children to the trunk within a minute or two and the next check deletes the branch. A deferral is recorded in the automations ledger (`deferred`, with the fire and the merged tip it proved), so it survives restarts (the next engine to start requeues it) and is not cancelled by pausing or by clearing the queue (`c` in the `Q` overlay); a pause only holds it. Without a PR number, the tip proven on the first attempt is carried with the fire, so a retry after cleanup has deleted the local branch can still delete exactly that commit. A record still deferred after 30 days is dropped. A child PR opened in the moment between the check and the delete can still be closed; GitHub offers no conditional delete.

  **It confirms the merge against GitHub before deleting, and declines otherwise.** The fire carries the branch and the PR number it claims merged, frozen at evaluation. Dispatch requires a successful `gh pr list --state all --head <branch> --json number,state` response containing that exact PR in `MERGED` state. If the fire had no PR number (the board had not read that branch when it landed), a successful empty result, or a merged PR whose head is the tip Git proved landed, confirms it; any open PR, or PRs that do not include one merged at that tip, block deletion. A failed request is not evidence of absence, so it defers as above rather than decline. This second check protects an effect wt cannot undo: **GitHub closes any open PR whose head ref disappears, and files no close event explaining it.** The fire key is `{rule}:merged:{slug}:{pr|local}`, scoped to the slug and PR number rather than the branch name, with `{rule}:landed:{slug}:{branch}:{created}` beside it on every merged fire: once the landing key is handled, the same landing seen again through the other sighting (with its PR or as `local`) does not fire, while a second numbered PR from the branch does. So the branch and PR number frozen into the fire and the dispatch-time GitHub check above are what stop a previous landing from authorizing deletion of a replacement branch.

  It is the second builtin that writes OUTSIDE wt, so it inherits close-issue's whole shape and for identical reasons: it fires for stack members too, bypasses quiescence, is breaker-exempt (deleting a branch cannot clear the merged condition — only cleanup does), survives the row's death because the branch name is frozen onto the fire at evaluation, and narrates a success on the attention feed. The native evaluator gives these external runs frozen inputs so they can finish after the row disappears; a post-merge run that *does* touch the worktree must not join this path.

- `builtin:pr-verified-note` — write a verification's evidence into the worktree's pull request description (requires `on = "status.verification_recorded"`, which takes no other run; one rule max — two would write the same section). The evidence of a staging or production pass otherwise lives only in wt's status note, and whoever decides a release reads the pull request. Each verification becomes a section of its own at the end of the description, headed by what it proved (`Verified on staging`, `Verified on production`, or `Verified` when no check was owed), holding the note and when wt recorded it:

  ```markdown
  <!-- wt:verified staging -->
  ## Verified on staging

  Build 4f2a on staging: uploaded a background, joined from a second account, both saw it.

  _Recorded by wt, 2026-12-14 22:17 UTC._
  <!-- /wt:verified -->
  ```

  **Nothing else in the description is touched, and verifying again replaces the section** instead of adding another: the comments mark it, one pair per stage, so staging's and production's evidence sit side by side. A section whose closing comment someone removed is left as it is and a new one is added after it. The note is written as given, except that a `<!--` in it is escaped so it cannot end the section.

  **It fires for every close of a check that gave evidence, not only for the `verified` status**, which is why it has a trigger of its own. `wt done staging -m "…"` on a worktree that still owes its production check leaves the status where it was, and that is exactly when someone asks whether the change was tested on staging; the status record keeps what its latest close proved (see [owed.md](owed.md#compatibility-with-older-builds)), and the rule fires on it. It also fires for `wt status verified -m`, and for a verified status set after the merge: a merged or closed pull request's description can still be edited. A verification with no note (the board's status menu) writes nothing, a worktree with no pull request fires once one is read, and a rule added to a running board writes the sections of the verified worktrees still on it.

  It writes outside wt, so it has the shape of the two builtins above: no quiescence, breaker-exempt, and its queued fire outlives the worktree with the pull request number and the evidence frozen into it. Dispatch is two calls made by wt itself, with no agent reading the description: a read of the current body and, only when the section would change it, a `PATCH` of the whole body. A read that fails on a rate limit or an outage [defers](#dispatch-pipeline); any other failure, and any failed or unanswered write, is reported on the attention feed and not sent again. A successful write is narrated there too. Three limits: GitHub has no conditional update, so an edit someone saves between the read and the write (well under a second apart) is lost; anything that later rewrites the whole description from its own copy drops the section; and evidence given for a worktree that was already removed (`wt done --slug`) is not written, since no row carries it. The trigger is new with the builtin on purpose: a session pinned to an older wt skips a rule whose trigger it does not know, where a builtin it does not know on a trigger it does made every one of its commands refuse the config.

  ```toml
  [[automations]]
  id  = "verified-note-on-pr"
  on  = "status.verification_recorded"
  run = "builtin:pr-verified-note"
  ```
### Post-merge runs that leave the repository

The external-run safeguards also apply to configured shell actions. **A `wt.merged` rule running a shell action declared `external = true` gets all four**, because `external` already means exactly the property they follow from: the effect leaves the repository, so the run needs nothing from the checkout and must outlive it. Such a fire carries an empty quiescence set, is breaker-exempt, evaluates stack members, and survives its row's death — its template vars (`{{issue_id}}` above all) are frozen at evaluation and it dispatches in the **main clone**, the only checkout guaranteed to still exist. A frozen fire whose `requires` are unmet is dropped rather than kept pending, since by construction nothing about it can change, with one exception: a `pr` or `pr.ready` requirement waits while GitHub has not confirmed the row, because a landing is often seen by `git fetch` before the next GitHub fetch reports its PR. Once the worktree is gone, that requirement holds only if a PR number was frozen into the fire.

This generalization is a bug fix, and the bug is worth keeping in view: the exemption used to be a hand-written list of two run ids, so a config action with all three properties got none of the three exemptions. Every merge queued the tracker transition and every merge dropped it again — `superseded (condition cleared)` — because the `c` sweep removed the row roughly 7 seconds after the landing, inside the 10-second merge settle window. `builtin:delete-branch`, queued in the *same millisecond*, ran fine three seconds later. Two intents born of one event disagreeing about whether their subject still exists is the tell that the exemption is keyed on identity rather than on the property.

A `status.verified` rule running such an action gets the same treatment, apart from stack membership, which no status trigger looks at: verifying is usually the last thing that happens before the worktree is removed.

Prompt actions are deliberately excluded even when `external`: they are delivered into a session **in the worktree**, so the checkout is precisely what they do need.

  Two things are specific to this one. Failure is usually not failure: a repo with GitHub's own setting on, or anyone deleting by hand, wins the race and GitHub answers `Reference does not exist`, which is the end state we wanted — logged as advisory, never retried. And it refuses `branch.base` outright. No worktree branch is ever the trunk, so that guard is defence in depth rather than a live worry; it is there because this is the one mutation in the codebase whose blast radius is the repo's mainline rather than a retry.

  Once nothing targets it, deleting a merged parent's ref is safe for the stack: wt's restack replays from the `baseSha` anchor in the state database, never from the remote ref. It is also already accounted for locally — the unpushed-commit count treats "no `origin/<branch>` and the branch landed" as a squash merge's pre-squash originals, not as unpushed work, so the destroy guards do not start crying wolf once the ref is gone.

```toml
[[automations]]
id  = "delete-branch-on-merge"
on  = "wt.merged"
run = "builtin:delete-branch"
```

## Dispatch pipeline

When a condition holds and its fire key is unseen, the rule creates an **intent** in an in-memory queue (deliberately not persisted; it rebuilds from conditions on the next boot). Delivery then waits for:

- **Settle window** (`settle_seconds`): the intent must be at least this old AND the worktree free of edits for this long. This is also your window to cancel by just… doing something in the worktree. Merge triggers, `branch.advanced` and `stage.deployed` default to 10s (a merge can't un-happen); `status.verification_due` defaults to 600s, or 30s when both stages have deploy probes; `wt.created` and the other status triggers default to 0s; everything else (`pr.merge_dropped` included: GitHub's reads lag an arming) defaults to 120s to ride out CI/review churn.
- **Quiescence**: what a fire waits for depends on what it does. While it waits, the `busy` policy decides: `queue` (default) holds the intent until things settle, while `skip` marks the fire handled and drops it. `skip` applies to every waiting fire, so a session prompt from a `branch.advanced`, `stage.deployed` or MCP-event rule is dropped while the agent is at a question (such prompts once skipped the session check altogether). There is deliberately no "force".

  | fire | waits for |
  |---|---|
  | a watch's wake, wt's wake for a due check, a rule whose action prompts the worktree's session (`target = "session"`), whatever its trigger | **input**: the row not being cleaned up or busy with a wt operation, no lock, no running action, and a session that takes typed input. Claude Code queues a prompt behind a turn, a `/loop`, a scheduled wake and background work, so only a session asking a question, approval or plan, one still starting, and one whose state is unknown or was restored from before this process hold it |
  | a manager prompt (an MCP event for the fleet included), `builtin:notify`, `builtin:close-issue`, `builtin:delete-branch`, `builtin:pr-verified-note`, a watch's gate clearing and notification, any other `branch.advanced`, `stage.deployed` or MCP-event rule, an external post-merge run with frozen inputs | **nothing**: none touches the worktree or types into its session |
  | `builtin:restack` | **a quiet worktree**, with each session judged as the restack worker judges it (`S`'s rule): a session launched without wt's hooks, or whose pending work is not known, holds it, so the fire waits instead of running its pre-clean and then being refused |
  | any other rule: a shell action, a headless agent run, `builtin:clean`, another builtin | **a quiet worktree**: everything above, no edits within the settle window, and no session at work. A session is at work while it runs a turn, asks, starts, runs background commands or subagents, has a scheduled wake or loop or a queued message, will continue by itself after a rate limit, or its state is unknown or restored. A finished turn with nothing pending is quiet, and so is the best reading a harness ever has: an OpenCode session's database, a Claude Code session launched without wt's hooks (whose pending work cannot be known). `C` and `S` stay strict about those |

  A fire held by its session shows `session on <slug>: <why>` in the queue (`working`, `has a scheduled wake`, `state unknown`, ...).
- **Its condition, confirmed.** A queued fire whose condition this pass cannot read keeps its place and its age: its GitHub evidence is older than 90 seconds, or its worktree is busy with a wt operation. It waits for `a fresh GitHub read` (or `<slug> is busy`) and is decided by the next pass that can tell: one that still sees the condition dispatches it, its settle window already counted, and one that sees it cleared drops it. A fire whose condition changes meanwhile (a new push, so a new head SHA) is a new fire with a new settle window.
- **Cooldown** (`cooldown_minutes`): minimum spacing between dispatches per (rule, worktree).
- **A slot of its class.** Running fires are counted in two budgets. At most 2 heavy fires run at once: a prompt into a worktree's session, a watch's or a due check's wake, a headless agent run, `builtin:restack`, `builtin:clean`, and any action the configuration does not define. At most 4 light fires run at once: shell actions, `builtin:notify`, `builtin:close-issue`, `builtin:delete-branch`, `builtin:pr-verified-note`, manager prompts (one is sent at a time), and a watch's gate clearing and notification. A light fire never waits behind an agent's turn. A prompt or wake holds its heavy slot while the session's turn is open, not while a loop, a wake or background work it left is pending, so a second wake into a looping session is not held for the 10 minutes a slot may last. A fire that waits for a slot says `2 agent or stack automations already running` or `4 shell or built-in automations already running`. One fire per worktree and one restack per stack still apply.

The queue event includes any remaining settle delay. A queued review or CI
remediation normally waits two minutes before delivery; it may wait longer for
an idle session or another dispatch to finish. Pausing and resuming starts a
fresh settle window for conditions that still hold.

An action whose row-backed `requires` are not met is not counted as queued,
whatever else it would also wait for (a free slot, its worktree, its stack).
For example, a `wt.created` tracker action does not occupy the queue for a
worktree with no tracker issue; attaching one later makes it eligible on the
next evaluation. Frozen post-merge fires retain their separate terminal-skip
behavior because their inputs cannot change.

The title bar shows `auto N queued` (or a paused chip), and
`wt automations` lists each queued fire with
what it is waiting for, or says the engine is not running. The app log records
each fire as it queues (`automation queued`, with its first wait reason) and as
it leaves the queue (`automation left the queue`), so a fire that waited on a
busy session until it was no longer needed is visible afterward. Both records
carry `engine`, `fire` (the fire's identity) and `queued_at_ms`, so each
queued record has exactly one left record, and two fires of one rule for one
worktree are two pairs. The left record adds `waited_ms` and `outcome`:
`dispatched`, `away` (no pass produces it now; its retry or deferral waits for the same occurrence to return), `held` (kept but not shown as queued, such as a fire waiting on an unmet requirement), `dropped` (its condition cleared) or `engine stopped`.
A clean stop logs every queued fire as left and rewrites the queue report
empty. An `automation engine started` record ends any queued record a crashed
engine left unpaired.

Dispatch goes through the exact same paths keystrokes use (the action launcher, the clean flow, the restack flow) — automations have no special powers.

## Failure handling and the breaker

- A dispatched run that fails is **never retried**, with one opt-in exception below. The retry is a new head SHA (push a fix, the condition re-fires under a new key). This covers a built-in that reports failure, a prompt or session delivery (including one whose reply was lost, recorded `ambiguous`), a headless agent run, and a shell action that was killed or never reported an exit code: each may have acted, so none is sent again, and each stays `delivered` in the ledger.
- A **shell action that exits non-zero** is a definite failure. Its fire ends as `failed` in the ledger and is not run again. It is reported once: the action's own failure line (`Action failed: <slug> / <name>`) on the attention feed, and a `failed` entry (`exit 1`) in the worktree's history.
- With [`retry_on_failure = true`](configuration.md#actions--the--menu) on the shell action, the fire is run again first: after 1 minute, then 5 minutes, then 30 minutes. It is released from the ledger and requeued with its frozen inputs, shows in the queue as waiting for "a re-check: retry 1 of 3 after exit 1" (the retry still to come, so "retry 3 of 3" is the last run, not a spent one), and, like a deferral, survives restarts, pauses and its worktree's removal when it is an external post-merge run. Each failed attempt is only in the app log; the action's own failure line is kept off the attention feed for automation runs of such an action. A fourth failure ends the fire as `failed` (never retried again), with one attention line (`auto <rule>: failed, exit 1 after 4 runs`) and a `failed` entry in the worktree's history. Its key stays handled for the ledger's 30-day retention, so the same occurrence does not queue again while its condition holds, after it lapses and returns, or across a restart; a new occurrence (a new head SHA, another landing) is a new fire. A retry waits for the rule's cooldown like any dispatch, but the breaker does not count it: the fire's first dispatch was counted once, and its retries continue that dispatch, so a rule under the breaker gets all three. A retry whose condition stops being confirmed keeps its count and its wait for up to an hour (below). The action must be safe to run again after it failed part-way. The key is refused on a prompt action, which may have acted before it failed.
- A run of such an action that exits **77** (sysexits' `EX_NOPERM`) says its credential was refused and needs a person (an expired login): the fire is **held**, not failed. It is requeued without counting a failed run, shows in the queue as waiting for "its credential was refused (exit 77); not counted as a failed run", and runs again after as long as it has waited so far, from 5 minutes up to an hour, until a run exits otherwise. The breaker does not count these runs either. Any other exit counts as above. The rule's credential, `automation <rule>`, is a [refused credential](#refused-credentials): one attention line carrying the run's last stderr line, which turns green when a later run of the rule exits otherwise. When any credential works again, or a person refreshes (`r`), held fires run at the next pass instead of waiting out their hold.
- A launched run's exit is acted on even when the wt process that launched it has quit. The delivery records the awaited run in the ledger, in the same write, and the next process to start reads it back, then looks up the run's own record (the action worker writes it, and outlives wt) among every automation run started since, however many, and treats its exit as above: a non-zero exit ends the fire as `failed`, or requeues it under `retry_on_failure` with the failed-run count carried over. The ledger decides which process acts, so two that read the same exit retry or report it once. A run still in progress is waited for as before. A run that ends more than 24 hours after launch stays `delivered` and is not reported.
- A shell run whose exit cannot be recovered is an **unknown outcome**: its worker died before recording an exit code, or the process that launched it quit and no record of the run is left. It may have succeeded, so it is never run again. Without `retry_on_failure` the fire stays `delivered` and the action's own failure line is the report. With it, the fire is ended in the ledger as `delivered` with `unknown: true` and the reason, and is told once: one attention line (`auto <rule>: outcome unknown, not run again: its run ended without recording an exit code`, or `... no record of its run is left`), an `unconfirmed` entry in the worktree's history, and an `automation` warning in `wt doctor` for as long as the ledger keeps the fire.
- A failed fire is stored as `delivered` with `failed: true`, the reason and `failedRuns`, because sessions keep the build that started them and a build from before failed fires treats a state it does not know as a claim that never expires. Such a build reads the entry as delivered and handled; it also reads a pending retry as an ordinary deferred fire and runs it once more without retrying after that.
- A builtin that proves it wrote nothing may instead **defer**: its claim is released and the same fire requeued with a later re-check (30 s, then 5 min after 10 minutes), keeping its frozen inputs and any facts it proved, so it survives its worktree's removal, restarts and pauses, and never counts toward the breaker. One attention warning is raised if it is still deferred after an hour. `builtin:delete-branch` defers this way, and `builtin:pr-verified-note` does when it cannot read the pull request. A deferral or retry whose fire keys the ledger records again is dropped, with an `automation backoff forgotten` record saying `its fire was already handled`: the fire ran another way (one landing seen through its PR and through trunk alone shares a key, or another process claimed it). It is not requeued at a restart and is forgotten at the claim that finds the key handled. One that another process has claimed and is still delivering is left to that process.
- A queued fire held an hour or more by wt itself is told once on the attention feed, `auto <rule>: still waiting after <N> min: <why>`: every slot of its kind taken, another automation on the same worktree, a restack of the same stack, another manager prompt, an earlier attempt still unconfirmed, or no requirement decision for its action. A fire held by its session is told the same way when nothing wt sees will end the hold: a state that stays unknown or restored, a session that does not finish starting, a recurring wake or loop, a queued message, a rate limit the session continues after by itself (`... still waiting after 60 min: session on <slug>: has a scheduled wake`). A fire held by a session that is working, waiting on a person or running background work that will end, by its target otherwise (busy, locked, a running action, recent edits, a paused worktree), by its cooldown or by an unmet requirement is not told: the row or the rule says why. It is told once per wait: a fire that leaves the queue only while its condition is not confirmed (a deferral or retry that keeps its queue time) is not told again when it returns, and a deferral's told mark is kept in its ledger record (`reported`), so a restart does not repeat it, nor the deferral's own one-hour warning.
- A rule's prompt that **cannot reach its session** defers the same way: the session could not be started, its slot name is held by another harness, a person is attached to it, a restack is rewriting its worktree (see [stacked-prs.md](stacked-prs.md#restacking-idle-stacks)), or the send was refused before anything was submitted. Nothing was sent, so nothing is recorded as delivered and the breaker does not count it. The fire shows in the queue as waiting for `cannot reach its session: <why>` (`cannot reach the manager: <why>` for a manager prompt) and is tried again every 30 seconds, then every 5 minutes after 10 minutes, with one attention notice after an hour. Each attempt is recorded in the worktree's history as a message that was not delivered. The deferral ends when a send succeeds or ends ambiguous, or when the fire leaves the queue. An action (a headless run, a shell action) a rule would start in a worktree that a restack is rewriting is deferred the same way, waiting for `<slug>: a restack is running in this worktree; the action was not started`.
- A deferred or retried fire that a pass able to read its condition no longer produces leaves the queue, but its backoff, its retry time and its failed-run count wait for it, and it resumes where it was when the same occurrence returns, so a failing run still reaches its last retry and ends as failed. The ledger records it as away (`dormantSinceMs`), so it survives a restart that way and never runs until its condition is evaluated true again. The backoff is forgotten, with an `automation backoff forgotten` info record saying why, when the worktree is gone, the condition returns as a new occurrence, a watch was withdrawn or is held, or an hour has passed since it went. A fire that needs no checkout (a branch delete, an issue close, an external run with frozen inputs) is not forgotten because its worktree was removed meanwhile; it is forgotten after the hour. A retry's time is stored (`retryAtMs`), so a restart does not shorten the wait. A deferred built-in that must outlive its row (an external post-merge run) keeps its intent and its deferral.
- A per-(rule, worktree) **circuit breaker** counts consecutive dispatches after which the condition still held. At 2, the rule trips for that worktree and stops dispatching; it re-arms only when the condition is observed false (i.e. something actually got fixed, by hand or otherwise). Fleet `branch.advanced` fires bypass it because no row can provide that clearing observation. A fire suppressed by a breaker or another terminal pre-dispatch guard is recorded as skipped, so it does not requeue on every pass.

## Watching the queue

`Q` in the TUI opens the automations overlay: what is running now, what is
queued (with when its settle window ends, or what it is waiting for), and the
last ten recorded fires from the ledger (delivered, failed, skipped, cancelled
or ambiguous, newest first). It reads the board, so it updates as the engine
does; `A` pauses or resumes from inside it. `wt automations` prints the same
queue from the CLI.

## Pausing

`c` in the automations overlay (`Q`) clears all currently queued automation intents in the engine, for every board.
Their exact fire keys are recorded as cancelled in the persistent ledger, so
the same instances do not return on the next poll or restart (subject to the
ledger's 30-day retention). New trigger instances can still queue normally.
This does not pause rules, change cooldowns or breakers, stop running actions,
or recall prompts already handed to a harness's native queue. Unlike clearing,
pausing drops pending intents without consuming their keys, so they can return
when resumed. [Watch](#watches) fires are held by both and consumed by neither.

Clearing also works while globally paused, without resuming or dispatching
anything. It reconstructs currently eligible, unseen trigger instances from
the same evaluator and cancels those exact keys. Live GitHub freshness,
per-worktree pauses and row-eligibility guards still apply; this does not
recover historical instances whose rows or conditions have disappeared.
Cancellation is persisted before any in-memory intents are removed, so a
failed write leaves them available to retry.

The ledger notices atomic replacements made by another process, and all
writers share a lock beside it. Cancelling an instance cannot be overwritten
by a later writer using an older in-memory snapshot; dispatch rechecks the
keys under that lock before launching. A TUI already running code from before
this support was installed must be restarted before resuming automations.
Dispatch also refuses to launch when its ledger write fails, keeps the intent
pending, and reports the persistence error in attention.

- `A` toggles a global pause of all automations. Resuming this way also clears an end time and exceptions set from the command line.
- `wt automations pause --until <time> --except <slug|id>...` sets the same global pause with an end time, an exception list, or both. Once the time has passed the pause is over with nothing written: the engine, the board and the listing all read it as running. Excepted worktrees keep their automations and wakes. Fires that go to the manager (`branch.advanced`, stage deploys, MCP events no worktree owns) stay held, and so do the manager's idle restarts. When a pause ends, by `resume` or its end time, every wake it held fires at once, each saying how late it is.
- `Ctrl+A` pauses the selected worktree — or its whole stack when it's a stack member. A stack pause is stored both under the stack's id (the root branch — covers members stacked on later) and as per-member flags (covers the survivors when the root lands and the stack re-roots under a new id).
- `Ctrl+A` in the `T` history pauses a **removed** row, and a pause set while the worktree was live survives into that history. This is not a nicety: the reap drops the per-slug record along with the checkout, while a post-merge `external` run is exempted from its row's death on purpose (see below), so the slugs whose automations can still fire are exactly the ones with no live record left to carry a pause. The flag lives on the removed-history entry, the paused-slug set reads it alongside the live ones, and the removed row's details pane shows it — otherwise "this row is done" and "this row still has a run coming" look identical.

One identity caveat: the circuit breaker and cooldown for `stack.parent_merged` are keyed by the stack id, which changes when the root lands and is cleaned — their accumulated state starts fresh for the re-rooted stack.

Both persist across restarts. Paused rules still evaluate (so state stays current); they just don't dispatch. Both pauses also hold the automatic close of idle Landed sessions ([`[harness] close_idle_landed_after`](configuration.md#harness--coding-agent-default)) and the restart of idle sessions onto a Claude Code update (`restart_idle_on_update`), which run in the same process as the engine, leave alone a row any fire is about, and are off wherever the engine is.

There is also a process-level kill switch: `WT_AUTOMATIONS=off` in the environment pins the engine paused for that wt instance regardless of the persisted flags. It is read by the process that runs the engine: a service a board spawns inherits that board's environment, but one already running keeps its own. It exists for probe instances (the TUI test harness, `scripts/tui-test.sh`) running alongside your live one — two engines over the same ledger could double-dispatch. A starting engine leaves another live engine's in-flight claims alone and reconciles only claims whose owner is gone.

## Refused credentials

A credential wt reads with is one fact per credential: the `issue tracker` (its `status_command`, which the removed-worktree history also runs), each `MCP server <name>` (its `token_command` and the server's answer) and each `automation <rule>` whose action exits 77. A call refuses it when the command exits 77 (sysexits' `EX_NOPERM`) or its stderr names an OAuth refusal code (`invalid_grant`, `invalid_token`, `invalid_client`, `unauthorized_client`), or when an MCP server answers 401 to a freshly fetched token. Any other failure (a network error, a timeout, a malformed answer) is not a refused credential and is handled and reported as before.

- Readers that need a refused credential run nothing for 5 minutes, then try once; a refresh (`r`) tries every refused credential at once. A refused tracker read is one run, not the batch, probes and halving a refused batch otherwise gets, and is charged to no issue.
- The attention feed gets one line per credential, `<name> credential refused: <detail>`, wearing a red key, where the detail is the tracker's last stderr line (where a helper says how to fix it, such as ``run `make fix` to sign in again``) or which server refused the token (a `token_command`'s output is never shown). It is said again only when the detail changes, and later lines fold into it; the first call that works turns it green, `<name> credential works again`.
- `wt doctor` lists each credential still refused, with when that began; one no reader has tried for an hour past its retry, or that the configuration no longer has, is not listed. The record is one file per credential under `credentials.<repo-id>/` in the cache root, so processes never overwrite each other's; a restart keeps it, so a credential still refused is not told again, and drops the files of credentials no longer configured.
- An automation whose shell action exits 77 is held for its credential, not failed ([above](#failure-handling-and-the-breaker)).
